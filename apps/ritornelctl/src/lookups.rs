//! `ritornelctl lookups`: how far the hub's online lookups are, and what is in
//! their way. See "Lookups status" in docs/internals/contract.md.

use std::fmt::Write as _;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use ritornel_client::contract::methods::LookupsStatusCall;
use ritornel_client::contract::{
    ArtworkKind, ArtworkStage, CreditsStage, IdentificationStage, LookupActivity, LookupService,
    LookupState, LookupToken, LookupsStatus, NoParams, OptionalSetting, SetBy,
};
use ritornel_client::local;

use crate::cli::{Error, LookupsCommand, ServerArgs};
use crate::corrections::plural;
use crate::devices::said;
use crate::server::{self, facts, safe_text};
use crate::settings::given;

pub(crate) fn lookups(
    command: &LookupsCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        LookupsCommand::Status(args) => status(args, env, out),
    }
}

fn status(args: &ServerArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let status = server::ask(args, env, async |client| {
        client.call::<LookupsStatusCall>(&NoParams {}).await
    })?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now_ms = now.map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(0));
    server::print(args, out, &status, |status| render(status, now_ms))
}

fn render(status: &LookupsStatus, now_ms: u64) -> String {
    let enabled = on_or_off(status.enabled.value);
    let mut text = facts(&[(
        "Online lookups",
        given(enabled.to_owned(), &status.enabled.set_by),
    )]);
    for of in &status.services {
        text.push_str(&facts(&[(&safe_text(&of.name), service(of, now_ms))]));
    }
    text.push_str(&identification(&status.identification, now_ms));
    text.push_str(&credits(&status.credits, &status.services, now_ms));
    // A server before contract 23 says nothing of it.
    if let Some(stage) = &status.artwork {
        text.push_str(&artwork(stage, now_ms));
    }
    text
}

fn on_or_off(is_on: bool) -> &'static str {
    if is_on { "on" } else { "off" }
}

fn service(of: &LookupService, now_ms: u64) -> String {
    let mut text = given(on_or_off(of.on.value).to_owned(), &of.on.set_by);
    let token = match &of.token {
        None | Some(LookupToken::Set) => None,
        Some(LookupToken::None) => Some("no token".to_owned()),
        Some(LookupToken::Unusable) => Some("token unusable (see server log)".to_owned()),
        Some(LookupToken::Refused) => Some("token refused".to_owned()),
        Some(word @ LookupToken::Unrecognized(_)) => Some(format!("token {}", said(word))),
    };
    if let Some(token) = token {
        let _ = write!(text, ", {token}");
    }
    if let Some(rest) = &of.resting {
        let _ = write!(text, ", resting for {}", minutes(rest.ends_at_ms, now_ms));
    }
    if let Some(address) = address(&of.url) {
        let _ = write!(text, ", {address}");
    }
    text
}

/// Where a service is asked, and what set that if anything did. A caller who may
/// not see the address is told that there is one of the listener's own.
fn address(url: &OptionalSetting) -> Option<String> {
    let shown = url.value.as_deref().map(safe_text);
    if url.set_by == SetBy::Default {
        return shown;
    }
    let shown = shown.unwrap_or_else(|| "address hidden".to_owned());
    Some(given(shown, &url.set_by))
}

fn identification(stage: &IdentificationStage, now_ms: u64) -> String {
    let mut text = heading("Identification", &stage.activity, now_ms);
    let _ = write!(
        text,
        "  {}, ",
        plural(stage.releases, "release", "releases")
    );
    let _ = write!(text, "{} undecided", stage.undecided);
    if let Some(outstanding) = stage.outstanding {
        let _ = write!(text, ", {outstanding} to look up");
    }
    text.push('\n');
    for of in &stage.decisions {
        let why = [&of.step, &of.reason].into_iter().flatten();
        let why: Vec<String> = why.map(|word| safe_text(word)).collect();
        let _ = write!(text, "    {} {}", of.count, safe_text(of.outcome.as_str()));
        if !why.is_empty() {
            let _ = write!(text, " ({})", why.join(", "));
        }
        text.push('\n');
    }
    text
}

