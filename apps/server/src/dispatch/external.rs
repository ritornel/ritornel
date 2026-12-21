//! The players this server runs. Its own plays on this machine, and a hub
//! has one besides for each external device that has been played to. See
//! "External players" in docs/internals/playback.md.
//!
//! A device that has only been found is a row in `players.list` and nothing
//! more. Its player is made by the first command sent to it, and at start
//! for one that has a session.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::time::Duration;

#[cfg(feature = "upnp")]
use ritornel_contract::ErrorReason;
use ritornel_contract::{ErrorCode, Id, PlaybackState, PlayerInfo, PlayerSummary, RpcError};
use ritornel_playback::{OpenCancel, OutputFailing, OutputRuntime, Player};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::error;

use super::playback::no_player;
use super::{Core, Stores, lock};

#[cfg(feature = "upnp")]
use {
    super::playback::refused,
    super::players::{clean_optional_text, summary_of, unreachable},
    super::run,
    crate::external::discovery::{Device, Devices},
    crate::external::renderer::stream_endpoint,
    ritornel_contract::methods::{Method, PlaybackGet, QueueWindow},
    ritornel_contract::{
        Event, HardwareKind, OutputInfo, OutputMode, PlaybackStatus, PlayedVia, PlayerKind, Repeat,
    },
    ritornel_engine::Error as EngineError,
    ritornel_playback::{
        CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, Catalog, PlayerSetup, SystemTimekeeper,
        other_players,
    },
    std::collections::BTreeMap,
    tokio::sync::watch,
    tracing::{info, warn},
};

/// How often an active per-player actor polls renderer progress and checkpoints.
const ACTOR_TICK: Duration = Duration::from_millis(50);

/// What a device that gives no name is called.
#[cfg(feature = "upnp")]
const UNNAMED: &str = "Network player";

/// Cached snapshot served without waiting on a stalled audio output open.
#[derive(Debug, Clone)]
pub(super) struct LiveView {
    pub(super) state: PlaybackState,
    pub(super) progress_playing: bool,
    pub(super) output_runtime: Option<OutputRuntime>,
    pub(super) output_failing: Option<OutputFailing>,
}

/// Running per-player async `PlayerActor` tick task.
#[derive(Debug)]
struct ActorTask {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

pub(super) enum TakenPlayer {
    Healthy(Player),
    Poisoned(Player),
}

struct WakeOnDrop<'a>(&'a Slot);

impl Drop for WakeOnDrop<'_> {
    fn drop(&mut self) {
        self.0.open.wake();
        if self.0.player.is_poisoned() || self.0.open.is_poisoned() {
            self.0.wake.notify_one();
        }
    }
}

/// Exclusive guard over a [`Slot`]'s [`Player`] that wakes any reader waiting
/// in [`OpenCancel::lock_unless_opening`] as soon as the mutex is released.
pub(super) struct PlayerGuard<'a> {
    // Field drop order is load-bearing: `guard` releases the mutex before
    // `_wake` notifies waiting readers.
    guard: MutexGuard<'a, Option<Player>>,
    _wake: WakeOnDrop<'a>,
}

impl Deref for PlayerGuard<'_> {
    type Target = Option<Player>;

    fn deref(&self) -> &Self::Target {
        &self.guard
    }
}

impl DerefMut for PlayerGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.guard
    }
}

/// A player this server runs, driven by an independent per-player async
/// `PlayerActor` task when a Tokio runtime is present.
#[derive(Debug)]
pub(crate) struct Slot {
    pub(super) id: Id,
    pub(super) player: Mutex<Option<Player>>,
    /// Serializes cancelling commands (`pause`, `stop`, `clear`) across their
    /// receipt/precondition check and receipt commit so neither a stale check
    /// nor a racing duplicate can cancel a newer open.
    pub(super) cancel_gate: Mutex<()>,
    pub(super) dispose_gate: Mutex<()>,
    pub(super) open: Arc<OpenCancel>,
    pub(super) live: Mutex<Option<LiveView>>,
    /// Whether it plays, or is about to, as the last call or tick left it.
    pub(super) sounding: AtomicBool,
    /// Set when a rating write arrives while an open holds the player lock.
    pub(super) rating_dirty: AtomicBool,
    /// Whether the actor is currently scheduled to poll on [`ACTOR_TICK`].
    pub(super) ticking: AtomicBool,
    /// Wakes the player's actor on idle-to-active transitions, rating updates,
    /// or remote renderer events.
    pub(super) wake: Arc<Notify>,
    actor: Mutex<Option<ActorTask>>,
    pub(super) external: Option<External>,
}

/// What a slot knows of the device its player drives.
#[cfg(feature = "upnp")]
#[derive(Debug)]
pub(super) struct External {
    seen: Mutex<Seen>,
    summary: Mutex<PlayerSummary>,
    /// The task that talks to the device.
    task: Mutex<Option<JoinHandle<()>>>,
}

#[cfg(not(feature = "upnp"))]
#[derive(Debug)]
pub(super) struct External(());

#[cfg(not(feature = "upnp"))]
impl External {
    pub(super) fn name(&self) -> String {
        String::new()
    }
}

/// The device as it was last discovered.
#[cfg(feature = "upnp")]
#[derive(Debug, Clone)]
struct Seen {
    name: String,
    fixed_volume: bool,
    since_ms: i64,
}

#[cfg(feature = "upnp")]
impl Seen {
    fn of(device: &Device) -> Self {
        Self {
            name: name_of(device),
            fixed_volume: device.fixed_volume,
            since_ms: device.since_ms,
        }
    }
}

#[cfg(feature = "upnp")]
impl External {
    pub(super) fn name(&self) -> String {
        lock(&self.seen).name.clone()
    }
}

impl Slot {
    fn new(id: Id, open: Arc<OpenCancel>, wake: Arc<Notify>, external: Option<External>) -> Self {
        Self {
            id,
            player: Mutex::new(None),
            cancel_gate: Mutex::new(()),
            dispose_gate: Mutex::new(()),
            open,
            live: Mutex::new(None),
            sounding: AtomicBool::new(false),
            rating_dirty: AtomicBool::new(false),
            ticking: AtomicBool::new(false),
            wake,
            actor: Mutex::new(None),
            external,
        }
    }

    /// This server's own, which has no player until it is given one.
    pub(super) fn own(id: Id) -> Self {
        Self::new(
            id,
            Arc::new(OpenCancel::default()),
            Arc::new(Notify::new()),
            None,
        )
    }

    fn guard<'a>(&'a self, guard: MutexGuard<'a, Option<Player>>) -> PlayerGuard<'a> {
        PlayerGuard {
            guard,
            _wake: WakeOnDrop(self),
        }
    }

    fn player_poisoned(&self) -> RpcError {
        error!(player = %self.id, "player mutex poisoned");
        RpcError::new(ErrorCode::Internal, "player state unavailable")
    }

    fn check_open(&self) -> Result<(), RpcError> {
        (!self.open.is_poisoned())
            .then_some(())
            .ok_or_else(|| self.player_poisoned())
    }

    fn lock_player_with(&self, before_lock: impl FnOnce()) -> Result<PlayerGuard<'_>, RpcError> {
        self.check_open()?;
        before_lock();
        let guard = self.player.lock().map_err(|_| self.player_poisoned())?;
        self.check_open()?;
        Ok(self.guard(guard))
    }

    /// Acquires exclusive access to this slot's player, waking non-blocking
    /// readers when released. Fails closed if the player or open coordination
    /// mutex is poisoned (checking coordination again after acquiring `player`
    /// in case it poisoned while waiting).
    pub(super) fn lock_player(&self) -> Result<PlayerGuard<'_>, RpcError> {
        self.lock_player_with(|| {})
    }

    /// Cancels any active open on this slot and acquires exclusive access to
    /// its player.
    pub(super) fn cancel_and_lock_player(&self) -> Result<PlayerGuard<'_>, RpcError> {
        self.check_open()?;
        let _cancel = self.open.begin_cancel();
        self.lock_player()
    }

    /// Acquires the player mutex only if no open is active (or starts while
    /// waiting for a fast holder), returning `None` immediately when opening.
    pub(super) fn lock_unless_opening(&self) -> Result<Option<PlayerGuard<'_>>, RpcError> {
        self.open
            .lock_unless_opening(&self.player)
            .map(|opt| opt.map(|g| self.guard(g)))
            .map_err(|_| self.player_poisoned())
    }

    /// Non-blocking `try_lock` over the player mutex, failing closed on poison
    /// and waking waiters on drop.
    pub(super) fn try_lock_player(&self) -> Result<Option<PlayerGuard<'_>>, RpcError> {
        self.check_open()?;
        match self.player.try_lock() {
            Ok(guard) => self.check_open().map(|()| Some(self.guard(guard))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Poisoned(_)) => Err(self.player_poisoned()),
        }
    }

    /// Takes this slot's [`Player`] during shutdown or live disposal even if
    /// `self.open` or `self.player` was poisoned, waking `lock_unless_opening`
    /// readers once the mutex unlocks via [`PlayerGuard`] so callers can cancel
    /// Now Playing before either shutting down or dropping a poisoned player.
    pub(super) fn take_player_for_shutdown(&self) -> Option<TakenPlayer> {
        let _cancel = self.open.begin_cancel();
        let taken = self.guard(lock(&self.player)).take()?;
        Some(if self.player.is_poisoned() {
            TakenPlayer::Poisoned(taken)
        } else {
            TakenPlayer::Healthy(taken)
        })
    }

    /// Spawns this slot's independent async `PlayerActor` tick task on `runtime`.
    pub(super) fn start_actor(
        slot: &Arc<Self>,
        runtime: &tokio::runtime::Handle,
        core: Weak<Core>,
    ) {
        let stop = Arc::new(AtomicBool::new(false));
        let handle = runtime.spawn(run_player_actor(
            core,
            Arc::downgrade(slot),
            Arc::clone(&stop),
            Arc::clone(&slot.wake),
        ));
        if let Some(prev) = slot.stop_actor() {
            prev.abort();
        }
        *lock(&slot.actor) = Some(ActorTask { stop, handle });
    }

    /// Signals this slot's `PlayerActor` task to exit without detaching its
    /// join handle so shutdown can still await any in-flight flush.
    pub(super) fn signal_stop_actor(&self) {
        if let Some(task) = &*lock(&self.actor) {
            task.stop.store(true, Ordering::Release);
            self.wake.notify_one();
        }
    }

    /// Signals this slot's `PlayerActor` task to exit and returns its handle.
    pub(super) fn stop_actor(&self) -> Option<JoinHandle<()>> {
        self.signal_stop_actor();
        lock(&self.actor).take().map(|task| task.handle)
    }

    /// Cancels any active open, aborts the actor (and device task), and drops
    /// the player after draining any in-flight blocking tick before `HeldDir`
    /// releases the data directory.
    pub(super) fn abandon_actor(&self) {
        self.open.close();
        if let Some(handle) = self.stop_actor() {
            handle.abort();
        }
        let _disposing = lock(&self.dispose_gate);
        drop(self.take_player_for_shutdown());
        *lock(&self.live) = None;
        #[cfg(feature = "upnp")]
        if let Some(task) = self.external.as_ref().and_then(|e| lock(&e.task).take()) {
            task.abort();
        }
    }

    #[cfg(test)]
    pub(super) fn is_held(&self) -> bool {
        self.player.try_lock().is_err()
    }

    /// Why there is no player in it.
    pub(super) fn empty(&self) -> RpcError {
        match self.external {
            Some(_) => stopping(),
            None => no_player(),
        }
    }
}

