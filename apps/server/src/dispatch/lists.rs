//! Stateless catalog list and locate calls, `media.token`, covers, and what
//! the server tells sessions after a library write. See "Large lists",
//! "Events and subscriptions" and "Media" in docs/internals/contract.md.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, Weak};

use ritornel_contract::methods::{
    self, CurationLookup, HistoryRebuild, LibrarySetRating, LibrarySetSettings, Method, SourcesAdd,
};
use ritornel_contract::{
    AlbumTile, AlbumsLocateParams, ArtistRow, ArtistsLocateParams, ErrorCode, Event, Id,
    LibraryChange, LibraryEvent, ListParams, Located, MediaToken, Page, RpcError, SongRow,
    TracksLocateParams,
};
use ritornel_engine::covers::{CoverError, Rendered};
use ritornel_engine::{Committed, LibraryStore, ListError, MAX_PAGE_ROWS};
use tracing::{debug, error};

use super::{Core, Stores, revision};
use crate::session::Session;

/// The largest cover a satellite takes from its hub.
const MAX_COVER_BYTES: usize = 16 << 20;

/// Why the server could not return a cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoCover {
    /// There is none.
    NotFound,
    /// The server is stopping or its hub could not serve the request.
    Unavailable,
    /// The cover could not be rendered.
    RenderFailed,
}

impl std::fmt::Display for NoCover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound => "no cover at this size",
            Self::Unavailable => "the cover is unavailable",
            Self::RenderFailed => "the cover could not be rendered",
        })
    }
}

impl std::error::Error for NoCover {}

/// The sessions a library write is told to, without holding the server.
#[derive(Debug, Default)]
pub(crate) struct Fanout {
    sessions: std::sync::Mutex<std::collections::HashMap<u64, Weak<Session>>>,
    /// What works out again what a sync of each device would do.
    #[cfg(feature = "portable-sync")]
    devices: Arc<crate::devices::Lines>,
}

impl Fanout {
    /// One that tells `devices` as well.
    #[cfg(feature = "portable-sync")]
    pub(super) fn telling(devices: Arc<crate::devices::Lines>) -> Self {
        Self {
            devices,
            ..Self::default()
        }
    }

    pub(crate) fn add(&self, session: &Arc<Session>) {
        self.lock().insert(session.id(), Arc::downgrade(session));
    }

