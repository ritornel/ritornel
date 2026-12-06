//! Transitional newtype wrappers over [`ritornel_store::ServerStore`] and
//! [`ritornel_store::LibraryStore`] so subsystem modules still inside
//! `ritornel-engine` can attach inherent `impl` blocks while delegating core
//! storage operations to `ritornel-store`.

#[cfg(feature = "transcode")]
use std::collections::HashMap;
use std::ops::Deref;
use std::path::Path;
#[cfg(feature = "transcode")]
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(feature = "portable-sync")]
use std::sync::Mutex;

use crate::{Clock, Entropy, Error, Id, LibraryMeta, ServerIdentity, WriteRequest, Written};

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
        ))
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

    /// The copy of an appearance on `server` to send in `profile`, by
    /// [`ritornel_transcode::choose_source`], with what the scan recorded of
    /// it. A copy whose file is not there now is passed over, and no file is
    /// opened.
    #[cfg(feature = "transcode")]
    pub fn transcode_master(
        &self,
        appearance: Id,
        server: Id,
        roots: &HashMap<String, PathBuf>,
        profile: crate::transcode::Profile,
        accepts: impl Fn(crate::transcode::Codec) -> bool,
    ) -> Result<crate::transcode::MasterChoice, Error> {
        use crate::transcode::{
            AudioAsset, Master, MasterChoice, SourceChoice, SourceCopy, choose_source,
        };
        let copies = ritornel_playback::ranked_copies(self, appearance, server)?;
        let mut found = Vec::new();
        for (candidate, copy) in copies {
            let Some(path) = copy.path(roots).filter(|path| path.is_file()) else {
                continue;
            };
            let revision = copy.revision_no();
            let (audio, codec, container, gain) = self.read(|db| {
                let (audio, codec) = db.query_row(
                    "SELECT hash_scheme, audio_hash, codec
                     FROM audio_asset WHERE public_uuid = ?1",
                    [copy.asset().as_bytes()],
                    |row| {
                        Ok((
                            AudioAsset {
                                scheme: row.get(0)?,
                                hash: row.get::<_, [u8; 32]>(1)?.into(),
                            },
                            row.get::<_, String>(2)?,
                        ))
                    },
                )?;
                let (row, container): (i64, Option<String>) = db.query_row(
                    "SELECT si.id, sr.container
                     FROM source_item si
                     JOIN source_item_revision sr ON sr.source_item_id = si.id
                     WHERE si.public_uuid = ?1 AND sr.revision_no = ?2",
                    (copy.source_item().as_bytes(), revision),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                Ok((
                    audio,
                    codec,
                    container,
                    crate::replay_gain::of_revision(db, row, revision)?,
                ))
            })?;
            found.push((
                candidate,
                codec,
                container,
                Master {
                    path,
                    asset: audio,
                    facts: copy.facts(),
                    gain,
                },
            ));
        }
        let copies: Vec<_> = found
            .iter()
            .map(|(candidate, codec, container, _)| SourceCopy {
                candidate,
                codec,
                container: container.as_deref(),
            })
            .collect();
        let master = |chosen: &ritornel_domain::selection::Candidate| {
            found
                .iter()
                .find(|(candidate, ..)| candidate == chosen)
                .map(|(.., master)| master.clone())
                .ok_or(Error::Corrupt("a master was chosen from no copy"))
        };
        match choose_source(&copies, profile, accepts).map_err(Error::Io)? {
            SourceChoice::PassThrough(c, codec) => Ok(MasterChoice::PassThrough(master(c)?, codec)),
            SourceChoice::Encode(chosen) => Ok(MasterChoice::Encode(master(chosen)?)),
            SourceChoice::Blocked(reason) => Ok(MasterChoice::Blocked(reason)),
        }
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
    pub fn create_in_memory(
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

    /// Closes the database cleanly: stops the resolver worker, drains the
    /// writer, checkpoints and truncates the WAL, and joins the writer thread.
    pub fn close(self) -> Result<(), Error> {
        self.0.close()
    }
}
