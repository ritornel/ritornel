//! `library.db`: the library, which follows the hub role from machine to
//! machine. One server may write it, the one its hub pointer names. See
//! "Storage split" and "Commands, receipts, and revisions" in
//! docs/internals/server.md, and "Server identity and hub role" in
//! docs/internals/linking.md.
//!
//! There is one way to change a library: [`LibraryStore::write`]. A write
//! is a closure that runs in one transaction. The transaction takes the
//! next library revision, which the closure stamps on every row it inserts
//! or changes, logs one `library_revision` row and, for a command, records
//! the receipt that makes a retry harmless. A transaction that fails leaves
//! none of it.

use std::cell::Cell;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, RwLock};

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::invalidation::InvalidationSet;
use crate::migrate::{self, Migrated};
use crate::sql_row;
use crate::sql_row::SelectSpec;
use crate::sqlite::{self, Location, Reader, Writer};
use crate::{Clock, Entropy, Error, Id, ServerIdentity, new_id};

/// What the endpoint of a server's own player is called.
pub const OWN_PLAYER: &str = "player";

/// Adds the endpoint of `player`, which the server in row `server` drives.
pub fn add_player_endpoint(
    write: &Write<'_>,
    server: i64,
    player: Id,
    name: &str,
) -> Result<i64, Error> {
    let connection = write.connection();
    connection.execute(
        "INSERT INTO history_endpoint (public_id, kind, server_id, name, rev, player_pid)
         VALUES (?1, 'player', ?2, ?3, ?4, ?5)",
        (
            write.new_id()?.as_bytes(),
            server,
            name,
            write.rev(),
            player.as_bytes(),
        ),
    )?;
    Ok(connection.last_insert_rowid())
}

/// The classes of metadata source and their ranks, highest first: what a
/// new library starts with. See "Catalog projection and displayed metadata"
/// in docs/internals/identity.md.
const METADATA_SOURCES: [(&str, i64); 6] = [
    ("user", 60),
    ("musicbrainz", 50),
    ("beets", 40),
    ("file_tags", 30),
    ("device", 20),
    ("inferred", 10),
];

/// The name of the listener a new library starts with. Display text only.
const DEFAULT_LISTENER: &str = "owner";

/// What tells one request from another that reuses its command ID: the
/// SHA-256 of the method's name and the params.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// The fingerprint of a call of `method` with these params, as bytes
    /// that are the same whenever the request is the same.
    pub fn of(method: &str, params: &[u8]) -> Self {
        let mut hash = Sha256::new();
        hash.update(method.as_bytes());
        // No method name holds a zero byte, so the two parts cannot run
        // together.
        hash.update([0]);
        hash.update(params);
        Self(hash.finalize().into())
    }

    /// The fingerprint as it is stored.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// What makes a write a command: the ID its client minted for it, and the
/// fingerprint of the request. See "Commands, receipts, and revisions" in
/// docs/internals/server.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Command {
    /// The command ID. A job step derives its own from the job's ID and
    /// the step number.
    pub id: Id,
    /// What the request was.
    pub fingerprint: Fingerprint,
}

/// What kind of thing holds a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubjectKind {
    /// A person's client.
    Person,
    /// An agent.
    Agent,
    /// Another server.
    Server,
}

impl SubjectKind {
    /// The kind as `session.subject_kind`, `library_revision.client_kind` and
    /// every `actor_kind` column hold it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
            Self::Server => "server",
        }
    }
}

/// The client a write was made for: the session, by its public ID in the
/// handling server's `server.db`, and what kind of thing holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Client {
    /// The session's public ID.
    pub session: Id,
    /// The session's subject kind.
    pub kind: SubjectKind,
}

/// Which call a write is, and for whom: what its `library_revision` row
/// records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteRequest {
    /// The contract call or the internal writer, such as `scan.step`.
    pub method: &'static str,
    /// The command, for a write that has a receipt. A write with none,
    /// such as a history ingest, is safe to repeat by other means.
    pub command: Option<Command>,
    /// The client, or `None` for the server's own work.
    pub client: Option<Client>,
}

impl WriteRequest {
    /// Who a row this write makes is attributed to, as its `actor_kind` and
    /// `actor_session_pid` hold it: the client's kind and session, or a
    /// person with no session when there is no client.
    pub fn actor(&self) -> (&'static str, Option<[u8; 16]>) {
        match self.client {
            Some(client) => (client.kind.as_str(), Some(*client.session.as_bytes())),
            None => (SubjectKind::Person.as_str(), None),
        }
    }
}

/// What became of a write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    /// The library revision the write was committed at.
    pub revision: i64,
    /// The result, as the JSON the write returned.
    pub result_json: String,
    /// Whether this is the stored result of a command that had already
    /// been carried out. Nothing was written this time.
    pub replayed: bool,
    /// Library domains touched by this write (`InvalidationSet::NONE` on replay
    /// or when nothing shown changed; defaults to `InvalidationSet::ALL_VISIBLE`
    /// when a write does not declare specific domains).
    pub touched: InvalidationSet,
}

/// A write that has been committed: what a [`CommitHook`] is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Committed {
    /// The library revision it was committed at.
    pub revision: i64,
    /// The contract call or the internal writer it was, as its
    /// [`WriteRequest`] names it.
    pub method: &'static str,
    /// Whether the write may have changed anything shown. Always equals
    /// `!touched.is_empty()`.
    pub shown: bool,
    /// Library domains touched by the committed write.
    pub touched: InvalidationSet,
}

/// Told of every write after it commits, on the writer thread and in the
/// order of the commits. It is how the server tells clients that the
/// library changed (docs/internals/server.md, "Commands, receipts, and
/// revisions": events are hints sent after commit). It must be quick: the next
/// write waits for it.
pub type CommitHook = Arc<dyn Fn(Committed) + Send + Sync>;

/// Runs inside the write transaction whenever a write marks history inputs as
/// changed via [`Write::advance_history_input_revision`], right after
/// `library_meta.history_input_revision` advances.
pub type HistoryInputHook = Arc<dyn Fn(&Write<'_>) -> Result<(), Error> + Send + Sync>;

/// What `library_meta` says: which library this is, which server may write
/// it, and how far it has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LibraryMeta {
    /// The library's ID.
    pub library_id: Id,
    /// The server the hub pointer names. `None` is a released library,
    /// which no server may write.
    pub hub: Option<Id>,
    /// Raised by every release and adopt.
    pub hub_epoch: i64,
    /// The library revision: the number of the last write.
    pub revision: i64,
}

/// One library write in progress: the transaction, and the revision to
/// stamp on every row it inserts or changes.
pub struct Write<'a> {
    transaction: &'a Transaction<'a>,
    rev: i64,
    now_ms: i64,
    entropy: &'a dyn Entropy,
    /// Set when the write says it changed nothing shown.
    nothing_shown: Cell<bool>,
    /// Domains explicitly marked via [`Write::touch`]; `None` means untagged
    /// (fails safe to [`InvalidationSet::ALL_VISIBLE`] unless `nothing_shown`
    /// is set).
    touched: Cell<Option<InvalidationSet>>,
    /// Set when catalog or identity inputs to history derivation changed.
    history_input_changed: Cell<bool>,
}

impl fmt::Debug for Write<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Write")
            .field("rev", &self.rev)
            .field("now_ms", &self.now_ms)
            .field("touched", &self.touched())
            .finish_non_exhaustive()
    }
}

