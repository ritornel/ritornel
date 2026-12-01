//! The player's calls: `playback.*`, `queue.*` and `sources.tracks`, and
//! the events the player sends. See "Commands, playback, and jobs" in
//! docs/internals/contract.md and docs/internals/playback.md.
//!
//! A server with no output has no player, and answers the player's calls
//! with `unsupported` ("Audio pipeline" in docs/internals/playback.md).

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use ritornel_contract::methods::{
    Method, PlaybackJump, PlaybackPause, PlaybackPlay, PlaybackResume, PlaybackSeek, PlaybackSet,
    PlaybackSkip, PlaybackStop, QueueAdd, QueueClear, QueueMove, QueueRemove,
};
use ritornel_contract::{
    ContextKind, CopyInUse, ErrorCode, Id, LinkPlayerEvent, ListKind, OutputInfo, OutputMode,
    OutputProblem, PlaySource, PlaybackChanged, PlaybackCommandParams, PlaybackEvent,
    PlaybackJumpParams, PlaybackPlayParams, PlaybackSeekParams, PlaybackSetParams,
    PlaybackSkipParams, PlaybackState, PlaybackStatus, ProgressEvent, QueueAddParams,
    QueueClearParams, QueueEntry, QueueEvent, QueueMoveParams, QueueOrder, QueuePlace,
    QueueRemoveParams, QueueWindow, QueueWindowParams, Receipt, ReceiptStatus, Repeat, RpcError,
    SkipDirection, Source, SourceTracks, SourcesTracksParams, TrackSummary,
};
use ritornel_engine::playback::{
    self as engine, AddTracks, Catalog, Direction, Done, Fetch, Order, Place, PlayTracks, Player,
    PlayerEvent, PlayerState, Request, Settings, Status, TrackDisplay,
};
use ritornel_engine::{Command, LibraryStore, ServerStore};
use tracing::{error, warn};

use crate::hub_catalog::{DEFAULT_CACHE_BYTES, FetchFailure, HubCatalog, LocalHubCatalog};

use super::external::{External, Slot};
use super::lists::expired;
use super::{Core, Stores, fingerprint};
use crate::session::Session;

/// What the player reads the library through while the player lock is held:
/// `library.db` on a hub, and the non-blocking local cache on a satellite so
/// no hub RPC ever runs while `self.player` is locked.
fn local_catalog<'a>(
    library: Option<&'a LibraryStore>,
    hub: Option<&'a LocalHubCatalog>,
) -> Option<&'a dyn Catalog> {
    match (library, hub) {
        (Some(library), _) => Some(library),
        (None, Some(hub)) => Some(hub),
        (None, None) => None,
    }
}

/// The most rows a view read from the hub to be played may have.
pub(super) const MAX_VIEW_FROM_HUB: usize = 20_000;

/// The rows one window of a view read from the hub asks for: the most the
/// contract sends at once.
const MAX_WINDOW_ROWS: usize = crate::views::MAX_WINDOW_ROWS as usize;

/// The most queue entries one `queue.window` returns.
const MAX_WINDOW: u32 = 500;

fn unsigned(number: i64) -> u64 {
    u64::try_from(number).unwrap_or(0)
}

pub(super) fn signed(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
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
        other => RpcError::new(ErrorCode::Internal, other.to_string()),
    }
}

pub(super) fn no_player() -> RpcError {
    RpcError::new(
        ErrorCode::Unsupported,
        "this server has no audio output, so it has no player",
    )
    .with_detail("reason", "no_player")
}

/// A track as the contract shows it.
pub(super) fn track(display: &TrackDisplay) -> TrackSummary {
    let number = |value: Option<i64>| value.and_then(|value| u32::try_from(value).ok());
    TrackSummary {
        appearance_id: display.appearance,
        recording_id: display.recording,
        release_id: display.release,
        title: display.title.clone(),
        artist: display.artist.clone(),
        album: display.album.clone(),
        disc_number: number(display.disc),
        track_number: number(display.track),
        duration_ms: display.duration_ms.and_then(|ms| u64::try_from(ms).ok()),
        art_id: display.art,
        rating: display.rating.and_then(|value| u32::try_from(value).ok()),
        loved: display.loved,
    }
}

