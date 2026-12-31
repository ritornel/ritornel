//! Copies of a database: the backup taken on demand, and the one taken
//! before a migration. See "Backups and pre-migration snapshots" in
//! docs/internals/server.md.
//!
//! A copy is made with `VACUUM INTO` on a read-only connection of its own.
//! It is a consistent snapshot of the database as it was when the copy
//! began, it is made beside the writer and the readers without holding
//! either, and it is one file with no write-ahead log beside it, so it can
//! be carried anywhere and opened as it is.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::migrate::{self, Migration};
use crate::sqlite::Location;
use crate::{Error, Id};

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

/// Refuses the database at `path` when its migration ledger is not one
/// this program can open, such as one from another release, or cannot be
/// read. A file that is missing or empty is accepted, and one that is not a
/// SQLite database is left for opening it to report.
///
/// The file is read in place ([`crate::sqlite::open_read_only_in_place`]):
/// the database and any log it has stay as they were.
pub fn check_schema(path: &Path, database: Database) -> Result<(), Error> {
    match std::fs::metadata(path) {
        Ok(file) if file.len() == 0 => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(Error::Io(error)),
    }
    let checked = crate::sqlite::open_read_only_in_place(path)
        .and_then(|connection| migrate::check_compatible(&connection, database.migrations()));
    match checked {
        Err(Error::Sqlite(rusqlite::Error::SqliteFailure(failure, _)))
            if failure.code == rusqlite::ErrorCode::NotADatabase =>
        {
            Ok(())
        }
        checked => checked.map(drop),
    }
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, Error> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
        [table, column],
        |row| row.get(0),
    )?)
}

fn parse_id(bytes: Option<Vec<u8>>) -> Option<Id> {
    bytes
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .map(Id::from_bytes)
}

/// The ID the database at `path` records for itself: the server's in
/// `server.db`, the library's in `library.db`. It is read before the file
/// is opened to be migrated, so that a backup taken then says whose it is.
/// A file that is missing or empty records none, as does one without the
/// table or its row.
///
/// The file is only read.
pub fn recorded_id(path: &Path, database: Database) -> Result<Option<Id>, Error> {
    if database == Database::Server {
        return recorded_server_identities(path).map(|ids| ids.map(|(server, _)| server));
    }
    let Some(connection) = open_existing(path)? else {
        return Ok(None);
    };
    if !has_table(&connection, "library_meta")? {
        return Ok(None);
    }
    let col = if has_column(&connection, "library_meta", "library_uuid")? {
        "library_uuid"
    } else {
        "library_id"
    };
    let query = format!("SELECT {col} FROM library_meta WHERE id = 1");
    Ok(parse_id(
        connection
            .query_row(&query, [], |row| row.get::<_, Option<Vec<u8>>>(0))
            .optional()?
            .flatten(),
    ))
}