impl Write<'_> {
    /// The connection, inside the write's transaction.
    pub fn connection(&self) -> &Connection {
        self.transaction
    }

    /// The revision this write is: what goes in `rev`.
    pub fn rev(&self) -> i64 {
        self.rev
    }

    /// A new public ID.
    pub fn new_id(&self) -> Result<Id, Error> {
        new_id(self.now_ms, self.entropy)
    }

    /// When the write began, as Unix milliseconds: the one time every row
    /// of the write is stamped with.
    pub fn now_ms(&self) -> i64 {
        self.now_ms
    }

    /// Says that the write changed nothing shown: records
    /// [`InvalidationSet::NONE`] so no visible change event is emitted.
    pub fn changes_nothing_shown(&self) {
        self.nothing_shown.set(true);
    }

    /// Marks `domains` as touched by this write.
    pub fn touch(&self, domains: InvalidationSet) {
        let current = self.touched.get().unwrap_or(InvalidationSet::NONE);
        self.touched.set(Some(current | domains));
    }

    /// The resolved domains touched by this write.
    pub fn touched(&self) -> InvalidationSet {
        if self.nothing_shown.get() {
            InvalidationSet::NONE
        } else {
            self.touched.get().unwrap_or(InvalidationSet::ALL_VISIBLE)
        }
    }

    /// Marks that this write changed catalog or identity inputs to history
    /// derivation (bindings, display projection, or entity successors):
    /// advances `library_meta.history_input_revision` to `rev` and invokes
    /// the store's [`HistoryInputHook`] inside the same transaction.
    /// Ratings, history corrections, and listener time zones still update
    /// derived history directly until the batched history projector lands.
    pub fn advance_history_input_revision(&self) {
        self.history_input_changed.set(true);
    }
}

sql_row! {
    struct StoredReceiptRow {
        request_fingerprint: Vec<u8>,
        result_json: String,
        rev: i64,
    }
}

sql_row! {
    struct LibraryMetaRow {
        library_id: [u8; 16],
        hub_epoch: i64,
        rev: i64,
        hub_pid: Option<[u8; 16]> = "(SELECT public_id FROM server WHERE server.id = library_meta.hub_server_id)",
    }
}

/// An open `library.db` that this server may write: one write connection on
/// a thread of its own, and a lazy pool of read-only connections for reads.
#[derive(Debug)]
pub struct LibraryStore {
    /// Where the database is, for a read that wants a connection of its
    /// own: an export.
    location: Location,
    writer: Writer,
    reader: Reader,
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    migrated: Migrated,
    library_id: Id,
    /// This server, which the hub pointer named when the library was
    /// opened. Every write checks that it still does.
    hub: Id,
    /// Told of each write once it has committed.
    on_commit: HookSlot<CommitHook>,
    /// Run inside a write transaction when `history_input_revision` advances.
    on_history_input_change: HookSlot<HistoryInputHook>,
}

struct HookSlot<H>(RwLock<Option<H>>);

impl<H> Default for HookSlot<H> {
    fn default() -> Self {
        Self(RwLock::new(None))
    }
}

impl<H> fmt::Debug for HookSlot<H> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HookSlot")
    }
}

impl<H: Clone> HookSlot<H> {
    fn get(&self, poisoned: &'static str) -> Result<Option<H>, Error> {
        Ok(self.0.read().map_err(|_| Error::Corrupt(poisoned))?.clone())
    }

    fn set(&self, hook: H, name: &str) {
        let previous = match self.0.write() {
            Ok(mut guard) => guard.replace(hook),
            Err(_) => {
                tracing::error!(hook = name, "hook lock poisoned; refusing to install hook");
                return;
            }
        };
        drop(previous);
    }
}

