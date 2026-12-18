//! The player's calls: `playback.*`, `queue.*` and `sources.items`, and
//! the events the player sends. See "Commands, playback, and jobs" in
//! docs/internals/contract.md and docs/internals/playback.md.
//!
//! A server with no output has no player, and answers the player's calls
//! with `unsupported` ("Audio pipeline" in docs/internals/playback.md).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ritornel_contract::methods::{
    Method, PlaybackGet, PlaybackJump, PlaybackPause, PlaybackPlay, PlaybackResume, PlaybackSeek,
    PlaybackSet, PlaybackSkip, PlaybackStop, PlayerLoadTracks, QueueEdit, TracksList, TracksLocate,
};
use ritornel_contract::{
    ContextKind, CopyInUse, ErrorCode, ErrorReason, Filter, Id, LinkPlayerEvent, ListParams,
    LoadTracksAction, Located, OutputInfo, OutputMode, OutputProblem, Page, PlayContext,
    PlaySource, PlaybackChanged, PlaybackCommandParams, PlaybackEvent, PlaybackGetParams,
    PlaybackJumpParams, PlaybackPlayParams, PlaybackSeekParams, PlaybackSetParams,
    PlaybackSkipParams, PlaybackState, PlaybackStatus, PlayerLoadTracksParams, ProgressEvent,
    QueryCollection, QueueAddParams, QueueClearParams, QueueEditParams, QueueEntry, QueueEvent,
    QueueMoveParams, QueueOrder, QueuePlace, QueueRemoveParams, QueueWindow, QueueWindowParams,
    Receipt, Repeat, RpcError, SkipDirection, SortKey, Source, SourceItems, SourcesItemsParams,
    TokenRole, TrackId, TrackLocateTarget, TrackRow, TrackSummary, TracksLocateParams,
};
use ritornel_engine::{Command, Fingerprint, LibraryStore, MAX_PAGE_ROWS, ServerStore, unsigned};
use ritornel_playback::{
    self as engine, AddTracks, Catalog, Direction, Done, Fetch, Order, Place, PlayTracks, Player,
    PlayerEvent, PlayerState, Request, Settings, Status, TrackDisplay, folder_tracks,
    playback_listener, playback_queue_revision, set_listener,
};
use tracing::{error, warn};

use crate::hub_catalog::{FetchFailure, HubCatalog, LocalHubCatalog};

use super::external::{External, LiveView, PlayerGuard, Slot};
use super::lists::list_error;
use super::{Core, StoreHandles, Stores, fingerprint};
use crate::session::{Caller, Session, SessionGrant};

/// A system media-control command (lock screen, headphones, Control Center)
/// executed directly against this server's own player in-process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalMediaKey {
    /// Play if paused or stopped, pause if playing or buffering.
    Toggle,
    /// Resume or start playback.
    Play,
    /// Pause playback.
    Pause,
    /// Skip to the next entry.
    Next,
    /// Skip to the previous entry or restart the current one.
    Previous,
    /// Seek within the current entry, in milliseconds.
    Seek(u64),
}

/// What the player reads the library through while the player lock is held:
/// `library.db` on a hub, and the non-blocking local cache on a satellite so
/// no hub RPC ever runs while `self.player` is locked.
fn local_catalog<'a>(
    library: Option<&'a LibraryStore>,
    hub: Option<&'a LocalHubCatalog>,
) -> Option<&'a dyn Catalog> {
    match (library, hub) {
        (Some(library), _) => Some(library.store()),
        (None, Some(hub)) => Some(hub),
        (None, None) => None,
    }
}

/// The most tracks a query read from the hub to be played may have.
pub(super) const MAX_QUERY_FROM_HUB: usize = 20_000;

/// The most queue entries one `queue.window` returns.
const MAX_WINDOW: u32 = 500;

pub(super) fn signed(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}

fn forward_typed<M: Method>(
    uplink: &Arc<crate::uplink::Uplink>,
    session: &Arc<Session>,
    params: &M::Params,
) -> Result<M::Result, RpcError> {
    let val = serde_json::to_value(params)
        .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
    serde_json::from_value(uplink.forward(session, M::NAME, Some(val))?)
        .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))
}

fn queue_place(place: QueuePlace) -> Place {
    match place {
        QueuePlace::Next => Place::Next,
        QueuePlace::End => Place::End,
        QueuePlace::After { entry_id } => Place::After(entry_id.into()),
    }
}

/// Repeat, as the engine has it.
pub(crate) fn repeat_of(repeat: Repeat) -> engine::Repeat {
    match repeat {
        Repeat::Off => engine::Repeat::Off,
        Repeat::All => engine::Repeat::All,
        Repeat::One => engine::Repeat::One,
    }
}

/// Repeat, as the contract writes it.
fn repeat_to(repeat: engine::Repeat) -> Repeat {
    match repeat {
        engine::Repeat::Off => Repeat::Off,
        engine::Repeat::All => Repeat::All,
        engine::Repeat::One => Repeat::One,
    }
}

/// The tracks a source names, in order, why they are played when the
/// caller does not say, and where the start the caller named is among
/// them.
type Resolved = (Vec<Id>, (ContextKind, Option<Id>), Option<usize>);

/// Why tracks were queued, as the engine writes it.
fn context_kind(kind: ContextKind) -> engine::ContextKind {
    match kind {
        ContextKind::Manual => engine::ContextKind::Manual,
        ContextKind::Album => engine::ContextKind::Album,
        ContextKind::Artist => engine::ContextKind::Artist,
        ContextKind::Playlist => engine::ContextKind::Playlist,
        ContextKind::Query => engine::ContextKind::Query,
        ContextKind::Agent => engine::ContextKind::Agent,
    }
}

/// What a client is told when the player refused or failed.
pub(super) fn refused(error: ritornel_engine::Error) -> RpcError {
    use ritornel_engine::Error as Engine;
    match error {
        Engine::NotFound(what) => RpcError::new(ErrorCode::NotFound, what),
        Engine::Invalid(what) => RpcError::new(ErrorCode::Invalid, what),
        Engine::NoLibrary => RpcError::new(
            ErrorCode::Unavailable,
            "this server holds no library: create one with library.create",
        ),
        Engine::CommandMismatch { .. } => RpcError::new(
            ErrorCode::IdempotencyMismatch,
            "this idempotency key was used before with other params",
        ),
        Engine::Playback(what) | Engine::HubUnreachable(what) => {
            RpcError::new(ErrorCode::Unavailable, what)
        }
        Engine::JobEnding => RpcError::new(ErrorCode::Conflict, Engine::JobEnding.to_string()),
        Engine::StaleQueue { current } => RpcError::new(
            ErrorCode::Conflict,
            "the queue has changed since that edit was decided: read it again",
        )
        .with_detail("currentRevision", unsigned(current)),
        Engine::StaleZones { current } => RpcError::new(
            ErrorCode::Conflict,
            "the listening time zones have changed since that edit was decided: read them again",
        )
        .with_detail("currentRevision", unsigned(current)),
        Engine::HistoryRebuilding => RpcError::new(
            ErrorCode::Unavailable,
            Engine::HistoryRebuilding.to_string(),
        ),
        other => RpcError::new(ErrorCode::Internal, other.to_string()),
    }
}

pub(super) fn no_player() -> RpcError {
    RpcError::new(
        ErrorCode::Unsupported,
        "this server has no audio output, so it has no player",
    )
    .with_reason(ErrorReason::NoPlayer)
}

/// A track as the contract shows it.
pub(super) fn track(display: &TrackDisplay) -> TrackSummary {
    let number = |value: Option<i64>| value.and_then(|value| u32::try_from(value).ok());
    TrackSummary {
        track_id: display.appearance.into(),
        recording_id: display.recording.map(Into::into),
        release_id: display.release.map(Into::into),
        title: display.title.clone(),
        artist: display.artist.clone(),
        album: display.album.clone(),
        disc_number: number(display.disc),
        track_number: number(display.track),
        duration_ms: display.duration_ms.and_then(|ms| u64::try_from(ms).ok()),
        image_id: display.art.map(Into::into),
        rating: display.rating.and_then(|value| u32::try_from(value).ok()),
        loved: display.loved,
    }
}

/// Runs a call on the player. Should it fail, the player is settled
/// before anything reads it, and what the call changed is said: no failed
/// call leaves it stranded, and nothing it changed goes unsaid, whatever
/// call comes after.
pub(super) fn settled<T>(
    player: &mut Player,
    call: impl FnOnce(&mut Player) -> Result<T, ritornel_engine::Error>,
) -> Result<T, (ritornel_engine::Error, Vec<PlayerEvent>)> {
    // What a call may change before it fails: whether the player plays, what
    // it is on, the state's revision, its seeks, what is wrong with the
    // output, and the queue.
    let seen = |player: &Player| {
        let state = player.state();
        let now = state.current.map(|now| now.entry_id);
        let state_seen = (
            state.status,
            now,
            state.revision,
            state.seeks,
            state.output_failing,
        );
        (state_seen, state.queue_revision)
    };
    let (before, queue_before) = seen(player);
    call(player).map_err(|error| {
        let (after, queue) = seen(player);
        let mut events = player.settle(after != before);
        if queue != queue_before && !events.contains(&PlayerEvent::Queue(queue)) {
            events.insert(0, PlayerEvent::Queue(queue));
        }
        (error, events)
    })
}

/// An appearance the library no longer shows: its ID and nothing else.
fn bare(appearance: Id) -> TrackSummary {
    TrackSummary {
        track_id: appearance.into(),
        recording_id: None,
        release_id: None,
        title: None,
        artist: None,
        album: None,
        disc_number: None,
        track_number: None,
        duration_ms: None,
        image_id: None,
        rating: None,
        loved: false,
    }
}

/// Closes a player for shutdown and logs any persistence failure.
pub(super) fn shutdown_and_log(on: &Slot, player: &mut Player, server: &ServerStore) {
    let id = on.external.as_ref().map(|_| on.id);
    if let Err(error) = player.shutdown(server) {
        error!(%error, player = ?id, "the player could not save where it was");
    } else if let Some(error) = player.save_failing() {
        error!(%error, player = ?id, "the player could not save its listens");
    }
}

/// Snapshot events plus live broadcast feed for one player slot.
pub(crate) type PlayerFeed = (
    Vec<LinkPlayerEvent>,
    tokio::sync::broadcast::Receiver<(Id, LinkPlayerEvent)>,
);

impl Core {
    /// Gives the server its player.
    pub(crate) fn set_player(&self, mut player: Player) {
        // A satellite's player is restored with no library to read: what is
        // kept here of its hub's says what it is paused on.
        if let (Some(hub), Some(appearance)) = (self.hub_catalog(), player.unshown())
            && let Ok(Some(track)) = hub.local().track(appearance)
        {
            player.show(appearance, track);
        }
        let Ok(mut guard) = self.own.lock_player() else {
            return;
        };
        player.set_open_cancel(Arc::clone(&self.own.open));
        self.player_state_changed(&self.playback_state(&self.own, &player.state()));
        self.refresh_live(&self.own, &player);
        *guard = Some(player);
        drop(guard);
        if let Some(rt) = self.runtime.as_ref() {
            Slot::start_actor(&self.own, rt, std::sync::Weak::clone(&self.me));
        }
        self.has_player.store(true, Ordering::SeqCst);
    }

