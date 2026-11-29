//! A synchronous Renderer handle. Only its actor waits for HTTP or the polling clock.

use super::{
    discovery::Device,
    stream::{Lease, StreamFile, StreamTokens, hub_lan_ip_for},
    upnp::{self, Upnp},
};
use ritornel_contract::{OutputMode, OutputProblemReason};
use ritornel_engine::playback::{
    End, Event, FileFacts, Format, Progress, RenderError, Renderer, TrackMeta,
};
use std::{
    fmt,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::AtomicU64},
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::mpsc,
    time::{Instant, MissedTickBehavior},
};

mod state;
use state::{State, Track};

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub poll: Duration,
    pub startup: Duration,
    pub seek_settle: Duration,
}
impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(1),
            startup: Duration::from_secs(5),
            seek_settle: Duration::from_millis(1500),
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
    Stop,
    Seek {
        ms: u64,
        clear_next: bool,
    },
    Volume {
        volume: Option<u8>,
        muted: bool,
    },
}
impl Action {
    async fn send(&self, upnp: &Upnp) -> Result<(), upnp::Error> {
        match self {
            Self::Uri {
                next,
                uri,
                metadata,
            } => upnp.set_uri(*next, uri, metadata).await,
            Self::Play => upnp.play().await,
            Self::Pause => upnp.pause().await,
            Self::Stop => upnp.stop().await,
            Self::Seek { ms, clear_next } => {
                if *clear_next {
                    upnp.set_uri(true, "", "").await?;
                }
                upnp.seek(*ms).await
            }
            Self::Volume { volume, muted } => {
                if let Some(v) = volume {
                    upnp.set_volume(*v).await?;
                }
                upnp.set_mute(*muted).await
            }
        }
    }
}

struct Command {
    epoch: u64,
    serial: u64,
    action: Action,
}
type Shared = Arc<Mutex<State>>;
fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct UpnpRenderer {
    name: String,
    fixed_volume: bool,
    endpoint: SocketAddr,
    device_ip: std::net::IpAddr,
    tokens: StreamTokens,
    shared: Shared,
    commands: mpsc::UnboundedSender<Command>,
}
impl fmt::Debug for UpnpRenderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpnpRenderer")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}
impl UpnpRenderer {
    /// The bound listener supplies its actual port. Routing selects the address
    /// reachable on the device's interface even on a multihomed hub.
    pub fn new(
        runtime: &Handle,
        device: &Device,
        listener: SocketAddr,
        tokens: StreamTokens,
        timing: Timing,
    ) -> Result<Self, RenderError> {
        let (renderer, actor) = Self::prepare_actor(device, listener, tokens, timing)?;
        runtime.spawn(actor.run(timing.poll));
        Ok(renderer)
    }

    fn prepare_actor(
        device: &Device,
        listener: SocketAddr,
        tokens: StreamTokens,
        timing: Timing,
    ) -> Result<(Self, Actor), RenderError> {
        let ip = device.description.renderer_ip;
        if listener.ip().is_loopback() && !ip.is_loopback() {
            return Err(unreachable(
                "the hub listens on loopback; enable a private-network listener for this player",
            ));
        }
        if listener.is_ipv4() != ip.is_ipv4() {
            return Err(unreachable(format!(
                "the hub listener and renderer {ip} need a common address family"
            )));
        }
        let hub = hub_lan_ip_for(ip)
            .map_err(|_| unreachable(format!("no LAN route from the hub to {ip}")))?;
        if timing.poll.is_zero() {
            return Err(unreachable("the renderer poll interval must be positive"));
        }
        let endpoint = SocketAddr::new(hub, listener.port());
        let shared = Arc::new(Mutex::new(State::new(endpoint, timing)));
        let (commands, rx) = mpsc::unbounded_channel();
        let actor = Actor {
            upnp: Upnp::new(device.description.clone()),
            shared: shared.clone(),
            commands: rx,
            serial: 0,
        };
        Ok((
            Self {
                name: device.description.friendly_name.clone(),
                fixed_volume: device.fixed_volume,
                endpoint,
                device_ip: ip,
                tokens,
                shared,
                commands,
            },
            actor,
        ))
    }

