//! The players this server runs. Its own plays on this machine, and a hub
//! has one besides for each external device that has been played to. See
//! "External players" in docs/internals/playback.md.
//!
//! A device that has only been found is a row in `players.list` and nothing
//! more. Its player is made by the first command sent to it, and at start
//! for one that has a session.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use ritornel_contract::methods::{Method, PlaybackGet, QueueWindow};
use ritornel_contract::{
    DeviceKind, ErrorCode, Event, Id, OutputInfo, OutputMode, PlaybackState, PlaybackStatus,
    PlayedVia, PlayerInfo, PlayerKind, PlayerSummary, Repeat, RpcError,
};
use ritornel_engine::playback::{
    CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, Catalog, Player, PlayerSetup,
};
use ritornel_engine::{Error as EngineError, SystemTimekeeper};
use serde_json::Value;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use super::playback::{no_player, refused};
use super::players::{clean_optional_text, summary_of, unreachable};
use super::{Core, Stores, lock, run};
use crate::external::discovery::{Device, Devices};
use crate::external::renderer::stream_endpoint;

/// What a device that gives no name is called.
const UNNAMED: &str = "Network player";

/// A player this server runs, held while a call or a tick changes it.
#[derive(Debug)]
pub(crate) struct Slot {
    pub(super) id: Id,
    player: Mutex<Option<Player>>,
    /// Whether it plays, or is about to, as the last call or tick left it.
    pub(super) sounding: AtomicBool,
    pub(super) external: Option<External>,
}

/// What a slot knows of the device its player drives.
#[derive(Debug)]
pub(super) struct External {
    seen: Mutex<Seen>,
    summary: Mutex<PlayerSummary>,
    /// The task that talks to the device.
    task: Mutex<Option<JoinHandle<()>>>,
}

/// The device as it was last discovered.
#[derive(Debug, Clone)]
struct Seen {
    name: String,
    fixed_volume: bool,
    since_ms: i64,
}

impl Seen {
    fn of(device: &Device) -> Self {
        Self {
            name: name_of(device),
            fixed_volume: device.fixed_volume,
            since_ms: device.since_ms,
        }
    }
}

impl External {
    pub(super) fn name(&self) -> String {
        lock(&self.seen).name.clone()
    }
}

