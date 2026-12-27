//! How a database file is opened: the SQLite version, the settings every
//! connection gets, the one writer and the lazy reader pool. Both stores use it.
//! See "SQLite" in docs/internals/server.md.

use std::any::Any;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

use crate::Error;
use crate::migrate::{self, Migration};
use crate::sql_row;
use crate::sql_row::SelectSpec;

/// The SQLite this program is written for: the one the pinned `rusqlite`
/// bundles. A store refuses to open under any other.
pub const SQLITE_VERSION: &str = "3.54.1";

/// How long a connection waits for a lock another one holds.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Maximum per-connection SQLite page cache (64 MiB, allocated on demand).
const CACHE_SIZE_KIB: i64 = -65_536;

/// How much of a database file each reader maps: the most the bundled SQLite
/// allows (`SQLITE_MAX_MMAP_SIZE`, 64 KiB short of 2 GiB). A mapping is never
/// longer than the file. See "SQLite" in docs/internals/server.md.
const READER_MMAP_BYTES: i64 = 2_147_418_112;

/// Soft WAL size limit after checkpoints (64 MiB).
const JOURNAL_SIZE_LIMIT_BYTES: i64 = 67_108_864;

/// Per-connection prepared statement cache capacity (`rusqlite` defaults to 16).
const STATEMENT_CACHE_CAPACITY: usize = 256;

/// Bounded queue depth for the dedicated writer thread.
const WRITER_QUEUE_BOUND: usize = 1024;

sql_row! {
    struct WalCheckpointRow {
        busy: i64,
        _log: i64,
        _checkpointed: i64,
    }
}

/// Fails unless the SQLite linked into this program is [`SQLITE_VERSION`].
pub fn assert_version() -> Result<(), Error> {
    match rusqlite::version() {
        SQLITE_VERSION => Ok(()),
        found => Err(Error::SqliteVersion { found }),
    }
}

/// Where a database is.
#[derive(Debug, Clone)]
pub enum Location {
    /// A file, which runs with a write-ahead log.
    File(PathBuf),
    /// A database in memory, by its name in SQLite's `memdb` file system.
    /// Every connection that opens the name sees the one database, and it is
    /// gone when the last of them closes.
    Memory(String),
}

impl Location {
    /// A new, empty database in memory.
    pub fn memory() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // The leading slash is what makes `memdb` share it between
        // connections.
        Self::Memory(format!("/store-{}", NEXT.fetch_add(1, Ordering::Relaxed)))
    }

    /// Opens a connection with the standard per-connection PRAGMAs applied.
    pub fn open(&self, access: OpenFlags) -> Result<Connection, Error> {
        // Without SQLITE_OPEN_URI a path is only ever a path, whatever
        // characters it holds.
        let flags = access | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let connection = match self {
            Self::File(path) => Connection::open_with_flags(path, flags)?,
            Self::Memory(name) => Connection::open_with_flags_and_vfs(name, flags, c"memdb")?,
        };
        crate::cold::register(&connection)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        connection.pragma_update(None, "recursive_triggers", true)?;
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        connection.pragma_update(None, "cache_size", CACHE_SIZE_KIB)?;
        connection.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
        Ok(connection)
    }

    pub(crate) fn open_reader(&self) -> Result<Connection, Error> {
        let connection = self.open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.pragma_update(None, "query_only", true)?;
        // Returning a statement to the cache clears its bindings, and without this SQLite
        // then compiles every one again whose plan may depend on them: nearly any join.
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG, true)?;
        if matches!(self, Self::File(_)) {
            connection.pragma_update(None, "mmap_size", READER_MMAP_BYTES)?;
        }
        Ok(connection)
    }

    /// Ensures a file-backed database (and any WAL/SHM sidecars) is owner-only
    /// (`0600` on Unix) before and after opening.
    pub(crate) fn ensure_owner_only(&self, create: bool) -> Result<(), Error> {
        let Self::File(path) = self else {
            return Ok(());
        };
        crate::platform::ensure_owner_only(path, create)
    }

    /// Opens the write connection: the only one a process ever has for the
    /// database.
    fn open_writer(&self, migrations: &[Migration]) -> Result<Connection, Error> {
        let connection =
            self.open(OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE)?;
        if matches!(self, Self::File(_)) {
            migrate::check_compatible(&connection, migrations)?;
            let mode: String =
                connection.pragma_update_and_check(None, "journal_mode", "WAL", sql_row::scalar)?;
            if mode != "wal" {
                return Err(Error::NotWal { found: mode });
            }
            connection.pragma_update(None, "journal_size_limit", JOURNAL_SIZE_LIMIT_BYTES)?;
        }
        // An acknowledged commit must survive a power loss ("SQLite" in docs/internals/server.md).
        connection.pragma_update(None, "synchronous", "FULL")?;
        Ok(connection)
    }
}

