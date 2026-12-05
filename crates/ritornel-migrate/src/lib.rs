//! One-way importers from a `v0.1` install's databases to `v0.2`'s.
//!
//! An importer reads the old file without writing it or anything beside it,
//! and writes a new file, all or nothing. It refuses, before writing
//! anything, a file it cannot carry over whole, and says what to do about
//! it. Every row of a `server.db` is accounted for in a [`Ledger`]: copied
//! into a `v0.2` table, or dropped because `v0.2` keeps nothing like it.
//! Every table of a `library.db` is copied whole, and a
//! [`library_db::Copied`] says how many rows went into each.
//!
//! [`server_db`] imports `server.db`. A satellite's cutover is
//! [`server_db::import_satellite`] alone; a hub's is [`library_db::import_hub`],
//! which also imports `library.db` and takes the hub's sync choices and
//! ejections from [`server_db::V01Server`] into it.

use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension};
use tempfile::{NamedTempFile, TempDir};

pub mod library_db;
mod library_history;
pub mod server_db;

/// Why an import refused or failed. Nothing is written at the destination
/// when it does, unless the message says what is: a hub's files put in
/// place whose folder's list may not be on disk, or a `library.db` that
/// could not be removed again when its `server.db` could not be put beside
/// it.
#[derive(Debug)]
pub enum Error {
    /// The source cannot be imported as it is. The message says why and
    /// what to do.
    Refused(String),
    /// A row would not go into its `v0.2` table.
    Copy {
        /// The `v0.1` table.
        from: &'static str,
        /// The `v0.2` table.
        into: &'static str,
        /// What SQLite said.
        source: rusqlite::Error,
    },
    /// SQLite refused something else.
    Sqlite(rusqlite::Error),
    /// The `v0.2` schema could not be made.
    Store(ritornel_store::Error),
    /// A file could not be read or written.
    Io(std::io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => f.write_str(why),
            Self::Copy { from, into, source } => {
                write!(f, "copying v0.1 {from} into v0.2 {into}: {source}")
            }
            Self::Sqlite(error) => write!(f, "SQLite: {error}"),
            Self::Store(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<ritornel_store::Error> for Error {
    fn from(error: ritornel_store::Error) -> Self {
        Self::Store(error)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Where the rows of a `v0.1` database went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ledger {
    /// One line per `v0.1` table and destination, in the order written.
    pub lines: Vec<Line>,
}

/// Some rows of one `v0.1` table, and where they went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// The `v0.1` table.
    pub from: &'static str,
    /// How many rows.
    pub rows: i64,
    /// The `v0.2` table or column they went into, or `None` when they were
    /// dropped.
    pub into: Option<&'static str>,
}

impl Ledger {
    /// How many rows of `from` went into `into` (`None`: were dropped).
    pub fn rows(&self, from: &str, into: Option<&str>) -> i64 {
        self.lines
            .iter()
            .filter(|line| line.from == from && line.into == into)
            .map(|line| line.rows)
            .sum()
    }

    fn push(&mut self, from: &'static str, rows: i64, into: Option<&'static str>) {
        self.lines.push(Line { from, rows, into });
    }
}

impl fmt::Display for Ledger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{:<22} {:>9}  v0.2", "v0.1", "rows")?;
        for line in &self.lines {
            let into = line.into.unwrap_or("(dropped)");
            writeln!(f, "{:<22} {:>9}  {into}", line.from, line.rows)?;
        }
        Ok(())
    }
}

/// Makes a new database at `destination` with `fill`, all or nothing.
///
/// It refuses if anything is at `destination`, or at the journal and WAL
/// paths beside it, or if `destination` is named as a journal or WAL is.
/// The database is [`staged`] beside it and moved into place, never over a
/// file. If anything fails, the file beside it is removed and nothing is at
/// `destination`.
pub fn write_new<T>(
    destination: &Path,
    fill: impl FnOnce(&mut Connection) -> Result<T, Error>,
) -> Result<T, Error> {
    vacant(destination)?;
    let (file, filled) = staged(folder(destination), fill)?;
    file.persist_noclobber(destination)
        .map_err(|error| error.error)?;
    Ok(filled)
}

/// A new database made by `fill` in a file in `folder`, and on disk: readable
/// and writable by its owner only on Unix, and removed when dropped.
pub(crate) fn staged<T>(
    folder: &Path,
    fill: impl FnOnce(&mut Connection) -> Result<T, Error>,
) -> Result<(NamedTempFile, T), Error> {
    let file = scratch(folder)?;
    let mut connection = Connection::open(file.path())?;
    let filled = fill(&mut connection)?;
    connection.close().map_err(|(_, error)| error)?;
    file.as_file().sync_all()?;
    Ok((file, filled))
}

/// Refuses a `destination` that something is at, or that is named as a
/// journal or WAL is, as [`write_new`] does, so an import can refuse before
/// it does any work.
pub(crate) fn vacant(destination: &Path) -> Result<(), Error> {
    unlike_sidecar(destination)?;
    // SQLite would take a journal or WAL file left there for the new
    // database's own, and play it into it.
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let taken = with_suffix(destination, suffix);
        if taken.symlink_metadata().is_ok() {
            return Err(Error::Refused(format!(
                "{} already exists; name a path where nothing is",
                taken.display()
            )));
        }
    }
    Ok(())
}

/// Refuses a `path` named as a database's journal or WAL is. A database
/// beside it would take what is there for its own, and delete or play it in
/// when next opened.
pub(crate) fn unlike_sidecar(path: &Path) -> Result<(), Error> {
    // Folders may not tell `-WAL` from `-wal`.
    let name = path.file_name().unwrap_or_default().to_ascii_lowercase();
    for suffix in ["-journal", "-wal", "-shm"] {
        if name.to_string_lossy().ends_with(suffix) {
            return Err(refused(format!(
                "{} is named as a database's journal or WAL is; name another path",
                path.display()
            )));
        }
    }
    Ok(())
}

/// The folder `path` is in.
pub(crate) fn folder(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// A new empty file in `folder`, removed when it is dropped.
pub(crate) fn scratch(folder: &Path) -> Result<NamedTempFile, Error> {
    Ok(tempfile::Builder::new()
        .prefix(".ritornel-migrate-")
        .tempfile_in(folder)?)
}

/// `path` with `suffix` after its name, as SQLite names a journal or WAL.
pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut named = path.as_os_str().to_owned();
    named.push(suffix);
    named.into()
}

/// A `v0.1` database open read-only, and the private copy it was read
/// from, if it was.
#[derive(Debug)]
pub(crate) struct Source {
    connection: Connection,
    _copy: Option<TempDir>,
}

impl Deref for Source {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.connection
    }
}