/// Independent per-player async actor loop. Never takes a blocking lock on a
/// Tokio worker thread and holds only weak references while sleeping so
/// dropping a `Server` without `Server::stop` never leaks `Core`.
async fn run_player_actor(
    core: Weak<Core>,
    slot: Weak<Slot>,
    stop: Arc<AtomicBool>,
    wake: Arc<Notify>,
) {
    let mut woken = false;
    while !stop.load(Ordering::Acquire) {
        let (Some(core_arc), Some(slot_arc)) = (core.upgrade(), slot.upgrade()) else {
            break;
        };
        let peek = if slot_arc.open.is_opening()
            && !slot_arc.open.is_poisoned()
            && !slot_arc.player.is_poisoned()
        {
            Ok(None)
        } else {
            slot_arc.try_lock_player().map(|opt| {
                opt.map(|g| {
                    g.as_ref().map(|p| {
                        let needs = p.needs_tick();
                        slot_arc.ticking.store(needs, Ordering::Release);
                        (needs, slot_arc.rating_dirty.load(Ordering::Acquire))
                    })
                })
            })
        };
        let (sleep_for, busy) = match peek {
            Err(_) => {
                let disposal = core_arc.enter_disposal();
                let _ = tokio::task::spawn_blocking(move || {
                    let _disposal = disposal;
                    core_arc.dispose_poisoned_slot(&slot_arc);
                })
                .await;
                break;
            }
            Ok(Some(None)) => break,
            Ok(Some(Some((_, dirty)))) if woken || dirty => {
                woken = false;
                let id = slot_arc.id;
                match tokio::task::spawn_blocking(move || core_arc.tick_slot(&slot_arc)).await {
                    Ok(true) => continue,
                    Ok(false) => break,
                    Err(error) => {
                        error!(player = %id, %error, "player actor tick task panicked; continuing");
                        continue;
                    }
                }
            }
            Ok(Some(Some((needs, _)))) => (needs.then_some(ACTOR_TICK), false),
            Ok(None) => (Some(ACTOR_TICK), true),
        };
        drop(core_arc);
        drop(slot_arc);
        if let Some(d) = sleep_for {
            tokio::select! {
                () = wake.notified() => woken = true,
                () = tokio::time::sleep(d) => woken = !busy,
            }
        } else {
            wake.notified().await;
            woken = true;
        }
    }
}

/// The external players this hub runs.
#[cfg(feature = "upnp")]
#[derive(Debug, Default)]
pub(super) struct Externals {
    slots: Mutex<BTreeMap<Id, Arc<Slot>>>,
    /// Held while a player is made, so that two commands make one between
    /// them, and whether the server has stopped making any.
    stopped: Mutex<bool>,
}

pub(super) fn stopping() -> RpcError {
    RpcError::new(ErrorCode::Unavailable, "the server is stopping")
}

#[cfg(feature = "upnp")]
fn name_of(device: &Device) -> String {
    clean_optional_text(&device.control.device.friendly_name).unwrap_or_else(|| UNNAMED.to_owned())
}

/// The output of a device nothing is loaded on.
#[cfg(feature = "upnp")]
fn output_of(device: &Device) -> OutputInfo {
    OutputInfo {
        name: name_of(device),
        mode: OutputMode::Direct,
        sample_rate_hz: 0,
        channels: 2,
        problem: None,
    }
}

/// The state of a device that has not been played to.
#[cfg(feature = "upnp")]
fn unused(device: &Device) -> PlaybackState {
    PlaybackState {
        revision: 0,
        status: PlaybackStatus::Stopped,
        entry_id: None,
        index: None,
        track: None,
        copy: None,
        position_ms: 0,
        duration_ms: None,
        volume: f64::from(device.volume.unwrap_or(100).min(100)) / 100.0,
        muted: device.muted.unwrap_or(false),
        shuffle: false,
        repeat: Repeat::Off,
        output: output_of(device),
        queue_revision: 0,
        queue_length: 0,
    }
}

/// Whether a device's player is one to show once the device has gone: it
/// plays, or says what is wrong.
#[cfg(feature = "upnp")]
fn stays(summary: &PlayerSummary) -> bool {
    match summary.status {
        PlaybackStatus::Playing | PlaybackStatus::Buffering => true,
        PlaybackStatus::Stopped => false,
        PlaybackStatus::Paused => summary
            .output
            .as_ref()
            .is_some_and(|output| output.problem.is_some()),
    }
}

impl Core {
    /// The players this server runs now.
    pub(crate) fn players_here(&self) -> Vec<Arc<Slot>> {
        let own = self.has_player().then(|| Arc::clone(&self.own));
        #[cfg(feature = "upnp")]
        return own
            .into_iter()
            .chain(lock(&self.externals.slots).values().cloned())
            .collect();
        #[cfg(not(feature = "upnp"))]
        own.into_iter().collect()
    }

    /// Cancels active opens and aborts every player actor when a server is
    /// dropped without calling [`Server::stop`](crate::Server::stop).
    pub(super) fn abandon_players(&self) {
        self.own.abandon_actor();
        #[cfg(feature = "upnp")]
        {
            let slots: Vec<Arc<Slot>> = lock(&self.externals.slots).values().cloned().collect();
            for slot in slots {
                slot.abandon_actor();
            }
        }
    }
}

#[cfg(not(feature = "upnp"))]
impl Core {
    pub(crate) fn start_external_players(&self) -> Result<(), crate::Error> {
        Ok(())
    }
    pub(super) fn is_external(&self, _id: Id) -> bool {
        false
    }
    pub(super) fn has_fixed_volume(&self, _id: Id) -> bool {
        false
    }
    pub(super) fn external_slot(&self, _id: Id) -> Option<Arc<Slot>> {
        None
    }
    pub(super) fn read_unused(
        &self,
        _id: Id,
        _method: &str,
        _params: Option<&Value>,
    ) -> Option<Result<Value, RpcError>> {
        None
    }
    pub(super) fn external_player(&self, _stores: &Stores, _id: Id) -> Result<Arc<Slot>, RpcError> {
        Err(no_player())
    }
    pub(super) fn require_reachable_device(&self, _id: Id) -> Result<(), RpcError> {
        Err(no_player())
    }
    pub(super) fn set_external_summary(&self, _slot: &Slot, _summary: PlayerSummary) {}
    pub(super) fn external_sounds(&self, _id: Id, _sounds: bool) {}
    pub(super) fn external_rows(&self) -> Vec<PlayerInfo> {
        Vec::new()
    }
    pub(crate) fn stop_external_players(&self) -> (Vec<JoinHandle<()>>, Vec<JoinHandle<()>>) {
        (Vec::new(), Vec::new())
    }
}

#[cfg(feature = "upnp")]
impl Core {
    /// Brings back the external players of earlier runs, paused, and lets
    /// others be made from here on. Their devices fetch audio from the
    /// listener configured at startup. Nothing is sent to a device.
    pub(crate) fn start_external_players(&self) -> Result<(), crate::Error> {
        if !self.is_hub() {
            return Ok(());
        }
        self.with_stores(|stores| {
            for id in other_players(&stores.server, self.server_id)? {
                let named = match self.library_in(stores) {
                    Some(library) => library.history().player_name(id)?,
                    None => None,
                };
                let seen = Seen {
                    name: named.unwrap_or_else(|| UNNAMED.to_owned()),
                    fixed_volume: false,
                    since_ms: self.started_at_ms,
                };
                let slot = self.make_player(stores, id, seen)?;
                lock(&self.externals.slots).insert(id, slot);
            }
            Ok(())
        })
        .unwrap_or(Ok(()))
        .map_err(crate::Error::Store)
    }

