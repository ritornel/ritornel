//! What a server and the clients on its machine agree on outside the
//! socket: where the data directory is, the lock that says a server is
//! alive on it, the shape of `server.json` and of `preparing.json`, and the
//! name of the credential file. See "Process lifecycle" in docs/internals/server.md.
//!
//! It is here because the server writes these and a local client reads
//! them, and this is the one crate both may depend on. Nothing here touches
//! a file: the server does the writing and `ritornel-client` the reading.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Id;

/// The environment variable that names the data directory.
pub const DATA_DIR_VAR: &str = "RITORNEL_DATA_DIR";

/// The file in the data directory that a running server holds an exclusive
/// advisory lock on for the whole of its life, with its pid in it as text
/// on one line.
///
/// The system drops the lock when the process ends, however it ends, so the
/// lock being held is what says a server is alive. `server.json` cannot say
/// it: a server that was killed leaves that file behind. A client therefore
/// tries the lock before it believes `server.json`, and believes it only if
/// both name the same pid ([`lock_holder`]). Only the user who owns the
/// data directory can open the lock file, so nobody else can hold it.
///
/// On Unix the lock is `flock` on the whole file, taken exclusively by the
/// server and shared, for an instant, by a client that asks. Windows
/// enforces a lock: bytes held exclusively cannot be read through another
/// handle. So a server there holds [`WINDOWS_LOCK_BYTE`] alone, past the
/// end of the file, and its pid stays readable. A client asks as on Unix,
/// with a shared lock on the whole file, which covers that byte.
pub const SERVER_LOCK: &str = "server.lock";

/// The one byte of [`SERVER_LOCK`] that a server on Windows holds
/// exclusively for its life: the last byte a lock on the whole file covers,
/// as the standard library takes one there (`u64::MAX` bytes from 0), and
/// far past anything the file holds.
pub const WINDOWS_LOCK_BYTE: u64 = u64::MAX - 1;

/// The pid that the text of [`SERVER_LOCK`] names, if it names one. It
/// names none for the instant between a server taking the lock and writing
/// its pid.
pub fn lock_holder(text: &str) -> Option<u32> {
    text.trim().parse().ok()
}

/// The file in the data directory that says where the running server is.
pub const SERVER_JSON: &str = "server.json";

/// The file in the data directory that says what a server is doing before
/// it listens, while that takes more than a moment: copying the databases,
/// migrating them, catching up the catalog, deriving history again, or
/// reading ReplayGain levels. It holds a [`PreparingJson`], and is there
/// only for steps that outlast a readiness poll, retired when idle and
/// removed once `server.json` is written.
///
/// As with `server.json`, a client believes it only while [`SERVER_LOCK`]
/// is held and names the same pid: a server that was killed while
/// preparing leaves it behind.
pub const PREPARING_JSON: &str = "preparing.json";

/// The file in the data directory that holds the local owner's session
/// token, on one line. Only the OS user can read it, and a program that can
/// holds an `owner` session, with every permission.
pub const CREDENTIAL: &str = "credential";

/// The first word of the one line `ritornel-server serve` prints on standard
/// output, once it can be found and stopped: `ready pid=<pid>
/// server_id=<id>`. A launcher waits for it.
pub const READY: &str = "ready";

/// The exit code `ritornel-server serve` reserves for one case: another
/// server holds the data directory. A launcher that lost the race to start
/// one goes back to finding the one that won.
pub const EXIT_IN_USE: u8 = 3;

/// How a program reads an environment variable. It is passed in, so that a
/// test can say what the environment holds without changing its own.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// Where the data directory is: `flag` (`--data-dir`), then
/// [`DATA_DIR_VAR`], then the platform's default. `None` when none of the
/// three says. A relative path is returned as it was given.
pub fn data_dir(flag: Option<&Path>, env: Env<'_>) -> Option<PathBuf> {
    flag.map(Path::to_owned)
        .or_else(|| set(env, DATA_DIR_VAR))
        .or_else(|| default_data_dir(env))
}