impl LibraryStore {
    /// The hub's clock now, read by the caller and not by the writer.
    pub fn clock_now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// Creates the library in the file at `path`, with `server` as its hub,
    /// and opens it. The file may be missing or hold no library yet. One
    /// that holds a library is refused with [`Error::LibraryExists`] and
    /// left as it was.
    ///
    /// Creating is the library's first write, revision 1: one transaction
    /// holds the library's ID and hub pointer, the registry row for
    /// `server`, the default listener, the metadata sources with their
    /// ranks, this server's player endpoint and the endpoint for
    /// corrections, and the receipt of `request`. `receipt` is given the
    /// library as it then is and returns the result to store and to answer
    /// with.
    pub fn create<R>(
        path: &Path,
        server: &ServerIdentity,
        request: WriteRequest,
        receipt: R,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<(Self, Written), Error>
    where
        R: FnOnce(&LibraryMeta) -> String + Send + 'static,
    {
        Self::create_at(
            Location::File(path.to_owned()),
            server,
            request,
            receipt,
            clock,
            entropy,
        )
    }

    /// Creates a library in a new database in memory, for tests.
    pub fn create_in_memory<R>(
        server: &ServerIdentity,
        request: WriteRequest,
        receipt: R,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<(Self, Written), Error>
    where
        R: FnOnce(&LibraryMeta) -> String + Send + 'static,
    {
        Self::create_at(Location::memory(), server, request, receipt, clock, entropy)
    }

    fn create_at<R>(
        location: Location,
        server: &ServerIdentity,
        request: WriteRequest,
        receipt: R,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<(Self, Written), Error>
    where
        R: FnOnce(&LibraryMeta) -> String + Send + 'static,
    {
        sqlite::assert_version()?;
        let writer = Writer::start(&location, "library.db writer", migrate::LIBRARY)?;
        let (hub, name) = (server.server_id, server.name.clone());
        let created = {
            let (clock, entropy) = (Arc::clone(&clock), Arc::clone(&entropy));
            writer.call(move |connection| {
                // Before anything is changed: a library that is there is
                // not this call's to migrate.
                if read_meta(connection)?.is_some() {
                    return Err(Error::LibraryExists);
                }
                let migrated = migrate::run(connection, migrate::LIBRARY, &*clock)?;
                let now_ms = clock.now_ms();
                let library_id = new_id(now_ms, &*entropy)?;
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                // The registry row and the pointer are what make this
                // server the one that may write, so they go in ahead of
                // the write that every other row of revision 1 is part of.
                // The pointer's counter starts at 0 and that write takes 1.
                transaction.execute(
                    "INSERT INTO server (public_id, name, created_at_ms, rev) VALUES (?1, ?2, ?3, 1)",
                    (hub.as_bytes(), &name, now_ms),
                )?;
                let hub_row = transaction.last_insert_rowid();
                transaction.execute(
                    "INSERT INTO library_meta
                       (id, library_id, hub_server_id, hub_epoch, rev, created_at_ms)
                     VALUES (1, ?1, ?2, 1, 0, ?3)",
                    (library_id.as_bytes(), hub_row, now_ms),
                )?;
                let (written, _) =
                    write_in(&transaction, hub, &request, now_ms, &*entropy, None, |write| {
                        first_rows(write, hub_row)?;
                        Ok(receipt(&LibraryMeta {
                            library_id,
                            hub: Some(hub),
                            hub_epoch: 1,
                            revision: write.rev(),
                        }))
                    })?;
                transaction.commit()?;
                Ok((migrated, library_id, written))
            })?
        };
        let (migrated, library_id, written) = created;
        let reader = Reader::open(&location);
        let store = Self {
            location,
            writer,
            reader,
            clock,
            entropy,
            migrated,
            library_id,
            hub,
            on_commit: HookSlot::default(),
            on_history_input_change: HookSlot::default(),
        };
        Ok((store, written))
    }

    /// Opens the library at `path` for the server `server_id` to write, and
    /// brings its schema up to date.
    ///
    /// It refuses with [`Error::NotTheHub`] if the library's hub pointer is
    /// empty or names another server, and with [`Error::NoLibrary`] if the
    /// file is missing or holds no library. Either way the library is not
    /// migrated and nothing in it is changed. It also refuses what
    /// [`ServerStore::open`](crate::ServerStore::open) refuses.
    pub fn open(
        path: &Path,
        server_id: Id,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<Self, Error> {
        // Starting the writer sets the journal mode, so the pointer is read
        // first on a connection that writes nothing.
        Self::check(path, server_id)?;
        let location = Location::File(path.to_owned());
        let writer = Writer::start(&location, "library.db writer", migrate::LIBRARY)?;
        let (migrated, library_id) = {
            let clock = Arc::clone(&clock);
            writer.call(move |connection| {
                let meta = read_meta(connection)?.ok_or(Error::NoLibrary)?;
                if meta.hub != Some(server_id) {
                    return Err(not_the_hub(&meta, server_id));
                }
                let migrated = migrate::run(connection, migrate::LIBRARY, &*clock)?;
                Ok((migrated, meta.library_id))
            })?
        };
        let reader = Reader::open(&location);
        Ok(Self {
            location,
            writer,
            reader,
            clock,
            entropy,
            migrated,
            library_id,
            hub: server_id,
            on_commit: HookSlot::default(),
            on_history_input_change: HookSlot::default(),
        })
    }

    /// What `library_meta` says in the library at `path`, if the server
    /// `server_id` may write it. It refuses with [`Error::NotTheHub`] and
    /// [`Error::NoLibrary`] as [`open`](Self::open) does, and reads on a
    /// read-only connection, so nothing in the file changes, its journal
    /// mode included.
    pub fn check(path: &Path, server_id: Id) -> Result<LibraryMeta, Error> {
        sqlite::assert_version()?;
        // SQLite would make the file, and a library is never made by
        // looking for one.
        if !path.try_exists().unwrap_or(true) {
            return Err(Error::NoLibrary);
        }
        let connection = Location::File(path.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let meta = read_meta(&connection)?.ok_or(Error::NoLibrary)?;
        if meta.hub != Some(server_id) {
            return Err(not_the_hub(&meta, server_id));
        }
        Ok(meta)
    }

    /// The library's ID.
    pub fn library_id(&self) -> Id {
        self.library_id
    }

    /// The schema version the database is at.
    pub fn schema_version(&self) -> i64 {
        self.migrated.version
    }

    /// How many migrations opening the database applied. 0 when it was up
    /// to date.
    pub fn migrations_applied(&self) -> usize {
        self.migrated.applied
    }

    /// What `library_meta` says now.
    pub fn meta(&self) -> Result<LibraryMeta, Error> {
        self.reader
            .call(|connection| read_meta(connection)?.ok_or(Error::NoLibrary))
    }

    /// Answers a request to create a library here, where there is one
    /// already. If `request` is the command that created this library, sent
    /// again, the answer is the result it was given the first time. If it
    /// is that command's ID with other params, it is
    /// [`Error::CommandMismatch`]. Any other command is refused with
    /// [`Error::LibraryExists`]. Nothing is written in any of the three.
    pub fn created_by(&self, request: WriteRequest) -> Result<Written, Error> {
        self.write(request, |_| Err(Error::LibraryExists))
    }

    /// Changes the library: the only way there is.
    ///
    /// `work` runs on the writer thread in one transaction and returns the
    /// write's result as JSON. Before it runs, the transaction takes the
    /// next library revision, which `work` stamps on every row it inserts
    /// or changes. After it, the transaction logs the `library_revision`
    /// row and, for a command, the `library_command` receipt, and commits
    /// them with the rows. If anything fails, nothing is kept: no revision
    /// is used up, and a rejected command leaves no receipt.
    ///
    /// A command that was carried out before is not carried out again: the
    /// same ID with the same fingerprint returns the stored result, and
    /// with another fingerprint is [`Error::CommandMismatch`]. `work` runs
    /// in neither case.
    pub fn write<F>(&self, request: WriteRequest, work: F) -> Result<Written, Error>
    where
        F: FnOnce(&Write<'_>) -> Result<String, Error> + Send + 'static,
    {
        self.write_guarded(request, None, work)
    }

    /// As [`write`](Self::write), checking `cancel` before queuing and
    /// again inside `BEGIN IMMEDIATE` before any mutation or revision bump.
    pub fn write_guarded<F>(
        &self,
        request: WriteRequest,
        cancel: Option<crate::JobCancel>,
        work: F,
    ) -> Result<Written, Error>
    where
        F: FnOnce(&Write<'_>) -> Result<String, Error> + Send + 'static,
    {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        let (clock, entropy, hub) = (Arc::clone(&self.clock), Arc::clone(&self.entropy), self.hub);
        let on_commit = self.on_commit.get("commit hook lock poisoned")?;
        let on_history_input_change = self
            .on_history_input_change
            .get("history input hook lock poisoned")?;
        self.writer.call(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            let (written, shown) = write_in(
                &transaction,
                hub,
                &request,
                clock.now_ms(),
                &*entropy,
                on_history_input_change.as_ref(),
                work,
            )?;
            transaction.commit()?;
            // The one place a write is known to have committed. A replayed
            // command wrote nothing, so there is nothing to tell. Catch any
            // hook panic here so a durable commit is never reported as failed.
            if let Some(hook) = on_commit
                && !written.replayed
            {
                let committed = Committed {
                    revision: written.revision,
                    method: request.method,
                    shown,
                    touched: written.touched,
                };
                if let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(committed)))
                {
                    tracing::error!(
                        panic = %sqlite::panic_message(&*payload),
                        method = request.method,
                        revision = written.revision,
                        "commit hook panicked after library write committed"
                    );
                }
            }
            Ok(written)
        })
    }

    /// Runs `work` as a write would, on the writer thread in one
    /// transaction with the next revision, and always rolls it back:
    /// nothing is kept, no revision is used up, and no one is told. A
    /// preview made so is what the write would do.
    pub fn rehearse<F, T>(&self, work: F) -> Result<T, Error>
    where
        F: FnOnce(&Write<'_>) -> Result<T, Error> + Send + 'static,
        T: Send + 'static,
    {
        let (clock, entropy, hub) = (Arc::clone(&self.clock), Arc::clone(&self.entropy), self.hub);
        self.writer.call(move |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let rev = take_revision(&transaction, hub)?;
            let result = {
                let write = Write {
                    transaction: &transaction,
                    rev,
                    now_ms: clock.now_ms(),
                    entropy: &*entropy,
                    nothing_shown: Cell::new(false),
                    touched: Cell::new(None),
                    history_input_changed: Cell::new(false),
                };
                work(&write)
            };
            transaction.rollback()?;
            result
        })
    }

    /// Tells `hook` of every write from now on, after it commits. A second
    /// hook replaces the first.
    pub fn on_commit(&self, hook: CommitHook) {
        self.on_commit.set(hook, "commit");
    }

    /// Installs `hook` to run inside a write transaction whenever a write
    /// advances `history_input_revision`. A second hook replaces the first.
    pub fn on_history_input_change(&self, hook: HistoryInputHook) {
        self.on_history_input_change.set(hook, "history_input");
    }

    /// Whether adding a music folder needs to check it against portable devices.
    pub fn has_sync_targets(&self) -> Result<bool, Error> {
        self.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sync_target WHERE setup <> 'forgotten')",
                [],
                sql_row::scalar,
            )?)
        })
    }

    /// Where the database is.
    pub fn location(&self) -> &Location {
        &self.location
    }

    /// The clock the store takes its times from.
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Runs a short read on a pooled read-only connection.
    pub fn read<T>(&self, work: impl FnOnce(&Connection) -> Result<T, Error>) -> Result<T, Error> {
        self.reader.call(work)
    }

    /// Runs a read of several queries on a pooled read-only connection, in one
    /// read transaction, so that they all see the library as of one commit.
    pub fn read_snapshot<T>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.reader
            .call(|connection| crate::sqlite::snapshot(connection, work))
    }

    /// The server whose library this is: this one.
    pub fn hub(&self) -> Id {
        self.hub
    }

    /// The stored result of a command carried out before, read without
    /// taking the writer: a call that checks the disk first answers a
    /// replay before it looks. The write still checks again.
    pub fn replay(&self, command: &Command) -> Result<Option<Written>, Error> {
        let command = *command;
        self.reader
            .call(move |connection| stored_receipt(connection, &command))
    }

    /// The stored result of the command with this ID, if it has been
    /// carried out. A job asks before it redoes a step that a crash may have
    /// cut off after its commit.
    pub fn command_result(&self, command: Id) -> Result<Option<String>, Error> {
        self.reader.call(|connection| {
            Ok(connection
                .query_row(
                    "SELECT result_json FROM library_command WHERE command_id = ?1",
                    [command.as_bytes()],
                    sql_row::scalar,
                )
                .optional()?)
        })
    }

    /// Closes the database after a clean stop: moves the write-ahead log
    /// into the file and empties it.
    pub fn close(self) -> Result<(), Error> {
        drop(self.reader);
        self.writer.close()
    }

    /// Runs `work` directly on the library writer thread for synchronization tests.
    #[cfg(feature = "test-helpers")]
    pub fn run_on_writer_for_test<T, F>(&self, work: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, Error> + Send + 'static,
    {
        self.writer.call(work)
    }

    /// Signals `tx` as soon as the next job is queued on the library writer thread.
    #[cfg(feature = "test-helpers")]
    pub fn notify_next_enqueue_for_test(&self, tx: std::sync::mpsc::SyncSender<()>) {
        self.writer.notify_next_enqueue(tx);
    }
}

