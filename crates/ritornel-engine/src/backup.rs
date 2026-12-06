//! Copies of a database: the backup taken on demand, and the one taken
//! before a migration. See "Backups and pre-migration snapshots" in
//! docs/internals/server.md.
//!
//! A copy is made with `VACUUM INTO` on a read-only connection of its own.
//! It is a consistent snapshot of the database as it was when the copy
//! began, it is made beside the writer and the readers without holding
//! either, and it is one file with no write-ahead log beside it, so it can
//! be carried anywhere and opened as it is.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::migrate::{self, Migration};
use crate::sqlite::Location;
use crate::{Error, Id, OsEntropy, SystemClock, WriteRequest};

/// One of the two databases a data directory can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Database {
    /// `server.db`, which every server has.
    Server,
    /// `library.db`, on the server that is its library's hub.
    Library,
}

impl Database {
    fn migrations(self) -> &'static [Migration] {
        match self {
            Self::Server => migrate::SERVER,
            Self::Library => migrate::LIBRARY,
        }
    }
}

/// A database whose schema this program would take forward when it opens
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pending {
    /// The schema version the file is at.
    pub from: i64,
    /// The schema version opening it would bring it to.
    pub to: i64,
}

/// Whether opening the database at `path` would migrate data that is in
/// it. A file that is missing or empty has nothing to lose and is not
/// pending, nor is one that opening would refuse, such as one written by a
/// newer version of this program: it is left as it is.
///
/// The file is only read.
pub fn pending_migrations(path: &Path, database: Database) -> Result<Option<Pending>, Error> {
    let Some(connection) = open_existing(path)? else {
        return Ok(None);
    };
    pending_in(&connection, database.migrations())
}

/// The ID the database at `path` records for itself: the server's in
/// `server.db`, the library's in `library.db`. It is read before the file
/// is opened to be migrated, so that a backup taken then says whose it is.
/// A file that is missing or empty records none, as does one without the
/// table or its row.
///
/// The file is only read.
pub fn recorded_id(path: &Path, database: Database) -> Result<Option<Id>, Error> {
    let Some(connection) = open_existing(path)? else {
        return Ok(None);
    };
    let (table, query) = match database {
        Database::Server => (
            "server_identity",
            "SELECT server_uuid FROM server_identity WHERE id = 1",
        ),
        Database::Library => (
            "library_meta",
            "SELECT library_id FROM library_meta WHERE id = 1",
        ),
    };
    if !has_table(&connection, table)? {
        return Ok(None);
    }
    let bytes = connection
        .query_row(query, [], |row| row.get::<_, Option<Vec<u8>>>(0))
        .optional()?
        .flatten();
    Ok(bytes
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .map(Id::from_bytes))
}

fn open_existing(path: &Path) -> Result<Option<rusqlite::Connection>, Error> {
    match std::fs::metadata(path) {
        Ok(file) if file.len() == 0 => Ok(None),
        Ok(_) => Location::File(path.to_owned())
            .open(OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::Io(error)),
    }
}

fn has_table(db: &rusqlite::Connection, name: &str) -> Result<bool, Error> {
    Ok(db.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )?)
}

/// Reads the highest recorded migration version in the database at `path`, if any.
pub fn recorded_schema(path: &Path) -> Result<Option<i64>, Error> {
    let Some(conn) = open_existing(path)? else {
        return Ok(None);
    };
    Ok(migrate::recorded(&conn)
        .ok()
        .and_then(|rows| rows.last().map(|m| m.version)))
}

/// Returns whether `server.db` at `path` contains a `service_session` row for
/// `service` (which remains present, unbound, across durable-only backups).
pub fn has_service_session(path: &Path, service: &str) -> Result<bool, Error> {
    let Some(conn) = open_existing(path)? else {
        return Ok(false);
    };
    if !has_table(&conn, "service_session")? {
        return Ok(false);
    }
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM service_session WHERE service = ?1)",
        [service],
        |row| row.get(0),
    )?)
}

/// The committed application state a pre-migration snapshot protects. Only
/// the digest is kept: server rows include local credentials and service keys.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MigrationState {
    server_digest: Option<String>,
    history: HistoryStart,
    library_revision: Option<i64>,
}