/// A variable's value as a path, unless it is unset or empty.
pub(crate) fn set(env: Env<'_>, name: &str) -> Option<PathBuf> {
    env(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The system's default data directory: `~/Library/Application
/// Support/Ritornel` on a Mac, `%LOCALAPPDATA%\Ritornel` on Windows, and
/// elsewhere `$XDG_DATA_HOME/ritornel`, which is `~/.local/share/ritornel`
/// unless the user moved it. Each is explained where it is chosen, in this
/// crate's `platform` module.
pub fn default_data_dir(env: Env<'_>) -> Option<PathBuf> {
    crate::platform::default_data_dir(env)
}

/// What `server.json` holds: how a local client finds the running server.
///
/// A client must not trust it alone. A server that was killed leaves it
/// behind, and its port may have gone to anything. A client believes the
/// file only while [`SERVER_LOCK`] is held and names the same pid, and
/// sends a credential to nothing else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServerJson {
    /// The server's process.
    pub pid: u32,
    /// Where the server listens: an address and the port really bound,
    /// such as `127.0.0.1:4747`. It is always the address as digits and
    /// never a name like `localhost`, because a page's content security
    /// policy matches the host as written.
    pub endpoint: SocketAddr,
    /// The server's ID.
    #[cfg_attr(test, schemars(with = "String"))]
    pub server_id: Id,
    /// The [contract version](crate::CONTRACT_VERSION) the server speaks.
    pub contract_version: u32,
    /// The minimum [contract version](crate::MIN_CONTRACT_VERSION) the server
    /// accepts. Absent in files written by older releases, which fall back to
    /// `contract_version`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_contract_version: Option<u32>,
}

impl ServerJson {
    /// The server's effective compatibility floor.
    pub const fn effective_min_contract_version(&self) -> u32 {
        match self.min_contract_version {
            Some(version) => version,
            None => self.contract_version,
        }
    }
}

/// What `preparing.json` holds: the server's process, coarse step for older
/// readers, and optional finer phase and measured counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PreparingJson {
    /// The server's process.
    pub pid: u32,
    /// Coarse step kept for older local readers (`backup`, `migration`, `history`).
    pub step: Preparing,
    /// Finer phase within `step` (for example `catalog` or `gain`). Absent in
    /// files written by older servers and ignored by older readers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<PreparingPhase>,
    /// Measured items completed in the current phase, when countable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<u64>,
    /// Measured total items in the current phase, when countable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
}

impl PreparingJson {
    /// Builds a `preparing.json` payload for `phase` and optional measured
    /// `(done, total)` progress, filling `step` for older local readers.
    pub fn new(pid: u32, phase: PreparingPhase, progress: Option<(u64, u64)>) -> Self {
        let (done, total) = match progress {
            Some((done, total)) if total > 0 => (Some(done.min(total)), Some(total)),
            _ => (None, None),
        };
        Self {
            pid,
            step: phase.coarse_step(),
            phase: Some(phase),
            done,
            total,
        }
    }

    /// Converts the file payload into a validated [`PreparingStatus`].
    pub fn status(&self) -> PreparingStatus {
        let phase = match &self.phase {
            Some(phase) => phase.clone(),
            None => PreparingPhase::from(self.step),
        };
        let (done, total) = match (self.done, self.total) {
            (Some(done), Some(total)) if total > 0 && done <= total => (Some(done), Some(total)),
            _ => (None, None),
        };
        PreparingStatus {
            step: self.step,
            phase,
            done,
            total,
        }
    }
}

/// What a server is doing before it listens, in the order it does them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Preparing {
    /// Copying the databases, before a migration.
    Backup,
    /// Migrating a database to this program's schema.
    Migration,
    /// Deriving history again under this program's play rule.
    History,
}

/// The specific pre-listen phase a server is running.
///
/// Unknown phase names written by a newer server deserialize as
/// [`PreparingPhase::Unrecognized`] so older local readers still accept the
/// file and can fall back to [`PreparingJson::step`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[cfg_attr(test, schemars(extend("x-ritornel-enum-class" = "open")))]
pub enum PreparingPhase {
    /// Copying the databases before migrating them.
    #[cfg_attr(test, schemars(rename = "backup"))]
    Backup,
    /// Migrating a database to this build's schema.
    #[cfg_attr(test, schemars(rename = "migration"))]
    Migration,
    /// Catching up or rebuilding derived catalog projections.
    #[cfg_attr(test, schemars(rename = "catalog"))]
    Catalog,
    /// Deriving listening history again under this build's play rule.
    #[cfg_attr(test, schemars(rename = "history"))]
    History,
    /// Reading ReplayGain tags from previously scanned files.
    #[cfg_attr(test, schemars(rename = "gain"))]
    Gain,
    /// A phase name written by a newer server.
    #[cfg_attr(test, schemars(skip))]
    Unrecognized(String),
}