/// Refreshes `sqlite_stat1` on startup for unanalyzed or grown tables using
/// SQLite's bounded analysis limit (`0x10000` check all tables | `0x10`
/// default analysis limit | `0x02` run `ANALYZE`), capping the writer's page
/// cache during the startup sweep so one-time scan pages are not retained in
/// idle memory.
pub(crate) fn optimize_on_open(connection: &Connection) {
    let _ = connection.pragma_update(None, "cache_size", -512_i64);
    let _ = connection.execute_batch("PRAGMA optimize = 0x10012; PRAGMA shrink_memory;");
    if let Err(err) = connection.pragma_update(None, "cache_size", CACHE_SIZE_KIB) {
        tracing::warn!(%err, "failed to restore SQLite writer cache_size after startup optimize");
    }
}

/// A `file:` URI that opens the database at `path` read-only, every byte
/// but the unreserved ones percent-encoded.
pub fn read_only_uri(path: &str) -> String {
    let mut uri = String::with_capacity(path.len() + 18);
    // Leading `/` (including Unix `//...`) needs an empty authority so
    // SQLite never parses the first path segment as a URI host.
    uri.push_str(if path.starts_with('/') {
        "file://"
    } else {
        "file:"
    });
    for byte in path.bytes() {
        if matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/'
        ) {
            uri.push(byte as char);
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?mode=ro");
    uri
}

/// Opens the database at `path`, which nothing is writing, read-only and
/// leaves no new `-wal` or `-shm` beside one that was closed cleanly.
///
/// A database with no write-ahead log to replay is read as immutable, and
/// nothing on disk is made or changed. An immutable read ignores a log, so
/// a database with a non-empty `-wal` beside it or beside the file a link
/// names is read through its log instead, as is one whose path SQLite
/// cannot be given as text. That read cannot checkpoint, so the database
/// and its log stay as they were, and only the `-shm` index beside them may
/// be made or updated.
pub fn open_read_only_in_place(path: &Path) -> Result<Connection, Error> {
    let file = path.canonicalize().map_err(Error::Io)?;
    let mut logged = false;
    for db in [Some(path), (file != path).then_some(file.as_path())]
        .into_iter()
        .flatten()
    {
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        match std::fs::metadata(&wal) {
            Ok(meta) => logged |= meta.len() > 0,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(error)),
        }
    }
    match path.to_str().filter(|_| !logged) {
        Some(text) => Ok(Connection::open_with_flags(
            format!("{}&immutable=1", read_only_uri(text)),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )?),
        None => Location::File(path.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY),
    }
}

/// Policy used if rolling back an active transaction after a writer panic fails.
enum RollbackFailure {
    /// Production policy: exit non-zero so the OS service manager restarts the process.
    ExitProcess,
    /// Test-only policy: run a custom rollback function, report failure, and stop cleanly.
    #[cfg(test)]
    Test {
        rollback: fn(&Connection) -> rusqlite::Result<()>,
        notify: mpsc::SyncSender<String>,
    },
}

impl RollbackFailure {
    fn rollback(&self, connection: &Connection) -> Result<(), String> {
        if !connection.is_autocommit() {
            let result = match self {
                Self::ExitProcess => connection.execute_batch("ROLLBACK"),
                #[cfg(test)]
                Self::Test { rollback, .. } => rollback(connection),
            };
            result.map_err(|error| error.to_string())?;
            if !connection.is_autocommit() {
                return Err("transaction remained open after ROLLBACK".to_owned());
            }
        }
        Ok(())
    }

    fn trigger(&self, error: String) {
        match self {
            Self::ExitProcess => {
                let _ = error;
                std::process::exit(1);
            }
            #[cfg(test)]
            Self::Test { notify, .. } => {
                let _ = notify.send(error);
            }
        }
    }
}

pub(crate) fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        msg
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.as_str()
    } else {
        "non-string panic payload"
    }
}

type Job = Box<dyn FnOnce(&mut Connection, &RollbackFailure) -> bool + Send>;

/// The one thread that owns a database's write connection. A write is a
/// closure sent to it, so writes happen one at a time, in the order they
/// were sent, with no lock in the program.
#[derive(Debug)]
pub(crate) struct Writer {
    jobs: Option<mpsc::SyncSender<Job>>,
    thread: Option<JoinHandle<()>>,
    #[cfg(feature = "test-helpers")]
    on_enqueue: Mutex<Option<mpsc::SyncSender<()>>>,
}

