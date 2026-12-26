//! `ritornelctl settings`: the running server's settings, each with what
//! gave it, and changing those a call may change. See "Settings" in
//! docs/internals/server.md.

use std::io::Write;

use ritornel_client::contract::methods::{ServerSetSettings, ServerSettingsCall};
use ritornel_client::contract::{
    Awake, ListenNetwork, ListenOn, NoParams, OptionalSetting, RippingSettings, ServerSettings,
    ServerSettingsSet, SetBy, SetRippingSettingsParams, SetServerSettingsParams, Setting,
};
use ritornel_client::local;

use crate::cli::{AwakeArgs, Error, ServerArgs, SettingsArgs, SettingsCommand};
use crate::discs::Choice;
use crate::server;

pub(crate) fn settings(
    args: &SettingsArgs,
    env: local::Env<'_>,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match &args.command {
        None => {
            let settings = server::ask(&args.server, env, async |client| {
                client.call::<ServerSettingsCall>(&NoParams {}).await
            })?;
            server::print(&args.server, out, &settings, render)
        }
        Some(SettingsCommand::Awake(args)) => {
            let awake = awake(args)?;
            let set = server::ask(&args.server, env, async |client| {
                client
                    .call::<ServerSetSettings>(&SetServerSettingsParams {
                        command_id: (ritornel_client::idempotency_key()?).into(),
                        awake: Some(awake),
                        ripping: None,
                    })
                    .await
            })?;
            server::print(&args.server, out, &set, |set: &ServerSettingsSet| {
                render(&set.settings)
            })
        }
    }
}

/// The wake setting `settings awake` was given.
fn awake(args: &AwakeArgs) -> Result<Awake, Error> {
    match (args.mode.as_str(), args.minutes.as_deref()) {
        ("while-active", None) => Ok(Awake::default()),
        ("while-active", Some(minutes)) => minutes
            .parse()
            .map(|minutes| Awake::WhileActive { minutes })
            .map_err(|_| Error::Usage("while-active takes a whole number of minutes")),
        ("always", None) => Ok(Awake::Always),
        ("never", None) => Ok(Awake::Never),
        _ => Err(Error::Usage(
            "awake is `while-active [<minutes>]`, `always` or `never`",
        )),
    }
}

/// The wake setting, as a person reads it.
pub(crate) fn describe_awake(awake: Awake) -> String {
    match awake {
        Awake::WhileActive { minutes } => {
            format!("while a linked server plays or called in the last {minutes} minutes")
        }
        Awake::Always => "always".to_owned(),
        Awake::Never => "never".to_owned(),
    }
}

/// A cache budget in the exact `GiB` or `MiB` unit `--cache-budget` and
/// `config.toml` accept, falling back to `server::size` otherwise.
fn cache_budget(bytes: u64) -> String {
    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    if bytes > 0 && bytes.is_multiple_of(GIB) {
        format!("{} GiB", bytes / GIB)
    } else if bytes > 0 && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else {
        server::size(bytes)
    }
}

/// Where the server is set to listen, as `--listen` takes it.
fn listen(listen: &ListenOn) -> String {
    match &listen.network {
        ListenNetwork::Loopback => format!("127.0.0.1:{}", listen.port),
        ListenNetwork::Private => format!("private:{}", listen.port),
        ListenNetwork::Unrecognized(word) => format!("{}:{}", server::safe_text(word), listen.port),
    }
}

/// A value, and what gave it: by its wire name when this build does not
/// know it.
pub(crate) fn given(value: String, set_by: &SetBy) -> String {
    let by = match set_by {
        SetBy::Default => "default",
        SetBy::File => "config.toml",
        SetBy::Environment => "environment",
        SetBy::Flag => "command line",
        SetBy::Call => "set by a call",
        SetBy::Unrecognized(word) => &server::safe_text(word),
    };
    format!("{value} ({by})")
}

fn backup_dir(setting: &OptionalSetting) -> &str {
    match setting.value.as_deref() {
        Some(path) => path,
        None if setting.set_by == SetBy::Default => "none",
        None => "hidden",
    }
}

