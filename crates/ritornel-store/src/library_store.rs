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
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::invalidation::InvalidationSet;
use crate::migrate::{self, Migrated};
use crate::ops::{LibraryTableRole, library_table};
use crate::sql_row;
use crate::sql_row::SelectSpec;
use crate::sqlite::{self, Location, Reader, Writer};
use crate::{Clock, Entropy, Error, Id, ServerIdentity, new_id};

/// Current derived catalog/history schema version expected by this build.
pub const DERIVED_SCHEMA_VERSION: i64 = 1;

/// Current canonical normalizer version expected by this build.
pub const NORMALIZER_VERSION: i64 = 3;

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
        "INSERT INTO history_endpoint (public_uuid, kind, server_id, name, rev, player_uuid)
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

    /// Reconstructs a fingerprint from its 32 SHA-256 bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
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
    /// The kind as `session.subject_kind`, `library_revision.actor_kind` and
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

/// When a committed [`LibraryStore::write`] invalidates the History search index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchImpact {
    /// Always: the fail-safe default for a write that says nothing.
    Always,
    /// Only when the write calls [`Write::invalidate_search`] or changes an
    /// input of history derivation.
    WhenMarked,
}

/// A request with the catalog inputs and visible domains its transaction can change.
#[derive(Debug, Clone, Copy)]
pub struct ScopedWriteRequest {
    origin: WriteRequest,
    scope: WriteScope,
    touched: InvalidationSet,
    search_impact: SearchImpact,
}

impl ScopedWriteRequest {
    /// Declares that this write invalidates the History search index only when
    /// its transaction calls [`Write::invalidate_search`] (for example when an
    /// import derives a counted play) or changes an input of history
    /// derivation. A write that can change what `history.search` returns and
    /// marks neither leaves a stale index.
    pub const fn search_when_marked(mut self) -> Self {
        self.search_impact = SearchImpact::WhenMarked;
        self
    }
}

impl WriteRequest {
    /// Declares the resolver inputs and initial visible changes for a library write.
    /// A transaction can add domains with [`Write::touch`] as it discovers changes.
    /// The write invalidates the History search index unless it also calls
    /// [`ScopedWriteRequest::search_when_marked`].
    pub fn scoped(self, scope: WriteScope, touched: InvalidationSet) -> ScopedWriteRequest {
        ScopedWriteRequest {
            origin: self,
            scope,
            touched,
            search_impact: SearchImpact::Always,
        }
    }

    /// Who a row this write makes is attributed to, as its `actor_kind` and
    /// `actor_session_uuid` hold it: the client's kind and session, or a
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
    /// The library's `catalog_revision` after this write committed.
    ///
    /// For legacy receipts created before migration `0016` split
    /// `catalog_revision` from `rev`, migration backfills this field with the
    /// receipt's `rev` as a conservative upper-bound fence.
    pub catalog_revision: i64,
    /// The result, as the JSON the write returned.
    pub result_json: String,
    /// Whether this is the stored result of a command that had already
    /// been carried out. Nothing was written this time.
    pub replayed: bool,
    /// Library domains touched by this write, empty on replay.
    pub touched: InvalidationSet,
}

/// A write that has been committed: what a [`CommitHook`] is told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Committed {
    /// The library revision it was committed at.
    pub revision: i64,
    /// The library's `catalog_revision` after this write committed.
    ///
    /// For legacy receipts created before migration `0016` split
    /// `catalog_revision` from `rev`, migration backfills this field with the
    /// receipt's `rev` as a conservative upper-bound fence.
    pub catalog_revision: i64,
    /// The library's `projected_catalog_revision` after this write committed.
    pub projected_catalog_revision: i64,
    /// The contract call or the internal writer it was, as its
    /// [`WriteRequest`] names it.
    pub method: &'static str,
    /// Library domains touched by the committed write.
    pub touched: InvalidationSet,
    /// Whether this commit invalidated the in-memory History search index.
    pub search_invalidated: bool,
}

/// Told of every write after it commits, on the writer thread and in the
/// order of the commits. It is how the server tells clients that the
/// library changed (docs/internals/server.md, "Commands, receipts, and
/// revisions": events are hints sent after commit). It must be quick: the next
/// write waits for it.
pub type CommitHook = Arc<dyn Fn(Committed) + Send + Sync>;

/// Runs inside the write transaction whenever a write marks history inputs as
/// changed, right after `library_meta.history_input_revision` advances: with
/// what a catalog projection changed, or `None` when anything may have.
pub type HistoryInputHook =
    Arc<dyn Fn(&Write<'_>, Option<&HistoryInputs>) -> Result<(), Error> + Send + Sync>;

/// Runs inside the transaction of every catalog projection, once what it changed is
/// written: for what goes by the files and the art that a release has now.
pub type ProjectedHook = Arc<dyn Fn(&Write<'_>) -> Result<(), Error> + Send + Sync>;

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
    /// Derived schema version recorded in `library_meta`.
    pub derived_schema_version: i64,
    /// Normalizer version recorded in `library_meta`.
    pub normalizer_version: i64,
}

/// An entity row allocated in `entity` before a catalog projection runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocatedEntity {
    /// The allocated `entity.id`.
    pub id: i64,
    /// The allocated `entity.public_uuid`.
    pub public_id: Id,
}

/// One durable binding transition committed by the store after catalog
/// projection SQL finishes.
#[derive(Debug, Clone, PartialEq)]
pub struct BindingRecord {
    /// `source_item.id` being bound.
    pub source_item_id: i64,
    /// Bound `recording.id`.
    pub recording_id: i64,
    /// Effective canonical `recording.id` (after following `entity_successor`).
    pub effective_recording_id: i64,
    /// Bound `track.id`, if any.
    pub appearance_id: Option<i64>,
    /// Bound `release.id`, if any.
    pub release_id: Option<i64>,
    /// Bound `release_group.id`, if any.
    pub release_group_id: Option<i64>,
    /// `placement.method`.
    pub method: &'static str,
    /// Whether the placement needs owner review.
    pub needs_review: bool,
    /// Whether this binding crossed albums via the near-equal-duration exception.
    pub across_albums: bool,
}

/// Store-applied durable side effects of one catalog projection commit.
///
/// The catalog projector never writes durable tables directly: its SQL runs
/// under a `SQLITE_DENY` authorizer blocking all durable tables, and it returns
/// this typed delta for [`LibraryStore::commit_catalog_projection`] to apply
/// atomically in the same transaction once the authorizer is removed.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CatalogDurableDelta {
    /// Stale `artist_key` name rows `(artist_id, key_value)` to delete.
    pub stale_artist_key_deletes: Vec<(i64, String)>,
    /// New `artist_key` rows `(key_kind, key_value, artist_id, normalizer_version)`.
    pub artist_key_inserts: Vec<(&'static str, String, i64, Option<i64>)>,
    /// Changed item bindings (`placement`, `source_item`).
    pub bindings: Vec<BindingRecord>,
    /// `(release_id, release_group_id)` bulk updates for `placement` when a release moves groups.
    pub release_group_updates: Vec<(i64, i64)>,
    /// Realign all `source_item.current_recording_id` rows when successors changed.
    pub align_source_items: bool,
    /// `(entity_kind, entity_id, source_item_id)` rows to insert into `entity_origin_memory`.
    pub origin_memory_inserts: Vec<(&'static str, i64, i64)>,
    /// `(entity_kind, entity_id)` rows to clear from `entity_emptied_memory`.
    pub emptied_memory_deletes: Vec<(&'static str, i64)>,
    /// `(entity_kind, entity_id, source_item_id)` rows to insert into `entity_emptied_memory`.
    pub emptied_memory_inserts: Vec<(&'static str, i64, i64)>,
    /// Updated `identity.versions` setting JSON, if it changed.
    pub versions_json: Option<String>,
    /// Updated `normalizer_version` in `library_meta`, if it changed.
    pub normalizer_version: Option<i64>,
    /// Library invalidation domains touched by this projection.
    pub touched: InvalidationSet,
    /// What changed of the catalog that history derivation reads.
    pub history: HistoryInputs,
    /// Optional serialized result JSON (recorded when `request.command` is `Some`).
    pub result_json: String,
}

/// Reads `(library_revision, catalog_revision)` for stateless list and search
/// snapshots from `library_meta`.
pub fn list_catalog_revisions(connection: &Connection) -> Result<(u64, u64), Error> {
    let (rev, catalog_rev): (i64, i64) = connection.query_row(
        "SELECT rev, projected_catalog_revision FROM library_meta WHERE id = 1",
        [],
        |r| {
            let mut cur = crate::sql_row::RowCursor::new(r, 2)?;
            Ok((cur.next_col()?, cur.next_col()?))
        },
    )?;
    Ok((
        u64::try_from(rev).unwrap_or(0),
        u64::try_from(catalog_rev).unwrap_or(0),
    ))
}

/// What a catalog projection changed that history derivation reads: plays'
/// bindings, what bound plays are linked to, and which of the library's
/// artists and records a play's names are. Empty when nothing it reads
/// changed, such as on a song's new title.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct HistoryInputs {
    /// The display was rebuilt or entities were merged: everything moves.
    pub everything: bool,
    /// `source_item.id`s whose placement moved: what the store adds from
    /// [`CatalogDurableDelta::bindings`].
    pub source_items: Vec<i64>,
    /// Recordings and appearances whose credit changed, and releases whose
    /// title, credit, release group or reach by a file changed.
    pub entities: Vec<i64>,
    /// `artist_credit.id`s those releases held before.
    pub credits: Vec<i64>,
    /// Artists' display names before and after a rename.
    pub names: Vec<String>,
}

impl HistoryInputs {
    /// Whether nothing history reads changed.
    pub fn is_empty(&self) -> bool {
        !self.everything
            && self.source_items.is_empty()
            && self.entities.is_empty()
            && self.credits.is_empty()
            && self.names.is_empty()
    }
}

/// What [`LibraryStore::commit_catalog_projection`] passes into the
/// authorizer-guarded catalog projection closure.
#[derive(Debug)]
pub struct CatalogProjection<'a> {
    connection: &'a Connection,
    rev: i64,
}

impl CatalogProjection<'_> {
    /// Executes one SQL statement guarded by the projection write authorizer.
    pub fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.connection.execute(sql, params)
    }

    /// Prepares a cached statement guarded by the projection write authorizer.
    pub fn prepare_cached(&self, sql: &str) -> rusqlite::Result<rusqlite::CachedStatement<'_>> {
        self.connection.prepare_cached(sql)
    }

    /// Returns the rowid of the most recent `INSERT` on the guarded connection.
    pub fn last_insert_rowid(&self) -> i64 {
        self.connection.last_insert_rowid()
    }

    /// The library revision stamped on projected rows.
    pub fn rev(&self) -> i64 {
        self.rev
    }
}

/// What [`LibraryStore::commit_history_projection`] passes into the
/// authorizer-guarded history projection closure.
#[derive(Debug)]
pub struct HistoryProjection<'a> {
    connection: &'a Connection,
    rev: i64,
    now_ms: i64,
    touched: Cell<InvalidationSet>,
}

impl HistoryProjection<'_> {
    /// The guarded writer connection (blocking writes to all durable tables
    /// and non-`plays` catalog tables).
    pub fn connection(&self) -> &Connection {
        self.connection
    }

    /// The library revision stamped on projected rows.
    pub fn rev(&self) -> i64 {
        self.rev
    }

    /// The hub wall-clock timestamp for this write transaction.
    pub fn now_ms(&self) -> i64 {
        self.now_ms
    }

    /// Marks `domains` as touched, beside those the commit declared.
    pub fn touch(&self, domains: InvalidationSet) {
        self.touched.set(self.touched.get() | domains);
    }
}

/// The outcome of [`LibraryStore::commit_catalog_projection`].
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogProjectionCommit<T> {
    /// The library revision committed (or replayed).
    pub written: Written,
    /// The `library_meta.projected_catalog_revision` watermark after commit.
    pub projected_catalog_revision: i64,
    /// The value returned by the projection closure (`None` on command replay).
    pub output: Option<T>,
    /// The durable delta applied by the store (`None` on command replay).
    pub delta: Option<CatalogDurableDelta>,
}

/// Catalog inputs the resident resolver must reread after a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteScope {
    /// Any resolver input or projection may change.
    Arbitrary,
    /// Only curation decisions may change.
    CurationOnly,
    /// Only file items and their revisions may change.
    ItemsOnly,
    /// No resolver input or projection changes.
    NonCatalog,
}

#[derive(Debug, Default)]
struct WriteRevs {
    arbitrary: AtomicI64,
    items: AtomicI64,
    curation: AtomicI64,
    pending_portrait_rev: AtomicU64,
}

impl WriteRevs {
    fn record(&self, scope: WriteScope, rev: i64) {
        match scope {
            WriteScope::Arbitrary => {
                self.arbitrary.fetch_max(rev, Ordering::Release);
                self.items.fetch_max(rev, Ordering::Release);
                self.curation.fetch_max(rev, Ordering::Release);
            }
            WriteScope::ItemsOnly => {
                self.items.fetch_max(rev, Ordering::Release);
            }
            WriteScope::CurationOnly => {
                self.curation.fetch_max(rev, Ordering::Release);
            }
            WriteScope::NonCatalog => {}
        }
    }
}