impl Writer {
    /// Opens the write connection and starts the thread that owns it.
    pub(crate) fn start(
        location: &Location,
        thread_name: &str,
        migrations: &[Migration],
    ) -> Result<Self, Error> {
        Self::start_with_rollback_policy(
            location,
            thread_name,
            migrations,
            RollbackFailure::ExitProcess,
        )
    }

    fn start_with_rollback_policy(
        location: &Location,
        thread_name: &str,
        migrations: &[Migration],
        on_rollback_failure: RollbackFailure,
    ) -> Result<Self, Error> {
        let mut connection = location.open_writer(migrations)?;
        let (jobs, queue) = mpsc::sync_channel::<Job>(WRITER_QUEUE_BOUND);
        let thread = std::thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(move || {
                for job in queue {
                    if !job(&mut connection, &on_rollback_failure) {
                        break;
                    }
                }
            })
            .map_err(Error::WriterSpawn)?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
            #[cfg(feature = "test-helpers")]
            on_enqueue: Mutex::default(),
        })
    }

    #[cfg(feature = "test-helpers")]
    pub(crate) fn notify_next_enqueue(&self, tx: mpsc::SyncSender<()>) {
        if let Ok(mut guard) = self.on_enqueue.lock() {
            *guard = Some(tx);
        }
    }

    /// Runs `work` on the writer thread and waits for what it returns.
    ///
    /// A panic inside `work` is caught, any active SQLite transaction is rolled
    /// back, `Err(Error::WriterPanicked)` is returned to the caller, and the
    /// writer loop continues serving subsequent requests. If rollback itself
    /// fails, the process exits non-zero so the supervisor restarts cleanly.
    pub(crate) fn call<T, F>(&self, work: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, Error> + Send + 'static,
    {
        let (reply, answer) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |connection, on_rollback_failure| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(connection))) {
                Ok(result) => {
                    // The caller has gone only if its thread has died.
                    let _ = reply.send(result);
                    true
                }
                Err(payload) => {
                    let message = panic_message(&*payload);
                    tracing::error!(panic = %message, "SQLite writer job panicked");
                    if let Err(rollback_err) = on_rollback_failure.rollback(connection) {
                        tracing::error!(
                            panic = %message,
                            rollback_error = %rollback_err,
                            "SQLite writer rollback failed after panic; terminating process"
                        );
                        let _ = reply.send(Err(Error::WriterStopped));
                        on_rollback_failure.trigger(rollback_err);
                        return false;
                    }
                    let _ = reply.send(Err(Error::WriterPanicked));
                    true
                }
            }
        });
        #[cfg(feature = "test-helpers")]
        let notify = self
            .on_enqueue
            .lock()
            .ok()
            .and_then(|mut guard| guard.take());
        self.jobs
            .as_ref()
            .ok_or(Error::WriterStopped)?
            .send(job)
            .map_err(|_| Error::WriterStopped)?;
        #[cfg(feature = "test-helpers")]
        if let Some(tx) = notify {
            let _ = tx.send(());
        }
        answer.recv().map_err(|_| Error::WriterStopped)?
    }

    /// Runs `PRAGMA optimize`, moves everything in the write-ahead log into
    /// the database file and empties the log, then stops the thread. Readers
    /// must be closed first.
    pub(crate) fn close(mut self) -> Result<(), Error> {
        let truncated = self.call(|connection| {
            let _ = connection.execute_batch("PRAGMA optimize");
            let checkpoint = connection.query_row(
                "PRAGMA wal_checkpoint(TRUNCATE)",
                [],
                WalCheckpointRow::decode,
            )?;
            if checkpoint.busy == 0 {
                Ok(())
            } else {
                Err(Error::CheckpointBusy)
            }
        });
        self.stop();
        truncated
    }

    fn stop(&mut self) {
        // The thread ends when the last sender is gone.
        self.jobs = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How many read connections a database may open at once: enough that a slow
/// read, such as a window of a large list, does not hold up the covers being
/// found beside it (docs/internals/server.md, "SQLite").
const READERS: usize = 4;

#[derive(Debug)]
struct ReaderPool {
    idle: Vec<Connection>,
    opened: usize,
}

/// The read side of a database: a lazy pool of read-only connections opened on
/// demand up to [`READERS`]. When all slots are busy, a waiter wakes as soon
/// as any reader returns its connection.
#[derive(Debug)]
pub(crate) struct Reader {
    location: Location,
    pool: Mutex<ReaderPool>,
    available: Condvar,
}

impl Reader {
    /// Creates a lazy read pool for `location`. Connections open on demand on
    /// the first read, after the writer has initialized the database.
    pub(crate) fn open(location: &Location) -> Self {
        Self {
            location: location.clone(),
            pool: Mutex::new(ReaderPool {
                idle: Vec::new(),
                opened: 0,
            }),
            available: Condvar::new(),
        }
    }

    /// Runs a read on a pooled read-only connection, opening a new one up to
    /// [`READERS`] or waiting until any active connection is returned.
    pub(crate) fn call<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let conn = self.checkout()?;
        struct Return<'a> {
            reader: &'a Reader,
            conn: Option<Connection>,
        }
        impl Drop for Return<'_> {
            fn drop(&mut self) {
                if let Some(conn) = self.conn.take() {
                    if !conn.is_autocommit() {
                        if !std::thread::panicking() {
                            tracing::warn!(
                                "pooled SQLite reader returned with an open transaction; rolling back"
                            );
                        }
                        if let Err(error) = conn.execute_batch("ROLLBACK") {
                            tracing::error!(
                                error = %error,
                                "failed to roll back pooled SQLite reader transaction; discarding connection"
                            );
                        }
                    }
                    if conn.is_autocommit() {
                        if let Ok(mut pool) = self.reader.pool.lock() {
                            pool.idle.push(conn);
                            self.reader.available.notify_one();
                        }
                    } else {
                        drop(conn);
                        if let Ok(mut pool) = self.reader.pool.lock() {
                            pool.opened = pool.opened.saturating_sub(1);
                            self.reader.available.notify_one();
                        }
                    }
                }
            }
        }
        let lease = Return {
            reader: self,
            conn: Some(conn),
        };
        let Some(connection) = lease.conn.as_ref() else {
            return Err(Error::Corrupt("reader lease missing connection"));
        };
        work(connection)
    }

    fn checkout(&self) -> Result<Connection, Error> {
        let mut pool = self
            .pool
            .lock()
            .map_err(|_| Error::Corrupt("reader pool lock poisoned"))?;
        loop {
            if let Some(conn) = pool.idle.pop() {
                return Ok(conn);
            }
            if pool.opened < READERS {
                pool.opened += 1;
                drop(pool);
                struct SlotRelease<'a> {
                    reader: &'a Reader,
                    armed: bool,
                }
                impl Drop for SlotRelease<'_> {
                    fn drop(&mut self) {
                        if self.armed
                            && let Ok(mut pool) = self.reader.pool.lock()
                        {
                            pool.opened = pool.opened.saturating_sub(1);
                            self.reader.available.notify_one();
                        }
                    }
                }
                let mut slot = SlotRelease {
                    reader: self,
                    armed: true,
                };
                let conn = self.location.open_reader()?;
                slot.armed = false;
                return Ok(conn);
            }
            pool = self
                .available
                .wait(pool)
                .map_err(|_| Error::Corrupt("reader pool lock poisoned"))?;
        }
    }

    #[cfg(test)]
    fn opened_count(&self) -> usize {
        self.pool.lock().unwrap().opened
    }
}

