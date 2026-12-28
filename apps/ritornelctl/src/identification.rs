//! `ritornelctl identification`: which album at an online service each release
//! was found or decided to be, and whether the hub looks albums up by itself.
//! See docs/internals/identification.md.

use std::io::Write;

use ritornel_client::contract::methods::{
    IdentificationChoose, IdentificationCompare, IdentificationListCall, IdentificationRefuse,
    IdentificationUndo,
};
use ritornel_client::contract::{
    ChooseMode, ComparedTrack, DecisionId, ExternalId, Identification, IdentificationChooseParams,
    IdentificationCompareParams, IdentificationList, IdentificationListParams,
    IdentificationOutcome, IdentificationRefuseParams, IdentificationUndoParams, MatchChosen,
    MatchComparisons, MatchRefused, MatchUndone, MatchedRelease, NamedId, ReleaseId,
    identification_reason,
};
use ritornel_client::{self as client, Client, local};
use serde::Serialize;

use crate::cli::{
    Error, IdentificationCommand, IdentificationListArgs, MatchArgs, ReplaceMatchArgs, ServerArgs,
    UndoMatchArgs,
};
use crate::server::{self, safe_or, safe_text};

pub(crate) fn identification(
    command: &IdentificationCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        IdentificationCommand::List(args) => list(args, env, out),
        IdentificationCommand::Compare { release, server } => {
            let params = IdentificationCompareParams {
                release_id: release_id(release)?,
            };
            let result = server::ask(server, env, async |client| {
                client.call::<IdentificationCompare>(&params).await
            })?;
            server::print(server, out, &result, comparisons)
        }
        IdentificationCommand::Accept(args) => accept(args, env, out),
        IdentificationCommand::Refuse(args) => refuse(args, env, out),
        IdentificationCommand::Replace(args) => replace(args, env, out),
        IdentificationCommand::Undo(args) => undo(args, env, out),
        IdentificationCommand::Lookups(args) => lookups(args, env, out),
    }
}

fn list(
    args: &IdentificationListArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let params = params(args)?;
    let list = server::ask(&args.server, env, async |client| {
        client.call::<IdentificationListCall>(&params).await
    })?;
    server::print(&args.server, out, &list, render)
}

fn params(args: &IdentificationListArgs) -> Result<IdentificationListParams, Error> {
    let release = |text: &Option<String>, what: &'static str| {
        let read = text.as_deref().map(str::parse::<ReleaseId>).transpose();
        read.map_err(|_| Error::Usage(what))
    };
    let outcome = args.outcome.as_deref().map(IdentificationOutcome::parse);
    if outcome.as_ref().is_some_and(|outcome| !outcome.is_known()) {
        return Err(Error::Usage(
            "--outcome is `attached`, `suggested`, `tie`, `nothing`, `chosen` or `pending`",
        ));
    }
    Ok(IdentificationListParams {
        release_id: release(&args.release, "--release needs a release ID")?,
        outcome,
        before_release_id: release(&args.before, "--before needs a release ID")?,
        limit: args.limit,
    })
}

fn release_id(text: &str) -> Result<ReleaseId, Error> {
    text.parse()
        .map_err(|_| Error::Usage("name the release by its ID, as `identification list` shows it"))
}

/// The row that is listed for a release.
async fn row(
    client: &mut Client,
    release_id: ReleaseId,
) -> Result<Option<Identification>, client::Error> {
    let params = IdentificationListParams {
        release_id: Some(release_id),
        ..Default::default()
    };
    let list = client.call::<IdentificationListCall>(&params).await?;
    Ok(list.identifications.into_iter().next())
}

const NO_RELEASE: Error = Error::Usage("the library has no such release");