impl MigrationState {
    /// Read through SQLite so committed WAL frames count, and journal-mode
    /// changes, rolled-back statements and file timestamps do not.
    pub fn read(server: &Path, library: &Path) -> Result<Self, Error> {
        Self::read_from(server, library, None)
    }

    /// Compare with the saved state. Jobs that had finished and receipts
    /// that were final at capture can be skipped on every retry.
    pub fn unchanged(&self, server: &Path, library: &Path) -> Result<bool, Error> {
        Ok(self == &Self::read_from(server, library, Some(self.history))?)
    }

    fn read_from(
        server: &Path,
        library: &Path,
        history: Option<HistoryStart>,
    ) -> Result<Self, Error> {
        let (server_digest, history) = if let Some(db) = open_existing(server)? {
            let tx = db.unchecked_transaction()?;
            let history = match history {
                Some(known) => known,
                None => HistoryStart::read(&tx)?,
            };
            (Some(server_digest(&tx, history)?), history)
        } else {
            (None, HistoryStart::default())
        };
        let library_revision = match open_existing(library)? {
            Some(db) if has_table(&db, "library_meta")? => db
                .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .optional()?,
            _ => None,
        };
        Ok(Self {
            server_digest,
            history,
            library_revision,
        })
    }
}

// The oldest row that may still change, or the highest existing ID if
// all rows are final. New jobs and receipts append above that ID.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct HistoryStart {
    job: i64,
    receipt: i64,
}

const ACTIVE_JOB: &str = "state IN ('queued','running','cancelling')";
const OPEN_MOVE: &str =
    "method = 'playback.move' AND json_extract(result_json, '$.status') = 'accepted'";

impl HistoryStart {
    fn read(db: &rusqlite::Connection) -> Result<Self, Error> {
        let first = |table, predicate| -> Result<i64, Error> {
            if !has_table(db, table)? {
                return Ok(0);
            }
            Ok(db.query_row(&format!(
                "SELECT coalesce((SELECT min(id) FROM {table} WHERE {predicate}), max(id), 0) FROM {table}"
            ), [], |row| row.get(0))?)
        };
        Ok(Self {
            job: first("job", ACTIVE_JOB)?,
            receipt: first("command_receipt", OPEN_MOVE)?,
        })
    }
}

fn server_digest(db: &rusqlite::Connection, history: HistoryStart) -> Result<String, Error> {
    let mut digest = blake3::Hasher::new();
    // Old schemas lack some tables. Skip the migration ledger itself: a
    // repair to a broken migration must not look like new player activity.
    let mut tables = db.prepare(
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*'
         AND name != 'schema_migration' ORDER BY name",
    )?;
    for table in tables.query_map([], |row| row.get::<_, String>(0))? {
        let table = table?;
        digest.update(&(table.len() as u64).to_le_bytes());
        digest.update(table.as_bytes());
        let quoted = format!("\"{}\"", table.replace('"', "\"\""));
        // Jobs and their item records accumulate over the life of the
        // server. Finished jobs and committed items do not change.
        if matches!(
            table.as_str(),
            "job" | "job_item" | "observation_outbox" | "queue_entry"
        ) {
            // Separate aggregates let SQLite count the b-tree and seek its
            // last row without decoding every historical payload.
            hash_rows(
                db,
                &format!(
                    "SELECT (SELECT count(*) FROM {quoted}), coalesce(max(id), 0) FROM {quoted}"
                ),
                &mut digest,
            )?;
        }
        let sql = match table.as_str() {
            // Open listens update on checkpoints; retries update attempts/last_error;
            // include the newest row too because SQLite can reuse a deleted rowid.
            "observation_outbox" => "SELECT * FROM observation_outbox
                WHERE ended_at_ms IS NULL OR attempts != 0
                   OR id = (SELECT max(id) FROM observation_outbox)
                ORDER BY id"
                .to_owned(),
            // Queue edits advance their player's playback_session.queue_revision;
            // marking an unplayable entry can also change its reason independently.
            "queue_entry" => {
                "SELECT id, failed_reason FROM queue_entry WHERE failed_reason IS NOT NULL
                ORDER BY id"
                    .to_owned()
            }
            "job_item" => continue,
            "job" => format!(
                "SELECT * FROM job WHERE id >= {} AND {ACTIVE_JOB} ORDER BY id",
                history.job
            ),
            // Move and eject receipts can change in place (accepted -> done,
            // Begun -> Refused/Done, or open-eject sibling pruning) without
            // adding a new receipt row.
            "command_receipt" => {
                // A new receipt advances the last ID. Expiry of older receipts
                // changes the row count even when no command has been issued.
                hash_rows(
                    db,
                    "SELECT coalesce(max(id), 0) FROM command_receipt",
                    &mut digest,
                )?;
                hash_rows(
                    db,
                    "SELECT id, result_json FROM command_receipt \
                     WHERE method = 'devices.eject' ORDER BY id",
                    &mut digest,
                )?;
                format!(
                    "SELECT id FROM command_receipt WHERE id >= {} AND {OPEN_MOVE} ORDER BY id",
                    history.receipt
                )
            }
            _ => format!("SELECT * FROM {quoted} ORDER BY rowid"),
        };
        hash_rows(db, &sql, &mut digest)?;
    }
    Ok(digest.finalize().to_hex().to_string())
}

