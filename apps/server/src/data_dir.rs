//! The data directory: where it is, and what is in it. See "Data directory"
//! in docs/internals/server.md.
//!
//! ```text
//! <data-dir>/
//!   server.lock    held while running; holds the pid of the server that has it
//!   server.json    how a local client finds the running server
//!   preparing.json what the server is doing before it listens, while that is slow
//!   credential     the local owner's session token; only the OS user can read it
//!   config.toml    optional: the settings needed before a database opens
//!   server.db      what describes this server
//!   library.db     the library, on the server that is its hub
//!   logs/          JSON lines, one file a day
//!   cache/         covers/, made on demand, and tmp/, where each is written first
//!   backups/       made only when a database is migrated with no backup folder
//!                  named, or one that cannot be written: the copy taken
//!                  before, as a way back from it
//!   imports/       runs of streams staged for a dry run, removed at every
//!                  start (`crate::imports`)
//! ```
//!
//! A backup is never written here: it goes to a folder named outside this
//! directory (`crate::backup`).
//!
//! Where the directory is, and the names of `server.lock`, `server.json`,
//! `preparing.json` and `credential`, are the contract's (`ritornel_contract::local`): a local client reads
//! what the server writes here.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ritornel_contract::local;
use ritornel_engine::backup::{Database, check_schema};
use ritornel_engine::{OsEntropy, ScrobblingPlace, ServerStore, SystemClock};

use crate::error::io_error;
use crate::lock::DirLock;
use crate::platform::{close_to_others, create_owner_only, create_private_dir};
use crate::{Env, Error, server_json};

/// Where the data directory is: `--data-dir`, then `RITORNEL_DATA_DIR`, then
/// the platform's default. A relative path is taken from the current
/// directory.
///
/// The order and the default are the contract's, because a local client
/// must look in the same place (`ritornel_contract::local`).
pub(crate) fn resolve(flag: Option<&Path>, env: Env<'_>) -> Result<PathBuf, Error> {
    let chosen = local::data_dir(flag, env).ok_or(Error::NoDataDir)?;
    std::path::absolute(&chosen).map_err(io_error("resolve", &chosen))
}

/// A data directory that exists.
#[derive(Debug, Clone)]
pub(crate) struct DataDir {
    root: PathBuf,
    /// Reads the identity of the machine it is on, if it has one.
    machine_id: fn() -> Option<String>,
}