/// Runs `work` in one read transaction on `connection`, so that every
/// query in it sees the database as of one commit. Each statement outside
/// a transaction reads the newest commit, and a write between two of them,
/// such as a rebuild that numbers the plays again, would join rows of two
/// different databases. The transaction ends however `work` does, a panic
/// included, so it never holds the log after.
pub fn snapshot<T>(
    connection: &Connection,
    work: impl FnOnce(&Connection) -> Result<T, Error>,
) -> Result<T, Error> {
    struct End<'a>(&'a Connection);
    impl Drop for End<'_> {
        fn drop(&mut self) {
            // ROLLBACK ends a read transaction just as cleanly as COMMIT and
            // fails safe if called on a read-write connection.
            let _ = self.0.execute_batch("ROLLBACK");
        }
    }
    connection.execute_batch("BEGIN")?;
    let _end = End(connection);
    work(connection)
}

#[cfg(test)]
mod tests {
    use rusqlite::StatementStatus;

    use super::*;

    fn pragma(connection: &Connection, name: &str) -> Result<String, Error> {
        Ok(connection
            .query_row(
                &format!("PRAGMA {name}"),
                [],
                sql_row::scalar::<rusqlite::types::Value>,
            )
            .map(|value| match value {
                rusqlite::types::Value::Integer(number) => number.to_string(),
                rusqlite::types::Value::Text(text) => text,
                other => format!("{other:?}"),
            })?)
    }

    #[test]
    fn the_bundled_sqlite_is_the_one_asserted() {
        assert_eq!(rusqlite::version(), SQLITE_VERSION);
        assert_version().unwrap();
    }

