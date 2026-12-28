//! `ritornelctl providers`: the services the hub asks, and changing what it
//! asks of them. See "Providers" in docs/internals/contract.md.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use ritornel_client::contract::methods::{ProvidersListCall, ProvidersSetCall};
use ritornel_client::contract::{
    CredentialState, NoParams, OptionalSetting, Patch, Provider, ProviderChange,
    ProviderCredential, ProviderList, ProviderOptionsChange, ProviderWaitCause, SecretString,
    SetBy, SetProvidersParams,
};
use ritornel_client::local;

use crate::cli::{Error, ProvidersCommand, ServerArgs, SetProvidersArgs, Switch};
use crate::corrections::plural;
use crate::devices::said;
use crate::link::first_line;
use crate::server::{self, facts, now_ms, safe_text};
use crate::settings::given;

pub(crate) fn providers(
    command: &ProvidersCommand,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match command {
        ProvidersCommand::List(args) => list(args, env, out),
        ProvidersCommand::Set(args) => set(args, env, out),
    }
}

fn list(args: &ServerArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let list = server::ask(args, env, async |client| {
        client.call::<ProvidersListCall>(&NoParams {}).await
    })?;
    server::print(args, out, &list, |list| render(list, now_ms()))
}

fn set(args: &SetProvidersArgs, env: local::Env<'_>, out: &mut dyn Write) -> Result<(), Error> {
    let params = params(args, &mut std::io::stdin().lock())?;
    let set = server::ask(&args.server, env, async |client| {
        client.call::<ProvidersSetCall>(&params).await
    })?;
    server::print(&args.server, out, &set, |set| render(&set.list, now_ms()))
}

fn params(args: &SetProvidersArgs, stdin: &mut dyn BufRead) -> Result<SetProvidersParams, Error> {
    let is_on = |switch: Option<Switch>| switch.map(|switch| switch == Switch::On);
    let (enabled, pause) = (is_on(args.enabled), is_on(args.pause));
    let by_names = is_on(args.search_by_names);
    let credential = match &args.credential_file {
        Some(path) => Patch::Set(credential(path, stdin)?),
        None if args.clear_credential => Patch::Clear,
        None => Patch::Omit,
    };
    let is_of_one = by_names.is_some() || !credential.is_omit();
    if enabled.is_none() && pause.is_none() && !is_of_one {
        return Err(Error::Usage(
            "name something to change; try `ritornelctl providers set --help`",
        ));
    }
    let command_id = ritornel_client::idempotency_key()
        .map_err(Error::Client)?
        .into();
    let Some(key) = args.provider.clone() else {
        if is_of_one {
            return Err(Error::Usage("name the provider, as `providers list` does"));
        }
        return Ok(SetProvidersParams {
            command_id,
            enabled,
            global_pause: pause,
            providers: Vec::new(),
        });
    };
    let options = by_names.map(|by_names| ProviderOptionsChange {
        search_by_names: Some(by_names),
    });
    let change = ProviderChange {
        key,
        on: enabled,
        credential,
        pause,
        options,
    };
    Ok(SetProvidersParams {
        command_id,
        enabled: None,
        global_pause: None,
        providers: vec![change],
    })
}

/// The credential in the file at `path`, or in `stdin` when that is `-`.
fn credential(path: &Path, stdin: &mut dyn BufRead) -> Result<SecretString, Error> {
    let line = if path == Path::new("-") {
        first_line(stdin)
    } else {
        std::fs::File::open(path).and_then(|file| first_line(&mut BufReader::new(file)))
    };
    let line = line.map_err(Error::CredentialFile)?;
    match line.trim() {
        "" => Err(Error::Usage("there is no credential in that file")),
        credential => Ok(SecretString::new(credential.to_owned())),
    }
}

fn render(list: &ProviderList, now_ms: u64) -> String {
    let enabled = given(
        on_or_off(list.enabled.value).to_owned(),
        &list.enabled.set_by,
    );
    let paused = if list.global_pause { ", paused" } else { "" };
    let mut text = facts(&[("Online lookups", format!("{enabled}{paused}"))]);
    for of in &list.providers {
        let _ = write!(text, "\n{}  {}\n", safe_text(&of.key), safe_text(&of.name));
        for line in lines(of, now_ms) {
            let _ = writeln!(text, "    {line}");
        }
    }
    text
}

fn on_or_off(is_on: bool) -> &'static str {
    if is_on { "on" } else { "off" }
}

fn lines(of: &Provider, now_ms: u64) -> Vec<String> {
    let mut state = given(on_or_off(of.on.value).to_owned(), &of.on.set_by);
    if of.pause {
        state.push_str(", paused");
    }
    let asked_for: Vec<String> = of.capabilities.iter().map(said).collect();
    let mut lines = vec![state, format!("for {}", asked_for.join(", "))];
    lines.extend(of.credential.as_ref().map(credential_line));
    if let Some(by_names) = &of.options.search_by_names {
        let by_names = given(on_or_off(by_names.value).to_owned(), &by_names.set_by);
        lines.push(format!("search by artist and title: {by_names}"));
    }
    lines.extend(address(&of.url));
    lines.extend(of.waits.iter().map(|wait| {
        let left = minutes(wait.ends_at_ms, now_ms);
        match &wait.cause {
            ProviderWaitCause::Global => format!("asked to wait: resting for {left}"),
            ProviderWaitCause::Search => format!("searches rest for {left}"),
            ProviderWaitCause::Hub => format!("not answering the hub: tried again in {left}"),
            cause => format!("{}: waiting for {left}", said(cause)),
        }
    }));
    if !of.active.is_empty() {
        let count = u32::try_from(of.active.len()).unwrap_or(u32::MAX);
        lines.push(format!("{} running", plural(count, "request", "requests")));
    }
    lines
}