/// The stored result of `command`, if it was carried out before: the same
/// ID with another fingerprint is [`Error::CommandMismatch`].
fn stored_receipt(connection: &Connection, command: &Command) -> Result<Option<Written>, Error> {
    let stored = StoredReceiptRow::query_optional(
        connection,
        "FROM library_command WHERE command_id = ?1",
        [command.id.as_bytes()],
    )?;
    match stored {
        None => Ok(None),
        Some(row) if row.request_fingerprint == command.fingerprint.0 => Ok(Some(Written {
            revision: row.rev,
            result_json: row.result_json,
            replayed: true,
            touched: InvalidationSet::NONE,
        })),
        Some(_) => Err(Error::CommandMismatch {
            command: command.id,
        }),
    }
}

fn take_revision(transaction: &Transaction<'_>, hub: Id) -> Result<i64, Error> {
    // The counter moves only while the pointer names this server, so no
    // write gets as far as a row in a library that is not this server's.
    let rev: Option<i64> = transaction
        .query_row(
            "UPDATE library_meta SET rev = rev + 1
             WHERE id = 1 AND hub_server_id = (SELECT id FROM server WHERE public_id = ?1)
             RETURNING rev",
            [hub.as_bytes()],
            sql_row::scalar,
        )
        .optional()?;
    match rev {
        Some(rev) => Ok(rev),
        None => Err(match read_meta(transaction)? {
            Some(meta) => not_the_hub(&meta, hub),
            None => Error::NoLibrary,
        }),
    }
}

fn flush_history_input(
    write: &Write<'_>,
    on_history_input_change: Option<&HistoryInputHook>,
) -> Result<(), Error> {
    if !write.history_input_changed.get() {
        return Ok(());
    }
    write.connection().execute(
        "UPDATE library_meta SET history_input_revision = ?1 WHERE id = 1",
        [write.rev()],
    )?;
    if let Some(hook) = on_history_input_change {
        hook(write)?;
    }
    Ok(())
}