/// One library write in progress: the transaction, and the revision to
/// stamp on every row it inserts or changes.
pub struct Write<'a> {
    connection: &'a Connection,
    rev: i64,
    now_ms: i64,
    entropy: &'a dyn Entropy,
    touched: Cell<InvalidationSet>,
    /// Set when durable catalog inputs changed (`library_meta.catalog_revision`).
    catalog_changed: Cell<bool>,
    /// Set when projected catalog tables changed (`library_meta.projected_catalog_revision`).
    projected_catalog_changed: Cell<bool>,
    /// Set when catalog or identity inputs to history derivation changed.
    history_input_changed: Cell<bool>,
    /// Set when the write changed an input read by `history.search`.
    search_dirty: Cell<bool>,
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
        self.connection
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

    /// Marks `domains` as touched by this write.
    pub fn touch(&self, domains: InvalidationSet) {
        self.touched.set(self.touched.get() | domains);
    }

    /// The resolved domains touched by this write.
    pub fn touched(&self) -> InvalidationSet {
        self.touched.get()
    }

    /// Marks that this write changed an input read by `history.search`,
    /// invalidating the in-memory search index on commit.
    pub fn invalidate_search(&self) {
        self.search_dirty.set(true);
    }

    /// Marks that this write changed durable inputs to catalog projection
    /// (scanned source files or curation decisions): advances
    /// `library_meta.catalog_revision` to `rev`.
    pub fn advance_catalog_revision(&self) {
        self.catalog_changed.set(true);
    }

    /// Marks that this write changed durable inputs to catalog projection
    /// (scanned source files or curation decisions) *and* updated projected
    /// catalog tables directly (e.g. artist portraits or test fixtures).
    ///
    /// Advances `catalog_revision` to `rev`, and advances
    /// `projected_catalog_revision` to `rev` only when projection was already
    /// caught up (`projected_catalog_revision == old_catalog_revision`), so a
    /// pending catalog projection lag is never masked.
    pub fn advance_catalog_and_projection(&self) {
        self.catalog_changed.set(true);
        self.projected_catalog_changed.set(true);
    }

    /// The stored result of `command` if it was carried out before, read
    /// inside this write's transaction.
    pub fn stored_receipt(&self, command: &Command) -> Result<Option<Written>, Error> {
        stored_receipt(self.connection, command)
    }
}

/// Leave to rebuild derived history, from
/// [`LibraryStore::rebuilding_history`], given up when it drops, a panic
/// included.
#[derive(Debug)]
pub struct HistoryRebuildGuard<'a>(&'a AtomicBool);

impl Drop for HistoryRebuildGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

sql_row! {
    struct StoredReceiptRow {
        request_fingerprint: Option<Vec<u8>>,
        result_json: Option<String>,
        rev: i64,
        catalog_revision: i64,
    }
}

sql_row! {
    struct LibraryMetaRow {
        library_uuid: [u8; 16],
        hub_epoch: i64,
        rev: i64,
        derived_schema_version: i64,
        normalizer_version: i64,
        hub_pid: Option<[u8; 16]> =
            "(SELECT public_uuid FROM server WHERE server.id = library_meta.hub_server_id)",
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
    on_catalog_projected: HookSlot<ProjectedHook>,
    /// Tracks narrow vs arbitrary write revisions for incremental resolver sync.
    write_revs: Arc<WriteRevs>,
    /// Set while this process rebuilds derived history.
    history_rebuild: AtomicBool,
    /// Lazy in-memory History search index cache, invalidated only by commits
    /// that can change `history.search` and pinned to `(listener_id, stamp)`.
    search_cache: Arc<SearchCacheSlot>,
}

/// Revision metadata read from `library_meta` inside a read snapshot to
/// validate or invalidate a cached History search index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchSnapshotMeta {
    /// `library_meta.library_uuid`
    pub library_uuid: [u8; 16],
    /// `library_meta.hub_epoch`
    pub hub_epoch: i64,
    /// `library_meta.rev`
    pub rev: i64,
    /// `library_meta.history_input_revision`
    pub history_input_revision: i64,
    /// `library_meta.projected_catalog_revision`
    pub projected_catalog_revision: i64,
}

/// Committed database state stamp pinning a cached in-memory History search
/// index to one consistent SQLite snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchIndexStamp {
    /// Snapshot accounted for by this `LibraryStore`'s narrow invalidation
    /// tracker: stays constant across non-search writes (`history.deliver`,
    /// ratings, portraits, curation, uncounted skips) and moves on every
    /// search-invalidating commit.
    Tracked {
        /// `library_meta.library_uuid`
        library_uuid: [u8; 16],
        /// `library_meta.hub_epoch`
        hub_epoch: i64,
        /// Monotonic search-invalidation epoch for this store instance.
        search_epoch: u64,
        /// Highest `library_meta.rev` that invalidated search.
        search_dirty_rev: i64,
    },
    /// Snapshot from a standalone cache, backup restore, replica apply,
    /// external SQLite writer, or concurrent WAL snapshot behind
    /// `search_dirty_rev`.
    External {
        /// `library_meta.library_uuid`
        library_uuid: [u8; 16],
        /// `library_meta.hub_epoch`
        hub_epoch: i64,
        /// `library_meta.rev`
        rev: i64,
        /// `library_meta.history_input_revision`
        history_input_revision: i64,
        /// `library_meta.projected_catalog_revision`
        projected_catalog_revision: i64,
    },
}

#[derive(Debug, Default)]
struct SearchStampTracker {
    attached: bool,
    last_known_rev: i64,
    last_known_history_input_rev: i64,
    last_known_projected_catalog_rev: i64,
    search_dirty_rev: i64,
    search_epoch: u64,
}

type SearchCacheEntry = (SearchIndexStamp, Arc<dyn std::any::Any + Send + Sync>);

/// Single-flight build serialization gate that is never held across user build
/// closures, so a panicking build unwinds its guard and releases waiters without
/// ever poisoning the underlying mutex.
#[derive(Default)]
struct BuildGate {
    busy: Mutex<bool>,
    ready: Condvar,
}

/// The turn to build a search index, which one caller holds at a time: from
/// [`SearchCacheSlot::build_turn`], given up when it drops, a panic included.
pub struct SearchBuildTurn<'a>(&'a BuildGate);

impl fmt::Debug for SearchBuildTurn<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SearchBuildTurn")
    }
}

impl BuildGate {
    fn acquire(&self) -> Result<SearchBuildTurn<'_>, Error> {
        let mut busy = self
            .busy
            .lock()
            .map_err(|_| Error::Corrupt("search build gate lock poisoned"))?;
        while *busy {
            busy = self
                .ready
                .wait(busy)
                .map_err(|_| Error::Corrupt("search build gate lock poisoned"))?;
        }
        *busy = true;
        Ok(SearchBuildTurn(self))
    }
}

impl Drop for SearchBuildTurn<'_> {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.0.busy.lock() {
            *busy = false;
            self.0.ready.notify_one();
        }
    }
}

/// Shared slot holding a lazily built, per-listener in-memory search index
/// with single-flight construction across concurrent readers and narrow
/// invalidation tracking.
#[derive(Default)]
pub struct SearchCacheSlot {
    entries: RwLock<HashMap<i64, SearchCacheEntry>>,
    build_gate: BuildGate,
    tracker: Mutex<SearchStampTracker>,
    used_listeners: Mutex<BTreeMap<i64, Instant>>,
    #[cfg(any(test, feature = "test-helpers"))]
    builds: AtomicU64,
}

impl fmt::Debug for SearchCacheSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SearchCacheSlot")
    }
}

impl SearchCacheSlot {
    fn attached(rev: i64, history_input_rev: i64, projected_catalog_rev: i64) -> Self {
        Self {
            tracker: Mutex::new(SearchStampTracker {
                attached: true,
                last_known_rev: rev,
                last_known_history_input_rev: history_input_rev,
                last_known_projected_catalog_rev: projected_catalog_rev,
                search_dirty_rev: rev,
                search_epoch: 0,
            }),
            ..Self::default()
        }
    }