/// Decides about the album that the command names, and about no other: the row
/// is read again here, and may show another by now than the listener saw.
fn decide<T: Serialize>(
    args: &MatchArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
    decide: impl AsyncFnOnce(&mut Client, Identification, NamedId) -> Result<T, client::Error>,
    render: impl FnOnce(ReleaseId, &T) -> String,
) -> Result<(), Error> {
    let release_id = release_id(&args.release)?;
    let done = server::ask(&args.server, env, async |client| {
        let Some(row) = row(client, release_id).await? else {
            return Ok(Err(NO_RELEASE));
        };
        match listed(&row, &args.id) {
            Ok(named) => decide(client, row, named).await.map(Ok),
            Err(why) => Ok(Err(why)),
        }
    })??;
    server::print(&args.server, out, &done, |done| render(release_id, done))
}

/// What a row shows under this ID, as its match or in its tie.
fn listed(row: &Identification, id: &str) -> Result<NamedId, Error> {
    let mut shown = row.matched.iter().chain(&row.tied);
    let named = shown.find_map(|of| of.id().filter(|of| of.value.eq_ignore_ascii_case(id)));
    let not_listed = "that album is not listed for the release now, so nothing was changed: see \
                      `ritornelctl identification list`";
    Ok(named.ok_or(Error::Usage(not_listed))?.clone().into())
}

fn accept(args: &MatchArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let accept = async |client: &mut Client, row: Identification, named| {
        let params = IdentificationChooseParams {
            command_id: client::idempotency_key()?.into(),
            release_id: row.release_id,
            seen: row.seen,
            named,
            mode: ChooseMode::Accept,
        };
        client.call::<IdentificationChoose>(&params).await
    };
    let render = |release, done: &MatchChosen| chosen(release, done, &args.server);
    decide(args, env, out, accept, render)
}

fn refuse(args: &MatchArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let refuse = async |client: &mut Client, row: Identification, named| {
        let params = IdentificationRefuseParams {
            command_id: client::idempotency_key()?.into(),
            release_id: row.release_id,
            seen: row.seen,
            named,
        };
        client.call::<IdentificationRefuse>(&params).await
    };
    let render = |release, done: &MatchRefused| refused(release, done, &args.server);
    decide(args, env, out, refuse, render)
}

fn replace(args: &ReplaceMatchArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let release_id = release_id(&args.release)?;
    let done = server::ask(&args.server, env, async |client| {
        let Some(row) = row(client, release_id).await? else {
            return Ok(None);
        };
        let params = IdentificationChooseParams {
            command_id: client::idempotency_key()?.into(),
            release_id,
            seen: row.seen,
            named: NamedId {
                scheme: "musicbrainz:release".to_owned(),
                value: args.edition.clone(),
            },
            mode: ChooseMode::LookUp,
        };
        client.call::<IdentificationChoose>(&params).await.map(Some)
    })?;
    let done = done.ok_or(NO_RELEASE)?;
    let render = |done: &MatchChosen| chosen(release_id, done, &args.server);
    server::print(&args.server, out, &done, render)
}

fn undo(args: &UndoMatchArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let decision_id: DecisionId = args.decision.parse().map_err(|_| {
        Error::Usage("name the decision by its ID, as `identification list` shows it")
    })?;
    let done = server::ask(&args.server, env, async |client| {
        let params = IdentificationUndoParams {
            command_id: client::idempotency_key()?.into(),
            decision_id,
        };
        client.call::<IdentificationUndo>(&params).await
    })?;
    server::print(&args.server, out, &done, undone)
}

fn undone(done: &MatchUndone) -> String {
    let title = safe_text(&done.title);
    format!(
        "Undid decision {} (\"{title}\").\n",
        done.undoes_decision_id
    )
}

fn chosen(release: ReleaseId, done: &MatchChosen, server: &ServerArgs) -> String {
    let mut text = format!("{release} is {} from now on.\n", named(&done.release));
    if let Some(misfit) = &done.misfit {
        text.push_str(&format!("It does not fit your files: {}.\n", why(misfit)));
    }
    text + &undo_with(done.decision_id, server)
}

fn refused(release: ReleaseId, done: &MatchRefused, server: &ServerArgs) -> String {
    let refused = named(&done.release);
    format!("{release} is not {refused}. It will not be found for these files again.\n")
        + &undo_with(done.decision_id, server)
}

