//! `ritornelctl history`: recent listening, "on this day", and the rebuild
//! of the derived tables. See "Queries" and "Incremental updates and
//! rebuilds" in docs/internals/history.md.
//!
//! It reads history through `history.recent` and `history.onThisDay`, and
//! resolves artist or album arguments via `{artists,albums}.list`.

use std::fmt;
use std::future::Future;
use std::io::Write;
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use ritornel_client::contract::methods::{
    AlbumsList, ArtistsList, HistoryAlbum, HistoryAlbums, HistoryArtist, HistoryArtists,
    HistoryNeighbors, HistoryOnThisDay, HistoryPlaysCall, HistoryRebuild, HistoryRecent,
    HistorySearch, HistorySessionCall, HistorySessionsCall, HistorySetTimeZones, HistorySongs,
    HistorySpanCall, HistoryTimeZones,
};
use ritornel_client::contract::{
    AlbumRef, AlbumTile, ArtistId, ArtistRow, Heard, HeardAlbums, HeardArtists, HeardFilter,
    HeardListParams, HeardOrder, HeardSongs, HistoryAlbumParams, HistoryArtistParams,
    HistoryNeighborsParams, HistoryOf, HistoryPlays, HistoryPlaysParams, HistoryRebuildParams,
    HistoryRebuilt, HistoryRecentParams, HistoryScope, HistorySearchParams, HistorySearchResults,
    HistorySessionPage, HistorySessionParams, HistorySessions, HistorySessionsParams, HistorySpan,
    HistorySpanParams, HistorySubject, ListKind, ListParams, MAX_HISTORY_SEARCH, MAX_PLAYS,
    MAX_SESSIONS, MAX_SONGS, NeighborDirection, NeighborOrder, NeighborSongs, NoParams, OnThisDay,
    OnThisDayParams, Play, PlayCursor, PlayId, RecentPlays, RecordingId, SetTimeZonesParams,
    SpanGranularity, SpanLayers, SpanTopKind, SpanTopParams, TimeOfWeek, TimeZonePeriod,
    TimeZonePeriods, Weekday,
};
use ritornel_client::{Client, local};

use crate::cli::{
    Error, HeardArgs, HistoryArgs, HistoryCommand, OfArgs, ServerArgs, SubjectArgs, TimeZonesArgs,
    WhenArgs, ZoneCommand,
};
use crate::playback::clock;
use crate::server;

/// When a play was, on the wall clock where it was heard.
fn when(play: &Play) -> String {
    let (Some(date), Some(at)) = (&play.local_date, play.played_at_ms) else {
        return match play.played_at_ms {
            Some(_) => "(no local date) ".to_owned(),
            None => "(undated)       ".to_owned(),
        };
    };
    let offset_ms = i64::from(play.utc_offset_minutes.unwrap_or(0)) * 60_000;
    let minute_of_day = (at + offset_ms).rem_euclid(86_400_000) / 60_000;
    format!("{date} {:02}:{:02}", minute_of_day / 60, minute_of_day % 60)
}

/// One play as a line, and a line for each listen behind it when there is
/// more than one.
fn render_play(play: &Play) -> String {
    let title = server::safe_text(play.track.title.as_deref().unwrap_or("(untitled)"));
    let what = match &play.track.artist {
        Some(artist) => format!("{title} — {}", server::safe_text(artist)),
        None => title,
    };
    let outcome = server::safe_text(play.outcome.as_str());
    let length = play.duration_ms.map_or_else(|| "?".to_owned(), clock);
    let counts = if play.excluded {
        "excluded"
    } else if play.counts {
        "counts"
    } else {
        "-"
    };
    let heard = match play.played_ms {
        Some(ms) => format!("{:>5} of {:<5}", clock(ms), length),
        // Neither a scrobble nor a player's log says how long was heard.
        None => {
            let label = match play.clock_basis.as_str() {
                "source_utc" => "scrobbled",
                // An undated play from a player's log has no clock.
                "device_wall" | "device_offset" | "none" => "on a player",
                _ => "unknown",
            };
            format!("{label:<14}")
        }
    };
    let mut text = format!(
        "{}  {} {:<8} {heard}  {what}\n",
        when(play),
        server::pad_right(&outcome, 8),
        counts,
    );
    if play.captures.len() > 1 {
        for listen in &play.captures {
            text.push_str(&format!(
                "    {} from {} to {}, {}, ended by {}\n",
                server::safe_text(&listen.start_reason),
                clock(listen.start_position_ms),
                clock(listen.end_position_ms),
                clock(listen.played_ms),
                server::safe_text(&listen.end_reason)
            ));
        }
    }
    text
}

fn render_recent(recent: &RecentPlays) -> String {
    let mut text = if recent.plays.is_empty() {
        "No plays yet.\n".to_owned()
    } else {
        recent.plays.iter().map(render_play).collect()
    };
    if recent.undelivered > 0 {
        text.push_str(&format!(
            "{} finished listens are still on their way to history.\n",
            recent.undelivered
        ));
    }
    text
}

fn render_day(day: &OnThisDay) -> String {
    if day.plays.is_empty() {
        return format!("Nothing on {} in any year yet.\n", day.day);
    }
    let mut text = String::new();
    let mut year = None;
    for play in &day.plays {
        let this = play.local_date.as_deref().and_then(|date| date.get(..4));
        if this != year {
            year = this;
            text.push_str(&format!("{}\n", this.unwrap_or("?")));
        }
        text.push_str("  ");
        text.push_str(&render_play(play));
    }
    text
}

/// How often `history rebuild` writes an elapsed-time line while the hub works.
const REBUILD_PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// Formats an elapsed wait as `5s` or `2m 05s`.
fn format_elapsed(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    let minutes = total / 60;
    let seconds = total % 60;
    if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Awaits a `history.rebuild` RPC, printing elapsed-time progress lines every
/// `every` when not emitting JSON.
async fn await_rebuild<F, T>(
    call: F,
    dry_run: bool,
    out: &mut dyn Write,
    json: bool,
    every: Duration,
) -> Result<T, ritornel_client::Error>
where
    F: Future<Output = Result<T, ritornel_client::Error>>,
{
    let mut call = pin!(call);
    if json || every.is_zero() {
        return call.await;
    }
    let started = tokio::time::Instant::now();
    let mut tick = tokio::time::interval_at(started + every, every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let verb = if dry_run {
        "Checking history rebuild"
    } else {
        "Rebuilding history"
    };
    std::future::poll_fn(|cx| {
        if let Poll::Ready(result) = call.as_mut().poll(cx) {
            return Poll::Ready(result);
        }
        while let Poll::Ready(at) = tick.poll_tick(cx) {
            let elapsed = format_elapsed(at.saturating_duration_since(started));
            let line = format!("{verb}... ({elapsed})\n");
            let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
        }
        Poll::Pending
    })
    .await
}

fn render_rebuilt(rebuilt: &HistoryRebuilt) -> String {
    let lead = if rebuilt.dry_run {
        "A rebuild would change"
    } else {
        "Rebuilt: changed"
    };
    format!(
        "{lead} {} plays: {} before, {} after.\n",
        rebuilt.changed, rebuilt.before, rebuilt.after
    )
}

fn render_zones(zones: &TimeZonePeriods) -> String {
    if zones.periods.is_empty() {
        return "No zones: a play whose source gave no zone has no local date.\n".to_owned();
    }
    zones
        .periods
        .iter()
        .map(|period| {
            format!(
                "{:<12} {:<12} {}\n",
                period.from_date.as_deref().unwrap_or("always"),
                period.until_date.as_deref().unwrap_or("on"),
                server::safe_text(&period.zone_name)
            )
        })
        .collect()
}

/// What a page says of your history with an artist or an album: its
/// sentence as the page shows it, then what the sentence rests on, then
/// every year of the history with its plays.
fn render_of(of: &HistoryOf) -> String {
    if of.plays == 0 {
        return if of.span.is_none() {
            "No plays yet.\n".to_owned()
        } else {
            "No plays matched to it.\n".to_owned()
        };
    }
    let mut text: String = of
        .sentence
        .iter()
        .map(|phrase| server::safe_text(&phrase.text))
        .collect();
    text.push_str("\n\n");
    let mut lines = vec![("Plays", of.plays.to_string())];
    if let Some(first) = &of.first_played_date {
        lines.push(("First played", first.clone()));
    }
    if let Some(last) = &of.last_played_date {
        lines.push(("Last played", last.clone()));
    }
    lines.push(("In the last year", of.last_year.to_string()));
    text.push_str(&server::facts(&lines));
    if let Some(span) = of.span {
        push_bars(
            &mut text,
            (span.from_year..=span.to_year).map(|year| {
                let plays = of
                    .years
                    .iter()
                    .find(|played| played.year == year)
                    .map_or(0, |played| played.plays);
                (year.to_string(), plays)
            }),
        );
    }
    if !of.records.is_empty() {
        text.push_str("\nPlayed most\n");
        for record in &of.records {
            let peak = record
                .peak_year
                .map(|year| format!("  most in {year}"))
                .unwrap_or_default();
            let title = server::safe_text(record.tile.title.as_deref().unwrap_or("(untitled)"));
            text.push_str(&format!(
                "  {} {:>6}{peak}\n",
                server::pad_right(&title, 40),
                record.plays,
            ));
        }
    }
    text
}

/// Appends a 40-column horizontal bar chart for `(label, plays)` rows.
fn push_bars(text: &mut String, rows: impl IntoIterator<Item = (String, u64)>) {
    let rows: Vec<(String, u64)> = rows.into_iter().collect();
    let most = rows.iter().map(|(_, n)| *n).max().unwrap_or(1).max(1);
    text.push('\n');
    for (label, plays) in rows {
        let bar = "█".repeat(usize::try_from(plays * 40 / most).unwrap_or(0));
        let bar = if plays > 0 && bar.is_empty() {
            "▏"
        } else {
            &bar
        };
        text.push_str(&format!("{label}  {plays:>6}  {bar}\n"));
    }
}

/// How many search results to fetch at a time.
const LOOKUP: u64 = 50;

/// What a name or an ID found: an artist, or an album by its ref.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Artist(ArtistId),
    Album(AlbumRef),
}

/// Its ID, as it is typed back to name it.
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Artist(id) => id.fmt(f),
            Self::Album(AlbumRef::ReleaseGroup { id }) => id.fmt(f),
            Self::Album(AlbumRef::Release { id }) => id.fmt(f),
        }
    }
}