    /// How many indexes were built, for the tests of what invalidates one.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn build_count(&self) -> u64 {
        self.builds.load(Ordering::Relaxed)
    }

    fn record_before_commit(
        &self,
        rev: i64,
        history_input_rev: i64,
        projected_catalog_rev: i64,
        invalidates_search: bool,
    ) -> bool {
        let Ok(mut tracker) = self.tracker.lock() else {
            return true;
        };
        let external_gap = tracker.attached
            && (rev > tracker.last_known_rev + 1
                || (history_input_rev > tracker.last_known_history_input_rev
                    && history_input_rev != rev)
                || (projected_catalog_rev > tracker.last_known_projected_catalog_rev
                    && projected_catalog_rev != rev));
        tracker.last_known_rev = tracker.last_known_rev.max(rev);
        tracker.last_known_history_input_rev =
            tracker.last_known_history_input_rev.max(history_input_rev);
        tracker.last_known_projected_catalog_rev = tracker
            .last_known_projected_catalog_rev
            .max(projected_catalog_rev);
        let invalidated = invalidates_search || external_gap;
        if invalidated {
            tracker.search_dirty_rev = tracker.search_dirty_rev.max(rev);
            tracker.search_epoch = tracker.search_epoch.wrapping_add(1);
        }
        invalidated
    }

    /// Takes back what [`Self::record_before_commit`] said of `rev`, which did
    /// not commit. Nothing later is trusted any less: if the commit did reach
    /// the disk after all, or another writer takes `rev`, the snapshot or the
    /// next write is past `last_known_rev`, as after any external write.
    fn on_commit_failed(&self, rev: i64) {
        if let Ok(mut tracker) = self.tracker.lock() {
            tracker.last_known_rev = tracker.last_known_rev.min(rev - 1);
            tracker.search_dirty_rev = tracker.search_dirty_rev.min(rev - 1);
        }
    }

    fn evict_stale(&self) {
        let Ok(mut guard) = self.entries.write() else {
            return;
        };
        guard.retain(|_, (stamp, _)| !self.is_superseded(*stamp));
    }

    fn is_superseded(&self, stamp: SearchIndexStamp) -> bool {
        let Ok(tracker) = self.tracker.lock() else {
            return true;
        };
        if !tracker.attached {
            return false;
        }
        match stamp {
            SearchIndexStamp::Tracked { search_epoch, .. } => search_epoch < tracker.search_epoch,
            SearchIndexStamp::External { rev, .. } => rev < tracker.search_dirty_rev,
        }
    }

    /// Computes the cache stamp and whether this snapshot's build may be stored
    /// in the shared cache (`false` when a concurrent reader pinned a WAL
    /// snapshot behind a newer search-invalidating commit).
    pub fn stamp_for_snapshot(&self, meta: SearchSnapshotMeta) -> (SearchIndexStamp, bool) {
        let Ok(tracker) = self.tracker.lock() else {
            return (
                SearchIndexStamp::External {
                    library_uuid: meta.library_uuid,
                    hub_epoch: meta.hub_epoch,
                    rev: meta.rev,
                    history_input_revision: meta.history_input_revision,
                    projected_catalog_revision: meta.projected_catalog_revision,
                },
                false,
            );
        };
        if tracker.attached
            && meta.rev >= tracker.search_dirty_rev
            && meta.rev <= tracker.last_known_rev
            && meta.history_input_revision <= tracker.last_known_history_input_rev
            && meta.projected_catalog_revision <= tracker.last_known_projected_catalog_rev
        {
            return (
                SearchIndexStamp::Tracked {
                    library_uuid: meta.library_uuid,
                    hub_epoch: meta.hub_epoch,
                    search_epoch: tracker.search_epoch,
                    search_dirty_rev: tracker.search_dirty_rev,
                },
                true,
            );
        }
        let cacheable = !tracker.attached || meta.rev >= tracker.search_dirty_rev;
        (
            SearchIndexStamp::External {
                library_uuid: meta.library_uuid,
                hub_epoch: meta.hub_epoch,
                rev: meta.rev,
                history_input_revision: meta.history_input_revision,
                projected_catalog_revision: meta.projected_catalog_revision,
            },
            cacheable,
        )
    }

    /// Records that `listener` ran `history.search` at `at`, restarting or
    /// extending its keep-warm window.
    pub fn mark_used(&self, listener: i64, at: Instant) {
        if let Ok(mut used) = self.used_listeners.lock() {
            used.insert(listener, at);
        }
    }

    /// Returns listeners whose last `history.search` call lies strictly within
    /// `max_idle` of `now`, pruning listeners whose keep-warm window has lapsed.
    pub fn active_listeners(&self, now: Instant, max_idle: Duration) -> Vec<i64> {
        let Ok(mut used) = self.used_listeners.lock() else {
            return Vec::new();
        };
        used.retain(|_, last| now.saturating_duration_since(*last) < max_idle);
        used.keys().copied().collect()
    }

    /// Waits for the build under way, if any, and takes the turn to build.
    ///
    /// Never call this while holding a pooled read connection: a few waiting
    /// searches would then stop every other read of the library.
    pub fn build_turn(&self) -> Result<SearchBuildTurn<'_>, Error> {
        self.build_gate.acquire()
    }

    /// Returns the cached index for `(listener, stamp)`, or builds and caches
    /// it when the caller has the `turn` to. `None` says it must be built: take
    /// a [`Self::build_turn`] without a connection, then ask again from a new
    /// snapshot. An index that may not be cached is built without a turn.
    /// Marks `listener` as having used search in this server run.
    pub fn get_or_build<T, F>(
        &self,
        listener: i64,
        stamp: SearchIndexStamp,
        cacheable: bool,
        turn: Option<SearchBuildTurn<'_>>,
        build: F,
    ) -> Result<Option<Arc<T>>, Error>
    where
        T: Send + Sync + 'static,
        F: FnOnce() -> Result<T, Error>,
    {
        self.mark_used(listener, Instant::now());
        if !cacheable {
            return Ok(Some(self.built(build)?));
        }
        if let Some(hit) = self.get_cached::<T>(listener, stamp)? {
            return Ok(Some(hit));
        }
        let Some(_turn) = turn else {
            return Ok(None);
        };
        let (built, _) = self.build_and_store(listener, stamp, build)?;
        Ok(Some(built))
    }

    /// Rebuilds the cached index for `(listener, stamp)` off the request path
    /// if missing or stale, without marking `listener` as used. Returns `true`
    /// when a fresh index was built and stored.
    pub fn warm_if_stale<T, F>(
        &self,
        listener: i64,
        stamp: SearchIndexStamp,
        cacheable: bool,
        _turn: SearchBuildTurn<'_>,
        build: F,
    ) -> Result<bool, Error>
    where
        T: Send + Sync + 'static,
        F: FnOnce() -> Result<T, Error>,
    {
        if !cacheable
            || self.is_superseded(stamp)
            || self.get_cached::<T>(listener, stamp)?.is_some()
        {
            return Ok(false);
        }
        let (_, stored) = self.build_and_store(listener, stamp, build)?;
        Ok(stored)
    }

    fn built<T>(&self, build: impl FnOnce() -> Result<T, Error>) -> Result<Arc<T>, Error> {
        let built = Arc::new(build()?);
        #[cfg(any(test, feature = "test-helpers"))]
        self.builds.fetch_add(1, Ordering::Relaxed);
        Ok(built)
    }

    /// Builds an index and keeps it, unless a commit outdated it meanwhile.
    fn build_and_store<T, F>(
        &self,
        listener: i64,
        stamp: SearchIndexStamp,
        build: F,
    ) -> Result<(Arc<T>, bool), Error>
    where
        T: Send + Sync + 'static,
        F: FnOnce() -> Result<T, Error>,
    {
        let built = self.built(build)?;
        if self.is_superseded(stamp) {
            return Ok((built, false));
        }
        let stored: Arc<dyn std::any::Any + Send + Sync> = Arc::<T>::clone(&built);
        self.entries
            .write()
            .map_err(|_| Error::Corrupt("search index cache lock poisoned"))?
            .insert(listener, (stamp, stored));
        Ok((built, true))
    }

    fn get_cached<T: Send + Sync + 'static>(
        &self,
        listener: i64,
        stamp: SearchIndexStamp,
    ) -> Result<Option<Arc<T>>, Error> {
        let guard = self
            .entries
            .read()
            .map_err(|_| Error::Corrupt("search index cache lock poisoned"))?;
        Ok(guard
            .get(&listener)
            .filter(|(cached, _)| *cached == stamp)
            .and_then(|(_, val)| Arc::clone(val).downcast::<T>().ok()))
    }

    /// Returns the currently cached index for `listener` if present, without
    /// building or validating its stamp, for tests and benchmarks.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn get_if_present<T: Send + Sync + 'static>(
        &self,
        listener: i64,
    ) -> Result<Option<Arc<T>>, Error> {
        let guard = self
            .entries
            .read()
            .map_err(|_| Error::Corrupt("search index cache lock poisoned"))?;
        Ok(guard
            .get(&listener)
            .and_then(|(_, val)| Arc::clone(val).downcast::<T>().ok()))
    }

    /// Drops every cached search index and advances the invalidation epoch
    /// without blocking on an in-flight build.
    pub fn clear(&self) {
        if let Ok(mut tracker) = self.tracker.lock()
            && tracker.attached
        {
            tracker.search_epoch = tracker.search_epoch.wrapping_add(1);
        }
        if let Ok(mut guard) = self.entries.write() {
            guard.clear();
        }
    }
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
    /// `server`, the default listener, this server's player endpoint and the
    /// endpoint for corrections, and the receipt of `request`. `receipt` is
    /// given the library as it then is and returns the result to store and to
    /// answer with.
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
                let tx = ImmediateTx::begin(connection)?;
                // The registry row and the pointer are what make this
                // server the one that may write, so they go in ahead of
                // the write that every other row of revision 1 is part of.
                // The pointer's counter starts at 0 and that write takes 1.
                tx.conn.execute(
                    "INSERT INTO server (public_uuid, name, created_at_ms, rev)
                     VALUES (?1, ?2, ?3, 1)",
                    (hub.as_bytes(), &name, now_ms),
                )?;
                let hub_row = tx.conn.last_insert_rowid();
                tx.conn.execute(
                    "INSERT INTO library_meta
                       (id, library_uuid, hub_server_id, hub_epoch, rev,
                        derived_schema_version, normalizer_version, created_at_ms)
                     VALUES (1, ?1, ?2, 1, 0, ?3, ?4, ?5)",
                    (
                        library_id.as_bytes(),
                        hub_row,
                        DERIVED_SCHEMA_VERSION,
                        NORMALIZER_VERSION,
                        now_ms,
                    ),
                )?;
                let request = request.scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE);
                let (written, history_input_rev, projected_catalog_rev, _, _) =
                    write_in(tx.conn, hub, &request, now_ms, &*entropy, None, |write| {
                        first_rows(write, hub_row)?;
                        Ok(receipt(&LibraryMeta {
                            library_id,
                            hub: Some(hub),
                            hub_epoch: 1,
                            revision: write.rev(),
                            derived_schema_version: DERIVED_SCHEMA_VERSION,
                            normalizer_version: NORMALIZER_VERSION,
                        }))
                    })?;
                tx.commit()?;
                Ok((
                    migrated,
                    library_id,
                    written,
                    history_input_rev,
                    projected_catalog_rev,
                ))
            })?
        };
        let (migrated, library_id, written, history_input_rev, projected_catalog_rev) = created;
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
            on_catalog_projected: HookSlot::default(),
            write_revs: Arc::new(WriteRevs::default()),
            history_rebuild: AtomicBool::new(false),
            search_cache: Arc::new(SearchCacheSlot::attached(
                written.revision,
                history_input_rev,
                projected_catalog_rev,
            )),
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
        let (migrated, library_id, rev, history_input_rev, projected_catalog_rev) = {
            let clock = Arc::clone(&clock);
            writer.call(move |connection| {
                let meta = read_meta(connection)?.ok_or(Error::NoLibrary)?;
                if meta.hub != Some(server_id) {
                    return Err(not_the_hub(&meta, server_id));
                }
                check_runtime_versions(&meta)?;
                let migrated = migrate::run(connection, migrate::LIBRARY, &*clock)?;
                sql_row! {
                    struct SearchMetaRevs {
                        rev: i64,
                        history_input_revision: i64,
                        projected_catalog_revision: i64,
                    }
                }
                let revs =
                    SearchMetaRevs::query_one(connection, "FROM library_meta WHERE id = 1", [])?;
                sqlite::optimize_on_open(connection);
                Ok((
                    migrated,
                    meta.library_id,
                    revs.rev,
                    revs.history_input_revision,
                    revs.projected_catalog_revision,
                ))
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
            on_catalog_projected: HookSlot::default(),
            write_revs: Arc::new(WriteRevs::default()),
            history_rebuild: AtomicBool::new(false),
            search_cache: Arc::new(SearchCacheSlot::attached(
                rev,
                history_input_rev,
                projected_catalog_rev,
            )),
        })
    }

    /// What `library_meta` says in the library at `path`, if the server
    /// `server_id` may write it. It refuses with [`Error::NotTheHub`] and
    /// [`Error::NoLibrary`] as [`open`](Self::open) does, and reads the file
    /// in place ([`sqlite::open_read_only_in_place`]), so nothing in it
    /// changes, its journal mode included.
    pub fn check(path: &Path, server_id: Id) -> Result<LibraryMeta, Error> {
        Self::check_in_place(path, server_id).map(|(_, meta)| meta)
    }

    /// Checks `library_meta` as [`check`](Self::check) does and looks up
    /// `command`'s stored receipt on the same read-only in-place connection,
    /// without opening a writer or modifying the database or its sidecars.
    pub fn check_receipt(
        path: &Path,
        server_id: Id,
        command: &Command,
    ) -> Result<(LibraryMeta, Option<Written>), Error> {
        let (connection, meta) = Self::check_in_place(path, server_id)?;
        let written = stored_receipt(&connection, command)?;
        Ok((meta, written))
    }

    fn check_in_place(path: &Path, server_id: Id) -> Result<(Connection, LibraryMeta), Error> {
        sqlite::assert_version()?;
        // Return `NoLibrary` for a missing file rather than `Io(NotFound)` from `canonicalize`.
        if !path.try_exists().unwrap_or(true) {
            return Err(Error::NoLibrary);
        }
        let connection = sqlite::open_read_only_in_place(path)?;
        let meta = read_meta(&connection)?.ok_or(Error::NoLibrary)?;
        if meta.hub != Some(server_id) {
            return Err(not_the_hub(&meta, server_id));
        }
        check_runtime_versions(&meta)?;
        Ok((connection, meta))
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
        self.write(
            request
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
                .search_when_marked(),
            |_| Err(Error::LibraryExists),
        )
    }

    /// Reports whether arbitrary writes, file item writes, or curation writes
    /// committed after `since`.
    pub fn write_revs_since(&self, since: i64) -> (bool, bool, bool) {
        (
            self.write_revs.arbitrary.load(Ordering::Acquire) > since,
            self.write_revs.items.load(Ordering::Acquire) > since,
            self.write_revs.curation.load(Ordering::Acquire) > since,
        )
    }

    /// Changes the library: the only way there is.
    ///
    /// `work` runs on the writer thread in one transaction and returns the
    /// write's result as JSON. Before it runs, the transaction takes the
    /// next library revision, which `work` stamps on every row it inserts
    /// or changes. After it, the transaction logs the `library_revision`
    /// row with any command receipt and commits it with the changes. A failed write
    /// uses no revision, and a rejected command leaves no receipt.
    ///
    /// A command that was carried out before is not carried out again: the
    /// same ID with the same fingerprint returns the stored result, and
    /// with another fingerprint is [`Error::CommandMismatch`]. `work` runs
    /// in neither case.
    pub fn write<F>(&self, request: ScopedWriteRequest, work: F) -> Result<Written, Error>
    where
        F: FnOnce(&Write<'_>) -> Result<String, Error> + Send + 'static,
    {
        self.write_guarded(request, None, work)
    }

    /// As [`write`](Self::write), checking `cancel` before queuing and
    /// again inside `BEGIN IMMEDIATE` before any mutation or revision bump.
    pub fn write_guarded<F>(
        &self,
        request: ScopedWriteRequest,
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
        let write_revs = Arc::clone(&self.write_revs);
        let search_cache = Arc::clone(&self.search_cache);
        let on_commit = self.on_commit.get("commit hook lock poisoned")?;
        let on_history_input_change = self
            .on_history_input_change
            .get("history input hook lock poisoned")?;
        self.writer.call(move |connection| {
            let tx = ImmediateTx::begin(connection)?;
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            let (
                written,
                history_input_revision,
                projected_catalog_revision,
                pending_portrait,
                search_dirty,
            ) = write_in(
                tx.conn,
                hub,
                &request,
                clock.now_ms(),
                &*entropy,
                on_history_input_change.as_ref(),
                work,
            )?;
            // Record watermarks BEFORE commit so any reader whose WAL snapshot
            // observes `written.revision` is guaranteed to observe the matching
            // watermarks after pinning its snapshot.
            let search_invalidated = if !written.replayed {
                write_revs.record(request.scope, written.revision);
                search_cache.record_before_commit(
                    written.revision,
                    history_input_revision,
                    projected_catalog_revision,
                    search_dirty,
                )
            } else {
                false
            };
            if let Err(err) = tx.commit() {
                if !written.replayed {
                    search_cache.on_commit_failed(written.revision);
                }
                return Err(err);
            }
            if !written.replayed && search_invalidated {
                search_cache.evict_stale();
            }
            if !written.replayed && pending_portrait != 0 {
                write_revs
                    .pending_portrait_rev
                    .store(pending_portrait, Ordering::Release);
            }
            // The one place a write is known to have committed. A replayed
            // command wrote nothing, so there is nothing to tell. Catch any
            // hook panic here so a durable commit is never reported as failed.
            if let Some(hook) = on_commit
                && !written.replayed
            {
                fire_commit_hook(
                    &hook,
                    Committed {
                        revision: written.revision,
                        catalog_revision: written.catalog_revision,
                        projected_catalog_revision,
                        method: request.origin.method,
                        touched: written.touched,
                        search_invalidated,
                    },
                );
            }
            Ok(written)
        })
    }

    /// Commits a catalog projection atomically under a `SQLITE_DENY` authorizer.
    ///
    /// Returns [`Error::PlanStale`] without taking a revision when
    /// `library_meta.catalog_revision` differs from `expected_catalog_revision`.
    /// Non-catalog writes (such as listens) advance `rev` without changing
    /// `catalog_revision` and never stale a catalog projection.
    ///
    /// Inside one `BEGIN IMMEDIATE` transaction:
    /// 1. Allocates any requested `new_entities` in `entity`.
    /// 2. Installs a `SQLITE_DENY` authorizer blocking writes to every durable
    ///    table (including `library_meta`), `derived_history`, `PRAGMA`,
    ///    `ATTACH`, and DDL, and runs `project`.
    /// 3. Removes the authorizer, applies the returned [`CatalogDurableDelta`],
    ///    runs [`ProjectedHook`], advances
    ///    `library_meta.projected_catalog_revision` to `expected_catalog_revision`,
    ///    runs [`HistoryInputHook`] when marked, logs `library_revision`, and
    ///    commits.
    pub fn commit_catalog_projection<T, F>(
        &self,
        request: WriteRequest,
        expected_catalog_revision: i64,
        new_entities: Vec<&'static str>,
        cancel: Option<crate::JobCancel>,
        project: F,
    ) -> Result<CatalogProjectionCommit<T>, Error>
    where
        T: Send + 'static,
        F: FnOnce(
                &CatalogProjection<'_>,
                &[AllocatedEntity],
            ) -> Result<(T, CatalogDurableDelta), Error>
            + Send
            + 'static,
    {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        let (clock, entropy, hub) = (Arc::clone(&self.clock), Arc::clone(&self.entropy), self.hub);
        let write_revs = Arc::clone(&self.write_revs);
        let search_cache = Arc::clone(&self.search_cache);
        let on_commit = self.on_commit.get("commit hook lock poisoned")?;
        let on_history_input_change = self
            .on_history_input_change
            .get("history input hook lock poisoned")?;
        let on_catalog_projected = self
            .on_catalog_projected
            .get("projected hook lock poisoned")?;
        self.writer.call(move |connection| {
            let tx = ImmediateTx::begin(connection)?;
            if let Some(cancel) = cancel {
                cancel.check()?;
            }
            if let Some(command) = &request.command
                && let Some(written) = stored_receipt(tx.conn, command)?
            {
                let projected_catalog_revision: i64 = tx.conn.query_row(
                    "SELECT projected_catalog_revision FROM library_meta WHERE id = 1",
                    [],
                    sql_row::scalar,
                )?;
                return Ok(CatalogProjectionCommit {
                    written,
                    projected_catalog_revision,
                    output: None,
                    delta: None,
                });
            }

            let (rev, current_catalog_rev, _) = take_revision(tx.conn, hub)?;
            if current_catalog_rev != expected_catalog_revision {
                return Err(Error::PlanStale);
            }
            let now_ms = clock.now_ms();
            let mut allocated = Vec::with_capacity(new_entities.len());
            for kind in new_entities {
                let public_id = new_id(now_ms, &*entropy)?;
                tx.conn
                    .prepare_cached(
                        "INSERT INTO entity (kind, public_uuid, rev) VALUES (?1, ?2, ?3)",
                    )?
                    .execute((kind, public_id.as_bytes(), rev))?;
                allocated.push(AllocatedEntity {
                    id: tx.conn.last_insert_rowid(),
                    public_id,
                });
            }

            let (output, mut delta) = {
                let guard = CatalogAuthorizerGuard::install_catalog(tx.conn)?;
                let projection = CatalogProjection {
                    connection: guard.connection,
                    rev,
                };
                project(&projection, &allocated)?
            };

            let moved_recordings = apply_catalog_durable_delta(tx.conn, rev, &delta)?;
            if let Some(hook) = on_catalog_projected {
                let write = Write {
                    connection: tx.conn,
                    rev,
                    now_ms,
                    entropy: &*entropy,
                    touched: Cell::new(delta.touched),
                    catalog_changed: Cell::new(false),
                    projected_catalog_changed: Cell::new(false),
                    history_input_changed: Cell::new(false),
                    search_dirty: Cell::new(false),
                };
                hook(&write)?;
                delta.touched = write.touched.get();
            }
            let pending_portrait = write_revs.pending_portrait_rev.load(Ordering::Acquire);
            if pending_portrait != 0 && pending_portrait <= current_catalog_rev as u64 {
                delta.touched |= InvalidationSet::PORTRAITS;
            }
            let history = &mut delta.history;
            history.everything |= delta.align_source_items;
            history
                .source_items
                .extend(delta.bindings.iter().map(|b| b.source_item_id));
            history.entities.extend(moved_recordings);
            tx.conn.execute(
                "UPDATE library_meta SET projected_catalog_revision = ?1 WHERE id = 1",
                [current_catalog_rev],
            )?;
            let touched = flush_history_input(
                tx.conn,
                HistoryHookWrite {
                    rev,
                    now_ms,
                    entropy: &*entropy,
                    touched: delta.touched,
                    changed: !delta.history.is_empty(),
                },
                on_history_input_change.as_ref(),
                Some(&delta.history),
            )?;
            let result_json = std::mem::take(&mut delta.result_json);
            record_revision(
                tx.conn,
                rev,
                current_catalog_rev,
                now_ms,
                &request,
                &result_json,
            )?;
            let history_input_revision: i64 = tx.conn.query_row(
                "SELECT history_input_revision FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )?;
            let search_invalidated = search_cache.record_before_commit(
                rev,
                history_input_revision,
                current_catalog_rev,
                true,
            );
            if let Err(err) = tx.commit() {
                search_cache.on_commit_failed(rev);
                return Err(err);
            }
            search_cache.evict_stale();
            if pending_portrait != 0 && pending_portrait <= current_catalog_rev as u64 {
                let _ = write_revs.pending_portrait_rev.compare_exchange(
                    pending_portrait,
                    0,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
            }

            let written = Written {
                revision: rev,
                catalog_revision: current_catalog_rev,
                result_json,
                replayed: false,
                touched,
            };
            if let Some(hook) = on_commit {
                fire_commit_hook(
                    &hook,
                    Committed {
                        revision: written.revision,
                        catalog_revision: written.catalog_revision,
                        projected_catalog_revision: current_catalog_rev,
                        method: request.method,
                        touched: written.touched,
                        search_invalidated,
                    },
                );
            }
            Ok(CatalogProjectionCommit {
                written,
                projected_catalog_revision: current_catalog_rev,
                output: Some(output),
                delta: Some(delta),
            })
        })
    }

    /// Sets `library_meta.history_rebuild_pending = 1` in store-owned code
    /// unless `if_no_receipt` has already been committed.
    pub fn start_history_rebuild(
        &self,
        request: WriteRequest,
        if_no_receipt: Option<Command>,
    ) -> Result<(), Error> {
        let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        let written = self.write(scoped, move |write| {
            if let Some(command) = &if_no_receipt
                && write.stored_receipt(command)?.is_some()
            {
                return Err(Error::Unchanged);
            }
            write.connection().execute(
                "UPDATE library_meta SET history_rebuild_pending = 1 WHERE id = 1",
                [],
            )?;
            Ok(String::new())
        });
        written.map(|_| ())
    }

    /// Runs `work` inside one write transaction under the history-projection
    /// `SQLITE_DENY` authorizer (blocking all durable tables including
    /// `library_meta` and all non-`plays` catalog tables), optionally updates
    /// `library_meta.history_rebuild_pending` in store-owned code after the
    /// authorizer drops, and records `library_revision`.
    pub fn commit_history_projection<F>(
        &self,
        request: WriteRequest,
        clear_pending: bool,
        touched: InvalidationSet,
        work: F,
    ) -> Result<Written, Error>
    where
        F: FnOnce(&HistoryProjection<'_>) -> Result<String, Error> + Send + 'static,
    {
        let (clock, hub) = (Arc::clone(&self.clock), self.hub);
        let search_cache = Arc::clone(&self.search_cache);
        let on_commit = self.on_commit.get("commit hook lock poisoned")?;
        self.writer.call(move |connection| {
            let tx = ImmediateTx::begin(connection)?;
            if let Some(command) = &request.command
                && let Some(written) = stored_receipt(tx.conn, command)?
            {
                return Ok(written);
            }
            let (rev, catalog_revision, projected_catalog_revision) = take_revision(tx.conn, hub)?;
            let now_ms = clock.now_ms();
            let (result_json, touched) = {
                let guard = AuthorizerGuard::install(tx.conn, history_projection_authorizer)?;
                let projection = HistoryProjection {
                    connection: guard.connection,
                    rev,
                    now_ms,
                    touched: Cell::new(touched),
                };
                (work(&projection)?, projection.touched.get())
            };
            if clear_pending {
                tx.conn.execute(
                    "UPDATE library_meta SET history_rebuild_pending = 0 WHERE id = 1",
                    [],
                )?;
            }
            record_revision(
                tx.conn,
                rev,
                catalog_revision,
                now_ms,
                &request,
                &result_json,
            )?;
            let history_input_revision: i64 = tx.conn.query_row(
                "SELECT history_input_revision FROM library_meta WHERE id = 1",
                [],
                sql_row::scalar,
            )?;
            let search_invalidated = search_cache.record_before_commit(
                rev,
                history_input_revision,
                projected_catalog_revision,
                true,
            );
            if let Err(err) = tx.commit() {
                search_cache.on_commit_failed(rev);
                return Err(err);
            }
            search_cache.evict_stale();
            let written = Written {
                revision: rev,
                catalog_revision,
                result_json,
                replayed: false,
                touched,
            };
            if let Some(hook) = on_commit {
                fire_commit_hook(
                    &hook,
                    Committed {
                        revision: written.revision,
                        catalog_revision: written.catalog_revision,
                        projected_catalog_revision,
                        method: request.method,
                        touched: written.touched,
                        search_invalidated,
                    },
                );
            }
            Ok(written)
        })
    }

    /// Shared handle to this store's lazy in-memory History search cache.
    pub fn search_cache(&self) -> Arc<SearchCacheSlot> {
        Arc::clone(&self.search_cache)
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

    /// Installs `hook` to run at the end of every catalog projection. A second hook
    /// replaces the first.
    pub fn on_catalog_projected(&self, hook: ProjectedHook) {
        self.on_catalog_projected.set(hook, "catalog_projected");
    }

    /// Whether adding a music folder needs to check it against portable devices.
    pub fn has_sync_targets(&self) -> Result<bool, Error> {
        self.read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM device WHERE setup <> 'forgotten')",
                [],
                sql_row::scalar,
            )?)
        })
    }

    /// The listener a new player plays for: the library's first.
    pub fn first_listener(&self) -> Result<Option<Id>, Error> {
        self.read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT public_uuid FROM listener ORDER BY id LIMIT 1",
                    [],
                    sql_row::scalar::<[u8; 16]>,
                )
                .optional()?
                .map(Id::from_bytes))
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

    /// Whether this process currently holds [`rebuilding_history`](Self::rebuilding_history).
    pub fn is_rebuilding_history(&self) -> bool {
        self.history_rebuild.load(Ordering::Acquire)
    }

    /// Leave to rebuild derived history, held until it drops, or
    /// [`Error::HistoryRebuilding`] while this process already rebuilds it.
    /// A rebuild a crash cut off holds none, so the next one resumes it.
    pub fn rebuilding_history(&self) -> Result<HistoryRebuildGuard<'_>, Error> {
        if self.history_rebuild.swap(true, Ordering::AcqRel) {
            return Err(Error::HistoryRebuilding);
        }
        Ok(HistoryRebuildGuard(&self.history_rebuild))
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
                    "SELECT result_json FROM library_revision WHERE command_uuid = ?1
                      AND result_json IS NOT NULL",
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

    #[cfg(test)]
    pub(crate) fn exec_for_test(&self, sql: &'static str) {
        self.writer
            .call(move |connection| {
                connection.execute_batch(sql)?;
                Ok(())
            })
            .unwrap();
    }
}