    /// Cancels any active local audio open and blocks new opens until dropped.
    pub(crate) fn begin_local_cancel(&self) -> engine::CancelGuard<'_> {
        self.own.open.begin_cancel()
    }

    /// Refreshes `on`'s cached snapshot so non-blocking reads stay current
    /// even when a subsequent audio open stalls.
    pub(super) fn refresh_live(&self, on: &Slot, player: &Player) {
        let (output_runtime, output_failing, _) = player.output_runtime();
        *super::lock(&on.live) = Some(LiveView {
            state: self.playback_state(on, &player.state()),
            progress_playing: player.progress_playing(),
            output_runtime,
            output_failing,
        });
    }

    /// Refreshes `on`'s cached snapshot and emits a single `State` event.
    fn publish_state(&self, on: &Slot, player: &Player) {
        self.refresh_live(on, player);
        let state = player.state();
        self.publish_player(on, vec![PlayerEvent::State], Some(state));
    }

    /// Applies any deferred local-library rating refresh recorded while
    /// `on.player` was busy. Leaves `rating_dirty` intact on satellites so
    /// `tick_slot` can fetch via the hub.
    fn drain_rating_dirty(
        &self,
        on: &Slot,
        player: &mut Player,
        library: Option<&LibraryStore>,
    ) -> bool {
        let Some(library) = library else {
            return false;
        };
        if !on.rating_dirty.swap(false, Ordering::AcqRel) {
            return false;
        }
        match player.said_again(library.store()) {
            Ok(changed) => changed,
            Err(failed) => {
                warn!(error = %failed, "the playing song's rating could not be read");
                false
            }
        }
    }

    /// Fetches updated rating metadata from the hub on a satellite and applies
    /// it without blocking on an active open (deferring via `rating_dirty` on
    /// lock contention).
    fn apply_satellite_rating(&self, on: &Slot, mut display: TrackDisplay) {
        let Some(hub) = self.hub_catalog().filter(|_| !self.is_stopping()) else {
            return;
        };
        if let Err(failed) = hub.said_again(&mut display) {
            warn!(error = %failed, "the playing song's rating could not be read");
            return;
        }
        if let Ok(Some(mut guard)) = on.try_lock_player() {
            if let Some(player) = guard.as_mut()
                && player.apply_said_again(display.appearance, display.rating, display.loved)
            {
                self.publish_state(on, player);
            }
        } else if !on.player.is_poisoned() && !on.open.is_poisoned() {
            on.rating_dirty.store(true, Ordering::Release);
            on.wake.notify_one();
        }
    }

    /// Whether the server has a player.
    pub(crate) fn has_player(&self) -> bool {
        self.has_player.load(Ordering::SeqCst)
    }

    /// Applies a host-side audio hold (e.g. an OS interruption or headphone
    /// disconnect). Sets the lock-free audio gate first so the callback emits
    /// silence within one buffer without consuming ring frames, then pauses
    /// the local player under lock.
    pub(crate) fn host_audio_hold(&self, resumable: bool) {
        let _in_flight = self.enter_in_flight();
        if let Some(host) = &self.services.host_audio {
            host.hold();
        }
        if self.is_stopping() || !self.has_player() {
            return;
        }
        let Some(handles) = self.store_handles() else {
            return;
        };
        let Ok(guard) = self.own.cancel_and_lock_player() else {
            return;
        };
        if let Err(error) = self.with_player(guard, &handles, &self.own, |player, server, _| {
            let events = player.host_hold(resumable, server)?;
            Ok(((), events))
        }) {
            warn!(%error, "host audio hold could not update local player");
        }
    }

    /// Releases a host-side audio hold under the local player lock, resuming
    /// playback only if `may_resume` is true and no controller command or
    /// non-resumable hold cleared the resume intent.
    pub(crate) fn host_audio_release(&self, may_resume: bool) {
        let _in_flight = self.enter_in_flight();
        if self.is_stopping() || !self.has_player() {
            if let Some(host) = &self.services.host_audio {
                host.release();
            }
            return;
        }
        let Some(handles) = self.store_handles() else {
            if let Some(host) = &self.services.host_audio {
                host.release();
            }
            return;
        };
        let Ok(guard) = self.own.lock_player() else {
            if let Some(host) = &self.services.host_audio {
                host.release();
            }
            return;
        };
        if let Some(host) = &self.services.host_audio {
            host.release();
        }
        if let Err(error) =
            self.with_player(guard, &handles, &self.own, |player, server, library| {
                let events = player.host_release(may_resume, server, library)?;
                Ok(((), events))
            })
        {
            warn!(%error, "host audio release could not update local player");
        }
    }

    /// Handles an OS media-services reset: marks the current audio output
    /// lost, closes any open listen as `OutputLost`, tears down the dead
    /// output, and leaves the local player paused until the next Play.
    pub(crate) fn host_audio_reset(&self) {
        let _in_flight = self.enter_in_flight();
        if let Some(host) = &self.services.host_audio {
            host.mark_lost();
        }
        if self.is_stopping() || !self.has_player() {
            return;
        }
        let Some(handles) = self.store_handles() else {
            return;
        };
        let Ok(guard) = self.own.cancel_and_lock_player() else {
            return;
        };
        if let Err(error) = self.with_player(guard, &handles, &self.own, |player, server, _| {
            let events = player.host_reset(server)?;
            Ok(((), events))
        }) {
            warn!(%error, "host audio reset could not update local player");
        }
    }

    fn ask_local<M: Method>(&self, params: &M::Params) -> Result<M::Result, RpcError> {
        let internal =
            |error: serde_json::Error| RpcError::new(ErrorCode::Internal, error.to_string());
        let encoded = serde_json::to_value(params).map_err(internal)?;
        let caller = Caller {
            client: None,
            grant: SessionGrant::for_role(TokenRole::Guest),
        };
        let session = Session::linked(0, caller, None);
        session.greet();
        let answer = self.call(&session, M::NAME, Some(encoded))?;
        serde_json::from_value(answer).map_err(internal)
    }

    /// Runs a system media command directly against this server's own player
    /// without opening a socket or client session.
    pub(crate) fn local_media_key(&self, key: LocalMediaKey) -> Result<(), RpcError> {
        let _in_flight = self.enter_in_flight();
        if self.is_stopping() {
            return Ok(());
        }
        let state = self.ask_local::<PlaybackGet>(&PlaybackGetParams { player_id: None })?;
        if self.is_stopping() {
            return Ok(());
        }
        let idempotency_key =
            ritornel_engine::new_id(self.clock.now_ms(), &*self.entropy).map_err(refused)?;
        let command = PlaybackCommandParams {
            player_id: None,
            command_id: idempotency_key.into(),
        };
        let playing = matches!(
            state.status,
            PlaybackStatus::Playing | PlaybackStatus::Buffering
        );
        match (key, state.entry_id) {
            (LocalMediaKey::Toggle, _) if playing => {
                self.ask_local::<PlaybackPause>(&command).map(|_| ())
            }
            (LocalMediaKey::Toggle | LocalMediaKey::Play, _) => {
                self.ask_local::<PlaybackResume>(&command).map(|_| ())
            }
            (LocalMediaKey::Pause, _) => self.ask_local::<PlaybackPause>(&command).map(|_| ()),
            (LocalMediaKey::Next | LocalMediaKey::Previous, Some(from_entry_id)) => self
                .ask_local::<PlaybackSkip>(&PlaybackSkipParams {
                    player_id: None,
                    command_id: idempotency_key.into(),
                    from_entry_id,
                    direction: if key == LocalMediaKey::Previous {
                        SkipDirection::Previous
                    } else {
                        SkipDirection::Next
                    },
                })
                .map(|_| ()),
            (LocalMediaKey::Seek(position_ms), Some(entry_id)) => self
                .ask_local::<PlaybackSeek>(&PlaybackSeekParams {
                    player_id: None,
                    command_id: idempotency_key.into(),
                    entry_id,
                    position_ms,
                })
                .map(|_| ()),
            (_, None) => Ok(()),
        }
    }

    /// What wakes the thread that delivers listens.
    pub(crate) fn deliveries(&self) -> &crate::playback::Wake {
        &self.deliveries
    }

    /// The player's state as the contract carries it.
    pub(super) fn playback_state(&self, on: &Slot, state: &PlayerState) -> PlaybackState {
        let current = state.current.as_ref();
        let format = current.and_then(|now| now.format.as_ref());
        // A device that renders the file itself plays it at the file's own
        // rate, and has none while nothing is loaded.
        let (sample_rate_hz, channels) = match (state.output_mode, format) {
            (OutputMode::Shared, _) => (state.output.1, state.output.2),
            (OutputMode::Direct, Some(format)) => (format.sample_rate_hz, format.channels),
            (OutputMode::Direct, None) => (0, state.output.2),
        };
        PlaybackState {
            revision: state.revision,
            status: match state.status {
                Status::Stopped => PlaybackStatus::Stopped,
                Status::Playing => PlaybackStatus::Playing,
                Status::Paused => PlaybackStatus::Paused,
                Status::Buffering => PlaybackStatus::Buffering,
            },
            entry_id: (current.map(|now| now.entry_id)).map(Into::into),
            index: current.and_then(|now| u32::try_from(now.index).ok()),
            track: current.and_then(|now| now.track.as_ref().map(track)),
            copy: format.map(|format| CopyInUse {
                server_id: self.server_id.into(),
                role: "master".to_owned(),
                codec: format.codec.clone(),
                sample_rate_hz: format.sample_rate_hz,
                channels: format.channels,
                bit_depth: format.bits,
            }),
            position_ms: unsigned(state.position_ms),
            duration_ms: state.duration_ms.map(unsigned),
            volume: state.volume,
            muted: state.muted,
            shuffle: state.shuffle,
            repeat: repeat_to(state.repeat),
            output: OutputInfo {
                name: on
                    .external
                    .as_ref()
                    .map_or_else(|| state.output.0.clone(), External::name),
                mode: state.output_mode,
                sample_rate_hz,
                channels,
                problem: state.output_failing.as_ref().map(|failing| OutputProblem {
                    began_at_ms: failing.since_ms,
                    detail: failing.detail.clone(),
                    reason: failing.reason,
                    source: failing.source.clone(),
                }),
            },
            queue_revision: unsigned(state.queue_revision),
            queue_length: state.queue_length as u64,
        }
    }

    /// Sends what the player says changed to the sessions that subscribed,
    /// wakes the delivery of a listen that closed, and hands Last.fm what
    /// began to play.
    pub(crate) fn publish_player(
        &self,
        on: &Slot,
        events: Vec<PlayerEvent>,
        state: Option<PlayerState>,
    ) {
        let report = |report: LinkPlayerEvent| {
            #[cfg(feature = "lastfm")]
            self.observe_now_playing(on.id, &report);
            self.publish_player_event(on.external.as_ref().map(|_| on.id), report);
        };
        for event in events {
            match event {
                PlayerEvent::State => {
                    if let Some(state) = &state {
                        let playback = self.playback_state(on, state);
                        if on.external.is_some() {
                            self.set_external_summary(on, super::players::summary_of(&playback));
                        } else {
                            self.player_state_changed(&playback);
                        }
                        report(LinkPlayerEvent::Playback(Box::new(PlaybackEvent {
                            player_id: None,
                            state: playback,
                        })));
                        #[cfg(feature = "media-session")]
                        if on.external.is_none() {
                            self.show_in_media_session(Some(state));
                        }
                    }
                }
                PlayerEvent::Began {
                    appearance,
                    duration_ms,
                } => {
                    report(LinkPlayerEvent::Began {
                        track_id: appearance.into(),
                        duration_ms: unsigned(duration_ms),
                    });
                }
                PlayerEvent::Progress {
                    entry,
                    position_ms,
                    playing,
                } => report(LinkPlayerEvent::Progress(ProgressEvent {
                    player_id: None,
                    entry_id: entry.into(),
                    position_ms: unsigned(position_ms),
                    playing,
                })),
                PlayerEvent::Queue(revision) => report(LinkPlayerEvent::Queue(QueueEvent {
                    player_id: None,
                    queue_revision: unsigned(revision),
                })),
                PlayerEvent::ListenClosed => self.deliveries.wake(),
                PlayerEvent::Failed { entry, reason } => {
                    warn!(entry_id = %entry, %reason, "a track could not be played");
                }
            }
        }
    }

    /// Runs `work` on the locked player with cloned store handles (holding no
    /// shared store locks), updates its cached snapshot, and sends what changed.
    pub(super) fn with_player<T>(
        &self,
        mut guard: PlayerGuard<'_>,
        handles: &StoreHandles,
        on: &Slot,
        work: impl FnOnce(
            &mut Player,
            &ServerStore,
            Option<&dyn Catalog>,
        ) -> Result<(T, Vec<PlayerEvent>), ritornel_engine::Error>,
    ) -> Result<T, RpcError> {
        // Read with the player held, as unlinking ends the link with it held:
        // nothing is played from a hub this server has left.
        let hub = self.hub_catalog().map(|hub| hub.local());
        let player = guard.as_mut().ok_or_else(|| on.empty())?;
        let library = local_catalog(handles.library.as_deref(), hub.as_ref());
        let worked = settled(player, |player| work(player, &handles.server, library));
        // Kept with the player held, whatever the call came to: a call that
        // failed may still have changed it.
        self.note_sounding(on, player);
        let rating_changed = self.drain_rating_dirty(on, player, handles.library.as_deref());
        self.refresh_live(on, player);
        let wake_actor = (player.needs_tick() && !on.ticking.load(Ordering::Acquire))
            || on.rating_dirty.load(Ordering::Acquire);
        let (done, mut events) = match worked {
            Ok((done, events)) => (Ok(done), events),
            Err((error, events)) => (Err(refused(error)), events),
        };
        // On a satellite, a master it wants or may have left wakes the puller
        // even when saving or recording the command failed.
        let wants = player.wanted().is_some()
            || (hub.is_some() && (done.is_ok() || events.contains(&PlayerEvent::State)));
        if rating_changed && !events.contains(&PlayerEvent::State) {
            events.push(PlayerEvent::State);
        }
        if !events.is_empty() || done.is_ok() {
            self.publish_player(on, events, Some(player.state()));
        }
        drop(guard);
        if wake_actor {
            on.wake.notify_one();
        }
        if wants {
            self.pulls.wake();
        }
        done
    }

    /// Runs one actor tick on `on` (and drains any deferred rating refresh).
    /// Returns `false` once the slot, server, or stores have shut down.
    pub(super) fn tick_slot(&self, on: &Slot) -> bool {
        let Some(handles) = self.store_handles().filter(|_| !self.is_stopping()) else {
            return false;
        };
        let Ok(mut guard) = on.lock_player() else {
            self.dispose_poisoned_slot(on);
            return false;
        };
        if self.is_stopping() {
            return false;
        }
        let Some(player) = guard.as_mut() else {
            return false;
        };
        let ticked = self.tick_borrowed(on, player, &handles);
        let satellite_display = if handles.library.is_some() {
            if self.drain_rating_dirty(on, player, handles.library.as_deref()) {
                self.publish_state(on, player);
            }
            None
        } else if on.external.is_none() && on.rating_dirty.swap(false, Ordering::AcqRel) {
            player.current_display()
        } else {
            None
        };
        drop(guard);
        if let Some(display) = satellite_display {
            self.apply_satellite_rating(on, display);
        }
        match ticked {
            Ok(()) => {}
            #[cfg(any(test, feature = "test-hooks"))]
            Err(ritornel_engine::Error::FailPoint) => crate::fail_point(),
            Err(failed) => error!(error = %failed, "the player's tick failed"),
        }
        true
    }

    /// One tick of a locked player without holding any store locks: what
    /// the renderer played, checkpoints, and the end of a track.
    /// `Err(FailPoint)` is the crash test's.
    ///
    /// What the tick did is sent before the player is let go, as a
    /// command's is, so that a command carried out just after cannot be
    /// sent first and then be overtaken by the older state.
    pub(super) fn tick_borrowed(
        &self,
        on: &Slot,
        player: &mut Player,
        handles: &StoreHandles,
    ) -> Result<(), ritornel_engine::Error> {
        let hub = self.hub_catalog().map(|hub| hub.local());
        let library = local_catalog(handles.library.as_deref(), hub.as_ref());
        let ticked = settled(player, |player| player.tick(&handles.server, library));
        self.note_sounding(on, player);
        self.refresh_live(on, player);
        // The record's sign follows the player's saves, and nothing
        // else a tick can fail at.
        match player.save_failing() {
            Some(why) => self.listen_unsaved(on.id, why.to_owned()),
            None => self.listen_saved(on.id),
        }
        let (result, events) = match ticked {
            Ok(events) => (Ok(()), events),
            Err((error, events)) => (Err(error), events),
        };
        let state = (!events.is_empty()).then(|| player.state());
        // On a satellite, a master it wants or may have left wakes the puller
        // even when saving or moving on failed.
        let wants =
            player.wanted().is_some() || (hub.is_some() && events.contains(&PlayerEvent::State));
        if !events.is_empty() {
            self.publish_player(on, events, state);
        }
        if wants {
            self.pulls.wake();
        }
        result
    }

    /// One tick of the player: what the renderer played, checkpoints, and
    /// the end of a track. `Err(FailPoint)` is the crash test's.
    #[cfg(test)]
    pub(crate) fn tick_player(&self, on: &Slot) -> Result<(), ritornel_engine::Error> {
        let Some(handles) = self.store_handles() else {
            return Ok(());
        };
        let mut guard = on
            .lock_player()
            .map_err(|err| ritornel_engine::Error::Io(std::io::Error::other(err.message)))?;
        let Some(player) = guard.as_mut() else {
            return Ok(());
        };
        self.tick_borrowed(on, player, &handles)
    }

    /// Tidies a satellite's cache of pulled masters against [`Self::cache_bytes`],
    /// keeping the masters currently held by the local player. Called once as
    /// the server starts, before anything is pulled.
    pub(crate) fn tidy_audio_cache(&self, player: Option<&Player>) {
        let cache = self.audio_cache();
        let keep = player.map_or_else(Vec::new, |player| self.playing_masters(player));
        crate::hub_catalog::tidy(&cache, self.cache_bytes(), &keep);
        self.hub_cache.prune_missing(&cache);
    }

    /// The kept masters the player is on, which the cache never lets go of:
    /// those it has loaded, prepared or been handed to open, and the current
    /// entry's, which it opens again after a restart.
    fn playing_masters(&self, player: &Player) -> Vec<std::path::PathBuf> {
        let mut masters = player.files();
        masters.extend(
            player
                .current_appearance()
                .and_then(|current| self.hub_cache.kept_file(current, &self.audio_cache())),
        );
        masters
    }

    /// On a satellite, reads what the current entry shows, while the player
    /// does not know it: from what is kept here, or from the hub, with the
    /// player let go.
    pub(crate) fn show_current(&self) {
        let Some(hub) = self.hub_catalog() else {
            return;
        };
        let Ok(Some(appearance)) = self
            .own
            .lock_unless_opening()
            .map(|opt| opt.and_then(|guard| guard.as_ref().and_then(Player::unshown)))
        else {
            return;
        };
        let kept = hub.local().track(appearance);
        let track = match kept {
            Ok(Some(track)) => Some(track),
            _ => hub
                .tracks(&[appearance])
                .ok()
                .and_then(|tracks| tracks.into_iter().flatten().next()),
        };
        let Some(track) = track else { return };
        let Ok(Some(mut player)) = self.own.lock_unless_opening() else {
            return;
        };
        // Read through a link that has ended or been made again meanwhile.
        if !self.uplink().is_some_and(|held| hub.is_through(&held)) {
            return;
        }
        if let Some(player) = player.as_mut()
            && player.show(appearance, track)
        {
            self.publish_state(&self.own, player);
        }
    }

    /// Keeps whether the player plays, or is about to, for
    /// [`playing`](Core::playing): with the player held, so that two calls
    /// cannot leave it as the earlier one found it. One that has begun to
    /// takes the media keys back, if it is this server's own.
    fn note_sounding(&self, on: &Slot, player: &Player) {
        let sounds = player.status().wants_sound();
        let sounded = on.sounding.swap(sounds, Ordering::Relaxed);
        if on.external.is_some() {
            if sounds != sounded {
                self.external_sounds(on.id, sounds);
            }
            return;
        }
        #[cfg(feature = "media-session")]
        if sounds && !sounded {
            self.unfollow();
        }
        #[cfg(not(feature = "media-session"))]
        let _ = sounded;
    }

    /// What wakes the pulling of a master the player waits for.
    pub(crate) fn pulls(&self) -> &crate::playback::Wake {
        &self.pulls
    }

    /// Clears in-memory resume and unsaved continuation references to
    /// `listen_id` across every live player here before `server.db` removes or
    /// quarantines the listen. Does not lock `self.stores` or `self.topology`.
    pub(crate) fn forget_live_resumes(&self, listen_id: Id) {
        for slot in self.players_here() {
            let Ok(mut guard) = slot.lock_player() else {
                continue;
            };
            if let Some(player) = guard.as_mut() {
                player.forget_resume(listen_id);
            }
        }
    }

    /// The master the player waits for, with the hub to pull it from:
    /// none on a hub, or while the player waits for nothing. The player is
    /// let go before the pull, so it answers meanwhile.
    pub(crate) fn wanted_master(&self) -> Option<(Fetch, HubCatalog)> {
        let hub = self.hub_catalog()?;
        let guard = self.own.lock_unless_opening().ok()??;
        let fetch = guard.as_ref()?.wanted()?;
        Some((fetch, hub))
    }

    /// Whether the player still waits for `fetch`. While an audio open is in
    /// flight, assume the pull is still wanted so transient stalls do not abort
    /// in-flight transfers.
    pub(crate) fn awaits(&self, fetch: Fetch) -> bool {
        match self.own.lock_unless_opening() {
            Ok(Some(guard)) => guard.as_ref().is_some_and(|player| player.awaits(fetch)),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// The masters on their way from the hub.
    pub(crate) fn masters(&self) -> &crate::masters::Masters {
        &self.masters
    }

    /// Resumes or cancels pulls and trims the cache with the player held.
    /// Returns the next retry delay when eviction still has work to do.
    pub(crate) fn tend_masters(
        &self,
        deferred: &mut Vec<PathBuf>,
        previous_retry: Option<Duration>,
    ) -> Option<Duration> {
        let guard = self.own.lock_unless_opening().ok()??;
        let awaited = guard.as_ref().map_or_else(Vec::new, Player::awaited);
        drop(guard);
        self.masters.let_go_left(&awaited);
        self.masters.go_on(&self.hub_cache);
        let retry = {
            // Acquire the player lock before draining `take_whole` so an open
            // starting concurrently never discards a pending cache trim.
            let player = self.own.lock_unless_opening().ok()??;
            // Read `pulling_kept` before `take_whole`: `begin` records into
            // `whole` before removing from `pulling`, so a master that just
            // promoted cannot slip between the two and be evicted early.
            let pulling = self.masters.pulling_kept();
            let mut keep = self.masters.take_whole();
            let arrived = !keep.is_empty();
            if !arrived && deferred.is_empty() {
                return None;
            }
            keep.extend(pulling);
            if let Some(player) = player.as_ref() {
                keep.extend(self.playing_masters(player));
            }
            if !arrived && deferred.iter().all(|path| keep.contains(path)) {
                return None;
            }
            let remaining =
                crate::hub_catalog::trim(&self.audio_cache(), self.cache_bytes(), &keep);
            let unchanged = !arrived && remaining == *deferred;
            *deferred = remaining;
            (!deferred.is_empty()).then(|| crate::playback::trim_retry(previous_retry, unchanged))
        };
        self.hub_cache.prune_missing(&self.audio_cache());
        retry
    }

    /// Hands the player a master fetched for it, or why it could not be.
    ///
    /// One pulled through a link that has ended or been made again meanwhile
    /// is not handed over: the player, if it waits for it still, asks for it
    /// through the link there is.
    pub(crate) fn master_fetched(
        &self,
        through: &HubCatalog,
        fetch: Fetch,
        outcome: Result<engine::Copy, String>,
    ) {
        let failure_kind = self.hub_cache.take_fetch_failure(fetch.appearance);
        let Some(handles) = self.store_handles() else {
            return;
        };
        let Ok(guard) = self.own.lock_player() else {
            return;
        };
        let handed =
            self.with_player(
                guard,
                &handles,
                &self.own,
                |player, server, library| match outcome {
                    _ if !self.uplink().is_some_and(|held| through.is_through(&held)) => {
                        Ok(((), Vec::new()))
                    }
                    Ok(copy) => Ok(((), player.fetched(fetch, Ok(copy), server, library)?)),
                    Err(why) if failure_kind == Some(FetchFailure::Unreachable) => {
                        Ok(((), player.fetched_unreachable(fetch, why, server)?))
                    }
                    Err(why) => Ok(((), player.fetched(fetch, Err(why), server, library)?)),
                },
            );
        if let Err(error) = handed {
            error!(%error, "a pulled master could not be handed to the player");
        }
    }

    /// On a satellite, the hub's library as its player reads it.
    pub(crate) fn hub_catalog(&self) -> Option<HubCatalog> {
        self.uplink().map(|uplink| self.catalog_through(uplink))
    }

    fn catalog_through(&self, uplink: Arc<crate::uplink::Uplink>) -> HubCatalog {
        HubCatalog::new(
            uplink,
            self.audio_cache(),
            Arc::clone(&self.hub_cache),
            Arc::clone(&self.masters),
        )
    }

    /// Whether `uplink` is this server's link to its hub still.
    pub(super) fn follows(&self, uplink: &Arc<crate::uplink::Uplink>) -> bool {
        self.uplink().is_some_and(|held| Arc::ptr_eq(&held, uplink))
    }

    /// Ensures a satellite has a listener recorded before taking the player
    /// lock, so player commands never issue a `link.tracks` RPC while holding
    /// `self.player`.
    pub(super) fn ensure_satellite_listener(&self, handles: &StoreHandles) -> Result<(), RpcError> {
        if handles.library.is_some() {
            return Ok(());
        }
        if self.take_known_listener(handles, self.own.lock_player()?.as_mut())? {
            return Ok(());
        }
        let Some(uplink) = self.uplink() else {
            return Ok(());
        };
        let hub = self.catalog_through(Arc::clone(&uplink));
        let Some(listener) = hub.first_listener().map_err(refused)? else {
            return Ok(());
        };
        // Re-check under the player lock so a concurrent handoff that set
        // another listener while `first_listener` was in flight is never
        // overwritten on disk or in memory.
        let mut player = self.own.lock_player()?;
        // The link this listener was read through has ended meanwhile, with
        // the player held: it is not the player's to take.
        if !self.follows(&uplink) {
            return Ok(());
        }
        if self.take_known_listener(handles, player.as_mut())? {
            return Ok(());
        }
        set_listener(&handles.server, self.server_id, listener).map_err(refused)?;
        if let Some(player) = player.as_mut() {
            player.set_listener(listener);
        }
        Ok(())
    }

    /// Gives the player, held, the listener `server.db` keeps for it, if it
    /// keeps one. Whether it did.
    fn take_known_listener(
        &self,
        handles: &StoreHandles,
        player: Option<&mut Player>,
    ) -> Result<bool, RpcError> {
        let Some(known) = playback_listener(&handles.server, self.server_id).map_err(refused)?
        else {
            return Ok(false);
        };
        self.hub_cache.record_listener(known);
        if let Some(player) = player {
            player.set_listener(known);
        }
        Ok(true)
    }

    /// On a satellite, validates track appearances against the hub before
    /// taking the player lock and warms `HubCache` with their summaries.
    /// Returns `true` when validation was performed so `Player` skips
    /// `unknown_appearance` under the lock.
    fn validate_satellite_tracks(
        &self,
        handles: &StoreHandles,
        tracks: &[Id],
    ) -> Result<bool, RpcError> {
        if handles.library.is_some() || tracks.is_empty() {
            return Ok(false);
        }
        let Some(hub) = self.hub_catalog() else {
            return Ok(false);
        };
        if hub.unknown_appearance(tracks).map_err(refused)?.is_some() {
            return Err(RpcError::new(ErrorCode::NotFound, "no such track"));
        }
        Ok(true)
    }

    fn lock_own_if_present(
        &self,
    ) -> Result<(std::sync::MutexGuard<'_, ()>, Option<PlayerGuard<'_>>), RpcError> {
        let disposing = super::lock(&self.own.dispose_gate);
        let guard = match self.own.cancel_and_lock_player() {
            Ok(guard) => Some(guard),
            Err(_) if !self.has_player() => None,
            Err(err) => return Err(err),
        };
        Ok((disposing, guard))
    }

    /// Leaves the hub's library `library`, with `unlink`: the player stops, for
    /// no listener, and is held until it is done, so that nothing plays
    /// meanwhile. Its queue stays.
    pub(super) fn leave_library<T>(
        &self,
        server: &ServerStore,
        library: Id,
        unlink: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let (_disposing, mut guard) = self.lock_own_if_present()?;
        self.stop_player(
            server,
            guard.as_deref_mut().and_then(Option::as_mut),
            Some(library),
        )?;
        unlink()
    }

    /// Takes up a hub's library, if `link` links this server to it, and then
    /// follows the hub with `follow`: the player is held meanwhile, and what
    /// was here of another library is let go. Whether it did. Nothing is
    /// touched for a link that is refused.
    pub(super) fn take_library(
        &self,
        server: &ServerStore,
        link: impl FnOnce() -> Result<bool, RpcError>,
        follow: impl FnOnce(),
    ) -> Result<bool, RpcError> {
        let (_disposing, mut guard) = self.lock_own_if_present()?;
        if !link()? {
            return Ok(false);
        }
        // The link is made, whatever becomes of this.
        if let Err(e) =
            self.stop_player(server, guard.as_deref_mut().and_then(Option::as_mut), None)
        {
            error!(error = %e.message, "the player could not be stopped as its library changed");
        }
        self.forget_hub_library();
        follow();
        Ok(true)
    }

    /// Stops the player, held, for no listener, as it leaves `library`.
    /// What it came to is said even should that fail.
    fn stop_player(
        &self,
        server: &ServerStore,
        player: Option<&mut Player>,
        library: Option<Id>,
    ) -> Result<(), RpcError> {
        if let Some(player) = player {
            let left = settled(player, |player| player.leave_library(server, library));
            self.note_sounding(&self.own, player);
            self.refresh_live(&self.own, player);
            let (left, events) = match left {
                Ok(events) => (Ok(()), events),
                Err((error, events)) => (Err(refused(error)), events),
            };
            self.publish_player(&self.own, events, Some(player.state()));
            left?;
        } else if library.is_some() || self.own.player.is_poisoned() || self.own.open.is_poisoned()
        {
            ritornel_playback::clear_listener(server, self.server_id).map_err(refused)?;
        }
        Ok(())
    }

    /// Lets go of what is kept here of a hub's library: the masters pulled,
    /// their index, and its covers.
    pub(super) fn forget_hub_library(&self) {
        self.masters.let_go_unlinked();
        self.hub_cache.clear();
        crate::hub_catalog::empty(&self.audio_cache());
        if let Err(error) = self.covers.clear() {
            warn!(%error, "the hub's covers could not be let go");
        }
    }

    /// Where a satellite keeps the masters it pulls.
    fn audio_cache(&self) -> std::path::PathBuf {
        self.dir.root().join("cache").join("audio")
    }

    /// Resolves a `PlaySource::Query` on the hub via `tracks.list`.
    fn query_from_hub(
        &self,
        session: &Session,
        collection: QueryCollection,
        sort: Option<SortKey>,
        filter: Option<&Filter>,
        text: Option<&str>,
        start_track_id: Option<TrackId>,
    ) -> Result<(Vec<Id>, Option<usize>), RpcError> {
        let QueryCollection::Tracks = collection;
        let uplink = self
            .uplink()
            .ok_or_else(|| refused(ritornel_engine::Error::NoLibrary))?;
        let session = self.shared(session).ok_or_else(|| {
            RpcError::new(
                ErrorCode::Unavailable,
                "the playback query session is closed",
            )
            .with_reason(ErrorReason::QuerySessionClosed)
        })?;
        let check_lib =
            sort == Some(SortKey::Plays) || filter.is_some_and(Filter::reads_mutable_state);
        let as_of_ms = filter
            .is_some_and(Filter::reads_relative_time)
            .then(|| self.clock.now_ms());
        let drifted = |snap: Option<(u64, u64)>, cat: u64, lib: u64| {
            snap.is_some_and(|(c, l)| cat != c || (check_lib && lib != l))
        };
        'retry: for _ in 0..3 {
            let (mut tracks, mut offset, mut snap) = (Vec::new(), 0_usize, None);
            loop {
                let rem = MAX_QUERY_FROM_HUB.saturating_sub(offset);
                let limit = rem.clamp(1, MAX_PAGE_ROWS as usize);
                let page: Page<TrackRow> = forward_typed::<TracksList>(
                    &uplink,
                    &session,
                    &ListParams {
                        text: text.map(str::to_owned),
                        filter: filter.cloned(),
                        sort: sort.clone(),
                        as_of_at_ms: as_of_ms,
                        offset: offset as u64,
                        limit: Some(limit as u64),
                        include_sections: None,
                    },
                )?;
                if drifted(snap, page.catalog_revision, page.library_revision) {
                    continue 'retry;
                }
                snap.get_or_insert((page.catalog_revision, page.library_revision));
                if page.items.is_empty() {
                    break;
                }
                if rem == 0 || offset + page.items.len() > MAX_QUERY_FROM_HUB {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        format!("a remote player accepts at most {MAX_QUERY_FROM_HUB} tracks"),
                    ));
                }
                let got = page.items.len();
                offset += got;
                tracks.extend(page.items.into_iter().map(|s| Id::from(s.track_id)));
                if (offset as u64) >= page.total || got < limit {
                    break;
                }
            }
            let Some(track_id) = start_track_id else {
                return Ok((tracks, None));
            };
            if let Some(pos) = tracks.iter().position(|&id| id == Id::from(track_id)) {
                return Ok((tracks, Some(pos)));
            }
            let located: Located = forward_typed::<TracksLocate>(
                &uplink,
                &session,
                &TracksLocateParams {
                    text: text.map(str::to_owned),
                    filter: filter.cloned(),
                    sort: sort.clone(),
                    as_of_at_ms: as_of_ms,
                    target: TrackLocateTarget::Track { track_id },
                },
            )?;
            if drifted(snap, located.catalog_revision, located.library_revision) {
                continue;
            }
            let pos = located
                .index
                .and_then(|idx| usize::try_from(idx).ok())
                .filter(|&p| p < tracks.len())
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::NotFound, "that song is not in the query")
                })?;
            return Ok((tracks, Some(pos)));
        }
        Err(RpcError::new(
            ErrorCode::Unavailable,
            "the catalog changed while resolving the query",
        ))
    }

    /// Drains/shuts down `on`, cancels Now Playing, and clears `live` and
    /// `sounding` state, returning the player's current appearance if any.
    pub(super) fn drain_slot(&self, on: &Slot) -> Option<Id> {
        let taken = on.take_player_for_shutdown();
        #[cfg(feature = "lastfm")]
        if let Some(lastfm) = self.lastfm() {
            lastfm.cancel_now_playing(on.id);
        }
        let current = match taken {
            Some(super::external::TakenPlayer::Healthy(mut player)) => {
                if let Some(server) = self.with_stores(|stores| Arc::clone(&stores.server)) {
                    shutdown_and_log(on, &mut player, &server);
                }
                player.current_appearance()
            }
            Some(super::external::TakenPlayer::Poisoned(player)) => {
                drop(player);
                None
            }
            None => None,
        };
        *super::lock(&on.live) = None;
        if on.sounding.swap(false, Ordering::Relaxed) && on.external.is_some() {
            self.external_sounds(on.id, false);
        }
        current
    }

    /// Disposes a poisoned slot while the server stays live: signals its
    /// actor to exit (keeping its join handle intact for shutdown), flushes
    /// any still-healthy `Player`'s listen/place, and clears `live`,
    /// `sounding`, and `players.list` / presence summary state.
    pub(super) fn dispose_poisoned_slot(&self, on: &Slot) {
        if !on.open.is_poisoned() && !on.player.is_poisoned() {
            return;
        }
        let _disposal = self.enter_disposal();
        let _disposing = super::lock(&on.dispose_gate);
        on.signal_stop_actor();
        let _ = self.drain_slot(on);
        if on.external.is_some() {
            self.set_external_summary(on, Self::idle_summary());
        } else {
            self.has_player.store(false, Ordering::SeqCst);
            self.clear_local_summary();
            #[cfg(feature = "media-session")]
            self.show_in_media_session(None);
        }
    }

    /// Stops the player for a clean shutdown: the open listen is closed as
    /// `shutdown` and the position saved. Returns the player actor task handle
    /// so the caller can await its exit before closing stores.
    pub(crate) fn shutdown_player(&self) -> Option<tokio::task::JoinHandle<()>> {
        let _disposing = super::lock(&self.own.dispose_gate);
        let actor = self.own.stop_actor();
        let current = self.drain_slot(&self.own);
        self.own.open.close();
        self.has_player.store(false, Ordering::SeqCst);
        if self.hub_catalog().is_some() {
            self.hub_cache.keep_shown(current);
        }
        actor
    }

    /// A request for the player: the command, and how its answer is
    /// written.
    fn request<M: Method>(&self, key: Id, params: &M::Params) -> Result<Request, RpcError> {
        self.request_with_fingerprint::<M>(key, fingerprint::<M>(params)?)
    }

    fn request_with_fingerprint<M: Method>(
        &self,
        key: Id,
        fp: Fingerprint,
    ) -> Result<Request, RpcError> {
        Ok(Request {
            command: Command {
                id: key,
                fingerprint: fp,
            },
            method: M::NAME,
            answer: Box::new(move |summary| {
                let changed = PlaybackChanged {
                    receipt: Receipt::done(key.into(), None),
                    queue_revision: unsigned(summary.queue_revision),
                    entry_id: summary.entry.map(Into::into),
                };
                // These few fields always write.
                serde_json::to_string(&changed).unwrap_or_default()
            }),
        })
    }

    fn parse_stored<M: Method>(stored: &str) -> Result<PlaybackChanged, RpcError> {
        serde_json::from_str(stored).map_err(|error| {
            RpcError::new(
                ErrorCode::Internal,
                format!(
                    "the stored result of {} could not be read: {error}",
                    M::NAME
                ),
            )
        })
    }

    /// Takes a snapshot and opens the live feed under the same player lock
    /// commands and ticks hold while publishing. The first live event is newer
    /// than the snapshot. Historical track starts are never synthesized.
    pub(crate) fn player_feed(&self) -> Result<PlayerFeed, RpcError> {
        // Either read the live state and subscribe under `own.player`, or
        // subscribe while holding `own.live` and observing an active open so
        // `refresh_live` + `publish_player` cannot reorder revisions across the
        // snapshot/stream boundary or drop an open's state event. Serve the
        // last published state (not synthetic `Buffering`) so a silent
        // same-output reopen cannot strand subscribers in `Buffering`.
        let (snapshot, rx) = loop {
            if !self.has_player() {
                break (None, self.player_events());
            }
            if let Some(player) = self.own.lock_unless_opening()? {
                let s = player.as_ref().map(|p| {
                    (
                        self.playback_state(&self.own, &p.state()),
                        p.progress_playing(),
                    )
                });
                break (s, self.player_events());
            }
            let live = super::lock(&self.own.live);
            if !self.own.open.is_opening() {
                continue;
            }
            let s = live.as_ref().map(|l| (l.state.clone(), l.progress_playing));
            break (s, self.player_events());
        };
        let Some((state, playing)) = snapshot else {
            return Ok((Vec::new(), rx));
        };
        let mut events = vec![
            LinkPlayerEvent::Playback(Box::new(PlaybackEvent {
                player_id: None,
                state: state.clone(),
            })),
            LinkPlayerEvent::Queue(QueueEvent {
                player_id: None,
                queue_revision: state.queue_revision,
            }),
        ];
        if let Some(entry_id) = state.entry_id {
            events.push(LinkPlayerEvent::Progress(ProgressEvent {
                player_id: None,
                entry_id,
                position_ms: state.position_ms,
                playing,
            }));
        }
        Ok((events, rx))
    }

    pub(super) fn playback_get(&self, on: &Slot) -> Result<PlaybackState, RpcError> {
        if let Some(player) = on.lock_unless_opening()? {
            let player = player.as_ref().ok_or_else(|| on.empty())?;
            return Ok(self.playback_state(on, &player.state()));
        }
        if let Some(mut state) = super::lock(&on.live).as_ref().map(|l| l.state.clone()) {
            state.status = PlaybackStatus::Buffering;
            return Ok(state);
        }
        Err(on.empty())
    }

    fn answered_before_fp(
        handles: &StoreHandles,
        method_name: &str,
        key: Id,
        fp: Fingerprint,
    ) -> Result<Option<PlaybackChanged>, RpcError> {
        let command = Command {
            id: key,
            fingerprint: fp,
        };
        let Some(stored) = handles.server.stored_result(command).map_err(refused)? else {
            return Ok(None);
        };
        serde_json::from_str(&stored).map(Some).map_err(|error| {
            RpcError::new(
                ErrorCode::Internal,
                format!("the stored result of {method_name} could not be read: {error}"),
            )
        })
    }

    /// What a command carried out before answered, read before anything it
    /// names is resolved, as the query it played from may have changed since.
    /// The write checks again, for one sent twice at once.
    fn answered_before<M: Method>(
        handles: &StoreHandles,
        key: Id,
        params: &M::Params,
    ) -> Result<Option<PlaybackChanged>, RpcError> {
        Self::answered_before_fp(handles, M::NAME, key, fingerprint::<M>(params)?)
    }

    /// The tracks a source names.
    fn source_tracks(
        &self,
        handles: &StoreHandles,
        session: &Session,
        source: &PlaySource,
        start: Option<u32>,
    ) -> Result<Resolved, RpcError> {
        let start = start.map(|start| usize::try_from(start).unwrap_or(usize::MAX));
        match source {
            PlaySource::Tracks { track_ids } => Ok((
                track_ids.iter().map(|&id| id.into()).collect(),
                (ContextKind::Manual, None),
                start,
            )),
            PlaySource::Release { release_id } => {
                let id = Id::from(*release_id);
                let tracks = match handles.library.as_deref() {
                    Some(lib) => lib.release_tracks(id),
                    None => self
                        .hub_catalog()
                        .ok_or_else(|| refused(ritornel_engine::Error::NoLibrary))?
                        .release_tracks(id),
                }
                .map_err(refused)?
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no such release"))?;
                Ok((
                    tracks.iter().map(|track| track.appearance).collect(),
                    (ContextKind::Album, Some(id)),
                    start,
                ))
            }
            PlaySource::Query {
                collection,
                sort,
                filter,
                text,
                start_track_id,
            } => {
                if start.is_some() && start_track_id.is_some() {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        "specify either start or startTrackId, not both",
                    ));
                }
                let (tracks, query_start) = if self.uplink().is_some() {
                    self.query_from_hub(
                        session,
                        *collection,
                        sort.clone(),
                        filter.as_ref(),
                        text.as_deref(),
                        *start_track_id,
                    )?
                } else {
                    let library = handles
                        .library
                        .as_deref()
                        .ok_or_else(|| refused(ritornel_engine::Error::NoLibrary))?;
                    library
                        .resolve_playback_query(
                            *collection,
                            sort.clone(),
                            filter.as_ref(),
                            text.as_deref(),
                            *start_track_id,
                        )
                        .map_err(list_error)?
                };
                Ok((tracks, (ContextKind::Query, None), query_start.or(start)))
            }
        }
    }

    /// Resolves tracks, context, start index, and satellite validation before
    /// acquiring the player lock for `playback.play` and a `queue.edit` that adds.
    fn resolve_tracks(
        &self,
        handles: &StoreHandles,
        session: &Session,
        source: &PlaySource,
        start: Option<u32>,
        context: Option<PlayContext>,
    ) -> Result<(Resolved, bool), RpcError> {
        let (tracks, default_context, start) =
            self.source_tracks(handles, session, source, start)?;
        let already_known = matches!(
            source,
            PlaySource::Query { .. } | PlaySource::Release { .. }
        );
        let validated = !already_known && self.validate_satellite_tracks(handles, &tracks)?;
        if !tracks.is_empty() {
            self.ensure_satellite_listener(handles)?;
        }
        let context = context.map_or(default_context, |c| (c.kind(), c.reference()));
        Ok(((tracks, context, start), already_known || validated))
    }

    fn ensure_player(&self, on: &Slot) -> Result<(), RpcError> {
        if on.external.is_none() && !self.has_player() {
            return Err(no_player());
        }
        Ok(())
    }

    fn precheck_player<M: Method>(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        key: Id,
        params: &M::Params,
    ) -> Result<Option<PlaybackChanged>, RpcError> {
        self.ensure_player(on)?;
        Self::answered_before::<M>(handles, key, params)
    }

    fn apply_load_action<M: Method>(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        session: &Session,
        cmd: (Id, Fingerprint),
        loaded: (Vec<Id>, (ContextKind, Option<Id>), bool),
        action: LoadTracksAction,
    ) -> Result<PlaybackChanged, RpcError> {
        let ((key, fp), (tracks, context, known), actor) = (cmd, loaded, session.public_id());
        let context = (context_kind(context.0), context.1);
        self.command_with_fingerprint::<M>(handles, on, key, fp, |p, r, s, l| match action {
            LoadTracksAction::Play { start, shuffle } => p.play(
                r,
                PlayTracks {
                    tracks,
                    start: start.map(|n| usize::try_from(n).unwrap_or(usize::MAX)),
                    context,
                    actor,
                    shuffle,
                    known,
                },
                s,
                l,
            ),
            LoadTracksAction::Add {
                place,
                expected_revision,
                play_if_empty,
            } => p.add(
                r,
                expected_revision.map(signed),
                AddTracks {
                    known,
                    tracks,
                    place: queue_place(place),
                    context,
                    actor,
                    play_if_empty: play_if_empty.unwrap_or(false),
                },
                s,
                l,
            ),
        })
    }

    pub(super) fn playback_play(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        session: &Session,
        params: &PlaybackPlayParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let key: Id = params.command_id.into();
        if let Some(answer) = self.precheck_player::<PlaybackPlay>(handles, on, key, params)? {
            return Ok(answer);
        }
        let ((tracks, context, start), known) = self.resolve_tracks(
            handles,
            session,
            &params.source,
            params.start,
            params.context,
        )?;
        self.apply_load_action::<PlaybackPlay>(
            handles,
            on,
            session,
            (key, fingerprint::<PlaybackPlay>(params)?),
            (tracks, context, known),
            LoadTracksAction::Play {
                start: start.map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
                shuffle: params.shuffle,
            },
        )
    }

    /// `player.loadTracks`: applies hub-resolved tracks on a linked satellite player.
    pub(super) fn player_load_tracks(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        session: &Session,
        params: &PlayerLoadTracksParams,
    ) -> Result<PlaybackChanged, RpcError> {
        self.ensure_player(on)?;
        let key: Id = params.command_id.into();
        let effective_fp = ritornel_contract::hex::decode_array::<32>(&params.command_fingerprint)
            .map(Fingerprint::from_bytes)
            .ok_or_else(|| RpcError::new(ErrorCode::Invalid, "invalid commandFingerprint"))?;
        if let Some(answer) =
            Self::answered_before_fp(handles, PlayerLoadTracks::NAME, key, effective_fp)?
        {
            return Ok(answer);
        }
        let tracks: Vec<Id> = params.track_ids.iter().map(|&id| id.into()).collect();
        if !tracks.is_empty() {
            self.ensure_satellite_listener(handles)?;
        }
        let context = (params.context.kind(), params.context.reference());
        self.apply_load_action::<PlayerLoadTracks>(
            handles,
            on,
            session,
            (key, effective_fp),
            (tracks, context, true),
            params.action,
        )
    }

    pub(super) fn playback_pause(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        params: &PlaybackCommandParams,
    ) -> Result<PlaybackChanged, RpcError> {
        self.cancel_command::<PlaybackPause>(
            handles,
            on,
            params.command_id.into(),
            params,
            None,
            |player, request, server, _| player.pause(request, server),
        )
    }

    pub(super) fn playback_resume(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        params: &PlaybackCommandParams,
    ) -> Result<PlaybackChanged, RpcError> {
        if let Some(answer) =
            self.precheck_player::<PlaybackResume>(handles, on, params.command_id.into(), params)?
        {
            return Ok(answer);
        }
        self.ensure_satellite_listener(handles)?;
        self.command::<PlaybackResume>(
            handles,
            on,
            params.command_id.into(),
            params,
            |player, request, server, library| player.resume(request, server, library),
        )
    }

    pub(super) fn playback_stop(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        params: &PlaybackCommandParams,
    ) -> Result<PlaybackChanged, RpcError> {
        self.cancel_command::<PlaybackStop>(
            handles,
            on,
            params.command_id.into(),
            params,
            None,
            |player, request, server, _| player.stop(request, server),
        )
        .inspect_err(|_| self.dispose_poisoned_slot(on))
    }

    pub(super) fn playback_seek(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        params: &PlaybackSeekParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let position = i64::try_from(params.position_ms).unwrap_or(i64::MAX);
        let entry = params.entry_id;
        self.command::<PlaybackSeek>(
            handles,
            on,
            params.command_id.into(),
            params,
            |player, request, server, library| {
                player.seek(request, entry.into(), position, server, library)
            },
        )
    }

    pub(super) fn playback_skip(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        params: &PlaybackSkipParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let direction = match params.direction {
            SkipDirection::Next => Direction::Next,
            SkipDirection::Previous => Direction::Previous,
        };
        let from = params.from_entry_id;
        self.command::<PlaybackSkip>(
            handles,
            on,
            params.command_id.into(),
            params,
            |player, request, server, library| {
                player.skip(request, from.into(), direction, server, library)
            },
        )
    }

    pub(super) fn queue_window(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        params: &QueueWindowParams,
    ) -> Result<QueueWindow, RpcError> {
        let order = match params.order.unwrap_or(QueueOrder::Queue) {
            QueueOrder::Queue => Order::Queue,
            QueueOrder::Play => Order::Play,
            QueueOrder::UpNext => Order::UpNext,
        };
        let limit = usize::try_from(params.limit.unwrap_or(100).min(MAX_WINDOW)).unwrap_or(0);
        let offset = usize::try_from(params.offset).unwrap_or(usize::MAX);
        let (page, revision) = {
            let player = on.lock_player()?;
            let player = player.as_ref().ok_or_else(|| on.empty())?;
            (
                player.window(order, offset, limit),
                player.state().queue_revision,
            )
        };
        let appearances: Vec<Id> = page
            .entries
            .iter()
            .map(|(_, appearance, _)| *appearance)
            .collect();
        let local = handles
            .library
            .as_deref()
            .map(|library| library.tracks(&appearances).map_err(refused));
        let shown = match local {
            Some(result) => result?,
            None => match self.hub_catalog() {
                Some(hub) => match hub.tracks(&appearances) {
                    Ok(tracks) => tracks,
                    Err(ritornel_engine::Error::HubUnreachable(_)) => {
                        hub.local().tracks(&appearances).map_err(refused)?
                    }
                    Err(error) => return Err(refused(error)),
                },
                None => Vec::new(),
            },
        };
        let entries = page
            .entries
            .into_iter()
            .enumerate()
            .map(|(at, (entry_id, appearance, failed))| QueueEntry {
                entry_id: entry_id.into(),
                track: shown
                    .get(at)
                    .and_then(Option::as_ref)
                    .map_or_else(|| bare(appearance), track),
                failed_reason: failed,
            })
            .collect();
        Ok(QueueWindow {
            queue_revision: unsigned(revision),
            total: page.total as u64,
            current_index: page.current.and_then(|index| u32::try_from(index).ok()),
            entries,
        })
    }

    /// Runs a command of the player's and answers with where it is after.
    fn command<M: Method>(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        key: Id,
        params: &M::Params,
        act: impl FnOnce(
            &mut Player,
            Request,
            &ServerStore,
            Option<&dyn Catalog>,
        ) -> Result<Done, ritornel_engine::Error>,
    ) -> Result<PlaybackChanged, RpcError> {
        self.command_with_fingerprint::<M>(handles, on, key, fingerprint::<M>(params)?, act)
    }

    fn command_with_fingerprint<M: Method>(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        key: Id,
        fp: Fingerprint,
        act: impl FnOnce(
            &mut Player,
            Request,
            &ServerStore,
            Option<&dyn Catalog>,
        ) -> Result<Done, ritornel_engine::Error>,
    ) -> Result<PlaybackChanged, RpcError> {
        let request = self.request_with_fingerprint::<M>(key, fp)?;
        let done =
            self.with_player(on.lock_player()?, handles, on, |player, server, library| {
                let done = act(player, request, server, library)?;
                let events = done.events.clone();
                Ok((done, events))
            })?;
        Self::parse_stored::<M>(&done.answer)
    }

    /// Runs a cancelling command (`pause`, `stop`, `clear`), serializing under
    /// `on.cancel_gate` and validating idempotency and optional queue revision
    /// before interrupting an active audio open. When `expected_queue_rev` is
    /// set, cancels only an open epoch observed while the stored queue revision
    /// still matches `expected`, so a stale clear can never cancel a newer
    /// `playback.play`.
    fn cancel_command<M: Method>(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        key: Id,
        params: &M::Params,
        expected_queue_rev: Option<i64>,
        act: impl FnOnce(
            &mut Player,
            Request,
            &ServerStore,
            Option<&dyn Catalog>,
        ) -> Result<Done, ritornel_engine::Error>,
    ) -> Result<PlaybackChanged, RpcError> {
        let _gate = super::lock(&on.cancel_gate);
        let guard = if let Some(expected) = expected_queue_rev {
            loop {
                if let Some(answer) = self.precheck_player::<M>(handles, on, key, params)? {
                    return Ok(answer);
                }
                let ep = on.open.active_epoch();
                let current = playback_queue_revision(&handles.server, on.id).map_err(refused)?;
                if current != expected {
                    return Err(refused(ritornel_engine::Error::StaleQueue { current }));
                }
                if let Some(ep) = ep {
                    on.open.cancel_and_wait_epoch(ep);
                    continue;
                }
                if let Some(guard) = on.lock_unless_opening()? {
                    break guard;
                }
            }
        } else {
            if let Some(answer) = self.precheck_player::<M>(handles, on, key, params)? {
                return Ok(answer);
            }
            on.cancel_and_lock_player()?
        };
        let request = self.request::<M>(key, params)?;
        let done = self.with_player(guard, handles, on, |player, server, library| {
            let done = act(player, request, server, library)?;
            let events = done.events.clone();
            Ok((done, events))
        })?;
        Self::parse_stored::<M>(&done.answer)
    }

    /// Refuses a volume for an external player that takes none, before the
    /// call makes that player. A set answered before is answered again.
    pub(super) fn fixed_volume_answer(
        &self,
        handles: &StoreHandles,
        external: Option<Id>,
        params: &PlaybackSetParams,
    ) -> Result<Option<PlaybackChanged>, RpcError> {
        if params.volume.is_none() || !external.is_some_and(|id| self.has_fixed_volume(id)) {
            return Ok(None);
        }
        let answer =
            Self::answered_before::<PlaybackSet>(handles, params.command_id.into(), params)?;
        answer.map(Some).ok_or_else(|| {
            RpcError::new(ErrorCode::Invalid, "this player has fixed volume output")
                .with_reason(ErrorReason::FixedVolume)
        })
    }

    pub(super) fn playback_set(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        params: &PlaybackSetParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let settings = Settings {
            volume: params.volume,
            muted: params.muted,
            shuffle: params.shuffle,
            repeat: params.repeat.map(repeat_of),
        };
        self.command::<PlaybackSet>(
            handles,
            on,
            params.command_id.into(),
            params,
            |player, request, server, _| player.set(request, settings, server),
        )
    }

    pub(super) fn playback_jump(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        params: &PlaybackJumpParams,
    ) -> Result<PlaybackChanged, RpcError> {
        if let Some(answer) =
            self.precheck_player::<PlaybackJump>(handles, on, params.command_id.into(), params)?
        {
            return Ok(answer);
        }
        self.ensure_satellite_listener(handles)?;
        let entry = params.entry_id;
        self.command::<PlaybackJump>(
            handles,
            on,
            params.command_id.into(),
            params,
            |player, request, server, library| player.jump(request, entry.into(), server, library),
        )
    }

    pub(super) fn queue_add(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        session: &Session,
        edit: &QueueEditParams,
        params: &QueueAddParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let key: Id = params.command_id.into();
        if let Some(answer) = self.precheck_player::<QueueEdit>(handles, on, key, edit)? {
            return Ok(answer);
        }
        let action = LoadTracksAction::Add {
            place: params.place,
            expected_revision: params.expected_revision,
            play_if_empty: params.play_if_empty,
        };
        let ((tracks, context, _), known) =
            self.resolve_tracks(handles, session, &params.source, None, params.context)?;
        self.apply_load_action::<QueueEdit>(
            handles,
            on,
            session,
            (key, fingerprint::<QueueEdit>(edit)?),
            (tracks, context, known),
            action,
        )
    }

    pub(super) fn queue_remove(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        edit: &QueueEditParams,
        params: &QueueRemoveParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let expected = params.expected_revision.map(signed);
        let entries: Vec<Id> = params.entry_ids.iter().map(|&id| id.into()).collect();
        self.command::<QueueEdit>(
            handles,
            on,
            params.command_id.into(),
            edit,
            |player, request, server, library| {
                player.remove(request, expected, &entries, server, library)
            },
        )
    }

    pub(super) fn queue_move(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        edit: &QueueEditParams,
        params: &QueueMoveParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let expected = params.expected_revision.map(signed);
        let entries: Vec<Id> = params.entry_ids.iter().map(|&id| id.into()).collect();
        let place = queue_place(params.place);
        self.command::<QueueEdit>(
            handles,
            on,
            params.command_id.into(),
            edit,
            |player, request, server, _| {
                player.move_entries(request, expected, &entries, place, server)
            },
        )
    }

    pub(super) fn queue_clear(
        &self,
        handles: &StoreHandles,
        on: &Slot,
        edit: &QueueEditParams,
        params: &QueueClearParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let expected = params.expected_revision.map(signed);
        self.cancel_command::<QueueEdit>(
            handles,
            on,
            params.command_id.into(),
            edit,
            expected,
            |player, request, server, _| player.clear(request, expected, server),
        )
    }

    /// Reads again what the listener said of the playing song, after a local
    /// hub rating write, and tells the clients if it changed. Never blocks on a
    /// stalled audio open.
    pub(super) fn said_again(&self, stores: &Stores) {
        let Some(library) = self.library_in(stores) else {
            return;
        };
        for on in self.players_here() {
            on.rating_dirty.store(true, Ordering::Release);
            match on.try_lock_player() {
                Ok(Some(mut guard)) => {
                    if let Some(player) = guard.as_mut()
                        && self.drain_rating_dirty(&on, player, Some(&*library))
                    {
                        self.publish_state(&on, player);
                    }
                }
                Ok(None) => on.wake.notify_one(),
                Err(_) => {}
            }
        }
    }

    /// `sources.items`: the tracks of the files under a path in one of
    /// this server's roots.
    pub(super) fn sources_tracks(
        &self,
        stores: &Stores,
        params: &SourcesItemsParams,
    ) -> Result<SourceItems, RpcError> {
        let path = Path::new(&params.path);
        if !path.is_absolute() {
            return Err(RpcError::new(ErrorCode::Invalid, "the path is absolute")
                .with_detail("field", "path"));
        }
        let sources = self.sources_list(stores, true)?;
        let Some((root, relative)) = containing_root(path, &sources.sources) else {
            return Err(RpcError::new(
                ErrorCode::NotFound,
                "This path is outside the music folders. Choose a file or folder inside one.",
            ));
        };
        let rel = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let server_id = self.server_id;
        let tracks = self.library(stores, |library| {
            folder_tracks(library, root, &rel, server_id).map_err(refused)
        })?;
        Ok(SourceItems {
            tracks: tracks.iter().map(track).collect(),
        })
    }
}