impl DataDir {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            machine_id: crate::platform::machine_id,
        }
    }

    /// As though it were on the machine `machine_id` reads the identity of.
    #[cfg(test)]
    pub(crate) fn on_machine(self, machine_id: fn() -> Option<String>) -> Self {
        Self { machine_id, ..self }
    }

    /// The service manager needs the log directory before it can launch the
    /// server. Only the server holding the lock prepares the databases.
    pub(crate) fn prepare_logs(&self) -> Result<(), Error> {
        create_private_dir(&self.logs())
    }

    fn prepare_databases(&self) -> Result<(), Error> {
        close_database(&self.server_db())?;
        close_if_there(&self.library_db())
    }

    #[cfg(test)]
    pub(crate) fn prepare(root: PathBuf) -> Result<Self, Error> {
        let dir = HeldDir::take(root)?.dir;
        Ok(dir.on_machine(|| Some("a test's machine".to_owned())))
    }

    /// Makes sure there is a file for a new library that only the OS user
    /// can read, and returns where it is. A library holds what its owner
    /// listened to, and SQLite would make the file readable by everyone.
    pub(crate) fn private_library_db(&self) -> Result<PathBuf, Error> {
        let database = self.library_db();
        close_database(&database)?;
        Ok(database)
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// This machine and this directory: what scrobbling turned on here is
    /// bound to. `None` on a machine whose identity cannot be read.
    pub(crate) fn place(&self) -> Option<ScrobblingPlace> {
        let machine_id = (self.machine_id)()?;
        Some(ScrobblingPlace::new(&machine_id, self.resolved()))
    }

    /// The directory as the system resolves it now, links followed, as
    /// text. A path that is not UTF-8 is given by its bytes in hex, after
    /// `bytes:`, which no absolute path begins with, so no two paths are
    /// one directory.
    fn resolved(&self) -> String {
        let resolved = crate::backup::resolved(&self.root);
        // Asked before it is made plain, which on Windows reads it lossily.
        if resolved.to_str().is_some() {
            return crate::platform::plain_path(&resolved)
                .to_string_lossy()
                .into_owned();
        }
        let bytes = resolved.as_os_str().as_encoded_bytes();
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("bytes:{hex}")
    }

    pub(crate) fn lock_file(&self) -> PathBuf {
        self.root.join(local::SERVER_LOCK)
    }

    pub(crate) fn server_json(&self) -> PathBuf {
        self.root.join(local::SERVER_JSON)
    }

    pub(crate) fn preparing_json(&self) -> PathBuf {
        self.root.join(local::PREPARING_JSON)
    }

    pub(crate) fn credential(&self) -> PathBuf {
        self.root.join(local::CREDENTIAL)
    }

    pub(crate) fn config_toml(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    pub(crate) fn server_db(&self) -> PathBuf {
        self.root.join("server.db")
    }

    pub(crate) fn library_db(&self) -> PathBuf {
        self.root.join("library.db")
    }

    /// Where a database is copied before it is migrated when no backup
    /// folder is named. It is not made until then.
    pub(crate) fn backups(&self) -> PathBuf {
        self.root.join("backups")
    }

    /// Where runs of streams are staged.
    pub(crate) fn imports(&self) -> PathBuf {
        self.root.join("imports")
    }

    pub(crate) fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// The built-in cache root, made if it is missing: `covers/` and
    /// `tmp/` are in it. Nothing in it need be backed up.
    pub(crate) fn cache(&self) -> Result<PathBuf, Error> {
        let cache = self.root.join("cache");
        create_private_dir(&cache)?;
        Ok(cache)
    }
}

/// Makes sure the database file at `path` exists and that only the OS user
/// can read it.
///
/// SQLite keeps the mode of a file it finds, and gives the same mode to the
/// write-ahead log it puts beside it. The mode asked for here applies only
/// to a file this call creates, so one that was already there is closed as
/// well, with any log left beside it.
fn close_database(database: &Path) -> Result<(), Error> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    create_owner_only(&mut options);
    options
        .open(database)
        .map_err(io_error("create", database))?;
    close_if_there(database)
}

/// Closes the database file at `path` to everyone but the OS user, with any
/// log left beside it, if they are there.
fn close_if_there(database: &Path) -> Result<(), Error> {
    for suffix in ["", "-wal", "-shm"] {
        let mut file = database.to_owned().into_os_string();
        file.push(suffix);
        let file = PathBuf::from(file);
        match close_to_others(&file) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                return Err(io_error("close", &file)(error));
            }
            _ => {}
        }
    }
    Ok(())
}

/// A data directory this process holds: it exists, this process has its
/// lock, and whatever `server.json` and `preparing.json` said before is
/// gone. From taking it to
/// dropping it, this is the only server on the directory.
#[derive(Debug)]
pub struct HeldDir {
    dir: DataDir,
    _lock: DirLock,
}

impl HeldDir {
    /// Makes sure the directory exists and takes its lock. It fails with
    /// [`Error::InUse`] if another server has it, and refuses a database
    /// whose migration ledger this program does not know or cannot read,
    /// such as one from another release, leaving the directory as it was
    /// but for the lock file and the `-shm` index beside a database left
    /// with a non-empty `-wal`.
    pub fn take(root: PathBuf) -> Result<Self, Error> {
        Self::take_if(root, |dir| {
            check_schema(&dir.server_db(), Database::Server).map_err(Error::Store)?;
            check_schema(&dir.library_db(), Database::Library).map_err(Error::Library)
        })
    }

