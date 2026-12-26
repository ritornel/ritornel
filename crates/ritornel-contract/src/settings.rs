//! A server's settings: what `server.settings` reports, each value with
//! what gave it, and what `server.setSettings` changes; and a library's,
//! through `library.settings` and `library.setSettings`. See "Settings" in
//! docs/internals/server.md.

use serde::{Deserialize, Serialize};

use crate::{
    Awake, CommandId, DiscFlacCompression, DiscGapMode, DiscOutputFormat, DiscRipMode, Patch,
};

open_enum! {
    /// What gave a setting its value.
    ///
    /// The set is open: a client shows a word a newer server adds as it
    /// came, and decides nothing by it.
    pub enum SetBy {
        /// Neither a start-up setting nor a call: the default, or for the
        /// name, the name the server already had.
        Default = "default",
        /// `config.toml` in the data directory.
        File = "file",
        /// A `RITORNEL_*` environment variable.
        Environment = "environment",
        /// The server's command line.
        Flag = "flag",
        /// A call, `server.setSettings` or `library.setSettings`, and the
        /// server or the library keeps it.
        Call = "call",
    }
}

/// A setting's value, and what gave it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
// Named for what it holds: schemars would call each kind of setting
// `Setting`, and number them in the order it met them.
#[cfg_attr(test, schemars(rename = "Setting_of_{T}"))]
#[serde(rename_all = "camelCase")]
pub struct Setting<T> {
    /// The value the server, or the library, runs with.
    pub value: T,
    /// What gave it.
    pub set_by: SetBy,
}

/// A setting that may have no value, or one the caller may not see, and
/// what gave it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct OptionalSetting {
    /// The value the server runs with. Omitted when there is none, or it
    /// is hidden from the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// What gave it, said even when the value is hidden.
    pub set_by: SetBy,
}

open_enum! {
    /// Which network a server listens on.
    pub enum ListenNetwork {
        /// This machine alone, on `127.0.0.1`.
        Loopback = "loopback",
        /// The private network, for satellites to reach it: every interface,
        /// taking connections only from private addresses.
        Private = "private",
    }
}

/// Where a server is set to listen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ListenOn {
    /// The network.
    pub network: ListenNetwork,
    /// The port it is set to take. 0 asks the system for one. The port it
    /// took is in `server.json`, and differs where the system picked it.
    pub port: u16,
}

/// The least severe level the server logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    /// Errors only.
    Error,
    /// Warnings and errors.
    Warn,
    /// What the server does, as well: the default.
    Info,
    /// More, for finding a fault.
    Debug,
    /// Everything.
    Trace,
}

impl LogLevel {
    /// The level as it is written on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    /// Parses a wire or log-line level name (case-insensitive).
    pub fn parse(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("error") {
            Some(Self::Error)
        } else if name.eq_ignore_ascii_case("warn") {
            Some(Self::Warn)
        } else if name.eq_ignore_ascii_case("info") {
            Some(Self::Info)
        } else if name.eq_ignore_ascii_case("debug") {
            Some(Self::Debug)
        } else if name.eq_ignore_ascii_case("trace") {
            Some(Self::Trace)
        } else {
            None
        }
    }

    /// Numeric severity rank (`trace` = 0 .. `error` = 4), so `entry.severity()
    /// >= min.severity()` checks whether an entry meets a minimum level.
    pub const fn severity(self) -> u8 {
        match self {
            Self::Trace => 0,
            Self::Debug => 1,
            Self::Info => 2,
            Self::Warn => 3,
            Self::Error => 4,
        }
    }
}

/// The hub's defaults for new rips, with the source of each value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RippingSettings {
    /// Folder for new rips. Its path may be hidden from the caller.
    pub output_dir: OptionalSetting,
    pub rip_mode: Setting<DiscRipMode>,
    pub output_format: Setting<DiscOutputFormat>,
    pub flac_compression: Setting<DiscFlacCompression>,
    pub gap_mode: Setting<DiscGapMode>,
    pub compute_replaygain: Setting<bool>,
    pub deemphasize: Setting<bool>,
    pub write_cue: Setting<bool>,
    pub write_log: Setting<bool>,
    pub strict_edges: Setting<bool>,
    pub auto_lookup: Setting<bool>,
    pub eject_after_rip: Setting<bool>,
    pub naming_template: Setting<String>,
}

/// Changes to ripping defaults. Omit a field to keep its value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetRippingSettingsParams {
    /// Send null to return to the default output folder.
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub output_dir: Patch<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub rip_mode: Option<DiscRipMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub output_format: Option<DiscOutputFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub flac_compression: Option<DiscFlacCompression>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub gap_mode: Option<DiscGapMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub compute_replaygain: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub deemphasize: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub write_cue: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub write_log: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub strict_edges: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub auto_lookup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub eject_after_rip: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub naming_template: Option<String>,
}