/// Reads `(server_id, library_id)` from `server_identity` in `server.db`, if present.
pub fn recorded_server_identities(path: &Path) -> Result<Option<(Id, Option<Id>)>, Error> {
    let Some(conn) = open_existing(path)? else {
        return Ok(None);
    };
    if !has_table(&conn, "server_identity")? {
        return Ok(None);
    }
    let (srv_col, lib_col) = if has_column(&conn, "server_identity", "server_uuid")? {
        ("server_uuid", "library_uuid")
    } else {
        ("server_id", "library_id")
    };
    let query = format!(
        "SELECT {srv_col}, CASE WHEN role = 'hub' THEN {lib_col} ELSE NULL END \
         FROM server_identity WHERE id = 1"
    );
    Ok(conn
        .query_row(&query, [], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
        .and_then(|(srv, lib)| parse_id(srv).map(|s| (s, parse_id(lib)))))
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
    Ok(migrate::recorded(&conn)?.last().map(|m| m.version))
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

const ACTIVE_JOB: &str = "state IN ('queued','running','canceling')";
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
            // Unlinking can also tag closed rows with target_library_uuid without
            // changing attempts.
            "observation_outbox" => {
                if has_column(db, "observation_outbox", "target_library_uuid")? {
                    hash_rows(
                        db,
                        "SELECT id, next_attempt_at_ms, target_library_uuid, quarantined_at_ms
                         FROM observation_outbox
                         WHERE target_library_uuid IS NOT NULL OR quarantined_at_ms IS NOT NULL
                         ORDER BY id",
                        &mut digest,
                    )?;
                }
                "SELECT * FROM observation_outbox
                 WHERE ended_at_ms IS NULL OR attempts != 0
                    OR id = (SELECT max(id) FROM observation_outbox)
                 ORDER BY id"
                    .to_owned()
            }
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
                if has_column(db, "command_receipt", "retained")? {
                    hash_rows(
                        db,
                        "SELECT id, retained, result_json, pending_move_json
                         FROM command_receipt
                         WHERE retained = 1 OR pending_move_json IS NOT NULL
                         ORDER BY id",
                        &mut digest,
                    )?;
                }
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
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).map_err(Error::Io)?;
    let (mut hasher, mut buf) = (Sha256::new(), [0_u8; 64 * 1024]);
    while let n @ 1.. = file.read(&mut buf).map_err(Error::Io)? {
        hasher.update(buf.get(..n).unwrap_or(&buf));
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn vacuum_into(from: &Path, to: &Path) -> Result<(), Error> {
    let target = to
        .to_str()
        .ok_or(Error::Invalid("backup path must be UTF-8"))?;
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
        .and_then(|f| f.sync_all())
        .map_err(Error::Io)
}

fn sync_and_quick_check(path: &Path) -> Result<(), Error> {
    sync_file(path)?;
    let copy = Location::File(path.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let ok: String = copy.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    (ok == "ok")
        .then_some(())
        .ok_or(Error::Corrupt("the copy failed SQLite's quick check"))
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

fn vacuum_tx<T>(
    from: &Path,
    to: &Path,
    compact: bool,
    f: impl FnOnce(&Connection) -> Result<Option<T>, Error>,
) -> Result<Option<T>, Error> {
    vacuum_into(from, to)?;
    let conn = Location::File(to.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let res = f(&conn);
    if matches!(res, Ok(Some(_))) {
        conn.execute_batch(if compact { "COMMIT; VACUUM;" } else { "COMMIT" })?;
        drop(conn);
        sync_and_quick_check(to)?;
    } else {
        let _ = conn.execute_batch("ROLLBACK");
        drop(conn);
        let _ = std::fs::remove_file(to);
    }
    res
}

/// Creates a durable-only online backup of `server.db` at `to`, clearing
/// non-backup cache tables and unbinding scrobbling atomically in one
/// transaction before compacting, syncing, and running `PRAGMA quick_check`.
pub fn copy_durable_server(from: &Path, to: &Path) -> Result<bool, Error> {
    Ok(vacuum_tx(from, to, true, |conn| {
        for t in ritornel_store::SERVER_TABLES.iter().filter(|t| !t.backup) {
            if has_table(conn, t.name)? {
                conn.execute(&format!("DELETE FROM \"{}\"", t.name), [])?;
            }
        }
        crate::service_session::unbind_copy(conn).map(Some)
    })?
    .unwrap_or(false))
}

fn library_meta_state(conn: &Connection) -> Result<(bool, i64, i64), Error> {
    if !has_table(conn, "library_meta")? {
        return Err(Error::Corrupt("missing library_meta table"));
    }
    let (is_stale, schema, normalizer): (bool, i64, i64) = conn
        .query_row(
            "SELECT derived_schema_version != ?1 OR history_rebuild_pending != 0,
         derived_schema_version, normalizer_version FROM library_meta WHERE id = 1",
            [ritornel_store::DERIVED_SCHEMA_VERSION],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(Error::Corrupt("missing library_meta row"))?;
    // Where only titles are to be resolved after, a server on the copy does that.
    let is_unsettled = is_stale || !crate::resolver_task::is_all_shown(conn)?;
    Ok((is_unsettled, schema, normalizer))
}

/// Result of attempting an online copy of `library.db`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlineLibraryBackup {
    /// Catalog projection or history rebuild is still settling; no copy was kept.
    Settling,
    /// Consistent snapshot completed and verified: `(held, derived_schema, normalizer)`.
    Copied(bool, i64, i64),
}

/// Creates an online backup of `library.db` at `to` once catalog and history
/// rebuild revisions are settled, applying the restore scrobble hold
/// atomically in one transaction before syncing and running `PRAGMA quick_check`.
pub fn copy_online_library(
    from: &Path,
    to: &Path,
    taken_at_ms: i64,
) -> Result<OnlineLibraryBackup, Error> {
    if library_meta_state(&Location::File(from.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?)?
        .0
    {
        return Ok(OnlineLibraryBackup::Settling);
    }
    Ok(vacuum_tx(from, to, false, |conn| {
        let (unsettled, d, n) = library_meta_state(conn)?;
        if unsettled {
            return Ok(None);
        }
        let held = ritornel_history::hold_sending(conn, taken_at_ms)?;
        Ok(Some(OnlineLibraryBackup::Copied(held, d, n)))
    })?
    .unwrap_or(OnlineLibraryBackup::Settling))
}

fn sync_copy_with(
    copy: &Path,
    f: impl FnOnce(&Connection) -> Result<bool, Error>,
) -> Result<bool, Error> {
    let conn = Location::File(copy.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let changed = f(&conn)?;
    drop(conn);
    sync_file(copy)?;
    Ok(changed)
}

/// Holds back scrobbling per account in `copy`, a backup's copy of a library
/// taken at `taken_at_ms`, when the library has any service account: a server
/// that opens it sends nothing for an account until an import has brought
/// back what the service took after the backup (covering pending deliveries,
/// unplanned listens, staged listens, and satellite outboxes). The library
/// copied is not changed. The copy is synced again, as [`copy_database`]
/// leaves it. Returns whether any hold was written.
pub fn hold_sending(copy: &Path, taken_at_ms: i64) -> Result<bool, Error> {
    sync_copy_with(copy, |c| ritornel_history::hold_sending(c, taken_at_ms))
}

/// Turns scrobbling off for every session that scrobbles in `copy`, a
/// backup's copy of `server.db`, and binds it to no data directory: a
/// server started on it, wherever it is put back and whatever its build,
/// sends nothing until the owner turns scrobbling on again, as the server
/// the backup was taken from may still be sending as the same session. The
/// `server.db` copied is not changed. The copy is synced again, as
/// [`copy_database`] leaves it. Returns whether any session was marked.
pub fn unbind_scrobbling(copy: &Path) -> Result<bool, Error> {
    sync_copy_with(copy, crate::service_session::unbind_copy)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::testing::FixedClock;
    use crate::{OsEntropy, ServerStore};

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = tempfile::Builder::new()
                .prefix(&format!("ritornel-engine-backup-{name}-"))
                .tempdir()
                .unwrap()
                .keep();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const NOW_MS: i64 = 1_763_000_000_000;

    fn open(path: &Path) -> ServerStore {
        ServerStore::open(path, Arc::new(FixedClock::at(NOW_MS)), Arc::new(OsEntropy)).unwrap()
    }

    #[test]
    fn check_schema_reads_a_current_database_through_its_log_in_place() {
        let (writer, killed) = (tempdir("check-writer"), tempdir("check-killed"));
        let store = open(&writer.path().join("server.db"));
        // As a server that was killed leaves it: the log is still there.
        for suffix in ["", "-wal", "-shm"] {
            let name = format!("server.db{suffix}");
            std::fs::copy(writer.path().join(&name), killed.path().join(&name)).unwrap();
        }
        drop(store);
        let path = killed.path().join("server.db");
        let read = |suffix: &str| std::fs::read(killed.path().join(format!("server.db{suffix}")));
        let (db, wal) = (read("").unwrap(), read("-wal").unwrap());
        assert!(!wal.is_empty());

        check_schema(&path, Database::Server).unwrap();
        assert_eq!((read("").unwrap(), read("-wal").unwrap()), (db, wal));
        assert_eq!(open(&path).schema_version(), crate::SERVER_SCHEMA_VERSION);
    }

    fn tempdir(what: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("ritornel-engine-{what}-"))
            .tempdir()
            .unwrap()
    }

    #[test]
    fn migration_state_tracks_commits_in_the_wal_and_ignores_rolled_back_updates() {
        let scratch = Scratch::new("migration-state");
        let path = scratch.0.join("server.db");
        drop(open(&path));
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=DELETE;
                 INSERT INTO observation_outbox (
                   observation_uuid, listener_uuid, played_on_server_uuid, player_uuid,
                   track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                   source_revision_number, started_at_ms, started_mono_ms, boot_uuid,
                   start_reason, start_position_ms, track_duration_ms, context_kind,
                   shuffle, checkpoint_position_ms, checkpoint_at_ms,
                   end_position_ms, end_reason, ended_at_ms,
                   next_attempt_at_ms, queued_at_ms)
                 VALUES
                   (x'01010101010101010101010101010101', zeroblob(16), zeroblob(16), zeroblob(16),
                    zeroblob(16), zeroblob(16), 'master', zeroblob(16), 1, 0, 0, zeroblob(16),
                    'user_pick', 0, 1, 'manual', 0, 0, 0, 0, 'finished', 0, 0, 0),
                   (x'02020202020202020202020202020202', zeroblob(16), zeroblob(16), zeroblob(16),
                    zeroblob(16), zeroblob(16), 'master', zeroblob(16), 1, 0, 0, zeroblob(16),
                    'user_pick', 0, 1, 'manual', 0, 0, 0, 0, 'finished', 0, 0, 0)",
            )
            .unwrap();
        let state = || MigrationState::read(&path, &scratch.0.join("library.db")).unwrap();
        let before = state();
        writer.execute_batch("PRAGMA journal_mode=WAL").unwrap();
        assert_eq!(state(), before);
        writer
            .execute_batch(
                "BEGIN; UPDATE observation_outbox SET attempts = attempts + 1 WHERE id = 1",
            )
            .unwrap();
        assert_eq!(state(), before);
        writer.execute_batch("ROLLBACK").unwrap();
        assert_eq!(state(), before);
        writer
            .execute(
                "UPDATE observation_outbox SET attempts = attempts + 1 WHERE id = 1",
                [],
            )
            .unwrap();
        assert_ne!(state(), before);
        writer
            .execute_batch(
                r#"INSERT INTO command_receipt
            (command_uuid, request_fingerprint, method, result_json, created_at_ms)
            VALUES (zeroblob(16), zeroblob(32), 'playback.move', '{"status":"accepted"}', 0)"#,
            )
            .unwrap();
        let accepted = state();
        writer
            .execute(
                r#"UPDATE command_receipt SET result_json = '{"status":"done"}'"#,
                [],
            )
            .unwrap();
        assert!(
            !accepted
                .unchanged(&path, &scratch.0.join("library.db"))
                .unwrap()
        );
    }

    /// A queue's entries are not hashed one by one: the revision of the
    /// player's session stands for them, whichever player's they are.
    #[test]
    fn migration_state_tracks_every_players_queue_and_open_listen() {
        let scratch = Scratch::new("migration-state-players");
        let server = scratch.0.join("server.db");
        let library = scratch.0.join("library.db");
        drop(open(&server));
        let db = rusqlite::Connection::open(&server).unwrap();
        for player in [1_u8, 2] {
            db.execute(
                "INSERT INTO playback_session (player_uuid, updated_at_ms) VALUES (?1, 0)",
                [[player; 16]],
            )
            .unwrap();
            db.execute(
                "INSERT INTO queue_entry
                   (player_uuid, public_uuid, track_uuid, position, context_kind, added_at_ms)
                 VALUES (?1, zeroblob(16), zeroblob(16), 1, 'manual', 0)",
                [[player; 16]],
            )
            .unwrap();
            db.execute(
                "INSERT INTO observation_outbox
                   (observation_uuid, listener_uuid, played_on_server_uuid, player_uuid, track_uuid,
                    audio_asset_uuid, copy_kind, source_item_uuid, source_revision_number,
                    started_at_ms,
                    started_mono_ms, boot_uuid, start_reason, start_position_ms, track_duration_ms,
                    context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms)
                 VALUES (?1, zeroblob(16), zeroblob(16), ?1, zeroblob(16), zeroblob(16), 'master',
                         zeroblob(16), 1, 0, 0, zeroblob(16), 'user_pick', 0, 1, 'manual', 0, 0, 0)",
                [[player; 16]],
            )
            .unwrap();
        }
        for player in [1_u8, 2] {
            for (table, change) in [
                ("playback_session", "queue_revision = queue_revision + 1"),
                ("queue_entry", "failed_reason = 'missing'"),
                ("observation_outbox", "played_ms = played_ms + 5000"),
                (
                    "observation_outbox",
                    "end_position_ms = 0, end_reason = 'crash', ended_at_ms = 0, next_attempt_at_ms = 0, queued_at_ms = 0",
                ),
            ] {
                let before = MigrationState::read(&server, &library).unwrap();
                db.execute(
                    &format!("UPDATE {table} SET {change} WHERE player_uuid = ?1"),
                    [[player; 16]],
                )
                .unwrap();
                assert!(
                    !before.unchanged(&server, &library).unwrap(),
                    "{table} of player {player}"
                );
            }
        }
    }

    #[test]
    fn the_receipt_fingerprint_tracks_new_commands_as_older_receipts_expire() {
        let scratch = Scratch::new("receipt-state");
        let server = scratch.0.join("server.db");
        let library = scratch.0.join("library.db");
        let store = open(&server);
        let db = rusqlite::Connection::open(&server).unwrap();
        let record = |key: u8, at_ms: i64| {
            db.execute(
                "INSERT INTO command_receipt
                 (command_uuid, request_fingerprint, method, result_json, created_at_ms)
                 VALUES (?1, zeroblob(32), 'queue.clear', 'null', ?2)",
                ([key; 16], at_ms),
            )
            .unwrap();
        };
        record(1, 0);
        record(2, NOW_MS);
        let snapshot = MigrationState::read(&server, &library).unwrap();
        store.prune_receipts().unwrap();
        let remaining: i64 = db
            .query_row("SELECT count(*) FROM command_receipt", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 1);
        assert!(snapshot.unchanged(&server, &library).unwrap());
        record(3, NOW_MS);
        assert!(!snapshot.unchanged(&server, &library).unwrap());
    }

    #[test]
    fn a_live_database_is_copied_whole_while_it_is_written() {
        let scratch = Scratch::new("live");
        let path = scratch.0.join("server.db");
        let store = open(&path);
        store.ensure_identity("desk").unwrap();
        store.set_watching(false).unwrap();

        // The store is open, its writer holds the file and its log, and
        // what was committed is in the log rather than the file.
        let copy = scratch.0.join("copy.db");
        copy_database(&path, &copy).unwrap();
        // One file, with nothing of a log beside it.
        assert!(!scratch.0.join("copy.db-wal").exists());
        let reopened = open(&copy);
        assert!(!reopened.watching().unwrap());
        assert_eq!(
            reopened.ensure_identity("other").unwrap().0,
            store.ensure_identity("desk").unwrap().0
        );

        // A copy is never written over anything.
        assert!(matches!(
            copy_database(&path, &copy),
            Err(Error::Invalid(_))
        ));
    }

    // A link to itself is a file whose details cannot be read, as one on a
    // failing disk or in a folder closed to the server is; the link is
    // made differently on each system, and on Windows only with a
    // privilege a test does not have.
    #[cfg(unix)]
    #[test]
    fn a_database_whose_details_cannot_be_read_is_an_error_and_not_nothing_to_migrate() {
        let scratch = Scratch::new("unreadable");
        let path = scratch.0.join("library.db");
        std::os::unix::fs::symlink(&path, &path).unwrap();
        assert!(pending_migrations(&path, Database::Library).is_err());
    }

    #[test]
    fn a_server_put_back_from_a_backup_scrobbles_nothing_until_it_is_turned_on_again() {
        use crate::{PlaceCheck, ScrobblingPlace, ServiceKey};
        let scratch = Scratch::new("unbound");
        let place = ScrobblingPlace::new("this machine", "/invented/data".to_owned());
        let path = scratch.0.join("server.db");
        let server = open(&path);
        let account = Id::from_bytes([7; 16]);
        // With no session that scrobbles, a copy is not changed.
        let idle = scratch.0.join("idle.db");
        copy_database(&path, &idle).unwrap();
        assert!(!unbind_scrobbling(&idle).unwrap());

        server
            .save_service_session("lastfm", account, "someone", &ServiceKey::new("KEY"), false)
            .unwrap();
        server.set_scrobbling("lastfm", Some(&place)).unwrap();
        let copy = scratch.0.join("copy.db");
        copy_database(&path, &copy).unwrap();
        assert!(unbind_scrobbling(&copy).unwrap());
        // The server copied still scrobbles where it was turned on.
        let check = |store: &ServerStore| {
            store
                .check_scrobbling_place("lastfm", Some(&place))
                .unwrap()
        };
        assert_eq!(check(&server), PlaceCheck::Same);
        drop(server);

        // Put back, even where it was taken, it scrobbles nothing, and says
        // so once. Turned on again, it scrobbles there.
        let restored = open(&copy);
        let session = restored.service_session("lastfm").unwrap().unwrap();
        assert_eq!(session.scrobble_from_ms, None);
        assert_eq!(session.key.expose(), "KEY", "the session itself is kept");
        assert_eq!(check(&restored), PlaceCheck::Restored);
        assert_eq!(check(&restored), PlaceCheck::Same);
        restored.set_scrobbling("lastfm", Some(&place)).unwrap();
        assert_eq!(check(&restored), PlaceCheck::Same);
    }

    #[test]
    fn unbind_scrobbling_handles_pre_v2_server_db_before_migration() {
        use crate::{PlaceCheck, ScrobblingPlace};
        let scratch = Scratch::new("unbound_v1");
        let place = ScrobblingPlace::new("this machine", "/invented/data".to_owned());
        let path = scratch.0.join("server.db");
        {
            let mut db = rusqlite::Connection::open(&path).unwrap();
            ritornel_store::migrate::run(
                &mut db,
                &ritornel_store::migrate::SERVER[..1],
                &FixedClock::at(1_763_000_000_000),
            )
            .unwrap();
            db.execute(
                "INSERT INTO service_session
                   (service, service_account_uuid, account_name, secret_session_key,
                    subscriber, signed_in_at_ms, scrobble_from_ms, sign_in_again)
                 VALUES ('lastfm', ?1, 'someone', 'KEY', 0, 1000, 5000, 0)",
                [[7_u8; 16]],
            )
            .unwrap();
            db.execute(
                "INSERT INTO server_setting (key, value_json)
                 VALUES ('lastfm.scrobbling_place', ?1)",
                [serde_json::to_string(&place).unwrap()],
            )
            .unwrap();
        }
        let copy = scratch.0.join("copy.db");
        copy_database(&path, &copy).unwrap();
        assert!(unbind_scrobbling(&copy).unwrap());

        // Opening the unbound pre-v2 copy migrates it to v2 and preserves
        // the backup-restored marker so check_scrobbling_place reports Restored.
        let restored = open(&copy);
        let session = restored.service_session("lastfm").unwrap().unwrap();
        assert_eq!(session.scrobble_from_ms, None);
        assert_eq!(
            restored
                .check_scrobbling_place("lastfm", Some(&place))
                .unwrap(),
            PlaceCheck::Restored
        );
        assert_eq!(
            restored
                .check_scrobbling_place("lastfm", Some(&place))
                .unwrap(),
            PlaceCheck::Same
        );
    }

    #[test]
    fn a_library_put_back_from_a_backup_scrobbles_nothing_until_an_import_has_run() {
        use crate::{Held, LibraryStore, WriteRequest};
        let scratch = Scratch::new("held");
        let clock = Arc::new(FixedClock::at(1_763_000_000_000));
        let server = open(&scratch.0.join("server.db"));
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let path = scratch.0.join("library.db");
        let (library, _) = LibraryStore::create(
            &path,
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock.clone(),
            Arc::new(OsEntropy),
        )
        .unwrap();
        // With no service accounts, a copy is not held.
        let idle = scratch.0.join("idle.db");
        copy_database(&path, &idle).unwrap();
        assert!(!hold_sending(&idle, 1_762_000_000_000).unwrap());

        // With two service accounts and zero pending deliveries (e.g. only
        // unplanned, staged, or satellite outbox plays may exist), the copy
        // holds each account independently.
        let first = library
            .history()
            .ensure_service_account("lastfm", "someone", None)
            .unwrap();
        let second = library
            .history()
            .ensure_service_account("lastfm", "another", None)
            .unwrap();
        let copy = scratch.0.join("copy.db");
        copy_database(&path, &copy).unwrap();
        assert!(hold_sending(&copy, 1_762_000_000_000).unwrap());
        // The library copied is not held.
        assert_eq!(library.history().held_for_import(first).unwrap(), None);
        assert_eq!(library.history().held_for_import(second).unwrap(), None);
        assert_eq!(library.history().any_held_for_import().unwrap(), None);
        drop(library);

        // Put back and opened, each account is held from then on, and opened
        // again it keeps that time.
        let restored = LibraryStore::open(
            &copy,
            identity.server_id,
            clock.clone(),
            Arc::new(OsEntropy),
        )
        .unwrap();
        let held = Some(Held {
            taken_at_ms: 1_762_000_000_000,
            since_ms: Some(1_763_000_000_000),
        });
        assert_eq!(
            restored.history().opened_restored(Some(first)).unwrap(),
            held
        );
        clock.set(1_763_000_500_000);
        assert_eq!(
            restored.history().opened_restored(Some(first)).unwrap(),
            held
        );
        assert_eq!(restored.history().held_for_import(first).unwrap(), held);
        assert_eq!(restored.history().held_for_import(second).unwrap(), held);
        // An import for the first account lifts only its hold, leaving the
        // second account held until it syncs too. Once the active account is
        // released (or when signed out after first open), a dormant orphan
        // hold stays persisted without re-reporting a restore on later starts.
        let full_span = ritornel_source::Span {
            from_ms: 0,
            to_ms: i64::MAX,
        };
        assert!(restored.history().release_hold(first, full_span).unwrap());
        assert!(!restored.history().release_hold(first, full_span).unwrap());
        assert_eq!(restored.history().held_for_import(first).unwrap(), None);
        assert_eq!(restored.history().held_for_import(second).unwrap(), held);
        assert_eq!(
            restored.history().opened_restored(Some(first)).unwrap(),
            None
        );
        assert_eq!(restored.history().opened_restored(None).unwrap(), None);
        assert_eq!(
            restored.history().opened_restored(Some(second)).unwrap(),
            held
        );
        assert!(restored.history().release_hold(second, full_span).unwrap());
        assert!(!restored.history().release_hold(second, full_span).unwrap());
        assert_eq!(restored.history().held_for_import(second).unwrap(), None);
        assert_eq!(
            restored.history().opened_restored(Some(second)).unwrap(),
            None
        );
    }

    #[test]
    fn the_ids_a_database_records_are_read_without_changing_it() {
        let scratch = Scratch::new("recorded");
        let server = scratch.0.join("server.db");
        let library = scratch.0.join("library.db");
        // Missing, then empty: none.
        assert_eq!(recorded_id(&server, Database::Server).unwrap(), None);
        std::fs::write(&server, b"").unwrap();
        assert_eq!(recorded_id(&server, Database::Server).unwrap(), None);
        std::fs::remove_file(&server).unwrap();

        // A database with none of the table: none.
        rusqlite::Connection::open(&library)
            .unwrap()
            .execute_batch("CREATE TABLE other (id INTEGER)")
            .unwrap();
        assert_eq!(recorded_id(&library, Database::Library).unwrap(), None);
        std::fs::remove_file(&library).unwrap();

        // The table, but no row yet: none.
        let mut db = rusqlite::Connection::open(&server).unwrap();
        migrate::run(
            &mut db,
            &migrate::SERVER[..1],
            &FixedClock::at(1_763_000_000_000),
        )
        .unwrap();
        drop(db);
        assert_eq!(recorded_id(&server, Database::Server).unwrap(), None);
        std::fs::remove_file(&server).unwrap();

        // A server that knows itself.
        let store = open(&server);
        let (identity, _) = store.ensure_identity("desk").unwrap();
        drop(store);
        assert_eq!(
            recorded_id(&server, Database::Server).unwrap(),
            Some(identity.server_id)
        );

        // A v0.1 library, which this program does not migrate, and which
        // reading leaves as it was: its ledger runs past this program's, and
        // it names itself in the column of that time.
        let db = rusqlite::Connection::open(&library).unwrap();
        db.execute_batch(
            "CREATE TABLE schema_migration (version INTEGER PRIMARY KEY, name TEXT NOT NULL,
               checksum BLOB NOT NULL, applied_at_ms INTEGER NOT NULL);
             INSERT INTO schema_migration VALUES (1, '0001_library', zeroblob(32), 0),
               (2, '0002_listener_ratings', zeroblob(32), 0);
             CREATE TABLE library_meta (id INTEGER PRIMARY KEY, library_id BLOB NOT NULL);",
        )
        .unwrap();
        for version in 3..=crate::LIBRARY_SCHEMA_VERSION + 1 {
            db.execute(
                "INSERT INTO schema_migration VALUES (?1, ?2, zeroblob(32), 0)",
                (version, format!("{version:04}_invented")),
            )
            .unwrap();
        }
        db.execute("INSERT INTO library_meta VALUES (1, ?1)", [[0x02_u8; 16]])
            .unwrap();
        drop(db);
        let before = std::fs::read(&library).unwrap();
        assert_eq!(
            recorded_id(&library, Database::Library).unwrap(),
            Some(Id::from_bytes([0x02; 16]))
        );
        assert!(
            pending_migrations(&library, Database::Library)
                .unwrap()
                .is_none()
        );
        assert_eq!(std::fs::read(&library).unwrap(), before);
    }

    #[test]
    fn the_id_of_a_database_in_use_is_its_last_commit_and_reading_it_changes_nothing() {
        let scratch = Scratch::new("recorded-wal");
        let path = scratch.0.join("server.db");
        let mut writer = rusqlite::Connection::open(&path).unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        // What is committed stays in the log, not the file.
        writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        migrate::run(
            &mut writer,
            &migrate::SERVER[..1],
            &FixedClock::at(1_763_000_000_000),
        )
        .unwrap();
        writer
            .execute(
                "INSERT INTO server_identity
                   (id, server_uuid, secret_signing_key, public_key, name, created_at_ms)
                 VALUES (1, ?1, zeroblob(32), zeroblob(32), 'desk', 0)",
                [vec![0x0a_u8; 16]],
            )
            .unwrap();
        let log = scratch.0.join("server.db-wal");
        assert!(std::fs::metadata(&log).unwrap().len() > 0);
        // And a change not yet committed.
        writer
            .execute_batch(
                "BEGIN; UPDATE server_identity SET server_uuid = zeroblob(16) WHERE id = 1",
            )
            .unwrap();
        let before = (std::fs::read(&path).unwrap(), std::fs::read(&log).unwrap());

        assert_eq!(
            recorded_id(&path, Database::Server).unwrap(),
            Some(Id::from_bytes([0x0a; 16]))
        );
        assert_eq!(
            (std::fs::read(&path).unwrap(), std::fs::read(&log).unwrap()),
            before
        );
        writer.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn a_file_that_is_not_a_database_has_no_id_to_read() {
        let scratch = Scratch::new("recorded-corrupt");
        let path = scratch.0.join("library.db");
        std::fs::write(&path, b"not a database at all ".repeat(200)).unwrap();
        assert!(recorded_id(&path, Database::Library).is_err());
    }

    #[test]
    fn only_a_database_with_data_and_an_older_schema_is_pending() {
        let scratch = Scratch::new("pending");
        let path = scratch.0.join("server.db");
        // Missing, then empty: nothing to lose.
        assert_eq!(pending_migrations(&path, Database::Server).unwrap(), None);
        std::fs::write(&path, b"").unwrap();
        assert_eq!(pending_migrations(&path, Database::Server).unwrap(), None);

        // Up to date.
        drop(open(&path));
        assert_eq!(pending_migrations(&path, Database::Server).unwrap(), None);

        // A program that knows one migration more would take it forward.
        let connection = Location::File(path.clone())
            .open(OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        let mut newer = migrate::SERVER.to_vec();
        let current = crate::SERVER_SCHEMA_VERSION;
        newer.push(Migration {
            version: current + 1,
            name: "next",
            sql: "",
        });
        assert_eq!(
            pending_in(&connection, &newer).unwrap(),
            Some(Pending {
                from: current,
                to: current + 1
            })
        );
        // And one that knows fewer would refuse to open it, so there is
        // nothing to copy for.
        assert_eq!(pending_in(&connection, &[]).unwrap(), None);
    }

    #[cfg(feature = "portable-sync")]
    mod migration_state {
        use super::*;

        #[test]
        fn eject_receipt_transition_invalidates_fingerprint() {
            let dir = tempfile::tempdir().unwrap();
            let server_path = dir.path().join("server.db");
            let library_path = dir.path().join("library.db");
            let server = open(&server_path);
            let (identity, _) = server.ensure_identity("desk").unwrap();
            let (library, _) = crate::LibraryStore::create_in_memory(
                &identity,
                crate::WriteRequest {
                    method: "test.init",
                    command: None,
                    client: None,
                },
                |_| String::new(),
                Arc::new(FixedClock::at(1_760_000_000_000)),
                Arc::new(crate::testing::CountingEntropy::default()),
            )
            .unwrap();
            let command = crate::Command {
                id: Id::from_bytes([0x55; 16]),
                fingerprint: crate::Fingerprint::of("devices.eject", b"target"),
            };
            let boot = Id::from_bytes([0x66; 16]);
            let target = Id::from_bytes([0x77; 16]);
            server
                .begin_eject(command, "devices.eject", boot, 1, vec![target])
                .unwrap();
            let before = MigrationState::read(&server_path, &library_path).unwrap();
            assert!(before.unchanged(&server_path, &library_path).unwrap());

            // Only the in-place `Begun -> Refused` UPDATE runs after `before`
            // is captured, proving the fingerprint covers eject receipt state.
            server
                .end_eject(&library, command, Some(crate::sync::Eject::Refused), None)
                .unwrap();
            assert!(!before.unchanged(&server_path, &library_path).unwrap());
        }
    }

    #[test]
    fn copy_online_library_refuses_unsettled_catalog_revision() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("library.db");
        let dst = dir.path().join("copy.db");
        let server = open(&dir.path().join("server.db"));
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (library, _) = crate::LibraryStore::create(
            &src,
            &identity,
            crate::WriteRequest {
                method: "test.init",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::new(FixedClock::at(1_760_000_000_000)),
            Arc::new(crate::testing::CountingEntropy::default()),
        )
        .unwrap();
        library.close().unwrap();

        let conn = Connection::open(&src).unwrap();
        conn.execute(
            "UPDATE library_meta SET catalog_revision = catalog_revision + 1 WHERE id = 1",
            [],
        )
        .unwrap();
        drop(conn);

        let res = copy_online_library(&src, &dst, 1_760_000_000_000).unwrap();
        assert_eq!(res, OnlineLibraryBackup::Settling);
        assert!(!dst.exists());

        let conn = Connection::open(&src).unwrap();
        conn.execute(
            "UPDATE library_meta
             SET catalog_revision = projected_catalog_revision, history_rebuild_pending = 1
             WHERE id = 1",
            [],
        )
        .unwrap();
        drop(conn);

        let res = copy_online_library(&src, &dst, 1_760_000_000_000).unwrap();
        assert_eq!(res, OnlineLibraryBackup::Settling);
        assert!(!dst.exists());

        let conn = Connection::open(&src).unwrap();
        conn.execute(
            "UPDATE library_meta
             SET history_rebuild_pending = 0, derived_schema_version = ?1
             WHERE id = 1",
            [ritornel_store::DERIVED_SCHEMA_VERSION + 1],
        )
        .unwrap();
        assert_eq!(
            copy_online_library(&src, &dst, 1_760_000_000_000).unwrap(),
            OnlineLibraryBackup::Settling
        );
        conn.execute(
            "UPDATE library_meta
             SET history_rebuild_pending = 0, derived_schema_version = ?1, normalizer_version = 4
             WHERE id = 1",
            [ritornel_store::DERIVED_SCHEMA_VERSION],
        )
        .unwrap();
        drop(conn);
        assert_eq!(
            copy_online_library(&src, &dst, 1_760_000_000_000).unwrap(),
            OnlineLibraryBackup::Copied(false, ritornel_store::DERIVED_SCHEMA_VERSION, 4)
        );

        let missing_meta = dir.path().join("empty.db");
        drop(Connection::open(&missing_meta).unwrap());
        let err = copy_online_library(&missing_meta, &dir.path().join("c2.db"), 1_760_000_000_000)
            .unwrap_err();
        assert!(matches!(err, Error::Corrupt(_)), "{err:?}");

        let missing_ledger = dir.path().join("no-ledger.db");
        let conn = Connection::open(&missing_ledger).unwrap();
        conn.execute("CREATE TABLE unrelated (x INTEGER)", [])
            .unwrap();
        drop(conn);
        assert!(recorded_schema(&missing_ledger).is_err());
    }

    #[test]
    fn copy_durable_server_clears_ephemeral_tables_and_unbinds_scrobbling() {
        use crate::{PlaceCheck, ScrobblingPlace, ServiceKey};
        let scratch = Scratch::new("durable-srv");
        let src = scratch.0.join("server.db");
        let dst = scratch.0.join("copy.db");
        let store = open(&src);
        let account = Id::from_bytes([7; 16]);
        let place = ScrobblingPlace::new("this machine", "/invented/data".to_owned());
        store
            .save_service_session("lastfm", account, "someone", &ServiceKey::new("KEY"), false)
            .unwrap();
        store.set_scrobbling("lastfm", Some(&place)).unwrap();
        drop(store);

        let raw = Connection::open(&src).unwrap();
        raw.execute(
            "INSERT INTO transcode_entry
               (cache_key, present, codec, size_bytes, file_hash, sampled_hash,
                created_at_ms, last_used_at_ms)
             VALUES ('0000000000000000000000000000000000000000000000000000000000000001',
                     1, 'opus', 123, zeroblob(32), zeroblob(32), 1, 1)",
            [],
        )
        .unwrap();
        raw.execute(
            "INSERT INTO picture_cache
               (content_hash, pixel_hash, mime_type, width, height, size_bytes, created_at_ms,
                last_used_at_ms)
             VALUES (zeroblob(32), zeroblob(32), 'image/png', 1, 1, 1, 1, 1)",
            [],
        )
        .unwrap();
        drop(raw);

        assert!(copy_durable_server(&src, &dst).unwrap());
        let copy_conn = Connection::open(&dst).unwrap();
        let tx_count: i64 = copy_conn
            .query_row("SELECT count(*) FROM transcode_entry", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tx_count, 0);
        let pictures: i64 = copy_conn
            .query_row("SELECT count(*) FROM picture_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pictures, 0);
        drop(copy_conn);
        let reopened = open(&dst);
        assert_eq!(
            reopened
                .check_scrobbling_place("lastfm", Some(&place))
                .unwrap(),
            PlaceCheck::Restored
        );
        assert_eq!(
            recorded_schema(&dst).unwrap(),
            Some(crate::SERVER_SCHEMA_VERSION)
        );
        assert_eq!(sha256_file(&dst).unwrap().len(), 64);
    }
}