    /// Takes the lock as [`HeldDir::take`] does, and runs `check` in place
    /// of its schema check before anything else in the directory is
    /// removed, created or closed to others. A directory `check` refuses is
    /// left as it was, but for the lock file.
    pub(crate) fn take_if(
        root: PathBuf,
        check: impl FnOnce(&DataDir) -> Result<(), Error>,
    ) -> Result<Self, Error> {
        create_private_dir(&root)?;
        let held = Self::take_existing(root)?;
        check(held.dir())?;
        let dir = held.dir();
        // Whatever `server.json` and `preparing.json` say now, a server
        // that is gone wrote them.
        server_json::remove(&dir.server_json())?;
        server_json::remove(&dir.preparing_json())?;
        crate::platform::check_secret_files(dir.root())?;
        dir.prepare_logs()?;
        dir.prepare_databases()?;
        Ok(held)
    }

    /// Takes the lock of an existing data directory without creating missing
    /// directories or databases. Fails with `Error::Io` (`NotFound`) if the
    /// directory does not exist, or [`Error::InUse`] if another server holds
    /// its lock.
    pub(crate) fn take_existing(root: PathBuf) -> Result<Self, Error> {
        if !root.is_dir() {
            return Err(io_error("open", &root)(std::io::Error::new(
                ErrorKind::NotFound,
                "data directory does not exist",
            )));
        }
        let dir = DataDir::new(root);
        let lock = DirLock::acquire(dir.root(), &dir.lock_file()).map_err(|error| match error {
            Error::InUse {
                dir: root,
                pid: Some(pid),
                ..
            } => Error::InUse {
                endpoint: server_json::endpoint_of(&dir.server_json(), pid),
                dir: root,
                pid: Some(pid),
            },
            other => other,
        })?;
        Ok(Self { dir, _lock: lock })
    }

    /// As [`DataDir::on_machine`].
    #[cfg(test)]
    pub(crate) fn on_machine(self, machine_id: fn() -> Option<String>) -> Self {
        Self {
            dir: self.dir.on_machine(machine_id),
            ..self
        }
    }

    pub(crate) fn dir(&self) -> &DataDir {
        &self.dir
    }
}