/// The result of `server.settings`: the settings of the server called,
/// a satellite's own on a satellite.
///
/// A call can change `awake` and `ripping`. The rest are given as the server
/// starts, by a flag, a `RITORNEL_*` variable or `config.toml`, and hold
/// until it starts again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServerSettings {
    /// Ripping defaults, when the server supports them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ripping: Option<RippingSettings>,
    /// Encoder capabilities, effective profiles and cache usage on this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub transcode: Option<crate::transcode::TranscodeStatus>,
    /// What the server is called. With no name given as it starts, it is
    /// the default: the name it already had, which a new server takes
    /// from its computer.
    pub name: Setting<String>,
    /// When it keeps its machine from sleeping for its linked servers.
    pub awake: Setting<Awake>,
    /// The most a satellite's cache of masters pulled from its hub holds,
    /// in bytes. 2 GiB by default.
    pub cache_budget_bytes: Setting<u64>,
    /// Where it is set to listen. By default on loopback, port 4747, and
    /// on a port the system picks when that one is taken.
    pub listen: Setting<ListenOn>,
    /// The least severe level it logs.
    pub log_level: Setting<LogLevel>,
    /// The folder backups are written to, outside the data directory.
    /// With none there is no backup. Its value is hidden from a caller
    /// without `folders:manage`.
    pub backup_dir: OptionalSetting,
}

/// The params of `server.setSettings`: the settings to change, each left
/// out to keep it as it is. At least one is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetServerSettingsParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// When to keep the machine awake from now on.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::link::strict_awake_opt"
    )]
    #[cfg_attr(test, ts(optional))]
    pub awake: Option<Awake>,
    /// Changes to the hub's ripping defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    #[cfg_attr(test, schemars(extend("x-ritornel-since" = 23)))]
    pub ripping: Option<SetRippingSettingsParams>,
}

/// The result of `server.setSettings`: the receipt, and the settings as
/// `server.settings` now reports them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServerSettingsSet {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: crate::Receipt,
    /// The settings, as `server.settings` now reports them.
    pub settings: ServerSettings,
}

/// The result of `library.settings`: the library's settings, each with
/// what gave it. They are kept with the library, on its hub, and a
/// satellite reads its hub's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LibrarySettings {
    /// Whether MusicBrainz may be asked about the library's discs: one album
    /// or folder at a time, when `curation.lookup` asks. Off by default,
    /// until a call turns it on. What the hub looks up by itself, to identify
    /// albums, is apart from it.
    pub lookups: Setting<bool>,
}

/// The params of `library.setSettings`: the settings to change, each left
/// out to keep it as it is. At least one is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetLibrarySettingsParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// Whether MusicBrainz may be asked about the library's discs, one album
    /// or folder at a time, when `curation.lookup` asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub lookups: Option<bool>,
}

/// The result of `library.setSettings`: the receipt, and the settings as
/// this change left them, at the receipt's revision. Sent again, it is
/// answered as it was; `library.settings` says what they are now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LibrarySettingsSet {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: crate::Receipt,
    /// The settings as this change left them.
    pub settings: LibrarySettings,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_is_its_value_and_what_gave_it() {
        let setting = Setting {
            value: Awake::Never,
            set_by: SetBy::Call,
        };
        assert_eq!(
            serde_json::to_value(setting).unwrap(),
            serde_json::json!({ "value": { "type": "never" }, "setBy": "call" })
        );
        let level = Setting {
            value: LogLevel::Warn,
            set_by: SetBy::Environment,
        };
        assert_eq!(
            serde_json::to_value(level).unwrap(),
            serde_json::json!({ "value": "warn", "setBy": "environment" })
        );
    }

    #[test]
    fn a_change_leaves_out_what_it_keeps() {
        let params: SetServerSettingsParams = serde_json::from_value(serde_json::json!({
            "commandId": "command_0190d5a41c2b70008000000000000001"
        }))
        .unwrap();
        assert_eq!(params.awake, None);
        assert_eq!(
            serde_json::to_value(params).unwrap(),
            serde_json::json!({ "commandId": "command_0190d5a41c2b70008000000000000001" })
        );
    }

    #[test]
    fn ripping_defaults_can_clear_the_output_folder() {
        let wire = serde_json::json!({
            "commandId": CommandId::from_bytes([3; 16]),
            "ripping": { "outputDir": null, "autoLookup": false }
        });
        let params: SetServerSettingsParams = serde_json::from_value(wire.clone()).unwrap();
        let ripping = params.ripping.as_ref().unwrap();
        assert_eq!(ripping.output_dir, Patch::Clear);
        assert_eq!(ripping.auto_lookup, Some(false));
        assert_eq!(ripping.rip_mode, None);
        assert_eq!(serde_json::to_value(params).unwrap(), wire);
    }
}
