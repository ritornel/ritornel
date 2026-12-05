//! The calls that read lists through views, `media.token`, covers, and what
//! the server tells sessions after a library write. See "Large lists",
//! "Events and subscriptions" and "Media" in docs/internals/contract.md.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, Weak};
use std::time::Instant;

use ritornel_contract::methods::{
    self, CurationLookup, HistoryRebuild, LibrarySetRating, LibrarySetSettings, Method, SourcesAdd,
};
use ritornel_contract::{
    ErrorCode, Event, Id, LibraryChange, LibraryEvent, ListClosed, ListEvent, ListKind,
    ListLocateParams, ListLocated, ListOpenParams, ListOpened, ListSections, ListWindow,
    ListWindowParams, MediaToken, Row, RpcError, ViewParams, Window,
};
use ritornel_engine::covers::{CoverError, Rendered};
use ritornel_engine::{Committed, LibraryStore, ListError, View};
use tracing::{debug, error};

use super::{Core, Stores, revision};
use crate::session::Session;
use crate::views::MAX_WINDOW_ROWS;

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

    /// Tells every session that the library changed: a `library` event to
    /// those subscribed, and a `list` event for each view of each one that
    /// the change can have made out of date.
    ///
    /// The rule for `reorder` is the coarse one of "Large lists" in
    /// docs/internals/contract.md:
    /// a change of play counts or ratings reorders only views that sort or
    /// filter on them, a change of portraits none, and any other change
    /// reorders every view. Of the rest, only the views whose rows show what
    /// changed are told, to read their windows again in place. A listen
    /// delivered while others browse costs them a window's read in a list of
    /// songs, and nothing in any other that plays do not choose or order.
    pub(crate) fn changed(&self, committed: Committed) {
        let revision = revision(committed.revision);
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
        // Plays and ratings show only on songs, portraits only on artists.
        // A view that says when is chosen or ordered by one of the first two.
        let stats_or_ratings = changed
            .iter()
            .all(|change| matches!(change, LibraryChange::Stats | LibraryChange::Ratings));
        let portraits = is_portraits(committed.method);
        for session in sessions {
            session.publish(Event::Library(LibraryEvent {
                library_revision: revision,
                changed: changed.clone(),
            }));
            for (view, held) in session.held_views() {
                let reorder = if stats_or_ratings {
                    (changed.contains(&LibraryChange::Stats) && held.by_plays)
                        || (changed.contains(&LibraryChange::Ratings) && held.by_ratings)
                } else {
                    !portraits
                };
                if stats_or_ratings && !reorder && !held.shows_plays()
                    || portraits && held.kind != ListKind::Artists
                {
                    continue;
                }
                session.publish(Event::List(ListEvent {
                    view,
                    library_revision: revision,
                    reorder,
                }));
            }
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

pub(super) fn expired(view: &str) -> RpcError {
    RpcError::new(ErrorCode::ViewExpired, "the view has ended: open it again")
        .with_detail("view", view.to_owned())
}

fn failed(error: impl std::fmt::Display) -> RpcError {
    RpcError::new(ErrorCode::Internal, error.to_string())
}

fn index(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

impl Core {
    /// A new view's ID: unique in this run of the server, so that an ID a
    /// client kept from before a reconnection names nothing.
    fn new_view_id(&self) -> Result<String, RpcError> {
        let mut bytes = [0u8; 8];
        self.entropy.fill(&mut bytes).map_err(failed)?;
        Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// The rows of `resolved` in `window`, read now.
    fn window(
        library: &LibraryStore,
        resolved: &View,
        window: Window,
    ) -> Result<(u64, Vec<Row>), RpcError> {
        if window.limit > MAX_WINDOW_ROWS {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!("a window is at most {MAX_WINDOW_ROWS} rows"),
            )
            .with_detail("maxWindowRows", MAX_WINDOW_ROWS));
        }
        let start = index(window.offset).min(resolved.ids.len());
        let end = start
            .saturating_add(index(window.limit))
            .min(resolved.ids.len());
        let keys = resolved.ids.get(start..end).unwrap_or_default();
        let started = Instant::now();
        let rows = library.list_rows(resolved.kind, keys).map_err(failed)?;
        debug!(
            kind = ?resolved.kind,
            offset = start,
            rows = rows.len(),
            ms = started.elapsed().as_secs_f64() * 1000.0,
            "read a window"
        );
        Ok((start as u64, rows))
    }

    pub(super) fn list_open(
        &self,
        stores: &Stores,
        session: &Session,
        params: ListOpenParams,
    ) -> Result<ListOpened, RpcError> {
        Self::library(stores, |library| {
            let started = Instant::now();
            let resolved = library
                .list_open(params.kind, &params.query)
                .map_err(|error| match error {
                    ListError::Invalid(why) => RpcError::new(ErrorCode::Invalid, why),
                    ListError::Unsupported(why) => RpcError::new(ErrorCode::Unsupported, why),
                    ListError::Engine(error) => super::calls::in_library(error),
                })?;
            let opened_ms = started.elapsed().as_secs_f64() * 1000.0;
            let resolved = Arc::new(resolved);
            let view = self.new_view_id()?;
            let anchor_index = match params.replaces.as_ref().and_then(|r| r.anchor.as_deref()) {
                Some(anchor) => library
                    .list_key(params.kind, anchor)
                    .map_err(failed)?
                    .and_then(|key| resolved.ids.iter().position(|id| *id == key))
                    .map(|position| position as u64),
                None => None,
            };
            let (offset, rows) = match params.window {
                Some(window) => Self::window(library, &resolved, window)?,
                None => (0, Vec::new()),
            };
            if let Some(replaces) = &params.replaces {
                session.close_view(&replaces.view);
            }
            session.hold_view(view.clone(), Arc::clone(&resolved));
            debug!(
                session = session.id(),
                kind = ?params.kind,
                rows = resolved.ids.len(),
                bytes = resolved.bytes(),
                session_view_bytes = session.view_bytes(),
                ms = opened_ms,
                "opened a view"
            );
            Ok(ListOpened {
                view,
                total: resolved.ids.len() as u64,
                library_revision: revision(resolved.revision),
                offset,
                rows,
                anchor_index,
            })
        })
    }

    pub(super) fn list_window(
        stores: &Stores,
        session: &Session,
        params: ListWindowParams,
    ) -> Result<ListWindow, RpcError> {
        let resolved = session
            .view(&params.view)
            .ok_or_else(|| expired(&params.view))?;
        Self::library(stores, |library| {
            let window = Window {
                offset: params.offset,
                limit: params.limit,
            };
            let (offset, rows) = Self::window(library, &resolved, window)?;
            Ok(ListWindow {
                view: params.view.clone(),
                offset,
                rows,
            })
        })
    }

    pub(super) fn list_sections(
        session: &Session,
        params: &ViewParams,
    ) -> Result<ListSections, RpcError> {
        let resolved = session
            .view(&params.view)
            .ok_or_else(|| expired(&params.view))?;
        Ok(ListSections {
            sections: resolved.sections.clone(),
        })
    }

    pub(super) fn list_locate(
        stores: &Stores,
        session: &Session,
        params: &ListLocateParams,
    ) -> Result<ListLocated, RpcError> {
        let resolved = session
            .view(&params.view)
            .ok_or_else(|| expired(&params.view))?;
        Self::library(stores, |library| {
            let index = match (&params.id, &params.prefix) {
                (Some(id), None) => library
                    .list_key(resolved.kind, id)
                    .map_err(failed)?
                    .and_then(|key| resolved.ids.iter().position(|row| *row == key))
                    .map(|position| position as u64),
                (None, Some(prefix)) => library
                    .list_locate_prefix(&resolved, prefix)
                    .map_err(failed)?,
                _ => {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        "list.locate takes an id or a prefix, and not both",
                    ));
                }
            };
            Ok(ListLocated { index })
        })
    }

    pub(super) fn list_close(session: &Session, params: &ViewParams) -> ListClosed {
        ListClosed {
            closed: session.close_view(&params.view),
        }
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
    use ritornel_contract::{Frame, LibraryChange, ListKind, Notification, SortKey, Topic};

    use super::*;
    use crate::session::SessionGrant;

    fn view(kind: ListKind) -> Arc<View> {
        Arc::new(View {
            kind,
            sort: SortKey::Title,
            by_plays: false,
            by_ratings: false,
            revision: 1,
            ids: vec![1, 2, 3],
            sections: Vec::new(),
        })
    }

    /// A session told of library writes, holding a view of songs and one
    /// of albums, and the fanout that tells it.
    fn watching() -> (Arc<Session>, Fanout) {
        let session = Arc::new(Session::new(1, SessionGrant::OWNER));
        session.subscribe(&[Topic::Library]);
        session.hold_view("songs".to_owned(), view(ListKind::Songs));
        session.hold_view("albums".to_owned(), view(ListKind::Albums));
        let fanout = Fanout::default();
        fanout.add(&session);
        (session, fanout)
    }

    /// The events waiting for `session`, library events first, list events
    /// by view.
    fn told(session: &Session) -> (Vec<LibraryEvent>, Vec<ListEvent>) {
        let (mut library, mut lists) = (Vec::new(), Vec::new());
        for frame in session.drain() {
            let Frame::Notification(Notification { params, .. }) = frame else {
                continue;
            };
            match serde_json::from_value(params.unwrap()).unwrap() {
                Event::Library(event) => library.push(event),
                Event::List(event) => lists.push(event),
                _ => {}
            }
        }
        lists.sort_by(|a, b| a.view.cmp(&b.view));
        (library, lists)
    }

    #[test]
    fn a_listen_taken_in_tells_only_the_views_that_show_plays_to_read_again_in_place() {
        let (session, fanout) = watching();
        fanout.changed(Committed {
            revision: 9,
            catalog_revision: 0,
            method: ritornel_engine::INGEST_METHOD,
            shown: true,
            touched: ritornel_engine::InvalidationSet::NONE,
        });
        let (library, lists) = told(&session);
        assert_eq!(library.len(), 1);
        assert_eq!(library[0].changed, [LibraryChange::Stats]);
        assert_eq!(
            lists
                .iter()
                .map(|event| (event.view.as_str(), event.reorder))
                .collect::<Vec<_>>(),
            [("songs", false)]
        );
    }

    #[test]
    fn a_view_chosen_or_ordered_by_plays_or_ratings_is_reordered_by_a_change_of_them() {
        let (session, fanout) = watching();
        let by = |by_plays, by_ratings| {
            Arc::new(View {
                by_plays,
                by_ratings,
                ..(*view(ListKind::Albums)).clone()
            })
        };
        session.hold_view("most played".to_owned(), by(true, false));
        session.hold_view("rated".to_owned(), by(false, true));
        for (method, told_of) in [
            (ritornel_engine::INGEST_METHOD, ("most played", true)),
            (
                ritornel_contract::methods::LibrarySetRating::NAME,
                ("rated", true),
            ),
        ] {
            fanout.changed(Committed {
                revision: 9,
                catalog_revision: 0,
                method,
                shown: true,
                touched: ritornel_engine::InvalidationSet::NONE,
            });
            let (_, lists) = told(&session);
            assert_eq!(
                lists
                    .iter()
                    .map(|event| (event.view.as_str(), event.reorder))
                    .collect::<Vec<_>>(),
                [told_of, ("songs", false)]
            );
        }
    }

    #[test]
    fn a_rebuild_of_history_is_a_change_of_plays_too_and_any_other_write_reorders_every_view() {
        let (session, fanout) = watching();
        fanout.changed(Committed {
            revision: 9,
            catalog_revision: 0,
            method: ritornel_contract::methods::HistoryRebuild::NAME,
            shown: true,
            touched: ritornel_engine::InvalidationSet::NONE,
        });
        let (library, lists) = told(&session);
        assert_eq!(library[0].changed, [LibraryChange::Stats]);
        assert_eq!(lists.len(), 1);
        fanout.changed(Committed {
            revision: 10,
            catalog_revision: 0,
            method: "scan.step",
            shown: true,
            touched: ritornel_engine::InvalidationSet::NONE,
        });
        let (library, lists) = told(&session);
        assert_eq!(library[0].changed, LibraryChange::ALL);
        assert_eq!(
            lists
                .iter()
                .map(|event| (event.view.as_str(), event.reorder))
                .collect::<Vec<_>>(),
            [("albums", true), ("songs", true)]
        );
    }

    #[test]
    fn evidence_written_for_corrections_tells_no_one() {
        let (session, fanout) = watching();
        fanout.changed(Committed {
            revision: 9,
            catalog_revision: 0,
            method: ritornel_engine::SIDECARS_METHOD,
            shown: true,
            touched: ritornel_engine::InvalidationSet::NONE,
        });
        let (library, lists) = told(&session);
        assert!(
            library.is_empty() && lists.is_empty(),
            "{library:?} {lists:?}"
        );
    }

    #[test]
    fn a_portrait_import_tells_only_artists_views_to_read_again_in_place() {
        let (session, fanout) = watching();
        session.hold_view("artists".to_owned(), view(ListKind::Artists));
        use crate::dispatch::watch::{IMPORT_PICTURES, REFRESH_PICTURES};
        for method in [IMPORT_PICTURES, REFRESH_PICTURES] {
            fanout.changed(Committed {
                revision: 11,
                catalog_revision: 0,
                method,
                shown: true,
                touched: ritornel_engine::InvalidationSet::NONE,
            });
            let (library, lists) = told(&session);
            assert_eq!(library.len(), 1);
            assert_eq!(library[0].changed, [LibraryChange::Metadata]);
            assert_eq!(
                lists
                    .iter()
                    .map(|event| (event.view.as_str(), event.reorder))
                    .collect::<Vec<_>>(),
                [("artists", false)]
            );
        }
    }
}