struct ImmediateTx<'a> {
    conn: &'a mut Connection,
    active: bool,
}

impl<'a> ImmediateTx<'a> {
    fn begin(conn: &'a mut Connection) -> Result<Self, Error> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self { conn, active: true })
    }

    fn commit(mut self) -> Result<(), Error> {
        self.conn.execute_batch("COMMIT")?;
        self.active = false;
        Ok(())
    }
}

impl Drop for ImmediateTx<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

/// RAII guard installing a projection `SQLITE_DENY` authorizer and flushing
/// the prepared statement cache on entry and exit (including unwinds).
struct AuthorizerGuard<'a> {
    connection: &'a mut Connection,
}

impl<'a> AuthorizerGuard<'a> {
    fn install(
        connection: &'a mut Connection,
        authorizer: fn(AuthContext<'_>) -> Authorization,
    ) -> Result<Self, Error> {
        connection.authorizer(Some(authorizer))?;
        connection.flush_prepared_statement_cache();
        Ok(Self { connection })
    }
}

impl Drop for AuthorizerGuard<'_> {
    fn drop(&mut self) {
        let _ = self
            .connection
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        self.connection.flush_prepared_statement_cache();
    }
}

/// While a [`WriteScope::NonCatalog`] write's work runs, refuses every
/// statement that would change the catalog, whether by its own SQL, a
/// trigger, or an FTS5 table, and notes that it did. Only that scope is
/// watched. The statement cache is flushed as it starts, so that no
/// statement prepared before it slips past.
struct CatalogWatch<'a> {
    connection: &'a mut Connection,
    refused: Option<Arc<AtomicBool>>,
}

impl<'a> CatalogWatch<'a> {
    fn install(connection: &'a mut Connection, watched: bool) -> Result<Self, Error> {
        let refused = watched.then(|| Arc::new(AtomicBool::new(false)));
        if let Some(refused) = &refused {
            let refused = Arc::clone(refused);
            connection.authorizer(Some(move |ctx: AuthContext<'_>| {
                if changes_catalog(&ctx) {
                    refused.store(true, Ordering::Relaxed);
                    Authorization::Deny
                } else {
                    Authorization::Allow
                }
            }))?;
            connection.flush_prepared_statement_cache();
        }
        Ok(Self {
            connection,
            refused,
        })
    }

    fn refused(&self) -> bool {
        self.refused
            .as_ref()
            .is_some_and(|refused| refused.load(Ordering::Relaxed))
    }
}

impl Drop for CatalogWatch<'_> {
    fn drop(&mut self) {
        if self.refused.is_some() {
            let _ = self
                .connection
                .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
        }
    }
}

/// Whether a statement would change what catalog projection writes, or the
/// curation decisions it reads, which no [`WriteScope::NonCatalog`] write
/// does. Two kinds of change leave the catalog as it is: history's plays
/// totals (`plays` and `rev` of `track` and `release`), and a file's
/// ReplayGain, kept in its `source_item_facts` (the gain columns, in a row of
/// its own where none was read yet). Items history imports, such as
/// scrobbled songs, are kept in `source_item` too, so items are not checked.
fn changes_catalog(ctx: &AuthContext<'_>) -> bool {
    let catalog = |table: &str| table == "curation_decision" || is_catalog_projection_table(table);
    ctx.database_name.is_none_or(|db| db == "main")
        && match ctx.action {
            AuthAction::Insert { table_name } => {
                table_name != "source_item_facts" && catalog(table_name)
            }
            AuthAction::Delete { table_name } => catalog(table_name),
            AuthAction::Update {
                table_name,
                column_name,
            } => {
                catalog(table_name)
                    && !matches!(
                        (table_name, column_name),
                        ("track" | "release", "plays" | "rev")
                            | (
                                "source_item_facts",
                                "gain_read"
                                    | "track_gain_db"
                                    | "track_peak"
                                    | "album_gain_db"
                                    | "album_peak"
                            )
                    )
            }
            _ => false,
        }
}

type CatalogAuthorizerGuard<'a> = AuthorizerGuard<'a>;

impl<'a> CatalogAuthorizerGuard<'a> {
    fn install_catalog(connection: &'a mut Connection) -> Result<Self, Error> {
        Self::install(connection, catalog_projection_authorizer)
    }
}

fn is_catalog_projection_table(name: &str) -> bool {
    matches!(
        name,
        "search_text"
            | "search_text_data"
            | "search_text_idx"
            | "search_text_content"
            | "search_text_docsize"
            | "search_text_config"
    ) || library_table(name).is_some_and(|entry| entry.role == LibraryTableRole::DerivedCatalog)
}

