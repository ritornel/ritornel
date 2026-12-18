//! `ritornelctl play`, the transport, `now` and `queue`: the server's player
//! from the command line. See "Commands, playback, and jobs" in
//! docs/internals/contract.md. The player is the server's: it plays on when
//! this program ends.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    PlaybackGet, PlaybackMove, PlaybackPause, PlaybackPlay, PlaybackResume, PlaybackSeek,
    PlaybackSet, PlaybackSkip, PlaybackStop, PlayersListCall, QueueWindow as QueueWindowMethod,
    SourcesItems,
};
use ritornel_client::contract::{
    Event, Id, OutputInfo, OutputMode, OutputProblem, OutputProblemReason, PlayContext, PlaySource,
    PlaybackCommandParams, PlaybackGetParams, PlaybackMoveParams, PlaybackPlayParams,
    PlaybackSeekParams, PlaybackSetParams, PlaybackSkipParams, PlaybackState, PlaybackStatus,
    PlayerInfo, QueueWindow, QueueWindowParams, ReleaseId, Repeat, SkipDirection,
    SourcesItemsParams, Topic, TrackId, TrackSummary,
};
use ritornel_client::local;

use crate::cli::{Error, MoveArgs, PlayArgs, SeekArgs, ServerArgs, VolumeArgs};
use crate::server;

/// A time as minutes and seconds.
pub(crate) fn clock(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// A track as one line: title, artist, album.
pub(crate) fn line(track: &TrackSummary) -> String {
    let title = server::safe_text(track.title.as_deref().unwrap_or("(untitled)"));
    let mut text = match &track.artist {
        Some(artist) => format!("{title} — {}", server::safe_text(artist)),
        None => title,
    };
    if let Some(album) = &track.album {
        text.push_str(&format!("  ({})", server::safe_text(album)));
    }
    text
}

/// The player's state, as a person reads it.
fn render(state: &PlaybackState) -> String {
    let status = match state.status {
        PlaybackStatus::Stopped => "Stopped",
        PlaybackStatus::Playing => "Playing",
        PlaybackStatus::Paused => "Paused",
        PlaybackStatus::Buffering => "Buffering",
    };
    let mut lines = vec![(
        "Status",
        match &state.track {
            Some(track) => format!("{status}: {}", line(track)),
            None => status.to_owned(),
        },
    )];
    if let Some(track) = &state.track
        && let (Some(disc), Some(number)) = (track.disc_number, track.track_number)
    {
        lines.push(("Track", format!("disc {disc}, track {number}")));
    }
    if state.entry_id.is_some() {
        let length = state.duration_ms.map_or_else(|| "?".to_owned(), clock);
        lines.push((
            "Position",
            format!("{} of {length}", clock(state.position_ms)),
        ));
    }
    if let Some(copy) = &state.copy {
        let bits = copy
            .bit_depth
            .map_or_else(String::new, |bits| format!(", {bits}-bit"));
        lines.push((
            "Copy",
            format!(
                "{} {} Hz{bits}, {} channels",
                copy.codec, copy.sample_rate_hz, copy.channels
            ),
        ));
    }
    lines.push(("Output", render_output(&state.output)));
    if let Some(problem) = &state.output.problem {
        lines.push(("", what_to_do(problem, state.status)));
    }
    lines.push((
        "Volume",
        format!(
            "{}%{}",
            (state.volume * 100.0).round(),
            if state.muted { ", muted" } else { "" }
        ),
    ));
    lines.push((
        "Queue",
        match state.index {
            Some(index) => format!("{} of {}", index + 1, state.queue_length),
            None => format!("{} entries", state.queue_length),
        },
    ));
    let repeat = match state.repeat {
        Repeat::Off => "repeat off",
        Repeat::All => "repeat all",
        Repeat::One => "repeat one",
    };
    let shuffle = if state.shuffle {
        "shuffled"
    } else {
        "in order"
    };
    lines.push(("Order", format!("{shuffle}, {repeat}")));
    server::facts(&lines)
}

/// The output, or what is wrong with it.
fn render_output(output: &OutputInfo) -> String {
    let name = server::safe_text(&output.name);
    if let Some(problem) = &output.problem {
        let since = crate::lastfm::utc(problem.began_at_ms);
        let detail = server::safe_text(problem.detail.trim());
        let what = match problem.reason {
            Some(OutputProblemReason::TakenOver) => {
                return format!("{name}, {}, since {since}", taken_over(problem));
            }
            Some(OutputProblemReason::Unreachable) => format!("{name}, unreachable, since {since}"),
            Some(OutputProblemReason::Lost) | None => {
                format!("{name} isn’t working, since {since}")
            }
        };
        return if detail.is_empty() {
            what
        } else {
            format!("{what}: {detail}")
        };
    }
    match (output.mode, output.sample_rate_hz) {
        (OutputMode::Shared, 0) => format!("{name} (not opened yet)"),
        // A device that renders files itself has no rate until it has one.
        (OutputMode::Direct, 0) => format!("{name}, direct"),
        (mode, rate) => format!(
            "{name}, {}, {rate} Hz, {} channels",
            match mode {
                OutputMode::Shared => "shared",
                OutputMode::Direct => "direct",
            },
            output.channels
        ),
    }
}

/// That a device was taken over, and by what where that is named.
pub(crate) fn taken_over(problem: &OutputProblem) -> String {
    match problem.source.as_deref().map(str::trim) {
        None | Some("") => "taken over".to_owned(),
        Some(source) => format!("taken over by {}", server::safe_text(source)),
    }
}

/// What to do about a problem with the output.
fn what_to_do(problem: &OutputProblem, status: PlaybackStatus) -> String {
    let check = match problem.reason {
        Some(OutputProblemReason::TakenOver) => None,
        Some(OutputProblemReason::Unreachable) => Some("the device is on and can reach the hub"),
        Some(OutputProblemReason::Lost) | None => Some("the sound device is connected and on"),
    };
    let paused = status == PlaybackStatus::Paused;
    let then = match (paused, check) {
        (true, Some(check)) => format!("Check that {check}, then `ritornelctl resume`."),
        (true, None) => "`ritornelctl resume` takes it back.".to_owned(),
        (false, Some(check)) => format!("Check that {check}, then play again."),
        (false, None) => "Play again to take it back.".to_owned(),
    };
    if paused {
        format!("Playback is paused where it was. {then}")
    } else {
        then
    }
}

/// The queue, one entry a line, the current one marked.
fn render_queue(window: &QueueWindow) -> String {
    if window.entries.is_empty() {
        return "The queue is empty.\n".to_owned();
    }
    window
        .entries
        .iter()
        .enumerate()
        .map(|(at, entry)| {
            let index = u32::try_from(at).unwrap_or(u32::MAX);
            let mark = if window.current_index == Some(index) {
                ">"
            } else {
                " "
            };
            let length = entry.track.duration_ms.map_or_else(String::new, clock);
            let failed = entry
                .failed_reason
                .as_deref()
                .map_or_else(String::new, |reason| {
                    format!("  [{}]", server::safe_text(reason))
                });
            format!(
                "{mark} {:>3}  {:>6}  {}{failed}\n",
                at + 1,
                length,
                line(&entry.track)
            )
        })
        .collect()
}

/// The player identified by `target` (UUID or ASCII case-insensitive name with
/// exact-case tie-break), whatever drives it, if it can be reached.
fn named(players: &[PlayerInfo], target: &str) -> Result<Id, &'static str> {
    match server::match_target(
        players,
        target,
        |player| player.player_id,
        |player| &player.name,
    ) {
        server::TargetMatch::NoSuchId => Err("no player has that ID"),
        server::TargetMatch::NotFound => Err("no player has that name"),
        server::TargetMatch::Ambiguous => Err("more than one player has that name: use its ID"),
        server::TargetMatch::IdNameConflict => {
            Err("that target matches one player's ID and another's name")
        }
        server::TargetMatch::One(player) if !player.reachable => Err("the named player is away"),
        server::TargetMatch::One(player) => Ok(player.player_id.into()),
    }
}