fn render(settings: &ServerSettings) -> String {
    let mut text = server::facts(&[
        (
            "Name",
            given(
                server::safe_text(&settings.name.value),
                &settings.name.set_by,
            ),
        ),
        (
            "Awake",
            given(describe_awake(settings.awake.value), &settings.awake.set_by),
        ),
        (
            "Cache",
            given(
                cache_budget(settings.cache_budget_bytes.value),
                &settings.cache_budget_bytes.set_by,
            ),
        ),
        (
            "Listen",
            given(listen(&settings.listen.value), &settings.listen.set_by),
        ),
        (
            "Log level",
            given(
                settings.log_level.value.as_str().to_owned(),
                &settings.log_level.set_by,
            ),
        ),
        (
            "Backups",
            given(
                server::safe_text(backup_dir(&settings.backup_dir)),
                &settings.backup_dir.set_by,
            ),
        ),
    ]);
    if let Some(defaults) = &settings.ripping {
        text.push_str("\nRipping\n");
        text.push_str(&render_ripping(defaults));
    }
    text
}

pub(crate) async fn ripping(
    args: &ServerArgs,
    changes: SetRippingSettingsParams,
    client: &ritornel_client::Client,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let show = |settings: &ServerSettings| {
        settings.ripping.as_ref().map_or_else(
            || "This server does not report ripping defaults.\n".to_owned(),
            render_ripping,
        )
    };
    if changes == SetRippingSettingsParams::default() {
        let settings = client.call::<ServerSettingsCall>(&NoParams {}).await?;
        server::print(args, out, &settings, show)
    } else {
        let set = client
            .call::<ServerSetSettings>(&SetServerSettingsParams {
                command_id: ritornel_client::idempotency_key()?.into(),
                awake: None,
                ripping: Some(changes),
            })
            .await?;
        server::print(args, out, &set, |set| show(&set.settings))
    }
}