/// SQLite `SQLITE_DENY` authorizer installed while catalog projection SQL runs.
///
/// Only `INSERT`, `UPDATE`, and `DELETE` on `derived_catalog` tables (from
/// `schema/tables.toml`) and `search_text` FTS5 tables on `main` are allowed;
/// every durable table (including `library_meta`), every `derived_history`
/// table, `PRAGMA`, `ATTACH`, transactions/savepoints, and DDL are denied.
fn catalog_projection_authorizer(ctx: AuthContext<'_>) -> Authorization {
    let on_main = ctx.database_name.is_none_or(|db| db == "main");
    match ctx.action {
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive => Authorization::Allow,
        // FTS5 reads `PRAGMA main.data_version` internally when updating `search_text`.
        AuthAction::Pragma {
            pragma_name,
            pragma_value: None,
        } if on_main && pragma_name.eq_ignore_ascii_case("data_version") => Authorization::Allow,
        AuthAction::Insert { table_name }
        | AuthAction::Update { table_name, .. }
        | AuthAction::Delete { table_name }
            if on_main && is_catalog_projection_table(table_name) =>
        {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

fn is_history_projection_table(name: &str) -> bool {
    library_table(name).is_some_and(|entry| entry.role == LibraryTableRole::DerivedHistory)
}

/// SQLite `SQLITE_DENY` authorizer installed while history projection SQL runs.
///
/// Allows writes to `derived_history` tables plus `UPDATE` of `plays` and
/// `rev` on `track` and `release` on `main`; denies every durable table (including
/// `library_meta`), all other `derived_catalog` tables/columns, `PRAGMA`,
/// `ATTACH`, transactions/savepoints, and DDL.
fn history_projection_authorizer(ctx: AuthContext<'_>) -> Authorization {
    let on_main = ctx.database_name.is_none_or(|db| db == "main");
    match ctx.action {
        AuthAction::Select
        | AuthAction::Read { .. }
        | AuthAction::Function { .. }
        | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Insert { table_name } | AuthAction::Delete { table_name }
            if on_main && is_history_projection_table(table_name) =>
        {
            Authorization::Allow
        }
        AuthAction::Update {
            table_name,
            column_name,
        } if on_main
            && (is_history_projection_table(table_name)
                || (matches!(table_name, "track" | "release")
                    && matches!(column_name, "plays" | "rev"))) =>
        {
            Authorization::Allow
        }
        _ => Authorization::Deny,
    }
}

fn apply_catalog_durable_delta(
    connection: &Connection,
    rev: i64,
    delta: &CatalogDurableDelta,
) -> Result<BTreeSet<i64>, Error> {
    let mut moved_recordings = BTreeSet::new();
    if !delta.stale_artist_key_deletes.is_empty() {
        let mut del = connection.prepare_cached(
            "DELETE FROM artist_key
             WHERE key_kind = 'name' AND artist_id = ?1 AND key_value = ?2",
        )?;
        for (artist_id, old_value) in &delta.stale_artist_key_deletes {
            del.execute((artist_id, old_value))?;
        }
    }
    if !delta.artist_key_inserts.is_empty() {
        let mut ins = connection.prepare_cached(
            "INSERT INTO artist_key
               (key_kind, key_value, artist_id, normalizer_version, rev)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (kind, value, artist_id, normalizer_version) in &delta.artist_key_inserts {
            ins.execute((kind, value, artist_id, normalizer_version, rev))?;
        }
    }
    if !delta.bindings.is_empty() {
        let mut prev_rec = connection.prepare_cached(
            "SELECT coalesce(s.successor_id, a.recording_id)
             FROM placement a
             LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
             WHERE a.source_item_id = ?1",
        )?;
        let mut upsert_placement = connection.prepare_cached(
            "INSERT INTO placement
               (source_item_id, recording_id, track_id, release_id, release_group_id,
                method, needs_review, across_albums, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(source_item_id) DO UPDATE SET
               recording_id = excluded.recording_id, track_id = excluded.track_id,
               release_id = excluded.release_id,
               release_group_id = excluded.release_group_id,
               method = excluded.method, by_user = 0, needs_review = excluded.needs_review,
               across_albums = excluded.across_albums, rev = excluded.rev",
        )?;
        let mut update_source = connection.prepare_cached(
            "UPDATE source_item SET current_recording_id = ?2, rev = ?3 WHERE id = ?1",
        )?;
        for binding in &delta.bindings {
            if let Some(old_rec) = prev_rec
                .query_row([binding.source_item_id], sql_row::scalar::<i64>)
                .optional()?
                && old_rec != binding.effective_recording_id
            {
                moved_recordings.insert(old_rec);
            }
            moved_recordings.insert(binding.effective_recording_id);
            upsert_placement.execute((
                binding.source_item_id,
                binding.recording_id,
                binding.appearance_id,
                binding.release_id,
                binding.release_group_id,
                binding.method,
                binding.needs_review,
                binding.across_albums,
                rev,
            ))?;
            update_source.execute((binding.source_item_id, binding.effective_recording_id, rev))?;
        }
    }
    if !delta.release_group_updates.is_empty() {
        let mut update_group = connection.prepare_cached(
            "UPDATE placement SET release_group_id = ?2, rev = ?3
             WHERE release_id = ?1 AND release_group_id IS NOT ?2",
        )?;
        for &(r, g) in &delta.release_group_updates {
            update_group.execute((r, g, rev))?;
        }
    }
    if delta.align_source_items {
        connection.execute(
            "UPDATE source_item
             SET current_recording_id = (
               SELECT coalesce(s.successor_id, a.recording_id)
               FROM placement a
               LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
               WHERE a.source_item_id = source_item.id
             ),
             rev = ?1
             WHERE EXISTS (
               SELECT 1 FROM placement a
               LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
               WHERE a.source_item_id = source_item.id AND source_item.current_recording_id
                     IS NOT coalesce(s.successor_id, a.recording_id)
             )",
            [rev],
        )?;
    }
    if !delta.emptied_memory_deletes.is_empty() {
        let mut del =
            connection.prepare_cached("DELETE FROM entity_emptied_memory WHERE entity_id = ?1")?;
        for &(_, entity_id) in &delta.emptied_memory_deletes {
            del.execute([entity_id])?;
        }
    }
    for (table, triples) in [
        ("entity_origin_memory", &delta.origin_memory_inserts),
        ("entity_emptied_memory", &delta.emptied_memory_inserts),
    ] {
        if !triples.is_empty() {
            let mut stmt = connection.prepare_cached(&format!(
                "INSERT OR IGNORE INTO {table} (entity_id, source_item_id, rev)
                 VALUES (?1, ?2, ?3)"
            ))?;
            for &(_, entity_id, source_item_id) in triples {
                stmt.execute((entity_id, source_item_id, rev))?;
            }
        }
    }
    if let Some(versions_json) = &delta.versions_json {
        connection.execute(
            "INSERT INTO library_setting (key, value_json, rev) VALUES ('identity.versions', ?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
            (versions_json, rev),
        )?;
    }
    if let Some(normalizer_version) = delta.normalizer_version {
        connection.execute(
            "UPDATE library_meta SET normalizer_version = ?1, derived_schema_version = ?2
             WHERE id = 1",
            (normalizer_version, DERIVED_SCHEMA_VERSION),
        )?;
    }
    Ok(moved_recordings)
}

fn fire_commit_hook(hook: &CommitHook, committed: Committed) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| hook(committed)))
    {
        tracing::error!(
            panic = %sqlite::panic_message(&*payload),
            method = committed.method,
            revision = committed.revision,
            "commit hook panicked after library write committed"
        );
    }
}

fn record_revision(
    connection: &Connection,
    rev: i64,
    catalog_revision: i64,
    now_ms: i64,
    request: &WriteRequest,
    result_json: &str,
) -> Result<(), Error> {
    let command = request.command.as_ref();
    connection.execute(
        "INSERT INTO library_revision
           (rev, method, actor_session_uuid, actor_kind, committed_at_ms, command_uuid,
            request_fingerprint, result_json, catalog_revision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        (
            rev,
            request.method,
            request
                .client
                .as_ref()
                .map(|client| client.session.as_bytes()),
            request.client.map(|client| client.kind.as_str()),
            now_ms,
            command.map(|c| c.id.as_bytes()),
            command.map(|c| c.fingerprint.as_bytes()),
            command.map(|_| result_json),
            catalog_revision,
        ),
    )?;
    Ok(())
}

/// The stored result of `command`, if it was carried out before: the same
/// ID with another fingerprint is [`Error::CommandMismatch`].
fn stored_receipt(connection: &Connection, command: &Command) -> Result<Option<Written>, Error> {
    let stored = StoredReceiptRow::query_optional(
        connection,
        "FROM library_revision WHERE command_uuid = ?1",
        [command.id.as_bytes()],
    )?;
    match stored {
        None => Ok(None),
        Some(row) if row.request_fingerprint.as_deref() == Some(command.fingerprint.as_bytes()) => {
            Ok(Some(Written {
                revision: row.rev,
                catalog_revision: row.catalog_revision,
                result_json: row
                    .result_json
                    .ok_or(Error::Invalid("command result has been pruned"))?,
                replayed: true,
                touched: InvalidationSet::NONE,
            }))
        }
        Some(_) => Err(Error::CommandMismatch {
            command: command.id,
        }),
    }
}

sql_row! {
    struct RevisionStepRow {
        rev: i64,
        catalog_revision: i64,
        projected_catalog_revision: i64,
    }
}

fn take_revision(connection: &Connection, hub: Id) -> Result<(i64, i64, i64), Error> {
    // The counter moves only while the pointer names this server, so no
    // write gets as far as a row in a library that is not this server's.
    let step: Option<RevisionStepRow> = connection
        .query_row(
            "UPDATE library_meta SET rev = rev + 1
             WHERE id = 1 AND hub_server_id = (SELECT id FROM server WHERE public_uuid = ?1)
             RETURNING rev, catalog_revision, projected_catalog_revision",
            [hub.as_bytes()],
            RevisionStepRow::decode,
        )
        .optional()?;
    match step {
        Some(step) => Ok((
            step.rev,
            step.catalog_revision,
            step.projected_catalog_revision,
        )),
        None => Err(match read_meta(connection)? {
            Some(meta) => not_the_hub(&meta, hub),
            None => Error::NoLibrary,
        }),
    }
}

struct HistoryHookWrite<'a> {
    rev: i64,
    now_ms: i64,
    entropy: &'a dyn Entropy,
    touched: InvalidationSet,
    changed: bool,
}

fn flush_history_input(
    connection: &mut Connection,
    mut meta: HistoryHookWrite<'_>,
    on_history_input_change: Option<&HistoryInputHook>,
    inputs: Option<&HistoryInputs>,
) -> Result<InvalidationSet, Error> {
    if meta.changed {
        connection.execute(
            "UPDATE library_meta SET history_input_revision = ?1 WHERE id = 1",
            [meta.rev],
        )?;
        if let Some(hook) = on_history_input_change {
            // Flush any buffered FTS5 `search_text` updates from catalog projection before
            // installing the history-only authorizer (statement savepoints inside `UPDATE`
            // otherwise trigger `fts5SavepointMethod` under `history_projection_authorizer`).
            connection.execute_batch("SAVEPOINT _fts5_flush; RELEASE _fts5_flush;")?;
            let guard = AuthorizerGuard::install(connection, history_projection_authorizer)?;
            let write = Write {
                connection: guard.connection,
                rev: meta.rev,
                now_ms: meta.now_ms,
                entropy: meta.entropy,
                touched: Cell::new(meta.touched),
                catalog_changed: Cell::new(false),
                projected_catalog_changed: Cell::new(false),
                history_input_changed: Cell::new(true),
                search_dirty: Cell::new(true),
            };
            hook(&write, inputs)?;
            meta.touched = write.touched.get();
        }
    }
    Ok(meta.touched)
}

fn write_in(
    connection: &mut Connection,
    hub: Id,
    request: &ScopedWriteRequest,
    now_ms: i64,
    entropy: &dyn Entropy,
    on_history_input_change: Option<&HistoryInputHook>,
    work: impl FnOnce(&Write<'_>) -> Result<String, Error>,
) -> Result<(Written, i64, i64, u64, bool), Error> {
    if let Some(command) = &request.origin.command
        && let Some(written) = stored_receipt(connection, command)?
    {
        return Ok((written, 0, 0, 0, false));
    }

    let (rev, mut catalog_revision, mut projected_catalog_revision) =
        take_revision(connection, hub)?;
    let (result_json, touched, catalog_changed, proj_changed, changed, search_dirty) = {
        let watch = CatalogWatch::install(connection, request.scope == WriteScope::NonCatalog)?;
        let write = Write {
            connection: watch.connection,
            rev,
            now_ms,
            entropy,
            touched: Cell::new(request.touched),
            catalog_changed: Cell::new(false),
            projected_catalog_changed: Cell::new(false),
            history_input_changed: Cell::new(false),
            search_dirty: Cell::new(false),
        };
        let result = work(&write);
        // A refused statement fails, and the write may have gone on past it.
        if watch.refused() {
            return Err(Error::CatalogInNonCatalogWrite {
                method: request.origin.method,
            });
        }
        (
            result?,
            write.touched.get(),
            write.catalog_changed.get(),
            write.projected_catalog_changed.get(),
            write.history_input_changed.get(),
            write.search_dirty.get(),
        )
    };
    // Checked in every build: a non-catalog write that says it changed the
    // catalog is rolled back rather than committed under the wrong scope.
    if request.scope == WriteScope::NonCatalog && catalog_changed {
        return Err(Error::CatalogInNonCatalogWrite {
            method: request.origin.method,
        });
    }
    let was_synced = projected_catalog_revision == catalog_revision;
    if catalog_changed {
        connection.execute(
            "UPDATE library_meta SET catalog_revision = ?1 WHERE id = 1",
            [rev],
        )?;
        catalog_revision = rev;
    }
    if proj_changed && was_synced {
        connection.execute(
            "UPDATE library_meta SET projected_catalog_revision = ?1 WHERE id = 1",
            [rev],
        )?;
        projected_catalog_revision = rev;
    }
    let touched = flush_history_input(
        connection,
        HistoryHookWrite {
            rev,
            now_ms,
            entropy,
            touched,
            changed,
        },
        on_history_input_change,
        None,
    )?;
    let history_input_revision: i64 = connection.query_row(
        "SELECT history_input_revision FROM library_meta WHERE id = 1",
        [],
        sql_row::scalar,
    )?;
    let search_invalidated = match request.search_impact {
        SearchImpact::Always => true,
        SearchImpact::WhenMarked => search_dirty || changed,
    };

    record_revision(
        connection,
        rev,
        catalog_revision,
        now_ms,
        &request.origin,
        &result_json,
    )?;
    Ok((
        Written {
            revision: rev,
            catalog_revision,
            result_json,
            replayed: false,
            touched,
        },
        history_input_revision,
        projected_catalog_revision,
        if proj_changed && !was_synced {
            rev as u64
        } else {
            0
        },
        search_invalidated,
    ))
}

/// What a library has from the start, beside its pointer and its hub's
/// registry row: a listener, the hub's player as a place listens come from,
/// and the place corrections come from.
fn first_rows(write: &Write<'_>, hub_row: i64) -> Result<(), Error> {
    let (connection, rev) = (write.connection(), write.rev());
    connection.execute(
        "INSERT INTO listener (public_uuid, name, rev) VALUES (?1, ?2, ?3)",
        (write.new_id()?.as_bytes(), DEFAULT_LISTENER, rev),
    )?;
    let hub: [u8; 16] = connection.query_row(
        "SELECT public_uuid FROM server WHERE id = ?1",
        [hub_row],
        sql_row::scalar,
    )?;
    add_player_endpoint(write, hub_row, Id::from_bytes(hub), OWN_PLAYER)?;
    connection.execute(
        "INSERT INTO history_endpoint (public_uuid, kind, name, rev)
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
                library_id: Id::from_bytes(row.library_uuid),
                hub_epoch: row.hub_epoch,
                revision: row.rev,
                hub: row.hub_pid.map(Id::from_bytes),
                derived_schema_version: row.derived_schema_version,
                normalizer_version: row.normalizer_version,
            },
        ),
    )
}

fn check_runtime_versions(meta: &LibraryMeta) -> Result<(), Error> {
    if meta.derived_schema_version > DERIVED_SCHEMA_VERSION {
        return Err(Error::NewerSchema {
            found: meta.derived_schema_version,
            known: DERIVED_SCHEMA_VERSION,
        });
    }
    if meta.normalizer_version > NORMALIZER_VERSION {
        return Err(Error::NewerSchema {
            found: meta.normalizer_version,
            known: NORMALIZER_VERSION,
        });
    }
    Ok(())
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

    fn setting_request(command: Option<Command>) -> ScopedWriteRequest {
        request("test.write", command).scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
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
                "SELECT rev, method, hex(command_uuid) FROM library_revision ORDER BY rev",
            ),
            rows(
                store,
                "SELECT rev, method, hex(command_uuid), result_json FROM library_revision
                  WHERE command_uuid IS NOT NULL ORDER BY rev",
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
    fn non_catalog_write_that_changes_catalog_is_rolled_back() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let catalog = || rows(&store, "SELECT catalog_revision FROM library_meta");
        let (before, catalog_before) = (bookkeeping(&store), catalog());
        let refused = store.write(setting_request(Some(command(0x01, "a"))), |write| {
            let result = set("volume")(write)?;
            write.advance_catalog_revision();
            Ok(result)
        });
        assert!(
            matches!(
                refused,
                Err(Error::CatalogInNonCatalogWrite {
                    method: "test.write"
                })
            ),
            "{refused:?}"
        );
        assert_eq!(bookkeeping(&store), before);
        assert_eq!(catalog(), catalog_before);
        assert!(settings(&store).is_empty());
    }

    #[test]
    fn non_catalog_write_that_changes_catalog_rows_unmarked_is_rolled_back() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let catalog = || {
            rows(
                &store,
                "SELECT (SELECT catalog_revision FROM library_meta),
                        (SELECT count(*) FROM artist_credit),
                        (SELECT count(*) FROM search_text)",
            )
        };
        let (before, catalog_before) = (bookkeeping(&store), catalog());
        // A catalog row changed by the write's own SQL, by a trigger, and by
        // FTS5 into its shadow tables, none of them marked.
        for (at, sql) in [
            (
                1,
                "INSERT INTO artist_credit (display_text, rev) VALUES ('Invented', 1)",
            ),
            (
                2,
                "CREATE TEMP TRIGGER smuggle AFTER INSERT ON library_setting BEGIN
                   INSERT INTO artist_credit (display_text, rev) VALUES ('Invented', 1);
                 END",
            ),
            (
                3,
                "INSERT INTO search_text (title, artist, album) VALUES ('a', 'b', 'c')",
            ),
            (
                4,
                "UPDATE release SET display_title = 'Invented' WHERE id > 0",
            ),
            (
                6,
                "UPDATE source_item_facts SET claims_json = '[]' WHERE revision_id > 0",
            ),
        ] {
            let refused = store.write(setting_request(Some(command(at, "a"))), move |write| {
                write.connection().execute_batch(sql)?;
                set("volume")(write)
            });
            assert!(
                matches!(
                    refused,
                    Err(Error::CatalogInNonCatalogWrite {
                        method: "test.write"
                    })
                ),
                "{sql}: {refused:?}"
            );
            assert_eq!(bookkeeping(&store), before, "{sql}");
            assert_eq!(catalog(), catalog_before, "{sql}");
            assert!(settings(&store).is_empty(), "{sql}");
        }
        // History's plays totals are not the catalog.
        store
            .write(setting_request(Some(command(5, "a"))), |write| {
                let plays = "UPDATE track SET plays = 0, rev = ?1 WHERE id > 0";
                write.connection().execute(plays, [write.rev()])?;
                set("volume")(write)
            })
            .unwrap();
        // The watch ends with the write: a catalog write after it is let be.
        let scoped =
            request("test.catalog", None).scoped(WriteScope::Arbitrary, InvalidationSet::NONE);
        store
            .write(scoped, |write| {
                write.connection().execute(
                    "INSERT INTO artist_credit (display_text, rev) VALUES ('Invented', ?1)",
                    [write.rev()],
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            })
            .unwrap();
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
                derived_schema_version: DERIVED_SCHEMA_VERSION,
                normalizer_version: NORMALIZER_VERSION,
            }
        );
        assert_eq!(
            written,
            Written {
                revision: 1,
                catalog_revision: 0,
                result_json: format!("created {library_id} at 1"),
                replayed: false,
                touched: InvalidationSet::ALL_VISIBLE,
            }
        );

        assert_eq!(
            rows(
                &store,
                "SELECT hex(public_uuid), name, created_at_ms FROM server"
            ),
            [format!("{}|desk|{T0}", "11".repeat(16))]
        );
        assert_eq!(rows(&store, "SELECT name FROM listener"), ["owner"]);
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
                "SELECT rev, hex(command_uuid), method, hex(actor_session_uuid), actor_kind,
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
                "SELECT hex(command_uuid), request_fingerprint, method, result_json, rev,
                        committed_at_ms
                 FROM library_revision"
            ),
            [format!(
                "{}|{fingerprint}|library.create|created {} at 1|1|{T0}",
                "C0".repeat(16),
                store.library_id()
            )]
        );
        // Every row the creation wrote is stamped with its revision.
        for table in ["server", "library_meta", "listener", "history_endpoint"] {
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
            .write(setting_request(Some(command(0xc1, "a"))), set("first"))
            .unwrap();
        assert_eq!(
            written,
            Written {
                revision: 2,
                catalog_revision: 0,
                result_json: "set first at 2".to_owned(),
                replayed: false,
                touched: InvalidationSet::NONE,
            }
        );
        assert_eq!(settings(&store), ["first|2"]);
        assert_eq!(store.meta().unwrap().revision, 2);
        assert_eq!(
            rows(
                &store,
                "SELECT rev, hex(command_uuid), method, hex(actor_session_uuid), actor_kind,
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
                "SELECT hex(command_uuid), method, result_json, rev, committed_at_ms
                 FROM library_revision WHERE rev = 2"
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
        let written = store
            .write(
                ingest.scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE),
                set("heard"),
            )
            .unwrap();
        assert_eq!((written.revision, written.replayed), (2, false));
        assert_eq!(settings(&store), ["heard|2"]);
        assert_eq!(
            rows(
                &store,
                "SELECT rev, command_uuid, method, actor_session_uuid, actor_kind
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
            .write(setting_request(Some(command(0xc1, "a"))), set("first"))
            .unwrap();
        let before = (bookkeeping(&store), settings(&store));

        clock.set(T0 + 60_000);
        let scoped = setting_request(Some(command(0xc1, "a")));
        let again = store
            .write(scoped, |_| {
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
            .write(setting_request(Some(command(0xc1, "a"))), set("first"))
            .unwrap();
        let before = (bookkeeping(&store), settings(&store));

        let refused = store.write(setting_request(Some(command(0xc1, "b"))), set("second"));
        assert!(
            matches!(refused, Err(Error::CommandMismatch { command }) if command == id(0xc1)),
            "{refused:?}"
        );
        assert_eq!((bookkeeping(&store), settings(&store)), before);
    }

    #[test]
    fn pruned_command_preserves_identity() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let first = command(0xc1, "a");
        store
            .write(setting_request(Some(first)), set("first"))
            .unwrap();
        store
            .writer
            .call(|db| {
                let sql = "UPDATE library_revision SET result_json = 'other' WHERE rev = 2";
                assert!(db.execute(sql, []).is_err(), "{sql}");
                Ok(())
            })
            .unwrap();
        store.exec_for_test("UPDATE library_revision SET result_json = NULL WHERE rev = 2");
        assert_eq!(store.command_result(first.id).unwrap(), None);
        let before = bookkeeping(&store);
        assert!(matches!(
            store.write(setting_request(Some(first)), set("second")),
            Err(Error::Invalid("command result has been pruned"))
        ));
        assert!(matches!(
            store.replay(&command(0xc1, "b")),
            Err(Error::CommandMismatch { .. })
        ));
        assert_eq!(bookkeeping(&store), before);
        assert_eq!(settings(&store), ["first|2"]);
        store
            .writer
            .call(|db| {
                for sql in [
                    "UPDATE library_revision SET rowid = 99 WHERE rev = 2",
                    "UPDATE library_revision SET request_fingerprint = NULL WHERE rev = 2",
                    "UPDATE library_revision SET catalog_revision = 99 WHERE rev = 2",
                    "UPDATE library_revision SET result_json = 'restored' WHERE rev = 2",
                    "DELETE FROM library_revision WHERE rev = 2",
                    "INSERT OR REPLACE INTO library_revision (rev, method, committed_at_ms)
                 VALUES (2, 'other', 1)",
                ] {
                    assert!(db.execute(sql, []).is_err(), "{sql}");
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_write_that_fails_leaves_no_revision_no_receipt_and_no_rows() {
        let store = in_memory(&Arc::new(FixedClock::at(T0)));
        let before = (bookkeeping(&store), settings(&store));

        // It fails after its rows are in, as a crash before the commit
        // would leave it.
        let scoped = setting_request(Some(command(0xc1, "a")));
        let failed = store.write(scoped, |write| {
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
            .write(setting_request(Some(command(0xc1, "a"))), set("done"))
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
            assert_eq!(
                store
                    .write(
                        none.scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
                        set(key)
                    )
                    .unwrap()
                    .revision,
                expected
            );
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
        let refused = store.write(setting_request(None), set("after a release"));
        assert!(
            matches!(refused, Err(Error::NotTheHub { hub: None, .. })),
            "{refused:?}"
        );

        tamper(
            &store,
            "INSERT INTO server (public_uuid, name, created_at_ms, rev)
             VALUES (x'22222222222222222222222222222222', 'attic', 0, 1);
             UPDATE library_meta SET hub_server_id = 2",
        );
        let refused = store.write(setting_request(None), set("after an adopt"));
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
                catalog_revision: 0,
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
    fn a_library_is_the_same_library_after_a_restart() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let (store, _) = create_on_disk(&path).unwrap();
        assert_eq!(store.migrations_applied(), crate::migrate::LIBRARY.len());
        let created = store.meta().unwrap();
        store.write(setting_request(None), set("kept")).unwrap();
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
        let written = store.write(setting_request(None), set("more")).unwrap();
        assert_eq!(written.revision, 3);
        assert_eq!(settings(&store), ["kept|2", "more|3"]);
    }

    #[test]
    fn check_leaves_nothing_beside_a_closed_library() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let (store, _) = create_on_disk(&path).unwrap();
        let created = store.meta().unwrap();
        store.close().unwrap();
        let before = std::fs::read(&path).unwrap();
        // Bytes 18 and 19 of the header say the file is in WAL mode.
        assert_eq!(before.get(18..20), Some(&[2, 2][..]));

        assert_eq!(LibraryStore::check(&path, id(0x11)).unwrap(), created);
        let refused = LibraryStore::check(&path, id(0x22));
        assert!(
            matches!(refused, Err(Error::NotTheHub { .. })),
            "{refused:?}"
        );
        assert!(std::fs::read(&path).unwrap() == before);
        let files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(files, ["library.db"]);
    }

    /// A copy of a new library whose `library_meta` row is only in its
    /// `-wal`, as a server killed before a checkpoint leaves it.
    fn library_in_its_log(dir: &tempfile::TempDir) -> PathBuf {
        let live = tempfile::TempDir::new().unwrap();
        let store = create_on_disk(&library_db(&live)).unwrap().0;
        let path = library_db(dir);
        for suffix in ["", "-wal"] {
            let name = format!("library.db{suffix}");
            std::fs::copy(live.path().join(&name), dir.path().join(&name)).unwrap();
        }
        drop(store);
        let uri = format!(
            "{}&immutable=1",
            sqlite::read_only_uri(path.to_str().unwrap())
        );
        let main = Connection::open(uri).unwrap();
        assert_eq!(read_meta(&main).unwrap(), None);
        path
    }

    #[test]
    fn check_reads_through_an_uncheckpointed_log() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_in_its_log(&dir);
        let read = || {
            let wal = std::fs::read(dir.path().join("library.db-wal")).unwrap();
            (std::fs::read(&path).unwrap(), wal)
        };
        let before = read();

        let meta = LibraryStore::check(&path, id(0x11)).unwrap();
        assert_eq!(meta.hub, Some(id(0x11)));
        let refused = LibraryStore::check(&path, id(0x22));
        assert!(
            matches!(refused, Err(Error::NotTheHub { .. })),
            "{refused:?}"
        );
        assert!(read() == before);
    }

    #[cfg(unix)]
    #[test]
    fn check_reads_the_log_beside_the_file_a_link_names() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_in_its_log(&dir);
        let elsewhere = tempfile::TempDir::new().unwrap();
        let link = library_db(&elsewhere);
        std::os::unix::fs::symlink(&path, &link).unwrap();

        let meta = LibraryStore::check(&link, id(0x11)).unwrap();
        assert_eq!(meta.hub, Some(id(0x11)));
    }

    #[test]
    fn check_receipt_reads_without_modifying_database_or_sidecars() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let creation_cmd = creation().command.unwrap();
        let (store, created) = create_on_disk(&path).unwrap();
        let library_id = store.library_id();
        store.close().unwrap();

        // Test both cleanly closed WAL and rollback-journal (`DELETE`) modes.
        for rollback in [false, true] {
            if rollback {
                let conn = Connection::open(&path).unwrap();
                conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
            }
            let before_bytes = std::fs::read(&path).unwrap();
            let before_entries = || {
                let mut names: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                names
            };
            let entries = before_entries();
            assert_eq!(entries, vec!["library.db"]);

            let (meta, found) =
                LibraryStore::check_receipt(&path, id(0x11), &creation_cmd).unwrap();
            assert_eq!(meta.library_id, library_id);
            assert_eq!(found.unwrap().result_json, created.result_json);

            let other = Command {
                id: id(0xc1),
                fingerprint: Fingerprint::of("library.create", b"{}"),
            };
            let (meta, none) = LibraryStore::check_receipt(&path, id(0x11), &other).unwrap();
            assert_eq!(meta.library_id, library_id);
            assert!(none.is_none());

            let mismatched = Command {
                id: id(0xc0),
                fingerprint: Fingerprint::of("library.create", b"different"),
            };
            let err = LibraryStore::check_receipt(&path, id(0x11), &mismatched);
            assert!(
                matches!(err, Err(Error::CommandMismatch { command }) if command == id(0xc0)),
                "{err:?}"
            );

            assert_eq!(std::fs::read(&path).unwrap(), before_bytes);
            assert_eq!(before_entries(), entries);
        }
    }

    #[cfg(unix)]
    #[test]
    fn check_handles_double_slash_unix_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = library_db(&dir);
        let (store, _) = create_on_disk(&path).unwrap();
        let library_id = store.library_id();
        store.close().unwrap();

        let doubled = PathBuf::from(format!("/{}", path.display()));
        assert!(doubled.to_str().unwrap().starts_with("//"));
        let meta = LibraryStore::check(&doubled, id(0x11)).unwrap();
        assert_eq!(meta.library_id, library_id);
        assert!(!dir.path().join("library.db-wal").exists());
        assert!(!dir.path().join("library.db-shm").exists());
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
        tamper_file(
            &path,
            "DROP TRIGGER schema_migration_no_delete; DELETE FROM schema_migration",
        );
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
                "INSERT INTO schema_migration
                 VALUES ({future}, '{future:04}_from_the_future', zeroblob(32), 0)"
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
    fn library_with_newer_derived_or_normalizer_version_is_rejected() {
        for (column, current) in [
            ("derived_schema_version", DERIVED_SCHEMA_VERSION),
            ("normalizer_version", NORMALIZER_VERSION),
        ] {
            let dir = tempfile::TempDir::new().unwrap();
            let path = library_db(&dir);
            create_on_disk(&path).unwrap().0.close().unwrap();
            let future = current + 1;
            tamper_file(
                &path,
                &format!("UPDATE library_meta SET {column} = {future} WHERE id = 1"),
            );
            tamper_file(&path, "PRAGMA journal_mode = DELETE");
            let before = std::fs::read(&path).unwrap();
            let refused = open_on_disk(&path, id(0x11));
            assert!(
                matches!(
                    refused,
                    Err(Error::NewerSchema { found, known }) if (found, known) == (future, current)
                ),
                "{column}: {refused:?}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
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

            let req = request("test.touch", Some(command(0xd1, "x")))
                .scoped(WriteScope::NonCatalog, InvalidationSet::METADATA);
            let written = store
                .write(req, |write| {
                    write.touch(InvalidationSet::RATINGS);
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
                    catalog_revision: 0,
                    projected_catalog_revision: 0,
                    method: "test.touch",
                    touched: InvalidationSet::METADATA | InvalidationSet::RATINGS,
                    search_invalidated: true,
                }]
            );

            // Replaying the same command writes nothing and reports empty invalidations.
            let replay = store.write(req, |_| unreachable!()).unwrap();
            assert!(replay.replayed);
            assert_eq!(replay.touched, InvalidationSet::NONE);
            assert_eq!(observed.lock().unwrap().len(), 1);

            // A caller can explicitly invalidate every visible domain.
            let broad = store
                .write(
                    request("test.broad", None)
                        .scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE),
                    set("all"),
                )
                .unwrap();
            assert_eq!(broad.touched, InvalidationSet::ALL_VISIBLE);

            let scoped =
                request("test.silent", None).scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
            let silent = store.write(scoped, set("quiet")).unwrap();
            assert_eq!(silent.touched, InvalidationSet::NONE);
            assert_eq!(
                observed.lock().unwrap().last(),
                Some(&Committed {
                    revision: 4,
                    catalog_revision: 0,
                    projected_catalog_revision: 0,
                    method: "test.silent",
                    touched: InvalidationSet::NONE,
                    search_invalidated: true,
                })
            );
        }

        #[test]
        fn hook_panic_returns_committed_write_without_command() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            store.on_commit(Arc::new(|_| panic!("simulated commit hook panic")));

            let scoped =
                request("test.no_cmd", None).scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
            let written = store
                .write(scoped, |write| {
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
            let written = store
                .write(
                    req.scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE),
                    set("durable-cmd"),
                )
                .unwrap();
            assert_eq!(written.revision, 2);
            assert!(!written.replayed);
            assert_eq!(settings(&store), ["durable-cmd|2"]);

            // Retrying the same command replays its receipt without re-running work.
            let replay = store
                .write(
                    req.scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE),
                    |_| unreachable!(),
                )
                .unwrap();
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

            let scoped = request("test.panic", Some(command(0xd2, "p")))
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
            let panicked = store.write(scoped, |write| {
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
                    request("test.after", Some(command(0xd3, "ok")))
                        .scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE),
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
            store.on_history_input_change(Arc::new(move |write, _| {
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
            let scoped =
                request("test.plain", None).scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
            let plain = store
                .write(scoped, |write| {
                    write.touch(InvalidationSet::RATINGS);
                    set("plain")(write)
                })
                .unwrap();
            assert_eq!(plain.revision, 2);
            assert_eq!(plain.touched, InvalidationSet::RATINGS);
            assert_eq!(history_rev(), 0);
            assert!(hook_revs.lock().unwrap().is_empty());

            // A write that marks history inputs advances `history_input_revision`, runs the
            // hook inside the transaction, and merges any domains the hook touches.
            let scoped =
                request("test.catalog", None).scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
            let changed = store
                .write(scoped, |write| {
                    write.touch(InvalidationSet::METADATA);
                    write.history_input_changed.set(true);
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
            store.on_history_input_change(Arc::new(|_, _| Err(Error::Invalid("hook failed"))));
            let scoped = request("test.fail", None)
                .scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE);
            let failed = store.write(scoped, |write| {
                write.history_input_changed.set(true);
                set("rolled_back")(write)
            });
            assert!(matches!(failed, Err(Error::Invalid("hook failed"))));
            assert_eq!(store.meta().unwrap().revision, 3);
            assert_eq!(history_rev(), 3);
        }
    }

    mod catalog_projection {
        use rusqlite::ErrorCode;

        use super::*;

        fn assert_auth_denied(result: rusqlite::Result<usize>, context: &str) {
            let err = result.expect_err(&format!("{context} should be denied"));
            assert_eq!(
                err.sqlite_error_code(),
                Some(ErrorCode::AuthorizationForStatementDenied),
                "{context}: expected AuthorizationForStatementDenied, got {err:?}"
            );
        }

        fn insert_stmt_for(conn: &Connection, table: &str) -> String {
            let mut stmt = conn
                .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
                .unwrap();
            let cols: Vec<String> = stmt
                .query_map([], sql_row::scalar::<String>)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let placeholders = vec!["NULL"; cols.len()].join(", ");
            format!("INSERT INTO \"{table}\" VALUES ({placeholders})")
        }

        fn update_stmt_for(conn: &Connection, table: &str) -> String {
            let col: String = conn
                .query_row(
                    &format!("SELECT name FROM pragma_table_info('{table}') LIMIT 1"),
                    [],
                    sql_row::scalar,
                )
                .unwrap();
            format!("UPDATE \"{table}\" SET \"{col}\" = \"{col}\" WHERE 0")
        }

        #[test]
        fn authorizer_blocks_every_durable_and_history_table_and_allows_derived_catalog() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            // Warm the writer's prepared statement cache with a durable write
            // BEFORE installing the catalog authorizer so we prove cache flush
            // blocks cached durable statements too.
            let scoped = request("test.warm_cache", None)
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
            store
                .write(scoped, |write| {
                    write
                        .connection()
                        .prepare_cached(
                            "INSERT INTO library_setting (key, value_json, rev)
                             VALUES (?1, '1', ?2)",
                        )?
                        .execute(("warm", write.rev()))?;
                    write.advance_catalog_revision();
                    Ok("{}".to_owned())
                })
                .unwrap();

            // Build INSERT / UPDATE probe statements before entering the
            // authorizer (since the authorizer also denies pragma_table_info).
            let probes: Vec<(&'static str, LibraryTableRole, String, String)> = store
                .read(|conn| {
                    Ok(crate::LIBRARY_TABLES
                        .iter()
                        .filter(|entry| entry.role != LibraryTableRole::DerivedCatalog)
                        .map(|entry| {
                            (
                                entry.name,
                                entry.role,
                                insert_stmt_for(conn, entry.name),
                                update_stmt_for(conn, entry.name),
                            )
                        })
                        .collect())
                })
                .unwrap();

            let commit = store
                .commit_catalog_projection(
                    request("catalog.project", None),
                    2,
                    vec!["artist", "recording", "release_group", "release", "track"],
                    None,
                    move |projection, allocated| {
                        let rev = projection.rev();

                        // Pre-cached durable INSERT must be denied by the authorizer.
                        let cached = projection
                            .prepare_cached(
                                "INSERT INTO library_setting (key, value_json, rev)
                                 VALUES (?1, '1', ?2)",
                            )
                            .and_then(|mut s| s.execute(("bypass", rev)));
                        assert_auth_denied(cached, "cached INSERT into library_setting");

                        // Every durable and derived_history table in LIBRARY_TABLES must
                        // reject INSERT, UPDATE, and DELETE.
                        let mut durable_checked = 0usize;
                        let mut history_checked = 0usize;
                        for (name, role, ins, upd) in &probes {
                            if role.is_durable() {
                                durable_checked += 1;
                            } else {
                                history_checked += 1;
                            }
                            assert_auth_denied(
                                projection.execute(ins, []),
                                &format!("INSERT {name}"),
                            );
                            assert_auth_denied(
                                projection.execute(upd, []),
                                &format!("UPDATE {name}"),
                            );
                            assert_auth_denied(
                                projection.execute(&format!("DELETE FROM \"{name}\" WHERE 0"), []),
                                &format!("DELETE {name}"),
                            );
                        }
                        assert_eq!(
                            durable_checked, 49,
                            "checked {durable_checked} durable tables"
                        );
                        assert_eq!(
                            history_checked, 7,
                            "checked {history_checked} history tables"
                        );

                        // PRAGMA, ATTACH, DDL, and savepoints are denied.
                        assert_auth_denied(
                            projection.execute("PRAGMA foreign_keys = OFF", []),
                            "PRAGMA foreign_keys",
                        );
                        assert_auth_denied(
                            projection.execute("ATTACH DATABASE ':memory:' AS extra", []),
                            "ATTACH DATABASE",
                        );
                        assert_auth_denied(
                            projection.execute("CREATE TABLE rogue (id INTEGER)", []),
                            "CREATE TABLE",
                        );
                        assert_auth_denied(
                            projection.execute("DROP TRIGGER schema_migration_no_delete", []),
                            "DROP TRIGGER",
                        );
                        assert_auth_denied(projection.execute("SAVEPOINT sneaky", []), "SAVEPOINT");

                        // Writes to derived_catalog tables and search_text succeed.
                        let [art, rec, rg, rel, ta] = [
                            allocated[0],
                            allocated[1],
                            allocated[2],
                            allocated[3],
                            allocated[4],
                        ];
                        projection
                            .execute(
                                "INSERT INTO artist
                                   (id, public_uuid, display_name, display_sort_name,
                                    match_name, rev)
                                 VALUES (?1, ?2, 'Band', 'Band', 'band', ?3)",
                                (art.id, art.public_id.as_bytes(), rev),
                            )
                            .expect("INSERT artist");
                        projection
                            .execute(
                                "INSERT INTO artist_credit (display_text, rev) VALUES ('Band', ?1)",
                                [rev],
                            )
                            .expect("INSERT artist_credit");
                        let credit_id = projection.last_insert_rowid();
                        projection
                            .execute(
                                "INSERT INTO artist_credit_name
                                   (artist_credit_id, position, artist_id, credited_name,
                                    join_phrase, rev)
                                 VALUES (?1, 0, ?2, 'Band', '', ?3)",
                                (credit_id, art.id, rev),
                            )
                            .expect("INSERT artist_credit_name");
                        projection
                            .execute(
                                "INSERT INTO recording
                                   (id, public_uuid, display_title, display_artist_credit_id, rev)
                                 VALUES (?1, ?2, 'Song', ?3, ?4)",
                                (rec.id, rec.public_id.as_bytes(), credit_id, rev),
                            )
                            .expect("INSERT recording");
                        projection
                            .execute(
                                "INSERT INTO release_group
                                   (id, public_uuid, display_primary_type, rev)
                                 VALUES (?1, ?2, 'album', ?3)",
                                (rg.id, rg.public_id.as_bytes(), rev),
                            )
                            .expect("INSERT release_group");
                        projection
                            .execute(
                                "INSERT INTO release
                                   (id, public_uuid, release_group_id, display_title,
                                    display_artist_credit_id, rev)
                                 VALUES (?1, ?2, ?3, 'Album', ?4, ?5)",
                                (rel.id, rel.public_id.as_bytes(), rg.id, credit_id, rev),
                            )
                            .expect("INSERT release");
                        projection
                            .execute(
                                "INSERT INTO track
                                   (id, public_uuid, recording_id, release_id, display_title,
                                    display_artist_credit_id, rev)
                                 VALUES (?1, ?2, ?3, ?4, 'Song', ?5, ?6)",
                                (
                                    ta.id,
                                    ta.public_id.as_bytes(),
                                    rec.id,
                                    rel.id,
                                    credit_id,
                                    rev,
                                ),
                            )
                            .expect("INSERT track");
                        projection
                            .execute(
                                "INSERT INTO search_text (rowid, title, artist, album)
                                 VALUES (?1, 'song', 'band', 'album')",
                                [ta.id],
                            )
                            .expect("INSERT search_text");
                        projection
                            .execute("DELETE FROM search_text WHERE rowid = ?1", [ta.id])
                            .expect("DELETE search_text");
                        projection
                            .execute(
                                "INSERT INTO search_text (rowid, title, artist, album)
                                 VALUES (?1, 'song', 'band', 'album')",
                                [ta.id],
                            )
                            .expect("re-INSERT search_text");
                        projection
                            .execute("DELETE FROM entity_successor", [])
                            .expect("DELETE entity_successor");
                        projection
                            .execute("DELETE FROM source_item_facts WHERE 0", [])
                            .expect("DELETE source_item_facts");

                        Ok((
                            ta.id,
                            CatalogDurableDelta {
                                touched: InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA,
                                result_json: "{}".to_owned(),
                                ..CatalogDurableDelta::default()
                            },
                        ))
                    },
                )
                .unwrap();

            assert_eq!(commit.projected_catalog_revision, 2);
            assert_eq!(commit.written.revision, 3);
            assert_eq!(commit.written.catalog_revision, 2);
            assert_eq!(catalog_watermarks(&store), (2, 2));
        }

        fn catalog_watermarks(store: &LibraryStore) -> (i64, i64) {
            store
                .read(|conn| {
                    let cat: i64 = conn.query_row(
                        "SELECT catalog_revision FROM library_meta WHERE id = 1",
                        [],
                        sql_row::scalar,
                    )?;
                    let proj: i64 = conn.query_row(
                        "SELECT projected_catalog_revision FROM library_meta WHERE id = 1",
                        [],
                        sql_row::scalar,
                    )?;
                    Ok((cat, proj))
                })
                .unwrap()
        }

        #[test]
        fn authorizer_cleans_up_after_error_and_panic() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            let scoped = request("test.bump", None)
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
            store
                .write(scoped, |write| {
                    write.advance_catalog_revision();
                    set("a")(write)
                })
                .unwrap();

            // Error path clears authorizer and rolls back.
            let failed = store.commit_catalog_projection(
                request("catalog.project", None),
                2,
                vec!["artist"],
                None,
                |_, _| -> Result<((), CatalogDurableDelta), Error> { Err(Error::FailPoint) },
            );
            assert!(matches!(failed, Err(Error::FailPoint)));
            assert_eq!(catalog_watermarks(&store).1, 0);

            // Durable write works right after projection error.
            let after_err = store
                .write(
                    request("test.ok", None)
                        .scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE),
                    set("b"),
                )
                .unwrap();
            assert_eq!(after_err.revision, 3);

            // Panic path clears authorizer, rolls back, and keeps writer alive.
            let panicked = store.commit_catalog_projection(
                request("catalog.project", None),
                2,
                vec!["artist"],
                None,
                |_, _| -> Result<((), CatalogDurableDelta), Error> {
                    panic!("simulated catalog projection panic")
                },
            );
            assert!(matches!(panicked, Err(Error::WriterPanicked)));
            assert_eq!(catalog_watermarks(&store).1, 0);

            // Durable write works right after projection panic.
            let after_panic = store
                .write(
                    request("test.ok2", None)
                        .scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE),
                    set("c"),
                )
                .unwrap();
            assert_eq!(after_panic.revision, 4);
            assert_eq!(settings(&store), ["a|2", "b|3", "c|4"]);
        }

        #[test]
        fn plan_stale_tracks_catalog_revision_not_library_revision() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));

            // Catalog-affecting durable write bumps catalog_revision to 2.
            let scoped = request("scan.step", None)
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
            let cat = store
                .write(scoped, |write| {
                    write.advance_catalog_revision();
                    set("scan")(write)
                })
                .unwrap();
            assert_eq!(cat.revision, 2);
            assert_eq!(cat.catalog_revision, 2);

            // Non-catalog write (e.g. incoming listen) advances rev to 3, leaving
            // catalog_revision at 2.
            let listen = store
                .write(
                    request("history.ingest", None)
                        .scoped(WriteScope::NonCatalog, InvalidationSet::ALL_VISIBLE),
                    set("listen"),
                )
                .unwrap();
            assert_eq!(listen.revision, 3);
            assert_eq!(listen.catalog_revision, 2);

            // Projection planned at catalog_revision = 2 still commits despite rev = 3.
            let ok = store
                .commit_catalog_projection(
                    request("catalog.project", None),
                    2,
                    Vec::new(),
                    None,
                    |_, _| Ok(((), CatalogDurableDelta::default())),
                )
                .unwrap();
            assert_eq!(ok.written.revision, 4);
            assert_eq!(ok.projected_catalog_revision, 2);

            // A newer catalog write advances catalog_revision to 5.
            let scoped = request("curation.confirm", None)
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
            let cat2 = store
                .write(scoped, |write| {
                    write.advance_catalog_revision();
                    set("confirm")(write)
                })
                .unwrap();
            assert_eq!(cat2.catalog_revision, 5);

            // A stale projection expecting catalog_revision = 2 fails with PlanStale
            // and consumes no revision.
            let stale = store.commit_catalog_projection(
                request("catalog.project", None),
                2,
                Vec::new(),
                None,
                |_, _| Ok(((), CatalogDurableDelta::default())),
            );
            assert!(matches!(stale, Err(Error::PlanStale)));
            let meta = store.meta().unwrap();
            assert_eq!(meta.revision, 5);
            assert_eq!(catalog_watermarks(&store), (5, 2));
        }

        #[test]
        fn history_projection_authorizer_permits_only_derived_history() {
            let store = in_memory(&Arc::new(FixedClock::at(T0)));
            store
                .start_history_rebuild(request("history.rebuild.start", None), None)
                .unwrap();

            let probes: Vec<(&'static str, LibraryTableRole, String, String)> = store
                .read(|conn| {
                    Ok(crate::LIBRARY_TABLES
                        .iter()
                        .filter(|entry| entry.role != LibraryTableRole::DerivedHistory)
                        .map(|entry| {
                            (
                                entry.name,
                                entry.role,
                                insert_stmt_for(conn, entry.name),
                                update_stmt_for(conn, entry.name),
                            )
                        })
                        .collect())
                })
                .unwrap();

            store
                .commit_history_projection(
                    request("history.rebuild.finish", None),
                    true,
                    InvalidationSet::STATS,
                    move |projection| {
                        let conn = projection.connection();
                        let mut durable_checked = 0usize;
                        let mut catalog_checked = 0usize;
                        for (name, role, ins, upd) in &probes {
                            if role.is_durable() {
                                durable_checked += 1;
                            } else {
                                catalog_checked += 1;
                            }
                            assert_auth_denied(conn.execute(ins, []), &format!("INSERT {name}"));
                            assert_auth_denied(conn.execute(upd, []), &format!("UPDATE {name}"));
                            assert_auth_denied(
                                conn.execute(&format!("DELETE FROM \"{name}\" WHERE 0"), []),
                                &format!("DELETE {name}"),
                            );
                        }
                        assert_eq!(durable_checked, 49);
                        assert_eq!(catalog_checked, 10);
                        assert_auth_denied(
                            conn.execute("PRAGMA foreign_keys = OFF", []),
                            "PRAGMA foreign_keys",
                        );
                        conn.execute("UPDATE track SET plays = 0, rev = 0 WHERE 0", [])
                            .expect("UPDATE track.plays/rev");
                        conn.execute("UPDATE release SET plays = 0, rev = 0 WHERE 0", [])
                            .expect("UPDATE release.plays/rev");
                        conn.execute("DELETE FROM play_event WHERE 0", [])
                            .expect("DELETE play_event");
                        Ok("{}".to_owned())
                    },
                )
                .unwrap();

            let pending: bool = store
                .read(|conn| {
                    Ok(conn.query_row(
                        "SELECT history_rebuild_pending FROM library_meta WHERE id = 1",
                        [],
                        sql_row::scalar,
                    )?)
                })
                .unwrap();
            assert!(!pending);
        }

        #[test]
        fn opening_a_library_on_disk_populates_sqlite_stat1() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("library.db");
            let (store, _) = create_on_disk(&path).unwrap();
            store.close().unwrap();

            // Clear any sqlite_stat1 entries written on close so we prove
            // `LibraryStore::open` itself populates planner statistics.
            let raw = Connection::open(&path).unwrap();
            let _ = raw.execute("DELETE FROM sqlite_stat1", []);
            drop(raw);

            let reopened = open_on_disk(&path, id(0x11)).unwrap();
            let stat_rows: i64 = reopened
                .read(|conn| {
                    Ok(conn.query_row("SELECT count(*) FROM sqlite_stat1", [], sql_row::scalar)?)
                })
                .unwrap();
            assert!(
                stat_rows > 0,
                "LibraryStore::open should populate sqlite_stat1 via PRAGMA optimize = 0x10012"
            );
            let writer_cache_size: i64 = reopened
                .writer
                .call(|conn| Ok(conn.pragma_query_value(None, "cache_size", sql_row::scalar)?))
                .unwrap();
            assert_eq!(
                writer_cache_size, -65_536,
                "writer cache_size should be restored after startup optimize"
            );
            reopened.close().unwrap();
        }

        sql_row! {
            struct SnapshotRow {
                library_uuid: [u8; 16],
                hub_epoch: i64,
                rev: i64,
                history_input_revision: i64,
                projected_catalog_revision: i64,
            }
        }

        fn search_stamp(store: &LibraryStore) -> (SearchIndexStamp, bool) {
            let row = store
                .read(|conn| {
                    SnapshotRow::query_one(conn, "FROM library_meta WHERE id = 1", [])
                        .map_err(Error::from)
                })
                .unwrap();
            store.search_cache().stamp_for_snapshot(SearchSnapshotMeta {
                library_uuid: row.library_uuid,
                hub_epoch: row.hub_epoch,
                rev: row.rev,
                history_input_revision: row.history_input_revision,
                projected_catalog_revision: row.projected_catalog_revision,
            })
        }

        /// A write that leaves the search index alone.
        fn write_unmarked(store: &LibraryStore) {
            let scoped = request("test.unmarked", None)
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
                .search_when_marked();
            store.write(scoped, |_| Ok(String::new())).unwrap();
        }

        /// A write whose COMMIT itself fails, on a deferred foreign key.
        fn fail_commit(store: &LibraryStore) {
            let failed = store.write(
                request("test.fail_commit", None)
                    .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
                |write| {
                    write.connection().execute_batch(
                        "PRAGMA defer_foreign_keys = ON;
                         INSERT INTO history_endpoint (public_uuid, kind, server_id, name, rev)
                         VALUES (zeroblob(16), 'service', 999, 'nowhere', 1);",
                    )?;
                    Ok(String::new())
                },
            );
            assert!(matches!(failed, Err(Error::Sqlite(_))), "{failed:?}");
        }

        #[test]
        fn failed_commit_leaves_later_searches_cached() {
            let dir = tempfile::tempdir().unwrap();
            let (store, _) = create_on_disk(&dir.path().join("library.db")).unwrap();
            fail_commit(&store);
            let after_failure = search_stamp(&store);
            assert!(matches!(
                after_failure,
                (SearchIndexStamp::Tracked { .. }, true)
            ));
            write_unmarked(&store);
            write_unmarked(&store);
            assert_eq!(search_stamp(&store), after_failure);
            store.close().unwrap();
        }

        #[test]
        fn external_write_invalidates_search_from_next_write_on() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("library.db");
            let (store, _) = create_on_disk(&path).unwrap();
            for commit_fails_first in [false, true] {
                write_unmarked(&store);
                let before = search_stamp(&store);
                if commit_fails_first {
                    fail_commit(&store);
                }
                let raw = Connection::open(&path).unwrap();
                raw.execute("UPDATE library_meta SET rev = rev + 1 WHERE id = 1", [])
                    .unwrap();
                drop(raw);
                let external = search_stamp(&store);
                assert!(matches!(external.0, SearchIndexStamp::External { .. }));

                // The store's own write says nothing of search, but finds a
                // revision it did not make.
                write_unmarked(&store);
                let after = search_stamp(&store);
                assert!(matches!(after, (SearchIndexStamp::Tracked { .. }, true)));
                assert_ne!(after.0, before.0, "fails first: {commit_fails_first}");
            }
            store.close().unwrap();
        }

        #[test]
        fn search_cache_recovers_after_panicking_build() {
            let slot = SearchCacheSlot::default();
            let stamp = SearchIndexStamp::External {
                library_uuid: [7u8; 16],
                hub_epoch: 1,
                rev: 1,
                history_input_revision: 0,
                projected_catalog_revision: 0,
            };
            let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let turn = slot.build_turn().unwrap();
                let _ = slot.get_or_build::<u64, _>(1, stamp, true, Some(turn), || {
                    panic!("simulated search index build panic");
                });
            }));
            assert!(panicked.is_err());

            // The panic gave its turn up, so the next search builds cleanly.
            let turn = slot.build_turn().unwrap();
            let built = slot.get_or_build(1, stamp, true, Some(turn), || Ok(42u64));
            assert_eq!(built.unwrap().as_deref(), Some(&42));
            let cached = slot.get_or_build::<u64, _>(1, stamp, true, None, || {
                panic!("cached value should be reused without rebuilding");
            });
            assert_eq!(cached.unwrap().as_deref(), Some(&42));
        }

        #[test]
        fn search_cache_single_flight_waits_for_inflight_warm_build() {
            let slot = SearchCacheSlot::default();
            let stamp = SearchIndexStamp::External {
                library_uuid: [9u8; 16],
                hub_epoch: 1,
                rev: 5,
                history_input_revision: 5,
                projected_catalog_revision: 1,
            };
            let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
            let slot_ref = &slot;
            std::thread::scope(|scope| {
                let warm = scope.spawn(move || {
                    let turn = slot_ref.build_turn().unwrap();
                    slot_ref
                        .warm_if_stale(1, stamp, true, turn, || {
                            entered_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                            Ok(99u64)
                        })
                        .unwrap()
                });
                entered_rx.recv().unwrap();

                // A reader during the warm build is told to wait its turn, and
                // then reuses the result without a second build.
                let rebuilt = || -> Result<u64, Error> {
                    panic!("reader must reuse in-flight warm build instead of rebuilding");
                };
                let early = slot.get_or_build(1, stamp, true, None, rebuilt);
                assert_eq!(early.unwrap(), None);
                let reader = scope.spawn(move || {
                    let turn = slot_ref.build_turn().unwrap();
                    slot_ref.get_or_build(1, stamp, true, Some(turn), rebuilt)
                });
                release_tx.send(()).unwrap();

                assert!(warm.join().unwrap());
                assert_eq!(reader.join().unwrap().unwrap().as_deref(), Some(&99));
            });
            assert_eq!(slot.build_count(), 1);
        }
    }
}