/// A single match, or those offered for disambiguation with their labels.
enum Named {
    One(Target),
    Choose(Vec<(Target, String)>),
}

/// Finds an artist or an album by its ID, or by its name: the one whose
/// name it is, ignoring case, or the only one whose text holds it.
async fn named(
    client: &Client,
    kind: ListKind,
    name: &str,
) -> Result<Named, ritornel_client::Error> {
    let id = match kind {
        ListKind::Artists => name.parse().map(Target::Artist),
        _ => (name
            .parse()
            .map(|id| Target::Album(AlbumRef::ReleaseGroup { id })))
        .or_else(|_| {
            name.parse()
                .map(|id| Target::Album(AlbumRef::Release { id }))
        }),
    };
    if let Ok(id) = id {
        return Ok(Named::One(id));
    }
    let params = ListParams {
        text: Some(name.to_owned()),
        limit: Some(LOOKUP),
        ..ListParams::default()
    };
    let found: Vec<(Target, String, String)> = match kind {
        ListKind::Artists => client
            .read_all_pages::<ArtistsList, ArtistRow>(&params)
            .await?
            .items
            .into_iter()
            .map(|a| {
                let name = a.name.unwrap_or_default();
                (Target::Artist(a.artist_id), name.clone(), name)
            })
            .collect(),
        _ => client
            .read_all_pages::<AlbumsList, AlbumTile>(&params)
            .await?
            .items
            .into_iter()
            .map(|t| {
                let title = t.title.unwrap_or_default();
                let by = t
                    .artist_credit
                    .map(|c| format!(" — {}", c.text))
                    .unwrap_or_default();
                (
                    Target::Album(t.album),
                    title.clone(),
                    format!("{title}{by}"),
                )
            })
            .collect(),
    };
    let wanted = name.to_lowercase();
    let exact: Vec<_> = found
        .iter()
        .filter(|(_, n, _)| n.to_lowercase() == wanted)
        .collect();
    Ok(match (exact.as_slice(), found.as_slice()) {
        ([one], _) => Named::One(one.0),
        ([], [one]) => Named::One(one.0),
        _ => Named::Choose(
            found
                .into_iter()
                .map(|(id, _, label)| (id, label))
                .collect(),
        ),
    })
}

/// Parses `--weekdays` and `--hours` into a wire [`TimeOfWeek`].
fn parse_when_args(args: &WhenArgs) -> Result<Option<TimeOfWeek>, Error> {
    let weekdays = match &args.weekdays {
        None => None,
        Some(raw) => {
            let mut days = Vec::new();
            for token in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                match token.to_ascii_lowercase().as_str() {
                    "sun" | "sunday" => days.push(Weekday::Sunday),
                    "mon" | "monday" => days.push(Weekday::Monday),
                    "tue" | "tues" | "tuesday" => days.push(Weekday::Tuesday),
                    "wed" | "wednesday" => days.push(Weekday::Wednesday),
                    "thu" | "thur" | "thurs" | "thursday" => days.push(Weekday::Thursday),
                    "fri" | "friday" => days.push(Weekday::Friday),
                    "sat" | "saturday" => days.push(Weekday::Saturday),
                    "weekend" | "weekends" => {
                        days.push(Weekday::Saturday);
                        days.push(Weekday::Sunday);
                    }
                    "weekday" | "weekdays" => {
                        days.extend([
                            Weekday::Monday,
                            Weekday::Tuesday,
                            Weekday::Wednesday,
                            Weekday::Thursday,
                            Weekday::Friday,
                        ]);
                    }
                    _ => {
                        return Err(Error::Nothing(
                            "weekdays must be comma-separated sun..sat, weekend, or weekday",
                        ));
                    }
                }
            }
            if days.is_empty() {
                return Err(Error::Nothing("weekdays must not be empty"));
            }
            Some(days)
        }
    };
    let (from_hour, to_hour) = match &args.hours {
        None => (None, None),
        Some(raw) => {
            let Some((from, to)) = raw.split_once('-') else {
                return Err(Error::Nothing(
                    "hours must be written from-to, such as 18-23",
                ));
            };
            let from: u8 = from
                .trim()
                .parse()
                .map_err(|_| Error::Nothing("hours must be integers 0..=23"))?;
            let to: u8 = to
                .trim()
                .parse()
                .map_err(|_| Error::Nothing("hours must be integers 0..=23"))?;
            (Some(from), Some(to))
        }
    };
    if weekdays.is_none() && from_hour.is_none() {
        Ok(None)
    } else {
        Ok(Some(TimeOfWeek {
            weekdays,
            from_hour,
            to_hour,
        }))
    }
}

/// Resolves an artist flag (`ArtistId`, library artist name, or heard key).
async fn resolve_artist_ref(
    client: &Client,
    text: &str,
) -> Result<HistoryArtistParams, ritornel_client::Error> {
    if let Ok(id) = text.parse::<ArtistId>() {
        return Ok(HistoryArtistParams {
            artist_id: Some(id),
            key: None,
        });
    }
    match named(client, ListKind::Artists, text).await? {
        Named::One(Target::Artist(id)) => Ok(HistoryArtistParams {
            artist_id: Some(id),
            key: None,
        }),
        _ => Ok(HistoryArtistParams {
            artist_id: None,
            key: Some(text.to_owned()),
        }),
    }
}

