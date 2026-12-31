//! `ritornelctl album`: who made an album, as online services say it. See
//! docs/internals/album-credits.md. Its covers are in `pictures.rs`.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Write;

use ritornel_client::contract::methods::AlbumsCredits;
use ritornel_client::contract::{
    AlbumCredits, AlbumDetails, AlbumGetParams, AlbumLabel, AlbumRef, ArtworkSource, CreditEntry,
    CreditHeading, CreditProvider, CreditSection, CreditState, IdentificationOutcome,
    ReleaseGroupId, ReleaseId, TrackSpan,
};
use ritornel_client::local;

use crate::cli::{AlbumCommand, AlbumCreditsArgs, Error, ServerArgs};
use crate::identification::{in_full, refuse_with, undo_with};
use crate::server::{self, safe_text};

pub(crate) fn album(
    command: &AlbumCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        AlbumCommand::Credits(args) => credits(args, env, out),
        AlbumCommand::Cover(command) => crate::pictures::cover(command, env, out),
    }
}

fn credits(args: &AlbumCreditsArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let params = AlbumGetParams {
        album: album_ref(&args.album)?,
    };
    let credits = server::ask(&args.server, env, async |client| {
        client.call::<AlbumsCredits>(&params).await
    })?;
    server::print(&args.server, out, &credits, |credits| {
        render(credits, &args.server)
    })
}

pub(crate) fn album_ref(text: &str) -> Result<AlbumRef, Error> {
    let group = text.parse::<ReleaseGroupId>();
    let group = group.map(|id| AlbumRef::ReleaseGroup { id });
    let release = || text.parse::<ReleaseId>().map(|id| AlbumRef::Release { id });
    group
        .or_else(|_| release())
        .map_err(|_| Error::Usage("name the album by its release ID or its release group ID"))
}

fn render(credits: &AlbumCredits, server: &ServerArgs) -> String {
    let mut text = String::new();
    let identification = &credits.identification;
    let how = match &identification.outcome {
        IdentificationOutcome::Chosen => Some("Chosen by hand"),
        IdentificationOutcome::Attached => Some("Matched automatically"),
        _ => None,
    };
    match how.zip(identification.matched.as_ref()) {
        None => text.push_str("No match is in force for this album, so it has no credits.\n"),
        Some((how, release)) => {
            let _ = writeln!(text, "{how}: {}", in_full(release));
            let refuse = release
                .id()
                .map(|id| refuse_with(credits.release_id, id, server));
            let refuse = refuse.unwrap_or_default();
            let _ = writeln!(text, "If it is not this album: {refuse}");
            if let Some(choice) = identification.choice_decision_id {
                text.push_str(&undo_with(choice, server));
            }
        }
    }
    let tracks = credits.track_ids.len();
    if !credits.lead.is_empty() {
        text.push('\n');
    }
    for entry in &credits.lead {
        text.push_str(&person(entry, tracks));
    }
    for section in &credits.sections {
        text.push_str(&under(section, tracks));
    }
    let is_empty = credits.lead.is_empty() && credits.sections.is_empty();
    let is_fetched = |of: &CreditProvider| of.state == CreditState::Fetched;
    if credits.more_entries > 0 {
        let _ = writeln!(
            text,
            "\nAnd {} more that did not fit.",
            credits.more_entries
        );
    } else if is_empty && credits.providers.iter().any(is_fetched) {
        text.push_str("\nWhat was fetched names nobody who made it.\n");
    }
    if let Some(details) = &credits.details {
        text.push_str(&about(details));
    }
    if !credits.providers.is_empty() {
        text.push('\n');
    }
    for provider in &credits.providers {
        text.push_str(&state(provider));
    }
    let used = credits.providers.iter().filter(|of| !of.pages.is_empty());
    let names: Vec<_> = used.clone().map(|of| safe_text(&of.name)).collect();
    if !names.is_empty() {
        let _ = writeln!(text, "Data provided by {}.", names.join(" and "));
        for page in used.flat_map(|of| &of.pages) {
            let _ = writeln!(text, "  {}", safe_text(&page.url));
        }
    }
    text.push_str(&portraits(&credits.portrait_sources));
    text
}

