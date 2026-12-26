//! Transitional newtype wrappers over [`ritornel_store::ServerStore`] and
//! [`ritornel_store::LibraryStore`] so subsystem modules still inside
//! `ritornel-engine` can attach inherent `impl` blocks while delegating core
//! storage operations to `ritornel-store`.

use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
#[cfg(feature = "portable-sync")]
use std::sync::Mutex;

use crate::{
    Clock, Command, Entropy, Error, Id, LibraryMeta, ServerIdentity, WriteRequest, Written,
};

/// An open `server.db`, backed by [`ritornel_store::ServerStore`].
#[derive(Debug)]
pub struct ServerStore {
    inner: Arc<ritornel_store::ServerStore>,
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
            inner: Arc::new(inner),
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

    /// Returns a shared handle to the underlying [`ritornel_store::ServerStore`].
    pub fn inner_arc(&self) -> Arc<ritornel_store::ServerStore> {
        Arc::clone(&self.inner)
    }

    /// Closes the database cleanly: drains the writer, checkpoints and
    /// truncates the WAL, and joins the writer thread.
    pub fn close(self) -> Result<(), Error> {
        let inner =
            Arc::into_inner(self.inner).ok_or(Error::Invalid("server store is still in use"))?;
        inner.close()
    }
}

/// An open `library.db`, backed by [`ritornel_store::LibraryStore`] and its
/// resident `ResolverTask`.
#[derive(Debug)]
pub struct LibraryStore(ritornel_catalog::Catalog);

impl Deref for LibraryStore {
    type Target = ritornel_catalog::Catalog;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl LibraryStore {
    fn wrap(inner: ritornel_store::LibraryStore) -> Self {
        inner.on_history_input_change(Arc::new(ritornel_history::catalog_changed));
        Self(ritornel_catalog::Catalog::new(
            inner,
            |store, cancel| ritornel_history::History::new(store).match_library_with(cancel),
            ritornel_history::find_names_again,
            crate::credit_sources::ARTISTS,
        ))
    }

    /// Has covers looked for by suggested matches too, or not, which is so without this.
    #[must_use]
    pub fn with_suggested_covers(self, is_on: bool) -> Self {
        Self(self.0.with_suggested_covers(is_on))
    }

    /// Returns the underlying storage handle without catalog resolver hooks.
    pub fn store(&self) -> &ritornel_store::LibraryStore {
        &self.0
    }

    /// Accesses listening-history reads and writes over this library store.
    pub fn history(&self) -> ritornel_history::History<'_> {
        ritornel_history::History::new(self)
    }

    /// Convenience wrapper over [`ritornel_history::History::artist_history`]
    /// injecting this crate's `list::album_tiles` lookup.
    pub fn artist_history(
        &self,
        listener: Id,
        artist: Id,
        today: crate::Today,
    ) -> Result<Option<ritornel_contract::HistoryOf>, Error> {
        self.history()
            .artist_history(listener, artist, today, crate::list::album_tiles)
    }

    /// Convenience wrapper over [`ritornel_history::History::heard_artist_history`]
    /// injecting this crate's `list::album_tiles` lookup.
    pub fn heard_artist_history(
        &self,
        listener: Id,
        key: String,
        today: crate::Today,
    ) -> Result<Option<ritornel_contract::HistoryOf>, Error> {
        self.history()
            .heard_artist_history(listener, key, today, crate::list::album_tiles)
    }

    /// Creates the library in the file at `path`, with `server` as its hub,
    /// and opens it.
    pub fn create(
        path: &Path,
        server: &ServerIdentity,
        request: WriteRequest,
        receipt: impl FnOnce(&LibraryMeta) -> String + Send + 'static,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<(Self, Written), Error> {
        ritornel_store::LibraryStore::create(path, server, request, receipt, clock, entropy)
            .map(|(store, written)| (Self::wrap(store), written))
    }

    /// Creates a library in a new database in memory, for tests.
    #[cfg(test)]
    pub(crate) fn create_in_memory(
        server: &ServerIdentity,
        request: WriteRequest,
        receipt: impl FnOnce(&LibraryMeta) -> String + Send + 'static,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
    ) -> Result<(Self, Written), Error> {
        ritornel_store::LibraryStore::create_in_memory(server, request, receipt, clock, entropy)
            .map(|(store, written)| (Self::wrap(store), written))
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

    /// Reads the library at `path` without modifying it, checks that
    /// `server_id` may write it, and looks up `command`'s stored receipt.
    pub fn check_receipt(
        path: &Path,
        server_id: Id,
        command: &Command,
    ) -> Result<(LibraryMeta, Option<Written>), Error> {
        ritornel_store::LibraryStore::check_receipt(path, server_id, command)
    }

    /// Closes the database cleanly: stops the resolver worker, drains the
    /// writer, checkpoints and truncates the WAL, and joins the writer thread.
    pub fn close(self) -> Result<(), Error> {
        self.0.close()
    }
}
