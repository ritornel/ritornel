//! The store and engine error type.

use std::fmt;

use crate::Id;

/// Why the store or engine refused or failed.
///
/// `Display` is one line that is safe to print and to log: it never carries
/// a key or a token.
#[derive(Debug)]
pub enum Error {
    /// SQLite refused something.
    Sqlite(rusqlite::Error),
    /// The SQLite this program was built with is not the one it was written
    /// for. See "SQLite" in docs/internals/server.md.
    SqliteVersion {
        /// The version found.
        found: &'static str,
    },
    /// A database file would not go into WAL mode.
    NotWal {
        /// The journal mode it stayed in.
        found: String,
    },
    /// The file has tables but no migration ledger, so something else made
    /// it.
    ForeignDatabase,
    /// The database was written by a newer version of this program.
    NewerSchema {
        /// The newest migration the database has.
        found: i64,
        /// The newest migration this program knows.
        known: i64,
    },
    /// A migration this program ships is not the one the database was built
    /// with: its checksum differs from the one recorded when it was applied.
    ChangedMigration {
        /// Which migration.
        version: i64,
    },
    /// The migration ledger skips a number, which this program never does.
    MigrationGap {
        /// The first number that is missing.
        missing: i64,
    },
    /// A migration failed. The database is as it was before that migration.
    MigrationFailed {
        /// Which migration.
        version: i64,
        /// What SQLite said.
        source: rusqlite::Error,
    },
    /// The WAL could not be truncated because a connection was still
    /// reading.
    CheckpointBusy,
    /// The writer thread has stopped, so nothing more can be written.
    WriterStopped,
    /// A write job panicked; any active transaction was rolled back and the
    /// writer continues serving subsequent jobs.
    WriterPanicked,
    /// The writer thread could not be started.
    WriterSpawn(std::io::Error),
    /// The operating system gave no random bytes.
    Entropy(getrandom::Error),
    /// There is no library where one was looked for: the file is missing,
    /// or holds none.
    NoLibrary,
    /// A library was to be created where there is one already.
    LibraryExists,
    /// This server may not write the library: its hub pointer is empty or
    /// names another server. See "Storage split" in docs/internals/server.md.
    NotTheHub {
        /// The library.
        library_id: Id,
        /// The server the pointer names. `None` is a released library.
        hub: Option<Id>,
        /// This server.
        server_id: Id,
    },
    /// A command ID was used again with a request that is not the one it
    /// was first used with.
    CommandMismatch {
        /// The command ID.
        command: Id,
    },
    /// A root of this name is already at another path on this server.
    RootTaken {
        /// The root's name.
        name: String,
    },
    /// The library already has a source of this name on this server.
    SourceExists {
        /// The source there is.
        source: Id,
    },
    /// The library has no such source.
    NoSuchSource,
    /// This server has no path for the root a source names.
    NoRootPath {
        /// The root's name.
        name: String,
    },
    /// A root's folder is missing, is not a folder, has no identity the
    /// system will give, or is empty: the root is offline, not empty, and
    /// nothing in it is marked missing. See "Data directory" in
    /// docs/internals/server.md.
    RootOffline {
        /// Where the root should be.
        path: std::path::PathBuf,
    },
    /// Publishing external state before committing a transaction failed.
    Publish(std::io::Error),
    /// A filesystem operation failed.
    Io(std::io::Error),
    /// Something stored as JSON could not be written or read back.
    Json(serde_json::Error),
    /// A row is not what this program wrote.
    Corrupt(&'static str),
    /// A job was stopped where a test asked it to be, as a crash would stop
    /// it.
    FailPoint,
    /// The library changed between a resolution's plan and its write, so
    /// the plan was not written. It is made again.
    PlanStale,
    /// The listener chose just that album for the release before.
    AlreadyChosen,
    /// A write scoped as [`crate::WriteScope::NonCatalog`] changed the
    /// catalog, which is a bug in that write: it was rolled back.
    CatalogInNonCatalogWrite {
        /// The write's method.
        method: &'static str,
    },
    /// A request names something that is not there.
    NotFound(&'static str),
    /// A request cannot be carried out as it is.
    Invalid(&'static str),
    /// The output failed.
    Playback(String),
    /// The hub could not be reached for a transient playback lookup.
    HubUnreachable(String),
    /// A queue edit was decided on a revision of the queue it has moved
    /// past, so it changed nothing.
    StaleQueue {
        /// The queue's revision now.
        current: i64,
    },
    /// The zones a listener was in were replaced on a revision of them they
    /// have moved past, so nothing was written.
    StaleZones {
        /// The zones' revision now.
        current: i64,
    },
    /// A sync device's rules were replaced on a revision of them they have
    /// moved past, so nothing was written.
    StaleSyncRules {
        /// The rules' revision now.
        current: u64,
    },
    /// The hub cannot take a listen: what it names does not hold together.
    BadListen(&'static str),
    /// A remote hub permanently rejected a listen (for example after a
    /// backup restore) and retrying it would never succeed.
    RejectedListen(String),
    /// A write that only worked out what it would do, and was rolled back
    /// on purpose: the derived history before and after. It never reaches
    /// a caller.
    RolledBack(Vec<String>, Vec<String>),
    /// A write that found nothing to change, and was rolled back so that
    /// it takes no revision. It never reaches a caller.
    Unchanged,
    /// A job's write was stopped before its transaction began because the
    /// job was asked to stop or the server is shutting down.
    JobStopped(crate::JobStop),
    /// More was asked of a job of the same kind and key that is being
    /// cancelled, which will not do it. Asked again once it has ended, it
    /// starts a job of its own.
    JobEnding,
    /// A job of the same kind and key has not ended, and is not what is asked
    /// for. The command is kept for none.
    JobUnderWay,
    /// Scrobbling was to be turned on on a machine whose identity, which it
    /// is bound to, cannot be read.
    NoMachineId,
    /// Derived history is being rebuilt, so what depends on it is not
    /// decided now. It is asked again once the rebuild finishes.
    HistoryRebuilding,
    /// The file chosen for a song a device wants has ReplayGain that has not
    /// been read. A figure that came later would change its tags, so the plan
    /// waits, whether or not the song is on the device already.
    ReplayGainUnread,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(f, "database: {error}"),
            Self::SqliteVersion { found } => write!(
                f,
                "built with SQLite {found}, but this program needs exactly {}",
                crate::SQLITE_VERSION
            ),
            Self::NotWal { found } => write!(
                f,
                "the database would not use a write-ahead log (journal mode {found}); is the \
                 data directory on a local disk?"
            ),
            Self::ForeignDatabase => {
                f.write_str("the database was not made by this program, and is left as it was")
            }
            Self::NewerSchema { found, known } => write!(
                f,
                "the database is at schema version {found}, and this program knows only up to \
                 {known}; run the newer version that wrote it"
            ),
            Self::ChangedMigration { version } => write!(
                f,
                "migration {version} is not the one this database was built with (its checksum \
                 differs)"
            ),
            Self::MigrationGap { missing } => write!(
                f,
                "the database's migration ledger has no migration {missing}"
            ),
            Self::MigrationFailed { version, source } => {
                write!(f, "migration {version} failed: {source}")
            }
            Self::CheckpointBusy => {
                f.write_str("the write-ahead log could not be truncated: a reader was still open")
            }
            Self::WriterStopped => f.write_str("the database writer has stopped"),
            Self::WriterPanicked => f.write_str("a database write failed unexpectedly"),
            Self::WriterSpawn(error) => write!(f, "cannot start the database writer: {error}"),
            Self::Entropy(error) => write!(f, "no random numbers from the system: {error}"),
            Self::NoLibrary => f.write_str("there is no library here"),
            Self::LibraryExists => f.write_str("there is a library here already"),
            Self::NotTheHub {
                library_id,
                hub: Some(hub),
                server_id,
            } => write!(
                f,
                "library {library_id} belongs to server {hub}, and this server is {server_id}: \
                 only the server its hub pointer names may write it"
            ),
            Self::NotTheHub {
                library_id,
                hub: None,
                ..
            } => write!(
                f,
                "library {library_id} has been released: no server may write it until one \
                 adopts it"
            ),
            Self::CommandMismatch { command } => {
                write!(f, "command {command} was sent before with other params")
            }
            Self::RootTaken { name } => {
                write!(f, "this server has a root named {name} at another path")
            }
            Self::SourceExists { source } => {
                write!(f, "the library has a source of that name already: {source}")
            }
            Self::NoSuchSource => f.write_str("the library has no such source"),
            Self::NoRootPath { name } => {
                write!(f, "this server has no path for the root {name}")
            }
            Self::RootOffline { path } => write!(
                f,
                "the root at {} is missing, holds no audio or cannot be told from another disk at its path: it is taken to be offline, and nothing was changed",
                path.display()
            ),
            Self::Publish(error) => write!(f, "publishing before commit: {error}"),
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Json(error) => write!(f, "stored JSON: {error}"),
            Self::Corrupt(what) => {
                write!(f, "the database holds {what} this program did not write")
            }
            Self::FailPoint => f.write_str("stopped at a fail point"),
            Self::PlanStale => f.write_str("the library changed while a resolution was planned"),
            Self::AlreadyChosen => f.write_str("that album is chosen for the release already"),
            Self::CatalogInNonCatalogWrite { method } => write!(
                f,
                "{method}, a write scoped to leave the catalog alone, changed it: rolled back"
            ),
            Self::NotFound(what) | Self::Invalid(what) => f.write_str(what),
            Self::Playback(what) => write!(f, "the output: {what}"),
            Self::HubUnreachable(what) => write!(f, "the hub did not answer: {what}"),
            Self::StaleQueue { current } => write!(
                f,
                "the queue has changed since that edit was decided: it is at revision {current}"
            ),
            Self::StaleZones { current } => write!(
                f,
                "the zones have changed since that set was decided: they are at revision {current}"
            ),
            Self::StaleSyncRules { current } => write!(
                f,
                "the device's rules have changed since that edit was decided: they are at \
                 revision {current}"
            ),
            Self::BadListen(what) => write!(f, "a listen the hub cannot take: {what}"),
            Self::RejectedListen(what) => write!(f, "the hub rejected the listen: {what}"),
            Self::RolledBack(..) => f.write_str("a dry run, rolled back"),
            Self::Unchanged => f.write_str("nothing changed, so nothing was written"),
            Self::JobStopped(crate::JobStop::Cancelled) => f.write_str("the job was cancelled"),
            Self::JobStopped(crate::JobStop::Shutdown) => f.write_str("the server is stopping"),
            Self::JobEnding => {
                f.write_str("a job like this one is being cancelled: ask again once it has ended")
            }
            Self::JobUnderWay => f.write_str("a job like this one has not ended"),
            Self::NoMachineId => {
                f.write_str("this machine's identity, which scrobbling is bound to, cannot be read")
            }
            Self::HistoryRebuilding => {
                f.write_str("history is being derived again: ask again once it has finished")
            }
            Self::ReplayGainUnread => f.write_str(
                "the ReplayGain of the file chosen for a wanted song has not been read yet",
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) | Self::MigrationFailed { source: error, .. } => Some(error),
            Self::WriterSpawn(error) | Self::Publish(error) | Self::Io(error) => Some(error),
            Self::Entropy(error) => Some(error),
            Self::Json(error) => Some(error),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}
