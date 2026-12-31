//! Stateless catalog list and locate calls, `media.token`, covers, and what
//! the server tells sessions after a library write. See "Large lists",
//! "Events and subscriptions" and "Media" in docs/internals/contract.md.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, Weak};

use ritornel_contract::{ErrorCode, Event, Id, LibraryEvent, MediaToken, RpcError};
use ritornel_engine::covers::{CoverError, Rendered};
use ritornel_engine::{Committed, InvalidationSet, LibraryStore, ListError, MAX_PAGE_ROWS};
use tracing::{debug, error};

use super::{Core, Stores, revision};
use crate::reconciler::{Reconciler, Stage};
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
    /// Background History search index keep-warm trigger.
    search_warm: Arc<crate::search_warm::SearchWarmer>,
    /// What looks at whether anything is to be asked of online services.
    reconciler: Arc<Reconciler>,
    /// What tells clients that the coverage of the library changed.
    provider_hints: Arc<crate::provider_hints::ProviderHints>,
}

impl Fanout {
    /// One that tells these as well.
    pub(super) fn telling(
        #[cfg(feature = "portable-sync")] devices: Arc<crate::devices::Lines>,
        search_warm: Arc<crate::search_warm::SearchWarmer>,
        reconciler: Arc<Reconciler>,
        provider_hints: Arc<crate::provider_hints::ProviderHints>,
    ) -> Self {
        Self {
            #[cfg(feature = "portable-sync")]
            devices,
            search_warm,
            reconciler,
            provider_hints,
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
    /// `libraryRevision` and `catalogRevision` plus the kinds of changes the
    /// write declared. A write that touched nothing shown sends nothing.
    pub(crate) fn changed(&self, committed: Committed) {
        if committed.search_invalidated {
            self.search_warm.invalidated();
        }
        self.reconciler
            .committed(committed.projected_catalog_revision);
        let touches = |of| committed.touched.contains(of);
        // What an album is matched to is all that this goes by.
        if touches(InvalidationSet::IDENTIFICATION) {
            self.reconciler.wake(Stage::Credits);
        }
        // An album came, went or got its own art, its names or its match are others, or a
        // picture folder has other portraits.
        let of_pictures = [
            InvalidationSet::MEMBERSHIP,
            InvalidationSet::METADATA,
            InvalidationSet::IDENTIFICATION,
            InvalidationSet::PORTRAITS,
        ];
        let shows_another = touches(InvalidationSet::ARTWORK);
        if of_pictures.into_iter().any(touches) {
            self.reconciler.wake(Stage::Artwork);
        } else if shows_another || touches(InvalidationSet::CREDITS) {
            // Mostly what the stage found itself.
            self.reconciler.wake_later(Stage::Artwork);
        }
        if shows_another || of_pictures.into_iter().any(touches) {
            // Also while lookups are off, when nothing else looks at the library.
            self.provider_hints.changed();
        }
        if shows_another {
            self.reconciler.artwork.shows_another();
        }
        let changed = committed.touched.library_changes();
        if changed.is_empty() {
            return;
        }
        let library_revision = revision(committed.revision);
        let catalog_revision = revision(committed.projected_catalog_revision);
        let sessions: Vec<Arc<Session>> = self.lock().values().filter_map(Weak::upgrade).collect();
        // No file or list that a device is synced by changes with a match, credits or
        // a downloaded cover.
        #[cfg(feature = "portable-sync")]
        if changed.iter().any(|of| {
            use ritornel_contract::LibraryChange::{Artwork, Credits, Identification};
            !matches!(of, Identification | Credits | Artwork)
        }) {
            self.devices.library_changed();
        }
        for session in sessions {
            session.publish(Event::Library(LibraryEvent {
                library_revision,
                catalog_revision,
                changed: changed.clone(),
            }));
        }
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
    pub(super) fn read_list<R>(
        &self,
        stores: &Stores,
        read: impl FnOnce(&LibraryStore) -> Result<R, ListError>,
    ) -> Result<R, RpcError> {
        self.library(stores, |library| read(library).map_err(list_error))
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
        if !ritornel_contract::IMAGE_SIZES.contains(&size) {
            return Err(NoCover::NotFound);
        }
        let uplink = self.uplink();
        let size = uplink.as_ref().map_or(size, |hub| hub.served_size(size));
        if let Ok(bytes) = tokio::fs::read(self.cover_path(art, size)).await
            && ritornel_engine::covers::Covers::is_complete_jpeg(&bytes)
        {
            return Ok(bytes);
        }
        if let Some(uplink) = uplink {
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
            ritornel_contract::route::IMAGES,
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
        let body = answer.body;
        let cached = self.cover_path(art, size);
        let uplink = Arc::clone(uplink);
        // Written beside it and moved into place, so a reader never finds
        // half a cover, and only while the link it came through holds:
        // unlinking lets go of every cover kept.
        let kept = tokio::task::spawn_blocking(move || {
            let result = uplink.while_linked(|| {
                if let Some(folder) = cached.parent() {
                    std::fs::create_dir_all(folder)?;
                }
                let fetch = FETCH.fetch_add(1, Ordering::Relaxed);
                let part = cached.with_extension(format!("{fetch}.part"));
                std::fs::write(&part, &body)?;
                std::fs::rename(&part, &cached).inspect_err(|_| {
                    let _ = std::fs::remove_file(&part);
                })
            });
            (result, body)
        })
        .await;
        match kept {
            Ok((result, body)) => {
                if !matches!(result, Some(Ok(()))) {
                    debug!("a cover from the hub could not be kept");
                }
                Ok(body)
            }
            Err(_) => Err(NoCover::Unavailable),
        }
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
        let Some(library) = self.library_in(stores) else {
            return Err(CoverError::NotFound);
        };
        let rendered = self.covers.render(&library, &stores.server, art, size);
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
    use ritornel_engine::InvalidationSet;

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

    fn commit(method: &'static str, touched: InvalidationSet) -> Committed {
        Committed {
            revision: 9,
            catalog_revision: 8,
            projected_catalog_revision: 7,
            method,
            touched,
            search_invalidated: false,
        }
    }

    #[test]
    fn nothing_touched_tells_no_one() {
        let (session, fanout) = watching();
        fanout.changed(commit("library.create", InvalidationSet::NONE));
        assert!(told(&session).is_empty());
    }

    /// What a device is synced by is in no match.
    #[cfg(feature = "portable-sync")]
    #[test]
    fn devices_do_not_hear_of_identification_alone() {
        let (_session, fanout) = watching();
        fanout.changed(commit("library.identify", InvalidationSet::IDENTIFICATION));
        assert!(!fanout.devices.heard_library());
        // Nor of downloaded covers or credited-person portraits, which no device is sent.
        fanout.changed(commit("library.artwork", InvalidationSet::ARTWORK));
        fanout.changed(commit("library.artwork", InvalidationSet::CREDITS));
        let refused = InvalidationSet::IDENTIFICATION | InvalidationSet::ARTWORK;
        fanout.changed(commit("identification.refuse", refused));
        assert!(!fanout.devices.heard_library());
        let both = InvalidationSet::IDENTIFICATION | InvalidationSet::METADATA;
        fanout.changed(commit("library.identify", both));
        assert!(fanout.devices.heard_library());
    }

    #[test]
    fn what_is_touched_is_told_whatever_the_writer() {
        use LibraryChange::{
            Artwork, Credits, Identification, Membership, Metadata, Ratings, Stats,
        };

        let (session, fanout) = watching();
        for (touched, changed) in [
            (InvalidationSet::MEMBERSHIP, vec![Membership]),
            (InvalidationSet::METADATA, vec![Metadata]),
            (InvalidationSet::PORTRAITS, vec![Metadata]),
            (InvalidationSet::STATS, vec![Stats]),
            (InvalidationSet::RATINGS, vec![Ratings]),
            (
                InvalidationSet::STATS | InvalidationSet::RATINGS,
                vec![Stats, Ratings],
            ),
            (InvalidationSet::IDENTIFICATION, vec![Identification]),
            (InvalidationSet::CREDITS, vec![Credits]),
            (InvalidationSet::ARTWORK, vec![Artwork]),
            (
                InvalidationSet::CREDITS | InvalidationSet::ARTWORK,
                vec![Credits, Artwork],
            ),
            (
                InvalidationSet::ALL_VISIBLE | InvalidationSet::IDENTIFICATION,
                vec![Membership, Metadata, Stats, Ratings, Identification],
            ),
        ] {
            fanout.changed(commit("scan.sidecars", touched));
            assert_eq!(
                told(&session),
                [LibraryEvent {
                    library_revision: 9,
                    catalog_revision: 7,
                    changed,
                }]
            );
        }
    }

    #[test]
    fn credits_invalidation_wakes_artwork_stage_without_provider_hints() {
        let (session, fanout) = watching();
        let mut woken = fanout.reconciler.woken();
        woken.borrow_and_update();
        fanout.provider_hints.take_owed();

        fanout.changed(commit("library.artwork", InvalidationSet::CREDITS));
        assert_eq!(
            told(&session),
            [LibraryEvent {
                library_revision: 9,
                catalog_revision: 7,
                changed: vec![LibraryChange::Credits],
            }]
        );
        assert!(woken.has_changed().unwrap());
        woken.borrow_and_update();
        assert!(!fanout.provider_hints.take_owed());

        fanout.changed(commit("library.artwork", InvalidationSet::ARTWORK));
        assert_eq!(
            told(&session),
            [LibraryEvent {
                library_revision: 9,
                catalog_revision: 7,
                changed: vec![LibraryChange::Artwork],
            }]
        );
        assert!(woken.has_changed().unwrap());
        woken.borrow_and_update();
        assert!(fanout.provider_hints.take_owed());
    }

    #[tokio::test]
    async fn truncated_cached_cover_is_treated_as_a_miss() {
        let (core, _scratch) = crate::testing::core();
        let art = Id::from_bytes([9; 16]);
        let path = core.cover_path(art, 128);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"\xff\xd8truncated").unwrap();
        assert!(matches!(core.cover(art, 128).await, Err(NoCover::NotFound)));
    }
}
