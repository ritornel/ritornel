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

use ritornel_contract::{ErrorCode, Id, PlaybackState, PlayerInfo, RpcError};
use ritornel_engine::playback::{OpenCancel, OutputFailing, OutputRuntime, Player};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::error;

use super::playback::no_player;
use super::{Core, Stores, lock};

#[cfg(feature = "upnp")]
use {
    super::playback::{refused, shutdown_and_log},
    super::players::{clean_optional_text, summary_of, unreachable},
    super::run,
    crate::external::discovery::{Device, Devices},
    crate::external::renderer::stream_endpoint,
    ritornel_contract::methods::{Method, PlaybackGet, QueueWindow},
    ritornel_contract::{
        Event, HardwareKind, OutputInfo, OutputMode, PlaybackStatus, PlayedVia, PlayerKind,
        PlayerSummary, Repeat,
    },
    ritornel_engine::Error as EngineError,
    ritornel_engine::SystemTimekeeper,
    ritornel_engine::playback::{CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, Catalog, PlayerSetup},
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

struct WakeOnDrop<'a>(&'a OpenCancel);

impl Drop for WakeOnDrop<'_> {
    fn drop(&mut self) {
        self.0.wake();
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
            _wake: WakeOnDrop(&self.open),
        }
    }

    /// Acquires exclusive access to this slot's player, waking non-blocking
    /// readers when released.
    pub(super) fn lock_player(&self) -> PlayerGuard<'_> {
        self.guard(lock(&self.player))
    }

    /// Cancels any active open on this slot and acquires exclusive access to
    /// its player.
    pub(super) fn cancel_and_lock_player(&self) -> PlayerGuard<'_> {
        let _cancel = self.open.begin_cancel();
        self.lock_player()
    }

    /// Acquires the player mutex only if no open is active (or starts while
    /// waiting for a fast holder), returning `None` immediately when opening.
    pub(super) fn lock_unless_opening(&self) -> Option<PlayerGuard<'_>> {
        self.open
            .lock_unless_opening(&self.player)
            .map(|g| self.guard(g))
    }

    /// Non-blocking `try_lock` over the player mutex (recovering from poison),
    /// waking waiters on drop.
    pub(super) fn try_lock_player(&self) -> Option<PlayerGuard<'_>> {
        match self.player.try_lock() {
            Ok(guard) => Some(self.guard(guard)),
            Err(TryLockError::Poisoned(poisoned)) => Some(self.guard(poisoned.into_inner())),
            Err(TryLockError::WouldBlock) => None,
        }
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

    /// Signals this slot's `PlayerActor` task to exit and returns its handle.
    pub(super) fn stop_actor(&self) -> Option<JoinHandle<()>> {
        let task = lock(&self.actor).take()?;
        task.stop.store(true, Ordering::Release);
        self.wake.notify_one();
        Some(task.handle)
    }

    /// Cancels any active open, aborts the actor (and device task), and drops
    /// the player after draining any in-flight blocking tick before `HeldDir`
    /// releases the data directory.
    pub(super) fn abandon_actor(&self) {
        self.open.close();
        if let Some(handle) = self.stop_actor() {
            handle.abort();
        }
        let taken = self.lock_player().take();
        drop(taken);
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
        let peek = (!slot_arc.open.is_opening())
            .then(|| slot_arc.try_lock_player())
            .flatten()
            .map(|guard| {
                guard.as_ref().map(|player| {
                    let needs = player.needs_tick();
                    slot_arc.ticking.store(needs, Ordering::Release);
                    (needs, slot_arc.rating_dirty.load(Ordering::Acquire))
                })
            });
        let sleep_for = match peek {
            Some(None) => break,
            Some(Some((_, dirty))) if woken || dirty => {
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
            Some(Some((needs, _))) => needs.then_some(ACTOR_TICK),
            None => Some(ACTOR_TICK),
        };
        let busy = peek.is_none();
        drop(core_arc);
        drop(slot_arc);
        tokio::select! {
            () = wake.notified() => woken = true,
            () = async {
                match sleep_for {
                    Some(d) => tokio::time::sleep(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if !busy {
                    woken = true;
                }
            }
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

fn stopping() -> RpcError {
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
    pub(super) fn external_state_changed(&self, _slot: &Slot, _playback: &PlaybackState) {}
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
            for id in stores.server.other_players(self.server_id)? {
                let named = match stores.library_read().as_ref() {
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
            device: Some((HardwareKind::Speaker, PlayedVia::Upnp)),
            run,
            clock: Arc::clone(&self.clock),
            timekeeper: Arc::new(SystemTimekeeper),
            entropy: Arc::clone(&self.entropy),
            checkpoint_every_ms: CHECKPOINT_EVERY_MS,
            close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
            fail_at_position_ms: None,
            fail_saves_after_ms: None,
        };
        let library = stores.library_read();
        let open = Arc::new(OpenCancel::default());
        let (mut player, _) = Player::restore(
            setup,
            Box::new(renderer),
            &stores.server,
            library.as_deref().map(|library| library as &dyn Catalog),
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
                summary: Mutex::new(PlayerSummary {
                    status: PlaybackStatus::Stopped,
                    title: None,
                    output: None,
                }),
                task: Mutex::new(Some(task)),
            }),
        ));
        self.external_state_changed(&slot, &self.playback_state(&slot, &state));
        self.refresh_live(&slot, &player);
        *slot.lock_player() = Some(player);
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
                .with_detail("reason", "no_player")
        })?);
        Self::library(stores, |library| {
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

    /// Keeps what `players.list` says of an external player, and tells the
    /// clients when that changed. Called with the player held.
    pub(super) fn external_state_changed(&self, slot: &Slot, playback: &PlaybackState) {
        let Some(external) = &slot.external else {
            return;
        };
        let now = summary_of(playback);
        let before = std::mem::replace(&mut *lock(&external.summary), now.clone());
        if before != now {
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
                since_ms: seen.since_ms,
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
        for (id, slot) in slots {
            let _cancel = slot.open.begin_cancel();
            actors.extend(slot.stop_actor());
            let taken = slot.lock_player().take();
            slot.open.close();
            if let Some(mut player) = taken {
                if let Some(handles) = self.store_handles() {
                    shutdown_and_log(Some(id), &mut player, &handles.server);
                }
                drop(player);
            }
            *lock(&slot.live) = None;
            // Emptied, it says nothing more.
            #[cfg(feature = "lastfm")]
            if let Some(lastfm) = self.lastfm() {
                lastfm.cancel_now_playing(id);
            }
            if slot.sounding.swap(false, Ordering::Relaxed) {
                self.external_sounds(id, false);
            }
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
                since: 1,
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
        assert_eq!((row.reachable, row.since_ms), (false, 70));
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
                assert_eq!((row.reachable, row.since_ms), (false, 70));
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
            "from": PlayerId::from(hub.core.server_id()),
            "to": PlayerId::from(hub.device.player_id), "entryId": QueueEntryId::from(entry),
            "commandId": CommandId::from(key(5))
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
        let pending = hub
            .core
            .with_stores(|stores| stores.server.pending_moves().unwrap().len());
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
    fn slot_try_lock_player_recovers_poisoned_mutex() {
        let slot = Arc::new(Slot::own(Id::from_bytes([9; 16])));
        let poisoned = Arc::clone(&slot);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock_player();
            panic!("poison slot player mutex");
        })
        .join();
        assert!(slot.try_lock_player().is_some());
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
            let req = ritornel_engine::playback::Request {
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
                let (renderer, step) =
                    ritornel_engine::playback::LocalAudioBackend::stepped(44_100, 2);
                let player = core
                    .with_stores(|stores| {
                        let setup = ritornel_engine::playback::PlayerSetup {
                            server_id: core.server_id(),
                            player_id: core.server_id(),
                            device: None,
                            run: Id::from_bytes([0xb1; 16]),
                            clock: Arc::new(ritornel_engine::SystemClock),
                            timekeeper: Arc::new(ritornel_engine::SystemTimekeeper),
                            entropy: Arc::new(ritornel_engine::OsEntropy),
                            checkpoint_every_ms: ritornel_engine::playback::CHECKPOINT_EVERY_MS,
                            close_output_after_ms: ritornel_engine::playback::CLOSE_OUTPUT_AFTER_MS,
                            fail_at_position_ms: None,
                            fail_saves_after_ms: None,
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
            let (snapshot, mut rx) = core.player_feed();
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
}
