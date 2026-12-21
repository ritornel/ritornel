//! A synchronous Renderer handle. Only its actor waits for HTTP or the polling clock.

use super::{
    discovery::{Device, Devices},
    stream::{Lease, StreamFile, StreamTokens, hub_lan_ip_for},
    upnp::{self, Upnp},
};
use ritornel_contract::{OutputMode, OutputProblemReason};
use ritornel_playback::{
    End, Event, FileFacts, Format, OpenCancel, OpenGate, Played, Progress, RenderError, Renderer,
    TrackMeta, VolumeAsked,
};
use std::{
    fmt,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::AtomicU64, mpsc as std_mpsc},
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
    time::Instant,
};

mod actor;
mod state;
use state::{
    LoadedSession, LoadedStage, ObserveAction, OurUris, PendingPause, PlaybackClock, QueuedNext,
    State, Track, TrackPhase,
};

// External-renderer timing and settle constants (inherited conservative defaults
// unless noted):
/// Active playback/startup/pending-pause poll cadence; drives remote event & EOF latency.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Scales `Timing::poll` while paused or idle (5 s default); bounds paused traffic & takeover lag.
pub(super) const PAUSED_POLL_MULTIPLIER: u32 = 5;
/// Inherited default startup wait before first audio fetch (`Unreachable`). Observed on a
/// WiiM Pro Plus: loads show `STOPPED` (`RelTime == TrackDuration`) for 0.25-0.9 s first.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
/// Inherited default startup wait after first fetch (`Lost`) and `pause_retry` lifetime.
const BUFFERING_TIMEOUT: Duration = Duration::from_secs(30);
/// Inherited default post-seek settle window ignoring stale position / transient `STOPPED`.
/// Observed on a WiiM Pro Plus: seeks stay `PLAYING` with 1-sample lag and ~0.7 s reply.
const SEEK_SETTLE: Duration = Duration::from_secs(3);
/// Inherited default post-command echo suppression & post-pause settle window.
const CONTROL_SETTLE: Duration = Duration::from_secs(4);
/// Post-gapless-join window ignoring trailing `RelTime` from the prior track.
const CARRY_SETTLE: Duration = Duration::from_millis(2500);
/// Consecutive poll failures tolerated before faulting active/paused playback.
const POLL_GRACE: Duration = Duration::from_secs(18);
/// Per-attempt timeout for a pre-command ownership probe before retrying or failing closed.
const GUARD_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Single retry delay for a failed pre-command ownership probe before failing closed.
const GUARD_RETRY_DELAY: Duration = Duration::from_millis(250);
/// Margin from track duration within which `STOPPED` drains instead of faulting `TakenOver`.
pub(super) const EOF_MARGIN_MS: u64 = 2_000;
/// Whole-second `RelTime` rounding slack for playhead credit and remote seeks.
pub(super) const CLOCK_SLACK_MS: u64 = 1_500;
/// Maximum `Pause` retries during startup if refused, unanswered, or deferred while connecting.
pub(super) const MAX_PAUSE_RETRIES: u8 = 3;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Timing {
    pub poll: Duration,
    pub startup: Duration,
    pub seek_settle: Duration,
    pub buffering: Duration,
    pub poll_grace: Duration,
    pub control_settle: Duration,
    pub carry_settle: Duration,
    pub guard_probe_timeout: Duration,
    pub guard_retry: Duration,
}
impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: POLL_INTERVAL,
            buffering: BUFFERING_TIMEOUT,
            poll_grace: POLL_GRACE,
            control_settle: CONTROL_SETTLE,
            carry_settle: CARRY_SETTLE,
            startup: STARTUP_TIMEOUT,
            seek_settle: SEEK_SETTLE,
            guard_probe_timeout: GUARD_PROBE_TIMEOUT,
            guard_retry: GUARD_RETRY_DELAY,
        }
    }
}

enum Action {
    Uri {
        next: bool,
        uri: String,
        metadata: String,
    },
    Play,
    Pause,
    /// Unconditional `Stop` sent only when taking control from an active
    /// competing source immediately before `SetAVTransportURI`.
    StopExternal,
    Seek {
        ms: u64,
        clear_next: bool,
    },
}

enum Guarded {
    /// `unload` / `Drop`: verify the speaker is still playing our URI before `Stop`.
    Stop(OurUris),
    /// Handoff `Take` (`pause_for_handoff`): verify against the live session before `Pause`.
    Pause,
}