impl PreparingPhase {
    /// The coarse [`Preparing`] step that older local readers understand.
    pub const fn coarse_step(&self) -> Preparing {
        match self {
            Self::Backup => Preparing::Backup,
            Self::Migration | Self::Catalog | Self::Gain | Self::Unrecognized(_) => {
                Preparing::Migration
            }
            Self::History => Preparing::History,
        }
    }

    /// The phase name as written in `preparing.json`.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Backup => "backup",
            Self::Migration => "migration",
            Self::Catalog => "catalog",
            Self::History => "history",
            Self::Gain => "gain",
            Self::Unrecognized(word) => word,
        }
    }
}

impl From<Preparing> for PreparingPhase {
    fn from(step: Preparing) -> Self {
        match step {
            Preparing::Backup => Self::Backup,
            Preparing::Migration => Self::Migration,
            Preparing::History => Self::History,
        }
    }
}

impl Serialize for PreparingPhase {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PreparingPhase {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let word = String::deserialize(deserializer)?;
        Ok(match word.as_str() {
            "backup" => Self::Backup,
            "migration" => Self::Migration,
            "catalog" => Self::Catalog,
            "history" => Self::History,
            "gain" => Self::Gain,
            _ => Self::Unrecognized(word),
        })
    }
}

/// Validated readiness status read from a live server's `preparing.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparingStatus {
    /// Coarse step (`backup`, `migration`, `history`).
    pub step: Preparing,
    /// Specific phase reported by the server, or derived from `step` on older
    /// servers.
    pub phase: PreparingPhase,
    /// Measured items finished in the current phase, when valid and countable.
    pub done: Option<u64>,
    /// Measured total items in the current phase, when valid and countable.
    pub total: Option<u64>,
}