    fn make_player(&self, stores: &Stores, id: Id, seen: Seen) -> Result<Arc<Slot>, EngineError> {
        let (listener, run) = self
            .services
            .external_start
            .ok_or_else(|| EngineError::Playback("the server is starting".to_owned()))?;
        let (renderer, task) = self
            .external_renderer(id, listener)
            .map_err(|error| EngineError::Playback(error.to_string()))?;
        let wake = renderer.wake();
        let setup = PlayerSetup {
            server_id: self.server_id,
            player_id: id,
            device: Some((HardwareKind::Speaker.into(), PlayedVia::Upnp.into())),
            platform: None,
            run,
            clock: Arc::clone(&self.clock),
            timekeeper: Arc::new(SystemTimekeeper),
            entropy: Arc::clone(&self.entropy),
            checkpoint_every_ms: CHECKPOINT_EVERY_MS,
            close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
        };
        let library = self.library_in(stores);
        let open = Arc::new(OpenCancel::default());
        let (mut player, _) = Player::restore(
            setup,
            Box::new(renderer),
            &stores.server,
            library
                .as_deref()
                .map(|library| library.store() as &dyn Catalog),
        )?;
        player.set_open_cancel(Arc::clone(&open));
        drop(library);
        let state = player.state();
        info!(player = %id, name = %seen.name, "an external player is ready");
        let slot = Arc::new(Slot::new(
            id,
            open,
            wake,
            Some(External {
                seen: Mutex::new(seen),
                summary: Mutex::new(Self::idle_summary()),
                task: Mutex::new(Some(task)),
            }),
        ));
        self.set_external_summary(&slot, summary_of(&self.playback_state(&slot, &state)));
        self.refresh_live(&slot, &player);
        *slot
            .lock_player()
            .map_err(|err| EngineError::Playback(err.message))? = Some(player);
        if let Some(rt) = self.runtime.as_ref() {
            Slot::start_actor(&slot, rt, Weak::clone(&self.me));
        }
        Ok(slot)
    }

    /// Whether `id` is a device this hub has found or one it has played to.
    pub(super) fn is_external(&self, id: Id) -> bool {
        self.external_slot(id).is_some() || self.devices.borrow().contains_key(&id)
    }

    /// Whether the volume of a device found or played to cannot be set.
    pub(super) fn has_fixed_volume(&self, id: Id) -> bool {
        if let Some(device) = self.devices.borrow().get(&id) {
            return device.fixed_volume;
        }
        self.external_slot(id)
            .and_then(|slot| Some(lock(&slot.external.as_ref()?.seen).fixed_volume))
            .unwrap_or(false)
    }

    pub(super) fn external_slot(&self, id: Id) -> Option<Arc<Slot>> {
        lock(&self.externals.slots).get(&id).cloned()
    }

    /// What a call that only reads answers for a device not played to yet,
    /// which has no player to ask.
    pub(super) fn read_unused(
        &self,
        id: Id,
        method: &str,
        params: Option<&Value>,
    ) -> Option<Result<Value, RpcError>> {
        if self.external_slot(id).is_some() {
            return None;
        }
        let device = self.devices.borrow().get(&id).cloned()?;
        match method {
            PlaybackGet::NAME => Some(run::<PlaybackGet>(params.cloned(), |_| Ok(unused(&device)))),
            QueueWindow::NAME => Some(run::<QueueWindow>(params.cloned(), |_| {
                Ok(ritornel_contract::QueueWindow {
                    queue_revision: 0,
                    total: 0,
                    current_index: None,
                    entries: Vec::new(),
                })
            })),
            _ => None,
        }
    }

    /// The player of a device, made now if this is the first command sent to
    /// it: history has a place for its listens before it plays one.
    pub(super) fn external_player(&self, stores: &Stores, id: Id) -> Result<Arc<Slot>, RpcError> {
        let stopped = lock(&self.externals.stopped);
        if *stopped {
            return Err(stopping());
        }
        if let Some(slot) = self.external_slot(id) {
            return Ok(slot);
        }
        let device = self.devices.borrow().get(&id).cloned();
        let seen = Seen::of(&device.ok_or_else(|| {
            RpcError::new(ErrorCode::Unsupported, "no such player is on the network")
                .with_reason(ErrorReason::NoPlayer)
        })?);
        self.library(stores, |library| {
            library
                .history()
                .ensure_external_player(self.server_id, id, &seen.name)
                .map_err(refused)
        })?;
        let slot = self.make_player(stores, id, seen).map_err(refused)?;
        lock(&self.externals.slots).insert(id, Arc::clone(&slot));
        Ok(slot)
    }

    /// Refuses a move to a device that does not answer, or cannot reach this
    /// hub's audio, so that the music stays where it is.
    pub(super) fn require_reachable_device(&self, id: Id) -> Result<(), RpcError> {
        let device = self.devices.borrow().get(&id).cloned();
        match (device, self.external_slot(id)) {
            (Some(device), _) if device.reachable => {
                let (listener, _) = self.services.external_start.ok_or_else(stopping)?;
                let ip = device.control.device.renderer_ip;
                stream_endpoint(listener, ip).map(|_| ()).map_err(|error| {
                    let why = format!("cannot fetch audio: {}", error.message);
                    unreachable(&name_of(&device), device.since_ms, &why)
                })
            }
            (Some(device), _) => Err(unreachable(
                &name_of(&device),
                device.since_ms,
                "cannot be reached",
            )),
            (None, Some(slot)) => {
                let seen = slot
                    .external
                    .as_ref()
                    .map(|external| lock(&external.seen).clone());
                let (name, since_ms) = seen.map_or_else(Default::default, |s| (s.name, s.since_ms));
                Err(unreachable(&name, since_ms, "cannot be reached"))
            }
            (None, None) => Err(no_player()),
        }
    }

    /// Updates `slot`'s `players.list` summary and notifies clients when changed.
    pub(super) fn set_external_summary(&self, slot: &Slot, now: PlayerSummary) {
        if let Some(external) = &slot.external
            && std::mem::replace(&mut *lock(&external.summary), now.clone()) != now
        {
            self.publish(&Event::Players);
        }
    }

    /// An external player began to play or ceased to: the machine stays
    /// awake to send it audio. Called with the player held.
    pub(super) fn external_sounds(&self, id: Id, sounds: bool) {
        let now = self.clock.now_ms();
        let mut awake = lock(&self.awake);
        awake.activity.sounds(id, sounds, now);
        awake.follow_the_rule(now);
    }

    /// The external players to show: each device discovery has now, and each
    /// that has gone while its player plays or says what is wrong.
    pub(super) fn external_rows(&self) -> Vec<PlayerInfo> {
        let devices = self.devices.borrow().clone();
        let slots = lock(&self.externals.slots).clone();
        let row = |id: Id, seen: Seen, device: Option<&Device>, summary: Option<PlayerSummary>| {
            let (status, title, output) = match summary {
                Some(summary) => (summary.status, summary.title, summary.output),
                None => (PlaybackStatus::Stopped, None, None),
            };
            PlayerInfo {
                player_id: id.into(),
                name: seen.name,
                kind: PlayerKind::External,
                server_id: self.server_id.into(),
                is_local: false,
                reachable: device.is_some_and(|device| device.reachable),
                since_at_ms: seen.since_ms,
                status: Some(status),
                title,
                output,
                fixed_volume: seen.fixed_volume,
                external_source: device.and_then(|device| device.external_source.clone()),
            }
        };
        let summary = |slot: &Slot| {
            let external = slot.external.as_ref()?;
            Some((
                lock(&external.seen).clone(),
                lock(&external.summary).clone(),
            ))
        };
        let found = devices.iter().map(|(&id, device)| {
            let used = slots.get(&id).and_then(|slot| summary(slot));
            row(
                id,
                Seen::of(device),
                Some(device),
                used.map(|(_, summary)| summary),
            )
        });
        let gone = slots.iter().filter_map(|(&id, slot)| {
            let (seen, summary) = summary(slot)?;
            (!devices.contains_key(&id) && stays(&summary))
                .then(|| row(id, seen, None, Some(summary)))
        });
        found.chain(gone).collect()
    }

    /// Takes up what discovery found: the names history and the rows have,
    /// and what the clients are told.
    fn devices_changed(&self, before: &Devices, now: &Devices) {
        for (id, device) in now {
            let Some(slot) = self.external_slot(*id) else {
                continue;
            };
            let Some(external) = &slot.external else {
                continue;
            };
            let seen = Seen::of(device);
            // Once a name, whether it is new or the player's since an
            // earlier run.
            if before.get(id).map(name_of).as_ref() != Some(&seen.name)
                && let Some(Err(error)) = self.with_library(|_, library| {
                    library
                        .history()
                        .ensure_external_player(self.server_id, *id, &seen.name)
                })
            {
                warn!(%error, player = %id, "an external player's new name could not be kept");
            }
            if let Some(output) = &mut lock(&external.summary).output {
                output.name.clone_from(&seen.name);
            }
            *lock(&external.seen) = seen;
        }
        let shown = |devices: &Devices| -> Vec<_> {
            devices
                .iter()
                .map(|(id, device)| {
                    let Seen {
                        name,
                        fixed_volume,
                        since_ms,
                    } = Seen::of(device);
                    let source = device.external_source.clone();
                    (*id, name, fixed_volume, since_ms, device.reachable, source)
                })
                .collect()
        };
        if shown(before) != shown(now) {
            self.publish(&Event::Players);
        }
        let reaches = |devices: &Devices, id| devices.get(id).is_some_and(|d| d.reachable);
        if now
            .keys()
            .any(|id| reaches(now, id) && !reaches(before, id))
        {
            self.moves.player_available();
        }
    }

    /// Closes every external player for a clean shutdown, as
    /// [`shutdown_player`](Self::shutdown_player) does this server's own, and
    /// makes no more. Each saves its place and closes its listen synchronously,
    /// lets its stream go at once, and tells its device to stop. Returns the
    /// actor tasks (which exit immediately) and the device stop tasks (which
    /// wait for the network up to the stop grace).
    pub(crate) fn stop_external_players(&self) -> (Vec<JoinHandle<()>>, Vec<JoinHandle<()>>) {
        *lock(&self.externals.stopped) = true;
        // The slots stay, empty, so that a move still owed one is kept for
        // the next run.
        let slots = lock(&self.externals.slots).clone();
        let (mut actors, mut devices) = (Vec::new(), Vec::new());
        for (_id, slot) in slots {
            let _cancel = slot.open.begin_cancel();
            actors.extend(slot.stop_actor());
            let _ = self.drain_slot(&slot);
            slot.open.close();
            devices.extend(slot.external.as_ref().and_then(|e| lock(&e.task).take()));
        }
        (actors, devices)
    }