fn render_ripping(r: &RippingSettings) -> String {
    fn choice<T: Choice + Copy>(setting: &Setting<T>) -> String {
        given(setting.value.name().to_owned(), &setting.set_by)
    }
    let flag = |s: &Setting<bool>| given(s.value.to_string(), &s.set_by);
    let folder = server::safe_or(r.output_dir.value.as_deref(), "default or hidden");
    server::facts(&[
        ("Output folder", given(folder, &r.output_dir.set_by)),
        ("Rip mode", choice(&r.rip_mode)),
        ("Format", choice(&r.output_format)),
        ("FLAC compression", choice(&r.flac_compression)),
        ("Gaps", choice(&r.gap_mode)),
        ("ReplayGain", flag(&r.compute_replaygain)),
        ("De-emphasis", flag(&r.deemphasize)),
        ("Cue sheet", flag(&r.write_cue)),
        ("Rip log", flag(&r.write_log)),
        ("Strict edges", flag(&r.strict_edges)),
        ("Automatic lookup", flag(&r.auto_lookup)),
        ("Eject after rip", flag(&r.eject_after_rip)),
        (
            "Naming template",
            given(
                server::safe_text(&r.naming_template.value),
                &r.naming_template.set_by,
            ),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use ritornel_client::contract::{LogLevel, Setting};

    use super::*;

    fn args(mode: &str, minutes: Option<&str>) -> AwakeArgs {
        AwakeArgs {
            mode: mode.to_owned(),
            minutes: minutes.map(str::to_owned),
            ..AwakeArgs::default()
        }
    }

    #[test]
    fn unknown_network_is_shown_escaped() {
        let network = ListenNetwork::parse("tail\rnet");
        assert_eq!(listen(&ListenOn { network, port: 7 }), "tail\\rnet:7");
    }

    #[test]
    fn awake_is_while_active_always_or_never() {
        assert_eq!(
            awake(&args("while-active", None)).unwrap(),
            Awake::default()
        );
        assert_eq!(
            awake(&args("while-active", Some("45"))).unwrap(),
            Awake::WhileActive { minutes: 45 }
        );
        assert_eq!(awake(&args("always", None)).unwrap(), Awake::Always);
        assert_eq!(awake(&args("never", None)).unwrap(), Awake::Never);
        for wrong in [
            args("while-active", Some("soon")),
            args("always", Some("5")),
            args("sometimes", None),
        ] {
            assert!(matches!(awake(&wrong), Err(Error::Usage(_))), "{wrong:?}");
        }
    }

    #[test]
    fn backup_folder_distinguishes_hidden_from_unset() {
        for (set_by, expected) in [
            (SetBy::Default, "none"),
            (SetBy::File, "hidden"),
            (SetBy::Environment, "hidden"),
            (SetBy::Flag, "hidden"),
            (SetBy::Call, "hidden"),
            (SetBy::parse("policy"), "hidden"),
        ] {
            let mut setting = OptionalSetting {
                value: None,
                set_by,
            };
            assert_eq!(backup_dir(&setting), expected, "{:?}", setting.set_by);
            setting.value = Some("daily backups".to_owned());
            assert_eq!(backup_dir(&setting), "daily backups");
        }
    }

    #[test]
    fn each_setting_is_shown_with_what_gave_it() {
        let mut settings = ServerSettings {
            transcode: None,
            ripping: None,
            name: Setting {
                value: "Kitchen Speakers".to_owned(),
                set_by: SetBy::Environment,
            },
            awake: Setting {
                value: Awake::Never,
                set_by: SetBy::Call,
            },
            cache_budget_bytes: Setting {
                value: 512 << 20,
                set_by: SetBy::File,
            },
            listen: Setting {
                value: ListenOn {
                    network: ListenNetwork::Private,
                    port: 4747,
                },
                set_by: SetBy::Flag,
            },
            log_level: Setting {
                value: LogLevel::Info,
                set_by: SetBy::Default,
            },
            backup_dir: OptionalSetting {
                value: None,
                set_by: SetBy::Default,
            },
        };
        assert_eq!(
            render(&settings),
            "\
Name              Kitchen Speakers (environment)
Awake             never (set by a call)
Cache             512 MiB (config.toml)
Listen            private:4747 (command line)
Log level         info (default)
Backups           none (default)
"
        );
        let flag = serde_json::json!({"value":true,"setBy":"default"});
        settings.ripping = Some(
            serde_json::from_value(serde_json::json!({
                "outputDir":{"value":"Music\nCD","setBy":"file"},
                "ripMode":{"value":"test_and_copy","setBy":"call"},
                "outputFormat":{"value":"flac","setBy":"flag"},
                "flacCompression":{"value":"best","setBy":"environment"},
                "gapMode":{"value":"single_file","setBy":"default"},
                "computeReplaygain":flag, "deemphasize":flag, "writeCue":flag, "writeLog":flag,
                "strictEdges":flag, "autoLookup":flag, "ejectAfterRip":flag,
                "namingTemplate":{"value":"track\u{1b}","setBy":"call"}
            }))
            .unwrap(),
        );
        let text = render(&settings);
        for part in [
            "Ripping\n",
            "Music\\nCD (config.toml)",
            "test-and-copy (set by a call)",
            "flac (command line)",
            "best (environment)",
            "single-file (default)",
            "track\\u{1b} (set by a call)",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(text.matches("true (default)").count(), 7);
        assert_eq!(cache_budget(2 << 30), "2 GiB");
        assert_eq!(cache_budget(1025 << 20), "1025 MiB");
        assert_eq!(cache_budget(1536 << 20), "1536 MiB");
        assert_eq!(cache_budget(1024 << 30), "1024 GiB");
        assert_eq!(cache_budget(0), "0 bytes");
        assert_eq!(cache_budget(1000), "1000 bytes");
        assert_eq!(cache_budget(1), "1 byte");
    }

    #[test]
    fn unknown_set_by_is_shown_by_its_wire_name() {
        let policy = SetBy::parse("policy");
        assert_eq!(given("on".to_owned(), &policy), "on (policy)");
        let odd = SetBy::parse("pol\u{1b}icy");
        assert_eq!(given("on".to_owned(), &odd), "on (pol\\u{1b}icy)");
    }
}