/// Resolves the name once on the connection that will send the command.
fn ask_player<T>(
    args: &ServerArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    wait: Option<Duration>,
    call: impl AsyncFnOnce(&mut Client, Option<Id>) -> Result<T, ritornel_client::Error>,
) -> Result<T, Error> {
    server::ask_for(args, env, wait, async |client| {
        let player = if let Some(name) = on {
            let list = client
                .call::<PlayersListCall>(&ritornel_client::contract::NoParams {})
                .await?;
            match named(&list.players, name) {
                Ok(player) => Some(player),
                Err(why) => return Ok(Err(Error::Nothing(why))),
            }
        } else {
            None
        };
        Ok(Ok(call(client, player).await?))
    })?
}

async fn state(
    client: &Client,
    player: Option<Id>,
) -> Result<PlaybackState, ritornel_client::Error> {
    client
        .call::<PlaybackGet>(&PlaybackGetParams {
            player_id: player.map(Into::into),
        })
        .await
}

fn key() -> Result<Id, ritornel_client::Error> {
    ritornel_client::idempotency_key()
}

/// What `play` was given: IDs of tracks, or a folder of a root.
enum Target {
    Tracks(Vec<TrackId>),
    Release(ReleaseId),
    Folder(String),
}

fn target(args: &PlayArgs) -> Result<Target, Error> {
    if let Some(release) = &args.album {
        if !args.what.is_empty() {
            return Err(Error::Usage("play takes --album or what to play, not both"));
        }
        return release
            .parse()
            .map(Target::Release)
            .map_err(|_| Error::Usage("that is not a release's ID"));
    }
    let ids: Result<Vec<TrackId>, _> = args.what.iter().map(|text| text.parse()).collect();
    match (ids, args.what.as_slice()) {
        (_, []) => Err(Error::Usage("play needs a folder, track IDs or --album")),
        (Ok(ids), _) => Ok(Target::Tracks(ids)),
        (Err(_), [folder]) => {
            // The server is given the folder's real path, as `scan` gives
            // it.
            let real = std::fs::canonicalize(Path::new(folder)).map_err(Error::PlayFolder)?;
            real.to_str()
                .map(|path| Target::Folder(path.to_owned()))
                .ok_or(Error::Usage("play needs a folder whose path is UTF-8"))
        }
        (Err(_), _) => Err(Error::Usage("play takes one folder, or track IDs")),
    }
}