/// Frame each value by its SQLite type and length so adjacent text and
/// blob fields cannot run together in the digest.
fn hash_rows(
    db: &rusqlite::Connection,
    sql: &str,
    digest: &mut blake3::Hasher,
) -> Result<(), Error> {
    use rusqlite::types::ValueRef;
    let mut stmt = db.prepare(sql)?;
    let columns = stmt.column_count();
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        digest.update(b"row");
        for col in 0..columns {
            match row.get_ref(col)? {
                ValueRef::Null => {
                    digest.update(b"n");
                }
                ValueRef::Integer(i) => {
                    digest.update(b"i").update(&i.to_le_bytes());
                }
                ValueRef::Real(f) => {
                    digest.update(b"f").update(&f.to_le_bytes());
                }
                value @ (ValueRef::Text(bytes) | ValueRef::Blob(bytes)) => {
                    digest
                        .update(if matches!(value, ValueRef::Text(_)) {
                            b"t"
                        } else {
                            b"b"
                        })
                        .update(&(bytes.len() as u64).to_le_bytes())
                        .update(bytes);
                }
            }
        }
    }
    Ok(())
}

fn pending_in(
    connection: &rusqlite::Connection,
    migrations: &[Migration],
) -> Result<Option<Pending>, Error> {
    let known = migrations.last().map_or(0, |last| last.version);
    let from = match migrate::recorded(connection) {
        Ok(recorded) => recorded.last().map_or(0, |last| last.version),
        // Opening it will say what is wrong; a copy cannot help.
        Err(Error::ForeignDatabase) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok((from > 0 && from < known).then_some(Pending { from, to: known }))
}

/// Computes the lowercase SHA-256 hex digest of the file at `path`.
pub fn sha256_file(path: &Path) -> Result<String, Error> {
    let mut file = std::fs::File::open(path).map_err(Error::Io)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut buf).map_err(Error::Io)?;
        if read == 0 {
            break;
        }
        if let Some(chunk) = buf.get(..read) {
            hasher.update(chunk);
        }
    }
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
    }
    Ok(hex)
}

fn vacuum_into(from: &Path, to: &Path) -> Result<(), Error> {
    let target = to.to_str().ok_or(Error::Invalid(
        "a backup's path must be text that SQLite can be given",
    ))?;
    if to.try_exists().unwrap_or(true) {
        return Err(Error::Invalid("a backup is never written over a file"));
    }
    let source = Location::File(from.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source.execute("VACUUM INTO ?1", [target])?;
    Ok(())
}

fn sync_file(path: &Path) -> Result<(), Error> {
    // Opened to write, as Windows asks of a file it is to flush.
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all())
        .map_err(Error::Io)
}