    #[cfg(test)]
    pub(crate) fn hold_external_stop(&self) -> std::sync::MutexGuard<'_, bool> {
        lock(&self.externals.stopped)
    }
}

/// Follows what discovery finds for as long as the server runs.
#[cfg(feature = "upnp")]
pub(crate) async fn follow_devices(core: Arc<Core>) {
    let mut devices: watch::Receiver<Devices> = core.external_devices();
    let mut stop = core.shutdown_signal();
    let mut before = Devices::new();
    loop {
        let now = devices.borrow_and_update().clone();
        let next = now.clone();
        if core
            .run_in_flight(move |core| core.devices_changed(&before, &next))
            .await
            .is_none()
        {
            return;
        }
        tokio::select! {
            biased;
            () = super::stopped(&mut stop) => return,
            changed = devices.changed() => if changed.is_err() { return; },
        }
        before = now;
    }
}

#[cfg(test)]
#[cfg(feature = "upnp")]
mod tests {
    use ritornel_contract::{CommandId, PlayerId, QueueEntryId};
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};

    use ritornel_contract::{OutputProblem, OutputProblemReason};
    use serde_json::json;

    use super::*;
    use crate::external::mock::Mock;
    use crate::session::{Session, SessionGrant};
    use crate::testing::Scratch;

    fn key(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    struct Hub {
        core: Arc<Core>,
        session: Arc<Session>,
        device: Device,
        mock: Mock,
        scratch: Scratch,
    }

    impl Hub {
        fn services() -> super::super::CoreServices {
            super::super::CoreServices {
                external_start: Some(("127.0.0.1:9".parse().unwrap(), key(2))),
                ..Default::default()
            }
        }

        /// A hub that has found a device.
        async fn new() -> Self {
            let (core, scratch) = crate::testing::core_with(Self::services());
            let hub = Self::on(core, scratch).await;
            hub.call(
                "library.create",
                json!({ "commandId": CommandId::from(key(1)) }),
            )
            .await;
            hub
        }

        /// As [`new`](Self::new), with no library yet.
        async fn on(core: Arc<Core>, scratch: Scratch) -> Self {
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            session.greet();
            let mock = Mock::new().await;
            let device = Device {
                volume: Some(30),
                muted: Some(false),
                ..mock.device().await
            };
            let hub = Self {
                core,
                session,
                device,
                mock,
                scratch,
            };
            hub.core.start_external_players().unwrap();
            hub.finds(Some(hub.device.clone()));
            hub
        }

        fn finds(&self, device: Option<Device>) {
            let before = self.core.devices.borrow().clone();
            let now: Devices = device
                .map(|found| (found.player_id, found))
                .into_iter()
                .collect();
            self.core.devices.send_replace(now.clone());
            self.core.devices_changed(&before, &now);
        }

        async fn call(&self, method: &'static str, params: Value) -> Value {
            let (core, session) = (Arc::clone(&self.core), Arc::clone(&self.session));
            tokio::task::spawn_blocking(move || core.call(&session, method, Some(params)))
                .await
                .unwrap()
                .unwrap()
        }

        async fn mute(&self, byte: u8) {
            let mute = json!({
                "playerId": PlayerId::from(self.device.player_id),
                "commandId": CommandId::from(key(byte)), "muted": true
            });
            self.call("playback.set", mute).await;
        }

        /// The device's row, as the player's state would have it.
        fn row_when(&self, status: PlaybackStatus, problem: bool) -> Option<PlayerInfo> {
            let slot = self.core.external_slot(self.device.player_id).unwrap();
            let problem = problem.then(|| OutputProblem {
                began_at_ms: 1,
                detail: "it does not answer".to_owned(),
                reason: Some(OutputProblemReason::Unreachable),
                source: None,
            });
            let summary = PlayerSummary {
                status,
                title: None,
                output: Some(OutputInfo {
                    problem,
                    ..output_of(&self.device)
                }),
            };
            *lock(&slot.external.as_ref().unwrap().summary) = summary;
            self.core.external_rows().pop()
        }

        fn endpoint(&self) -> Option<String> {
            let id = self.device.player_id;
            let named = self
                .core
                .with_library(|_, library| library.history().player_name(id));
            named.unwrap().unwrap()
        }
    }

    #[tokio::test]
    async fn a_device_gone_is_listed_while_its_player_plays_or_says_what_is_wrong() {
        use PlaybackStatus::{Buffering, Paused, Playing, Stopped};
        let hub = Hub::new().await;
        hub.mute(3).await;
        for status in [Playing, Buffering, Paused, Stopped] {
            assert!(hub.row_when(status, false).unwrap().reachable);
        }
        // The grace discovery gives it.
        hub.finds(Some(Device {
            reachable: false,
            since_ms: 70,
            ..hub.device.clone()
        }));
        let row = hub.row_when(Stopped, false).unwrap();
        assert_eq!((row.reachable, row.since_at_ms), (false, 70));
        hub.finds(None);
        for (status, problem, listed) in [
            (Playing, false, true),
            (Buffering, false, true),
            (Paused, true, true),
            (Paused, false, false),
            (Stopped, true, false),
        ] {
            let row = hub.row_when(status, problem);
            assert_eq!(row.is_some(), listed, "{status:?} {problem}");
            if let Some(row) = row {
                assert_eq!((row.reachable, row.since_at_ms), (false, 70));
                assert_eq!(row.name, "Studio & Hall");
                assert_eq!(row.output.unwrap().problem.is_some(), problem);
            }
        }
        hub.finds(Some(hub.device.clone()));
        assert!(hub.row_when(Paused, true).unwrap().reachable);
    }

    #[tokio::test]
    async fn history_is_told_a_new_name_of_a_device_played_to_and_of_no_other() {
        let hub = Hub::new().await;
        let named = |name: &str| {
            let mut device = hub.device.clone();
            device.control.device.friendly_name = name.to_owned();
            device
        };
        hub.finds(Some(named("Porch")));
        assert_eq!(hub.endpoint(), None);
        hub.mute(3).await;
        assert_eq!(hub.endpoint().as_deref(), Some("Porch"));
        hub.row_when(PlaybackStatus::Paused, true);
        hub.finds(Some(named("Veranda")));
        assert_eq!(hub.endpoint().as_deref(), Some("Veranda"));
        let row = hub.core.external_rows().remove(0);
        assert_eq!(
            (&*row.name, &*row.output.unwrap().name),
            ("Veranda", "Veranda")
        );
        let revision = |hub: &Hub| {
            let meta = hub.core.with_library(|_, library| library.meta());
            meta.unwrap().unwrap().revision
        };
        let before = revision(&hub);
        hub.finds(None);
        hub.finds(Some(named("Veranda")));
        assert_eq!(revision(&hub), before);
    }

    #[tokio::test]
    async fn a_first_command_that_only_mutes_sends_no_volume() {
        // Whatever of the two the device is known to say.
        for (volume, muted) in [(Some(30), Some(false)), (Some(30), None), (None, None)] {
            let hub = Hub::new().await;
            hub.finds(Some(Device {
                volume,
                muted,
                ..hub.device.clone()
            }));
            hub.mute(3).await;
            let deadline = Instant::now() + Duration::from_secs(60);
            let sent = |action: &str| {
                let firmware = lock(&hub.mock.firmware);
                firmware.calls.iter().any(|(name, _)| name == action)
            };
            while !sent("SetMute") {
                assert!(Instant::now() < deadline, "the device was never muted");
                // sleep: between looks at what the device was sent.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // A volume would have been sent before the mute.
            assert!(!sent("SetVolume"), "{volume:?} {muted:?}");
        }
    }

    #[tokio::test]
    async fn a_volume_is_refused_where_it_is_fixed_and_the_rest_of_a_set_is_not() {
        let hub = Hub::new().await;
        let player = hub.device.player_id;
        let set = |byte: u8, what: Value| {
            let mut params = json!({
                "playerId": PlayerId::from(player),
                "commandId": CommandId::from(key(byte)),
            });
            params
                .as_object_mut()
                .unwrap()
                .extend(what.as_object().unwrap().clone());
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || core.call(&session, "playback.set", Some(params)))
        };
        let state = async || {
            hub.call(
                "playback.get",
                json!({ "playerId": PlayerId::from(player) }),
            )
            .await
        };
        let accepted = set(3, json!({ "volume": 0.5 })).await.unwrap().unwrap();
        assert_eq!(state().await["volume"], 0.5);

        let fixed = Device {
            fixed_volume: true,
            ..hub.device.clone()
        };
        hub.finds(Some(fixed));
        let before = state().await;
        let refuses = async |byte| {
            for what in [
                json!({ "volume": 0.2 }),
                json!({ "volume": 0.2, "muted": true }),
            ] {
                let refused = set(byte, what).await.unwrap().unwrap_err();
                assert_eq!(refused.kind(), ErrorCode::Invalid);
                assert_eq!(refused.message, "this player has fixed volume output");
                assert_eq!(refused.data.details["reason"], "fixed_volume");
            }
        };
        refuses(4).await;
        assert_eq!(state().await, before);
        let calls = |action: &str| {
            let firmware = lock(&hub.mock.firmware);
            let calls = firmware.calls.iter();
            calls.filter(|(name, _)| name == action).count()
        };
        // A set sent again is answered as it was, and a key refused is free.
        let again = set(3, json!({ "volume": 0.5 })).await.unwrap().unwrap();
        assert_eq!(again["commandId"], accepted["commandId"]);
        let rest = json!({ "muted": true, "shuffle": true, "repeat": "all" });
        set(4, rest).await.unwrap().unwrap();
        let after = state().await;
        assert_eq!(
            (&after["muted"], &after["shuffle"], &after["repeat"]),
            (&json!(true), &json!(true), &json!("all"))
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while calls("SetMute") == 0 {
            assert!(Instant::now() < deadline, "the device was never muted");
            // sleep: between looks at what the device was sent.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Gone, it is as it was last found, and this server's own is not fixed.
        hub.finds(None);
        refuses(5).await;
        assert!(!hub.core.has_fixed_volume(hub.core.server_id()));
    }

    #[tokio::test]
    async fn a_fixed_volume_refused_makes_no_player() {
        let hub = Hub::new().await;
        hub.finds(Some(Device {
            fixed_volume: true,
            ..hub.device.clone()
        }));
        let id = hub.device.player_id;
        let set = json!({
            "playerId": PlayerId::from(id),
            "commandId": CommandId::from(key(3)),
            "volume": 0.2,
        });
        let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
        let refused =
            tokio::task::spawn_blocking(move || core.call(&session, "playback.set", Some(set)))
                .await
                .unwrap()
                .unwrap_err();
        assert_eq!(refused.data.details["reason"], "fixed_volume");
        assert!(hub.core.external_slot(id).is_none());
        assert_eq!(hub.endpoint(), None);
        hub.mute(3).await;
        assert!(hub.core.external_slot(id).is_some());
    }

    #[tokio::test]
    async fn nothing_is_moved_to_a_device_that_does_not_answer_or_one_unknown() {
        let hub = Hub::new().await;
        let id = hub.device.player_id;
        let refused = |hub: &Hub, id| {
            let error = hub.core.require_reachable_device(id).err()?;
            Some(error.data.details["reason"].as_str().unwrap().to_owned())
        };
        assert_eq!(refused(&hub, id), None);
        assert_eq!(refused(&hub, key(9)).as_deref(), Some("no_player"));
        hub.finds(Some(Device {
            reachable: false,
            ..hub.device.clone()
        }));
        assert_eq!(refused(&hub, id).as_deref(), Some("player_unreachable"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_move_to_a_device_that_cannot_reach_a_loopback_hub_leaves_the_music_playing() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let moves = tokio::spawn(Arc::clone(&hub.core).run_moves());
        let playing = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            let path = hub.scratch.path().to_owned();
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac", "b.flac"])
            })
        };
        let entry = playing.await.unwrap()[0];
        let mut device = hub.device.clone();
        device.control.device.renderer_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7));
        hub.finds(Some(device));
        let movement = json!({
            "fromPlayerId": PlayerId::from(hub.core.server_id()),
            "toPlayerId": PlayerId::from(hub.device.player_id),
            "entryId": QueueEntryId::from(entry), "commandId": CommandId::from(key(5))
        });
        let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
        let refused = tokio::task::spawn_blocking(move || {
            core.call(&session, "playback.move", Some(movement))
        })
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(refused.data.details["reason"], "player_unreachable");
        assert!(refused.message.contains("listens on loopback"), "{refused}");
        let state = hub.call("playback.get", json!({})).await;
        assert_eq!(
            (&state["status"], &state["entryId"], &state["queueLength"]),
            (
                &json!("playing"),
                &json!(QueueEntryId::from(entry)),
                &json!(2)
            )
        );
        // Nothing was journaled, nor made for the device.
        let pending = hub.core.with_stores(|stores| {
            ritornel_playback::pending_moves(&stores.server)
                .unwrap()
                .len()
        });
        assert_eq!(pending, Some(0));
        assert!(hub.core.external_slot(hub.device.player_id).is_none());
        assert_eq!(hub.endpoint(), None);
        hub.core.begin_shutdown();
        moves.await.unwrap();
    }

    #[tokio::test]
    async fn a_stop_empties_each_player_and_makes_no_more() {
        let hub = Hub::new().await;
        hub.mute(3).await;
        let (actors, devices) = hub.core.stop_external_players();
        for task in actors.into_iter().chain(devices) {
            task.await.unwrap();
        }
        let id = hub.device.player_id;
        let mute = json!({
            "playerId": PlayerId::from(id),
            "commandId": CommandId::from(key(4)),
            "muted": false,
        });
        let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
        let refused =
            tokio::task::spawn_blocking(move || core.call(&session, "playback.set", Some(mute)))
                .await
                .unwrap()
                .unwrap_err();
        assert_eq!(refused.kind(), ErrorCode::Unavailable);
    }

    #[test]
    fn slot_player_locks_fail_closed_on_poisoned_mutexes() {
        let slot = Arc::new(Slot::own(Id::from_bytes([9; 16])));
        let poisoned = Arc::clone(&slot);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock_player().unwrap();
            panic!("poison slot player mutex");
        })
        .join();
        assert_eq!(
            slot.lock_player().err().unwrap().kind(),
            ErrorCode::Internal
        );
        assert_eq!(
            slot.cancel_and_lock_player().err().unwrap().kind(),
            ErrorCode::Internal
        );
        assert_eq!(
            slot.try_lock_player().err().unwrap().kind(),
            ErrorCode::Internal
        );
        assert_eq!(
            slot.lock_unless_opening().err().unwrap().kind(),
            ErrorCode::Internal
        );
        // Active open scope must not mask a poisoned player mutex.
        let _scope = slot.open.enter().unwrap();
        assert_eq!(
            slot.lock_unless_opening().err().unwrap().kind(),
            ErrorCode::Internal
        );

        // Poisoned coordination mutex with a healthy player mutex must also
        // fail closed across all four lock methods.
        let coord_slot = Arc::new(Slot::own(Id::from_bytes([10; 16])));
        let coord = Arc::clone(&coord_slot);
        let _ = std::thread::spawn(move || {
            coord
                .open
                .with_state_for_test(|| panic!("poison coordination mutex"));
        })
        .join();
        assert_eq!(
            coord_slot.lock_player().err().unwrap().kind(),
            ErrorCode::Internal
        );
        assert_eq!(
            coord_slot.cancel_and_lock_player().err().unwrap().kind(),
            ErrorCode::Internal
        );
        assert_eq!(
            coord_slot.try_lock_player().err().unwrap().kind(),
            ErrorCode::Internal
        );
        assert_eq!(
            coord_slot.lock_unless_opening().err().unwrap().kind(),
            ErrorCode::Internal
        );
    }

    #[test]
    fn slot_waiting_locks_fail_when_coordination_poisons_while_blocked() {
        for cancel in [false, true] {
            let slot = Arc::new(Slot::own(Id::from_bytes([11; 16])));
            let held = slot.lock_player().unwrap();
            let (precheck_tx, precheck_rx) = std::sync::mpsc::sync_channel(1);
            let waiter_slot = Arc::clone(&slot);
            let waiter = std::thread::spawn(move || {
                let signal = || precheck_tx.send(()).unwrap();
                if cancel {
                    waiter_slot.check_open()?;
                    let _cancel = waiter_slot.open.begin_cancel();
                    waiter_slot.lock_player_with(signal).map(|_| ())
                } else {
                    waiter_slot.lock_player_with(signal).map(|_| ())
                }
            });
            // Wait until the waiter has passed its pre-lock `check_open()?`
            // and is about to block on `slot.player.lock()`.
            precheck_rx.recv().unwrap();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                slot.open
                    .with_state_for_test(|| panic!("poison while waiting"));
            }));
            drop(held);
            assert_eq!(
                waiter.join().unwrap().unwrap_err().kind(),
                ErrorCode::Internal
            );
        }
    }

    #[tokio::test]
    async fn shutdown_stops_healthy_players_when_only_coordination_is_poisoned() {
        let hub = Hub::new().await;
        let (renderer, _step) = ritornel_playback::LocalAudioBackend::stepped(44_100, 2);
        let player = hub
            .core
            .with_stores(|stores| {
                let setup = ritornel_playback::PlayerSetup {
                    server_id: hub.core.server_id(),
                    player_id: hub.core.server_id(),
                    device: None,
                    platform: None,
                    run: Id::from_bytes([0xb2; 16]),
                    clock: Arc::new(ritornel_engine::SystemClock),
                    timekeeper: Arc::new(ritornel_playback::SystemTimekeeper),
                    entropy: Arc::new(ritornel_engine::OsEntropy),
                    checkpoint_every_ms: ritornel_playback::CHECKPOINT_EVERY_MS,
                    close_output_after_ms: ritornel_playback::CLOSE_OUTPUT_AFTER_MS,
                };
                Player::restore(setup, Box::new(renderer), stores.server(), None)
            })
            .unwrap()
            .unwrap()
            .0;
        hub.core.set_player(player);
        hub.mute(3).await;
        let ext_id = hub.device.player_id;
        let ext_slot = hub.core.external_slot(ext_id).unwrap();
        assert!(hub.core.has_player());
        assert!(hub.core.own.lock_player().unwrap().is_some());
        assert!(ext_slot.lock_player().unwrap().is_some());

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hub.core
                .own
                .open
                .with_state_for_test(|| panic!("poison own open"));
        }));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ext_slot
                .open
                .with_state_for_test(|| panic!("poison external open"));
        }));
        assert_eq!(
            hub.core.playback_get(&hub.core.own).unwrap_err().kind(),
            ErrorCode::Internal
        );
        assert_eq!(
            hub.core.playback_get(&ext_slot).unwrap_err().kind(),
            ErrorCode::Internal
        );

        let local_actor = hub.core.shutdown_player();
        if let Some(task) = local_actor {
            let _ = task.await;
        }
        let (actors, devices) = hub.core.stop_external_players();
        for task in actors.into_iter().chain(devices) {
            task.await.unwrap();
        }
        assert!(!hub.core.has_player());
        assert!(hub.core.own.take_player_for_shutdown().is_none());
        assert!(ext_slot.take_player_for_shutdown().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_drains_poisoned_upnp_slot() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let track_id = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                tracks["tracks"][0]["trackId"].clone()
            })
            .await
            .unwrap()
        };
        let ext_id = hub.device.player_id;
        hub.call(
            "playback.play",
            json!({
                "playerId": PlayerId::from(ext_id),
                "commandId": CommandId::from(key(43)),
                "source": { "type": "tracks", "trackIds": [track_id] },
            }),
        )
        .await;
        let ext_slot = hub.core.external_slot(ext_id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !lock(&hub.mock.firmware)
            .calls
            .iter()
            .any(|(name, _)| name == "Play")
        {
            assert!(Instant::now() < deadline, "UPnP Play was never sent");
            // sleep: wait for the UPnP device task to deliver `Action::Play`.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        lock(&hub.mock.firmware).calls.clear();
        hub.mock.set("CurrentTransportState", "PLAYING");

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ext_slot.lock_player().unwrap();
            panic!("poison playing UPnP slot");
        }));
        assert!(ext_slot.lock_player().is_err());

        let (actors, devices) = hub.core.stop_external_players();
        for task in actors.into_iter().chain(devices) {
            task.await.unwrap();
        }
        assert!(lock(&ext_slot.player).is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_stops_poisoned_upnp_device() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let track_id = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                tracks["tracks"][0]["trackId"].clone()
            })
            .await
            .unwrap()
        };
        let ext_id = hub.device.player_id;
        hub.call(
            "playback.play",
            json!({
                "playerId": PlayerId::from(ext_id),
                "commandId": CommandId::from(key(44)),
                "source": { "type": "tracks", "trackIds": [track_id] },
            }),
        )
        .await;
        let ext_slot = hub.core.external_slot(ext_id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !lock(&hub.mock.firmware)
            .calls
            .iter()
            .any(|(name, _)| name == "Play")
        {
            assert!(Instant::now() < deadline, "UPnP Play was never sent");
            // sleep: wait for the UPnP device task to deliver `Action::Play`.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        lock(&hub.mock.firmware).calls.clear();
        hub.mock.set("CurrentTransportState", "PLAYING");

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ext_slot.lock_player().unwrap();
            panic!("poison playing UPnP slot");
        }));

        let (actors, devices) = hub.core.stop_external_players();
        for task in actors.into_iter().chain(devices) {
            task.await.unwrap();
        }
        assert!(
            lock(&hub.mock.firmware)
                .calls
                .iter()
                .any(|(name, _)| name == "Stop"),
            "disposing poisoned UPnP player must send Action::Stop"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn actor_exit_disposes_poisoned_upnp_slot_without_shutdown() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let track_id = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                tracks["tracks"][0]["trackId"].clone()
            })
            .await
            .unwrap()
        };
        let ext_id = hub.device.player_id;
        hub.call(
            "playback.play",
            json!({
                "playerId": PlayerId::from(ext_id),
                "commandId": CommandId::from(key(44)),
                "source": { "type": "tracks", "trackIds": [track_id] },
            }),
        )
        .await;
        let ext_slot = hub.core.external_slot(ext_id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !lock(&hub.mock.firmware)
            .calls
            .iter()
            .any(|(name, _)| name == "Play")
        {
            assert!(Instant::now() < deadline, "UPnP Play was never sent");
            // sleep: wait for the UPnP device task to deliver `Action::Play`.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        lock(&hub.mock.firmware).calls.clear();
        hub.mock.set("CurrentTransportState", "PLAYING");

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ext_slot.lock_player().unwrap();
            panic!("poison playing UPnP slot while server stays live");
        }));

        let stop_deadline = Instant::now() + Duration::from_secs(60);
        while !(lock(&ext_slot.player).is_none()
            && lock(&hub.mock.firmware)
                .calls
                .iter()
                .any(|(name, _)| name == "Stop"))
        {
            assert!(
                Instant::now() < stop_deadline,
                "live actor exit must drain poisoned UPnP slot and send Action::Stop"
            );
            // sleep: wait for the player actor and UPnP device task to deliver `Action::Stop`.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        hub.core.wait_disposals().await;
        assert!(!ext_slot.sounding.load(Ordering::Relaxed));
        assert!(
            !crate::awake::keeps_awake(
                ritornel_contract::Awake::WhileActive { minutes: 0 },
                &lock(&hub.core.awake).activity,
                hub.core.clock.now_ms(),
            ),
            "disposed UPnP slot must clear awake sounding state"
        );
        let listed = hub.call("players.list", json!({})).await;
        let ext_row = listed["players"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["playerId"] == json!(PlayerId::from(ext_id)))
            .unwrap();
        assert_eq!(ext_row["status"], "stopped");
        assert!(ext_row["title"].is_null());
        assert!(ext_row["output"].is_null());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn playback_stop_disposes_poisoned_upnp_slot_without_shutdown() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let track_id = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                tracks["tracks"][0]["trackId"].clone()
            })
            .await
            .unwrap()
        };
        let ext_id = hub.device.player_id;
        hub.call(
            "playback.play",
            json!({
                "playerId": PlayerId::from(ext_id),
                "commandId": CommandId::from(key(45)),
                "source": { "type": "tracks", "trackIds": [track_id] },
            }),
        )
        .await;
        let ext_slot = hub.core.external_slot(ext_id).unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !lock(&hub.mock.firmware)
            .calls
            .iter()
            .any(|(name, _)| name == "Play")
        {
            assert!(Instant::now() < deadline, "UPnP Play was never sent");
            // sleep: wait for the UPnP device task to deliver `Action::Play`.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if let Some(actor) = ext_slot.stop_actor() {
            actor.await.unwrap();
        }
        lock(&hub.mock.firmware).calls.clear();
        hub.mock.set("CurrentTransportState", "PLAYING");

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ext_slot.lock_player().unwrap();
            panic!("poison playing UPnP slot before playback.stop");
        }));

        let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
        let err = tokio::task::spawn_blocking(move || {
            core.call(
                &session,
                "playback.stop",
                Some(json!({
                    "playerId": PlayerId::from(ext_id),
                    "commandId": CommandId::from(key(46)),
                })),
            )
            .expect_err("playback.stop on poisoned slot must return Internal")
        })
        .await
        .unwrap();
        assert_eq!(err.kind(), ErrorCode::Internal);
        assert!(lock(&ext_slot.player).is_none());

        let stop_deadline = Instant::now() + Duration::from_secs(60);
        while !lock(&hub.mock.firmware)
            .calls
            .iter()
            .any(|(name, _)| name == "Stop")
        {
            assert!(
                Instant::now() < stop_deadline,
                "playback.stop on poisoned UPnP slot must send Action::Stop"
            );
            // sleep: wait for the UPnP device task to deliver `Action::Stop`.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(!ext_slot.sounding.load(Ordering::Relaxed));
        assert!(
            !crate::awake::keeps_awake(
                ritornel_contract::Awake::WhileActive { minutes: 0 },
                &lock(&hub.core.awake).activity,
                hub.core.clock.now_ms(),
            ),
            "playback.stop on poisoned UPnP slot must clear awake sounding state"
        );
        let listed = hub.call("players.list", json!({})).await;
        let ext_row = listed["players"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["playerId"] == json!(PlayerId::from(ext_id)))
            .unwrap();
        assert_eq!(ext_row["status"], "stopped");
        assert!(ext_row["title"].is_null());
        assert!(ext_row["output"].is_null());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn live_disposal_flushes_healthy_listen_when_only_open_cancel_poisons() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let (step, track_id) = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                let (renderer, step) = ritornel_playback::LocalAudioBackend::stepped(44_100, 2);
                let player = core
                    .with_stores(|stores| {
                        let setup = ritornel_playback::PlayerSetup {
                            server_id: core.server_id(),
                            player_id: core.server_id(),
                            device: None,
                            platform: None,
                            run: Id::from_bytes([0xb3; 16]),
                            clock: Arc::new(ritornel_engine::SystemClock),
                            timekeeper: Arc::new(ritornel_playback::SystemTimekeeper),
                            entropy: Arc::new(ritornel_engine::OsEntropy),
                            checkpoint_every_ms: ritornel_playback::CHECKPOINT_EVERY_MS,
                            close_output_after_ms: ritornel_playback::CLOSE_OUTPUT_AFTER_MS,
                        };
                        Player::restore(setup, Box::new(renderer), stores.server(), None)
                    })
                    .unwrap()
                    .unwrap()
                    .0;
                core.set_player(player);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                (step, tracks["tracks"][0]["trackId"].clone())
            })
            .await
            .unwrap()
        };
        if let Some(actor) = hub.core.own.stop_actor() {
            let _ = actor.await;
        }
        let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
        tokio::task::spawn_blocking(move || {
            core.call(
                &session,
                "playback.play",
                Some(json!({
                    "commandId": CommandId::from(key(47)),
                    "source": { "type": "tracks", "trackIds": [track_id] },
                })),
            )
            .unwrap();
            let mut buf = vec![0.0_f32; 4_410 * 2];
            let deadline = Instant::now() + Duration::from_secs(60);
            while step.render_into(&mut buf) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "stepped decoder never produced PCM"
                );
                std::thread::yield_now();
            }
            core.tick_player(&core.own).unwrap();
            let pos = core.playback_get(&core.own).unwrap().position_ms;
            assert!(pos > 0, "expected rendered position > 0 before poison");

            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                core.own
                    .open
                    .with_state_for_test(|| panic!("poison only OpenCancel"));
            }));

            let err = core
                .call(
                    &session,
                    "playback.stop",
                    Some(json!({ "commandId": CommandId::from(key(48)) })),
                )
                .expect_err("playback.stop with poisoned OpenCancel must fail closed");
            assert_eq!(err.kind(), ErrorCode::Internal);
            assert!(core.own.take_player_for_shutdown().is_none());
            assert!(!core.has_player());
            assert!(lock(&core.own.live).is_none());
            assert!(!core.own.sounding.load(Ordering::Relaxed));

            let listed = core
                .call(&session, "players.list", Some(json!({})))
                .unwrap();
            assert!(
                !listed["players"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["isLocal"] == json!(true)),
                "disposed local player must disappear from players.list: {listed}"
            );
            assert!(
                core.player_updates().borrow().is_none(),
                "disposed local player must clear satellite presence summary"
            );
            assert!(
                core.player_feed().unwrap().0.is_empty(),
                "disposed local player must serve an empty feed for reconnect"
            );
            assert!(
                core.with_stores(|s| core.leave_library(s, Id::from_bytes([1; 16]), || Ok(())))
                    .unwrap()
                    .is_ok(),
                "leave_library must succeed after local player disposal"
            );
            assert!(
                core.with_stores(|s| core.take_library(s, || Ok(true), || {}))
                    .unwrap()
                    .unwrap(),
                "take_library must succeed after local player disposal"
            );

            let outbox = core
                .with_stores(|s| ritornel_playback::outbox_listens(&s.server, false))
                .unwrap()
                .unwrap();
            assert_eq!(outbox.len(), 1);
            let record = outbox[0].record.as_ref().unwrap();
            assert_eq!(record.end_reason, "shutdown");
            assert!(record.end_position_ms >= i64::try_from(pos).unwrap());
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_local_actor_wakes_on_poison_to_dispose_slot() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let player = hub
            .core
            .with_stores(|stores| {
                let (renderer, _step) = ritornel_playback::LocalAudioBackend::stepped(44_100, 2);
                let setup = ritornel_playback::PlayerSetup {
                    server_id: hub.core.server_id(),
                    player_id: hub.core.server_id(),
                    device: None,
                    platform: None,
                    run: Id::from_bytes([0xb4; 16]),
                    clock: Arc::new(ritornel_engine::SystemClock),
                    timekeeper: Arc::new(ritornel_playback::SystemTimekeeper),
                    entropy: Arc::new(ritornel_engine::OsEntropy),
                    checkpoint_every_ms: ritornel_playback::CHECKPOINT_EVERY_MS,
                    close_output_after_ms: ritornel_playback::CLOSE_OUTPUT_AFTER_MS,
                };
                Player::restore(setup, Box::new(renderer), stores.server(), None)
            })
            .unwrap()
            .unwrap()
            .0;
        hub.core.set_player(player);
        assert!(hub.core.has_player());

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = hub.core.own.lock_player().unwrap();
            panic!("poison idle local slot without manual wake");
        }));

        let deadline = Instant::now() + Duration::from_secs(60);
        while hub.core.has_player() || hub.core.player_updates().borrow().is_some() {
            assert!(
                Instant::now() < deadline,
                "idle local actor must wake automatically on guard panic and dispose slot"
            );
            // sleep: wait for idle actor wake on PlayerGuard unwind.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        hub.core.wait_disposals().await;
        assert!(hub.core.player_updates().borrow().is_none());
        assert!(hub.core.player_feed().unwrap().0.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_local_actor_remains_joinable_after_disposal() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let player = hub
            .core
            .with_stores(|stores| {
                let (renderer, _step) = ritornel_playback::LocalAudioBackend::stepped(44_100, 2);
                let setup = ritornel_playback::PlayerSetup {
                    server_id: hub.core.server_id(),
                    player_id: hub.core.server_id(),
                    device: None,
                    platform: None,
                    run: Id::from_bytes([0xb5; 16]),
                    clock: Arc::new(ritornel_engine::SystemClock),
                    timekeeper: Arc::new(ritornel_playback::SystemTimekeeper),
                    entropy: Arc::new(ritornel_engine::OsEntropy),
                    checkpoint_every_ms: ritornel_playback::CHECKPOINT_EVERY_MS,
                    close_output_after_ms: ritornel_playback::CLOSE_OUTPUT_AFTER_MS,
                };
                Player::restore(setup, Box::new(renderer), stores.server(), None)
            })
            .unwrap()
            .unwrap()
            .0;
        hub.core.set_player(player);

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = hub.core.own.lock_player().unwrap();
            panic!("poison idle local slot before shutdown join");
        }));

        let deadline = Instant::now() + Duration::from_secs(60);
        while hub.core.has_player() {
            assert!(
                Instant::now() < deadline,
                "idle local actor did not dispose"
            );
            // sleep: wait for idle actor wake on PlayerGuard unwind.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let actor = hub
            .core
            .shutdown_player()
            .expect("disposal must leave actor handle joinable for shutdown");
        actor.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn actor_disposes_when_coordination_poisons_during_active_open() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let (step, track_id) = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                let (renderer, step) = ritornel_playback::LocalAudioBackend::stepped(44_100, 2);
                let player = core
                    .with_stores(|stores| {
                        let setup = ritornel_playback::PlayerSetup {
                            server_id: core.server_id(),
                            player_id: core.server_id(),
                            device: None,
                            platform: None,
                            run: Id::from_bytes([0xbd; 16]),
                            clock: Arc::new(ritornel_engine::SystemClock),
                            timekeeper: Arc::new(ritornel_playback::SystemTimekeeper),
                            entropy: Arc::new(ritornel_engine::OsEntropy),
                            checkpoint_every_ms: ritornel_playback::CHECKPOINT_EVERY_MS,
                            close_output_after_ms: ritornel_playback::CLOSE_OUTPUT_AFTER_MS,
                        };
                        Player::restore(setup, Box::new(renderer), stores.server(), None)
                    })
                    .unwrap()
                    .unwrap()
                    .0;
                core.set_player(player);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                (step, tracks["tracks"][0]["trackId"].clone())
            })
            .await
            .unwrap()
        };
        let pos = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                core.call(
                    &session,
                    "playback.play",
                    Some(json!({
                        "commandId": CommandId::from(key(50)),
                        "source": { "type": "tracks", "trackIds": [track_id] },
                    })),
                )
                .unwrap();
                let mut buf = vec![0.0_f32; 4_410 * 2];
                let deadline = Instant::now() + Duration::from_secs(60);
                while step.render_into(&mut buf) == 0 {
                    assert!(
                        Instant::now() < deadline,
                        "stepped decoder never produced PCM"
                    );
                    std::thread::yield_now();
                }
                core.tick_player(&core.own).unwrap();
                let pos = core.playback_get(&core.own).unwrap().position_ms;
                assert!(pos > 0);

                // Poison coordination while an OpenScope is active (`opening = true`):
                // dropping the scope leaves `opening` set because `OpenScope::drop`
                // cannot acquire the poisoned mutex, yet `PlayerGuard` drop wakes
                // the actor which must detect poison before `is_opening()` and
                // dispose/flush the healthy player.
                let _guard = core.own.lock_player().unwrap();
                let _scope = core.own.open.enter().unwrap();
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    core.own
                        .open
                        .with_state_for_test(|| panic!("poison OpenCancel while scope active"));
                }));
                pos
            })
            .await
            .unwrap()
        };
        assert!(hub.core.own.open.is_opening());

        let deadline = Instant::now() + Duration::from_secs(60);
        while hub.core.has_player() || hub.core.player_updates().borrow().is_some() {
            assert!(
                Instant::now() < deadline,
                "actor must dispose poisoned slot even while OpenCancel::is_opening remains true"
            );
            // sleep: wait for async actor to dispose poisoned slot.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        hub.core.wait_disposals().await;

        let outbox = hub
            .core
            .with_stores(|s| ritornel_playback::outbox_listens(&s.server, false))
            .unwrap()
            .unwrap();
        assert_eq!(outbox.len(), 1);
        let record = outbox[0].record.as_ref().unwrap();
        assert_eq!(record.end_reason, "shutdown");
        assert!(record.end_position_ms >= i64::try_from(pos).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn actor_disposal_remains_joinable_for_shutdown_flush() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let (step, track_id) = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                let (renderer, step) = ritornel_playback::LocalAudioBackend::stepped(44_100, 2);
                let player = core
                    .with_stores(|stores| {
                        let setup = ritornel_playback::PlayerSetup {
                            server_id: core.server_id(),
                            player_id: core.server_id(),
                            device: None,
                            platform: None,
                            run: Id::from_bytes([0xb5; 16]),
                            clock: Arc::new(ritornel_engine::SystemClock),
                            timekeeper: Arc::new(ritornel_playback::SystemTimekeeper),
                            entropy: Arc::new(ritornel_engine::OsEntropy),
                            checkpoint_every_ms: ritornel_playback::CHECKPOINT_EVERY_MS,
                            close_output_after_ms: ritornel_playback::CLOSE_OUTPUT_AFTER_MS,
                        };
                        Player::restore(setup, Box::new(renderer), stores.server(), None)
                    })
                    .unwrap()
                    .unwrap()
                    .0;
                core.set_player(player);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                (step, tracks["tracks"][0]["trackId"].clone())
            })
            .await
            .unwrap()
        };
        let pos = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                core.call(
                    &session,
                    "playback.play",
                    Some(json!({
                        "commandId": CommandId::from(key(49)),
                        "source": { "type": "tracks", "trackIds": [track_id] },
                    })),
                )
                .unwrap();
                let mut buf = vec![0.0_f32; 4_410 * 2];
                let deadline = Instant::now() + Duration::from_secs(60);
                while step.render_into(&mut buf) == 0 {
                    assert!(
                        Instant::now() < deadline,
                        "stepped decoder never produced PCM"
                    );
                    std::thread::yield_now();
                }
                core.tick_player(&core.own).unwrap();
                let pos = core.playback_get(&core.own).unwrap().position_ms;
                assert!(pos > 0);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    core.own
                        .open
                        .with_state_for_test(|| panic!("poison only OpenCancel for actor"));
                }));
                core.own.wake.notify_one();
                pos
            })
            .await
            .unwrap()
        };

        let actor = hub
            .core
            .shutdown_player()
            .expect("actor-driven disposal must keep handle joinable for shutdown");
        actor.await.unwrap();
        assert!(!hub.core.has_player());
        let outbox = hub
            .core
            .with_stores(|s| ritornel_playback::outbox_listens(&s.server, false))
            .unwrap()
            .unwrap();
        assert_eq!(outbox.len(), 1);
        let record = outbox[0].record.as_ref().unwrap();
        assert_eq!(record.end_reason, "shutdown");
        assert!(record.end_position_ms >= i64::try_from(pos).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queue_clear_after_revision_read_does_not_cancel_newer_play_open() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac", "b.flac"])
            })
            .await
            .unwrap();
        }
        let rev_before = hub.call("playback.get", json!({})).await["queueRevision"]
            .as_u64()
            .unwrap();

        let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
        tokio::task::spawn_blocking(move || {
            // Hold `own.player` to simulate a newer `playback.play` (rev_before + 1)
            // before it commits or opens. Spawn `queue.clear(expectedRevision = rev_before)`:
            // it passes its initial revision check and waits in `lock_unless_opening`.
            let mut held = core.hold_player();
            let (core_clear, session_clear) = (Arc::clone(&core), Arc::clone(&session));
            let clear_thread = std::thread::spawn(move || {
                core_clear.call(
                    &session_clear,
                    "queue.edit",
                    Some(json!({
                        "type": "clear",
                        "commandId": CommandId::from(key(41)),
                        "expectedRevision": rev_before,
                    })),
                )
            });

            // Wait until `queue.clear` has entered `cancel_command` (holding
            // `cancel_gate`) before committing the newer revision and opening.
            while core.own.cancel_gate.try_lock().is_ok() {
                std::thread::yield_now();
            }
            // Commit a newer queue revision while still holding `own.player`, then
            // open a fresh `OpenScope` (just as a newer `playback.play` does).
            // `queue.clear` must wake from `lock_unless_opening`, re-read the new
            // revision, return Conflict, and NEVER cancel the newer open scope.
            let handles = core.store_handles().unwrap();
            let req = ritornel_playback::Request {
                command: ritornel_engine::Command {
                    id: Id::from_bytes([42; 16]),
                    fingerprint: ritornel_engine::Fingerprint::of("queue.clear", b"{}"),
                },
                method: "queue.clear",
                answer: Box::new(|_| "{}".to_owned()),
            };
            held.as_mut()
                .unwrap()
                .clear(req, Some(rev_before as i64), &handles.server)
                .unwrap();
            let scope = core.own.open.enter().unwrap();
            let err = clear_thread
                .join()
                .unwrap()
                .expect_err("stale queue.clear must return Conflict");
            assert_eq!(err.kind(), ErrorCode::Conflict);
            assert!(
                !scope.is_cancelled(),
                "stale queue.clear must never cancel a newer play open"
            );
            drop(scope);
            drop(held);
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn player_feed_during_same_output_reopen_keeps_last_published_state() {
        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let (_step, track_id) = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                // Install a stepped null backend so the 500 ms fixture never
                // drains on wall-clock time while this test subscribes and pauses.
                let (renderer, step) = ritornel_playback::LocalAudioBackend::stepped(44_100, 2);
                let player = core
                    .with_stores(|stores| {
                        let setup = ritornel_playback::PlayerSetup {
                            server_id: core.server_id(),
                            player_id: core.server_id(),
                            device: None,
                            platform: None,
                            run: Id::from_bytes([0xb1; 16]),
                            clock: Arc::new(ritornel_engine::SystemClock),
                            timekeeper: Arc::new(ritornel_playback::SystemTimekeeper),
                            entropy: Arc::new(ritornel_engine::OsEntropy),
                            checkpoint_every_ms: ritornel_playback::CHECKPOINT_EVERY_MS,
                            close_output_after_ms: ritornel_playback::CLOSE_OUTPUT_AFTER_MS,
                        };
                        Player::restore(setup, Box::new(renderer), stores.server(), None)
                    })
                    .unwrap()
                    .unwrap()
                    .0;
                core.set_player(player);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                (step, tracks["tracks"][0]["trackId"].clone())
            })
            .await
            .unwrap()
        };
        // Stop the background actor so ticks and wall-clock stall detection
        // only happen under explicit test control.
        if let Some(actor) = hub.core.own.stop_actor() {
            let _ = actor.await;
        }
        let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
        tokio::task::spawn_blocking(move || {
            core.call(
                &session,
                "playback.play",
                Some(json!({
                    "commandId": CommandId::from(key(42)),
                    "source": { "type": "tracks", "trackIds": [track_id] },
                })),
            )
            .unwrap();
            // Simulate an in-flight same-output stale reopen: `own.player` is
            // held and `own.open` is active, while `live` still reflects the
            // last published `Playing` state.
            let held = core.hold_player();
            let scope = core.own.open.enter().unwrap();

            // `playback.get` still reports Buffering during the active open.
            let during = core.playback_get(&core.own).unwrap();
            assert_eq!(during.status, PlaybackStatus::Buffering);

            // `player_feed` serves the last published state (`Playing`) rather
            // than a synthetic `Buffering` that a silent same-output reopen
            // would never overwrite.
            let (snapshot, mut rx) = core.player_feed().unwrap();
            let playback = snapshot.iter().find_map(|ev| match ev {
                ritornel_contract::LinkPlayerEvent::Playback(pb) => Some(pb),
                _ => None,
            });
            assert_eq!(playback.unwrap().state.status, PlaybackStatus::Playing);
            let progress = snapshot.iter().find_map(|ev| match ev {
                ritornel_contract::LinkPlayerEvent::Progress(p) => Some(p),
                _ => None,
            });
            assert!(progress.unwrap().playing);

            // Same-output reopen completes without emitting `PlayerEvent::State`.
            drop(scope);
            drop(held);
            core.tick_player(&core.own).unwrap();

            // Subsequent state transitions still arrive on the subscribed feed.
            core.call(
                &session,
                "playback.pause",
                Some(json!({ "commandId": CommandId::from(key(43)) })),
            )
            .unwrap();
            let mut saw_paused = false;
            while let Ok((_, ev)) = rx.try_recv() {
                if let ritornel_contract::LinkPlayerEvent::Playback(pb) = ev
                    && pb.state.status == PlaybackStatus::Paused
                {
                    saw_paused = true;
                }
            }
            assert!(
                saw_paused,
                "feed must still deliver post-reopen transitions"
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn player_idle_close_surfaces_taken_over_problem_without_stopping_new_source() {
        use crate::external::StreamTokens;
        use crate::external::mock::StartupPauseMode;
        use crate::external::renderer::{Timing, UpnpBackend};
        use crate::testing::SetClock;
        use ritornel_engine::{Command, Fingerprint, OsEntropy};
        use ritornel_playback::{ContextKind, PlayTracks, Request, Timekeeper};
        use std::sync::atomic::AtomicI64;

        #[derive(Debug)]
        struct FakeTime(Arc<AtomicI64>);
        impl Timekeeper for FakeTime {
            fn mono_ms(&self) -> i64 {
                self.0.load(Ordering::Relaxed)
            }
            fn boot(&self) -> Option<Id> {
                Some(Id::from_bytes([7; 16]))
            }
            fn zone(&self) -> Option<String> {
                None
            }
        }

        let (core, scratch) = crate::testing::core_with(Hub::services());
        let hub = Hub::on(core, scratch).await;
        let path = hub.scratch.path().to_owned();
        let track_id: Id = {
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || {
                crate::dispatch::tests::playing(&core, &session, &path, &["a.flac"]);
                let tracks = core
                    .call(
                        &session,
                        "sources.items",
                        Some(json!({ "path": path.join("music").display().to_string() })),
                    )
                    .unwrap();
                serde_json::from_value::<ritornel_contract::TrackId>(
                    tracks["tracks"][0]["trackId"].clone(),
                )
                .unwrap()
                .into()
            })
            .await
            .unwrap()
        };
        let (server, library) = hub
            .core
            .with_stores(|stores| {
                (
                    Arc::clone(&stores.server),
                    hub.core.library_in(stores).unwrap(),
                )
            })
            .unwrap();
        let mock = Mock::new().await;
        mock.firmware.lock().unwrap().startup_pause = StartupPauseMode::RefuseUntilPlaying;
        let device = mock.device().await;
        let id = device.player_id;
        let (_tx, devices) = watch::channel(Devices::from([(id, device)]));
        let (backend, mut actor) = UpnpBackend::prepare_actor(
            id,
            devices,
            "127.0.0.1:4747".parse().unwrap(),
            StreamTokens::default(),
            Timing::default(),
        )
        .unwrap();
        let mono = Arc::new(AtomicI64::new(1_000));
        let setup = PlayerSetup {
            server_id: hub.core.server_id(),
            player_id: id,
            device: None,
            platform: None,
            run: key(3),
            clock: Arc::new(SetClock::at(1_794_776_400_000)),
            timekeeper: Arc::new(FakeTime(Arc::clone(&mono))),
            entropy: Arc::new(OsEntropy),
            checkpoint_every_ms: CHECKPOINT_EVERY_MS,
            close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
        };
        let catalog = library.store() as &dyn Catalog;
        let (mut player, _) =
            Player::restore(setup, Box::new(backend), &server, Some(catalog)).unwrap();
        let req = |n: u8, method: &'static str| Request {
            command: Command {
                id: key(n),
                fingerprint: Fingerprint::of(method, &[n]),
            },
            method,
            answer: Box::new(|_| String::new()),
        };

        player
            .play(
                req(10, "playback.play"),
                PlayTracks {
                    tracks: vec![track_id],
                    start: Some(0),
                    context: (ContextKind::Manual, None),
                    actor: None,
                    shuffle: None,
                    known: true,
                },
                &server,
                Some(catalog),
            )
            .unwrap();
        actor.flush().await;
        mock.set("CurrentTransportState", "TRANSITIONING");
        player.pause(req(11, "playback.pause"), &server).unwrap();
        actor.flush().await;

        let mut clock_at = tokio::time::Instant::now();
        mock.set("CurrentTransportState", "PLAYING");
        clock_at += Duration::from_secs(1);
        actor.poll(|| clock_at).await;
        clock_at += Duration::from_secs(5);
        actor.poll(|| clock_at).await;
        player.tick(&server, Some(catalog)).unwrap();
        assert!(player.state().output_failing.is_none());

        // Takeover lands between the last poll and the 30 s idle close.
        mock.set("CurrentTransportState", "STOPPED");
        mono.fetch_add(CLOSE_OUTPUT_AFTER_MS, Ordering::Relaxed);

        player.tick(&server, Some(catalog)).unwrap();
        actor.flush().await;
        player.tick(&server, Some(catalog)).unwrap();

        assert!(
            !mock
                .firmware
                .lock()
                .unwrap()
                .calls
                .iter()
                .any(|(n, _)| n == "Stop")
        );
        let failing = player.state().output_failing.unwrap();
        assert_eq!(failing.reason, Some(OutputProblemReason::TakenOver));
    }
}
