//! `ritornelctl identification`: which album at an online service the hub
//! decided each release is, and whether it looks albums up by itself. See
//! docs/internals/identification.md.

use std::io::Write;

use ritornel_client::contract::methods::IdentificationListCall;
use ritornel_client::contract::{
    ExternalId, Identification, IdentificationList, IdentificationListParams,
    IdentificationOutcome, MatchedRelease, ReleaseId,
};
use ritornel_client::local;
use serde::Serialize;

use crate::cli::{Error, IdentificationCommand, IdentificationListArgs, ServerArgs};
use crate::server::{self, safe_text};

pub(crate) fn identification(
    command: &IdentificationCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        IdentificationCommand::List(args) => list(args, env, out),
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
            "--outcome is `attached`, `suggested`, `tie` or `nothing`",
        ));
    }
    Ok(IdentificationListParams {
        release_id: release(&args.release, "--release needs a release ID")?,
        outcome,
        before_release_id: release(&args.before, "--before needs a release ID")?,
        limit: args.limit,
    })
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
            "MusicBrainz is sent release IDs from tags, disc IDs and the track lengths of discs.",
        )
    } else {
        ("off", "No album is looked up unless you ask for it.")
    };
    format!("Online lookups: {state}\n{what}\n")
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
    let why: Vec<String> = [&of.step, &of.reason]
        .into_iter()
        .flatten()
        .map(|word| safe_text(word).to_string())
        .collect();
    if !why.is_empty() {
        text.push_str(&format!("  ({})", why.join(", ")));
    }
    text.push('\n');
    if let Some(matched) = &of.matched {
        text.push_str(&format!("    match: {}\n", in_full(matched)));
    }
    text
}

/// An album at a service, with what tells it from others of its name.
fn in_full(of: &MatchedRelease) -> String {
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
    use ritornel_client::contract::Id;

    use super::*;

    fn release(byte: u8) -> ReleaseId {
        Id::from_bytes([byte; 16]).into()
    }

    /// "Tin Weather" on this disc at a service, as one country had it.
    fn there(edition: &str, country: &str) -> MatchedRelease {
        MatchedRelease {
            edition: Some(ExternalId {
                scheme: "musicbrainz:release".to_owned(),
                value: edition.to_owned(),
            }),
            album: None,
            title: "Tin Weather".to_owned(),
            artist: "Moss Arcade".to_owned(),
            year: Some(1987),
            country: Some(country.to_owned()),
            formats: vec!["CD".to_owned(), "DVD".to_owned()],
            track_count: 3,
            link: Some(format!("https://tin.example/{edition}")),
        }
    }

    fn decided(outcome: IdentificationOutcome) -> Identification {
        Identification {
            release_id: release(1),
            outcome,
            step: Some("disc_id".to_owned()),
            reason: None,
            matched: None,
            decided_at_ms: 0,
        }
    }

    #[test]
    fn suggestion_says_what_and_from_where() {
        let found = Identification {
            matched: Some(there("c1", "JP")),
            ..decided(IdentificationOutcome::Suggested)
        };
        let list = IdentificationList {
            library_revision: 1,
            automatic_lookups: true,
            identifications: vec![
                found,
                Identification {
                    release_id: release(2),
                    step: Some("toc".to_owned()),
                    reason: Some("no_candidate".to_owned()),
                    ..decided(IdentificationOutcome::Nothing)
                },
            ],
            next_release_id: Some(release(2)),
        };
        assert_eq!(
            render(&list),
            format!(
                "{}  suggested  (disc_id)\n    match: \"Tin Weather\" by Moss Arcade \
                 (musicbrainz:release c1), 1987, JP, CD + DVD, 3 tracks, \
                 https://tin.example/c1\n{}  nothing  (toc, no_candidate)\n\nMore with --before \
                 {}\n",
                release(1),
                release(2),
                release(2)
            )
        );
    }

    /// An album that the service knows by no release goes by its own ID, and
    /// what is not known is left out.
    #[test]
    fn album_alone_is_shown_by_its_id() {
        let mut album = there("c1", "JP");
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
        assert!(shown(true).starts_with("Online lookups: on\nMusicBrainz is sent"));
        assert!(shown(false).starts_with("Online lookups: off\nNo album is looked up"));
    }
}