impl Slot {
    /// This server's own, which has no player until it is given one.
    pub(super) fn own(id: Id) -> Self {
        Self {
            id,
            player: Mutex::new(None),
            sounding: AtomicBool::new(false),
            external: None,
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Option<Player>> {
        lock(&self.player)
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

/// The external players this hub runs.
#[derive(Debug, Default)]
pub(super) struct Externals {
    start: OnceLock<Start>,
    slots: Mutex<BTreeMap<Id, Arc<Slot>>>,
    /// Held while a player is made, so that two commands make one between
    /// them, and whether the server has stopped making any.
    stopped: Mutex<bool>,
}

/// What every external player is made with.
#[derive(Debug)]
struct Start {
    /// Where the devices fetch their audio.
    listener: SocketAddr,
    run: Id,
}

fn stopping() -> RpcError {
    RpcError::new(ErrorCode::Unavailable, "the server is stopping")
}

fn name_of(device: &Device) -> String {
    clean_optional_text(&device.control.device.friendly_name).unwrap_or_else(|| UNNAMED.to_owned())
}

/// The output of a device nothing is loaded on.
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
    /// Brings back the external players of earlier runs, paused, and lets
    /// others be made from here on. Their devices fetch audio from
    /// `listener`. Nothing is sent to a device.
    pub(crate) fn start_external_players(
        &self,
        listener: SocketAddr,
        run: Id,
    ) -> Result<(), crate::Error> {
        let _ = self.externals.start.set(Start { listener, run });
        if !self.is_hub() {
            return Ok(());
        }
        self.with_stores(|stores| {
            for id in stores.server.other_players(self.server_id)? {
                let named = {
                    let library = stores
                        .library
                        .read()
                        .unwrap_or_else(PoisonError::into_inner);
                    match library.as_ref() {
                        Some(library) => library.player_name(id)?,
                        None => None,
                    }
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
        let start = self
            .externals
            .start
            .get()
            .ok_or_else(|| EngineError::Playback("the server is starting".to_owned()))?;
        let (renderer, task) = self
            .external_renderer(id, start.listener)
            .map_err(|error| EngineError::Playback(error.to_string()))?;
        let setup = PlayerSetup {
            server_id: self.server_id,
            player_id: id,
            device: Some((DeviceKind::Speaker, PlayedVia::Upnp)),
            run: start.run,
            clock: Arc::clone(&self.clock),
            timekeeper: Arc::new(SystemTimekeeper),
            entropy: Arc::clone(&self.entropy),
            checkpoint_every_ms: CHECKPOINT_EVERY_MS,
            close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
            fail_at_position_ms: None,
            fail_saves_after_ms: None,
        };
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let (player, _) = Player::restore(
            setup,
            Box::new(renderer),
            &stores.server,
            library.as_ref().map(|library| library as &dyn Catalog),
        )?;
        drop(library);
        let state = player.state();
        info!(player = %id, name = %seen.name, "an external player is ready");
        let slot = Slot {
            id,
            player: Mutex::new(Some(player)),
            sounding: AtomicBool::new(false),
            external: Some(External {
                seen: Mutex::new(seen),
                summary: Mutex::new(PlayerSummary {
                    status: PlaybackStatus::Stopped,
                    title: None,
                    output: None,
                }),
                task: Mutex::new(Some(task)),
            }),
        };
        self.external_state_changed(&slot, &self.playback_state(&slot, &state));
        Ok(Arc::new(slot))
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

    /// The players this server runs now.
    pub(crate) fn players_here(&self) -> Vec<Arc<Slot>> {
        let own = self.has_player().then(|| Arc::clone(&self.own));
        let externals = lock(&self.externals.slots);
        own.into_iter().chain(externals.values().cloned()).collect()
    }

    /// What wakes the control loop of a server that had no player.
    pub(crate) fn ticks(&self) -> &crate::playback::Wake {
        &self.ticks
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
                .ensure_external_player(self.server_id, id, &seen.name)
                .map_err(refused)
        })?;
        let slot = self.make_player(stores, id, seen).map_err(refused)?;
        lock(&self.externals.slots).insert(id, Arc::clone(&slot));
        self.ticks.wake();
        Ok(slot)
    }

    /// Refuses a move to a device that does not answer, or cannot reach this
    /// hub's audio, so that the music stays where it is.
    pub(super) fn require_reachable_device(&self, id: Id) -> Result<(), RpcError> {
        let device = self.devices.borrow().get(&id).cloned();
        match (device, self.external_slot(id)) {
            (Some(device), _) if device.reachable => {
                let start = self.externals.start.get().ok_or_else(stopping)?;
                let ip = device.control.device.renderer_ip;
                stream_endpoint(start.listener, ip)
                    .map(|_| ())
                    .map_err(|error| {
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
                player_id: id,
                name: seen.name,
                kind: PlayerKind::External,
                server_id: self.server_id,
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
                    library.ensure_external_player(self.server_id, *id, &seen.name)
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
    /// makes no more. Each lets its stream go at once and tells its device to
    /// stop. Returns the tasks that do, to be waited for.
    pub(crate) fn stop_external_players(&self) -> Vec<JoinHandle<()>> {
        *lock(&self.externals.stopped) = true;
        // The slots stay, empty, so that a move still owed one is kept for
        // the next run.
        let slots = lock(&self.externals.slots).clone();
        let mut tasks = Vec::new();
        for (id, slot) in slots {
            let done = self.with_stores(|stores| {
                let mut player = slot.lock().take()?;
                let saved = player.shutdown(&stores.server);
                Some(saved.map(|_| player.save_failing().map(str::to_owned)))
            });
            match done.flatten() {
                Some(Err(error)) => {
                    error!(%error, player = %id, "an external player could not save where it was");
                }
                Some(Ok(Some(error))) => {
                    error!(%error, player = %id, "an external player could not save its listens");
                }
                _ => {}
            }
            // Emptied, it says nothing more.
            #[cfg(feature = "lastfm")]
            if let Some(lastfm) = self.lastfm() {
                lastfm.cancel_now_playing(id);
            }
            if slot.sounding.swap(false, Ordering::Relaxed) {
                self.external_sounds(id, false);
            }
            tasks.extend(slot.external.as_ref().and_then(|e| lock(&e.task).take()));
        }
        tasks
    }
}

/// Follows what discovery finds for as long as the server runs.
pub(crate) async fn follow_devices(core: Arc<Core>) {
    let mut devices: watch::Receiver<Devices> = core.external_devices();
    let mut before = Devices::new();
    loop {
        let now = devices.borrow_and_update().clone();
        let (work, next) = (Arc::clone(&core), now.clone());
        let done = tokio::task::spawn_blocking(move || work.devices_changed(&before, &next)).await;
        if done.is_err() || devices.changed().await.is_err() {
            return;
        }
        before = now;
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};

    use ritornel_contract::{OutputProblem, OutputProblemReason};
    use serde_json::json;

    use super::*;
    use crate::external::mock::Mock;
    use crate::session::{Session, SessionGrant};
    use crate::testing::{Scratch, core};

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
        /// A hub that has found a device.
        async fn new() -> Self {
            let (core, scratch) = core();
            let hub = Self::on(Arc::new(core), scratch).await;
            hub.call("library.create", json!({ "idempotencyKey": key(1) }))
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
            hub.core
                .start_external_players("127.0.0.1:9".parse().unwrap(), key(2))
                .unwrap();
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
                "player": self.device.player_id, "idempotencyKey": key(byte), "muted": true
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
            let named = self.core.with_library(|_, library| library.player_name(id));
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
            let mut params = json!({ "player": player, "idempotencyKey": key(byte) });
            params
                .as_object_mut()
                .unwrap()
                .extend(what.as_object().unwrap().clone());
            let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
            tokio::task::spawn_blocking(move || core.call(&session, "playback.set", Some(params)))
        };
        let state = async || hub.call("playback.get", json!({ "player": player })).await;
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
        let set = json!({ "player": id, "idempotencyKey": key(3), "volume": 0.2 });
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
        let (core, scratch) = core();
        let hub = Hub::on(Arc::new(core), scratch).await;
        let moves = hub.core.start_moves();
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
            "from": hub.core.server_id(), "to": hub.device.player_id, "entryId": entry,
            "idempotencyKey": key(5)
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
            (&json!("playing"), &json!(entry), &json!(2))
        );
        // Nothing was journaled, nor made for the device.
        let pending = hub
            .core
            .with_stores(|stores| stores.server.pending_moves().unwrap().len());
        assert_eq!(pending, Some(0));
        assert!(hub.core.external_slot(hub.device.player_id).is_none());
        assert_eq!(hub.endpoint(), None);
        hub.core.stop_moves();
        moves.await.unwrap();
    }

    #[tokio::test]
    async fn a_stop_empties_each_player_and_makes_no_more() {
        let hub = Hub::new().await;
        hub.mute(3).await;
        for task in hub.core.stop_external_players() {
            task.await.unwrap();
        }
        let id = hub.device.player_id;
        let mute = json!({ "player": id, "idempotencyKey": key(4), "muted": false });
        let (core, session) = (Arc::clone(&hub.core), Arc::clone(&hub.session));
        let refused =
            tokio::task::spawn_blocking(move || core.call(&session, "playback.set", Some(mute)))
                .await
                .unwrap()
                .unwrap_err();
        assert_eq!(refused.kind(), ErrorCode::Unavailable);
    }
}