/// Resolves optional `--artist` / `--album` / `--song` flags into a
/// [`HistorySubject`].
async fn resolve_subject(
    client: &Client,
    args: &SubjectArgs,
) -> Result<Option<HistorySubject>, Error> {
    if let Some(artist) = args.artist.as_deref() {
        let resolved = resolve_artist_ref(client, artist).await?;
        return Ok(Some(HistorySubject::Artist {
            artist_id: resolved.artist_id,
            key: resolved.key,
        }));
    }
    if let Some(album) = args.album.as_deref() {
        if let Some((akey, key)) = album.split_once("::") {
            return Ok(Some(HistorySubject::Album {
                album: None,
                artist_key: Some(akey.to_owned()),
                key: Some(key.to_owned()),
            }));
        }
        return match named(client, ListKind::Albums, album).await? {
            Named::One(Target::Album(album_ref)) => Ok(Some(HistorySubject::Album {
                album: Some(album_ref),
                artist_key: None,
                key: None,
            })),
            _ => Err(Error::Nothing(
                "that names no one album: pass its ID or artistKey::albumKey",
            )),
        };
    }
    if let Some(song) = args.song.as_deref() {
        if let Ok(id) = song.parse::<RecordingId>() {
            return Ok(Some(HistorySubject::Song {
                recording_id: Some(id),
                artist_key: None,
                title_key: None,
            }));
        }
        if let Some((akey, tkey)) = song.split_once("::") {
            return Ok(Some(HistorySubject::Song {
                recording_id: None,
                artist_key: Some(akey.to_owned()),
                title_key: Some(tkey.to_owned()),
            }));
        }
        return Err(Error::Nothing(
            "name a song by its recordingId or as artistKey::titleKey",
        ));
    }
    Ok(None)
}

fn parse_cursor(raw: &str) -> Result<PlayCursor, Error> {
    let Some((at, id)) = raw.split_once(':') else {
        return Err(Error::Nothing(
            "a cursor is written <at_ms>:<play_id> or undated:<play_id>",
        ));
    };
    let played_at_ms = if at == "undated" {
        None
    } else {
        Some(
            at.parse::<i64>()
                .map_err(|_| Error::Nothing("invalid cursor timestamp"))?,
        )
    };
    let play_id: PlayId = id
        .parse()
        .map_err(|_| Error::Nothing("invalid cursor PlayId"))?;
    Ok(PlayCursor {
        played_at_ms,
        play_id,
    })
}

fn format_cursor(cursor: &PlayCursor) -> String {
    match cursor.played_at_ms {
        Some(at) => format!("{at}:{}", cursor.play_id),
        None => format!("undated:{}", cursor.play_id),
    }
}

/// Builds a shared [`HistoryScope`] from CLI time and subject flags, returning
/// `None` when nothing is filtered (preserving compatibility with v18/v19 hubs).
async fn build_scope(
    client: &Client,
    when_args: &WhenArgs,
    time_of_week: Option<TimeOfWeek>,
    subject_args: &SubjectArgs,
) -> Result<Option<HistoryScope>, Error> {
    let subject = resolve_subject(client, subject_args).await?;
    let scope = HistoryScope {
        from_date: when_args.from.clone(),
        to_date: when_args.to.clone(),
        time_of_week,
        subject,
    };
    Ok((!scope.is_empty()).then_some(scope))
}

/// What `history artists`, `history albums`, and `history songs` ask for.
async fn heard_params(
    client: &Client,
    args: &HeardArgs,
    time_of_week: Option<TimeOfWeek>,
) -> Result<HeardListParams, Error> {
    let scope = build_scope(client, &args.when, time_of_week, &args.subject).await?;
    let filter = match args.filter.as_deref() {
        Some("new") => Some(HeardFilter::New),
        Some("came-back") => Some(HeardFilter::CameBack),
        Some("only-then") => Some(HeardFilter::OnlyThen),
        Some("gone-quiet") => Some(HeardFilter::GoneQuiet),
        _ => None,
    };
    let series_by = match args.series_by.as_deref() {
        Some("year") => Some(SpanGranularity::Year),
        Some("month") => Some(SpanGranularity::Month),
        Some("day") => Some(SpanGranularity::Day),
        Some("day-hour") => Some(SpanGranularity::DayHour),
        Some("hour") => Some(SpanGranularity::Hour),
        _ => None,
    };
    Ok(HeardListParams {
        order: Some(match args.by.as_deref() {
            Some("first") => HeardOrder::First,
            Some("last") => HeardOrder::Last,
            Some("days") => HeardOrder::Days,
            _ => HeardOrder::Plays,
        }),
        limit: args.limit,
        offset: args.offset,
        scope,
        filter,
        series_by,
    })
}

/// The years an artist or an album was heard over, as `2014–2026`, or one
/// year.
fn years(heard: &Heard) -> String {
    let year = |date: &Option<String>| {
        date.as_deref()
            .and_then(|date| date.get(..4))
            .map(str::to_owned)
    };
    match (
        year(&heard.first_played_date),
        year(&heard.last_played_date),
    ) {
        (Some(first), Some(last)) if first == last => first,
        (Some(first), Some(last)) => format!("{first}\u{2013}{last}"),
        (one, other) => one.or(other).unwrap_or_default(),
    }
}

/// Rows of names, plays and years, the names padded to one width, with an
/// optional indented sub-line under each row.
fn heard_rows(
    rows: &[(String, &Heard, Option<String>)],
    total: u64,
    kind: &str,
    filtered: bool,
) -> String {
    if rows.is_empty() {
        return if filtered {
            "Nothing matched.\n"
        } else {
            "Nothing heard yet.\n"
        }
        .to_owned();
    }
    let names: Vec<String> = rows
        .iter()
        .map(|(name, _, _)| server::safe_text(name))
        .collect();
    let width = names
        .iter()
        .map(|name| server::display_width(name))
        .max()
        .unwrap_or(0);
    let plays = rows
        .iter()
        .map(|(_, heard, _)| heard.plays.to_string().len())
        .max()
        .unwrap_or(0);
    let days_w = rows
        .iter()
        .filter_map(|(_, heard, _)| heard.days.filter(|&d| d > 0))
        .map(|d| d.to_string().len())
        .max()
        .unwrap_or(0);
    let mut text = String::new();
    for (name, (_, heard, detail)) in names.iter().zip(rows) {
        let days = if days_w == 0 {
            String::new()
        } else if let Some(d) = heard.days.filter(|&d| d > 0) {
            format!("  {:>days_w$}d", d)
        } else {
            format!("  {:>days_w$} ", "")
        };
        let line = format!(
            "{}  {:>plays$}{days}  {}",
            server::pad_right(name, width),
            heard.plays,
            years(heard)
        );
        text.push_str(line.trim_end());
        text.push('\n');
        if let Some(detail) = detail {
            text.push_str(detail);
            text.push('\n');
        }
    }
    if total > rows.len() as u64 {
        text.push_str(&format!("{} of {total} {kind}\n", rows.len()));
    }
    text
}

fn is_filtered(args: &HeardArgs) -> bool {
    args.subject.artist.is_some()
        || args.subject.album.is_some()
        || args.subject.song.is_some()
        || args.when.from.is_some()
        || args.when.to.is_some()
        || args.when.weekdays.is_some()
        || args.when.hours.is_some()
        || args.filter.is_some()
}

fn render_artists(heard: &HeardArtists, filtered: bool) -> String {
    let rows: Vec<_> = heard
        .artists
        .iter()
        .map(|artist| (artist.name.clone(), &artist.heard, None))
        .collect();
    heard_rows(&rows, heard.total, "artists", filtered)
}

fn render_albums(heard: &HeardAlbums, filtered: bool) -> String {
    let rows: Vec<_> = heard
        .albums
        .iter()
        .map(|album| {
            (
                format!("{} \u{2014} {}", album.name, album.artist_name),
                &album.heard,
                None,
            )
        })
        .collect();
    heard_rows(&rows, heard.total, "albums", filtered)
}

fn render_songs(heard: &HeardSongs, filtered: bool) -> String {
    let rows: Vec<_> = heard
        .songs
        .iter()
        .map(|song| {
            let label = if song.artist_name.is_empty() {
                song.title.clone()
            } else {
                format!("{} \u{2014} {}", song.title, song.artist_name)
            };
            let detail = (song.albums.len() > 1).then(|| {
                let sources: Vec<String> = song
                    .albums
                    .iter()
                    .map(|a| format!("{} ({})", a.name, a.plays))
                    .collect();
                format!("    on: {}", sources.join(", "))
            });
            (label, &song.heard, detail)
        })
        .collect();
    heard_rows(&rows, heard.total, "songs", filtered)
}