    #[test]
    fn a_file_is_opened_with_the_settings_the_notes_ask_for() {
        let dir = tempfile::TempDir::new().unwrap();
        let location = Location::File(dir.path().join("test.db"));
        let writer = Writer::start(&location, "test writer", &[]).unwrap();
        let reader = Reader::open(&location);

        let on_writer = writer
            .call(|connection| {
                Ok([
                    pragma(connection, "journal_mode")?,
                    pragma(connection, "synchronous")?,
                    pragma(connection, "foreign_keys")?,
                    pragma(connection, "recursive_triggers")?,
                    pragma(connection, "busy_timeout")?,
                    pragma(connection, "temp_store")?,
                    pragma(connection, "cache_size")?,
                    pragma(connection, "journal_size_limit")?,
                ])
            })
            .unwrap();
        // synchronous 2 is FULL, and temp_store 2 is MEMORY.
        assert_eq!(
            on_writer,
            ["wal", "2", "1", "1", "5000", "2", "-65536", "67108864"]
        );

        let on_reader = reader
            .call(|connection| {
                Ok([
                    pragma(connection, "journal_mode")?,
                    pragma(connection, "foreign_keys")?,
                    pragma(connection, "recursive_triggers")?,
                    pragma(connection, "query_only")?,
                    pragma(connection, "busy_timeout")?,
                    pragma(connection, "temp_store")?,
                    pragma(connection, "cache_size")?,
                    // SQLite answers with less if it was built to allow less.
                    pragma(connection, "mmap_size")?,
                ])
            })
            .unwrap();
        assert_eq!(
            on_reader,
            ["wal", "1", "1", "1", "5000", "2", "-65536", "2147418112"]
        );
    }

    #[test]
    fn cached_joins_are_compiled_once() {
        let location = Location::memory();
        let writer = Writer::start(&location, "test writer", &[]).unwrap();
        writer
            .call(|connection| {
                connection.execute_batch(
                    "CREATE TABLE album (id INTEGER PRIMARY KEY, artist INTEGER);
                     CREATE TABLE artist (id INTEGER PRIMARY KEY, name TEXT);",
                )?;
                Ok(())
            })
            .unwrap();
        let compiled_again = Reader::open(&location)
            .call(|connection| {
                let mut again = 0;
                for album in 10..20 {
                    let mut statement = connection.prepare_cached(
                        "SELECT name FROM album LEFT JOIN artist ON artist.id = album.artist
                         WHERE album.id = ?1",
                    )?;
                    assert!(!statement.exists([album])?);
                    again = statement.get_status(StatementStatus::RePrepare);
                }
                Ok(again)
            })
            .unwrap();
        assert_eq!(compiled_again, 0);
    }