/// A line for each thing that is known of the album itself.
fn about(details: &AlbumDetails) -> String {
    let label = |of: &AlbumLabel| match &of.catalogue_number {
        Some(number) => format!("{} ({number})", of.name),
        None => of.name.clone(),
    };
    let mut text = "\n".to_owned();
    for (what, said) in [
        ("Label", details.labels.iter().map(label).collect()),
        ("Genre", details.genres.clone()),
        ("Style", details.styles.clone()),
    ] {
        if !said.is_empty() {
            let _ = writeln!(text, "{what}: {}", safe_text(&said.join(", ")));
        }
    }
    text
}

/// One line of the credits that the portraits require, with the pages that they are
/// credited to under it. A service may ask for the same words with a page for each.
fn portraits(sources: &[ArtworkSource]) -> String {
    let mut known = BTreeSet::new();
    let lines = sources.iter().filter_map(|of| of.credit.as_deref());
    let lines = lines.map(safe_text);
    let lines: Vec<_> = lines.filter(|line| known.insert(line.clone())).collect();
    if lines.is_empty() {
        return String::new();
    }
    let mut text = format!("Portraits: {}.\n", lines.join(", "));
    for url in sources.iter().filter_map(|of| of.credit_url.as_ref()) {
        let _ = writeln!(text, "  {}", safe_text(url));
    }
    text
}

/// A heading with whoever is under it.
fn under(section: &CreditSection, tracks: usize) -> String {
    let heading = match &section.heading {
        CreditHeading::Performers => "Performers",
        CreditHeading::Writing => "Writing",
        CreditHeading::ProductionAndSound => "Production and sound",
        CreditHeading::Assistants => "Assistants",
        CreditHeading::Artwork => "Artwork",
        CreditHeading::Business => "Business",
        CreditHeading::Pressing => "This pressing",
        CreditHeading::Unrecognized(word) => &safe_text(word),
    };
    let mut text = format!("\n{heading}\n");
    for entry in &section.entries {
        text.push_str(&person(entry, tracks));
    }
    text
}

fn person(entry: &CreditEntry, tracks: usize) -> String {
    let roles = entry.roles.iter().map(|role| {
        // Only what differs from the tracks that they are on is said again.
        let on = (role.tracks != entry.tracks).then(|| on(&role.tracks, tracks));
        let on = on.map(|on| format!(" ({on})")).unwrap_or_default();
        format!("{}{on}", safe_text(&role.text))
    });
    let mut roles: Vec<String> = roles.collect();
    if entry.more_roles > 0 {
        roles.push(format!("{} more", entry.more_roles));
    }
    let (name, on) = (safe_text(&entry.name), on(&entry.tracks, tracks));
    format!("  {name}: {} - {on}\n", roles.join(", "))
}

/// Tracks by their places on the album, from 1.
fn on(spans: &[TrackSpan], tracks: usize) -> String {
    let number = |place: u32| u64::from(place) + 1;
    match spans {
        [] => "tracks not known".to_owned(),
        [all] if all.first == 0 && number(all.last) == tracks as u64 => "all tracks".to_owned(),
        [one] if one.first == one.last => format!("track {}", number(one.first)),
        spans => {
            let each = spans.iter().map(|span| match span {
                span if span.first == span.last => number(span.first).to_string(),
                span => format!("{}-{}", number(span.first), number(span.last)),
            });
            format!("tracks {}", each.collect::<Vec<_>>().join(", "))
        }
    }
}