fn sync_and_quick_check(path: &Path) -> Result<(), Error> {
    sync_file(path)?;

    let copy = Location::File(path.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let verdict: String = copy.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if verdict == "ok" {
        Ok(())
    } else {
        Err(Error::Corrupt("the copy failed SQLite's quick check"))
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Copies the database at `from` to a new file at `to`, which must not
/// exist, and checks the copy. The source may be in use: the copy is of
/// the last commit before it began.
///
/// The copy is synced to its disk before this returns, and a copy that
/// fails SQLite's quick check is an error, so what is returned is a
/// database that opens.
pub fn copy_database(from: &Path, to: &Path) -> Result<(), Error> {
    vacuum_into(from, to)?;
    sync_and_quick_check(to)
}

fn vacuum_mutate<T>(
    from: &Path,
    to: &Path,
    foreign_keys: bool,
    f: impl FnOnce(&Connection) -> Result<T, Error>,
) -> Result<T, Error> {
    vacuum_into(from, to)?;
    let conn = Location::File(to.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    if !foreign_keys {
        conn.pragma_update(None, "foreign_keys", false)?;
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    match f(&conn) {
        Ok(value) => {
            conn.execute_batch("COMMIT; VACUUM;")?;
            drop(conn);
            sync_and_quick_check(to)?;
            Ok(value)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            drop(conn);
            let _ = std::fs::remove_file(to);
            Err(err)
        }
    }
}

/// Creates a durable-only online backup of `server.db` at `to`, clearing
/// non-backup cache tables and unbinding scrobbling atomically in one
/// transaction before compacting, syncing, and running `PRAGMA quick_check`.
pub fn copy_durable_server(from: &Path, to: &Path) -> Result<bool, Error> {
    vacuum_mutate(from, to, true, |conn| {
        for t in ritornel_store::SERVER_TABLES.iter().filter(|t| !t.backup) {
            if has_table(conn, t.name)? {
                conn.execute(&format!("DELETE FROM {}", quote_ident(t.name)), [])?;
            }
        }
        crate::service_session::unbind_copy(conn)
    })
}

fn ensure_library_settled(conn: &Connection) -> Result<(), Error> {
    if has_table(conn, "library_meta")?
        && conn.query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM library_meta
                 WHERE id = 1
                   AND (projected_catalog_revision != catalog_revision
                        OR history_rebuild_pending != 0)
             )",
            [],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(Error::Invalid(
            "library has unsettled catalog or history rebuild revisions; retry once settled",
        ));
    }
    Ok(())
}

/// Creates a durable-only online backup of `library.db` at `to`, applying the
/// restore scrobble hold and dropping all derived catalog/history tables plus
/// `search_text` atomically in one transaction before compacting, syncing, and
/// running `PRAGMA quick_check`.
pub fn copy_durable_library(from: &Path, to: &Path, taken_at_ms: i64) -> Result<bool, Error> {
    let source = Location::File(from.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    ensure_library_settled(&source)?;
    drop(source);
    vacuum_mutate(from, to, false, |conn| {
        ensure_library_settled(conn)?;
        let held = ritornel_history::hold_sending(conn, taken_at_ms)?;
        for name in ritornel_store::LIBRARY_TABLES
            .iter()
            .filter(|t| !t.backup)
            .map(|t| t.name)
            .chain(std::iter::once("search_text"))
        {
            conn.execute(&format!("DROP TABLE IF EXISTS {}", quote_ident(name)), [])?;
        }
        Ok(held)
    })
}

fn prepare_derived_library_schema(conn: &Connection) -> Result<(), Error> {
    let mut reference = Location::memory()
        .open(OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE)?;
    migrate::run(&mut reference, Database::Library.migrations(), &SystemClock)?;
    let expected: Vec<(String, String, String, String)> = reference
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema
             WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*'
             ORDER BY CASE type WHEN 'table' THEN 0 ELSE 1 END, rowid",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    let existing: BTreeSet<(String, String)> = conn
        .prepare("SELECT type, name FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (kind, name, tbl, sql) in expected {
        if existing.contains(&(kind, name)) {
            continue;
        }
        let derived = tbl == "search_text"
            || tbl.starts_with("search_text_")
            || ritornel_store::library_table(&tbl).is_some_and(|t| !t.backup);
        if !derived {
            return Err(Error::Corrupt(
                "backup library.db is missing a durable schema object",
            ));
        }
        if !tbl.starts_with("search_text_") {
            conn.execute_batch(&sql)?;
        }
    }
    Ok(())
}

fn check_foreign_keys(conn: &Connection) -> Result<(), Error> {
    if conn.prepare("PRAGMA foreign_key_check")?.exists([])? {
        return Err(Error::Corrupt(
            "the restored database failed SQLite's foreign-key check",
        ));
    }
    Ok(())
}

/// Verifies a restored `server.db` in place (migration ledger, all server
/// tables, foreign keys, durability sync, and `PRAGMA quick_check`).
pub fn verify_server_database(restored_db: &Path) -> Result<(), Error> {
    let conn = Location::File(restored_db.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    migrate::verify(&conn, Database::Server.migrations())?;
    for t in ritornel_store::SERVER_TABLES {
        if !has_table(&conn, t.name)? {
            return Err(Error::Corrupt(
                "backup server.db is missing an expected table",
            ));
        }
    }
    check_foreign_keys(&conn)?;
    drop(conn);
    sync_and_quick_check(restored_db)
}

fn copy_derived_tables(restored: &Connection, built: &Path, backup_rev: i64) -> Result<(), Error> {
    let built_str = built
        .to_str()
        .ok_or(Error::Invalid("scratch database path must be valid UTF-8"))?;
    restored.pragma_update(None, "foreign_keys", false)?;
    restored.execute("ATTACH ?1 AS built", [built_str])?;
    let work = (|| -> Result<(), Error> {
        restored.execute_batch("BEGIN IMMEDIATE")?;
        for t in ritornel_store::LIBRARY_TABLES.iter().filter(|t| !t.backup) {
            let q = quote_ident(t.name);
            let cols: Vec<String> = restored
                .prepare(&format!(
                    "SELECT name FROM pragma_table_info({q}) ORDER BY cid"
                ))?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            let into = cols
                .iter()
                .map(|c| quote_ident(c))
                .collect::<Vec<_>>()
                .join(", ");
            let from = cols
                .iter()
                .map(|c| {
                    if c == "rev" {
                        "?1".into()
                    } else {
                        quote_ident(c)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!("INSERT INTO main.{q} ({into}) SELECT {from} FROM built.{q}");
            if cols.iter().any(|c| c == "rev") {
                restored.execute(&sql, [backup_rev])?;
            } else {
                restored.execute(&sql, [])?;
            }
        }
        restored.execute(
            "INSERT INTO main.search_text (rowid, title, artist, album)
             SELECT rowid, title, artist, album FROM built.search_text",
            [],
        )?;
        restored.execute_batch("COMMIT")?;
        Ok(())
    })();
    if work.is_err() {
        let _ = restored.execute_batch("ROLLBACK");
    }
    let _ = restored.execute_batch("DETACH built");
    restored.pragma_update(None, "foreign_keys", true)?;
    work
}

fn bind_scratch_hub(scratch: &Connection, backup_rev: i64) -> Result<Id, Error> {
    scratch.execute(
        "INSERT INTO server (public_id, name, created_at_ms, rev)
         SELECT ?1, 'restore', 0, ?2 WHERE NOT EXISTS (SELECT 1 FROM server)",
        (Id::from_bytes([1u8; 16]).as_bytes().as_slice(), backup_rev),
    )?;
    let (row_id, bytes): (i64, Vec<u8>) = scratch.query_row(
        "SELECT id, public_id FROM server ORDER BY id LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    scratch.execute(
        "UPDATE library_meta SET hub_server_id = ?1 WHERE id = 1",
        [row_id],
    )?;
    <[u8; 16]>::try_from(bytes)
        .map(Id::from_bytes)
        .map_err(|_| Error::Corrupt("invalid server.public_id in backup library.db"))
}

/// Rebuilds `restored_db` in place from its staged durable snapshot, recreating
/// all derived catalog and history tables plus `search_text` via catalog and
/// history domain rebuilds in `scratch_dir` without mutating durable tables.
pub fn restore_library_database(restored_db: &Path, scratch_dir: &Path) -> Result<(), Error> {
    let restored =
        Location::File(restored_db.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    migrate::verify(&restored, Database::Library.migrations())?;
    prepare_derived_library_schema(&restored)?;
    let meta: Option<(i64, i64, i64, Option<Vec<u8>>)> = restored
        .query_row(
            "SELECT m.rev, m.catalog_revision, m.projected_catalog_revision, s.public_id
             FROM library_meta m LEFT JOIN server s ON s.id = m.hub_server_id WHERE m.id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;

    if let Some((backup_rev, cat_rev, proj_rev, server_bytes)) = meta {
        if proj_rev != cat_rev {
            return Err(Error::Corrupt(
                "backup library has unsettled catalog revisions",
            ));
        }
        let scratch = scratch_dir.join("rebuild.db");
        let build = (|| -> Result<(), Error> {
            std::fs::copy(restored_db, &scratch).map_err(Error::Io)?;
            let server_id = match server_bytes {
                Some(bytes) => <[u8; 16]>::try_from(bytes)
                    .map(Id::from_bytes)
                    .map_err(|_| Error::Corrupt("invalid server_id in library_meta"))?,
                None => {
                    let conn =
                        Location::File(scratch.clone()).open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
                    bind_scratch_hub(&conn, backup_rev)?
                }
            };
            let store = crate::LibraryStore::open(
                &scratch,
                server_id,
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )?;
            let req = WriteRequest {
                method: "backup.restore",
                command: None,
                client: None,
            };
            store.rebuild_derived(req)?;
            store
                .history()
                .rebuild_history(req, false, |_| String::new())?;
            store.close()?;
            copy_derived_tables(&restored, &scratch, backup_rev)
        })();
        let mut cleanup_err = None;
        for ext in ["", "-wal", "-shm", "-journal"] {
            let mut p = scratch.as_os_str().to_os_string();
            p.push(ext);
            if let Err(e) = std::fs::remove_file(p)
                && e.kind() != std::io::ErrorKind::NotFound
                && cleanup_err.is_none()
            {
                cleanup_err = Some(Error::Io(e));
            }
        }
        build?;
        if let Some(err) = cleanup_err {
            return Err(err);
        }
    }
    check_foreign_keys(&restored)?;
    restored.execute_batch("VACUUM")?;
    drop(restored);
    sync_and_quick_check(restored_db)
}

/// Holds back scrobbling per account in `copy`, a backup's copy of a library
/// taken at `taken_at_ms`, when the library has any service account: a server
/// that opens it sends nothing for an account until an import has brought
/// back what the service took after the backup (covering pending deliveries,
/// unplanned listens, staged listens, and satellite outboxes). The library
/// copied is not changed. The copy is synced again, as [`copy_database`]
/// leaves it. Returns whether any hold was written.
pub fn hold_sending(copy: &Path, taken_at_ms: i64) -> Result<bool, Error> {
    let connection = Location::File(copy.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let held = ritornel_history::hold_sending(&connection, taken_at_ms)?;
    drop(connection);
    sync_file(copy)?;
    Ok(held)
}

/// Turns scrobbling off for every session that scrobbles in `copy`, a
/// backup's copy of `server.db`, and binds it to no data directory: a
/// server started on it, wherever it is put back and whatever its build,
/// sends nothing until the owner turns scrobbling on again, as the server
/// the backup was taken from may still be sending as the same session. The
/// `server.db` copied is not changed. The copy is synced again, as
/// [`copy_database`] leaves it. Returns whether any session was marked.
pub fn unbind_scrobbling(copy: &Path) -> Result<bool, Error> {
    let connection = Location::File(copy.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let unbound = crate::service_session::unbind_copy(&connection)?;
    drop(connection);
    sync_file(copy)?;
    Ok(unbound)
}

#[cfg(test)]
#[path = "backup_tests.rs"]
mod tests;