    fn send(&self, s: &mut State, action: Action) {
        s.serial = s.serial.wrapping_add(1);
        if self
            .commands
            .send(Command {
                epoch: s.epoch,
                serial: s.serial,
                action,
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
        verify(path, facts)?;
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
            allowed_audio_ip: self.device_ip,
            art_id: meta.art_id,
            audio_hits: Arc::new(AtomicU64::new(0)),
        });
        let lease = self
            .tokens
            .reserve()
            .map_err(|e| unreachable(e.to_string()))?;
        let uri = lease.url(self.endpoint, &format!("track.{ext}"));
        let cover = meta.art_id.map(|_| lease.url(self.endpoint, "cover.jpg"));
        let metadata = upnp::didl(meta, &uri, cover.as_deref());
        let format = Format {
            codec: ext.to_owned(),
            sample_rate_hz: meta.sample_rate_hz.unwrap_or_default(),
            channels: meta.channels.unwrap_or(2),
            bits: meta.bit_depth,
            duration_ms: meta.duration_ms,
        };
        Ok((
            Track {
                lease,
                file,
                uri: uri.clone(),
                span,
                start,
                position: start,
                meta: meta.clone(),
                began: false,
            },
            format,
            Action::Uri {
                next,
                uri,
                metadata,
            },
        ))
    }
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

impl Renderer for UpnpRenderer {
    fn rate(&self) -> u32 {
        1000
    }
    fn name(&self) -> String {
        self.name.clone()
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
        let (track, format, action) = self.prepare(path, facts, meta, span, start_ms, false)?;
        let mut s = lock(&self.shared);
        s.reset();
        s.current = Some(track);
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
        let mut s = lock(&self.shared);
        if s.current.is_none() || s.next.is_some() || s.lost.is_some() {
            return Ok(None);
        }
        let (track, format, action) = self.prepare(path, facts, meta, span, 0, true)?;
        s.next = Some(track);
        self.send(&mut s, action);
        Ok(Some(format))
    }
    fn play(&mut self) {
        let mut s = lock(&self.shared);
        if s.current.is_some() {
            s.expect_playing = Some(true);
            self.send(&mut s, Action::Play);
        }
    }
    fn pause(&mut self) {
        let mut s = lock(&self.shared);
        if s.current.is_some() {
            s.expect_playing = Some(false);
            s.loading = None;
            self.send(&mut s, Action::Pause);
        }
    }
    fn seek(&mut self, of: u64, ms: u64, span: u64) -> Result<(), RenderError> {
        let mut s = lock(&self.shared);
        if let Some((_, file, meta)) = s.previous.as_ref().filter(|(old, _, _)| *old == of) {
            // The device joined between the player's last drain and its seek.
            // Reopen the requested file with a fresh capability.
            let (track, _, load) = self.prepare(&file.path, file.facts, meta, span, ms, false)?;
            let play = s.expect_playing.unwrap_or(s.playing);
            s.reset();
            s.current = Some(track);
            self.send(&mut s, load);
            if play {
                s.expect_playing = Some(true);
                self.send(&mut s, Action::Play);
            }
            return Ok(());
        }
        let seek_in_flight = s.seek_sent;
        let at = s.now();
        let track = s.current.as_mut().filter(|t| t.span == of).ok_or_else(|| {
            RenderError::output(
                OutputProblemReason::Lost,
                None,
                "the renderer has already left this span",
            )
        })?;
        verify(&track.file.path, track.file.facts)?;
        let ended = track.end(at, End::Replaced);
        track.span = span;
        track.start = ms;
        track.position = ms;
        let seek_now = track.began || seek_in_flight;
        track.began = false;
        s.events.push(ended);
        let clear_next = s.next.take().is_some();
        s.carry = None;
        if seek_now {
            s.seek_sent = true;
            self.send(&mut s, Action::Seek { ms, clear_next });
        } else if clear_next {
            self.send(&mut s, clear_uri());
        }
        Ok(())
    }
    fn cancel_next(&mut self) -> bool {
        let mut s = lock(&self.shared);
        if s.next.take().is_some() {
            self.send(&mut s, clear_uri());
            true
        } else {
            !s.events.iter().any(|e| {
                matches!(
                    e,
                    Event::Ended {
                        end: End::Joined { .. },
                        ..
                    }
                )
            })
        }
    }
    fn unload(&mut self) {
        let mut s = lock(&self.shared);
        let stop = s.current.is_some();
        s.reset();
        if stop {
            self.send(&mut s, Action::Stop);
        }
    }
    fn close(&mut self) -> bool {
        self.unload();
        true
    }
    fn drain(&mut self) -> Vec<Event> {
        std::mem::take(&mut lock(&self.shared).events)
    }
    fn progress(&self) -> Progress {
        lock(&self.shared).progress()
    }
    fn lost(&self) -> Option<RenderError> {
        lock(&self.shared).lost.clone()
    }
    fn now(&self) -> u64 {
        lock(&self.shared).now()
    }
    fn set_output_volume(&mut self, volume: f32, muted: bool) {
        let mut s = lock(&self.shared);
        let volume = (!self.fixed_volume).then(|| (volume.clamp(0., 1.) * 100.).round() as u8);
        if let Some(v) = volume {
            s.volume.command(v);
        }
        s.muted.command(muted);
        self.send(&mut s, Action::Volume { volume, muted });
    }
    fn check_unchanged(&self, of: u64) -> Result<(), RenderError> {
        let s = lock(&self.shared);
        let Some(t) = s.current.as_ref().filter(|t| t.span == of) else {
            return Err(unreachable("the track is no longer loaded"));
        };
        verify(&t.file.path, t.file.facts)
    }
}
impl Drop for UpnpRenderer {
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
    upnp: Upnp,
    shared: Shared,
    commands: mpsc::UnboundedReceiver<Command>,
    serial: u64,
}

impl Actor {
    async fn run(mut self, interval: Duration) {
        let mut poll = tokio::time::interval(interval);
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                command = self.commands.recv() => match command {
                    Some(command) => self.control(command).await,
                    None => break,
                },
                _ = poll.tick() => self.poll(Instant::now).await,
            }
        }
    }
    async fn control(&mut self, command: Command) {
        self.serial = command.serial;
        let independent = matches!(command.action, Action::Stop | Action::Volume { .. });
        {
            let mut s = lock(&self.shared);
            if !independent && s.epoch != command.epoch {
                return;
            }
            if let Action::Uri { next, uri, .. } = &command.action
                && !uri.is_empty()
            {
                let track = if *next { &s.next } else { &s.current };
                let Some(track) = track.as_ref().filter(|t| &t.uri == uri) else {
                    return;
                };
                if let Err(e) = track.lease.publish(track.file.clone()) {
                    s.fail(unreachable(e.to_string()));
                    return;
                }
            }
        }
        let result = command.action.send(&self.upnp).await;
        let mut s = lock(&self.shared);
        if s.epoch != command.epoch || matches!(command.action, Action::Stop) {
            return;
        }
        match result {
            Err(upnp::Error::Fault) if matches!(&command.action,Action::Uri{next:true,uri,..} if !uri.is_empty()) => {
                if let Action::Uri { uri, .. } = &command.action
                    && s.next.as_ref().is_some_and(|t| t.uri == *uri)
                {
                    s.next = None;
                }
            }
            Err(error) => s.fail(control_error(error)),
            Ok(())
                if matches!(command.action, Action::Play)
                    && s.current.as_ref().is_some_and(|t| !t.began)
                    && s.expect_playing == Some(true) =>
            {
                s.loading = Some(Instant::now());
            }
            Ok(()) if matches!(command.action, Action::Seek { .. }) => {
                s.settling = Some(Instant::now() + s.timing.seek_settle)
            }
            _ => {}
        }
    }
    async fn poll(&self, now: impl Fn() -> Instant) {
        {
            let s = lock(&self.shared);
            if s.current.is_none() || s.serial != self.serial {
                return;
            }
        }
        let observed = self.upnp.info().await;
        let seek = {
            let mut s = lock(&self.shared);
            if s.serial != self.serial {
                return;
            }
            match observed {
                Ok(info) => s.observe(&info, now()),
                Err(e) => {
                    if !s.startup_failed(now()) && s.loading.is_none() {
                        s.fail(control_error(e));
                    }
                    None
                }
            }
        };
        if let Some(ms) = seek {
            let result = self.upnp.seek(ms).await;
            let mut s = lock(&self.shared);
            if s.serial == self.serial {
                match result {
                    Ok(()) => s.settling = Some(now() + s.timing.seek_settle),
                    Err(e) => s.fail(control_error(e)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