/// Opens the `v0.1` database at `path` without writing to it or to its
/// folder.
///
/// A server that stopped cleanly left no `-wal` or `-journal` file beside
/// its database. Then the file is read as it is, and nothing is made beside
/// it, so it may be on read-only media. Otherwise the file and those beside
/// it are copied to a private folder first and read there: SQLite would
/// make a `-shm` file beside a WAL it reads. A journal of a write that
/// never finished is refused, as is one beside a link on the way to the
/// file, where SQLite here would not read it.
pub(crate) fn read_only(path: &Path) -> Result<Source, Error> {
    let cannot = |error: &dyn fmt::Display| refused(format!("{}: {error}", path.display()));
    let unread = |error: std::io::Error| cannot(&error);
    // Whether nothing is at `file`, not even a link that leads nowhere.
    let absent = |file: &Path| match file.symlink_metadata() {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(unread(error)),
    };
    let sidecars = |file: &Path| ["-wal", "-journal"].map(|suffix| with_suffix(file, suffix));
    let real = std::fs::canonicalize(path).map_err(unread)?;
    // `path`, each link it leads through, and the file. The kernel bounds a
    // chain it follows, so this bound holds only if the chain changes.
    let mut hops = vec![path.to_owned()];
    while let Some(hop) = hops.last().filter(|_| hops.len() < 64)
        && hop.symlink_metadata().map_err(unread)?.is_symlink()
    {
        hops.push(folder(hop).join(std::fs::read_link(hop).map_err(unread)?));
    }
    // SQLite reads the journal or WAL beside the file a link leads to, but
    // on Windows beside the link.
    let (beside, elsewhere) = if cfg!(windows) {
        (path, hops.split_first())
    } else {
        (real.as_path(), hops.split_last())
    };
    for hop in elsewhere.map(|(_, hops)| hops).unwrap_or_default() {
        for sidecar in sidecars(hop) {
            if !absent(&sidecar)? {
                return Err(cannot(&format!(
                    "a journal or WAL is at {}, where SQLite here would not read it. Start the \
                     v0.1 server and stop it, then import again",
                    sidecar.display()
                )));
            }
        }
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    // Only a sidecar known to be absent lets a file be read as it is.
    // SQLite reads a name that starts `file:` as a URI, so a relative one
    // starts `./`; an absolute one replaces the `.` it is joined to.
    if let [Ok(true), Ok(true)] = sidecars(beside).map(|file| absent(&file))
        && let Some(name) = Path::new(".").join(path).to_str()
    {
        return Ok(Source {
            connection: Connection::open_with_flags(
                immutable(name),
                flags | OpenFlags::SQLITE_OPEN_URI,
            )
            .map_err(|error| cannot(&error))?,
            _copy: None,
        });
    }
    let copy = private_tempdir(&std::env::temp_dir())?;
    let file = copy.path().join("v01.db");
    for suffix in ["", "-wal", "-journal"] {
        // A link there that leads nowhere is refused when it is opened.
        let from = with_suffix(beside, suffix);
        if !suffix.is_empty() && absent(&from)? {
            continue;
        }
        let mut from = std::fs::File::open(from).map_err(unread)?;
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut to = options.open(with_suffix(&file, suffix))?;
        std::io::copy(&mut from, &mut to).map_err(unread)?;
    }
    Ok(Source {
        connection: Connection::open_with_flags(&file, flags).map_err(|error| cannot(&error))?,
        _copy: Some(copy),
    })
}

/// A new folder in `parent` that only its owner may open on Unix, removed
/// when it is dropped.
pub(crate) fn private_tempdir(parent: &Path) -> Result<TempDir, Error> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    Ok(builder.prefix(".ritornel-migrate-").tempdir_in(parent)?)
}