enum Command {
    Volume,
    Direct {
        epoch: u64,
        serial: u64,
        action: Action,
    },
    Guarded {
        epoch: u64,
        serial: u64,
        kind: Guarded,
    },
}
type Shared = Arc<Mutex<State>>;
fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Maximum wait for an off-thread file metadata check on a UPnP track before
/// reporting the output unreachable instead of hanging commands or shutdown.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct UpnpBackend {
    id: ritornel_contract::Id,
    devices: watch::Receiver<Devices>,
    listener: SocketAddr,
    tokens: StreamTokens,
    shared: Shared,
    wake: Arc<Notify>,
    cancel: Arc<OpenCancel>,
    verify_gate: Arc<OpenGate>,
    commands: mpsc::UnboundedSender<Command>,
}
impl fmt::Debug for UpnpBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpnpBackend")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
impl UpnpBackend {
    /// The bound listener supplies its actual port. Routing selects the address
    /// reachable on the device's interface even on a multihomed hub. The task
    /// returned ends once the backend is dropped and its last command is sent.
    pub(crate) fn new(
        runtime: &Handle,
        id: ritornel_contract::Id,
        devices: watch::Receiver<Devices>,
        listener: SocketAddr,
        tokens: StreamTokens,
        timing: Timing,
    ) -> Result<(Self, JoinHandle<()>), RenderError> {
        let (backend, actor) = Self::prepare_actor(id, devices, listener, tokens, timing)?;
        Ok((backend, runtime.spawn(actor.run())))
    }

    /// Wake signal notified whenever the UPnP actor records a new observation.
    pub(crate) fn wake(&self) -> Arc<Notify> {
        Arc::clone(&self.wake)
    }

    fn prepare_actor(
        id: ritornel_contract::Id,
        devices: watch::Receiver<Devices>,
        listener: SocketAddr,
        tokens: StreamTokens,
        timing: Timing,
    ) -> Result<(Self, Actor), RenderError> {
        if timing.poll.is_zero() {
            return Err(unreachable("the renderer poll interval must be positive"));
        }
        let wake = Arc::new(Notify::new());
        let mut state = State::new(timing, Arc::clone(&wake));
        // The player shows the device's own volume from its first command on.
        if let Some(device) = devices.borrow().get(&id)
            && let Some(volume) = device.volume
        {
            state.emit(Event::RemoteVolume {
                volume: f32::from(volume) / 100.,
                muted: device.muted.unwrap_or(false),
            });
        }
        let shared = Arc::new(Mutex::new(state));
        let (commands, rx) = mpsc::unbounded_channel();
        let actor = Actor {
            id,
            devices: devices.clone(),
            listener,
            tokens: tokens.clone(),
            shared: shared.clone(),
            commands: rx,
            serial: 0,
        };
        Ok((
            Self {
                id,
                devices,
                listener,
                tokens,
                shared,
                wake,
                cancel: Arc::new(OpenCancel::default()),
                verify_gate: Arc::new(OpenGate::default()),
                commands,
            },
            actor,
        ))
    }

    /// Verifies `path` against `facts` on a bounded dedicated OS thread inside
    /// an `OpenCancel` scope (at most one in-flight check per backend) so a
    /// stalled network mount never hangs shutdown, non-blocking reads, or
    /// Tokio's shared blocking pool.
    fn verify_file(&self, path: &Path, facts: FileFacts) -> Result<(), RenderError> {
        let scope = self.cancel.enter()?;
        let deadline = std::time::Instant::now() + VERIFY_TIMEOUT;
        let guard = OpenGate::acquire(
            &self.verify_gate,
            &self.cancel,
            &scope,
            deadline,
            "a previous file check is still waiting on storage",
        )?;
        let path = path.to_path_buf();
        let cancel = Arc::clone(&self.cancel);
        let (tx, rx) = std_mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("ritornel-upnp-verify".to_owned())
            .spawn(move || {
                let _guard = guard;
                let _ = tx.send(verify(&path, facts));
                cancel.wake();
            })
            .map_err(|error| unreachable(format!("could not spawn file check: {error}")))?;
        scope.recv_until(
            &rx,
            deadline,
            "the file check thread stopped",
            "checking the audio file timed out",
        )
    }
    fn device(&self) -> Result<Device, RenderError> {
        self.devices
            .borrow()
            .get(&self.id)
            .cloned()
            .ok_or_else(|| unreachable("the external player is offline"))
    }
    fn send(&self, s: &mut State, action: Action) {
        s.serial = s.serial.wrapping_add(1);
        if self
            .commands
            .send(Command::Direct {
                epoch: s.epoch,
                serial: s.serial,
                action,
            })
            .is_err()
        {
            s.fail(unreachable("the renderer control task has stopped"));
        }
    }
    fn send_guarded(&self, s: &mut State, kind: Guarded) {
        s.serial = s.serial.wrapping_add(1);
        if self
            .commands
            .send(Command::Guarded {
                epoch: s.epoch,
                serial: s.serial,
                kind,
            })
            .is_err()
        {
            s.fail(unreachable("the renderer control task has stopped"));
        }
    }