pub(crate) fn play(
    args: &PlayArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let target = target(args)?;
    let start = args.start.map(|start| start - 1);
    let (follow, quiet) = (args.follow, args.server.json);
    let limit = (!follow).then_some(server::ANSWER_WAIT);
    let state = ask_player(&args.server, on, env, limit, async |client, player| {
        let (source, context) = match target {
            Target::Tracks(track_ids) => (PlaySource::Tracks { track_ids }, None),
            Target::Release(release_id) => (PlaySource::Release { release_id }, None),
            Target::Folder(path) => {
                let found = client
                    .call::<SourcesItems>(&SourcesItemsParams { path })
                    .await?;
                if found.tracks.is_empty() {
                    return Ok(None);
                }
                // A folder that is one album is played as that album.
                let releases: std::collections::BTreeSet<Option<ReleaseId>> =
                    found.tracks.iter().map(|track| track.release_id).collect();
                let context = match releases.into_iter().collect::<Vec<_>>().as_slice() {
                    [Some(release_id)] => Some(PlayContext::Album {
                        release_id: *release_id,
                    }),
                    _ => None,
                };
                let track_ids = found.tracks.iter().map(|track| track.track_id).collect();
                (PlaySource::Tracks { track_ids }, context)
            }
        };
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: player.map(Into::into),
                command_id: (key()?).into(),
                source,
                start,
                context,
                shuffle: None,
            })
            .await?;
        if follow {
            if let Some(id) = player {
                client.subscribe_player(id, &[Topic::Playback]).await?;
                client.subscribe(&[Topic::Players]).await?;
            } else {
                client.subscribe(&[Topic::Playback]).await?;
            }
        }
        let mut now = state(client, player).await?;
        if !follow {
            return Ok(Some(now));
        }
        let mut seen: Option<Id> = None;
        loop {
            if now.entry_id != seen.map(Into::into) {
                seen = now.entry_id.map(Into::into);
                if !quiet && let Some(track) = &now.track {
                    let place = now.index.map_or_else(String::new, |index| {
                        format!("{:>3}/{}  ", index + 1, now.queue_length)
                    });
                    // Nothing useful can be done if the terminal is gone.
                    let _ = writeln!(out, "{place}{}", line(track)).and_then(|()| out.flush());
                }
            }
            if now.status == PlaybackStatus::Stopped {
                return Ok(Some(now));
            }
            now = match server::next_event(client).await? {
                // This connection follows one player. Older snapshots may
                // already be queued when playback.get returns.
                Some(Event::Playback(event)) if event.state.revision > now.revision => event.state,
                Some(Event::Players) | None => state(client, player).await?,
                Some(_) => continue,
            };
        }
    })?
    .ok_or(Error::Nothing(
        "nothing there is a track the library knows: scan the folder first",
    ))?;
    server::print(&args.server, out, &state, render)
}

/// The transport commands that name nothing: pause, resume and stop.
pub(crate) fn transport(
    which: &'static str,
    args: &ServerArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let state = ask_player(
        args,
        on,
        env,
        Some(server::ANSWER_WAIT),
        async |client, player| {
            let params = PlaybackCommandParams {
                player_id: player.map(Into::into),
                command_id: (key()?).into(),
            };
            match which {
                "pause" => client.call::<PlaybackPause>(&params).await?,
                "resume" => client.call::<PlaybackResume>(&params).await?,
                _ => client.call::<PlaybackStop>(&params).await?,
            };
            state(client, player).await
        },
    )?;
    server::print(args, out, &state, render)
}