fn render_neighbors(found: &NeighborSongs) -> String {
    let heard: Vec<Heard> = found
        .songs
        .iter()
        .map(|song| Heard {
            plays: song.transitions,
            first_played_date: song.first_transition_date.clone(),
            last_played_date: song.last_transition_date.clone(),
            days: Some(song.days),
            ..Heard::default()
        })
        .collect();
    let rows: Vec<_> = found
        .songs
        .iter()
        .zip(&heard)
        .map(|(song, h)| {
            let label = if song.artist_name.is_empty() {
                song.title.clone()
            } else {
                format!("{} \u{2014} {}", song.title, song.artist_name)
            };
            (label, h, None)
        })
        .collect();
    heard_rows(&rows, found.total, "songs", true)
}

fn render_search_heading(label: &str, shown: usize, total: u64) -> String {
    if total > shown as u64 {
        format!("{label} ({shown} of {total})\n")
    } else {
        format!("{label}\n")
    }
}

fn render_search(found: &HistorySearchResults) -> String {
    if found.artists.is_empty() && found.albums.is_empty() && found.songs.is_empty() {
        return "No matching heard music.\n".to_owned();
    }
    let mut text = String::new();
    if !found.artists.is_empty() {
        text.push_str(&render_search_heading(
            "Artists",
            found.artists.len(),
            found.totals.artists,
        ));
        for a in &found.artists {
            text.push_str(&format!(
                "  {} ({} plays)\n",
                server::safe_text(&a.name),
                a.heard.plays,
            ));
        }
    }
    if !found.albums.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&render_search_heading(
            "Albums",
            found.albums.len(),
            found.totals.albums,
        ));
        for a in &found.albums {
            text.push_str(&format!(
                "  {} — {} ({} plays)\n",
                server::safe_text(&a.name),
                server::safe_text(&a.artist_name),
                a.heard.plays,
            ));
        }
    }
    if !found.songs.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&render_search_heading(
            "Songs",
            found.songs.len(),
            found.totals.songs,
        ));
        for s in &found.songs {
            if s.artist_name.is_empty() {
                text.push_str(&format!(
                    "  {} ({} plays)\n",
                    server::safe_text(&s.title),
                    s.heard.plays,
                ));
            } else {
                text.push_str(&format!(
                    "  {} — {} ({} plays)\n",
                    server::safe_text(&s.title),
                    server::safe_text(&s.artist_name),
                    s.heard.plays,
                ));
            }
        }
    }
    text
}

fn render_span(span: &HistorySpan) -> String {
    let mut prefix = String::new();
    if let Some(about) = &span.about {
        let mut about_lines = vec![("Subject", server::safe_text(&about.name))];
        if let Some(artist) = &about.artist_name {
            about_lines.push(("Artist", server::safe_text(artist)));
        }
        if let Some(album) = &about.album_name {
            about_lines.push(("Album", server::safe_text(album)));
        }
        prefix = server::facts(&about_lines);
    }
    if span.plays == 0 {
        let mut adj = Vec::new();
        if let Some(prev) = &span.previous_date {
            adj.push(("Previous day", prev.clone()));
        }
        if let Some(next) = &span.next_date {
            adj.push(("Next day", next.clone()));
        }
        let suffix = if adj.is_empty() {
            String::new()
        } else {
            server::facts(&adj)
        };
        return format!("{prefix}No plays in this span.\n{suffix}");
    }
    let mut lines = vec![
        ("Plays", span.plays.to_string()),
        ("Listening days", span.days.to_string()),
    ];
    if let Some(first) = &span.first_played_date {
        lines.push(("First played", first.clone()));
    }
    if let Some(last) = &span.last_played_date {
        lines.push(("Last played", last.clone()));
    }
    if let Some(prev) = &span.previous_date {
        lines.push(("Previous day", prev.clone()));
    }
    if let Some(next) = &span.next_date {
        lines.push(("Next day", next.clone()));
    }
    if span.undated > 0 {
        lines.push(("Undated", span.undated.to_string()));
    }
    let mut text = format!("{prefix}{}", server::facts(&lines));
    if !span.buckets.is_empty() {
        push_bars(
            &mut text,
            span.buckets.iter().map(|b| (b.period.clone(), b.plays)),
        );
        if span.buckets.iter().any(|b| b.top.is_some()) {
            text.push_str("\nTop per bucket\n");
            for b in &span.buckets {
                let Some(top) = b.top.as_deref() else {
                    continue;
                };
                let summary: Vec<String> = top
                    .iter()
                    .map(|item| {
                        let name = server::safe_text(&item.name);
                        match &item.artist_name {
                            Some(artist) => format!(
                                "{name} \u{2014} {} ({})",
                                server::safe_text(artist),
                                item.plays
                            ),
                            None => format!("{name} ({})", item.plays),
                        }
                    })
                    .collect();
                text.push_str(&format!(
                    "  {} ({}d): {}\n",
                    b.period,
                    b.days,
                    if summary.is_empty() {
                        "(none)".to_owned()
                    } else {
                        summary.join(", ")
                    }
                ));
            }
        }
    }
    if !span.series.is_empty() {
        text.push_str("\nBreakdown\n");
        for item in &span.series {
            text.push_str(&format!("  {:<40} {:>6}\n", item.name, item.plays));
        }
    }
    text
}

fn render_plays(result: &HistoryPlays) -> String {
    if result.plays.is_empty() {
        return "No plays matched.\n".to_owned();
    }
    let mut text = String::new();
    let mut last_session: Option<Option<PlayId>> = None;
    for (idx, entry) in result.plays.iter().enumerate() {
        let new_session = entry.session_start || last_session != Some(entry.session_start_play_id);
        if new_session {
            if idx > 0 {
                text.push('\n');
            }
            text.push_str("--- session ---\n");
            last_session = Some(entry.session_start_play_id);
        }
        text.push_str(&render_play(&entry.play));
    }
    if let Some(older) = &result.older {
        text.push_str(&format!("Older: {}\n", format_cursor(older)));
    }
    if let Some(newer) = &result.newer {
        text.push_str(&format!("Newer: {}\n", format_cursor(newer)));
    }
    text
}

fn render_sessions(result: &HistorySessions) -> String {
    if result.sessions.is_empty() {
        let mut text = "No sessions matched.\n".to_owned();
        if let Some(older) = &result.older {
            text.push_str(&format!("Older: {}\n", format_cursor(older)));
        }
        if let Some(newer) = &result.newer {
            text.push_str(&format!("Newer: {}\n", format_cursor(newer)));
        }
        return text;
    }
    let mut text = String::new();
    for (idx, session) in result.sessions.iter().enumerate() {
        if idx > 0 {
            text.push('\n');
        }
        let mut header = match session.play_count {
            Some(n) => format!("--- session ({n} plays"),
            None => "--- session (long".to_owned(),
        };
        if let Some(m) = session.matched_count {
            header.push_str(&format!(", {m} matched"));
        }
        header.push_str(") ---\n");
        text.push_str(&header);
        match session.omitted_before {
            Some(0) => {}
            Some(gap) => text.push_str(&format!("  ... {gap} more ...\n")),
            None => text.push_str("  ... more earlier ...\n"),
        }
        for entry in &session.plays {
            if let Some(gap) = entry.omitted_before {
                text.push_str(&format!("  ... {gap} more ...\n"));
            }
            if let Some(matched) = entry.matched {
                text.push_str(if matched { "* " } else { "  " });
            }
            text.push_str(&render_play(&entry.play.play));
        }
        match session.omitted_after {
            Some(0) => {}
            Some(gap) => text.push_str(&format!("  ... {gap} more ...\n")),
            None => text.push_str("  ... more later ...\n"),
        }
    }
    if let Some(older) = &result.older {
        text.push_str(&format!("Older: {}\n", format_cursor(older)));
    }
    if let Some(newer) = &result.newer {
        text.push_str(&format!("Newer: {}\n", format_cursor(newer)));
    }
    text
}

fn render_session_page(result: &HistorySessionPage) -> String {
    if result.plays.is_empty() {
        return "No plays in session page.\n".to_owned();
    }
    let mut text = String::new();
    let mut header = match result.play_count {
        Some(n) => format!("--- session ({n} plays"),
        None => "--- session (page".to_owned(),
    };
    if let Some(m) = result.matched_count {
        header.push_str(&format!(", {m} matched"));
    }
    header.push_str(") ---\n");
    text.push_str(&header);
    for entry in &result.plays {
        if let Some(matched) = entry.matched {
            text.push_str(if matched { "* " } else { "  " });
        }
        text.push_str(&render_play(&entry.play.play));
    }
    if let Some(older) = result.older_play_id {
        text.push_str(&format!("Older: {older}\n"));
    }
    if let Some(newer) = result.newer_play_id {
        text.push_str(&format!("Newer: {newer}\n"));
    }
    text
}