    fn prepare(
        &self,
        path: &Path,
        facts: FileFacts,
        meta: &TrackMeta,
        span: u64,
        start: u64,
        next: bool,
    ) -> Result<(Track, Format, Action), RenderError> {
        let device = self.device()?;
        let ip = device.control.device.renderer_ip;
        let endpoint = stream_endpoint(self.listener, ip)?;
        self.verify_file(path, facts)?;
        let mime = meta
            .mime
            .clone()
            .unwrap_or_else(|| "application/octet-stream".into());
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or("audio");
        let file = Arc::new(StreamFile {
            path: path.into(),
            facts,
            mime,
            allowed_audio_ip: ip,
            art_id: meta.art_id,
            audio_hits: Arc::new(AtomicU64::new(0)),
        });
        let lease = self
            .tokens
            .reserve()
            .map_err(|e| unreachable(e.to_string()))?;
        let uri = lease.url(endpoint, &format!("track.{ext}"));
        let format = Format {
            codec: ext.to_owned(),
            sample_rate_hz: meta.sample_rate_hz.unwrap_or_default(),
            channels: meta.channels.unwrap_or(2),
            bits: meta.bit_depth,
            duration_ms: meta.duration_ms,
        };
        let track = Track {
            lease,
            endpoint,
            file,
            uri,
            span,
            start,
            position: start,
            meta: meta.clone(),
            heard_ms: 0,
            began: false,
            sampled: None,
        };
        let action = track.set_uri(next);
        Ok((track, format, action))
    }

    fn pause_with(&mut self, guarded: bool) {
        let mut s = lock(&self.shared);
        let settle = s.timing.control_settle;
        if let Some(session) = s.loaded_mut() {
            session.transport.command(false, Instant::now() + settle);
            session.pause_retry = None;
            if !guarded {
                session.handoff_pause_withheld = false;
            }
            // An intentional pause can leave a buffering device at STOPPED.
            // Keep observing its URI while the startup deadline is suspended.
            if let LoadedStage::Starting { deadline, .. } = &mut session.stage {
                *deadline = None;
            }
            if guarded {
                self.send_guarded(&mut s, Guarded::Pause);
            } else {
                self.send(&mut s, Action::Pause);
            }
        }
    }
}
/// Where a device at `ip` fetches audio from a hub listening at `listener`.
pub(crate) fn stream_endpoint(
    listener: SocketAddr,
    ip: std::net::IpAddr,
) -> Result<SocketAddr, RenderError> {
    if listener.ip().is_loopback() && !ip.is_loopback() {
        return Err(unreachable(
            "the hub listens on loopback; enable a private-network listener for this player",
        ));
    }
    if ip.is_ipv4() != listener.is_ipv4() {
        return Err(unreachable(
            "the hub listener and renderer need a common address family",
        ));
    }
    Ok(SocketAddr::new(
        hub_lan_ip_for(ip)
            .map_err(|_| unreachable(format!("no LAN route from the hub to {ip}")))?,
        listener.port(),
    ))
}
fn verify(path: &Path, facts: FileFacts) -> Result<(), RenderError> {
    let metadata = path.metadata().map_err(|e| RenderError {
        reason: if e.kind() == std::io::ErrorKind::NotFound {
            "missing"
        } else {
            "unreadable"
        },
        message: e.to_string(),
        fault: None,
    })?;
    if FileFacts::of(&metadata) != facts {
        return Err(RenderError {
            reason: "file_changed",
            message: "the audio file has changed since the scan".into(),
            fault: None,
        });
    }
    Ok(())
}
fn unreachable(message: impl Into<String>) -> RenderError {
    RenderError::output(OutputProblemReason::Unreachable, None, message)
}

fn control_error(error: upnp::Error) -> RenderError {
    let reason = if error == upnp::Error::Unreachable {
        OutputProblemReason::Unreachable
    } else {
        OutputProblemReason::Lost
    };
    RenderError::output(reason, None, error.to_string())
}