fn credits(stage: &CreditsStage, services: &[LookupService], now_ms: u64) -> String {
    let mut text = heading("Credits", &stage.activity, now_ms);
    let albums = plural(stage.albums, "matched album", "matched albums");
    let _ = writeln!(text, "  {albums}");
    for of in &stage.services {
        let known = services.iter().find(|service| service.key == of.key);
        let name = safe_text(known.map_or(&of.key, |service| &service.name));
        let states = of.states.iter();
        let states = states.map(|of| format!("{} {}", of.count, said(&of.state)));
        let outstanding = format!("{} to ask about", of.outstanding);
        let counts: Vec<String> = states.chain([outstanding]).collect();
        let _ = writeln!(text, "    {name}: {}", counts.join(", "));
    }
    text
}

fn artwork(stage: &ArtworkStage, now_ms: u64) -> String {
    let mut text = heading("Artwork", &stage.activity, now_ms);
    for of in &stage.kinds {
        let subjects = match &of.kind {
            ArtworkKind::Cover => plural(
                of.subjects,
                "album without art of its own",
                "albums without art of their own",
            ),
            ArtworkKind::Portrait => plural(
                of.subjects,
                "artist without a portrait in a picture folder",
                "artists without a portrait in a picture folder",
            ),
            ArtworkKind::Header => plural(
                of.subjects,
                "artist to find a header for",
                "artists to find a header for",
            ),
            kind => format!("{} {}", of.subjects, said(kind)),
        };
        let _ = writeln!(text, "  {subjects}, {} to look for", of.outstanding);
        for of in &of.states {
            let _ = writeln!(text, "    {} {}", of.count, said(&of.state));
        }
    }
    if let Some(by_names) = &stage.search_by_names {
        let is_on = on_or_off(by_names.value).to_owned();
        let by_names = given(is_on, &by_names.set_by);
        let _ = writeln!(text, "  iTunes search by artist and title: {by_names}");
    }
    text
}

fn heading(stage: &str, activity: &LookupActivity, now_ms: u64) -> String {
    let next = activity.next_at_ms.map(|at| minutes(at, now_ms));
    let what = match (&activity.state, next) {
        (LookupState::Waiting, Some(next)) => format!("waiting, asks again in {next}"),
        (state, _) => safe_text(state.as_str()),
    };
    format!("\n{stage}: {what}\n")
}