/// What a page says of an artist or an album, named by ID or by name.
fn history_of(
    args: &OfArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
    album: bool,
) -> Result<(), Error> {
    let kind = if album {
        ListKind::Albums
    } else {
        ListKind::Artists
    };
    let answer = server::ask(&args.server, env, async |client| {
        let target = match named(client, kind, &args.name).await? {
            Named::One(target) => target,
            Named::Choose(choices) => return Ok(Err(choices)),
        };
        match target {
            Target::Artist(artist_id) => client
                .call::<HistoryArtist>(&HistoryArtistParams {
                    artist_id: Some(artist_id),
                    key: None,
                })
                .await
                .map(Ok),
            Target::Album(album) => client
                .call::<HistoryAlbum>(&HistoryAlbumParams {
                    album: Some(album),
                    ..HistoryAlbumParams::default()
                })
                .await
                .map(Ok),
        }
    })?;
    match answer {
        Ok(of) => server::print(&args.server, out, &of, render_of),
        Err(choices) => {
            let rows: Vec<_> = choices
                .iter()
                .map(|(id, label)| serde_json::json!({"id": id.to_string(), "label": label}))
                .collect();
            let text: String = choices
                .iter()
                .map(|(id, label)| format!("{id}  {}\n", server::safe_text(label)))
                .collect();
            server::print(
                &args.server,
                out,
                &serde_json::json!({"choices": rows}),
                |_| text,
            )?;
            Err(Error::Nothing(if album {
                "that names no one album: name it by one of these IDs"
            } else {
                "that names no one artist: name them by one of these IDs"
            }))
        }
    }
}

/// `history time-zones`: lists the zones, or adds or clears them.
fn time_zones(args: &TimeZonesArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    match &args.command {
        None => {
            let found = server::ask(&args.server, env, async |client| {
                client.call::<HistoryTimeZones>(&NoParams {}).await
            })?;
            server::print(&args.server, out, &found, render_zones)
        }
        Some(ZoneCommand::Add(add)) => {
            let period = TimeZonePeriod {
                zone_name: add.zone.clone(),
                from_date: add.from.clone(),
                until_date: add.until.clone(),
            };
            set_zones(&add.server, env, out, |mut periods| {
                periods.push(period);
                periods
            })
        }
        Some(ZoneCommand::Clear(clear)) => set_zones(clear, env, out, |_| Vec::new()),
    }
}

/// Makes `periods` the zones, and prints them as they now are.
fn set_zones(
    args: &ServerArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
    change: impl FnOnce(Vec<TimeZonePeriod>) -> Vec<TimeZonePeriod>,
) -> Result<(), Error> {
    let (set, zones) = server::ask(args, env, async |client| {
        let now = client.call::<HistoryTimeZones>(&NoParams {}).await?;
        let set = client
            .call::<HistorySetTimeZones>(&SetTimeZonesParams {
                command_id: (ritornel_client::idempotency_key()?).into(),
                expected_revision: Some(now.revision),
                periods: change(now.periods),
            })
            .await?;
        Ok((set, client.call::<HistoryTimeZones>(&NoParams {}).await?))
    })?;
    server::print(args, out, &set, |set| {
        format!(
            "{}{} plays dated again.\n",
            render_zones(&zones),
            set.changed
        )
    })
}

const V20_FILTERS_MSG: &str =
    "server does not support history period filters or days ordering (requires contract 20)";

fn uses_v20_heard_args(args: &HeardArgs, time_of_week: &Option<TimeOfWeek>) -> bool {
    args.when.from.is_some()
        || args.when.to.is_some()
        || args.subject.artist.is_some()
        || args.subject.album.is_some()
        || args.subject.song.is_some()
        || time_of_week.is_some()
        || args.by.as_deref() == Some("days")
        || args.filter.is_some()
        || args.series_by.is_some()
}

/// Refuses a `--limit` that the server would, before a server is looked for.
fn check_limit(limit: Option<u32>, most: u32, refusal: &'static str) -> Result<(), Error> {
    if limit.is_none_or(|limit| (1..=most).contains(&limit)) {
        Ok(())
    } else {
        Err(Error::Usage(refusal))
    }
}

fn require_method<M: ritornel_client::contract::Method>(
    client: &Client,
    what: &'static str,
) -> Result<(), Error> {
    if client.can::<M>() {
        Ok(())
    } else {
        Err(Error::Nothing(what))
    }
}

