//! One-way importers from a `v0.1` install's databases to `v0.2`'s.
//!
//! An importer reads the old file without writing it and writes a new file
//! beside it, all or nothing. It refuses, before writing anything, a file it
//! cannot carry over whole, and says what to do about it. Every row it reads
//! is accounted for in a [`Ledger`]: copied into a `v0.2` table, or dropped
//! because `v0.2` keeps nothing like it.
//!
//! [`server_db`] imports `server.db`. A satellite's cutover is
//! [`server_db::import_satellite`] alone; a hub's also imports `library.db`,
//! which takes the hub's sync choices and ejections from
//! [`server_db::V01Server`].

use std::fmt;
use std::path::Path;

use rusqlite::Connection;

pub mod server_db;

/// Why an import refused or failed. Nothing is written at the destination
/// when it does.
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
/// paths beside it, or if `destination` is named as a journal or WAL is. The database is written to
/// a file beside it, readable and writable by its owner only on Unix, and
/// moved into place, never over a file, only once `fill` has returned and
/// the file is on disk. If anything fails, the file beside it is removed and
/// nothing is at `destination`.
pub fn write_new<T>(
    destination: &Path,
    fill: impl FnOnce(&mut Connection) -> Result<T, Error>,
) -> Result<T, Error> {
    // A database there would take this one for its journal or WAL, and
    // delete or play it in when next opened.
    // Folders may not tell `-WAL` from `-wal`.
    let name = destination
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if ["-journal", "-wal", "-shm"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
    {
        return Err(Error::Refused(format!(
            "{} is named as a database's journal or WAL is; name another path",
            destination.display()
        )));
    }
    // SQLite would take a journal or WAL file left there for the new
    // database's own, and play it into it.
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let mut taken = destination.as_os_str().to_owned();
        taken.push(suffix);
        let taken = Path::new(&taken);
        if taken.symlink_metadata().is_ok() {
            return Err(Error::Refused(format!(
                "{} already exists; name a path where nothing is",
                taken.display()
            )));
        }
    }
    let folder = match destination.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let file = tempfile::Builder::new()
        .prefix(".ritornel-migrate-")
        .tempfile_in(folder)?;
    let filled = {
        let mut connection = Connection::open(file.path())?;
        let filled = fill(&mut connection)?;
        connection.close().map_err(|(_, error)| error)?;
        filled
    };
    file.as_file().sync_all()?;
    file.persist_noclobber(destination)
        .map_err(|error| error.error)?;
    Ok(filled)
}