fn write_in(
    transaction: &Transaction<'_>,
    hub: Id,
    request: &WriteRequest,
    now_ms: i64,
    entropy: &dyn Entropy,
    on_history_input_change: Option<&HistoryInputHook>,
    work: impl FnOnce(&Write<'_>) -> Result<String, Error>,
) -> Result<(Written, bool), Error> {
    if let Some(command) = &request.command
        && let Some(written) = stored_receipt(transaction, command)?
    {
        return Ok((written, false));
    }

    let rev = take_revision(transaction, hub)?;
    let write = Write {
        transaction,
        rev,
        now_ms,
        entropy,
        nothing_shown: Cell::new(false),
        touched: Cell::new(None),
        history_input_changed: Cell::new(false),
    };
    let result_json = work(&write)?;
    flush_history_input(&write, on_history_input_change)?;
    let touched = write.touched();
    let shown = !touched.is_empty();

    let command_id = request.command.map(|command| command.id);
    transaction.execute(
        "INSERT INTO library_revision
           (rev, command_id, method, client_session_pid, client_kind, committed_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        (
            rev,
            command_id.as_ref().map(Id::as_bytes),
            request.method,
            request
                .client
                .as_ref()
                .map(|client| client.session.as_bytes()),
            request.client.map(|client| client.kind.as_str()),
            now_ms,
        ),
    )?;
    if let Some(command) = &request.command {
        transaction.execute(
            "INSERT INTO library_command
               (command_id, request_fingerprint, method, result_json, rev, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (
                command.id.as_bytes(),
                command.fingerprint.0,
                request.method,
                &result_json,
                rev,
                now_ms,
            ),
        )?;
    }
    Ok((
        Written {
            revision: rev,
            result_json,
            replayed: false,
            touched,
        },
        shown,
    ))
}

/// What a library has from the start, beside its pointer and its hub's
/// registry row: a listener, the ranks of the metadata sources, the hub's
/// player as a place listens come from, and the place corrections come
/// from.
fn first_rows(write: &Write<'_>, hub_row: i64) -> Result<(), Error> {
    let (connection, rev) = (write.connection(), write.rev());
    connection.execute(
        "INSERT INTO listener (public_id, name, rev) VALUES (?1, ?2, ?3)",
        (write.new_id()?.as_bytes(), DEFAULT_LISTENER, rev),
    )?;
    for (kind, precedence) in METADATA_SOURCES {
        connection.execute(
            "INSERT INTO metadata_source (kind, precedence, rev) VALUES (?1, ?2, ?3)",
            (kind, precedence, rev),
        )?;
    }
    let hub: [u8; 16] = connection.query_row(
        "SELECT public_id FROM server WHERE id = ?1",
        [hub_row],
        sql_row::scalar,
    )?;
    add_player_endpoint(write, hub_row, Id::from_bytes(hub), OWN_PLAYER)?;
    connection.execute(
        "INSERT INTO history_endpoint (public_id, kind, name, rev)
         VALUES (?1, 'manual', 'corrections', ?2)",
        (write.new_id()?.as_bytes(), rev),
    )?;
    Ok(())
}

/// What `library_meta` says, or `None` if the database holds no library:
/// it is empty, or has the tables and not yet the row.
fn read_meta(connection: &Connection) -> Result<Option<LibraryMeta>, Error> {
    let table: Option<String> = connection
        .query_row(
            "SELECT name FROM sqlite_schema WHERE type = 'table' AND name = 'library_meta'",
            [],
            sql_row::scalar,
        )
        .optional()?;
    if table.is_none() {
        return Ok(None);
    }
    Ok(
        LibraryMetaRow::query_optional(connection, "FROM library_meta WHERE id = 1", [])?.map(
            |row| LibraryMeta {
                library_id: Id::from_bytes(row.library_id),
                hub_epoch: row.hub_epoch,
                revision: row.rev,
                hub: row.hub_pid.map(Id::from_bytes),
            },
        ),
    )
}

fn not_the_hub(meta: &LibraryMeta, server_id: Id) -> Error {
    Error::NotTheHub {
        library_id: meta.library_id,
        hub: meta.hub,
        server_id,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};
    use crate::{Role, ServerStore};

    const T0: i64 = 1_763_000_000_000;

    fn id(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    /// A server, as the library is told of it.
    fn server(byte: u8, name: &str) -> ServerIdentity {
        ServerIdentity {
            server_id: id(byte),
            public_key: [0; 32],
            name: name.to_owned(),
            role: Role::Unassigned,
            library_id: None,
            created_at_ms: T0,
        }
    }

    fn command(byte: u8, params: &str) -> Command {
        Command {
            id: id(byte),
            fingerprint: Fingerprint::of("test.write", params.as_bytes()),
        }
    }

    /// A command from a person's session.
    fn request(method: &'static str, command: Option<Command>) -> WriteRequest {
        WriteRequest {
            method,
            command,
            client: Some(Client {
                session: id(0x5e),
                kind: SubjectKind::Person,
            }),
        }
    }

    fn creation() -> WriteRequest {
        WriteRequest {
            method: "library.create",
            command: Some(Command {
                id: id(0xc0),
                fingerprint: Fingerprint::of("library.create", b"{}"),
            }),
            client: Some(Client {
                session: id(0x5e),
                kind: SubjectKind::Person,
            }),
        }
    }

    /// The result `library.create` is given in these tests.
    fn receipt(meta: &LibraryMeta) -> String {
        format!("created {} at {}", meta.library_id, meta.revision)
    }

    fn in_memory(clock: &Arc<FixedClock>) -> LibraryStore {
        let (store, _) = LibraryStore::create_in_memory(
            &server(0x11, "desk"),
            creation(),
            receipt,
            clock.clone(),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        store
    }

    fn create_on_disk(path: &Path) -> Result<(LibraryStore, Written), Error> {
        LibraryStore::create(
            path,
            &server(0x11, "desk"),
            creation(),
            receipt,
            Arc::new(FixedClock::at(T0)),
            Arc::new(CountingEntropy::default()),
        )
    }

    fn open_on_disk(path: &Path, server_id: Id) -> Result<LibraryStore, Error> {
        LibraryStore::open(
            path,
            server_id,
            Arc::new(FixedClock::at(T0)),
            Arc::new(CountingEntropy::default()),
        )
    }

    /// Every row a query returns, each as its columns' text.
    #[expect(
        clippy::disallowed_methods,
        reason = "test-only generic dynamic SQL row dumper"
    )]
    fn rows(store: &LibraryStore, sql: &'static str) -> Vec<String> {
        store
            .reader
            .call(|connection| {
                let mut statement = connection.prepare(sql)?;
                let columns = statement.column_count();
                let rows = statement.query_map([], |row| {
                    (0..columns)
                        .map(|column| {
                            Ok(match row.get_ref(column)? {
                                rusqlite::types::ValueRef::Null => "-".to_owned(),
                                rusqlite::types::ValueRef::Integer(number) => number.to_string(),
                                rusqlite::types::ValueRef::Real(number) => number.to_string(),
                                rusqlite::types::ValueRef::Text(text) => {
                                    String::from_utf8_lossy(text).into_owned()
                                }
                                rusqlite::types::ValueRef::Blob(bytes) => {
                                    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
                                }
                            })
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .map(|columns| columns.join("|"))
                })?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .unwrap()
    }

    /// What the write path keeps: the counter, the log and the receipts.
    fn bookkeeping(store: &LibraryStore) -> (i64, Vec<String>, Vec<String>) {
        (
            store.meta().unwrap().revision,
            rows(
                store,
                "SELECT rev, method, hex(command_id) FROM library_revision ORDER BY rev",
            ),
            rows(
                store,
                "SELECT rev, method, hex(command_id), result_json FROM library_command ORDER BY id",
            ),
        )
    }

    /// A write that adds one setting, stamped with its revision.
    fn set(key: &'static str) -> impl FnOnce(&Write<'_>) -> Result<String, Error> + Send + 'static {
        move |write| {
            write.connection().execute(
                "INSERT INTO library_setting (key, value_json, rev) VALUES (?1, '1', ?2)",
                (key, write.rev()),
            )?;
            Ok(format!("set {key} at {}", write.rev()))
        }
    }

    fn settings(store: &LibraryStore) -> Vec<String> {
        rows(store, "SELECT key, rev FROM library_setting ORDER BY id")
    }

    #[test]
    fn a_store_can_be_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<LibraryStore>();
    }

    #[test]
    fn creating_a_library_writes_its_pointer_its_hub_and_what_it_starts_with() {
        let (store, written) = LibraryStore::create_in_memory(
            &server(0x11, "desk"),
            creation(),
            receipt,
            Arc::new(FixedClock::at(T0)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        // T0 is 0x019a_7afd_1e00 milliseconds, and the counting source
        // gives the library's ID the bytes 00 to 09.
        let library_id = "019a7afd-1e00-7001-8203-040506070809";
        assert_eq!(store.library_id().to_string(), library_id);
        assert_eq!(store.schema_version(), newest());
        assert_eq!(
            store.meta().unwrap(),
            LibraryMeta {
                library_id: store.library_id(),
                hub: Some(id(0x11)),
                hub_epoch: 1,
                revision: 1,
            }
        );
        assert_eq!(
            written,
            Written {
                revision: 1,
                result_json: format!("created {library_id} at 1"),
                replayed: false,
                touched: InvalidationSet::ALL_VISIBLE,
            }
        );

        assert_eq!(
            rows(
                &store,
                "SELECT hex(public_id), name, created_at_ms FROM server"
            ),
            [format!("{}|desk|{T0}", "11".repeat(16))]
        );
        assert_eq!(rows(&store, "SELECT name FROM listener"), ["owner"]);
        assert_eq!(
            rows(
                &store,
                "SELECT kind, precedence FROM metadata_source ORDER BY precedence DESC"
            ),
            [
                "user|60",
                "musicbrainz|50",
                "beets|40",
                "file_tags|30",
                "device|20",
                "inferred|10"
            ]
        );
        assert_eq!(
            rows(
                &store,
                "SELECT e.kind, e.name, ifnull(s.name, '-')
                 FROM history_endpoint e LEFT JOIN server s ON s.id = e.server_id ORDER BY e.id"
            ),
            ["player|player|desk", "manual|corrections|-"]
        );
    }

    #[test]
    fn creating_is_revision_1_with_its_log_row_and_its_receipt() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        assert_eq!(
            rows(
                &store,
                "SELECT rev, hex(command_id), method, hex(client_session_pid), client_kind,
                        committed_at_ms
                 FROM library_revision"
            ),
            [format!(
                "1|{}|library.create|{}|person|{T0}",
                "C0".repeat(16),
                "5E".repeat(16)
            )]
        );
        let fingerprint: String = Fingerprint::of("library.create", b"{}")
            .0
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(
            rows(
                &store,
                "SELECT hex(command_id), request_fingerprint, method, result_json, rev,
                        created_at_ms
                 FROM library_command"
            ),
            [format!(
                "{}|{fingerprint}|library.create|created {} at 1|1|{T0}",
                "C0".repeat(16),
                store.library_id()
            )]
        );
        // Every row the creation wrote is stamped with its revision.
        for table in [
            "server",
            "library_meta",
            "listener",
            "metadata_source",
            "history_endpoint",
        ] {
            let stamped: i64 = store
                .reader
                .call(|connection| {
                    Ok(connection.query_row(
                        &format!("SELECT count(*) FROM {table} WHERE rev = 1"),
                        [],
                        sql_row::scalar,
                    )?)
                })
                .unwrap();
            let all: i64 = store
                .reader
                .call(|connection| {
                    Ok(connection.query_row(
                        &format!("SELECT count(*) FROM {table}"),
                        [],
                        sql_row::scalar,
                    )?)
                })
                .unwrap();
            assert!(all > 0 && stamped == all, "{table}: {stamped} of {all}");
        }
    }

    #[test]
    fn the_fingerprint_tells_requests_apart_by_method_and_by_params() {
        let fingerprint = Fingerprint::of("library.create", b"{}");
        assert_eq!(fingerprint, Fingerprint::of("library.create", b"{}"));
        assert_ne!(fingerprint, Fingerprint::of("library.create", b"{ }"));
        assert_ne!(fingerprint, Fingerprint::of("library.creat", b"e{}"));
    }

    #[test]
    fn a_write_takes_the_next_revision_stamps_it_and_logs_it_with_its_receipt() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = in_memory(&clock);

        clock.set(T0 + 1_000);
        let written = store
            .write(
                request("test.write", Some(command(0xc1, "a"))),
                set("first"),
            )
            .unwrap();
        assert_eq!(
            written,
            Written {
                revision: 2,
                result_json: "set first at 2".to_owned(),
                replayed: false,
                touched: InvalidationSet::ALL_VISIBLE,
            }
        );
        assert_eq!(settings(&store), ["first|2"]);
        assert_eq!(store.meta().unwrap().revision, 2);
        assert_eq!(
            rows(
                &store,
                "SELECT rev, hex(command_id), method, hex(client_session_pid), client_kind,
                        committed_at_ms
                 FROM library_revision WHERE rev = 2"
            ),
            [format!(
                "2|{}|test.write|{}|person|{}",
                "C1".repeat(16),
                "5E".repeat(16),
                T0 + 1_000
            )]
        );
        assert_eq!(
            rows(
                &store,
                "SELECT hex(command_id), method, result_json, rev, created_at_ms
                 FROM library_command WHERE rev = 2"
            ),
            [format!(
                "{}|test.write|set first at 2|2|{}",
                "C1".repeat(16),
                T0 + 1_000
            )]
        );
    }

    #[test]
    fn a_write_with_no_command_is_logged_and_leaves_no_receipt() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let ingest = WriteRequest {
            method: "history.ingest",
            command: None,
            client: None,
        };
        let written = store.write(ingest, set("heard")).unwrap();
        assert_eq!((written.revision, written.replayed), (2, false));
        assert_eq!(settings(&store), ["heard|2"]);
        assert_eq!(
            rows(
                &store,
                "SELECT rev, command_id, method, client_session_pid, client_kind
                 FROM library_revision WHERE rev = 2"
            ),
            ["2|-|history.ingest|-|-"]
        );
        // The one receipt is the creation's.
        assert_eq!(bookkeeping(&store).2.len(), 1);
    }

    #[test]
    fn a_command_sent_again_gets_its_first_result_and_writes_nothing() {
        let clock = Arc::new(FixedClock::at(T0));
        let store = in_memory(&clock);
        let first = store
            .write(
                request("test.write", Some(command(0xc1, "a"))),
                set("first"),
            )
            .unwrap();
        let before = (bookkeeping(&store), settings(&store));

        clock.set(T0 + 60_000);
        let again = store
            .write(request("test.write", Some(command(0xc1, "a"))), |_| {
                panic!("a command that was carried out is not carried out again")
            })
            .unwrap();
        assert_eq!(
            again,
            Written {
                replayed: true,
                touched: InvalidationSet::NONE,
                ..first
            }
        );
        assert_eq!((bookkeeping(&store), settings(&store)), before);
    }

    #[test]
    fn a_command_id_used_again_with_other_params_is_refused_and_writes_nothing() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        store
            .write(
                request("test.write", Some(command(0xc1, "a"))),
                set("first"),
            )
            .unwrap();
        let before = (bookkeeping(&store), settings(&store));

        let refused = store.write(
            request("test.write", Some(command(0xc1, "b"))),
            set("second"),
        );
        assert!(
            matches!(refused, Err(Error::CommandMismatch { command }) if command == id(0xc1)),
            "{refused:?}"
        );
        assert_eq!((bookkeeping(&store), settings(&store)), before);
    }

    #[test]
    fn a_write_that_fails_leaves_no_revision_no_receipt_and_no_rows() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let before = (bookkeeping(&store), settings(&store));

        // It fails after its rows are in, as a crash before the commit
        // would leave it.
        let failed = store.write(request("test.write", Some(command(0xc1, "a"))), |write| {
            set("half done")(write)?;
            write.connection().execute(
                "INSERT INTO library_setting (key, value_json, rev) VALUES ('half done', '2', ?1)",
                [write.rev()],
            )?;
            Ok("never returned".to_owned())
        });
        assert!(matches!(failed, Err(Error::Sqlite(_))), "{failed:?}");
        assert_eq!((bookkeeping(&store), settings(&store)), before);

        // A rejected command left no receipt, so sending it again is
        // simply carrying it out, and it gets the revision the failure
        // did not use up.
        let written = store
            .write(request("test.write", Some(command(0xc1, "a"))), set("done"))
            .unwrap();
        assert_eq!((written.revision, written.replayed), (2, false));
        assert_eq!(settings(&store), ["done|2"]);
    }

    #[test]
    fn revisions_run_on_without_a_gap() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        for (key, expected) in [("a", 2), ("b", 3), ("c", 4)] {
            let none = WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            };
            assert_eq!(store.write(none, set(key)).unwrap().revision, expected);
        }
        let (revision, log, _) = bookkeeping(&store);
        assert_eq!(revision, 4);
        assert_eq!(
            log,
            [
                format!("1|library.create|{}", "C0".repeat(16)),
                // A write with no command has no ID to show.
                "2|test.write|".to_owned(),
                "3|test.write|".to_owned(),
                "4|test.write|".to_owned(),
            ]
        );
    }

    /// Changes the library behind the store's back, as a release or an
    /// adopt on another machine would.
    fn tamper(store: &LibraryStore, sql: &'static str) {
        store
            .writer
            .call(move |connection| Ok(connection.execute_batch(sql)?))
            .unwrap();
    }

    #[test]
    fn a_write_is_refused_once_the_pointer_no_longer_names_this_server() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let before = (bookkeeping(&store), settings(&store));

        tamper(&store, "UPDATE library_meta SET hub_server_id = NULL");
        let refused = store.write(request("test.write", None), set("after a release"));
        assert!(
            matches!(refused, Err(Error::NotTheHub { hub: None, .. })),
            "{refused:?}"
        );

        tamper(
            &store,
            "INSERT INTO server (public_id, name, created_at_ms, rev)
             VALUES (x'22222222222222222222222222222222', 'attic', 0, 1);
             UPDATE library_meta SET hub_server_id = 2",
        );
        let refused = store.write(request("test.write", None), set("after an adopt"));
        let Err(Error::NotTheHub {
            library_id,
            hub,
            server_id,
        }) = refused
        else {
            panic!("{refused:?}");
        };
        assert_eq!(
            (library_id, hub, server_id),
            (store.library_id(), Some(id(0x22)), id(0x11))
        );
        assert_eq!((bookkeeping(&store), settings(&store)), before);
    }

    #[test]
    fn asking_to_create_a_library_that_exists_replays_its_own_command_and_refuses_another() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let before = bookkeeping(&store);

        let again = store.created_by(creation()).unwrap();
        assert_eq!(
            again,
            Written {
                revision: 1,
                result_json: format!("created {} at 1", store.library_id()),
                replayed: true,
                touched: InvalidationSet::NONE,
            }
        );

        let mut other_params = creation();
        other_params.command = Some(Command {
            id: id(0xc0),
            fingerprint: Fingerprint::of("library.create", br#"{"name":"another"}"#),
        });
        let refused = store.created_by(other_params);
        assert!(
            matches!(refused, Err(Error::CommandMismatch { .. })),
            "{refused:?}"
        );

        let mut another = creation();
        another.command = Some(Command {
            id: id(0xc9),
            fingerprint: Fingerprint::of("library.create", b"{}"),
        });
        let refused = store.created_by(another);
        assert!(matches!(refused, Err(Error::LibraryExists)), "{refused:?}");
        assert_eq!(bookkeeping(&store), before);
    }

    /// The schema version of a library this program makes.
    fn newest() -> i64 {
        crate::migrate::LIBRARY
            .last()
            .map_or(0, |last| last.version)
    }

    fn library_db(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("library.db")
    }

    #[test]
    fn opening_schema_one_reindexes_existing_songs_before_the_first_search() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let mut db = Connection::open(&path).unwrap();
        migrate::run(&mut db, &migrate::LIBRARY[..1], &FixedClock::at(T0)).unwrap();
        db.execute_batch(include_str!("../../ritornel-engine/saved/library/0001.sql"))
            .unwrap();
        drop(db);

        let store = open_on_disk(&path, id(0x11)).unwrap();
        for query in ["title:quael", "artist:solen", "album:blae"] {
            let key: i64 = store
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT rowid FROM search_text WHERE search_text MATCH ?1",
                        [query],
                        sql_row::scalar,
                    )?)
                })
                .unwrap();
            assert_eq!(key, 7 * 8 + 5);
        }
    }

    #[test]
    fn a_library_is_the_same_library_after_a_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let (store, _) = create_on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), crate::migrate::LIBRARY.len());
        let created = store.meta().unwrap();
        store
            .write(request("test.write", None), set("kept"))
            .unwrap();
        store.close().unwrap();
        assert!(!dir.path().join("library.db-wal").exists());

        let store = open_on_disk(&path, id(0x11)).unwrap();
        assert_eq!(store.migrations_applied(), 0);
        assert_eq!(store.schema_version(), newest());
        assert_eq!(store.library_id(), created.library_id);
        assert_eq!(
            store.meta().unwrap(),
            LibraryMeta {
                revision: 2,
                ..created
            }
        );
        // And it is still this server's to write.
        let written = store
            .write(request("test.write", None), set("more"))
            .unwrap();
        assert_eq!(written.revision, 3);
        assert_eq!(settings(&store), ["kept|2", "more|3"]);
    }

    #[test]
    fn creating_where_a_library_is_refuses_and_leaves_it_alone() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let (store, _) = create_on_disk(&path).unwrap();
        let library_id = store.library_id();
        store.close().unwrap();
        let before = std::fs::read(&path).unwrap();

        let refused = create_on_disk(&path);
        assert!(matches!(refused, Err(Error::LibraryExists)), "{refused:?}");
        drop(refused);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(
            open_on_disk(&path, id(0x11)).unwrap().library_id(),
            library_id
        );
    }

    #[test]
    fn a_file_with_the_tables_and_no_library_yet_can_have_one_created_in_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        // As a creation leaves the file if it stops between the migration
        // and the first write.
        {
            let mut connection = Connection::open(&path).unwrap();
            migrate::run(&mut connection, migrate::LIBRARY, &FixedClock::at(T0)).unwrap();
        }
        let refused = open_on_disk(&path, id(0x11));
        assert!(matches!(refused, Err(Error::NoLibrary)), "{refused:?}");
        drop(refused);

        let (store, written) = create_on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), 0);
        assert_eq!(written.revision, 1);
    }

    #[test]
    fn where_there_is_no_library_none_is_opened_and_none_is_made() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let refused = open_on_disk(&path, id(0x11));
        assert!(matches!(refused, Err(Error::NoLibrary)), "{refused:?}");
        assert!(!path.exists());

        // An empty file is no library either.
        std::fs::write(&path, b"").unwrap();
        let refused = open_on_disk(&path, id(0x11));
        assert!(matches!(refused, Err(Error::NoLibrary)), "{refused:?}");
    }

    /// Changes a closed database behind the program's back.
    fn tamper_file(path: &Path, sql: &str) {
        Connection::open(path).unwrap().execute_batch(sql).unwrap();
    }

    #[test]
    fn a_library_whose_pointer_names_another_server_or_none_is_not_opened_for_writing() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let (store, _) = create_on_disk(&path).unwrap();
        let library = store.library_id();
        store.close().unwrap();

        // A server other than the one the pointer names, on a library in
        // rollback-journal mode, which opening it for writing would change.
        tamper_file(&path, "PRAGMA journal_mode = DELETE");
        let before = std::fs::read(&path).unwrap();
        let refused = open_on_disk(&path, id(0x22));
        let Err(Error::NotTheHub {
            library_id,
            hub,
            server_id,
        }) = &refused
        else {
            panic!("{refused:?}");
        };
        assert_eq!(
            (*library_id, *hub, *server_id),
            (library, Some(id(0x11)), id(0x22))
        );
        assert_eq!(
            refused.unwrap_err().to_string(),
            format!(
                "library {library} belongs to server {}, and this server is {}: only the server \
                 its hub pointer names may write it",
                id(0x11),
                id(0x22)
            )
        );
        // Being refused changed nothing in the file.
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // A released library: the pointer is empty.
        tamper_file(
            &path,
            "UPDATE library_meta SET hub_server_id = NULL, hub_epoch = 2",
        );
        let refused = open_on_disk(&path, id(0x11));
        assert!(
            matches!(&refused, Err(Error::NotTheHub { hub: None, .. })),
            "{refused:?}"
        );
        assert_eq!(
            refused.unwrap_err().to_string(),
            format!(
                "library {library} has been released: no server may write it until one adopts it"
            )
        );
    }

    #[test]
    fn a_library_is_not_migrated_for_a_server_that_may_not_write_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        create_on_disk(&path).unwrap().0.close().unwrap();
        // As a library at an older schema would be: the ledger is behind
        // what this program ships.
        tamper_file(&path, "DELETE FROM schema_migration");
        let refused = open_on_disk(&path, id(0x22));
        assert!(
            matches!(refused, Err(Error::NotTheHub { .. })),
            "{refused:?}"
        );
        drop(refused);
        let ledger: i64 = Connection::open(&path)
            .unwrap()
            .query_row("SELECT count(*) FROM schema_migration", [], sql_row::scalar)
            .unwrap();
        assert_eq!(ledger, 0);
    }

    #[test]
    fn a_library_from_a_newer_program_is_not_opened() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        create_on_disk(&path).unwrap().0.close().unwrap();
        let future = newest() + 1;
        tamper_file(
            &path,
            &format!(
                "INSERT INTO schema_migration VALUES ({future}, '{future:04}_from_the_future', x'00', 0)"
            ),
        );
        tamper_file(&path, "PRAGMA journal_mode = DELETE");
        let before = std::fs::read(&path).unwrap();
        let refused = open_on_disk(&path, id(0x11));
        assert!(
            matches!(refused, Err(Error::NewerSchema { found, known }) if (found, known) == (future, newest())),
            "{refused:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        for extension in ["db-wal", "db-shm"] {
            assert!(!path.with_extension(extension).try_exists().unwrap());
        }
    }

    #[test]
    fn the_library_a_real_server_creates_names_that_server() {
        let clock = Arc::new(FixedClock::at(T0));
        let entropy = Arc::new(CountingEntropy::default());
        let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = servers.ensure_identity("desk").unwrap();
        let (library, _) =
            LibraryStore::create_in_memory(&identity, creation(), receipt, clock, entropy).unwrap();
        assert_eq!(library.meta().unwrap().hub, Some(identity.server_id));

        let claimed = servers
            .claim_library(library.library_id())
            .unwrap()
            .unwrap();
        assert_eq!(
            (claimed.role, claimed.library_id),
            (Role::Hub, Some(library.library_id()))
        );
    }

    mod write_commit {
        use super::*;

        #[test]
        fn touched_domains_propagate_to_written_and_commit_hook() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            let observed: Arc<Mutex<Vec<Committed>>> = Arc::default();
            let sink = Arc::clone(&observed);
            store.on_commit(Arc::new(move |committed| {
                sink.lock().unwrap().push(committed);
            }));

            let req = request("test.touch", Some(command(0xd1, "x")));
            let written = store
                .write(req, |write| {
                    write.touch(InvalidationSet::METADATA | InvalidationSet::RATINGS);
                    set("touched")(write)
                })
                .unwrap();
            assert_eq!(
                written.touched,
                InvalidationSet::METADATA | InvalidationSet::RATINGS
            );
            assert_eq!(
                observed.lock().unwrap().as_slice(),
                [Committed {
                    revision: 2,
                    method: "test.touch",
                    shown: true,
                    touched: InvalidationSet::METADATA | InvalidationSet::RATINGS,
                }]
            );

            // Replaying the same command writes nothing and reports empty invalidations.
            let replay = store.write(req, |_| unreachable!()).unwrap();
            assert!(replay.replayed);
            assert_eq!(replay.touched, InvalidationSet::NONE);
            assert_eq!(observed.lock().unwrap().len(), 1);

            // An untagged write defaults safely to ALL_VISIBLE.
            let untagged = store
                .write(request("test.untagged", None), set("default"))
                .unwrap();
            assert_eq!(untagged.touched, InvalidationSet::ALL_VISIBLE);

            // A write marked nothing-shown reports NONE and shown = false.
            let silent = store
                .write(request("test.silent", None), |write| {
                    write.changes_nothing_shown();
                    set("quiet")(write)
                })
                .unwrap();
            assert_eq!(silent.touched, InvalidationSet::NONE);
            assert_eq!(
                observed.lock().unwrap().last(),
                Some(&Committed {
                    revision: 4,
                    method: "test.silent",
                    shown: false,
                    touched: InvalidationSet::NONE,
                })
            );
        }

        #[test]
        fn hook_panic_returns_committed_write_without_command() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            store.on_commit(Arc::new(|_| panic!("simulated commit hook panic")));

            let written = store
                .write(request("test.no_cmd", None), |write| {
                    write.touch(InvalidationSet::STATS);
                    set("durable")(write)
                })
                .unwrap();
            assert_eq!(written.revision, 2);
            assert!(!written.replayed);
            assert_eq!(written.touched, InvalidationSet::STATS);
            assert_eq!(settings(&store), ["durable|2"]);
            assert_eq!(store.meta().unwrap().revision, 2);
        }

        #[test]
        fn hook_panic_returns_committed_write_with_command_replay() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            store.on_commit(Arc::new(|_| panic!("simulated commit hook panic")));

            let req = request("test.with_cmd", Some(command(0xd4, "cmd")));
            let written = store.write(req, set("durable-cmd")).unwrap();
            assert_eq!(written.revision, 2);
            assert!(!written.replayed);
            assert_eq!(settings(&store), ["durable-cmd|2"]);

            // Retrying the same command replays its receipt without re-running work.
            let replay = store.write(req, |_| unreachable!()).unwrap();
            assert!(replay.replayed);
            assert_eq!(replay.revision, 2);
            assert_eq!(replay.result_json, written.result_json);
            assert_eq!(replay.touched, InvalidationSet::NONE);
        }

        #[test]
        fn panic_rolls_back_without_notifying_commit_hook() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            let observed: Arc<Mutex<Vec<Committed>>> = Arc::default();
            let sink = Arc::clone(&observed);
            store.on_commit(Arc::new(move |committed| {
                sink.lock().unwrap().push(committed);
            }));
            let before = (bookkeeping(&store), settings(&store));

            let panicked = store.write(request("test.panic", Some(command(0xd2, "p"))), |write| {
                write.touch(InvalidationSet::MEMBERSHIP);
                set("aborted")(write)?;
                panic!("simulated library write panic");
            });
            assert!(matches!(panicked, Err(Error::WriterPanicked)));
            assert_eq!((bookkeeping(&store), settings(&store)), before);
            assert!(observed.lock().unwrap().is_empty());

            // Subsequent writes proceed at the unused revision 2.
            let next = store
                .write(
                    request("test.after", Some(command(0xd3, "ok"))),
                    set("kept"),
                )
                .unwrap();
            assert_eq!(next.revision, 2);
            assert_eq!(settings(&store), ["kept|2"]);
            assert_eq!(observed.lock().unwrap().len(), 1);
        }

        #[test]
        fn history_input_revision_advances_and_runs_hook_only_when_marked() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            let hook_revs: Arc<Mutex<Vec<i64>>> = Arc::default();
            let sink = Arc::clone(&hook_revs);
            store.on_history_input_change(Arc::new(move |write| {
                let stored: i64 = write.connection().query_row(
                    "SELECT history_input_revision FROM library_meta WHERE id = 1",
                    [],
                    sql_row::scalar,
                )?;
                assert_eq!(stored, write.rev());
                write.touch(InvalidationSet::STATS);
                sink.lock().unwrap().push(write.rev());
                Ok(())
            }));

            let history_rev = || -> i64 {
                store
                    .read(|c| {
                        Ok(c.query_row(
                            "SELECT history_input_revision FROM library_meta WHERE id = 1",
                            [],
                            sql_row::scalar,
                        )?)
                    })
                    .unwrap()
            };
            assert_eq!(history_rev(), 0);

            // An unrelated write does not advance `history_input_revision` or invoke the hook.
            let plain = store
                .write(request("test.plain", None), |write| {
                    write.touch(InvalidationSet::RATINGS);
                    set("plain")(write)
                })
                .unwrap();
            assert_eq!(plain.revision, 2);
            assert_eq!(plain.touched, InvalidationSet::RATINGS);
            assert_eq!(history_rev(), 0);
            assert!(hook_revs.lock().unwrap().is_empty());

            // A rehearsed write rolls back and does not advance persisted `history_input_revision`.
            let rehearsed = store
                .rehearse(|write| {
                    write.advance_history_input_revision();
                    Ok(write.rev())
                })
                .unwrap();
            assert_eq!(rehearsed, 3);
            assert_eq!(history_rev(), 0);
            assert!(hook_revs.lock().unwrap().is_empty());

            // A write that marks history inputs advances `history_input_revision`, runs the
            // hook inside the transaction, and merges any domains the hook touches.
            let changed = store
                .write(request("test.catalog", None), |write| {
                    write.touch(InvalidationSet::METADATA);
                    write.advance_history_input_revision();
                    set("catalog")(write)
                })
                .unwrap();
            assert_eq!(changed.revision, 3);
            assert_eq!(
                changed.touched,
                InvalidationSet::METADATA | InvalidationSet::STATS
            );
            assert_eq!(history_rev(), 3);
            assert_eq!(*hook_revs.lock().unwrap(), vec![3]);

            // If the hook fails, the whole write rolls back cleanly.
            store.on_history_input_change(Arc::new(|_| Err(Error::Invalid("hook failed"))));
            let failed = store.write(request("test.fail", None), |write| {
                write.advance_history_input_revision();
                set("rolled_back")(write)
            });
            assert!(matches!(failed, Err(Error::Invalid("hook failed"))));
            assert_eq!(store.meta().unwrap().revision, 3);
            assert_eq!(history_rev(), 3);
        }
    }
}