impl PreparingStatus {
    /// Measured `(done, total)` progress for this phase, when both are present
    /// and valid (`total > 0` and `done <= total`).
    pub const fn progress(&self) -> Option<(u64, u64)> {
        match (self.done, self.total) {
            (Some(done), Some(total)) if total > 0 && done <= total => Some((done, total)),
            _ => None,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use serde_json::json;

    use super::*;

    /// An environment that holds exactly `variables`.
    pub(crate) fn env(variables: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let variables: Vec<(String, OsString)> = variables
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |wanted| {
            variables
                .iter()
                .find(|(name, _)| name == wanted)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn the_flag_wins_then_the_variable_then_the_default() {
        let both = env(&[
            (DATA_DIR_VAR, "/from/env"),
            ("HOME", "/home/pat"),
            ("LOCALAPPDATA", r"C:\Users\pat\AppData\Local"),
        ]);
        assert_eq!(
            data_dir(Some(Path::new("/from/flag")), &both).unwrap(),
            Path::new("/from/flag")
        );
        assert_eq!(data_dir(None, &both).unwrap(), Path::new("/from/env"));

        let home_only = env(&[
            ("HOME", "/home/pat"),
            ("LOCALAPPDATA", r"C:\Users\pat\AppData\Local"),
        ]);
        assert_eq!(
            data_dir(None, &home_only).unwrap(),
            default_data_dir(&home_only).unwrap()
        );
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        let empty = env(&[
            (DATA_DIR_VAR, ""),
            ("HOME", "/home/pat"),
            ("LOCALAPPDATA", r"C:\Users\pat\AppData\Local"),
        ]);
        assert_eq!(
            data_dir(None, &empty).unwrap(),
            default_data_dir(&empty).unwrap()
        );
    }

    #[test]
    fn with_nothing_to_go_on_there_is_no_data_directory() {
        assert_eq!(data_dir(None, &env(&[])), None);
    }

    #[test]
    fn a_relative_path_is_returned_as_it_was_given() {
        assert_eq!(
            data_dir(Some(Path::new("some/where")), &env(&[])).unwrap(),
            Path::new("some/where")
        );
    }

    #[test]
    fn the_lock_file_names_its_holder_as_a_number_on_a_line() {
        assert_eq!(lock_holder("4312\n"), Some(4312));
        assert_eq!(lock_holder("4312"), Some(4312));
        for none in ["", "\n", "pid 4312", "-1", "4312 4313"] {
            assert_eq!(lock_holder(none), None, "{none:?}");
        }
    }

    #[test]
    fn server_json_names_the_process_the_endpoint_the_server_and_the_contract() {
        let contents = ServerJson {
            pid: 4312,
            endpoint: SocketAddr::from(([127, 0, 0, 1], 4747)),
            server_id: Id::from_bytes([0x11; 16]),
            contract_version: 14,
            min_contract_version: Some(14),
        };
        let wire = json!({
            "pid": 4312,
            "endpoint": "127.0.0.1:4747",
            "serverId": "11111111-1111-1111-1111-111111111111",
            "contractVersion": 14,
            "minContractVersion": 14,
        });
        assert_eq!(serde_json::to_value(&contents).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<ServerJson>(wire).unwrap(),
            contents
        );
        // Older server.json without minContractVersion still parses and falls back.
        let legacy: ServerJson = serde_json::from_value(json!({
            "pid": 4312,
            "endpoint": "127.0.0.1:4747",
            "serverId": "11111111-1111-1111-1111-111111111111",
            "contractVersion": 12,
        }))
        .unwrap();
        assert_eq!(legacy.effective_min_contract_version(), 12);
    }

    #[test]
    fn an_endpoint_that_is_a_name_is_not_read() {
        let named = json!({
            "pid": 4312,
            "endpoint": "localhost:4747",
            "serverId": "11111111-1111-1111-1111-111111111111",
            "contractVersion": 0,
        });
        assert!(serde_json::from_value::<ServerJson>(named).is_err());
    }

    #[test]
    fn preparing_json_names_the_process_and_the_step() {
        let legacy_wire = json!({ "pid": 4312, "step": "migration" });
        let legacy: PreparingJson = serde_json::from_value(legacy_wire).unwrap();
        assert_eq!(
            legacy.status(),
            PreparingStatus {
                step: Preparing::Migration,
                phase: PreparingPhase::Migration,
                done: None,
                total: None,
            }
        );

        let catalog = PreparingJson::new(4312, PreparingPhase::Catalog, Some((6_000, 12_000)));
        let wire = json!({
            "pid": 4312,
            "step": "migration",
            "phase": "catalog",
            "done": 6000,
            "total": 12000,
        });
        assert_eq!(serde_json::to_value(&catalog).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<PreparingJson>(wire).unwrap(),
            catalog
        );

        // Older readers that only know `pid` and `step` keep decoding every phase.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct OlderReader {
            pid: u32,
            step: Preparing,
        }
        for (phase, expected_step) in [
            (PreparingPhase::Backup, Preparing::Backup),
            (PreparingPhase::Migration, Preparing::Migration),
            (PreparingPhase::Catalog, Preparing::Migration),
            (PreparingPhase::History, Preparing::History),
            (PreparingPhase::Gain, Preparing::Migration),
        ] {
            let payload = PreparingJson::new(4312, phase, Some((5, 10)));
            let raw = serde_json::to_string(&payload).unwrap();
            let old: OlderReader = serde_json::from_str(&raw).unwrap();
            assert_eq!((old.pid, old.step), (4312, expected_step));
        }

        // Unknown future phases stay readable and out-of-range counts are ignored.
        let future: PreparingJson = serde_json::from_value(json!({
            "pid": 4312,
            "step": "migration",
            "phase": "future_work",
            "done": 15,
            "total": 10,
        }))
        .unwrap();
        assert_eq!(
            future.status(),
            PreparingStatus {
                step: Preparing::Migration,
                phase: PreparingPhase::Unrecognized("future_work".into()),
                done: None,
                total: None,
            }
        );
    }
}