fn state(provider: &CreditProvider) -> String {
    let state = match &provider.state {
        CreditState::Fetched => "fetched",
        CreditState::Waiting => "still to come",
        CreditState::Failed => "failed for now, and is tried again within the hour",
        CreditState::Blocked => "not asked, as the service before it gave nothing to go by",
        CreditState::LookupsOff => "not asked, as online lookups are off",
        CreditState::NoToken => "not asked without a token of yours",
        CreditState::TokenRefused => "refuses your token",
        CreditState::Absent => "has nothing that is known to be this album",
        CreditState::Unreadable => "gave a reply that cannot be read",
        CreditState::Unrecognized(word) => &safe_text(word),
    };
    format!("{}: {state}\n", safe_text(&provider.name))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ritornel_client::contract::{DecisionId, Id};
    use serde_json::{Value, json};

    use super::*;

    const RELEASE: &str = "release_00000000000070008000000000000001";

    fn span(first: u32, last: u32) -> Value {
        json!({"first": first, "last": last})
    }

    fn entry(name: &str, tracks: &[Value], roles: &[(&str, &[Value])]) -> Value {
        let roles: Vec<Value> = roles
            .iter()
            .map(|(text, tracks)| json!({"text": text, "tracks": tracks, "implied": false}))
            .collect();
        json!({"name": name, "tracks": tracks, "roles": roles, "moreRoles": 0})
    }

    fn answer() -> Value {
        let track = |number: u32| format!("track_000000000000700080000000000000{number:02}");
        json!({
            "releaseId": RELEASE,
            "identification": {
                "releaseId": RELEASE, "seen": "s", "outcome": "attached",
                "matched": {"edition": {"scheme": "tin:release", "value": "c1"},
                    "title": "Tin Weather", "artist": "Moss Arcade", "year": 1987,
                    "country": "JP", "formats": ["CD"], "trackCount": 4,
                    "link": "https://tin.example/c1"},
                "tied": [], "decidedAtMs": 1, "dormantChoices": [],
                "moreDormantChoices": 0, "refusals": [], "moreRefusals": 0,
            },
            "providers": [
                {"key": "musicbrainz", "name": "MusicBrainz", "state": "fetched",
                    "pages": [{"url": "https://tin.example/c1"}]},
                {"key": "discogs", "name": "Discogs", "state": "waiting", "pages": []},
            ],
            "trackIds": [track(1), track(2), track(3), track(4)],
            "sections": [{"heading": "performers", "secondary": false,
                "entries": [
                    entry("Ada Quill", &[span(0, 3)], &[
                        ("Guitar", &[span(0, 3)]), ("Cello", &[span(0, 1), span(3, 3)]),
                    ]),
                    entry("Tom Reed\u{1b}[2J", &[span(2, 2)], &[("Drums", &[span(2, 2)])]),
                    entry("Mae Holt", &[], &[("Oboe", &[])]),
                ]}],
            "moreEntries": 2, "libraryRevision": 5,
        })
    }

    fn shown(answer: &Value) -> String {
        shown_on(answer, None)
    }

    fn shown_on(answer: &Value, data_dir: Option<&str>) -> String {
        let server = ServerArgs {
            data_dir: data_dir.map(PathBuf::from),
            ..ServerArgs::default()
        };
        render(&serde_json::from_value(answer.clone()).unwrap(), &server)
    }

    #[test]
    fn lead_and_details_are_around_the_headings() {
        let mut answer = answer();
        answer["lead"] = json!([entry(
            "Una Vale",
            &[span(0, 3)],
            &[("Voice", &[span(0, 3)])]
        )]);
        answer["details"] = json!({
            "labels": [{"name": "Fern Depot", "catalogueNumber": "FD 12"}, {"name": "Low Tide"}],
            "genres": ["Rock"], "styles": [],
        });
        answer["sections"][0]["heading"] = json!("pressing");
        let shown = shown(&answer);
        let lead = shown.find("\n  Una Vale: Voice - all tracks\n");
        assert!(lead < shown.find("\nThis pressing\n  Ada Quill"), "{shown}");
        let details = "\nLabel: Fern Depot (FD 12), Low Tide\nGenre: Rock\n\nMusicBrainz: ";
        assert!(shown.contains(details), "{shown}");
        answer["sections"] = json!([]);
        answer["moreEntries"] = json!(0);
        let shown = self::shown(&answer);
        assert!(!shown.contains("names nobody"), "{shown}");
    }

    #[test]
    fn credits_are_shown_by_heading_with_their_sources() {
        let shown = shown(&answer());
        let expected = format!(
            "Matched automatically: \"Tin Weather\" by Moss Arcade (tin:release c1), 1987, JP, \
             CD, 4 tracks, https://tin.example/c1\n\
             If it is not this album: ritornelctl identification refuse {RELEASE} c1\n\n\
             Performers\n  \
             Ada Quill: Guitar, Cello (tracks 1-2, 4) - all tracks\n  \
             {}: Drums - track 3\n  \
             Mae Holt: Oboe - tracks not known\n\n\
             And 2 more that did not fit.\n\n\
             MusicBrainz: fetched\n\
             Discogs: still to come\n\
             Data provided by MusicBrainz.\n  \
             https://tin.example/c1\n",
            safe_text("Tom Reed\u{1b}[2J")
        );
        assert_eq!(shown, expected);
        assert!(!shown.contains('\u{1b}'));
    }

    #[test]
    fn portraits_are_credited_in_one_line() {
        let mut answer = answer();
        answer["sections"][0]["entries"][0]["imageId"] =
            json!("image_00000000000070008000000000000003");
        answer["portraitSources"] = json!([
            {"source": "wikimedia", "credit": "Wren \u{1b}[2J (Tin Commons)",
                "creditUrl": "https://tin.example/wren"},
            {"source": "discogs", "credit": "Data provided by Tin",
                "creditUrl": "https://tin.example/72"},
            {"source": "discogs", "credit": "Data provided by Tin",
                "creditUrl": "https://tin.example/73"},
            {"source": "theaudiodb"},
        ]);
        let shown = shown(&answer);
        let expected = format!(
            "Data provided by MusicBrainz.\n  https://tin.example/c1\n\
             Portraits: {}, Data provided by Tin.\n  \
             https://tin.example/wren\n  https://tin.example/72\n  https://tin.example/73\n",
            safe_text("Wren \u{1b}[2J (Tin Commons)")
        );
        assert!(shown.ends_with(&expected), "{shown}");
        assert!(!shown.contains('\u{1b}'));
        answer["portraitSources"] = json!([{"source": "theaudiodb"}]);
        let shown = self::shown(&answer);
        assert!(!shown.contains("Portraits:"), "{shown}");
    }

    #[test]
    fn album_without_a_match_says_so() {
        let mut answer = answer();
        // What may be the album is no match yet.
        answer["identification"]["outcome"] = json!("suggested");
        for field in ["sections", "providers", "trackIds"] {
            answer[field] = json!([]);
        }
        answer["moreEntries"] = json!(0);
        assert_eq!(
            shown(&answer),
            "No match is in force for this album, so it has no credits.\n"
        );
    }

    #[test]
    fn album_that_nobody_is_credited_on_says_so() {
        let mut answer = answer();
        answer["sections"] = json!([]);
        answer["moreEntries"] = json!(0);
        let nobody = "What was fetched names nobody who made it.\n";
        assert!(shown(&answer).contains(nobody));
        // Not before anything has come.
        answer["providers"][0]["state"] = json!("waiting");
        assert!(!shown(&answer).contains(nobody));
    }

    /// Each command is about what is shown, on the server that was asked.
    #[test]
    fn commands_name_the_edition_and_the_server() {
        let mut answer = answer();
        let refuse = format!("ritornelctl identification refuse {RELEASE}");
        let shown = shown_on(&answer, Some("/srv/music"));
        let expected = format!("If it is not this album: {refuse} c1 --data-dir /srv/music\n");
        assert!(shown.contains(&expected), "{shown}");
        assert!(!shown.contains("Undo: "), "{shown}");

        let choice = DecisionId::from(Id::from_bytes([4; 16]));
        answer["identification"]["outcome"] = json!("chosen");
        answer["identification"]["choiceDecisionId"] = json!(choice);
        answer["identification"]["matched"]["edition"]["value"] = json!("c1; echo $HOME");
        let shown = shown_on(&answer, Some("/srv/Ada's music"));
        let on = r"--data-dir '/srv/Ada'\''s music'";
        assert!(shown.starts_with("Chosen by hand: "), "{shown}");
        for line in [
            format!("If it is not this album: {refuse} 'c1; echo $HOME' {on}\n"),
            format!("Undo: ritornelctl identification undo {choice} {on}\n"),
        ] {
            assert!(shown.contains(&line), "{shown}");
        }
    }

    #[test]
    fn album_is_named_by_either_id() {
        assert!(matches!(album_ref(RELEASE), Ok(AlbumRef::Release { .. })));
        let group = ReleaseGroupId::from(Id::from_bytes([1; 16])).to_string();
        assert!(matches!(
            album_ref(&group),
            Ok(AlbumRef::ReleaseGroup { .. })
        ));
        assert!(album_ref("Tin Weather").is_err());
    }
}
