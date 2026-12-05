//! Transitional newtype wrappers over [`ritornel_store::ServerStore`] and
//! [`ritornel_store::LibraryStore`] so subsystem modules still inside
//! `ritornel-engine` can attach inherent `impl` blocks while delegating core
//! storage operations to `ritornel-store`.

use std::ops::Deref;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::{Clock, Entropy, Error, Id, LibraryMeta, ServerIdentity, WriteRequest, Written};

/// An open `server.db`, backed by [`ritornel_store::ServerStore`].
#[derive(Debug)]
pub struct ServerStore {
    inner: ritornel_store::ServerStore,
    /// The next row ID for `queue_entry`, kept in memory so every player's
    /// entries draw unique row IDs during a run.
    pub(crate) next_entry_row: Mutex<i64>,
    /// Ephemeral per-target sync previews, display caches, and non-skip
    /// conflict choices (recomputed on demand; never stored in `server.db`).
    #[cfg(feature = "portable-sync")]
    pub(crate) sync_state: Mutex<crate::sync::SyncRuntimeState>,
    /// Serializes `choose_sync` validation and commit without holding
    /// `sync_state` across database writes.
    #[cfg(feature = "portable-sync")]
    pub(crate) choose_sync_lock: Mutex<()>,
    /// Serializes clean-eject finalization against sibling attach/forget
    /// cleanup so a reattaching device never receives a stale `ejected_at_ms`.
    #[cfg(feature = "portable-sync")]
    pub(crate) eject_transition: Mutex<()>,
}

impl Deref for ServerStore {
    type Target = ritornel_store::ServerStore;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl ServerStore {
    fn wrap(inner: ritornel_store::ServerStore) -> Self {
        Self {
            inner,
            next_entry_row: Mutex::new(1),
            #[cfg(feature = "portable-sync")]
            sync_state: Mutex::new(crate::sync::SyncRuntimeState::default()),
            #[cfg(feature = "portable-sync")]
            choose_sync_lock: Mutex::new(()),
            #[cfg(feature = "portable-sync")]
            eject_transition: Mutex::new(()),
        }
    }

    /// Opens the database at `path`, creating it if it is missing, and brings
    /// its schema up to date.
    pub fn open(
        path: &Path,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<Self, Error> {
        ritornel_store::ServerStore::open(path, clock, entropy).map(Self::wrap)
    }

    /// Opens an existing `server.db` at `path` only if it is already at the
    /// current schema version.
    pub fn open_existing(
        path: &Path,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<Self, Error> {
        ritornel_store::ServerStore::open_existing(path, clock, entropy).map(Self::wrap)
    }

    /// Opens a new, empty database in memory, for tests.
    pub fn open_in_memory(clock: Arc<dyn Clock>, entropy: Arc<dyn Entropy>) -> Result<Self, Error> {
        ritornel_store::ServerStore::open_in_memory(clock, entropy).map(Self::wrap)
    }

    /// Closes the database cleanly: drains the writer, checkpoints and
    /// truncates the WAL, and joins the writer thread.
    pub fn close(self) -> Result<(), Error> {
        self.inner.close()
    }

    /// Accesses server-side record-health reads and writes over this store.
    pub fn history(&self) -> ritornel_history::ServerHistory<'_> {
        ritornel_history::ServerHistory::new(&self.inner)
    }
}

/// An open `library.db`, backed by [`ritornel_store::LibraryStore`] and its
/// resident `ResolverTask`.
#[derive(Debug)]
pub struct LibraryStore {
    // Declared before `inner` so `Drop` shuts down the resolver worker before
    // the underlying SQLite handle closes.
    resolver: crate::resolver_task::ResolverHandle,
    inner: Arc<ritornel_store::LibraryStore>,
}

impl Deref for LibraryStore {
    type Target = ritornel_store::LibraryStore;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl LibraryStore {
    fn wrap(inner: ritornel_store::LibraryStore) -> Self {
        inner.on_history_input_change(Arc::new(ritornel_history::history_store::catalog_changed));
        let inner = Arc::new(inner);
        let resolver = crate::resolver_task::ResolverHandle::start(Arc::clone(&inner));
        Self { resolver, inner }
    }

    /// Accesses listening-history reads and writes over this library store.
    pub fn history(&self) -> ritornel_history::History<'_> {
        ritornel_history::History::new(&self.inner)
    }

    /// What an artist's page says of `listener`'s history with them, read
    /// `today`. `None` if the library has no such artist.
    pub fn artist_history(
        &self,
        listener: Id,
        artist: Id,
        today: crate::Today,
    ) -> Result<Option<ritornel_contract::HistoryOf>, Error> {
        self.history()
            .artist_history(listener, artist, today, crate::list::album_tiles)
    }

    /// What a page says of `listener`'s history with an artist heard by name.
    pub fn heard_artist_history(
        &self,
        listener: Id,
        key: String,
        today: crate::Today,
    ) -> Result<Option<ritornel_contract::HistoryOf>, Error> {
        self.history()
            .heard_artist_history(listener, key, today, crate::list::album_tiles)
    }

    pub(crate) fn resolver(&self) -> &crate::resolver_task::ResolverHandle {
        &self.resolver
    }

    /// Creates the library in the file at `path`, with `server` as its hub,
    /// and opens it.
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
        let (store, written) =
            ritornel_store::LibraryStore::create(path, server, request, receipt, clock, entropy)?;
        Ok((Self::wrap(store), written))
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
        let (store, written) = ritornel_store::LibraryStore::create_in_memory(
            server, request, receipt, clock, entropy,
        )?;
        Ok((Self::wrap(store), written))
    }

    /// Opens the library at `path` for the server `server_id` to write, and
    /// brings its schema up to date.
    pub fn open(
        path: &Path,
        server_id: Id,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<Self, Error> {
        ritornel_store::LibraryStore::open(path, server_id, clock, entropy).map(Self::wrap)
    }

    /// Reads the library at `path` without modifying it and checks that
    /// `server_id` may write it.
    pub fn check(path: &Path, server_id: Id) -> Result<LibraryMeta, Error> {
        ritornel_store::LibraryStore::check(path, server_id)
    }

    /// Closes the database cleanly: stops the resolver worker, drains the
    /// writer, checkpoints and truncates the WAL, and joins the writer thread.
    pub fn close(self) -> Result<(), Error> {
        self.resolver.shutdown();
        drop(self.resolver);
        match Arc::into_inner(self.inner) {
            Some(inner) => inner.close(),
            None => Err(Error::Io(std::io::Error::other(
                "library store still has active references",
            ))),
        }
    }
}