/// Refuses `db` unless SQLite finds every page of it whole.
pub(crate) fn intact(db: &Connection) -> Result<(), Error> {
    let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(refused(format!("the database is damaged: {integrity}")));
    }
    Ok(())
}

/// Refuses `db` if a row in its `main` database refers to a row that is
/// gone, saying so after `why`.
pub(crate) fn linked(db: &Connection, why: &str) -> Result<(), Error> {
    let table: Option<String> = db
        .query_row("PRAGMA main.foreign_key_check", [], |row| row.get(0))
        .optional()?;
    if let Some(table) = table {
        return Err(refused(format!(
            "{why}a row of {table} refers to a row that is gone"
        )));
    }
    Ok(())
}

/// What SQLite says at the first read of the database at `path`, in its own
/// words.
pub(crate) fn first_read(path: &Path, error: Error) -> Error {
    let cannot = |error: &str| refused(format!("{}: {error}", path.display()));
    match error {
        Error::Sqlite(sqlite) => match sqlite.sqlite_error_code() {
            Some(ErrorCode::NotADatabase) => cannot("this is not a SQLite database"),
            Some(ErrorCode::DatabaseCorrupt) => {
                refused(format!("the database is damaged: {sqlite}"))
            }
            Some(ErrorCode::ReadOnly | ErrorCode::CannotOpen) => cannot(
                "a write that never finished lies beside it. Start the v0.1 server and stop \
                 it, then import again",
            ),
            _ => Error::Sqlite(sqlite),
        },
        other => other,
    }
}

/// The SQLite URI that opens the file at `path` as immutable: read as it is,
/// with no lock taken and no file made beside it.
fn immutable(path: &str) -> String {
    // An absolute path takes an empty authority, so one that starts `//`
    // is not read as a host.
    let mut uri = String::from(if path.starts_with('/') {
        "file://"
    } else {
        "file:"
    });
    for c in path.chars() {
        match c {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3f"),
            '#' => uri.push_str("%23"),
            c => uri.push(c),
        }
    }
    uri.push_str("?immutable=1");
    uri
}

pub(crate) fn refused(why: impl Into<String>) -> Error {
    Error::Refused(why.into())
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A WAL anyone may read, in a folder only its owner may open, is read
    /// from a copy no one else may read either.
    #[test]
    fn read_only_copies_wal_privately() {
        let dir = private_tempdir(&std::env::temp_dir()).unwrap();
        let path = dir.path().join("library.db");
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        db.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        db.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
            .unwrap();
        for file in [path.clone(), with_suffix(&path, "-wal")] {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let source = read_only(&path).unwrap();
        let rows: i64 = source
            .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
        let copy = source._copy.as_ref().unwrap().path();
        assert_eq!(mode(copy), 0o700);
        for name in ["v01.db", "v01.db-wal"] {
            assert_eq!(mode(&copy.join(name)), 0o600, "{name}");
        }
    }
}