pub(crate) fn history(
    args: &HistoryArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match &args.command {
        None => {
            let params = HistoryRecentParams {
                limit: args.limit,
                before: None,
            };
            let recent = server::ask(&args.server, env, async |client| {
                client.call::<HistoryRecent>(&params).await
            })?;
            server::print(&args.server, out, &recent, render_recent)
        }
        Some(HistoryCommand::Artist(of)) => history_of(of, env, out, false),
        Some(HistoryCommand::Album(of)) => history_of(of, env, out, true),
        Some(HistoryCommand::Artists(args)) => {
            let when = parse_when_args(&args.when)?;
            let needs_v20 = uses_v20_heard_args(args, &when);
            let found = server::ask(&args.server, env, async |client| {
                if needs_v20
                    && let Err(err) = require_method::<HistorySongs>(client, V20_FILTERS_MSG)
                {
                    return Ok(Err(err));
                }
                let params = match heard_params(client, args, when).await {
                    Ok(p) => p,
                    Err(err) => return Ok(Err(err)),
                };
                client.call::<HistoryArtists>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, |f| {
                render_artists(f, is_filtered(args))
            })
        }
        Some(HistoryCommand::Albums(args)) => {
            let when = parse_when_args(&args.when)?;
            let needs_v20 = uses_v20_heard_args(args, &when);
            let found = server::ask(&args.server, env, async |client| {
                if needs_v20
                    && let Err(err) = require_method::<HistorySongs>(client, V20_FILTERS_MSG)
                {
                    return Ok(Err(err));
                }
                let params = match heard_params(client, args, when).await {
                    Ok(p) => p,
                    Err(err) => return Ok(Err(err)),
                };
                client.call::<HistoryAlbums>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, |f| {
                render_albums(f, is_filtered(args))
            })
        }
        Some(HistoryCommand::Songs(args)) => {
            check_limit(args.limit, MAX_SONGS, "--limit must be between 1 and 500")?;
            let when = parse_when_args(&args.when)?;
            let found = server::ask(&args.server, env, async |client| {
                if let Err(err) = require_method::<HistorySongs>(
                    client,
                    "server does not support history.songs (requires contract 20)",
                ) {
                    return Ok(Err(err));
                }
                let params = match heard_params(client, args, when).await {
                    Ok(p) => p,
                    Err(err) => return Ok(Err(err)),
                };
                client.call::<HistorySongs>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, |f| {
                render_songs(f, is_filtered(args))
            })
        }
        Some(HistoryCommand::Span(args)) => {
            let when = parse_when_args(&args.when)?;
            let by = match args.by.as_deref() {
                Some("year") => SpanGranularity::Year,
                Some("day") => SpanGranularity::Day,
                Some("day-hour") => SpanGranularity::DayHour,
                Some("hour") => SpanGranularity::Hour,
                _ => SpanGranularity::Month,
            };
            let top = match args.top.as_deref() {
                Some("artists") => Some(SpanTopKind::Artists),
                Some("albums") => Some(SpanTopKind::Albums),
                Some("songs") => Some(SpanTopKind::Songs),
                _ => None,
            }
            .map(|kind| SpanTopParams {
                kind,
                limit: args.top_limit,
            });
            let layers = match args.layers.as_deref() {
                Some("artist-first-played-year") => Some(SpanLayers::ArtistFirstPlayedYear),
                Some("albums") => Some(SpanLayers::Albums),
                Some("songs") => Some(SpanLayers::Songs),
                _ => None,
            };
            let found = server::ask(&args.server, env, async |client| {
                if let Err(err) = require_method::<HistorySpanCall>(
                    client,
                    "server does not support history.span (requires contract 20)",
                ) {
                    return Ok(Err(err));
                }
                let scope = match build_scope(client, &args.when, when, &args.subject).await {
                    Ok(s) => s,
                    Err(err) => return Ok(Err(err)),
                };
                let params = HistorySpanParams {
                    scope,
                    by,
                    top,
                    layers,
                };
                client.call::<HistorySpanCall>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, render_span)
        }
        Some(HistoryCommand::Plays(args)) => {
            check_limit(args.limit, MAX_PLAYS, "--limit must be between 1 and 500")?;
            let when = parse_when_args(&args.when)?;
            let around_play_id = args
                .around
                .as_deref()
                .map(|raw| {
                    raw.parse::<PlayId>()
                        .map_err(|_| Error::Nothing("around must be a valid PlayId"))
                })
                .transpose()?;
            let before = args.before.as_deref().map(parse_cursor).transpose()?;
            let after = args.after.as_deref().map(parse_cursor).transpose()?;
            let found = server::ask(&args.server, env, async |client| {
                if let Err(err) = require_method::<HistoryPlaysCall>(
                    client,
                    "server does not support history.plays (requires contract 20)",
                ) {
                    return Ok(Err(err));
                }
                let scope = match build_scope(client, &args.when, when, &args.subject).await {
                    Ok(s) => s,
                    Err(err) => return Ok(Err(err)),
                };
                let params = HistoryPlaysParams {
                    around_play_id,
                    scope,
                    before,
                    after,
                    limit: args.limit,
                };
                client.call::<HistoryPlaysCall>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, render_plays)
        }
        Some(HistoryCommand::Sessions(args)) => {
            check_limit(args.limit, MAX_SESSIONS, "--limit must be between 1 and 50")?;
            let when = parse_when_args(&args.when)?;
            let around_play_id = args
                .around
                .as_deref()
                .map(|raw| {
                    raw.parse::<PlayId>()
                        .map_err(|_| Error::Nothing("around must be a valid PlayId"))
                })
                .transpose()?;
            let before = args.before.as_deref().map(parse_cursor).transpose()?;
            let after = args.after.as_deref().map(parse_cursor).transpose()?;
            let found = server::ask(&args.server, env, async |client| {
                if let Err(err) = require_method::<HistorySessionsCall>(
                    client,
                    "server does not support history.sessions (requires contract 20)",
                ) {
                    return Ok(Err(err));
                }
                let scope = match build_scope(client, &args.when, when, &args.subject).await {
                    Ok(s) => s,
                    Err(err) => return Ok(Err(err)),
                };
                let params = HistorySessionsParams {
                    scope,
                    around_play_id,
                    before,
                    after,
                    limit: args.limit,
                };
                client.call::<HistorySessionsCall>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, render_sessions)
        }
        Some(HistoryCommand::Session(args)) => {
            check_limit(args.limit, MAX_PLAYS, "--limit must be between 1 and 500")?;
            let play_id = args
                .play_id
                .as_deref()
                .map(|raw| {
                    raw.parse::<PlayId>()
                        .map_err(|_| Error::Nothing("play_id must be a valid PlayId"))
                })
                .transpose()?;
            let before_play_id = args
                .before
                .as_deref()
                .map(|raw| {
                    raw.parse::<PlayId>()
                        .map_err(|_| Error::Nothing("--before must be a valid PlayId"))
                })
                .transpose()?;
            let after_play_id = args
                .after
                .as_deref()
                .map(|raw| {
                    raw.parse::<PlayId>()
                        .map_err(|_| Error::Nothing("--after must be a valid PlayId"))
                })
                .transpose()?;
            let until_play_id = args
                .until
                .as_deref()
                .map(|raw| {
                    raw.parse::<PlayId>()
                        .map_err(|_| Error::Nothing("--until must be a valid PlayId"))
                })
                .transpose()?;
            if play_id.is_none() && before_play_id.is_none() && after_play_id.is_none() {
                return Err(Error::Nothing("give a play_id or --before / --after"));
            }
            let found = server::ask(&args.server, env, async |client| {
                if let Err(err) = require_method::<HistorySessionCall>(
                    client,
                    "server does not support history.session (requires contract 20)",
                ) {
                    return Ok(Err(err));
                }
                let subject = match resolve_subject(client, &args.subject).await {
                    Ok(s) => s,
                    Err(err) => return Ok(Err(err)),
                };
                let params = HistorySessionParams {
                    play_id,
                    subject,
                    before_play_id,
                    after_play_id,
                    until_play_id,
                    limit: args.limit,
                };
                client.call::<HistorySessionCall>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, render_session_page)
        }
        Some(HistoryCommand::Neighbors(args)) => {
            check_limit(args.limit, MAX_SONGS, "--limit must be between 1 and 500")?;
            let time_of_week = parse_when_args(&args.when)?;
            let direction = match args.direction.as_str() {
                "previous" => NeighborDirection::Previous,
                _ => NeighborDirection::Next,
            };
            let order = Some(match args.by.as_deref() {
                Some("first") => NeighborOrder::First,
                Some("last") => NeighborOrder::Last,
                Some("days") => NeighborOrder::Days,
                _ => NeighborOrder::Transitions,
            });
            let subject_args = SubjectArgs {
                song: Some(args.song.clone()),
                ..SubjectArgs::default()
            };
            let found = server::ask(&args.server, env, async |client| {
                if let Err(err) = require_method::<HistoryNeighbors>(
                    client,
                    "server does not support history.neighbors (requires contract 20)",
                ) {
                    return Ok(Err(err));
                }
                let subject = match resolve_subject(client, &subject_args).await {
                    Ok(s) => s,
                    Err(err) => return Ok(Err(err)),
                };
                let params = HistoryNeighborsParams {
                    scope: HistoryScope {
                        from_date: args.when.from.clone(),
                        to_date: args.when.to.clone(),
                        time_of_week,
                        subject,
                    },
                    direction,
                    order,
                    limit: args.limit,
                    offset: args.offset,
                };
                client.call::<HistoryNeighbors>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, render_neighbors)
        }
        Some(HistoryCommand::Search(args)) => {
            check_limit(
                args.limit,
                MAX_HISTORY_SEARCH,
                "--limit must be between 1 and 20",
            )?;
            let time_of_week = parse_when_args(&args.when)?;
            let scope =
                if args.when.from.is_some() || args.when.to.is_some() || time_of_week.is_some() {
                    Some(HistoryScope {
                        from_date: args.when.from.clone(),
                        to_date: args.when.to.clone(),
                        time_of_week,
                        subject: None,
                    })
                } else {
                    None
                };
            let params = HistorySearchParams {
                query: args.query.clone(),
                scope,
                limit: args.limit,
            };
            let found = server::ask(&args.server, env, async |client| {
                if let Err(err) = require_method::<HistorySearch>(
                    client,
                    "server does not support history.search (requires contract 20)",
                ) {
                    return Ok(Err(err));
                }
                client.call::<HistorySearch>(&params).await.map(Ok)
            })??;
            server::print(&args.server, out, &found, render_search)
        }
        Some(HistoryCommand::OnThisDay(day)) => {
            let params = OnThisDayParams {
                day: day.day.clone(),
            };
            let found = server::ask(&day.server, env, async |client| {
                client.call::<HistoryOnThisDay>(&params).await
            })?;
            server::print(&day.server, out, &found, render_day)
        }
        Some(HistoryCommand::TimeZones(zones)) => time_zones(zones, env, out),
        Some(HistoryCommand::Rebuild(rebuild)) => {
            let dry_run = rebuild.dry_run;
            let json = rebuild.server.json;
            // Rebuilding a large history takes as long as the history takes;
            // the WebSocket heartbeat detects a dead server.
            let rebuilt = server::ask_for(&rebuild.server, env, None, async |client| {
                let params = HistoryRebuildParams {
                    command_id: (ritornel_client::idempotency_key()?).into(),
                    dry_run,
                };
                await_rebuild(
                    client.call::<HistoryRebuild>(&params),
                    dry_run,
                    out,
                    json,
                    REBUILD_PROGRESS_EVERY,
                )
                .await
            })?;
            server::print(&rebuild.server, out, &rebuilt, render_rebuilt)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ritornel_client::contract::{Id, PlayId};
    use serde_json::{Value, json};

    #[test]
    fn history_shows_time_heard_or_the_source_of_the_play() {
        let dated = (Some(0), Some("1970-01-01"), "1970-01-01 00:00");
        let no_local_date = (Some(0), None, "(no local date) ");
        let undated = (None, None, "(undated)       ");
        for (basis, (at, date, when), played_ms, duration, heard) in [
            (
                "hub_age",
                dated,
                Some(65_000),
                Some(90_000),
                " 1:05 of 1:30 ",
            ),
            ("source_utc", no_local_date, None, None, "scrobbled     "),
            ("source_utc", dated, Some(65_000), None, " 1:05 of ?    "),
            ("device_wall", dated, None, Some(90_000), "on a player   "),
            ("device_offset", dated, None, Some(90_000), "on a player   "),
            ("none", undated, None, None, "on a player   "),
        ] {
            let play: Play = serde_json::from_value(json!({
                "playId": PlayId::from(Id::from_bytes([1; 16])),
                "playedAtMs": at, "localDate": date, "clockBasis": basis,
                "track": {"title": "Test track"}, "playedMs": played_ms,
                "durationMs": duration, "outcome": "listened", "counts": true,
                "excluded": false, "captures": [],
            }))
            .unwrap();
            assert_eq!(
                render_play(&play),
                format!("{when}  listened counts   {heard}  Test track\n"),
                "{basis}"
            );
        }
    }

    #[test]
    fn unknown_outcome_is_shown_escaped_and_kept_as_it_came() {
        let play: Play = serde_json::from_value(json!({
            "playId": PlayId::from(Id::from_bytes([1; 16])),
            "playedAtMs": 0, "localDate": "1970-01-01", "clockBasis": "hub_age",
            "track": {"title": "Test track"}, "outcome": "aban\u{1b}[2Jdoned", "counts": false,
            "excluded": false, "captures": [],
        }))
        .unwrap();
        let said = render_play(&play);
        assert!(said.contains("  aban\\u{1b}[2Jdoned "), "{said}");
        let mut out = Vec::new();
        server::write_output(true, &mut out, &play, render_play).unwrap();
        let kept: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(kept["outcome"], "aban\u{1b}[2Jdoned");
    }

    #[tokio::test]
    async fn an_exact_artist_on_the_second_page_wins() {
        let (outgoing, mut requests) = tokio::sync::mpsc::channel::<String>(2);
        let (replies, incoming) = tokio::sync::mpsc::channel(2);
        let client = Client::over_memory(outgoing, incoming);
        let wanted = Id::from_bytes([42; 16]);
        let artist = |name: &str, id: Id| {
            json!({
                "artistId": ArtistId::from(id),
                "name": name,
                "sortName": null,
                "albumCount": 0,
                "trackCount": 0,
                "imageId": null,
                "portrait": false,
            })
        };
        let serve = async {
            while let Some(text) = requests.recv().await {
                let call: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(call["method"].as_str(), Some("artists.list"));
                let offset = call["params"]["offset"].as_u64().unwrap();
                let result = if offset == 0 {
                    json!({
                        "items": vec![artist("A Partial Match", Id::from_bytes([1; 16])); 50],
                        "total": 51,
                        "offset": 0,
                        "libraryRevision": 1,
                        "catalogRevision": 1,
                    })
                } else {
                    assert_eq!(offset, 50);
                    json!({
                        "items": [artist("Match", wanted)],
                        "total": 51,
                        "offset": 50,
                        "libraryRevision": 1,
                        "catalogRevision": 1,
                    })
                };
                replies
                    .send(json!({"jsonrpc":"2.0","id":call["id"],"result":result}).to_string())
                    .await
                    .unwrap();
                if offset == 50 {
                    break;
                }
            }
        };
        let (found, ()) = tokio::join!(named(&client, ListKind::Artists, "Match"), serve);
        let found = found.unwrap();
        assert!(matches!(found, Named::One(Target::Artist(id)) if Id::from(id) == wanted));
    }

    #[test]
    fn elapsed_formats_seconds_and_minutes() {
        assert_eq!(format_elapsed(Duration::from_secs(0)), "0s");
        assert_eq!(format_elapsed(Duration::from_secs(5)), "5s");
        assert_eq!(format_elapsed(Duration::from_secs(59)), "59s");
        assert_eq!(format_elapsed(Duration::from_secs(60)), "1m 00s");
        assert_eq!(format_elapsed(Duration::from_secs(125)), "2m 05s");
    }

    /// Captures written bytes and fires `ready` once `need_lines` lines have been written.
    struct LineGate {
        buf: Vec<u8>,
        need_lines: usize,
        ready: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl Write for LineGate {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.buf.extend_from_slice(data);
            let lines = self.buf.iter().filter(|&&b| b == b'\n').count();
            if lines >= self.need_lines
                && let Some(tx) = self.ready.take()
            {
                let _ = tx.send(());
            }
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn rebuild_prints_elapsed_progress_and_suppresses_it_for_json() {
        for (dry_run, expected_prefix) in [
            (false, "Rebuilding history... ("),
            (true, "Checking history rebuild... ("),
        ] {
            let (outgoing, mut requests) = tokio::sync::mpsc::channel::<String>(2);
            let (replies, incoming) = tokio::sync::mpsc::channel(2);
            let client = Client::over_memory(outgoing, incoming).with_call_timeout(None);
            let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
            let mut out = LineGate {
                buf: Vec::new(),
                need_lines: 2,
                ready: Some(ready_tx),
            };
            let params = HistoryRebuildParams {
                command_id: Id::from_bytes([7; 16]).into(),
                dry_run,
            };
            let serve = async {
                let text = requests.recv().await.unwrap();
                let call: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(call["method"].as_str(), Some("history.rebuild"));
                ready_rx.await.unwrap();
                let result = json!({
                    "commandId": params.command_id,
                    "status": "done",
                    "dryRun": dry_run,
                    "before": 100,
                    "after": 100,
                    "changed": 3,
                });
                replies
                    .send(json!({"jsonrpc": "2.0", "id": call["id"], "result": result}).to_string())
                    .await
                    .unwrap();
            };
            let (rebuilt, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    await_rebuild(
                        client.call::<HistoryRebuild>(&params),
                        dry_run,
                        &mut out,
                        false,
                        Duration::from_millis(10),
                    ),
                    serve
                )
            })
            .await
            .expect("rebuild progress test timed out");
            let rebuilt = rebuilt.unwrap();
            assert_eq!(
                (rebuilt.before, rebuilt.after, rebuilt.changed),
                (100, 100, 3)
            );
            let printed = String::from_utf8(out.buf).unwrap();
            let lines: Vec<&str> = printed.lines().collect();
            assert!(lines.len() >= 2, "{printed}");
            for line in lines {
                assert!(line.starts_with(expected_prefix), "{line}");
                assert!(line.ends_with("s)"), "{line}");
            }
        }

        // JSON mode writes no progress lines even across multiple progress intervals.
        let mut json_out = Vec::new();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<u64>();
        let call = async move { Ok::<u64, ritornel_client::Error>(done_rx.await.unwrap()) };
        let release = async move {
            let mut ticks = tokio::time::interval(Duration::from_millis(10));
            ticks.tick().await;
            ticks.tick().await;
            ticks.tick().await;
            let _ = done_tx.send(42);
        };
        let (value, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                await_rebuild(call, false, &mut json_out, true, Duration::from_millis(5)),
                release
            )
        })
        .await
        .expect("json suppression test timed out");
        assert_eq!(value.unwrap(), 42);
        assert!(json_out.is_empty());
    }

    #[test]
    fn heard_rows_align_cjk_and_combining_marks_and_escape_controls() {
        let heard = Heard {
            plays: 12,
            days: None,
            first_played_date: Some("2024-01-01".to_owned()),
            last_played_date: Some("2026-05-01".to_owned()),
            ..Heard::default()
        };
        let rows = vec![
            ("山田花子".to_owned(), &heard, None),
            ("Cafe\u{0301}".to_owned(), &heard, None),
            ("Desk\x1b[31m\n".to_owned(), &heard, None),
        ];
        let rendered = heard_rows(&rows, 3, "artists", false);
        // Width of "Desk\u{1b}[31m\n" is 16; "山田花子" is 8 cols (+8 spaces);
        // "Cafe\u{0301}" is 4 cols (+12 spaces), plus the 2-space column gap.
        assert_eq!(
            rendered,
            "山田花子          12  2024\u{2013}2026\n\
             Cafe\u{0301}              12  2024\u{2013}2026\n\
             Desk\\u{1b}[31m\\n  12  2024\u{2013}2026\n"
        );
    }

    #[test]
    fn render_of_escapes_and_aligns_record_titles_by_display_width() {
        let tile_ref = |b: u8| AlbumRef::Release {
            id: Id::from_bytes([b; 16]).into(),
        };
        let of: HistoryOf = serde_json::from_value(json!({
            "libraryRevision": 1,
            "plays": 5,
            "lastYear": 5,
            "sentence": [{"text": "Five plays\x1b[2J", "strong": false}],
            "years": [],
            "records": [
                {
                    "ref": tile_ref(1),
                    "title": "東京",
                    "trackCount": 1,
                    "durationMs": 1000,
                    "versionCount": 1,
                    "plays": 3
                },
                {
                    "ref": tile_ref(2),
                    "title": "ABCD",
                    "trackCount": 1,
                    "durationMs": 1000,
                    "versionCount": 1,
                    "plays": 2
                },
                {
                    "ref": tile_ref(3),
                    "title": "Bad\u{202e}\nTitle",
                    "trackCount": 1,
                    "durationMs": 1000,
                    "versionCount": 1,
                    "plays": 1
                }
            ]
        }))
        .unwrap();
        let rendered = render_of(&of);
        assert!(rendered.starts_with("Five plays\\u{1b}[2J\n"), "{rendered}");
        assert!(!rendered.contains('\x1b'), "{rendered}");
        assert!(!rendered.contains('\u{202e}'), "{rendered}");
        let record_lines: Vec<&str> = rendered
            .lines()
            .skip_while(|line| *line != "Played most")
            .skip(1)
            .collect();
        // Both "東京" and "ABCD" occupy 4 columns and get 36 spaces inside the 40-col slot,
        // plus 1 separator space and 5 spaces from `{:>6}` before the single digit (42 total).
        assert_eq!(
            record_lines,
            vec![
                format!("  東京{}3", " ".repeat(42)),
                format!("  ABCD{}2", " ".repeat(42)),
                format!("  Bad\\u{{202e}}\\nTitle{}1", " ".repeat(28)),
            ]
        );
    }

    #[tokio::test]
    async fn v20_history_reads_are_gated_against_v19_hub_and_v19_forwarded_hub() {
        use ritornel_client::contract::{
            CONTRACT_VERSION, ClientKind, HelloParams, MIN_CONTRACT_VERSION,
        };

        async fn negotiate(descriptor: Value) -> Client {
            let (outgoing, mut requests) = tokio::sync::mpsc::channel::<String>(2);
            let (replies, incoming) = tokio::sync::mpsc::channel(2);
            let client = Client::over_memory(outgoing, incoming);
            let hello = HelloParams {
                presence: None,
                name: "ritornelctl-test".to_owned(),
                kind: ClientKind::Cli,
                version: "0.2.0".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            };
            let serve = async {
                let text = requests.recv().await.unwrap();
                let call: Value = serde_json::from_str(&text).unwrap();
                replies
                    .send(json!({"jsonrpc":"2.0","id":call["id"],"result":descriptor}).to_string())
                    .await
                    .unwrap();
            };
            let (res, ()) = tokio::join!(client.hello(&hello), serve);
            res.unwrap();
            client
        }

        // Direct v19 hub: v19 history.artists allowed, v20 methods refused.
        let v19_hub = negotiate(json!({
            "serverId": "server_11111111111111111111111111111111",
            "name": "old-hub",
            "role": "hub",
            "contractVersion": 19,
            "minContractVersion": 18,
            "capabilities": [],
            "limits": { "maxMessageBytes": 1024 },
            "permissions": ["library:read"],
            "tokenRole": "owner",
        }))
        .await;
        assert!(v19_hub.can::<HistoryArtists>());
        assert!(require_method::<HistorySongs>(&v19_hub, "v20").is_err());
        assert!(require_method::<HistorySpanCall>(&v19_hub, "v20").is_err());
        assert!(require_method::<HistoryPlaysCall>(&v19_hub, "v20").is_err());
        assert!(require_method::<HistorySessionsCall>(&v19_hub, "v20").is_err());
        assert!(require_method::<HistorySessionCall>(&v19_hub, "v20").is_err());
        assert!(require_method::<HistoryNeighbors>(&v19_hub, "v20").is_err());
        assert!(require_method::<HistorySearch>(&v19_hub, "v20").is_err());
        assert!(uses_v20_heard_args(
            &HeardArgs {
                filter: Some("new".to_owned()),
                ..HeardArgs::default()
            },
            &None,
        ));
        assert!(uses_v20_heard_args(
            &HeardArgs {
                series_by: Some("year".to_owned()),
                ..HeardArgs::default()
            },
            &None,
        ));

        // v20 satellite forwarding to a v19 hub: v20 history methods still refused.
        let sat_to_v19 = negotiate(json!({
            "serverId": "server_22222222222222222222222222222222",
            "name": "sat",
            "role": "satellite",
            "contractVersion": 20,
            "minContractVersion": 18,
            "capabilities": ["playback"],
            "limits": { "maxMessageBytes": 1024 },
            "permissions": ["library:read"],
            "tokenRole": "owner",
            "hubPermissions": ["library:read"],
            "hubContractVersion": 19,
            "hubMinContractVersion": 18,
            "hubCapabilities": [],
        }))
        .await;
        assert!(sat_to_v19.can::<HistoryArtists>());
        assert!(require_method::<HistorySongs>(&sat_to_v19, "v20").is_err());
        assert!(require_method::<HistorySpanCall>(&sat_to_v19, "v20").is_err());
        assert!(require_method::<HistoryPlaysCall>(&sat_to_v19, "v20").is_err());
        assert!(require_method::<HistorySessionsCall>(&sat_to_v19, "v20").is_err());
        assert!(require_method::<HistorySessionCall>(&sat_to_v19, "v20").is_err());

        // v20 hub: all v20 methods allowed.
        let v20_hub = negotiate(json!({
            "serverId": "server_33333333333333333333333333333333",
            "name": "new-hub",
            "role": "hub",
            "contractVersion": 20,
            "minContractVersion": 18,
            "capabilities": [],
            "limits": { "maxMessageBytes": 1024 },
            "permissions": ["library:read"],
            "tokenRole": "owner",
        }))
        .await;
        assert!(require_method::<HistorySongs>(&v20_hub, "v20").is_ok());
        assert!(require_method::<HistorySpanCall>(&v20_hub, "v20").is_ok());
        assert!(require_method::<HistoryPlaysCall>(&v20_hub, "v20").is_ok());
        assert!(require_method::<HistorySessionsCall>(&v20_hub, "v20").is_ok());
        assert!(require_method::<HistorySessionCall>(&v20_hub, "v20").is_ok());
        assert!(require_method::<HistoryNeighbors>(&v20_hub, "v20").is_ok());
        assert!(require_method::<HistorySearch>(&v20_hub, "v20").is_ok());
    }

    #[test]
    fn render_span_prints_previous_and_next_day() {
        let populated = HistorySpan {
            about: None,
            plays: 3,
            days: 1,
            first_played_date: Some("2025-01-02".to_owned()),
            last_played_date: Some("2025-01-02".to_owned()),
            today_date: "2026-11-15".to_owned(),
            previous_date: Some("2024-12-31".to_owned()),
            next_date: Some("2025-01-05".to_owned()),
            undated: 0,
            buckets: Vec::new(),
            series: Vec::new(),
            library_revision: 1,
        };
        let out = render_span(&populated);
        assert!(out.contains("Previous day"), "{out}");
        assert!(out.contains("2024-12-31"), "{out}");
        assert!(out.contains("Next day"), "{out}");
        assert!(out.contains("2025-01-05"), "{out}");

        let empty = HistorySpan {
            plays: 0,
            days: 0,
            first_played_date: None,
            last_played_date: None,
            ..populated
        };
        let empty_out = render_span(&empty);
        assert!(empty_out.contains("No plays in this span."), "{empty_out}");
        assert!(empty_out.contains("2024-12-31"), "{empty_out}");
        assert!(empty_out.contains("2025-01-05"), "{empty_out}");
    }
}