/// `next` and `previous`: a skip from the entry the player is on.
pub(crate) fn skip(
    direction: SkipDirection,
    args: &ServerArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let state = ask_player(
        args,
        on,
        env,
        Some(server::ANSWER_WAIT),
        async |client, player| {
            let now = state(client, player).await?;
            if let Some(from_entry_id) = now.entry_id {
                client
                    .call::<PlaybackSkip>(&PlaybackSkipParams {
                        player_id: player.map(Into::into),
                        command_id: (key()?).into(),
                        from_entry_id,
                        direction,
                    })
                    .await?;
            }
            state(client, player).await
        },
    )?;
    server::print(args, out, &state, render)
}

/// A position: seconds, or minutes and seconds as `m:ss`.
fn position(text: &str) -> Option<u64> {
    let seconds = match text.split_once(':') {
        Some((minutes, seconds)) => {
            let (minutes, seconds): (u64, u64) = (minutes.parse().ok()?, seconds.parse().ok()?);
            if seconds >= 60 {
                return None;
            }
            minutes.checked_mul(60)?.checked_add(seconds)?
        }
        None => text.parse::<u64>().ok()?,
    };
    seconds.checked_mul(1000)
}

pub(crate) fn seek(
    args: &SeekArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let position_ms =
        position(&args.position).ok_or(Error::Usage("a position is seconds, or m:ss"))?;
    let state = ask_player(
        &args.server,
        on,
        env,
        Some(server::ANSWER_WAIT),
        async |client, player| {
            let now = state(client, player).await?;
            if let Some(entry_id) = now.entry_id {
                client
                    .call::<PlaybackSeek>(&PlaybackSeekParams {
                        player_id: player.map(Into::into),
                        command_id: (key()?).into(),
                        entry_id,
                        position_ms,
                    })
                    .await?;
            }
            state(client, player).await
        },
    )?;
    server::print(&args.server, out, &state, render)
}

/// What `volume` asks for: a level as a fraction, or muted or not.
fn volume_change(level: &str) -> Option<(Option<f64>, Option<bool>)> {
    match level {
        "mute" => Some((None, Some(true))),
        "unmute" => Some((None, Some(false))),
        _ => {
            let percent: u32 = level.trim_end_matches('%').parse().ok()?;
            (percent <= 100).then_some((Some(f64::from(percent) / 100.0), None))
        }
    }
}

pub(crate) fn volume(
    args: &VolumeArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let change = match &args.level {
        Some(level) => {
            Some(volume_change(level).ok_or(Error::Usage("a volume is 0 to 100, mute or unmute"))?)
        }
        None => None,
    };
    let state = ask_player(
        &args.server,
        on,
        env,
        Some(server::ANSWER_WAIT),
        async |client, player| {
            if let Some((volume, muted)) = change {
                client
                    .call::<PlaybackSet>(&PlaybackSetParams {
                        player_id: player.map(Into::into),
                        command_id: (key()?).into(),
                        volume,
                        muted,
                        shuffle: None,
                        repeat: None,
                    })
                    .await?;
            }
            state(client, player).await
        },
    )?;
    server::print(&args.server, out, &state, render)
}

pub(crate) fn now(
    args: &ServerArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let state = ask_player(
        args,
        on,
        env,
        Some(server::ANSWER_WAIT),
        async |client, player| state(client, player).await,
    )?;
    server::print(args, out, &state, render)
}

pub(crate) fn move_playback(
    args: &MoveArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let state = ask_player(
        &args.server,
        on,
        env,
        Some(server::ANSWER_WAIT),
        async |client, player| run_move(client, player, &args.to).await,
    )??;
    server::print(&args.server, out, &state, render)
}

async fn run_move(
    client: &Client,
    from: Option<Id>,
    to_target: &str,
) -> Result<Result<PlaybackState, Error>, ritornel_client::Error> {
    let list = client
        .call::<PlayersListCall>(&ritornel_client::contract::NoParams {})
        .await?;
    let to = match named(&list.players, to_target) {
        Ok(id) => id,
        Err(why) => return Ok(Err(Error::Target(why))),
    };
    let from = match from {
        Some(id) => id,
        None => match list.players.iter().find(|player| player.is_local) {
            Some(player) => player.player_id.into(),
            None => return Ok(Err(Error::Nothing("this server has no player"))),
        },
    };
    if from == to {
        return Ok(Err(Error::Nothing("choose two different players")));
    }
    let now = state(client, Some(from)).await?;
    let Some(entry_id) = (now.status != PlaybackStatus::Stopped)
        .then_some(now.entry_id)
        .flatten()
    else {
        return Ok(Err(Error::Nothing(
            "nothing is playing on the source player",
        )));
    };
    client
        .call::<PlaybackMove>(&PlaybackMoveParams {
            command_id: (key()?).into(),
            from_player_id: from.into(),
            to_player_id: to.into(),
            entry_id,
        })
        .await?;
    Ok(Ok(state(client, Some(to)).await?))
}