/// An appearance the library no longer shows: its ID and nothing else.
fn bare(appearance: Id) -> TrackSummary {
    TrackSummary {
        appearance_id: appearance,
        recording_id: None,
        release_id: None,
        title: None,
        artist: None,
        album: None,
        disc_number: None,
        track_number: None,
        duration_ms: None,
        art_id: None,
        rating: None,
        loved: false,
    }
}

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
        self.player_state_changed(&self.playback_state(&self.own, &player.state()));
        *self.own.lock() = Some(player);
        self.has_player.store(true, Ordering::SeqCst);
        self.ticks.wake();
    }

    /// Whether the server has a player.
    pub(crate) fn has_player(&self) -> bool {
        self.has_player.load(Ordering::SeqCst)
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
            entry_id: current.map(|now| now.entry_id),
            index: current.and_then(|now| u32::try_from(now.index).ok()),
            track: current.and_then(|now| now.track.as_ref().map(track)),
            copy: format.map(|format| CopyInUse {
                server_id: self.server_id,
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
                    since: failing.since_ms,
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
                            self.external_state_changed(on, &playback);
                        } else {
                            self.player_state_changed(&playback);
                        }
                        report(LinkPlayerEvent::Playback(Box::new(PlaybackEvent {
                            player: None,
                            state: playback,
                        })));
                        #[cfg(feature = "media-session")]
                        if on.external.is_none() {
                            self.show_in_media_session(state);
                        }
                    }
                }
                PlayerEvent::Began {
                    appearance,
                    duration_ms,
                } => {
                    report(LinkPlayerEvent::Began {
                        appearance_id: appearance,
                        duration_ms: unsigned(duration_ms),
                    });
                }
                PlayerEvent::Progress {
                    entry,
                    position_ms,
                    playing,
                } => report(LinkPlayerEvent::Progress(ProgressEvent {
                    player: None,
                    entry_id: entry,
                    position_ms: unsigned(position_ms),
                    playing,
                })),
                PlayerEvent::Queue(revision) => report(LinkPlayerEvent::Queue(QueueEvent {
                    player: None,
                    queue_revision: unsigned(revision),
                })),
                PlayerEvent::ListenClosed => self.deliveries.wake(),
                PlayerEvent::Failed { entry, reason } => {
                    warn!(entry_id = %entry, %reason, "a track could not be played");
                }
            }
        }
    }

    /// Runs `work` on the player with the stores, and sends what changed.
    pub(super) fn with_player<T>(
        &self,
        stores: &Stores,
        on: &Slot,
        work: impl FnOnce(
            &mut Player,
            &ServerStore,
            Option<&dyn Catalog>,
        ) -> Result<(T, Vec<PlayerEvent>), ritornel_engine::Error>,
    ) -> Result<T, RpcError> {
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let mut player = on.lock();
        // Read with the player held, as unlinking ends the link with it held:
        // nothing is played from a hub this server has left.
        let hub = self.hub_catalog().map(|hub| hub.local());
        let player = player.as_mut().ok_or_else(|| on.empty())?;
        let worked = work(
            player,
            &stores.server,
            local_catalog(library.as_ref(), hub.as_ref()),
        );
        // Kept with the player held, whatever the call came to: a call that
        // failed may still have changed it.
        self.note_sounding(on, player);
        let (done, events) = worked.map_err(refused)?;
        let state = player.state();
        // On a satellite, a master it may have left is let go of too.
        let wants = player.wanted().is_some() || hub.is_some();
        drop(library);
        self.publish_player(on, events, Some(state));
        if wants {
            self.pulls.wake();
        }
        Ok(done)
    }

    /// One tick of the player: what the renderer played, checkpoints, and
    /// the end of a track. `Err(FailPoint)` is the crash test's.
    ///
    /// What the tick did is sent before the player is let go, as a
    /// command's is, so that a command carried out just after cannot be
    /// sent first and then be overtaken by the older state.
    pub(crate) fn tick_player(&self, on: &Slot) -> Result<(), ritornel_engine::Error> {
        let ticked = self.with_stores(|stores| {
            let library = stores
                .library
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let mut player = on.lock();
            let hub = self.hub_catalog().map(|hub| hub.local());
            let Some(player) = player.as_mut() else {
                return Ok(());
            };
            let ticked = player.tick(
                &stores.server,
                local_catalog(library.as_ref(), hub.as_ref()),
            );
            self.note_sounding(on, player);
            // The record's sign follows the player's saves, and nothing
            // else a tick can fail at.
            match player.save_failing() {
                Some(why) => self.listen_unsaved(on.id, why.to_owned()),
                None => self.listen_saved(on.id),
            }
            let events = ticked?;
            let state = (!events.is_empty()).then(|| player.state());
            // On a satellite, a master it may have left is let go of too.
            let wants = player.wanted().is_some()
                || (hub.is_some() && events.contains(&PlayerEvent::State));
            drop(library);
            self.publish_player(on, events, state);
            if wants {
                self.pulls.wake();
            }
            Ok(())
        });
        ticked.unwrap_or(Ok(()))
    }

    /// The most a satellite's cache of pulled masters holds, in bytes: the
    /// `cache_size` setting, or [`DEFAULT_CACHE_BYTES`] without one.
    /// The cache is tidied here, as the server starts and before anything
    /// is pulled.
    pub(crate) fn set_cache_bytes(&self, bytes: Option<u64>) {
        let bytes = bytes.unwrap_or(DEFAULT_CACHE_BYTES);
        let _ = self.cache_bytes.set(bytes);
        let cache = self.audio_cache();
        let keep = self
            .own
            .lock()
            .as_ref()
            .map_or_else(Vec::new, |player| self.playing_masters(player));
        crate::hub_catalog::tidy(&cache, bytes, &keep);
        self.hub_cache.prune_missing(&cache);
    }

    /// The kept masters the player is on, which the cache never lets go of:
    /// those it has loaded and prepared, and the current entry's, which it
    /// opens again after a restart.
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
        let Some(appearance) = self.own.lock().as_ref().and_then(Player::unshown) else {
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
        let mut player = self.own.lock();
        // Read through a link that has ended or been made again meanwhile.
        if !self.uplink().is_some_and(|held| hub.is_through(&held)) {
            return;
        }
        if let Some(player) = player.as_mut()
            && player.show(appearance, track)
        {
            let state = player.state();
            self.publish_player(&self.own, vec![PlayerEvent::State], Some(state));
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
            self.media_plays_here();
        }
        #[cfg(not(feature = "media-session"))]
        let _ = sounded;
    }

    /// For the tests alone: how long the audio route waits before each
    /// chunk of a master.
    pub(crate) fn set_audio_pace(&self, pace: Option<std::time::Duration>) {
        if let Some(pace) = pace {
            let _ = self.audio_pace.set(pace);
        }
    }

    /// How long the audio route waits before each chunk: none but in tests.
    pub(crate) fn audio_pace(&self) -> Option<std::time::Duration> {
        self.audio_pace.get().copied()
    }

    /// What wakes the pulling of a master the player waits for.
    pub(crate) fn pulls(&self) -> &crate::playback::Wake {
        &self.pulls
    }

    /// The master the player waits for, with the hub to pull it from:
    /// none on a hub, or while the player waits for nothing. The player is
    /// let go before the pull, so it answers meanwhile.
    pub(crate) fn wanted_master(&self) -> Option<(Fetch, HubCatalog)> {
        let hub = self.hub_catalog()?;
        let fetch = self.own.lock().as_ref()?.wanted()?;
        Some((fetch, hub))
    }

    /// Whether the player still waits for `fetch`.
    pub(crate) fn awaits(&self, fetch: Fetch) -> bool {
        self.own
            .lock()
            .as_ref()
            .is_some_and(|player| player.awaits(fetch))
    }

    /// The masters on their way from the hub.
    pub(crate) fn masters(&self) -> &crate::masters::Masters {
        &self.masters
    }

    /// Lets go of the masters the player has left, goes on with those that were
    /// cut off, where the hub may answer, and brings the cache within its limit, if a master has come whole since
    /// it last was: with the player held, so that nothing it is opening can be
    /// let go meanwhile.
    pub(crate) fn tend_masters(&self) {
        let awaited = self
            .own
            .lock()
            .as_ref()
            .map_or_else(Vec::new, Player::awaited);
        self.masters.let_go_left(&awaited);
        self.masters.go_on(&self.hub_cache);
        let whole = self.masters.take_whole();
        if whole.is_empty() {
            return;
        }
        {
            let player = self.own.lock();
            let mut keep = whole;
            if let Some(player) = player.as_ref() {
                keep.extend(self.playing_masters(player));
            }
            let limit = self
                .cache_bytes
                .get()
                .copied()
                .unwrap_or(DEFAULT_CACHE_BYTES);
            crate::hub_catalog::trim(&self.audio_cache(), limit, &keep);
        }
        self.hub_cache.prune_missing(&self.audio_cache());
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
        let handed = self.with_stores(|stores| {
            self.with_player(stores, &self.own, |player, server, library| match outcome {
                _ if !self.uplink().is_some_and(|held| through.is_through(&held)) => {
                    Ok(((), Vec::new()))
                }
                Ok(copy) => Ok(((), player.fetched(fetch, Ok(copy), server, library)?)),
                Err(why) if failure_kind == Some(FetchFailure::Unreachable) => {
                    Ok(((), player.fetched_unreachable(fetch, why, server)?))
                }
                Err(why) => Ok(((), player.fetched(fetch, Err(why), server, library)?)),
            })
        });
        if let Some(Err(error)) = handed {
            error!(%error, "a pulled master could not be handed to the player");
            // What it came to is said all the same.
            let player = self.own.lock();
            let state = player.as_ref().map(Player::state);
            self.publish_player(&self.own, vec![PlayerEvent::State], state);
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
    pub(super) fn ensure_satellite_listener(&self, stores: &Stores) -> Result<(), RpcError> {
        let has_library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if has_library {
            return Ok(());
        }
        if self.take_known_listener(stores, &mut self.own.lock())? {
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
        let mut player = self.own.lock();
        // The link this listener was read through has ended meanwhile, with
        // the player held: it is not the player's to take.
        if !self.follows(&uplink) {
            return Ok(());
        }
        if self.take_known_listener(stores, &mut player)? {
            return Ok(());
        }
        stores
            .server
            .set_listener(self.server_id, listener)
            .map_err(refused)?;
        if let Some(player) = player.as_mut() {
            player.set_listener(listener);
        }
        Ok(())
    }

    /// Gives the player, held, the listener `server.db` keeps for it, if it
    /// keeps one. Whether it did.
    fn take_known_listener(
        &self,
        stores: &Stores,
        player: &mut Option<Player>,
    ) -> Result<bool, RpcError> {
        let Some(known) = stores
            .server
            .playback_listener(self.server_id)
            .map_err(refused)?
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
    fn validate_satellite_tracks(&self, stores: &Stores, tracks: &[Id]) -> Result<bool, RpcError> {
        let has_library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if has_library || tracks.is_empty() {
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

    /// Leaves the hub's library `library`, with `unlink`: the player stops, for
    /// no listener, and is held until it is done, so that nothing plays
    /// meanwhile. Its queue stays.
    pub(super) fn leave_library<T>(
        &self,
        stores: &Stores,
        library: Id,
        unlink: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let mut player = self.own.lock();
        self.stop_player(stores, &mut player, Some(library))?;
        unlink()
    }

    /// Takes up a hub's library, if `link` links this server to it, and then
    /// follows the hub with `follow`: the player is held meanwhile, and what
    /// was here of another library is let go. Whether it did. Nothing is
    /// touched for a link that is refused.
    pub(super) fn take_library(
        &self,
        stores: &Stores,
        link: impl FnOnce() -> Result<bool, RpcError>,
        follow: impl FnOnce(),
    ) -> Result<bool, RpcError> {
        let mut player = self.own.lock();
        if !link()? {
            return Ok(false);
        }
        // The link is made, whatever becomes of this.
        if let Err(error) = self.stop_player(stores, &mut player, None) {
            error!(error = %error.message, "the player could not be stopped as its library changed");
        }
        self.forget_hub_library();
        follow();
        Ok(true)
    }

    /// Stops the player, held, for no listener, as it leaves `library`.
    fn stop_player(
        &self,
        stores: &Stores,
        player: &mut Option<Player>,
        library: Option<Id>,
    ) -> Result<(), RpcError> {
        if let Some(player) = player {
            let events = player
                .leave_library(&stores.server, library)
                .map_err(refused)?;
            self.note_sounding(&self.own, player);
            self.publish_player(&self.own, events, Some(player.state()));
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

    /// The songs of a view the session holds at the hub, in order, preserving
    /// `None` for gone rows so start-index checks match [`Self::songs_from_view`].
    fn view_from_hub(&self, session: &Session, view: &str) -> Result<Vec<Option<Id>>, RpcError> {
        let (Some(uplink), Some(session)) = (self.uplink(), self.shared(session)) else {
            return Err(expired(view));
        };
        let (mut ids, mut offset) = (Vec::new(), 0_usize);
        loop {
            let remaining = MAX_VIEW_FROM_HUB.saturating_sub(offset);
            let limit = if remaining == 0 {
                1
            } else {
                remaining.min(MAX_WINDOW_ROWS)
            };
            let params = serde_json::json!({
                "view": view,
                "offset": offset,
                "limit": limit,
            });
            let window: ritornel_contract::ListWindow =
                serde_json::from_value(uplink.forward(&session, "list.window", Some(params))?)
                    .map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
            if window.rows.is_empty() {
                break;
            }
            if remaining == 0 || offset + window.rows.len() > MAX_VIEW_FROM_HUB {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    format!("a remote player accepts at most {MAX_VIEW_FROM_HUB} view rows"),
                ));
            }
            let got = window.rows.len();
            offset += got;
            for row in window.rows {
                match row {
                    ritornel_contract::Row::Song(song) => ids.push(Some(song.appearance_id)),
                    // Preserve gone slots so start checks match songs_from_view.
                    ritornel_contract::Row::Gone(_) => ids.push(None),
                    _ => {
                        return Err(RpcError::new(
                            ErrorCode::Invalid,
                            "only a list of songs can be played",
                        ));
                    }
                }
            }
            if got < limit {
                break;
            }
        }
        Ok(ids)
    }

    /// Stops the player for a clean shutdown: the open listen is closed as
    /// `shutdown` and the position saved.
    pub(crate) fn shutdown_player(&self) {
        #[cfg(feature = "lastfm")]
        if let Some(lastfm) = self.lastfm() {
            lastfm.cancel_now_playing(self.server_id);
        }
        let done = self.with_stores(|stores| {
            let mut player = self.own.lock();
            player.as_mut().map(|player| {
                player
                    .shutdown(&stores.server)
                    .map(|_| player.save_failing().map(str::to_owned))
            })
        });
        if self.hub_catalog().is_some() {
            let current = self
                .own
                .lock()
                .as_ref()
                .and_then(Player::current_appearance);
            self.hub_cache.keep_shown(current);
        }
        match done {
            Some(Some(Err(failed))) => {
                error!(error = %failed, "the player could not save where it was");
            }
            Some(Some(Ok(Some(why)))) => {
                error!(error = %why, "the player could not save its listens");
            }
            _ => {}
        }
    }

    /// A request for the player: the command, and how its answer is
    /// written.
    fn request<M: Method>(&self, key: Id, params: &M::Params) -> Result<Request, RpcError> {
        Ok(Request {
            command: Command {
                id: key,
                fingerprint: fingerprint::<M>(params)?,
            },
            method: M::NAME,
            answer: Box::new(move |summary| {
                let changed = PlaybackChanged {
                    receipt: Receipt {
                        command_id: key,
                        status: ReceiptStatus::Done,
                        revision: None,
                    },
                    queue_revision: unsigned(summary.queue_revision),
                    entry_id: summary.entry,
                };
                // These few fields always write.
                serde_json::to_string(&changed).unwrap_or_default()
            }),
        })
    }

    fn answer_of<M: Method>(done: &Done) -> Result<PlaybackChanged, RpcError> {
        serde_json::from_str(&done.answer).map_err(|error| {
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
    pub(crate) fn player_feed(
        &self,
    ) -> (
        Vec<LinkPlayerEvent>,
        tokio::sync::broadcast::Receiver<(Id, LinkPlayerEvent)>,
    ) {
        let player = self.own.lock();
        let mut snapshot = Vec::new();
        if let Some(player) = player.as_ref() {
            let state = self.playback_state(&self.own, &player.state());
            let queue_revision = state.queue_revision;
            let progress = state.entry_id.map(|entry_id| ProgressEvent {
                player: None,
                entry_id,
                position_ms: state.position_ms,
                playing: player.progress_playing(),
            });
            snapshot.push(LinkPlayerEvent::Playback(Box::new(PlaybackEvent {
                player: None,
                state,
            })));
            snapshot.push(LinkPlayerEvent::Queue(QueueEvent {
                player: None,
                queue_revision,
            }));
            snapshot.extend(progress.map(LinkPlayerEvent::Progress));
        }
        (snapshot, self.player_events())
    }

    pub(super) fn playback_get(&self, on: &Slot) -> Result<PlaybackState, RpcError> {
        let player = on.lock();
        let player = player.as_ref().ok_or_else(|| on.empty())?;
        Ok(self.playback_state(on, &player.state()))
    }

    /// What a command carried out before answered, read before anything it
    /// names is resolved, as the view it played from may have ended since.
    /// The write checks again, for one sent twice at once.
    fn answered_before<M: Method>(
        stores: &Stores,
        key: Id,
        params: &M::Params,
    ) -> Result<Option<PlaybackChanged>, RpcError> {
        let command = Command {
            id: key,
            fingerprint: fingerprint::<M>(params)?,
        };
        let Some(stored) = stores.server.stored_result(command).map_err(refused)? else {
            return Ok(None);
        };
        serde_json::from_str(&stored).map(Some).map_err(|error| {
            RpcError::new(
                ErrorCode::Internal,
                format!(
                    "the stored result of {} could not be read: {error}",
                    M::NAME
                ),
            )
        })
    }

    /// The tracks a source names. A view's rows the library no longer has
    /// are left out, and the start moves with them.
    fn source_tracks(
        &self,
        stores: &Stores,
        session: &Session,
        source: &PlaySource,
        start: Option<u32>,
    ) -> Result<Resolved, RpcError> {
        let start = start.map(|start| usize::try_from(start).unwrap_or(usize::MAX));
        match source {
            PlaySource::Tracks { ids } => Ok((ids.clone(), (ContextKind::Manual, None), start)),
            PlaySource::Release { id } => {
                let local = {
                    let library = stores
                        .library
                        .read()
                        .unwrap_or_else(PoisonError::into_inner);
                    library
                        .as_ref()
                        .map(|library| library.release_tracks(*id).map_err(refused))
                };
                let tracks = match local {
                    Some(result) => result?,
                    None => self
                        .hub_catalog()
                        .ok_or_else(|| refused(ritornel_engine::Error::NoLibrary))?
                        .release_tracks(*id)
                        .map_err(refused)?,
                }
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no such release"))?;
                Ok((
                    tracks.iter().map(|track| track.appearance).collect(),
                    (ContextKind::Album, Some(*id)),
                    start,
                ))
            }
            // On a satellite the view is held at the hub, and read from it.
            PlaySource::View { view } if self.uplink().is_some() => {
                let ids = self.view_from_hub(session, view)?;
                Self::resolve_view_ids(ids, start)
            }
            PlaySource::View { view } => Self::songs_from_view(stores, session, view, start, None),
        }
    }

    fn resolve_view_ids(ids: Vec<Option<Id>>, start: Option<usize>) -> Result<Resolved, RpcError> {
        if let Some(start) = start
            && ids.get(start).is_some_and(Option::is_none)
        {
            return Err(RpcError::new(ErrorCode::NotFound, "that song is gone"));
        }
        let moved = start.map(|start| {
            ids.iter()
                .take(start)
                .filter(|found| found.is_some())
                .count()
        });
        let tracks = ids.into_iter().flatten().collect();
        Ok((tracks, (ContextKind::Query, None), moved))
    }

    pub(super) fn songs_from_view(
        stores: &Stores,
        session: &Session,
        view: &str,
        start: Option<usize>,
        max_rows: Option<usize>,
    ) -> Result<Resolved, RpcError> {
        let resolved = session.view(view).ok_or_else(|| expired(view))?;
        if resolved.kind != ListKind::Songs {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "only a list of songs can be played",
            ));
        }
        if let Some(max) = max_rows
            && resolved.ids.len() > max
        {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!("a remote player accepts at most {max} view rows"),
            ));
        }
        let ids = Self::library(stores, |library| {
            library.song_ids(&resolved.ids).map_err(refused)
        })?;
        Self::resolve_view_ids(ids, start)
    }

    pub(super) fn playback_play(
        &self,
        stores: &Stores,
        on: &Slot,
        session: &Session,
        params: &PlaybackPlayParams,
        tracks_known: bool,
    ) -> Result<PlaybackChanged, RpcError> {
        if on.external.is_none() && !self.has_player() {
            return Err(no_player());
        }
        if let Some(answer) =
            Self::answered_before::<PlaybackPlay>(stores, params.idempotency_key, params)?
        {
            return Ok(answer);
        }
        let (tracks, default_context, start) =
            self.source_tracks(stores, session, &params.source, params.start)?;
        let already_known = tracks_known
            || matches!(
                params.source,
                PlaySource::View { .. } | PlaySource::Release { .. }
            );
        let validated = if !already_known {
            self.validate_satellite_tracks(stores, &tracks)?
        } else {
            false
        };
        if !tracks.is_empty() {
            self.ensure_satellite_listener(stores)?;
        }
        let context = params
            .context
            .map_or(default_context, |context| (context.kind, context.reference));
        let what = PlayTracks {
            tracks,
            start,
            context: (context_kind(context.0), context.1),
            actor: session.public_id(),
            shuffle: params.shuffle,
            known: already_known || validated,
        };
        let request = self.request::<PlaybackPlay>(params.idempotency_key, params)?;
        let done = self.with_player(stores, on, |player, server, library| {
            let done = player.play(request, what, server, library)?;
            let events = done.events.clone();
            Ok((done, events))
        })?;
        Self::answer_of::<PlaybackPlay>(&done)
    }

    fn transport<M>(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &PlaybackCommandParams,
        act: impl FnOnce(
            &mut Player,
            Request,
            &ServerStore,
            Option<&dyn Catalog>,
        ) -> Result<Done, ritornel_engine::Error>,
    ) -> Result<PlaybackChanged, RpcError>
    where
        M: Method<Params = PlaybackCommandParams>,
    {
        let request = self.request::<M>(params.idempotency_key, params)?;
        let done = self.with_player(stores, on, |player, server, library| {
            let done = act(player, request, server, library)?;
            let events = done.events.clone();
            Ok((done, events))
        })?;
        Self::answer_of::<M>(&done)
    }

    pub(super) fn playback_pause(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &PlaybackCommandParams,
    ) -> Result<PlaybackChanged, RpcError> {
        self.transport::<PlaybackPause>(stores, on, params, |player, request, server, _| {
            player.pause(request, server)
        })
    }

    pub(super) fn playback_resume(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &PlaybackCommandParams,
    ) -> Result<PlaybackChanged, RpcError> {
        if on.external.is_none() && !self.has_player() {
            return Err(no_player());
        }
        if let Some(answer) =
            Self::answered_before::<PlaybackResume>(stores, params.idempotency_key, params)?
        {
            return Ok(answer);
        }
        self.ensure_satellite_listener(stores)?;
        self.transport::<PlaybackResume>(stores, on, params, |player, request, server, library| {
            player.resume(request, server, library)
        })
    }

    pub(super) fn playback_stop(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &PlaybackCommandParams,
    ) -> Result<PlaybackChanged, RpcError> {
        self.transport::<PlaybackStop>(stores, on, params, |player, request, server, _| {
            player.stop(request, server)
        })
    }

    pub(super) fn playback_seek(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &PlaybackSeekParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let request = self.request::<PlaybackSeek>(params.idempotency_key, params)?;
        let position = i64::try_from(params.position_ms).unwrap_or(i64::MAX);
        let entry = params.entry_id;
        let done = self.with_player(stores, on, |player, server, library| {
            let done = player.seek(request, entry, position, server, library)?;
            let events = done.events.clone();
            Ok((done, events))
        })?;
        Self::answer_of::<PlaybackSeek>(&done)
    }

    pub(super) fn playback_skip(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &PlaybackSkipParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let request = self.request::<PlaybackSkip>(params.idempotency_key, params)?;
        let direction = match params.direction {
            SkipDirection::Next => Direction::Next,
            SkipDirection::Previous => Direction::Previous,
        };
        let from = params.from_entry_id;
        let done = self.with_player(stores, on, |player, server, library| {
            let done = player.skip(request, from, direction, server, library)?;
            let events = done.events.clone();
            Ok((done, events))
        })?;
        Self::answer_of::<PlaybackSkip>(&done)
    }

    pub(super) fn queue_window(
        &self,
        stores: &Stores,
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
            let player = on.lock();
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
        let local = {
            let library = stores
                .library
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            library
                .as_ref()
                .map(|library| library.tracks(&appearances).map_err(refused))
        };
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
                entry_id,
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
        stores: &Stores,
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
        if on.external.is_none() && !self.has_player() {
            return Err(no_player());
        }
        let request = self.request::<M>(key, params)?;
        let done = self.with_player(stores, on, |player, server, library| {
            let done = act(player, request, server, library)?;
            let events = done.events.clone();
            Ok((done, events))
        })?;
        Self::answer_of::<M>(&done)
    }

    /// Refuses a volume for an external player that takes none, before the
    /// call makes that player. A set answered before is answered again.
    pub(super) fn fixed_volume_answer(
        &self,
        stores: &Stores,
        external: Option<Id>,
        params: &PlaybackSetParams,
    ) -> Result<Option<PlaybackChanged>, RpcError> {
        if params.volume.is_none() || !external.is_some_and(|id| self.has_fixed_volume(id)) {
            return Ok(None);
        }
        let answer = Self::answered_before::<PlaybackSet>(stores, params.idempotency_key, params)?;
        answer.map(Some).ok_or_else(|| {
            RpcError::new(ErrorCode::Invalid, "this player has fixed volume output")
                .with_detail("reason", "fixed_volume")
        })
    }

    pub(super) fn playback_set(
        &self,
        stores: &Stores,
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
            stores,
            on,
            params.idempotency_key,
            params,
            |player, request, server, _| player.set(request, settings, server),
        )
    }

    pub(super) fn playback_jump(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &PlaybackJumpParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let entry = params.entry_id;
        self.command::<PlaybackJump>(
            stores,
            on,
            params.idempotency_key,
            params,
            |player, request, server, library| player.jump(request, entry, server, library),
        )
    }

    pub(super) fn queue_add(
        &self,
        stores: &Stores,
        on: &Slot,
        session: &Session,
        params: &QueueAddParams,
        tracks_known: bool,
    ) -> Result<PlaybackChanged, RpcError> {
        if on.external.is_none() && !self.has_player() {
            return Err(no_player());
        }
        if let Some(answer) =
            Self::answered_before::<QueueAdd>(stores, params.idempotency_key, params)?
        {
            return Ok(answer);
        }
        let (tracks, default_context, _) =
            self.source_tracks(stores, session, &params.source, None)?;
        let already_known = tracks_known
            || matches!(
                params.source,
                PlaySource::View { .. } | PlaySource::Release { .. }
            );
        let validated = if !already_known {
            self.validate_satellite_tracks(stores, &tracks)?
        } else {
            false
        };
        if !tracks.is_empty() {
            self.ensure_satellite_listener(stores)?;
        }
        let context = params
            .context
            .map_or(default_context, |context| (context.kind, context.reference));
        let what = AddTracks {
            known: already_known || validated,
            tracks,
            place: match params.place {
                QueuePlace::Next => Place::Next,
                QueuePlace::End => Place::End,
                QueuePlace::After { entry_id } => Place::After(entry_id),
            },
            context: (context_kind(context.0), context.1),
            actor: session.public_id(),
            play_if_empty: params.play_if_empty.unwrap_or(false),
        };
        let expected = params.expected_revision.map(signed);
        self.command::<QueueAdd>(
            stores,
            on,
            params.idempotency_key,
            params,
            |player, request, server, library| player.add(request, expected, what, server, library),
        )
    }

    pub(super) fn queue_remove(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &QueueRemoveParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let expected = params.expected_revision.map(signed);
        let entries = params.entry_ids.clone();
        self.command::<QueueRemove>(
            stores,
            on,
            params.idempotency_key,
            params,
            |player, request, server, library| {
                player.remove(request, expected, &entries, server, library)
            },
        )
    }

    pub(super) fn queue_move(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &QueueMoveParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let expected = params.expected_revision.map(signed);
        let entries = params.entry_ids.clone();
        let place = match params.place {
            QueuePlace::Next => Place::Next,
            QueuePlace::End => Place::End,
            QueuePlace::After { entry_id } => Place::After(entry_id),
        };
        self.command::<QueueMove>(
            stores,
            on,
            params.idempotency_key,
            params,
            |player, request, server, _| {
                player.move_entries(request, expected, &entries, place, server)
            },
        )
    }

    pub(super) fn queue_clear(
        &self,
        stores: &Stores,
        on: &Slot,
        params: &QueueClearParams,
    ) -> Result<PlaybackChanged, RpcError> {
        let expected = params.expected_revision.map(signed);
        self.command::<QueueClear>(
            stores,
            on,
            params.idempotency_key,
            params,
            |player, request, server, _| player.clear(request, expected, server),
        )
    }

    /// Reads again what the listener said of the playing song, after a
    /// rating was set, and tells the clients if it changed.
    pub(super) fn said_again(&self, stores: &Stores) {
        {
            let library = stores
                .library
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(library) = library.as_ref() {
                for on in self.players_here() {
                    let mut player = on.lock();
                    let Some(player) = player.as_mut() else {
                        continue;
                    };
                    match player.said_again(library) {
                        Ok(true) => {
                            self.publish_player(&on, vec![PlayerEvent::State], Some(player.state()))
                        }
                        Ok(false) => {}
                        Err(failed) => {
                            warn!(error = %failed, "the playing song's rating could not be read");
                        }
                    }
                }
                return;
            }
        }
        let Some(hub) = self.hub_catalog() else {
            return;
        };
        let Some(mut display) = self.own.lock().as_ref().and_then(Player::current_display) else {
            return;
        };
        if let Err(failed) = hub.said_again(&mut display) {
            warn!(error = %failed, "the playing song's rating could not be read");
            return;
        }
        let mut player = self.own.lock();
        let Some(player) = player.as_mut() else {
            return;
        };
        if player.apply_said_again(display.appearance, display.rating, display.loved) {
            self.publish_player(&self.own, vec![PlayerEvent::State], Some(player.state()));
        }
    }

    /// `sources.tracks`: the tracks of the files under a path in one of
    /// this server's roots.
    pub(super) fn sources_tracks(
        &self,
        stores: &Stores,
        params: &SourcesTracksParams,
    ) -> Result<SourceTracks, RpcError> {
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
        let tracks = Self::library(stores, |library| {
            library
                .folder_tracks(root, &rel, server_id)
                .map_err(refused)
        })?;
        Ok(SourceTracks {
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
            source_id: Id::from_bytes([1; 16]),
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
}
