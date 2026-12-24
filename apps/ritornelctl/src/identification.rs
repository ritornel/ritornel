//! `ritornelctl identification`: which album at an online service the hub
//! decided each release is, and whether it looks albums up by itself. See
//! docs/internals/identification.md.

use std::io::Write;

use ritornel_client::contract::methods::{IdentificationListCall, IdentificationSettingsCall};
use ritornel_client::contract::{
    ExternalId, Identification, IdentificationList, IdentificationListParams,
    IdentificationOutcome, IdentificationSettings, NoParams, ReleaseId,
};
use ritornel_client::local;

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

fn lookups(args: &ServerArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let settings = server::ask(args, env, async |client| {
        let settings = client.call::<IdentificationSettingsCall>(&NoParams {});
        settings.await
    })?;
    server::print(args, out, &settings, render_lookups)
}

fn render_lookups(settings: &IdentificationSettings) -> String {
    let (state, what) = if settings.lookups {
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
    if let Some(title) = &of.title {
        text.push_str(&format!("  {}", safe_text(title)));
    }
    let why: Vec<String> = [&of.step, &of.reason]
        .into_iter()
        .flatten()
        .map(|word| safe_text(word).to_string())
        .collect();
    if !why.is_empty() {
        text.push_str(&format!("  ({})", why.join(", ")));
    }
    text.push('\n');
    let external = |id: &ExternalId| format!("{} {}", safe_text(&id.scheme), safe_text(&id.value));
    if let Some(album) = &of.album {
        text.push_str(&format!("    {}\n", external(album)));
    }
    if let Some(edition) = &of.edition {
        let owned = if of.owned { ", owned" } else { "" };
        text.push_str(&format!("    {}{owned}\n", external(edition)));
    }
    text
}

#[cfg(test)]
mod tests {
    use ritornel_client::contract::Id;

    use super::*;

    fn release(byte: u8) -> ReleaseId {
        Id::from_bytes([byte; 16]).into()
    }

    fn decided(outcome: IdentificationOutcome) -> Identification {
        Identification {
            release_id: release(1),
            outcome,
            step: Some("disc_id".to_owned()),
            reason: None,
            album: None,
            edition: None,
            title: None,
            owned: false,
            decided_at_ms: 0,
        }
    }

    #[test]
    fn suggestion_says_what_and_from_where() {
        let id = |kind: &str, value: &str| ExternalId {
            scheme: format!("musicbrainz:{kind}"),
            value: value.to_owned(),
        };
        let found = Identification {
            album: Some(id("release-group", "b1")),
            edition: Some(id("release", "c1")),
            title: Some("Tin Weather".to_owned()),
            owned: true,
            ..decided(IdentificationOutcome::Suggested)
        };
        let list = IdentificationList {
            library_revision: 1,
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
                "{}  suggested  Tin Weather  (disc_id)\n    musicbrainz:release-group b1\n    \
                 musicbrainz:release c1, owned\n{}  nothing  (toc, no_candidate)\n\nMore with \
                 --before {}\n",
                release(1),
                release(2),
                release(2)
            )
        );
    }

    #[test]
    fn empty_list_says_so() {
        let list = IdentificationList {
            library_revision: 1,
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
        let shown = |lookups| render_lookups(&IdentificationSettings { lookups });
        assert!(shown(true).starts_with("Online lookups: on\nMusicBrainz is sent"));
        assert!(shown(false).starts_with("Online lookups: off\nNo album is looked up"));
    }
}