pub(crate) fn queue(
    args: &ServerArgs,
    on: Option<&str>,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let window = ask_player(
        args,
        on,
        env,
        Some(server::ANSWER_WAIT),
        async |client, player| {
            whole_queue(async |offset| {
                client
                    .call::<QueueWindowMethod>(&QueueWindowParams {
                        player_id: player.map(Into::into),
                        offset,
                        limit: Some(500),
                        order: None,
                    })
                    .await
            })
            .await
        },
    )?;
    server::print(args, out, &window, render_queue)
}

/// The whole queue, read a window at a time from `offset`. A change while
/// it is read starts it again, so that every entry is from one revision.
async fn whole_queue<E>(
    window: impl AsyncFn(u32) -> Result<QueueWindow, E>,
) -> Result<QueueWindow, E> {
    'again: loop {
        let mut whole = window(0).await?;
        while (whole.entries.len() as u64) < whole.total {
            let offset = u32::try_from(whole.entries.len()).unwrap_or(u32::MAX);
            let next = window(offset).await?;
            if next.queue_revision != whole.queue_revision {
                continue 'again;
            }
            if next.entries.is_empty() {
                break;
            }
            whole.entries.extend(next.entries);
        }
        return Ok(whole);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ritornel_client::contract::{PlayerId, QueueEntryId, ServerId, TrackId};

    /// A queue of `total` invented entries at `revision`, read from
    /// `offset` at most 500 at a time.
    fn window(total: u32, revision: u64, offset: u32) -> QueueWindow {
        let entries = (offset..total.min(offset.saturating_add(500)))
            .map(|n| {
                serde_json::from_value(serde_json::json!({
                    "entryId": QueueEntryId::from(Id::from_bytes([0; 16])),
                    "track": {
                        "trackId": TrackId::from(Id::from_bytes([0; 16])),
                        "title": format!("Song {n}"),
                    },
                }))
                .unwrap()
            })
            .collect();
        QueueWindow {
            queue_revision: revision,
            total: u64::from(total),
            current_index: Some(total - 1),
            entries,
        }
    }

    fn read(windows: impl AsyncFn(u32) -> Result<QueueWindow, ()>) -> Result<QueueWindow, ()> {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(whole_queue(windows))
    }

    #[test]
    fn the_queue_is_read_whole_and_marks_the_last_entry_current() {
        let whole = read(async |offset| Ok(window(501, 7, offset))).unwrap();
        assert_eq!(whole.entries.len(), 501);
        let shown = render_queue(&whole);
        assert_eq!(shown.lines().count(), 501);
        assert!(
            shown.lines().last().unwrap().starts_with("> 501"),
            "{shown}"
        );
    }

    #[test]
    fn a_queue_that_changes_while_it_is_read_is_read_again() {
        let reads = std::cell::Cell::new(0);
        let whole = read(async |offset| {
            reads.set(reads.get() + 1);
            // The second read finds the queue grown by one.
            let (total, revision) = if reads.get() < 2 { (501, 7) } else { (502, 8) };
            Ok(window(total, revision, offset))
        })
        .unwrap();
        assert_eq!((whole.queue_revision, whole.entries.len()), (8, 502));
        assert_eq!(reads.get(), 4);
    }

    #[test]
    fn an_output_that_is_not_working_is_said_with_since_when_and_what_to_do() {
        let mut state: PlaybackState = serde_json::from_value(serde_json::json!({
            "revision": 3,
            "status": "paused",
            "positionMs": 61_000,
            "volume": 1.0,
            "muted": false,
            "shuffle": false,
            "repeat": "off",
            "output": {
                "name": "default",
                "mode": "shared",
                "sampleRateHz": 0,
                "channels": 0,
                "problem": { "beganAtMs": 1_794_776_400_000_i64, "detail": "no device is there" },
            },
            "queueRevision": 1,
            "queueLength": 2,
        }))
        .unwrap();
        let shown = render(&state);
        assert!(
            shown.contains("default isn’t working, since 2026-11-15 21:00 UTC: no device is there"),
            "{shown}"
        );
        assert!(shown.contains("then `ritornelctl resume`"), "{shown}");
        // Stopped since, it does not promise a place to resume from.
        state.status = PlaybackStatus::Stopped;
        let shown = render(&state);
        assert!(!shown.contains("resume"), "{shown}");
        assert!(shown.contains("then play again"), "{shown}");
        state.output.problem = None;
        assert!(render(&state).contains("default (not opened yet)"));
    }

    /// An external player's state, stopped, with `output` over its own.
    fn external(output: serde_json::Value) -> PlaybackState {
        let mut whole = serde_json::json!({
            "name": "Living Room", "mode": "direct", "sampleRateHz": 0, "channels": 2,
        });
        whole
            .as_object_mut()
            .unwrap()
            .extend(output.as_object().unwrap().clone());
        serde_json::from_value(serde_json::json!({
            "revision": 3, "status": "stopped", "positionMs": 0, "volume": 1.0, "muted": false,
            "shuffle": false, "repeat": "off", "output": whole,
            "queueRevision": 1, "queueLength": 2,
        }))
        .unwrap()
    }

    #[test]
    fn a_direct_output_has_a_rate_only_while_something_is_loaded() {
        let shown = render(&external(serde_json::json!({})));
        assert!(
            shown.contains("Output            Living Room, direct\n"),
            "{shown}"
        );
        let shown = render(&external(serde_json::json!({ "sampleRateHz": 96_000 })));
        assert!(
            shown.contains("Living Room, direct, 96000 Hz, 2 channels\n"),
            "{shown}"
        );
    }

    #[test]
    fn an_external_output_s_problem_says_which_it_is_and_what_to_do() {
        let shown = |status, reason, source: Option<&str>| {
            let mut state = external(serde_json::json!({ "problem": {
                "beganAtMs": 1_794_776_400_000_i64, "detail": "nothing was fetched\u{1b}[2J",
                "reason": reason, "source": source,
            }}));
            state.status = status;
            let shown = render(&state);
            assert!(
                !shown.contains('\x1b') && !shown.contains("0 Hz"),
                "{shown}"
            );
            let mut lines = shown.lines().skip_while(|line| !line.starts_with("Output"));
            let value = |line: &str| line.trim_start_matches("Output").trim().to_owned();
            (value(lines.next().unwrap()), value(lines.next().unwrap()))
        };
        use PlaybackStatus::{Paused, Stopped};
        assert_eq!(
            shown(Paused, "taken_over", Some(" AirPlay\u{202e} ")),
            (
                "Living Room, taken over by AirPlay\\u{202e}, since 2026-11-15 21:00 UTC"
                    .to_owned(),
                "Playback is paused where it was. `ritornelctl resume` takes it back.".to_owned()
            )
        );
        for source in [None, Some(" ")] {
            assert_eq!(
                shown(Stopped, "taken_over", source),
                (
                    "Living Room, taken over, since 2026-11-15 21:00 UTC".to_owned(),
                    "Play again to take it back.".to_owned()
                )
            );
        }
        assert_eq!(
            shown(Paused, "unreachable", None),
            (
                "Living Room, unreachable, since 2026-11-15 21:00 UTC: nothing was \
                 fetched\\u{1b}[2J"
                    .to_owned(),
                "Playback is paused where it was. Check that the device is on and can reach the \
                 hub, then `ritornelctl resume`."
                    .to_owned()
            )
        );
        let (lost, _) = shown(Stopped, "lost", None);
        assert!(
            lost.starts_with("Living Room isn’t working, since 2026-11-15 21:00 UTC: nothing"),
            "{lost}"
        );
    }

    fn player_info(
        byte: u8,
        name: &str,
        kind: &str,
        is_local: bool,
        reachable: bool,
    ) -> PlayerInfo {
        let id = Id::from_bytes([byte; 16]);
        serde_json::from_value(serde_json::json!({
            "playerId": PlayerId::from(id), "name": name, "kind": kind,
            "serverId": ServerId::from(id), "isLocal": is_local,
            "reachable": reachable, "sinceAtMs": 0,
        }))
        .unwrap()
    }

    #[test]
    fn a_name_is_the_one_reachable_player_s_that_has_it_external_or_not() {
        let players = [
            player_info(1, "Desk", "server", false, true),
            player_info(2, "Living Room", "external", false, true),
            player_info(3, "Porch", "external", false, false),
            player_info(4, "Shelf", "server", false, true),
            player_info(5, "Shelf", "external", false, true),
        ];
        assert_eq!(named(&players, "Living Room"), Ok(Id::from_bytes([2; 16])));
        assert_eq!(named(&players, "living room"), Ok(Id::from_bytes([2; 16])));
        assert_eq!(
            named(
                &players,
                &PlayerId::from(Id::from_bytes([4; 16])).to_string()
            ),
            Ok(Id::from_bytes([4; 16]))
        );
        assert_eq!(
            named(
                &players,
                &PlayerId::from(Id::from_bytes([3; 16])).to_string()
            ),
            Err("the named player is away")
        );
        assert_eq!(
            named(
                &players,
                &PlayerId::from(Id::from_bytes([99; 16])).to_string()
            ),
            Err("no player has that ID")
        );
        assert_eq!(named(&players, "Porch"), Err("the named player is away"));
        assert_eq!(
            named(&players, "Shelf"),
            Err("more than one player has that name: use its ID")
        );
        assert_eq!(named(&players, "Attic"), Err("no player has that name"));
    }

    #[test]
    fn named_player_breaks_case_insensitive_tie_with_exact_case() {
        let player = |byte, name| player_info(byte, name, "server", false, true);
        let players = [player(1, "Desk"), player(2, "desk")];
        assert_eq!(named(&players, "Desk"), Ok(Id::from_bytes([1; 16])));
        assert_eq!(named(&players, "desk"), Ok(Id::from_bytes([2; 16])));
        assert_eq!(
            named(&players, "DESK"),
            Err("more than one player has that name: use its ID")
        );

        let other_id = PlayerId::from(Id::from_bytes([99; 16])).to_string();
        let b_id = PlayerId::from(Id::from_bytes([2; 16])).to_string();
        let uuid_named = [player(1, &other_id), player(2, "Living Room")];
        assert_eq!(named(&uuid_named, &other_id), Ok(Id::from_bytes([1; 16])));
        let colliding = [player(1, &b_id), player(2, "Living Room")];
        assert_eq!(
            named(&colliding, &b_id),
            Err("that target matches one player's ID and another's name")
        );
    }

    #[test]
    fn a_volume_is_a_percentage_or_mute_or_unmute() {
        assert_eq!(volume_change("40"), Some((Some(0.4), None)));
        assert_eq!(volume_change("100%"), Some((Some(1.0), None)));
        assert_eq!(volume_change("mute"), Some((None, Some(true))));
        assert_eq!(volume_change("unmute"), Some((None, Some(false))));
        assert_eq!(volume_change("101"), None);
        assert_eq!(volume_change("loud"), None);
    }

    #[test]
    fn a_position_is_seconds_or_minutes_and_seconds() {
        assert_eq!(position("90"), Some(90_000));
        assert_eq!(position("1:30"), Some(90_000));
        assert_eq!(position("0:05"), Some(5_000));
        assert_eq!(position("1:75"), None);
        assert_eq!(position("soon"), None);
        assert_eq!(position(&u64::MAX.to_string()), None);
        assert_eq!(position(&format!("{}:30", u64::MAX)), None);
        let last = u64::MAX / 1000;
        assert_eq!(position(&last.to_string()), Some(last * 1000));
        assert_eq!(clock(272_500), "4:32");
    }

    mod move_ {
        use super::*;
        use ritornel_client::contract::CommandId;
        use serde_json::{Value, json};
        use tokio::sync::mpsc;

        const TEST_WAIT: Duration = Duration::from_secs(60);

        fn state_value(status: &str, entry_id: Option<QueueEntryId>) -> Value {
            json!({
                "revision": 3,
                "status": status,
                "entryId": entry_id,
                "positionMs": 1_000,
                "volume": 1.0,
                "muted": false,
                "shuffle": false,
                "repeat": "off",
                "output": {
                    "name": "Living Room",
                    "mode": "direct",
                    "sampleRateHz": 48_000,
                    "channels": 2,
                },
                "queueRevision": 1,
                "queueLength": if entry_id.is_some() { 1 } else { 0 },
            })
        }

        async fn scripted_move(
            from: Option<Id>,
            to: &str,
            answers: Vec<(&'static str, Value)>,
        ) -> (
            Result<Result<PlaybackState, Error>, ritornel_client::Error>,
            Vec<Value>,
        ) {
            let (outgoing, mut requests) = mpsc::channel::<String>(4);
            let (replies, incoming) = mpsc::channel(4);
            let client = Client::over_memory(outgoing, incoming);
            let serve = async move {
                let mut seen = Vec::with_capacity(answers.len());
                for (method, result) in answers {
                    let call: Value =
                        serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
                    assert_eq!(call["method"], method);
                    replies
                        .send(
                            json!({
                                "jsonrpc": "2.0",
                                "id": call["id"],
                                "result": result,
                            })
                            .to_string(),
                        )
                        .await
                        .unwrap();
                    seen.push(call);
                }
                (seen, requests)
            };
            let (result, (seen, mut requests)) = tokio::time::timeout(TEST_WAIT, async {
                tokio::join!(run_move(&client, from, to), serve)
            })
            .await
            .expect("in-memory move did not finish");
            drop(client);
            assert!(requests.recv().await.is_none());
            (result, seen)
        }

        #[tokio::test]
        async fn moves_local_player_when_source_omitted() {
            let desk = player_info(1, "Desk", "server", true, true);
            let living = player_info(2, "Living Room", "external", false, true);
            let (desk_id, living_id) = (desk.player_id, living.player_id);
            let entry = QueueEntryId::from(Id::from_bytes([9; 16]));
            let command_id = CommandId::from(Id::from_bytes([10; 16]));
            let target_state = state_value("playing", Some(entry));

            let (result, seen) = scripted_move(
                None,
                &living_id.to_string(),
                vec![
                    ("players.list", json!({ "players": [desk, living] })),
                    ("playback.get", state_value("playing", Some(entry))),
                    (
                        "playback.move",
                        json!({ "commandId": command_id, "status": "done" }),
                    ),
                    ("playback.get", target_state.clone()),
                ],
            )
            .await;

            assert_eq!(seen[1]["params"], json!({ "playerId": desk_id }));
            assert_eq!(seen[2]["params"]["fromPlayerId"], json!(desk_id));
            assert_eq!(seen[2]["params"]["toPlayerId"], json!(living_id));
            assert_eq!(seen[2]["params"]["entryId"], json!(entry));
            assert!(
                seen[2]["params"]["commandId"]
                    .as_str()
                    .and_then(|s| s.parse::<CommandId>().ok())
                    .is_some()
            );
            assert_eq!(seen[3]["params"], json!({ "playerId": living_id }));

            let moved = result.unwrap().unwrap();
            let expected: PlaybackState = serde_json::from_value(target_state).unwrap();
            assert_eq!(moved, expected);
        }

        #[tokio::test]
        async fn moves_explicit_source_player() {
            let desk = player_info(1, "Desk", "server", true, true);
            let porch = player_info(2, "Porch", "external", false, true);
            let (porch_id, desk_id) = (porch.player_id, desk.player_id);
            let entry = QueueEntryId::from(Id::from_bytes([8; 16]));
            let command_id = CommandId::from(Id::from_bytes([11; 16]));

            let (result, seen) = scripted_move(
                Some(porch_id.into()),
                "desk",
                vec![
                    ("players.list", json!({ "players": [desk, porch] })),
                    ("playback.get", state_value("paused", Some(entry))),
                    (
                        "playback.move",
                        json!({ "commandId": command_id, "status": "done" }),
                    ),
                    ("playback.get", state_value("paused", Some(entry))),
                ],
            )
            .await;

            assert_eq!(seen[1]["params"], json!({ "playerId": porch_id }));
            assert_eq!(seen[2]["params"]["fromPlayerId"], json!(porch_id));
            assert_eq!(seen[2]["params"]["toPlayerId"], json!(desk_id));
            assert_eq!(seen[3]["params"], json!({ "playerId": desk_id }));
            assert_eq!(result.unwrap().unwrap().status, PlaybackStatus::Paused);
        }

        #[tokio::test]
        async fn rejects_identical_players() {
            let desk = player_info(1, "Desk", "server", true, true);
            let (res, _) = scripted_move(
                None,
                "desk",
                vec![("players.list", json!({ "players": [desk] }))],
            )
            .await;
            assert_eq!(
                res.unwrap().unwrap_err().to_string(),
                "choose two different players"
            );
        }

        #[tokio::test]
        async fn rejects_missing_local_player() {
            let living = player_info(2, "Living Room", "external", false, true);
            let (res, _) = scripted_move(
                None,
                "Living Room",
                vec![("players.list", json!({ "players": [living] }))],
            )
            .await;
            assert_eq!(
                res.unwrap().unwrap_err().to_string(),
                "this server has no player"
            );
        }

        #[tokio::test]
        async fn rejects_unavailable_target_player() {
            let desk = player_info(1, "Desk", "server", true, true);
            let porch = player_info(2, "Porch", "external", false, false);
            let (res, _) = scripted_move(
                None,
                "Porch",
                vec![("players.list", json!({ "players": [desk, porch] }))],
            )
            .await;
            assert_eq!(
                res.unwrap().unwrap_err().to_string(),
                "target player: the named player is away"
            );
        }

        #[tokio::test]
        async fn rejects_stopped_source_player() {
            let desk = player_info(1, "Desk", "server", true, true);
            let living = player_info(2, "Living Room", "external", false, true);
            let entry = QueueEntryId::from(Id::from_bytes([9; 16]));
            let (res, _) = scripted_move(
                None,
                "Living Room",
                vec![
                    ("players.list", json!({ "players": [desk, living] })),
                    ("playback.get", state_value("stopped", Some(entry))),
                ],
            )
            .await;
            assert_eq!(
                res.unwrap().unwrap_err().to_string(),
                "nothing is playing on the source player"
            );
        }

        #[tokio::test]
        async fn rejects_empty_source_queue() {
            let desk = player_info(1, "Desk", "server", true, true);
            let living = player_info(2, "Living Room", "external", false, true);
            let (res, _) = scripted_move(
                None,
                "Living Room",
                vec![
                    ("players.list", json!({ "players": [desk, living] })),
                    ("playback.get", state_value("paused", None)),
                ],
            )
            .await;
            assert_eq!(
                res.unwrap().unwrap_err().to_string(),
                "nothing is playing on the source player"
            );
        }
    }
}