impl Renderer for UpnpBackend {
    fn rate(&self) -> u32 {
        0
    }
    fn name(&self) -> String {
        self.devices.borrow().get(&self.id).map_or_else(
            || self.id.to_string(),
            |d| d.control.device.friendly_name.clone(),
        )
    }
    fn mode(&self) -> OutputMode {
        OutputMode::Direct
    }
    fn channels(&self) -> u32 {
        2
    }
    fn load(
        &mut self,
        path: &Path,
        facts: FileFacts,
        meta: &TrackMeta,
        start_ms: u64,
        span: u64,
    ) -> Result<Format, RenderError> {
        let external_active = self.device()?.external_source.is_some();
        let (track, format, action) = self.prepare(path, facts, meta, span, start_ms, false)?;
        let mut s = lock(&self.shared);
        // Stop an active external source (such as Spotify Connect) before
        // loading our URI so firmware does not mix both audio streams at once.
        let taken = std::mem::take(&mut s.was_taken_over);
        let stop_first = external_active || taken;
        s.reset();
        s.phase = TrackPhase::Loaded(Box::new(LoadedSession::new(track)));
        if stop_first {
            self.send(&mut s, Action::StopExternal);
        }
        self.send(&mut s, action);
        Ok(format)
    }
    fn queue_next(
        &mut self,
        path: &Path,
        facts: FileFacts,
        meta: &TrackMeta,
        span: u64,
    ) -> Result<Option<Format>, RenderError> {
        let can_queue = |s: &State| s.loaded().is_some_and(|session| session.next.is_none());
        if !can_queue(&lock(&self.shared)) {
            return Ok(None);
        }
        let (track, format, action) = self.prepare(path, facts, meta, span, 0, true)?;
        let mut s = lock(&self.shared);
        let Some(session) = s.loaded_mut().filter(|session| session.next.is_none()) else {
            return Ok(None);
        };
        let advertised = session.stage.is_playing();
        session.next = Some(QueuedNext {
            track: Box::new(track),
            advertised,
        });
        if advertised {
            self.send(&mut s, action);
        }
        Ok(Some(format))
    }
    fn play(&mut self) {
        let mut s = lock(&self.shared);
        let settle = s.timing.control_settle;
        if let Some(session) = s.loaded_mut() {
            session.transport.command(true, Instant::now() + settle);
            session.pause_retry = None;
            session.handoff_pause_withheld = false;
            self.send(&mut s, Action::Play);
        }
    }
    fn pause(&mut self) {
        self.pause_with(false);
    }
    fn pause_for_handoff(&mut self) {
        self.pause_with(true);
    }
    fn pause_for_shutdown(&mut self) {}
    fn seek(&mut self, of: u64, ms: u64, span: u64) -> Result<(), RenderError> {
        // A poll may promote next while metadata is read. Resolve the named span
        // again under the lock before committing the verified seek.
        let (file, meta) = {
            let s = lock(&self.shared);
            let Some(session) = s.loaded() else {
                return Err(unreachable("the requested span is no longer loaded"));
            };
            if session.current.span == of {
                (session.current.file.clone(), session.current.meta.clone())
            } else if let Some((_, f, m)) = session.previous.as_ref().filter(|(n, _, _)| *n == of) {
                (f.clone(), m.clone())
            } else {
                return Err(unreachable("the requested span is no longer loaded"));
            }
        };
        self.verify_file(&file.path, file.facts)?;
        let mut s = lock(&self.shared);
        let is_previous = |s: &State| {
            s.loaded()
                .and_then(|session| session.previous.as_ref())
                .is_some_and(|(old, _, _)| *old == of)
        };
        if is_previous(&s) {
            drop(s);
            let (track, _, load) = self.prepare(&file.path, file.facts, &meta, span, ms, false)?;
            s = lock(&self.shared);
            let Some(session) = s.loaded().filter(|_| is_previous(&s)) else {
                return Err(unreachable("the requested span is no longer loaded"));
            };
            let play = session
                .transport
                .value
                .unwrap_or_else(|| session.stage.is_playing());
            s.reset();
            let mut session = LoadedSession::new(track);
            if play {
                session
                    .transport
                    .command(true, Instant::now() + s.timing.control_settle);
            }
            s.phase = TrackPhase::Loaded(Box::new(session));
            self.send(&mut s, load);
            if play {
                self.send(&mut s, Action::Play);
            }
            return Ok(());
        }
        let at = s.now();
        let next_serial = s.serial.wrapping_add(1);
        let (ended, seek_now) = {
            let Some(session) = s.loaded_mut().filter(|session| session.current.span == of) else {
                return Err(RenderError::output(
                    OutputProblemReason::Lost,
                    None,
                    "the renderer has already left this span",
                ));
            };
            let ended = session.current.end(at, End::Replaced);
            session.current.span = span;
            session.current.start = ms;
            session.current.position = ms;
            session.current.heard_ms = 0;
            session.current.began = false;
            session.current.sampled = None;
            let seek_now = match &mut session.stage {
                LoadedStage::Starting { restart_at, .. } => {
                    if let Some(restart) = restart_at {
                        *restart = ms;
                    }
                    false
                }
                LoadedStage::Active { clock, .. } => {
                    *clock = PlaybackClock::SeekPending {
                        serial: next_serial,
                        from_rel: session.last_rel,
                    };
                    true
                }
            };
            (ended, seek_now)
        };
        s.events.push(ended);
        let clear_next = s.discard_next();
        if seek_now {
            self.send(&mut s, Action::Seek { ms, clear_next });
        } else if clear_next {
            self.send(&mut s, clear_uri());
        }
        Ok(())
    }
    fn cancel_next(&mut self) -> bool {
        let mut s = lock(&self.shared);
        if s.loaded().is_some_and(|session| session.next.is_some()) {
            if s.discard_next() {
                self.send(&mut s, clear_uri());
            }
            true
        } else {
            !s.events.iter().any(|e| {
                matches!(
                    e,
                    Event::Ended {
                        end: End::Joined { .. } | End::Skipped { .. },
                        ..
                    }
                )
            })
        }
    }
    fn unload(&mut self) {
        let mut s = lock(&self.shared);
        let uris = s.loaded().map(LoadedSession::our_uris);
        s.reset();
        if let Some(uris) = uris {
            self.send_guarded(&mut s, Guarded::Stop(uris));
        }
    }
    fn close(&mut self) -> bool {
        let mut s = lock(&self.shared);
        // Preserve an unreported fault so Player::tick delivers it instead of
        // silently resetting the session on idle close.
        if matches!(s.phase, TrackPhase::Faulted { .. }) {
            return false;
        }
        // Idle close runs only when paused or unloaded: release server state
        // and stream leases without sending any transport command to the speaker.
        s.reset();
        true
    }
    fn drain(&mut self) -> Vec<Event> {
        std::mem::take(&mut lock(&self.shared).events)
    }
    fn progress(&self) -> Progress {
        lock(&self.shared).progress()
    }
    fn lost(&self) -> Option<RenderError> {
        lock(&self.shared).lost()
    }
    fn now(&self) -> u64 {
        lock(&self.shared).now()
    }
    fn set_output_volume(&mut self, volume: f32, muted: bool, asked: VolumeAsked) {
        let Ok(device) = self.device() else {
            lock(&self.shared).forget_volume();
            return;
        };
        let mut s = lock(&self.shared);
        let volume = (asked.volume && !device.fixed_volume)
            .then(|| (volume.clamp(0., 1.) * 100.).round() as u8);
        let muted = asked.muted.then_some(muted);
        if volume.is_none() && muted.is_none() {
            return;
        }
        let until = Instant::now() + s.timing.control_settle;
        if let Some(v) = volume {
            s.volume.command(v, until);
        }
        if let Some(m) = muted {
            s.muted.command(m, until);
        }
        // A poll queued before this command will reach the player afterward.
        // Update the commanded fields and keep the rest of the observation.
        for event in &mut s.events {
            if let Event::RemoteVolume {
                volume: old_volume,
                muted: old_mute,
            } = event
            {
                if let Some(value) = volume {
                    *old_volume = f32::from(value) / 100.;
                }
                if let Some(value) = muted {
                    *old_mute = value;
                }
            }
        }
        // What waits to be sent is sent with this: the latest of each.
        let waiting = s.pending_volume;
        let (v, m) = waiting.unwrap_or_default();
        s.pending_volume = Some((volume.or(v), muted.or(m)));
        if waiting.is_none() {
            let _ = self.commands.send(Command::Volume);
        }
    }
    fn set_open_cancel(&mut self, cancel: Arc<OpenCancel>) {
        self.cancel = cancel;
    }
    fn check_unchanged(&self, of: u64) -> Result<(), RenderError> {
        let s = lock(&self.shared);
        let Some(session) = s.loaded().filter(|session| session.current.span == of) else {
            return Err(unreachable("the track is no longer loaded"));
        };
        let file = session.current.file.clone();
        drop(s);
        self.verify_file(&file.path, file.facts)
    }
}
impl Drop for UpnpBackend {
    fn drop(&mut self) {
        self.unload();
    }
}

fn clear_uri() -> Action {
    Action::Uri {
        next: true,
        uri: String::new(),
        metadata: String::new(),
    }
}

struct Actor {
    id: ritornel_contract::Id,
    devices: watch::Receiver<Devices>,
    listener: SocketAddr,
    tokens: StreamTokens,
    shared: Shared,
    commands: mpsc::UnboundedReceiver<Command>,
    serial: u64,
}

#[cfg(test)]
mod tests;