/// How long it is until then, as a person reads it.
fn minutes(at_ms: u64, now_ms: u64) -> String {
    match at_ms.saturating_sub(now_ms).div_ceil(60_000) {
        0 | 1 => "a minute".to_owned(),
        minutes => format!("{minutes} minutes"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn status_says_what_is_in_the_way() {
        let now = 1_700_000_000_000_u64;
        let status = json!({
            "enabled": {"value": true, "setBy": "default"},
            "services": [
                {"key": "musicbrainz", "name": "MusicBrainz", "paceMs": 1100,
                    "on": {"value": true, "setBy": "default"}, "url": {"setBy": "file"},
                    "resting": {"endsAtMs": now + 90_000}},
                {"key": "discogs", "name": "Discogs", "paceMs": 1100, "token": "refused",
                    "on": {"value": true, "setBy": "file"},
                    "url": {"value": "https://api.discogs.com/", "setBy": "default"}},
                {"key": "coverartarchive", "name": "Cover Art Archive", "paceMs": 1100,
                    "on": {"value": false, "setBy": "file"},
                    "url": {"value": "https://coverartarchive.org/", "setBy": "default"}},
                {"key": "itunes", "name": "iTunes", "paceMs": 3200,
                    "on": {"value": true, "setBy": "default"}, "url": {"setBy": "default"},
                    "resting": {"endsAtMs": now + 3_600_000}},
            ],
            "identification": {
                "releases": 12, "undecided": 3, "outstanding": 2,
                "decisions": [
                    {"outcome": "attached", "step": "disc_id", "count": 8},
                    {"outcome": "chosen", "count": 1},
                ],
                "activity": {"state": "waiting", "nextAtMs": now + 3_540_001},
            },
            "credits": {
                "albums": 9,
                "services": [
                    {"key": "musicbrainz", "outstanding": 2, "states": [
                        {"state": "fetched", "count": 7}, {"state": "failed", "count": 2},
                    ]},
                    {"key": "discogs", "outstanding": 9,
                        "states": [{"state": "token_refused", "count": 9}]},
                ],
                "activity": {"state": "running"},
            },
            "artwork": {
                "kinds": [{"kind": "cover", "subjects": 5, "outstanding": 2, "states": [
                    {"state": "fetched", "count": 3}, {"state": "failed", "count": 2},
                ]}],
                "activity": {"state": "waiting", "nextAtMs": now + 3_600_000},
                "searchByNames": {"value": false, "setBy": "file"},
            },
        });
        let mut status: LookupsStatus = serde_json::from_value(status).unwrap();
        let expected = "\
Online lookups    on (default)
MusicBrainz       on (default), resting for 2 minutes, address hidden (config.toml)
Discogs           on (config.toml), token refused, https://api.discogs.com/
Cover Art Archive off (config.toml), https://coverartarchive.org/
iTunes            on (default), resting for 60 minutes

Identification: waiting, asks again in 60 minutes
  12 releases, 3 undecided, 2 to look up
    8 attached (disc_id)
    1 chosen

Credits: running
  9 matched albums
    MusicBrainz: 7 fetched, 2 failed, 2 to ask about
    Discogs: 9 token refused, 9 to ask about

Artwork: waiting, asks again in 60 minutes
  5 albums without art of their own, 2 to look for
    3 fetched
    2 failed
  iTunes search by artist and title: off (config.toml)
";
        assert_eq!(render(&status, now), expected);
        // An older server knows nothing of artwork.
        let artwork = status.artwork.take();
        assert!(!render(&status, now).contains("Artwork"));
        status.artwork = artwork;
        // Nothing is said of what the server does not know yet.
        status.identification.outstanding = None;
        assert!(render(&status, now).contains("12 releases, 3 undecided\n"));
    }

    #[test]
    fn one_of_a_kind_is_counted_as_one() {
        let activity = json!({"state": "idle"});
        let releases = json!({"releases": 1, "undecided": 1, "decisions": [],
            "activity": activity});
        let releases = serde_json::from_value(releases).unwrap();
        assert!(identification(&releases, 0).contains("  1 release, 1 undecided\n"));
        let albums = json!({"albums": 1, "services": [], "activity": activity});
        let albums = serde_json::from_value(albums).unwrap();
        assert!(credits(&albums, &[], 0).ends_with("  1 matched album\n"));
        let kinds = json!([{"kind": "cover", "subjects": 1, "outstanding": 1, "states": []}]);
        let covers = json!({"kinds": kinds, "activity": activity});
        let covers = serde_json::from_value(covers).unwrap();
        assert!(artwork(&covers, 0).contains("  1 album without art of its own, 1 to look for\n"));
    }

    #[test]
    fn address_that_somebody_set_says_so() {
        let mirror = "http://mirror.example/ws/2/";
        for (url, shown) in [
            (json!({"value": mirror, "setBy": "default"}), Some(mirror)),
            (json!({"setBy": "default"}), None),
            (
                json!({"value": mirror, "setBy": "file"}),
                Some("http://mirror.example/ws/2/ (config.toml)"),
            ),
            (
                json!({"setBy": "file"}),
                Some("address hidden (config.toml)"),
            ),
        ] {
            let url = serde_json::from_value(url).unwrap();
            assert_eq!(address(&url).as_deref(), shown);
        }
    }

    #[test]
    fn state_of_the_token_is_in_plain_words() {
        for (token, shown) in [
            ("none", "off (default), no token"),
            ("set", "off (default)"),
            ("unusable", "off (default), token unusable (see server log)"),
            ("refused", "off (default), token refused"),
            ("about_to_expire", "off (default), token about to expire"),
        ] {
            let of = json!({"key": "discogs", "name": "Discogs", "paceMs": 1100, "token": token,
                "on": {"value": false, "setBy": "default"}, "url": {"setBy": "default"}});
            assert_eq!(service(&serde_json::from_value(of).unwrap(), 0), shown);
        }
    }
}