/// Choose the deepest local root containing `path`.
///
/// Try raw prefix matching first (skipping remainders with `..`) so linked
/// files inside a root, offline roots, and virtual drives keep their stored
/// paths without touching the filesystem. Fall back to canonicalizing both
/// sides only when no raw root matches, handling symlinked roots and Windows
/// verbatim paths.
fn containing_root<'a>(path: &Path, sources: &'a [Source]) -> Option<(&'a str, PathBuf)> {
    let raw = sources
        .iter()
        .filter_map(|source| {
            let root = Path::new(source.path.as_ref()?);
            let relative = path.strip_prefix(root).ok()?;
            if relative
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return None;
            }
            Some((root.components().count(), source.name.as_str(), relative))
        })
        .max_by_key(|(depth, _, _)| *depth)
        .map(|(_, name, relative)| (name, relative.to_owned()));
    if raw.is_some() {
        return raw;
    }
    let path = path.canonicalize().ok()?;
    sources
        .iter()
        .filter_map(|source| {
            let root = Path::new(source.path.as_ref()?).canonicalize().ok()?;
            let relative = path.strip_prefix(&root).ok()?;
            Some((root.components().count(), source.name.as_str(), relative))
        })
        .max_by_key(|(depth, _, _)| *depth)
        .map(|(_, name, relative)| (name, relative.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(name: &str, path: &Path) -> Source {
        Source {
            source_id: (Id::from_bytes([1; 16])).into(),
            name: name.to_owned(),
            kind: ritornel_contract::SourceKind::Folder,
            path: Some(path.to_str().unwrap().to_owned()),
        }
    }

    #[test]
    fn paths_resolve_to_the_deepest_available_root() {
        let temp = tempfile::tempdir().unwrap();
        let album = temp.path().join("album");
        std::fs::create_dir(&album).unwrap();
        let track = album.join("track.flac");
        std::fs::write(&track, []).unwrap();
        let nested = [
            source("missing", &temp.path().join("gone")),
            source("album", &album),
            source("all", temp.path()),
        ];
        assert_eq!(
            containing_root(&track, &nested),
            Some(("album", PathBuf::from("track.flac")))
        );
        assert_eq!(
            containing_root(&album.join(".."), &nested),
            Some(("all", PathBuf::new()))
        );
        // Non-canonical stored root still matches a canonicalized track via fallback.
        let unnormalized = [
            source("missing", &temp.path().join("gone")),
            source("album", &album.join("..").join("album")),
        ];
        assert_eq!(
            containing_root(&track.canonicalize().unwrap(), &unnormalized),
            Some(("album", PathBuf::from("track.flac")))
        );
    }

    #[test]
    fn offline_paths_match_their_raw_root_without_touching_disk() {
        let temp = tempfile::tempdir().unwrap();
        let offline = temp.path().join("unmounted");
        let sources = [source("offline", &offline)];
        assert_eq!(
            containing_root(&offline.join("album").join("01.flac"), &sources),
            Some(("offline", PathBuf::from("album").join("01.flac")))
        );
        assert_eq!(
            containing_root(&offline.join("..").join("elsewhere"), &sources),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_file_inside_a_root_keeps_its_own_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("music");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let target = outside.join("01.flac");
        std::fs::write(&target, []).unwrap();
        let link = root.join("01.flac");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let sources = [source("music", &root)];
        assert_eq!(
            containing_root(&link, &sources),
            Some(("music", PathBuf::from("01.flac")))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_root_matches_its_target_and_rejects_escape_on_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("music");
        std::fs::create_dir(&root).unwrap();
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let sources = [source("music", &link)];
        assert_eq!(
            containing_root(&root, &sources),
            Some(("music", PathBuf::new()))
        );
        std::os::unix::fs::symlink(temp.path(), root.join("outside")).unwrap();
        assert_eq!(containing_root(&root.join("outside"), &sources), None);
    }

    #[test]
    fn every_context_kind_is_one_the_engine_has() {
        for kind in [
            ContextKind::Manual,
            ContextKind::Album,
            ContextKind::Artist,
            ContextKind::Playlist,
            ContextKind::Query,
            ContextKind::Agent,
        ] {
            let wire = serde_json::to_value(kind).unwrap();
            assert_eq!(wire, context_kind(kind).as_str());
        }
    }

    #[test]
    fn leave_library_without_player_creates_no_playback_session() {
        let (absent, _scratch) = crate::testing::core();
        absent
            .with_stores(|s| {
                absent.leave_library(s.server(), Id::from_bytes([1; 16]), || Ok(()))?;
                let sessions: i64 = s
                    .server
                    .read(|db| {
                        Ok(db
                            .query_row("SELECT count(*) FROM playback_session", [], |r| r.get(0))?)
                    })
                    .unwrap();
                assert_eq!(sessions, 0);
                Ok::<_, RpcError>(())
            })
            .unwrap()
            .unwrap();
    }

    #[test]
    fn leave_library_clears_listener_after_disposal() {
        use ritornel_engine::{OsEntropy, SystemClock};
        use ritornel_playback::{
            CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, LocalAudioBackend, PlayerSetup,
            SystemTimekeeper,
        };

        let (core, _scratch) = crate::testing::core();
        let server_id = core.server_id();
        let listener = Id::from_bytes([7; 16]);
        let entry_id = Id::from_bytes([8; 16]);
        let appearance_id = Id::from_bytes([9; 16]);
        let entry_row = core
            .with_stores(|s| {
                let setup = PlayerSetup {
                    server_id,
                    player_id: server_id,
                    device: None,
                    platform: None,
                    run: Id::from_bytes([0xbc; 16]),
                    clock: Arc::new(SystemClock),
                    timekeeper: Arc::new(SystemTimekeeper),
                    entropy: Arc::new(OsEntropy),
                    checkpoint_every_ms: CHECKPOINT_EVERY_MS,
                    close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
                };
                let player = Player::restore(
                    setup,
                    Box::new(LocalAudioBackend::new(ritornel_playback::Output::Null {
                        speed: 1,
                    })),
                    s.server(),
                    None,
                )
                .unwrap()
                .0;
                core.set_player(player);
                ritornel_playback::set_listener(&s.server, server_id, listener).unwrap();
                s.server
                    .transact(move |tx, now_ms, _| {
                        tx.execute(
                            "INSERT INTO queue_entry
                             (id, public_uuid, player_uuid, track_uuid, position,
                              context_kind, added_at_ms)
                             VALUES (42, ?1, ?2, ?3, 0, 'manual', ?4)",
                            (
                                entry_id.as_bytes(),
                                server_id.as_bytes(),
                                appearance_id.as_bytes(),
                                now_ms,
                            ),
                        )?;
                        tx.execute(
                            "UPDATE playback_session SET current_entry_id = 42, position_ms = 1234
                             WHERE player_uuid = ?1",
                            [server_id.as_bytes()],
                        )?;
                        Ok(42_i64)
                    })
                    .unwrap()
            })
            .unwrap();

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            core.poison_open_for_test();
        }));
        core.dispose_poisoned_slot(&core.own);
        assert!(!core.has_player());

        core.with_stores(|s| core.leave_library(s.server(), Id::from_bytes([1; 16]), || Ok(())))
            .unwrap()
            .unwrap();
        let (remaining_listener, remaining_entry, remaining_pos): (
            Option<Vec<u8>>,
            Option<i64>,
            i64,
        ) = core
            .with_stores(|s| {
                s.server
                    .read(|db| {
                        Ok(db.query_row(
                            "SELECT listener_uuid, current_entry_id, position_ms
                             FROM playback_session WHERE player_uuid = ?1",
                            [core.server_id().as_bytes()],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )?)
                    })
                    .unwrap()
            })
            .unwrap();
        assert_eq!(remaining_listener, None);
        assert_eq!(remaining_entry, Some(entry_row));
        assert_eq!(remaining_pos, 0);
    }

    #[tokio::test]
    async fn wait_disposals_waits_for_active_disposal() {
        let (core, _scratch) = crate::testing::core();
        let guard = core.enter_disposal();
        tokio::select! {
            biased;
            () = core.wait_disposals() => panic!("wait_disposals returned while disposal active"),
            () = std::future::ready(()) => {}
        }
        drop(guard);
        tokio::time::timeout(std::time::Duration::from_secs(60), core.wait_disposals())
            .await
            .expect("wait_disposals must complete once disposal guard drops");
    }

    #[test]
    fn lock_own_if_present_waits_for_active_disposal() {
        use std::sync::atomic::AtomicBool;
        let (core, _scratch) = crate::testing::core();
        core.has_player.store(true, Ordering::SeqCst);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            core.poison_open_for_test();
        }));
        let disposing = crate::dispatch::lock(&core.own.dispose_gate);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let acquired = Arc::new(AtomicBool::new(false));
        let acquired_wait = Arc::clone(&acquired);
        let core_wait = Arc::clone(&core);
        let waiter = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            let res = core_wait
                .lock_own_if_present()
                .map(|(_g, opt)| opt.is_none());
            acquired_wait.store(true, Ordering::SeqCst);
            res
        });
        entered_rx.recv().unwrap();
        assert!(!acquired.load(Ordering::SeqCst));

        core.has_player.store(false, Ordering::SeqCst);
        drop(disposing);
        assert!(
            waiter.join().unwrap().unwrap(),
            "lock_own_if_present must succeed with None after active disposal finishes"
        );
        assert!(acquired.load(Ordering::SeqCst));
    }

    #[test]
    fn dispose_poisoned_slot_succeeds_while_topology_locks_held() {
        use ritornel_playback::{
            CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, LocalAudioBackend, Output, PlayerSetup,
            SystemTimekeeper,
        };
        let (core, _scratch) = crate::testing::core();
        core.with_stores(|s| {
            let setup = PlayerSetup {
                server_id: core.server_id(),
                player_id: core.server_id(),
                device: None,
                platform: None,
                run: Id::from_bytes([0x5a; 16]),
                clock: Arc::clone(&core.clock),
                timekeeper: Arc::new(SystemTimekeeper),
                entropy: Arc::clone(&core.entropy),
                checkpoint_every_ms: CHECKPOINT_EVERY_MS,
                close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
            };
            let player = Player::restore(
                setup,
                Box::new(LocalAudioBackend::new(Output::Null { speed: 1 })),
                s.server(),
                None,
            )
            .unwrap()
            .0;
            core.set_player(player);
        })
        .unwrap();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            core.poison_open_for_test();
        }));

        let _stores_guard = core.stores.read().unwrap();
        let _transition = core.lock_role_transition();
        let _topology = super::super::lock(&core.topology);

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let core_dispose = Arc::clone(&core);
        let worker = std::thread::spawn(move || {
            core_dispose.dispose_poisoned_slot(&core_dispose.own);
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("dispose_poisoned_slot must not acquire topology locks");
        worker.join().unwrap();
        assert!(!core.has_player());
    }

    #[test]
    fn leave_library_after_shutdown_clears_listener_state() {
        use ritornel_playback::{
            CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, LocalAudioBackend, Output, PlayerSetup,
            SystemTimekeeper,
        };
        let (core, _scratch) = crate::testing::core();
        let (server_id, listener, entry_id, appearance_id, listen_id) = (
            core.server_id(),
            Id::from_bytes([0x12; 16]),
            Id::from_bytes([0x13; 16]),
            Id::from_bytes([0x14; 16]),
            Id::from_bytes([0x15; 16]),
        );
        core.with_stores(|s| {
            let setup = PlayerSetup {
                server_id,
                player_id: server_id,
                device: None,
                platform: None,
                run: Id::from_bytes([0x16; 16]),
                clock: Arc::clone(&core.clock),
                timekeeper: Arc::new(SystemTimekeeper),
                entropy: Arc::clone(&core.entropy),
                checkpoint_every_ms: CHECKPOINT_EVERY_MS,
                close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
            };
            let player = Player::restore(
                setup,
                Box::new(LocalAudioBackend::new(Output::Null { speed: 1 })),
                s.server(),
                None,
            )
            .unwrap()
            .0;
            core.set_player(player);
            ritornel_playback::set_listener(&s.server, server_id, listener).unwrap();
            s.server
                .transact(move |tx, now_ms, _| {
                    tx.execute(
                        "INSERT INTO queue_entry
                         (id, public_uuid, player_uuid, track_uuid, position,
                          context_kind, added_at_ms)
                         VALUES (7, ?1, ?2, ?3, 0, 'manual', ?4)",
                        (
                            entry_id.as_bytes(),
                            server_id.as_bytes(),
                            appearance_id.as_bytes(),
                            now_ms,
                        ),
                    )?;
                    tx.execute(
                        "UPDATE playback_session
                         SET current_entry_id = 7, position_ms = 9000, resume_observation_uuid = ?2
                         WHERE player_uuid = ?1",
                        (server_id.as_bytes(), listen_id.as_bytes()),
                    )?;
                    Ok(())
                })
                .unwrap();
        })
        .unwrap();

        let _ = core.shutdown_player();
        core.with_stores(|s| core.leave_library(s.server(), Id::from_bytes([1; 16]), || Ok(())))
            .unwrap()
            .unwrap();
        let row: (Option<Vec<u8>>, i64, Option<Vec<u8>>) = core
            .with_stores(|s| {
                s.server
                    .read(|db| {
                        Ok(db.query_row(
                            "SELECT listener_uuid, position_ms, resume_observation_uuid
                             FROM playback_session WHERE player_uuid = ?1",
                            [server_id.as_bytes()],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )?)
                    })
                    .unwrap()
            })
            .unwrap();
        assert_eq!(row, (None, 0, None));
    }

    fn fail_playback_session_updates(server: &ServerStore) {
        server
            .transact(|tx, _, _| {
                tx.execute_batch(
                    "CREATE TRIGGER fail_playback_session_update
                     BEFORE UPDATE ON playback_session
                     BEGIN
                         SELECT RAISE(ABORT, 'place save failed');
                     END;",
                )?;
                Ok(())
            })
            .unwrap();
    }

    fn satellite_core_with_player(listener: Id) -> (Arc<Core>, crate::testing::Scratch) {
        use ritornel_playback::{
            CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, LocalAudioBackend, Output, PlayerSetup,
            SystemTimekeeper,
        };
        let (core, scratch) = crate::testing::core();
        let uplink = Arc::new(crate::uplink::wait_tests::uplink());
        super::super::lock(&core.topology).topology = super::super::Topology::Satellite(uplink);
        core.with_stores(|s| {
            ritornel_playback::set_listener(&s.server, core.server_id(), listener).unwrap();
            let setup = PlayerSetup {
                server_id: core.server_id(),
                player_id: core.server_id(),
                device: None,
                platform: None,
                run: Id::from_bytes([0x61; 16]),
                clock: Arc::clone(&core.clock),
                timekeeper: Arc::new(SystemTimekeeper),
                entropy: Arc::clone(&core.entropy),
                checkpoint_every_ms: CHECKPOINT_EVERY_MS,
                close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
            };
            let player = Player::restore(
                setup,
                Box::new(LocalAudioBackend::new(Output::Null { speed: 1 })),
                s.server(),
                None,
            )
            .unwrap()
            .0;
            core.set_player(player);
        })
        .unwrap();
        (core, scratch)
    }

    fn request(byte: u8) -> Request {
        Request {
            command: Command {
                id: Id::from_bytes([byte; 16]),
                fingerprint: Fingerprint::of("test", &[byte]),
            },
            method: "test",
            answer: Box::new(|_| "{}".to_owned()),
        }
    }

    #[derive(Debug, Default)]
    struct NotArrivedSeekRenderer {
        span: u64,
    }

    impl ritornel_playback::Renderer for NotArrivedSeekRenderer {
        fn rate(&self) -> u32 {
            48_000
        }
        fn name(&self) -> String {
            "test".to_owned()
        }
        fn channels(&self) -> u32 {
            2
        }
        fn load(
            &mut self,
            _path: &Path,
            _facts: ritornel_playback::FileFacts,
            _meta: &ritornel_playback::TrackMeta,
            _start_ms: u64,
            span: u64,
        ) -> Result<ritornel_playback::Format, ritornel_playback::RenderError> {
            self.span = span;
            Ok(ritornel_playback::Format {
                codec: "flac".to_owned(),
                sample_rate_hz: 48_000,
                channels: 2,
                bits: Some(16),
                duration_ms: Some(180_000),
            })
        }
        fn play(&mut self) {}
        fn pause(&mut self) {}
        fn seek(
            &mut self,
            _of: u64,
            _position_ms: u64,
            _span: u64,
        ) -> Result<(), ritornel_playback::RenderError> {
            Err(ritornel_playback::RenderError {
                reason: "not_arrived",
                message: "still arriving".to_owned(),
                fault: None,
            })
        }
        fn unload(&mut self) {
            self.span = 0;
        }
        fn drain(&mut self) -> Vec<ritornel_playback::Event> {
            Vec::new()
        }
        fn progress(&self) -> ritornel_playback::Progress {
            ritornel_playback::Progress {
                span: self.span,
                ..ritornel_playback::Progress::default()
            }
        }
        fn now(&self) -> u64 {
            0
        }
    }

    struct OneCopyCatalog {
        listener: Id,
        appearance: Id,
        path: PathBuf,
    }

    impl Catalog for OneCopyCatalog {
        fn track(
            &self,
            appearance: Id,
        ) -> Result<Option<ritornel_playback::TrackDisplay>, ritornel_engine::Error> {
            Ok((appearance == self.appearance)
                .then(|| ritornel_playback::TrackDisplay::new(appearance)))
        }
        fn tracks(
            &self,
            appearances: &[Id],
        ) -> Result<Vec<Option<ritornel_playback::TrackDisplay>>, ritornel_engine::Error> {
            appearances.iter().map(|&id| self.track(id)).collect()
        }
        fn unknown_appearance(
            &self,
            appearances: &[Id],
        ) -> Result<Option<Id>, ritornel_engine::Error> {
            Ok(appearances
                .iter()
                .copied()
                .find(|&id| id != self.appearance))
        }
        fn said_again(
            &self,
            _track: &mut ritornel_playback::TrackDisplay,
        ) -> Result<(), ritornel_engine::Error> {
            Ok(())
        }
        fn release_tracks(
            &self,
            _release: Id,
        ) -> Result<Option<Vec<ritornel_playback::TrackDisplay>>, ritornel_engine::Error> {
            Ok(None)
        }
        fn copies(
            &self,
            appearance: Id,
            _server: Id,
        ) -> Result<Vec<ritornel_playback::Copy>, ritornel_engine::Error> {
            if appearance != self.appearance {
                return Ok(Vec::new());
            }
            Ok(vec![ritornel_playback::Copy::fetched(
                Id::from_bytes([0x31; 16]),
                1,
                Id::from_bytes([0x32; 16]),
                180_000,
                self.path.clone(),
                ritornel_playback::FileFacts {
                    size_bytes: 1024,
                    mtime_ms: 0,
                },
            )])
        }
        fn first_listener(&self) -> Result<Option<Id>, ritornel_engine::Error> {
            Ok(Some(self.listener))
        }
    }

    #[test]
    fn settled_emits_state_and_progress_when_paused_seek_fails_to_save() {
        use ritornel_playback::{
            CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, PlayTracks, PlayerSetup, SystemTimekeeper,
        };
        let (core, scratch) = crate::testing::core();
        let listener = Id::from_bytes([0x21; 16]);
        let appearance = Id::from_bytes([0x22; 16]);
        let catalog = OneCopyCatalog {
            listener,
            appearance,
            path: scratch.path().join("track.flac"),
        };
        let handles = core.store_handles().unwrap();
        ritornel_playback::set_listener(&handles.server, core.server_id(), listener).unwrap();
        let setup = PlayerSetup {
            server_id: core.server_id(),
            player_id: core.server_id(),
            device: None,
            platform: None,
            run: Id::from_bytes([0x23; 16]),
            clock: Arc::clone(&core.clock),
            timekeeper: Arc::new(SystemTimekeeper),
            entropy: Arc::clone(&core.entropy),
            checkpoint_every_ms: CHECKPOINT_EVERY_MS,
            close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
        };
        let mut player = Player::restore(
            setup,
            Box::new(NotArrivedSeekRenderer::default()),
            &handles.server,
            None,
        )
        .unwrap()
        .0;
        player
            .play(
                request(1),
                PlayTracks {
                    tracks: vec![appearance],
                    start: Some(0),
                    context: (ritornel_playback::ContextKind::Manual, None),
                    actor: None,
                    shuffle: None,
                    known: true,
                },
                &handles.server,
                Some(&catalog),
            )
            .unwrap();
        player.pause(request(2), &handles.server).unwrap();
        let entry = player.state().current.unwrap().entry_id;
        assert_eq!(player.state().status, ritornel_playback::Status::Paused);
        assert_eq!(player.state().seeks, 0);

        fail_playback_session_updates(&handles.server);
        let (_, events) = settled(&mut player, |player| {
            player.seek(request(3), entry, 45_000, &handles.server, Some(&catalog))
        })
        .expect_err("seek should fail when saving playback_session fails");

        assert_eq!(player.state().status, ritornel_playback::Status::Paused);
        assert_eq!(player.state().position_ms, 45_000);
        assert_eq!(player.state().seeks, 1);
        assert!(
            events.contains(&PlayerEvent::State),
            "settled must emit State after a failed paused seek, got {events:?}"
        );
        assert!(
            events.contains(&PlayerEvent::Progress {
                entry,
                position_ms: 45_000,
                playing: false,
            }),
            "settled must emit Progress at the new position, got {events:?}"
        );
    }

    #[tokio::test]
    async fn with_player_wakes_pulls_when_failed_command_wants_fetch() {
        use ritornel_playback::{AddTracks, Place};
        let listener = Id::from_bytes([0x41; 16]);
        let appearance = Id::from_bytes([0x42; 16]);
        let (core, _scratch) = satellite_core_with_player(listener);
        let handles = core.store_handles().unwrap();
        {
            let hub = core.hub_catalog().unwrap().local();
            let mut guard = core.own.lock_player().unwrap();
            guard
                .as_mut()
                .unwrap()
                .add(
                    request(10),
                    None,
                    AddTracks {
                        known: true,
                        tracks: vec![appearance],
                        place: Place::End,
                        context: (ritornel_playback::ContextKind::Manual, None),
                        actor: None,
                        play_if_empty: false,
                    },
                    &handles.server,
                    Some(&hub),
                )
                .unwrap();
        }
        fail_playback_session_updates(&handles.server);
        let _ = core.pulls().wait(std::time::Duration::ZERO);

        let guard = core.own.lock_player().unwrap();
        let result = core.with_player(guard, &handles, &core.own, |player, server, library| {
            player
                .resume(request(11), server, library)
                .map(|done| ((), done.events))
        });
        assert!(result.is_err(), "resume must fail when place save fails");
        assert!(
            core.own
                .lock_player()
                .unwrap()
                .as_ref()
                .unwrap()
                .wanted()
                .is_some(),
            "player must still await the satellite fetch"
        );
        assert!(
            core.pulls().wait(std::time::Duration::ZERO),
            "with_player must wake pulls even when saving failed"
        );
    }

    #[tokio::test]
    async fn tick_borrowed_wakes_pulls_when_failed_tick_wants_fetch() {
        use ritornel_contract::{
            HandoffEntry, HandoffSnapshot, LinkHandoffParams, PlayContext, PlaybackMoveParams,
            Repeat as WireRepeat,
        };
        let listener = Id::from_bytes([0x51; 16]);
        let appearance = Id::from_bytes([0x52; 16]);
        let entry = Id::from_bytes([0x53; 16]);
        let (core, _scratch) = satellite_core_with_player(listener);
        let handles = core.store_handles().unwrap();
        let load = LinkHandoffParams::Load {
            movement: PlaybackMoveParams {
                command_id: Id::from_bytes([0x54; 16]).into(),
                from_player_id: Id::from_bytes([0x55; 16]).into(),
                to_player_id: core.server_id().into(),
                entry_id: entry.into(),
            },
            handoff_id: Id::from_bytes([0x56; 16]).into(),
            snapshot: Some(HandoffSnapshot {
                entries: vec![HandoffEntry {
                    entry_id: entry.into(),
                    track_id: appearance.into(),
                    context: PlayContext::Manual,
                    shuffle_position: None,
                }],
                entry_id: entry.into(),
                position_ms: 0,
                playing: true,
                shuffle: false,
                repeat: WireRepeat::Off,
                observation_id: None,
                listener_id: Some(listener.into()),
                queue_revision: 1,
            }),
        };
        {
            let mut guard = core.own.lock_player().unwrap();
            guard
                .as_mut()
                .unwrap()
                .handoff(load, &handles.server, &mut Vec::new())
                .unwrap();
        }
        fail_playback_session_updates(&handles.server);
        let _ = core.pulls().wait(std::time::Duration::ZERO);

        let result = core.tick_player(&core.own);
        assert!(result.is_err(), "tick must fail when place save fails");
        assert!(
            core.own
                .lock_player()
                .unwrap()
                .as_ref()
                .unwrap()
                .wanted()
                .is_some(),
            "player must still await the satellite fetch"
        );
        assert!(
            core.pulls().wait(std::time::Duration::ZERO),
            "tick_borrowed must wake pulls even when saving failed"
        );
    }
}