/// The command that undoes a decision, on the server that made it.
pub(crate) fn undo_with(decision: DecisionId, server: &ServerArgs) -> String {
    let on = on_same(server);
    format!("Undo: ritornelctl identification undo {decision}{on}\n")
}

/// The command that refuses a release's match, by the ID that names it.
pub(crate) fn refuse_with(release: ReleaseId, id: &ExternalId, server: &ServerArgs) -> String {
    let (id, on) = (argument(&id.value), on_same(server));
    format!("ritornelctl identification refuse {release} {id}{on}")
}

/// What has a command ask the server that this one asked.
pub(crate) fn on_same(server: &ServerArgs) -> String {
    let dir = server.data_dir.as_ref();
    dir.map_or_else(String::new, |dir| {
        format!(" --data-dir {}", argument(&dir.display().to_string()))
    })
}

/// Text as one argument of a command, in quotes when it needs them.
fn argument(text: &str) -> String {
    let text = safe_text(text);
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "/._-:\\".contains(c);
    if !text.is_empty() && text.chars().all(is_plain) {
        text
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Why a release does not fit, in words for the reasons that are known here.
fn why(misfit: &str) -> String {
    let known = match misfit {
        "too_few_files" => "there are too few files to compare",
        "unknown_length" => "the length of a track is not known",
        "track_count" => "it has more or fewer tracks",
        "lengths" => "its tracks are longer or shorter",
        "titles" => "its tracks have other titles",
        "artist" => "it is by another artist",
        "album" => "it has another title",
        "version" => "one of them is a live album, a remix or the like",
        other => return safe_text(other),
    };
    known.to_owned()
}

/// Whether the hub looks albums up by itself.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Lookups {
    automatic_lookups: bool,
}

fn lookups(args: &ServerArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    // The list says so whatever is in it.
    let params = IdentificationListParams {
        limit: Some(1),
        ..Default::default()
    };
    let list = server::ask(args, env, async |client| {
        client.call::<IdentificationListCall>(&params).await
    })?;
    let lookups = Lookups {
        automatic_lookups: list.automatic_lookups,
    };
    server::print(args, out, &lookups, render_lookups)
}

fn render_lookups(of: &Lookups) -> String {
    let (state, what) = if of.automatic_lookups {
        (
            "on",
            "MusicBrainz is sent release IDs from tags, disc IDs, the track lengths of discs, and \
             the titles and artists of albums that those do not settle.",
        )
    } else {
        (
            "off",
            "No album is identified online, by itself or with `identification replace`.",
        )
    };
    let others =
        "`ritornelctl providers list` lists every service, those for credits and covers too.";
    format!("Identification lookups: {state}\n{what}\n{others}\n")
}

fn comparisons(of: &MatchComparisons) -> String {
    let track = |side: Option<&ComparedTrack>| {
        let Some(track) = side else {
            return "—".to_owned();
        };
        let length = track.length_ms.map_or_else(
            || "—".to_owned(),
            |ms| format!("{}:{:02}", ms / 60_000, ms / 1000 % 60),
        );
        format!(
            "{}.{} {} ({length})",
            track.disc,
            track.number,
            safe_text(&track.title)
        )
    };
    let mut text = String::new();
    if let Some(delta) = &of.near_delta {
        text.push_str(&format!("Closest release · {}\n", safe_text(delta)));
    } else if let Some(why) = of.explanation() {
        text.push_str(&format!("{why}\n"));
    }
    for comparison in &of.comparisons {
        text.push_str(&format!("{}\n", in_full(&comparison.candidate)));
        for row in &comparison.rows {
            let local = track(row.local.as_ref());
            let candidate = track(row.candidate.as_ref());
            text.push_str(&format!("    {local}  |  {candidate}\n"));
        }
    }
    if text.is_empty() {
        text.push_str("No saved candidates\n");
    }
    text
}

fn render(list: &IdentificationList) -> String {
    if list.identifications.is_empty() {
        return "Nothing is decided about any of these.\n".to_owned();
    }
    let mut text: String = list.identifications.iter().map(line).collect();
    if let Some(next) = list.next_release_id {
        text.push_str(&format!("\nMore with --before {next}\n"));
    }
    text
}

fn line(of: &Identification) -> String {
    let mut text = format!("{}  {}", of.release_id, safe_text(of.outcome.as_str()));
    if let Some(shown) = &of.release {
        text.push_str(&format!(
            "  {}",
            safe_or(shown.title.as_deref(), "Untitled")
        ));
        if let Some(artist) = &shown.artist {
            text.push_str(&format!(" by {}", safe_text(artist)));
        }
        if let Some(year) = shown.year {
            text.push_str(&format!(", {year}"));
        }
        text.push_str(&format!(", {}", tracks(shown.track_count)));
        if shown.missing_track_count > 0 {
            text.push_str(&format!(", {} of them missing", shown.missing_track_count));
        }
    }
    let why: Vec<String> = [&of.step, &of.reason]
        .into_iter()
        .flatten()
        .map(|word| safe_text(word))
        .collect();
    if !why.is_empty() {
        text.push_str(&format!("  ({})", why.join(", ")));
    }
    text.push('\n');
    if let Some(near) = &of.near {
        text.push_str(&format!(
            "    closest: {} · {}\n",
            in_full(&near.candidate),
            safe_text(&near.delta)
        ));
    }
    if of.outcome == IdentificationOutcome::Suggested
        && let Some(why) = of.reason.as_deref().and_then(identification_reason)
    {
        text.push_str(&format!("    {why}\n"));
    }
    if let Some(matched) = &of.matched {
        text.push_str(&format!("    match: {}\n", in_full(matched)));
    }
    for tied in &of.tied {
        text.push_str(&format!("    tied: {}\n", in_full(tied)));
    }
    if let Some(choice) = &of.choice_decision_id {
        text.push_str(&format!("    chosen by hand: {choice}\n"));
    }
    let decisions = of.dormant_choices.iter();
    let decisions = decisions.map(|choice| ("dormant choice", choice));
    let refusals = of.refusals.iter().map(|refusal| ("refused", refusal));
    for (what, decision) in decisions.chain(refusals) {
        let title = safe_text(&decision.release.title);
        text.push_str(&format!("    {what}: {title}, {}\n", decision.decision_id));
    }
    let more = [
        (of.more_dormant_choices, "dormant choices"),
        (of.more_refusals, "refusals"),
    ];
    for (more, what) in more.into_iter().filter(|(more, _)| *more > 0) {
        text.push_str(&format!(
            "    and {more} older {what}: see --release {}\n",
            of.release_id
        ));
    }
    text
}

/// An album at a service, with what tells it from others of its name.
pub(crate) fn in_full(of: &MatchedRelease) -> String {
    let mut parts = vec![named(of)];
    parts.extend(of.year.map(|year| year.to_string()));
    parts.extend(of.country.as_deref().map(safe_text));
    if !of.formats.is_empty() {
        parts.push(safe_text(&of.formats.join(" + ")));
    }
    parts.push(tracks(of.track_count));
    parts.extend(of.link.as_deref().map(safe_text));
    parts.join(", ")
}

/// An album at a service: its title, artist and ID there.
fn named(of: &MatchedRelease) -> String {
    let (title, artist) = (safe_text(&of.title), safe_text(&of.artist));
    let id = of.id().map_or_else(String::new, external);
    format!("\"{title}\" by {artist} ({id})")
}

fn external(id: &ExternalId) -> String {
    format!("{} {}", safe_text(&id.scheme), safe_text(&id.value))
}

fn tracks(count: u32) -> String {
    let tracks = if count == 1 { "track" } else { "tracks" };
    format!("{count} {tracks}")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ritornel_client::contract::{Id, LibraryRelease, MatchDecision, Receipt};

    use super::*;

    fn release(byte: u8) -> ReleaseId {
        Id::from_bytes([byte; 16]).into()
    }

    fn decision(byte: u8) -> DecisionId {
        Id::from_bytes([byte; 16]).into()
    }

    fn receipt() -> Receipt {
        Receipt::done(Id::from_bytes([1; 16]).into(), Some(4))
    }

    /// "Tin Weather" on this disc at a service.
    fn there(edition: &str) -> MatchedRelease {
        MatchedRelease {
            edition: Some(ExternalId {
                scheme: "musicbrainz:release".to_owned(),
                value: edition.to_owned(),
            }),
            album: None,
            title: "Tin Weather".to_owned(),
            artist: "Moss Arcade".to_owned(),
            year: Some(1987),
            country: Some("JP".to_owned()),
            formats: vec!["CD".to_owned(), "DVD".to_owned()],
            track_count: 3,
            link: Some(format!("https://tin.example/{edition}")),
        }
    }

    fn decided(outcome: IdentificationOutcome) -> Identification {
        Identification {
            release_id: release(1),
            seen: "5ee".to_owned(),
            release: Some(LibraryRelease {
                title: Some("Tin Weather".to_owned()),
                artist: Some("Moss Arcade".to_owned()),
                year: Some(1991),
                image_id: None,
                track_count: 3,
                missing_track_count: 0,
            }),
            outcome,
            state: None,
            step: None,
            reason: None,
            matched: None,
            near: None,
            tied: Vec::new(),
            decided_at_ms: 0,
            choice_decision_id: None,
            dormant_choices: Vec::new(),
            more_dormant_choices: 0,
            refusals: Vec::new(),
            more_refusals: 0,
        }
    }

    #[test]
    fn decisions_by_hand_are_shown_with_their_ids() {
        let chosen = Identification {
            matched: Some(there("c1")),
            choice_decision_id: Some(decision(7)),
            ..decided(IdentificationOutcome::Chosen)
        };
        let shown = format!(
            "{}  chosen  Tin Weather by Moss Arcade, 1991, 3 tracks\n    match: \"Tin Weather\" by \
             Moss Arcade (musicbrainz:release c1), 1987, JP, CD + DVD, 3 tracks, \
             https://tin.example/c1\n    chosen by hand: {}\n",
            release(1),
            decision(7)
        );
        assert_eq!(line(&chosen), shown);
        let about = |byte| MatchDecision {
            decision_id: decision(byte),
            release: there("d1"),
        };
        let waiting = Identification {
            dormant_choices: vec![about(7), about(8)],
            refusals: vec![about(9)],
            more_refusals: 2,
            ..decided(IdentificationOutcome::Pending)
        };
        let shown = format!(
            "{}  pending  Tin Weather by Moss Arcade, 1991, 3 tracks\n    \
             dormant choice: Tin Weather, {}\n    \
             dormant choice: Tin Weather, {}\n    refused: Tin Weather, {}\n    \
             and 2 older \
             refusals: see --release {}\n",
            release(1),
            decision(7),
            decision(8),
            decision(9),
            release(1)
        );
        assert_eq!(line(&waiting), shown);
    }

    #[test]
    fn each_command_says_what_it_did() {
        let here = ServerArgs::default();
        let done = MatchChosen {
            receipt: receipt(),
            decision_id: decision(7),
            release: there("c1"),
            misfit: Some("track_count".to_owned()),
        };
        let undo = format!("Undo: ritornelctl identification undo {}", decision(7));
        assert_eq!(
            chosen(release(1), &done, &here),
            format!(
                "{} is \"Tin Weather\" by Moss Arcade (musicbrainz:release c1) from now on.\nIt \
                 does not fit your files: it has more or fewer tracks.\n{undo}\n",
                release(1)
            )
        );
        let done = MatchRefused {
            receipt: receipt(),
            decision_id: decision(7),
            release: there("c1"),
        };
        let refused = |dir: &str| {
            let there = ServerArgs {
                data_dir: Some(PathBuf::from(dir)),
                ..ServerArgs::default()
            };
            refused(release(1), &done, &there)
        };
        assert_eq!(
            refused("/srv/music"),
            format!(
                "{} is not \"Tin Weather\" by Moss Arcade (musicbrainz:release c1). It will not \
                 be found for these files again.\n{undo} --data-dir /srv/music\n",
                release(1)
            )
        );
        let quoted = refused("/srv/Ada's music");
        assert!(quoted.ends_with(
            r"--data-dir '/srv/Ada'\''s music'
"
        ));
        let done = MatchUndone {
            receipt: receipt(),
            decision_id: decision(8),
            undoes_decision_id: decision(7),
            title: "Tin Weather".to_owned(),
        };
        let expected = format!("Undid decision {} (\"Tin Weather\").\n", decision(7));
        assert_eq!(undone(&done), expected);
        assert_eq!(why("moon_phase"), "moon_phase");
    }

    /// What the listener saw is what they decide about: a row that shows
    /// another album by now has nothing of that ID.
    #[test]
    fn only_what_the_row_shows_can_be_named() {
        let id = |row, named| listed(row, named).map(|of| of.value);
        let row = Identification {
            matched: Some(there("c1")),
            ..decided(IdentificationOutcome::Attached)
        };
        assert_eq!(id(&row, "C1").unwrap(), "c1");
        let refused = id(&row, "c2").unwrap_err().to_string();
        assert!(
            refused.contains("not listed for the release now"),
            "{refused}"
        );
        let tie = Identification {
            tied: vec![there("c1"), there("c2")],
            ..decided(IdentificationOutcome::Tie)
        };
        assert_eq!(id(&tie, "c2").unwrap(), "c2");
        let none = decided(IdentificationOutcome::Nothing);
        id(&none, "c1").unwrap_err();
        // An album without a release goes by its own ID.
        let mut album = there("c1");
        album.edition = None;
        album.album = Some(ExternalId {
            scheme: "discogs:master".to_owned(),
            value: "70020002".to_owned(),
        });
        let alone = Identification {
            matched: Some(album),
            ..decided(IdentificationOutcome::Attached)
        };
        assert_eq!(id(&alone, "70020002").unwrap(), "70020002");
    }

    #[test]
    fn list_says_what_and_from_where() {
        let found = Identification {
            step: Some("disc_id".to_owned()),
            matched: Some(there("c1")),
            ..decided(IdentificationOutcome::Suggested)
        };
        let mut part = decided(IdentificationOutcome::Pending);
        part.release.as_mut().unwrap().missing_track_count = 1;
        let part = line(&part);
        assert!(part.contains(", 3 tracks, 1 of them missing\n"), "{part}");
        let gone = Identification {
            release: None,
            step: Some("toc".to_owned()),
            reason: Some("no_candidate".to_owned()),
            ..decided(IdentificationOutcome::Nothing)
        };
        let tie = Identification {
            step: Some("toc".to_owned()),
            tied: vec![there("c1"), there("c2")],
            ..decided(IdentificationOutcome::Tie)
        };
        let list = IdentificationList {
            library_revision: 1,
            automatic_lookups: true,
            identifications: vec![found, gone, tie],
            next_release_id: Some(release(2)),
        };
        let (one, two) = (release(1), release(2));
        let there = |id| {
            format!(
                "\"Tin Weather\" by Moss Arcade (musicbrainz:release {id}), 1987, JP, CD + \
                 DVD, 3 tracks, https://tin.example/{id}"
            )
        };
        let expected = format!(
            "{one}  suggested  Tin Weather by Moss Arcade, 1991, 3 tracks  (disc_id)\n    \
             match: {}\n\
             {one}  nothing  (toc, no_candidate)\n\
             {one}  tie  Tin Weather by Moss Arcade, 1991, 3 tracks  (toc)\n    \
             tied: {}\n    tied: {}\n\nMore with --before {two}\n",
            there("c1"),
            there("c1"),
            there("c2")
        );
        assert_eq!(render(&list), expected);
    }

    /// An album that the service knows by no release goes by its own ID, and
    /// what is not known is left out.
    #[test]
    fn album_alone_is_shown_by_its_id() {
        let mut album = there("c1");
        album.edition = None;
        album.album = Some(ExternalId {
            scheme: "discogs:master".to_owned(),
            value: "70020002".to_owned(),
        });
        (album.year, album.country, album.link) = (None, None, None);
        album.formats.clear();
        assert_eq!(
            in_full(&album),
            "\"Tin Weather\" by Moss Arcade (discogs:master 70020002), 3 tracks"
        );
    }

    #[test]
    fn miss_and_tie_show_the_saved_differences() {
        let mut miss = decided(IdentificationOutcome::Nothing);
        miss.near = Some(ritornel_client::contract::RejectedRelease {
            candidate: there("a"),
            delta: "Track 2 · +51 s".into(),
        });
        assert!(line(&miss).contains("Track 2 · +51 s"));
        let mut result = MatchComparisons::default();
        for id in ["a", "b"] {
            let of = serde_json::json!({
                "candidate":there(id), "pressings":1, "rows":[{
                    "local":{"disc":1,"number":2,"title":"Rain"},
                    "candidate":{"disc":1,"number":2,"title":"Reed"},
                    "titleDiffers":true, "lengthDiffers":false
                }]
            });
            result.comparisons.push(serde_json::from_value(of).unwrap());
        }
        let text = comparisons(&result);
        assert_eq!(text.matches("1.2 Rain (—)  |  1.2 Reed (—)").count(), 2);
        let mut review = decided(IdentificationOutcome::Suggested);
        review.reason = Some("performer".to_owned());
        assert!(line(&review).contains("The files don’t confirm the performer"));
    }

    #[test]
    fn comparison_explains_the_lookup_without_a_reason() {
        let mut result = MatchComparisons {
            step: Some("toc".into()),
            ..Default::default()
        };
        assert_eq!(
            comparisons(&result),
            "Several CDs can share these track lengths\n"
        );
        result.reason = Some("unknown_length".into());
        assert_eq!(
            comparisons(&result),
            "Some MusicBrainz track lengths are missing\n"
        );
    }

    #[test]
    fn empty_list_says_so() {
        let list = IdentificationList {
            library_revision: 1,
            automatic_lookups: true,
            identifications: Vec::new(),
            next_release_id: None,
        };
        assert_eq!(render(&list), "Nothing is decided about any of these.\n");
    }

    #[test]
    fn filters_are_read_before_a_server_is_asked() {
        let args = IdentificationListArgs {
            outcome: Some("tie".to_owned()),
            release: Some(release(3).to_string()),
            limit: Some(5),
            ..Default::default()
        };
        let read = params(&args).unwrap();
        assert_eq!(read.outcome, Some(IdentificationOutcome::Tie));
        assert_eq!((read.release_id, read.limit), (Some(release(3)), Some(5)));
        for wrong in [
            IdentificationListArgs {
                outcome: Some("maybe".to_owned()),
                ..Default::default()
            },
            IdentificationListArgs {
                release: Some("Tin Weather".to_owned()),
                ..Default::default()
            },
            IdentificationListArgs {
                before: Some("1".to_owned()),
                ..Default::default()
            },
        ] {
            assert!(matches!(params(&wrong), Err(Error::Usage(_))), "{wrong:?}");
        }
    }

    #[test]
    fn lookups_say_what_is_sent() {
        let shown = |automatic_lookups| render_lookups(&Lookups { automatic_lookups });
        assert!(shown(true).starts_with("Identification lookups: on\nMusicBrainz is sent"));
        let off = "Identification lookups: off\nNo album is identified online";
        assert!(shown(false).starts_with(off));
        // iTunes and others may be asked either way.
        for is_on in [true, false] {
            assert!(shown(is_on).contains("`ritornelctl providers list`"));
        }
    }
}