    #[test]
    fn a_reader_sees_what_the_writer_wrote_and_cannot_write() {
        let dir = tempfile::TempDir::new().unwrap();
        for location in [
            Location::memory(),
            Location::File(dir.path().join("test.db")),
        ] {
            let writer = Writer::start(&location, "test writer", &[]).unwrap();
            let reader = Reader::open(&location);
            writer
                .call(|connection| {
                    connection.execute_batch(
                        "CREATE TABLE note (body TEXT NOT NULL) STRICT;
                         INSERT INTO note VALUES ('first');",
                    )?;
                    Ok(())
                })
                .unwrap();

            let body: String = reader
                .call(|connection| {
                    Ok(connection.query_row("SELECT body FROM note", [], sql_row::scalar)?)
                })
                .unwrap();
            assert_eq!(body, "first");

            let refused = reader.call(|connection| {
                connection.execute("INSERT INTO note VALUES ('second')", [])?;
                Ok(())
            });
            assert!(
                matches!(&refused, Err(Error::Sqlite(error))
                    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::ReadOnly)),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_slow_read_does_not_hold_up_another() {
        let location = Location::memory();
        let writer = Writer::start(&location, "test writer", &[]).unwrap();
        writer
            .call(|connection| Ok(connection.execute_batch("CREATE TABLE note (body)")?))
            .unwrap();
        let reader = Reader::open(&location);
        let (holding, held) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel::<()>(1);
        let reader = &reader;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                reader
                    .call(|_| {
                        holding.send(()).unwrap();
                        released.recv().unwrap();
                        Ok(())
                    })
                    .unwrap();
            });
            held.recv().unwrap();
            // Another read goes ahead while the first is still reading.
            let count: i64 = reader
                .call(|connection| {
                    Ok(connection.query_row("SELECT count(*) FROM note", [], sql_row::scalar)?)
                })
                .unwrap();
            assert_eq!(count, 0);
            release.send(()).unwrap();
        });
    }

    #[test]
    fn two_databases_in_memory_are_separate() {
        let (first, second) = (Location::memory(), Location::memory());
        let first = Writer::start(&first, "test writer", &[]).unwrap();
        let second = Writer::start(&second, "test writer", &[]).unwrap();
        first
            .call(|connection| Ok(connection.execute_batch("CREATE TABLE only_here (x)")?))
            .unwrap();
        let tables: i64 = second
            .call(|connection| {
                Ok(connection.query_row(
                    "SELECT count(*) FROM sqlite_schema",
                    [],
                    sql_row::scalar,
                )?)
            })
            .unwrap();
        assert_eq!(tables, 0);
    }

    sql_row! {
        struct CountDistinctRow {
            count: i64 = "count(*)",
            distinct: i64 = "count(DISTINCT n)",
        }
    }

    #[test]
    fn writes_run_in_the_order_they_were_sent() {
        let writer = Writer::start(&Location::memory(), "test writer", &[]).unwrap();
        writer
            .call(|connection| Ok(connection.execute_batch("CREATE TABLE step (n INTEGER)")?))
            .unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..25 {
                        writer
                            .call(|connection| {
                                // Read, then write: two of these at once
                                // would lose a count.
                                let next: i64 = connection.query_row(
                                    "SELECT count(*) FROM step",
                                    [],
                                    sql_row::scalar,
                                )?;
                                connection.execute("INSERT INTO step VALUES (?1)", [next])?;
                                Ok(())
                            })
                            .unwrap();
                    }
                });
            }
        });
        let totals = writer
            .call(|connection| Ok(CountDistinctRow::query_one(connection, "FROM step", [])?))
            .unwrap();
        assert_eq!((totals.count, totals.distinct), (100, 100));
    }

    #[test]
    fn closing_empties_the_write_ahead_log() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("test.db");
        let location = Location::File(path.clone());
        let writer = Writer::start(&location, "test writer", &[]).unwrap();
        writer
            .call(|connection| Ok(connection.execute_batch("CREATE TABLE note (body)")?))
            .unwrap();
        let wal = dir.path().join("test.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        writer.close().unwrap();
        // SQLite removes an empty log when the last connection closes.
        assert!(!wal.exists());
        assert!(std::fs::metadata(&path).unwrap().len() > 0);
    }

    fn notes(connection: &Connection) -> Result<i64, Error> {
        Ok(connection.query_row("SELECT count(*) FROM note", [], sql_row::scalar)?)
    }

    #[test]
    fn a_snapshot_reads_one_commit_throughout_and_a_read_outside_one_does_not() {
        let dir = tempfile::TempDir::new().unwrap();
        let location = Location::File(dir.path().join("test.db"));
        let writer = Writer::start(&location, "test writer", &[]).unwrap();
        writer
            .call(|connection| Ok(connection.execute_batch("CREATE TABLE note (body)")?))
            .unwrap();
        let reader = Reader::open(&location);
        let write = || {
            writer
                .call(|connection| Ok(connection.execute_batch("INSERT INTO note VALUES ('x')")?))
                .unwrap();
        };
        let outside = reader
            .call(|connection| {
                let first = notes(connection)?;
                write();
                Ok((first, notes(connection)?))
            })
            .unwrap();
        assert_eq!(outside, (0, 1));
        let inside = reader
            .call(|connection| {
                snapshot(connection, |connection| {
                    let first = notes(connection)?;
                    write();
                    Ok((first, notes(connection)?))
                })
            })
            .unwrap();
        assert_eq!(inside, (1, 1));
    }

    #[test]
    fn a_read_that_panics_in_a_snapshot_leaves_no_transaction_open() {
        let dir = tempfile::TempDir::new().unwrap();
        let location = Location::File(dir.path().join("test.db"));
        let writer = Writer::start(&location, "test writer", &[]).unwrap();
        writer
            .call(|connection| Ok(connection.execute_batch("CREATE TABLE note (body)")?))
            .unwrap();
        let reader = Reader::open(&location);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            reader.call(|connection| {
                snapshot(connection, |connection| -> Result<(), Error> {
                    notes(connection)?;
                    panic!("a read that panics");
                })
            })
        }));
        assert!(panicked.is_err());
        writer
            .call(|connection| {
                connection.execute_batch("INSERT INTO note VALUES ('x')")?;
                Ok(connection.busy_timeout(Duration::ZERO)?)
            })
            .unwrap();
        // Unlike a read left open, it holds nothing that stops the close.
        writer.close().unwrap();
    }

    #[test]
    fn closing_with_a_read_in_progress_says_so() {
        let dir = tempfile::TempDir::new().unwrap();
        let location = Location::File(dir.path().join("test.db"));
        let writer = Writer::start(&location, "test writer", &[]).unwrap();
        writer
            .call(|connection| Ok(connection.execute_batch("CREATE TABLE note (body)")?))
            .unwrap();
        let reader = Reader::open(&location);
        let (in_read_tx, in_read_rx) = mpsc::sync_channel(1);
        std::thread::scope(|scope| {
            let (release_tx, release_rx) = mpsc::sync_channel(1);
            // Hold a live read snapshot open while the writer attempts to checkpoint and close.
            // `release_tx` lives inside the scope so an assertion failure drops it and wakes `holder`.
            let reader_ref = &reader;
            let holder = scope.spawn(move || {
                reader_ref
                    .call(|connection| {
                        snapshot(connection, |connection| {
                            let _ = notes(connection)?;
                            let _ = in_read_tx.send(());
                            let _ = release_rx.recv();
                            Ok(())
                        })
                    })
                    .unwrap();
            });
            in_read_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("reader did not enter snapshot");
            writer
                .call(|connection| {
                    connection.execute_batch("INSERT INTO note VALUES ('x')")?;
                    // Not the five seconds a server gives a reader to finish.
                    Ok(connection.busy_timeout(Duration::ZERO)?)
                })
                .unwrap();
            assert!(matches!(writer.close(), Err(Error::CheckpointBusy)));
            let _ = release_tx.send(());
            holder.join().unwrap();
        });
    }

    mod connection {
        use super::*;

        #[test]
        fn recursive_triggers_blocks_insert_or_replace() {
            let writer = Writer::start(&Location::memory(), "test writer", &[]).unwrap();
            writer
                .call(|connection| {
                    connection.execute_batch(
                        "CREATE TABLE ledger (id INTEGER PRIMARY KEY, body TEXT NOT NULL) STRICT;
                         CREATE TRIGGER ledger_no_delete BEFORE DELETE ON ledger BEGIN
                             SELECT RAISE(ABORT, 'ledger is immutable');
                         END;
                         INSERT INTO ledger (id, body) VALUES (1, 'original');",
                    )?;
                    Ok(())
                })
                .unwrap();

            let refused = writer.call(|connection| {
                connection.execute(
                    "INSERT OR REPLACE INTO ledger (id, body) VALUES (1, 'overwritten')",
                    [],
                )?;
                Ok(())
            });
            assert!(
                refused.is_err(),
                "INSERT OR REPLACE bypassed DELETE trigger"
            );

            let body: String = writer
                .call(|connection| {
                    Ok(connection.query_row(
                        "SELECT body FROM ledger WHERE id = 1",
                        [],
                        sql_row::scalar,
                    )?)
                })
                .unwrap();
            assert_eq!(body, "original");
        }
    }

    mod writer {
        use super::*;

        #[test]
        fn panic_in_transaction_rolls_back() {
            let location = Location::memory();
            let writer = Writer::start(&location, "test writer", &[]).unwrap();
            let reader = Reader::open(&location);
            writer
                .call(|connection| {
                    connection.execute_batch("CREATE TABLE note (body TEXT NOT NULL) STRICT;")?;
                    Ok(())
                })
                .unwrap();

            // Panic inside a rusqlite::Transaction.
            let panicked: Result<(), Error> = writer.call(|connection| {
                let tx = connection.transaction()?;
                tx.execute("INSERT INTO note VALUES ('rolled back tx')", [])?;
                panic!("simulated write panic inside transaction");
            });
            assert!(matches!(panicked, Err(Error::WriterPanicked)));

            // Panic inside a raw BEGIN IMMEDIATE (no Drop guard).
            let panicked_raw: Result<(), Error> = writer.call(|connection| {
                connection.execute_batch(
                    "BEGIN IMMEDIATE; INSERT INTO note VALUES ('rolled back raw');",
                )?;
                panic!("simulated write panic inside raw begin");
            });
            assert!(matches!(panicked_raw, Err(Error::WriterPanicked)));

            // Writer continues serving cleanly, with autocommit restored and zero leaked rows.
            let autocommit = writer
                .call(|connection| {
                    assert!(connection.is_autocommit());
                    connection.execute("INSERT INTO note VALUES ('kept')", [])?;
                    Ok(connection.is_autocommit())
                })
                .unwrap();
            assert!(autocommit);

            let kept: Vec<String> = reader
                .call(|connection| {
                    let mut stmt = connection.prepare("SELECT body FROM note ORDER BY rowid")?;
                    let rows = stmt.query_map([], sql_row::scalar)?;
                    Ok(rows.collect::<Result<_, _>>()?)
                })
                .unwrap();
            assert_eq!(kept, ["kept"]);
        }

        #[test]
        fn failed_rollback_triggers_fatal_handler() {
            fn fail_rollback(_connection: &Connection) -> rusqlite::Result<()> {
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                    Some("simulated rollback I/O failure".to_owned()),
                ))
            }

            let (fatal_tx, fatal_rx) = mpsc::sync_channel(1);
            let writer = Writer::start_with_rollback_policy(
                &Location::memory(),
                "test writer",
                &[],
                RollbackFailure::Test {
                    rollback: fail_rollback,
                    notify: fatal_tx,
                },
            )
            .unwrap();
            writer
                .call(|connection| {
                    connection.execute_batch("CREATE TABLE note (body TEXT NOT NULL) STRICT;")?;
                    Ok(())
                })
                .unwrap();

            // Panic inside an open transaction so rollback is required and fails.
            let outcome: Result<(), Error> = writer.call(|connection| {
                connection.execute_batch("BEGIN IMMEDIATE; INSERT INTO note VALUES ('stuck');")?;
                panic!("panic with failing rollback");
            });
            assert!(matches!(outcome, Err(Error::WriterStopped)));
            let fatal_reason = fatal_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("fatal rollback handler did not fire");
            assert!(
                fatal_reason.contains("simulated rollback I/O failure"),
                "{fatal_reason}"
            );
            // Writer loop terminated rather than serving on a poisoned transaction.
            assert!(matches!(writer.call(|_| Ok(())), Err(Error::WriterStopped)));
        }
    }

    mod reader {
        use super::*;

        #[test]
        fn lazy_pool_opens_on_demand() {
            let location = Location::memory();
            let writer = Writer::start(&location, "test writer", &[]).unwrap();
            writer
                .call(|connection| Ok(connection.execute_batch("CREATE TABLE note (body)")?))
                .unwrap();
            let reader = Reader::open(&location);
            assert_eq!(reader.opened_count(), 0);

            for _ in 0..3 {
                assert_eq!(reader.call(notes).unwrap(), 0);
            }
            assert_eq!(reader.opened_count(), 1);
        }

        #[test]
        fn open_transaction_rolls_back_on_error_return() {
            let location = Location::memory();
            let writer = Writer::start(&location, "test writer", &[]).unwrap();
            writer
                .call(|connection| Ok(connection.execute_batch("CREATE TABLE note (body)")?))
                .unwrap();
            let reader = Reader::open(&location);

            // A read closure starts a transaction and returns Err without ending it.
            let err: Result<(), Error> = reader.call(|connection| {
                connection.execute_batch("BEGIN; SELECT count(*) FROM note;")?;
                Err(Error::Invalid("aborted read"))
            });
            assert!(matches!(err, Err(Error::Invalid(_))));
            assert_eq!(reader.opened_count(), 1);

            writer
                .call(|connection| {
                    Ok(connection.execute_batch("INSERT INTO note VALUES ('fresh')")?)
                })
                .unwrap();

            // Reusing the same pooled reader sees fresh commits and starts a new snapshot cleanly.
            let seen = reader
                .call(|connection| snapshot(connection, notes))
                .unwrap();
            assert_eq!(seen, 1);
            assert_eq!(reader.opened_count(), 1);
        }

        #[test]
        fn waiter_wakes_when_any_reader_frees() {
            let location = Location::memory();
            let writer = Writer::start(&location, "test writer", &[]).unwrap();
            writer
                .call(|connection| Ok(connection.execute_batch("CREATE TABLE note (body)")?))
                .unwrap();
            let reader = Reader::open(&location);

            let (entered_tx, entered_rx) = mpsc::sync_channel(READERS);
            let mut releases = Vec::new();
            let reader_ref = &reader;

            std::thread::scope(|scope| {
                // Occupy all READERS slots concurrently.
                for idx in 0..READERS {
                    let (rel_tx, rel_rx) = mpsc::sync_channel::<()>(1);
                    releases.push(rel_tx);
                    let entered = entered_tx.clone();
                    scope.spawn(move || {
                        reader_ref
                            .call(|_| {
                                entered.send(idx).unwrap();
                                rel_rx.recv().unwrap();
                                Ok(())
                            })
                            .unwrap();
                    });
                }
                for _ in 0..READERS {
                    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                assert_eq!(reader.opened_count(), READERS);

                // Queue a fifth reader, then release slot 2 (not slot 0).
                let (fifth_done_tx, fifth_done_rx) = mpsc::sync_channel(1);
                scope.spawn(move || {
                    let count = reader_ref.call(notes).unwrap();
                    fifth_done_tx.send(count).unwrap();
                });

                releases[2].send(()).unwrap();
                assert_eq!(
                    fifth_done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                    0
                );

                // Release remaining readers.
                for (idx, tx) in releases.into_iter().enumerate() {
                    if idx != 2 {
                        tx.send(()).unwrap();
                    }
                }
            });
        }
    }
}