/// Opens a stopped server for local maintenance without creating or migrating it.
pub(crate) fn open_existing(
    data_dir: Option<&Path>,
    env: Env<'_>,
) -> Result<(HeldDir, ServerStore), Error> {
    let resolved = resolve(data_dir, env)?;
    let held = HeldDir::take_existing(resolved)?;
    let db = held.dir().server_db();
    if !db.is_file() {
        return Err(io_error("open", &db)(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no server.db in data directory",
        )));
    }
    let store = ServerStore::open_existing(&db, Arc::new(SystemClock), Arc::new(OsEntropy))?;
    Ok((held, store))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Scratch, env};

    #[test]
    fn the_flag_wins_then_the_variable_then_the_default() {
        // Absolute on this platform: Windows takes `/from` as on the
        // current drive.
        let (flag, from_env) = if cfg!(windows) {
            (r"C:\from\flag", r"C:\from\env")
        } else {
            ("/from/flag", "/from/env")
        };
        let home = ("HOME", "/home/pat");
        let local_app_data = ("LOCALAPPDATA", r"C:\Users\pat\AppData\Local");
        let both = [(local::DATA_DIR_VAR, from_env), home, local_app_data];
        let both = env(&both);
        assert_eq!(
            resolve(Some(Path::new(flag)), &both).unwrap(),
            Path::new(flag)
        );
        assert_eq!(resolve(None, &both).unwrap(), Path::new(from_env));

        let home_only = [home, local_app_data];
        let home_only = env(&home_only);
        assert_eq!(
            resolve(None, &home_only).unwrap(),
            local::default_data_dir(&home_only).unwrap()
        );
    }

    #[test]
    fn with_nothing_to_go_on_there_is_no_data_directory() {
        let refused = resolve(None, &env(&[]));
        assert!(matches!(refused, Err(Error::NoDataDir)), "{refused:?}");
    }

    #[test]
    fn a_relative_path_is_taken_from_the_current_directory() {
        let resolved = resolve(Some(Path::new("some/where")), &env(&[])).unwrap();
        assert_eq!(
            resolved,
            std::env::current_dir().unwrap().join("some/where")
        );
    }

    #[test]
    fn a_server_with_no_library_is_not_given_a_library_file() {
        let scratch = Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        assert!(!dir.library_db().exists());
    }

    #[test]
    fn preparing_again_leaves_what_is_there() {
        let scratch = Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        std::fs::write(dir.server_db(), b"not really a database").unwrap();
        DataDir::prepare(dir.root().to_owned()).unwrap();
        assert_eq!(
            std::fs::read(dir.server_db()).unwrap(),
            b"not really a database"
        );
    }

    #[test]
    fn a_held_directory_is_refused_to_the_next_taker_until_it_is_let_go() {
        let scratch = Scratch::new();
        let root = scratch.path().join("data");
        let held = HeldDir::take(root.clone()).unwrap();
        assert_eq!(held.dir().root(), root);

        let refused = HeldDir::take(root.clone());
        let Err(Error::InUse { dir, pid, endpoint }) = &refused else {
            panic!("{refused:?}");
        };
        assert_eq!((dir, *pid), (&root, Some(std::process::id())));
        // The holder has not said where it listens.
        assert_eq!(*endpoint, None);

        drop(held);
        HeldDir::take(root).unwrap();
    }

    #[test]
    fn the_refusal_names_the_endpoint_once_the_holder_has_published_one() {
        let scratch = Scratch::new();
        let root = scratch.path().join("data");
        let held = HeldDir::take(root.clone()).unwrap();
        let endpoint = std::net::SocketAddr::from(([127, 0, 0, 1], 4747));
        let _published = server_json::ServerJson::publish(
            &held.dir().server_json(),
            endpoint,
            ritornel_contract::Id::from_bytes([0x11; 16]),
        )
        .unwrap();

        let refused = HeldDir::take(root.clone()).unwrap_err();
        assert_eq!(
            refused.to_string(),
            format!(
                "data directory in use by pid {} at 127.0.0.1:4747: {}",
                std::process::id(),
                root.display()
            )
        );
    }

    #[test]
    fn taking_a_directory_removes_the_server_json_a_dead_server_left() {
        let scratch = Scratch::new();
        let root = scratch.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("server.json"), "left behind").unwrap();
        std::fs::write(root.join("preparing.json"), "left behind").unwrap();
        let held = HeldDir::take(root).unwrap();
        assert!(!held.dir().server_json().exists());
        assert!(!held.dir().preparing_json().exists());
    }

    #[test]
    fn a_held_lock_stops_startup_before_creating_logs_or_databases() {
        let scratch = Scratch::new();
        let root = scratch.path().join("data");
        std::fs::create_dir_all(&root).unwrap();
        let _lock = DirLock::acquire(&root, &root.join(local::SERVER_LOCK)).unwrap();
        std::fs::write(root.join("server.json"), "active").unwrap();

        let refused = HeldDir::take(root.clone());
        assert!(matches!(refused, Err(Error::InUse { .. })), "{refused:?}");
        assert!(!root.join("logs").exists());
        assert!(!root.join("server.db").exists());
        assert!(!root.join("library.db").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("server.json")).unwrap(),
            "active"
        );
    }

    #[test]
    fn prepare_logs_creates_only_the_log_directory_without_touching_databases() {
        let scratch = Scratch::new();
        let root = scratch.path().join("deep/service-data");
        let dir = DataDir::new(root.clone());
        dir.prepare_logs().unwrap();
        assert!(dir.logs().is_dir());
        assert!(!dir.server_db().exists());
        assert!(!dir.library_db().exists());
        crate::platform::assert_private_mode(&root);
        crate::platform::assert_private_mode(&dir.logs());
    }
}
