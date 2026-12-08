//! Stateless catalog list and locate calls, `media.token`, covers, and what
//! the server tells sessions after a library write. See "Large lists",
//! "Events and subscriptions" and "Media" in docs/internals/contract.md.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, Weak};

use ritornel_contract::{ErrorCode, Event, Id, LibraryEvent, MediaToken, RpcError};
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
    /// `libraryRevision` and `catalogRevision` plus the kinds of changes the
    /// write declared. A write that touched nothing shown sends nothing.
    pub(crate) fn changed(&self, committed: Committed) {
        let changed = committed.touched.library_changes();
        if changed.is_empty() {
            return;
        }
        let library_revision = revision(committed.revision);
        let catalog_revision = revision(committed.projected_catalog_revision);
        let sessions: Vec<Arc<Session>> = self.lock().values().filter_map(Weak::upgrade).collect();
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
        stores: &Stores,
        read: impl FnOnce(&LibraryStore) -> Result<R, ListError>,
    ) -> Result<R, RpcError> {
        Self::library(stores, |library| read(library).map_err(list_error))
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

    /// A library writer, one set of domains its write can declare, what the
    /// method-name table that chose `changed` before sent for that method,
    /// and why the two differ where they do. Commands that write under
    /// another name: `library.scan` as `scan.*` and `catalog.project`,
    /// `images.import` as `artists.importPictures`, `imports.run` as
    /// `imports.apply` and `imports.undo`, `lastfm.sync` as `history.ingest`,
    /// `history.loves` and `identity.matchScrobbles`, `lastfm.signInFinish`
    /// as `history.addAccount`, `devices.sync` as `devices.record`, and
    /// `link.manage` and `server.setSettings` as `link.register`.
    struct Writer {
        method: &'static str,
        declared: InvalidationSet,
        legacy: &'static [LibraryChange],
        narrowed: Option<&'static str>,
    }

    fn same(
        method: &'static str,
        declared: InvalidationSet,
        legacy: &'static [LibraryChange],
    ) -> Writer {
        Writer {
            method,
            declared,
            legacy,
            narrowed: None,
        }
    }

    fn narrowed(
        method: &'static str,
        declared: InvalidationSet,
        legacy: &'static [LibraryChange],
        why: &'static str,
    ) -> Writer {
        Writer {
            method,
            declared,
            legacy,
            narrowed: Some(why),
        }
    }

    const ALL: &[LibraryChange] = LibraryChange::ALL;
    const NONE: InvalidationSet = InvalidationSet::NONE;
    const MEMBERSHIP: InvalidationSet = InvalidationSet::MEMBERSHIP;
    const METADATA: InvalidationSet = InvalidationSet::METADATA;
    const STATS: InvalidationSet = InvalidationSet::STATS;
    const RATINGS: InvalidationSet = InvalidationSet::RATINGS;
    const PROJECTED: &str = "a catalog input: the catalog.project write after it declares";
    const DEVICE_BOOKKEEPING: &str = "device bookkeeping, which the devices topic tells";

    fn writers() -> Vec<Writer> {
        vec![
            same("library.create", InvalidationSet::ALL_VISIBLE, ALL),
            same("invent.create", InvalidationSet::ALL_VISIBLE, ALL),
            same("sources.add", MEMBERSHIP, &[LibraryChange::Membership]),
            narrowed("scan.step", NONE, ALL, PROJECTED),
            narrowed(
                "scan.step",
                MEMBERSHIP | METADATA | STATS,
                ALL,
                "a reclaimed or missing file changes lists at once; no scan changes ratings",
            ),
            same("scan.sidecars", NONE, &[]),
            narrowed(
                "scan.replayGain",
                NONE,
                ALL,
                "no list shows ReplayGain, and it is read once at startup",
            ),
            narrowed(
                "image.color",
                NONE,
                ALL,
                "a page shows its cover's color from its next read, not on every page opened",
            ),
            narrowed(
                "catalog.project",
                MEMBERSHIP | METADATA | STATS,
                ALL,
                "it already sent what it touched; a projection changes no rating",
            ),
            same(
                "artists.importPictures",
                InvalidationSet::PORTRAITS,
                &[LibraryChange::Metadata],
            ),
            same(
                "artists.refreshPictures",
                InvalidationSet::PORTRAITS,
                &[LibraryChange::Metadata],
            ),
            narrowed(
                "artists.refreshPictures",
                NONE,
                &[LibraryChange::Metadata],
                "pictures found as they were change nothing shown",
            ),
            narrowed("curation.apply", NONE, ALL, PROJECTED),
            narrowed("library.editMetadata", NONE, ALL, PROJECTED),
            same("library.setSettings", NONE, &[]),
            same("curation.lookup", NONE, &[]),
            same("library.setRating", RATINGS, &[LibraryChange::Ratings]),
            same("history.ingest", STATS, &[LibraryChange::Stats]),
            narrowed(
                "history.ingest",
                NONE,
                &[LibraryChange::Stats],
                "a listen that stores no new observation derives no play",
            ),
            narrowed(
                "history.loves",
                RATINGS,
                ALL,
                "loves are ratings and nothing else",
            ),
            narrowed(
                "identity.matchScrobbles",
                STATS | RATINGS,
                ALL,
                "matching moves plays and loves, not what the catalog holds or shows",
            ),
            narrowed(
                "history.addAccount",
                NONE,
                ALL,
                "a service account is not shown",
            ),
            narrowed(
                "history.endpoint",
                NONE,
                ALL,
                "only exports read a player's name",
            ),
            narrowed(
                "history.deliver",
                NONE,
                ALL,
                "a scrobble queued or sent is not shown",
            ),
            narrowed(
                "history.deliver",
                STATS,
                ALL,
                "reconciling with an imported play derives plays again, and nothing else",
            ),
            narrowed(
                "history.setTimeZones",
                STATS,
                ALL,
                "zones move when plays were, and nothing else",
            ),
            narrowed(
                "invent.zones",
                STATS,
                ALL,
                "zones move when plays were, and nothing else",
            ),
            same("history.rebuild", STATS, &[LibraryChange::Stats]),
            narrowed(
                "history.rebuild",
                NONE,
                &[LibraryChange::Stats],
                "its mark and every batch but the last say nothing, so clients read again once",
            ),
            same(
                "history.deviceCounters",
                STATS | RATINGS,
                &[LibraryChange::Stats, LibraryChange::Ratings],
            ),
            narrowed(
                "history.deviceCounters",
                STATS,
                &[LibraryChange::Stats, LibraryChange::Ratings],
                "counters that change only plays change no rating",
            ),
            narrowed(
                "history.deviceCounters",
                RATINGS,
                &[LibraryChange::Stats, LibraryChange::Ratings],
                "counters that change only loves change no play",
            ),
            narrowed(
                "history.deviceCounters",
                NONE,
                &[LibraryChange::Stats, LibraryChange::Ratings],
                "a first read only takes a baseline",
            ),
            narrowed(
                "imports.apply",
                STATS,
                ALL,
                "streams in force change plays, and nothing else",
            ),
            narrowed(
                "imports.undo",
                STATS,
                ALL,
                "streams in force change plays, and nothing else",
            ),
            narrowed(
                "imports.apply",
                NONE,
                ALL,
                "a run whose streams were all in force changes nothing",
            ),
            same("devices.set", STATS, &[LibraryChange::Stats]),
            narrowed(
                "devices.set",
                NONE,
                &[LibraryChange::Stats],
                "only a changed log clock derives plays again; the rest is device bookkeeping",
            ),
            same("devices.addFolder", NONE, &[]),
            same("devices.forget", NONE, &[]),
            same("devices.record", NONE, &[]),
            narrowed("devices.resolve", NONE, ALL, DEVICE_BOOKKEEPING),
            narrowed("devices.eject", NONE, ALL, DEVICE_BOOKKEEPING),
            narrowed("devices.attach", NONE, ALL, DEVICE_BOOKKEEPING),
            narrowed(
                "link.register",
                NONE,
                ALL,
                "a server's name is told on the servers topic",
            ),
            narrowed(
                "invent.seed",
                MEMBERSHIP | METADATA,
                ALL,
                "invented files are catalog only; their plays are ingested",
            ),
            narrowed(
                "invent.showcase",
                MEMBERSHIP | METADATA,
                ALL,
                "invented files are catalog only; their plays are ingested",
            ),
            narrowed(
                "invent.churn",
                METADATA,
                ALL,
                "churning tags changes what is shown",
            ),
            narrowed(
                "invent.churn",
                MEMBERSHIP | METADATA,
                ALL,
                "churning files changes what lists hold and show",
            ),
        ]
    }

    #[test]
    fn writers_tell_what_they_declare_and_never_more_than_before() {
        let (session, fanout) = watching();
        for Writer {
            method,
            declared,
            legacy,
            narrowed,
        } in writers()
        {
            fanout.changed(Committed {
                revision: 9,
                catalog_revision: 0,
                projected_catalog_revision: 0,
                method,
                touched: declared,
            });
            let changed = declared.library_changes();
            let told: Vec<_> = told(&session).into_iter().map(|e| e.changed).collect();
            let expected = if changed.is_empty() {
                vec![]
            } else {
                vec![changed.clone()]
            };
            assert_eq!(told, expected, "{method} tells what it declared");
            assert!(
                changed.iter().all(|kind| legacy.contains(kind)),
                "{method} tells more than before"
            );
            assert_eq!(
                narrowed.is_some(),
                changed != legacy,
                "{method} names why it tells less, and only when it does"
            );
        }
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
                touched: InvalidationSet::PORTRAITS,
            });
            let library = told(&session);
            assert_eq!(library.len(), 1);
            assert_eq!(library[0].changed, [LibraryChange::Metadata]);
            assert_eq!(library[0].catalog_revision, 11);
        }
    }
}