fn credential_line(of: &ProviderCredential) -> String {
    let state = match &of.state {
        CredentialState::None => return "no credential".to_owned(),
        CredentialState::Set => "credential set".to_owned(),
        CredentialState::Unusable => "credential unusable (see the server's log)".to_owned(),
        CredentialState::Refused => "credential refused".to_owned(),
        word @ CredentialState::Unrecognized(_) => format!("credential {}", said(word)),
    };
    let place = match &of.set_by {
        SetBy::Default => "built in",
        SetBy::File => "key file",
        SetBy::Environment => "environment",
        SetBy::Call => "set by a call",
        by => &said(by),
    };
    format!("{state} ({place})")
}

/// Where a provider is asked, and what set that if anything did. A caller who
/// may not see the address is told that there is one of the listener's own.
fn address(url: &OptionalSetting) -> Option<String> {
    let shown = url.value.as_deref().map(safe_text);
    if url.set_by == SetBy::Default {
        return shown;
    }
    let shown = shown.unwrap_or_else(|| "address hidden".to_owned());
    Some(given(shown, &url.set_by))
}

/// How long it is until then, as a person reads it.
pub(crate) fn minutes(at_ms: u64, now_ms: u64) -> String {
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
    fn list_says_what_is_in_the_way() {
        let now = 1_700_000_000_000_u64;
        let list = json!({
            "enabled": {"value": true, "setBy": "default"},
            "globalPause": true,
            "providers": [
                {"key": "musicbrainz", "name": "MusicBrainz", "paceMs": 1100,
                    "capabilities": ["identification", "credits"],
                    "on": {"value": true, "setBy": "default"}, "url": {"setBy": "file"},
                    "options": {}, "pause": false,
                    "waits": [{"cause": "global", "endsAtMs": now + 90_000}],
                    "active": [{"priority": "asked", "startedAtMs": now}]},
                {"key": "discogs", "name": "Discogs", "paceMs": 1100,
                    "capabilities": ["credits"],
                    "credential": {"state": "refused", "setBy": "call"},
                    "on": {"value": true, "setBy": "call"},
                    "url": {"value": "https://api.discogs.com/", "setBy": "default"},
                    "options": {}, "pause": true, "waits": [], "active": []},
                {"key": "itunes", "name": "iTunes", "paceMs": 3200, "capabilities": ["covers"],
                    "on": {"value": false, "setBy": "file"}, "url": {"setBy": "default"},
                    "options": {"searchByNames": {"value": false, "setBy": "file"}},
                    "pause": false, "active": [],
                    "waits": [{"cause": "search", "endsAtMs": now + 3_600_000}]},
            ],
        });
        let expected = "\
Online lookups    on (default), paused

musicbrainz  MusicBrainz
    on (default)
    for identification, credits
    address hidden (config.toml)
    asked to wait: resting for 2 minutes
    1 request running

discogs  Discogs
    on (set by a call), paused
    for credits
    credential refused (set by a call)
    https://api.discogs.com/

itunes  iTunes
    off (config.toml)
    for covers
    search by artist and title: off (config.toml)
    searches rest for 60 minutes
";
        assert_eq!(
            render(&serde_json::from_value(list).unwrap(), now),
            expected
        );
    }

    #[test]
    fn set_is_about_one_provider_or_all() {
        let read = |args: SetProvidersArgs| params(&args, &mut "\n tok \nmore".as_bytes());
        let all = read(SetProvidersArgs {
            enabled: Some(Switch::Off),
            pause: Some(Switch::On),
            ..Default::default()
        })
        .unwrap();
        assert_eq!((all.enabled, all.global_pause), (Some(false), Some(true)));
        assert!(all.providers.is_empty());

        let one = read(SetProvidersArgs {
            provider: Some("discogs".to_owned()),
            enabled: Some(Switch::On),
            credential_file: Some("-".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!((one.enabled, one.global_pause), (None, None));
        let [change] = &*one.providers else {
            panic!("{one:?}");
        };
        assert_eq!((&*change.key, change.on), ("discogs", Some(true)));
        let Patch::Set(secret) = &change.credential else {
            panic!("{change:?}");
        };
        assert_eq!(secret.expose(), "tok");
    }

    #[test]
    fn set_needs_something_to_change() {
        let nothing = SetProvidersArgs {
            provider: Some("discogs".to_owned()),
            ..Default::default()
        };
        let nobody = SetProvidersArgs {
            clear_credential: true,
            ..Default::default()
        };
        let empty = SetProvidersArgs {
            provider: Some("discogs".to_owned()),
            credential_file: Some("-".into()),
            ..Default::default()
        };
        for args in [nothing, nobody, empty] {
            let refused = params(&args, &mut "".as_bytes());
            assert!(matches!(refused, Err(Error::Usage(_))), "{args:?}");
        }
    }
}
