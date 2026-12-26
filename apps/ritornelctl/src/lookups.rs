//! `ritornelctl lookups`: how far the hub's online lookups are, and what is in
//! their way. See "Lookups status" in docs/internals/contract.md.

use std::fmt::Write as _;
use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use ritornel_client::contract::methods::LookupsStatusCall;
use ritornel_client::contract::{
    CreditsStage, IdentificationStage, LookupActivity, LookupService, LookupState, LookupToken,
    LookupsStatus, NoParams,
};
use ritornel_client::local;

use crate::cli::{Error, LookupsCommand, ServerArgs};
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
    text
}

fn on_or_off(is_on: bool) -> &'static str {
    if is_on { "on" } else { "off" }
}

fn service(of: &LookupService, now_ms: u64) -> String {
    let mut text = given(on_or_off(of.on.value).to_owned(), &of.on.set_by);
    let token = match &of.token {
        None | Some(LookupToken::Set) => None,
        Some(LookupToken::None) => Some("no token"),
        Some(LookupToken::Unusable) => Some("its token cannot be used: see the server's log"),
        Some(LookupToken::Refused) => Some("it refused its token"),
        Some(LookupToken::Unrecognized(word)) => Some(&*safe_text(word)),
    };
    if let Some(token) = token {
        let _ = write!(text, ", {token}");
    }
    if let Some(rest) = &of.resting {
        let _ = write!(text, ", left alone for {}", minutes(rest.until_ms, now_ms));
    }
    if let Some(url) = &of.url.value {
        let _ = write!(text, ", {}", safe_text(url));
    }
    text
}

fn identification(stage: &IdentificationStage, now_ms: u64) -> String {
    let mut text = heading("Identification", &stage.activity, now_ms);
    let _ = write!(text, "  {} releases, ", stage.releases);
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
    let _ = writeln!(text, "  {} matched albums", stage.albums);
    for of in &stage.services {
        let known = services.iter().find(|service| service.key == of.key);
        let name = safe_text(known.map_or(&of.key, |service| &service.name));
        let states = of.states.iter();
        let states = states.map(|of| format!("{} {}", of.count, safe_text(of.state.as_str())));
        let outstanding = format!("{} to ask about", of.outstanding);
        let counts: Vec<String> = states.chain([outstanding]).collect();
        let _ = writeln!(text, "    {name}: {}", counts.join(", "));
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
                    "resting": {"untilMs": now + 90_000}},
                {"key": "discogs", "name": "Discogs", "paceMs": 1100, "token": "refused",
                    "on": {"value": true, "setBy": "file"},
                    "url": {"value": "https://api.discogs.com/", "setBy": "default"}},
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
        });
        let mut status: LookupsStatus = serde_json::from_value(status).unwrap();
        let expected = "\
Online lookups    on (default)
MusicBrainz       on (default), left alone for 2 minutes
Discogs           on (config.toml), it refused its token, https://api.discogs.com/

Identification: waiting, asks again in 60 minutes
  12 releases, 3 undecided, 2 to look up
    8 attached (disc_id)
    1 chosen

Credits: running
  9 matched albums
    MusicBrainz: 7 fetched, 2 failed, 2 to ask about
    Discogs: 9 token_refused, 9 to ask about
";
        assert_eq!(render(&status, now), expected);
        // Nothing is said of what the server does not know yet.
        status.identification.outstanding = None;
        assert!(render(&status, now).contains("12 releases, 3 undecided\n"));
    }
}