    pub(crate) fn remove(&self, session: u64) {
        self.lock().remove(&session);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<u64, Weak<Session>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells every subscribed session that the library changed, carrying both
    /// `libraryRevision` and `catalogRevision` plus the kinds of changes.
    pub(crate) fn changed(&self, committed: Committed) {
        let library_revision = revision(committed.revision);
        let catalog_revision = revision(committed.projected_catalog_revision);
        let sessions: Vec<Arc<Session>> = self.lock().values().filter_map(Weak::upgrade).collect();
        // A write that says it changed nothing shown tells no one.
        let changed = if !committed.shown {
            Vec::new()
        } else if committed.method == ritornel_engine::CATALOG_PROJECT_METHOD {
            committed.touched.library_changes()
        } else {
            changes(committed.method)
        };
        if changed.is_empty() {
            return;
        }
        #[cfg(feature = "portable-sync")]
        self.devices.library_changed();
        for session in sessions {
            session.publish(Event::Library(LibraryEvent {
                library_revision,
                catalog_revision,
                changed: changed.clone(),
            }));
        }
    }
}

/// Whether a write changed artists' portraits and nothing else: an import
/// of a picture folder, asked for or on its own.
fn is_portraits(method: &str) -> bool {
    method == super::watch::IMPORT_PICTURES || method == super::watch::REFRESH_PICTURES
}

/// Whether a write came from device counter ingestion, which can change both
/// play counts and device loves.
fn is_counter_ingest(method: &str) -> bool {
    #[cfg(feature = "portable-sync")]
    {
        method == ritornel_engine::COUNTER_INGEST_METHOD
    }
    #[cfg(not(feature = "portable-sync"))]
    {
        let _ = method;
        false
    }
}

/// What kind of change a write made, by the method that made it: none, for
/// a write that changes nothing shown, which sends no event. Adding a
/// source adds a root and nothing in it. Taking in a listen and rebuilding
/// history change plays and nothing else, and importing portraits changes
/// what artists show. Any other write does not yet say, so it is taken as
/// every kind; a write of the resolver that moves a play with its file is
/// among those.
fn changes(method: &str) -> Vec<LibraryChange> {
    // Sidecars and lookups are evidence: nothing shown reads them.
    let evidence = [
        ritornel_engine::SIDECARS_METHOD,
        LibrarySetSettings::NAME,
        CurationLookup::NAME,
        // What is synced to a device is no part of the library shown (except
        // `devices.set` when changing `logClock` re-derives plays; otherwise
        // `change_sync_target` marks the write `nothing_shown`).
        #[cfg(feature = "portable-sync")]
        ritornel_engine::sync::SYNC_METHOD,
        methods::DevicesAddFolder::NAME,
        methods::DevicesForget::NAME,
    ];
    if evidence.contains(&method) {
        Vec::new()
    } else if method == SourcesAdd::NAME {
        vec![LibraryChange::Membership]
    } else if is_portraits(method) {
        vec![LibraryChange::Metadata]
    } else if is_counter_ingest(method) {
        vec![LibraryChange::Stats, LibraryChange::Ratings]
    } else if method == ritornel_engine::INGEST_METHOD
        || method == HistoryRebuild::NAME
        || method == methods::DevicesSet::NAME
    {
        vec![LibraryChange::Stats]
    } else if method == LibrarySetRating::NAME {
        vec![LibraryChange::Ratings]
    } else {
        LibraryChange::ALL.to_vec()
    }
}

/// Tells `fanout` of every write to `library` from now on.
pub(crate) fn hook(library: &LibraryStore, fanout: &Arc<Fanout>) {
    let fanout = Arc::clone(fanout);
    library.on_commit(Arc::new(move |committed| fanout.changed(committed)));
}

fn failed(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

pub(super) fn list_error(error: ListError) -> RpcError {
    match error {
        ListError::Invalid(why) => RpcError::new(ErrorCode::Invalid, why),
        ListError::PageTooLarge => RpcError::new(ErrorCode::Invalid, error.to_string())
            .with_detail("maxPageRows", MAX_PAGE_ROWS),
        ListError::NotFound(why) => RpcError::new(ErrorCode::NotFound, why),
        ListError::Unsupported(why) => RpcError::new(ErrorCode::Unsupported, why),
        ListError::Engine(error) => super::calls::in_library(error),
    }
}

impl Core {
    pub(super) fn artists_list(
        stores: &Stores,
        params: &ListParams,
    ) -> Result<Page<ArtistRow>, RpcError> {
        Self::library(stores, |library| {
            library.list_artists(params).map_err(list_error)
        })
    }

    pub(super) fn albums_list(
        stores: &Stores,
        params: &ListParams,
    ) -> Result<Page<AlbumTile>, RpcError> {
        Self::library(stores, |library| {
            library.list_albums(params).map_err(list_error)
        })
    }

    pub(super) fn tracks_list(
        stores: &Stores,
        params: &ListParams,
    ) -> Result<Page<SongRow>, RpcError> {
        Self::library(stores, |library| {
            library.list_tracks(params).map_err(list_error)
        })
    }

    pub(super) fn artists_locate(
        stores: &Stores,
        params: &ArtistsLocateParams,
    ) -> Result<Located, RpcError> {
        Self::library(stores, |library| {
            library.locate_artist(params).map_err(list_error)
        })
    }

    pub(super) fn albums_locate(
        stores: &Stores,
        params: &AlbumsLocateParams,
    ) -> Result<Located, RpcError> {
        Self::library(stores, |library| {
            library.locate_album(params).map_err(list_error)
        })
    }

    pub(super) fn tracks_locate(
        stores: &Stores,
        params: &TracksLocateParams,
    ) -> Result<Located, RpcError> {
        Self::library(stores, |library| {
            library.locate_track(params).map_err(list_error)
        })
    }

    pub(super) fn media_token(&self, session: &Session) -> Result<MediaToken, RpcError> {
        let token = self
            .media_tokens
            .of(session.id(), &*self.entropy)
            .map_err(failed)?;
        Ok(MediaToken {
            token: ritornel_contract::SecretString::new(token),
        })
    }

    /// Whether a media token presented on a media route is one a session
    /// holds. It compares in memory and reads nothing.
    pub(crate) fn media_accepts(&self, token: &str) -> bool {
        self.media_tokens.accepts(token)
    }

    /// The JPEG from the cache, the satellite's hub, or the local renderer.
    pub(crate) async fn cover(self: &Arc<Self>, art: Id, size: u32) -> Result<Vec<u8>, NoCover> {
        if !ritornel_contract::ART_SIZES.contains(&size) {
            return Err(NoCover::NotFound);
        }
        if let Ok(bytes) = tokio::fs::read(self.cover_path(art, size)).await {
            return Ok(bytes);
        }
        if let Some(uplink) = self.uplink() {
            return self.cover_from_hub(&uplink, art, size).await;
        }
        let (send, made) = tokio::sync::oneshot::channel();
        let worker = Arc::clone(self);
        // Dropping the request cancels work that is still in the queue.
        let _wanted = self.submit_cover(move || {
            let _ = send.send(worker.render_cover(art, size));
        });
        match made.await {
            Ok(Ok(rendered)) => Ok(rendered.bytes),
            Ok(Err(CoverError::NotFound | CoverError::BadSize)) => Err(NoCover::NotFound),
            Ok(Err(_)) => Err(NoCover::RenderFailed),
            Err(_) => Err(NoCover::Unavailable),
        }
    }

    /// The cover `art` at `size`, if the cache has it. Reading the file is
    /// the caller's: this only says where it is.
    pub(crate) fn cover_path(&self, art: Id, size: u32) -> std::path::PathBuf {
        self.covers.path(art, size)
    }

    /// On a satellite, the cover `art` at `size` from its hub, on a
    /// connection kept open from one cover to the next
    /// ([`Uplink::get_media`](crate::uplink::Uplink::get_media)). It is kept
    /// where [`cover_path`](Self::cover_path) says, beside the covers a hub
    /// would have made.
    pub(crate) async fn cover_from_hub(
        &self,
        uplink: &Arc<crate::uplink::Uplink>,
        art: Id,
        size: u32,
    ) -> Result<Vec<u8>, NoCover> {
        /// Tells the file of one fetch from another's, so that two of one
        /// cover never write the same file.
        static FETCH: AtomicU64 = AtomicU64::new(0);

        let path = format!(
            "{}/{}/{size}",
            ritornel_contract::route::ART,
            ritornel_contract::ImageId::from(art)
        );
        let answer = uplink
            .get_media(&path, MAX_COVER_BYTES)
            .await
            .map_err(|_| NoCover::Unavailable)?;
        match answer.status {
            200 => {}
            404 => return Err(NoCover::NotFound),
            _ => return Err(NoCover::Unavailable),
        }
        let body = answer.body.clone();
        let cached = self.cover_path(art, size);
        let uplink = Arc::clone(uplink);
        // Written beside it and moved into place, so a reader never finds
        // half a cover, and only while the link it came through holds:
        // unlinking lets go of every cover kept.
        let kept = tokio::task::spawn_blocking(move || {
            uplink.while_linked(|| {
                if let Some(folder) = cached.parent() {
                    std::fs::create_dir_all(folder)?;
                }
                let fetch = FETCH.fetch_add(1, Ordering::Relaxed);
                let part = cached.with_extension(format!("{fetch}.part"));
                std::fs::write(&part, body)?;
                std::fs::rename(&part, &cached).inspect_err(|_| {
                    let _ = std::fs::remove_file(&part);
                })
            })
        })
        .await;
        if !matches!(kept, Ok(Some(Ok(())))) {
            debug!("a cover from the hub could not be kept");
        }
        Ok(answer.body)
    }

    /// Makes the cover `art` at `size`. It reads the database, a file and
    /// works the processor, so it runs on a cover thread.
    fn render_cover(&self, art: Id, size: u32) -> Result<Rendered, CoverError> {
        // Another request may have made it while this one waited.
        if let Some(bytes) = self.covers.cached(art, size) {
            return Ok(Rendered {
                bytes,
                timings: Default::default(),
            });
        }
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let Some(stores) = stores.as_ref() else {
            return Err(CoverError::Failed("the server is stopping".to_owned()));
        };
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(library) = library.as_ref() else {
            return Err(CoverError::NotFound);
        };
        let rendered = self.covers.render(library, &stores.server, art, size);
        match &rendered {
            Ok(rendered) => debug!(
                art = %art,
                size,
                bytes = rendered.bytes.len(),
                lookup_us = rendered.timings.lookup_us,
                read_us = rendered.timings.read_us,
                decode_us = rendered.timings.decode_us,
                resize_us = rendered.timings.resize_us,
                store_us = rendered.timings.store_us,
                "made a cover"
            ),
            Err(CoverError::NotFound | CoverError::BadSize) => {}
            Err(failed) => error!(art = %art, size, error = %failed, "a cover could not be made"),
        }
        rendered
    }

    /// Submits work to the cover threads, newest first.
    pub(crate) fn submit_cover(
        &self,
        work: impl FnOnce() + Send + 'static,
    ) -> crate::media::CancelOnDrop {
        self.cover_pool.submit(work)
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{Frame, LibraryChange, Notification, Topic};

    use super::*;
    use crate::session::SessionGrant;

    fn watching() -> (Arc<Session>, Fanout) {
        let session = Arc::new(Session::new(1, SessionGrant::OWNER));
        session.subscribe(&[Topic::Library]);
        let fanout = Fanout::default();
        fanout.add(&session);
        (session, fanout)
    }

    fn told(session: &Session) -> Vec<LibraryEvent> {
        let mut library = Vec::new();
        for frame in session.drain() {
            let Frame::Notification(Notification { params, .. }) = frame else {
                continue;
            };
            if let Ok(Event::Library(event)) = serde_json::from_value(params.unwrap()) {
                library.push(event);
            }
        }
        library
    }

    #[test]
    fn listen_and_rating_write_tell_library_subscribers_stats_or_ratings() {
        let (session, fanout) = watching();
        for (method, expected) in [
            (ritornel_engine::INGEST_METHOD, LibraryChange::Stats),
            (
                ritornel_contract::methods::LibrarySetRating::NAME,
                LibraryChange::Ratings,
            ),
            (
                ritornel_contract::methods::HistoryRebuild::NAME,
                LibraryChange::Stats,
            ),
        ] {
            fanout.changed(Committed {
                revision: 9,
                catalog_revision: 0,
                projected_catalog_revision: 0,
                method,
                shown: true,
                touched: ritornel_engine::InvalidationSet::NONE,
            });
            let library = told(&session);
            assert_eq!(library.len(), 1);
            assert_eq!(library[0].changed, [expected]);
        }
    }

    #[test]
    fn evidence_written_for_corrections_tells_no_one() {
        let (session, fanout) = watching();
        fanout.changed(Committed {
            revision: 9,
            catalog_revision: 0,
            projected_catalog_revision: 0,
            method: ritornel_engine::SIDECARS_METHOD,
            shown: true,
            touched: ritornel_engine::InvalidationSet::NONE,
        });
        assert!(told(&session).is_empty());
    }

    #[test]
    fn portrait_import_tells_library_subscribers_metadata_changed() {
        let (session, fanout) = watching();
        use crate::dispatch::watch::{IMPORT_PICTURES, REFRESH_PICTURES};
        for method in [IMPORT_PICTURES, REFRESH_PICTURES] {
            fanout.changed(Committed {
                revision: 11,
                catalog_revision: 0,
                projected_catalog_revision: 11,
                method,
                shown: true,
                touched: ritornel_engine::InvalidationSet::NONE,
            });
            let library = told(&session);
            assert_eq!(library.len(), 1);
            assert_eq!(library[0].changed, [LibraryChange::Metadata]);
            assert_eq!(library[0].catalog_revision, 11);
        }
    }
}
