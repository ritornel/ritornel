//! Translate device samples to span events. The playhead can seek independently of audio heard.

use super::*;
use std::sync::atomic::Ordering;

pub(super) struct Track {
    pub(super) lease: Lease,
    pub(super) endpoint: SocketAddr,
    pub(super) file: Arc<StreamFile>,
    pub(super) uri: String,
    pub(super) span: u64,
    pub(super) start: u64,
    pub(super) position: u64,
    pub(super) meta: TrackMeta,
    pub(super) began: bool,
    pub(super) frames: u64,
    pub(super) sampled: Option<Instant>,
}

impl Track {
    /// A capability stays pinned to its original peer for its entire lifetime.
    fn reissue(
        &mut self,
        tokens: &StreamTokens,
        endpoint: SocketAddr,
        ip: std::net::IpAddr,
        next: bool,
    ) -> Result<Action, RenderError> {
        let lease = tokens
            .reserve()
            .map_err(|error| unreachable(error.to_string()))?;
        let name = self.uri.rsplit('/').next().unwrap_or("track.audio");
        self.uri = lease.url(endpoint, name);
        self.endpoint = endpoint;
        self.lease = lease;
        let file = Arc::make_mut(&mut self.file);
        file.allowed_audio_ip = ip;
        file.audio_hits = Default::default();
        Ok(self.set_uri(next))
    }
    pub(super) fn set_uri(&self, next: bool) -> Action {
        let cover = self
            .meta
            .art_id
            .map(|_| self.lease.url(self.endpoint, "cover.jpg"));
        Action::Uri {
            next,
            uri: self.uri.clone(),
            metadata: upnp::didl(&self.meta, &self.uri, cover.as_deref()),
        }
    }
    pub(super) fn end(&self, at: u64, end: End) -> Event {
        Event::Ended {
            span: self.span,
            frames: self.frames,
            at,
            end,
        }
    }

    /// Device time is quantized to seconds. A jump outside the elapsed interval
    /// closes the heard range and starts a new one at the reported playhead.
    fn sample(&mut self, position: u64, now: Instant, was_playing: bool) -> Option<Event> {
        let elapsed = self.sampled.replace(now).map_or(0, |at| {
            u64::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u64::MAX)
        });
        let prior = std::mem::replace(&mut self.position, position);
        let advance = position.saturating_sub(prior);
        let jump = position < prior
            || advance > elapsed.saturating_add(2000)
            || (!was_playing && advance > 0);
        let heard = if !was_playing {
            0
        } else if jump {
            advance.min(elapsed)
        } else {
            advance
        };
        self.frames = self.frames.saturating_add(heard);
        jump.then_some(Event::RemoteSeek {
            span: self.span,
            frames: self.frames,
            position_ms: position,
        })
    }
}

#[derive(Default)]
pub(super) struct Setting<T> {
    pub(super) value: Option<T>,
    until: Option<Instant>,
}
impl<T: Copy + Eq> Setting<T> {
    pub(super) fn command(&mut self, value: T, until: Instant) {
        self.value = Some(value);
        self.until = Some(until);
    }
    fn observe(&mut self, value: Option<T>, now: Instant) -> bool {
        let Some(value) = value else { return false };
        if self.value == Some(value) {
            self.until = None;
            return false;
        }
        if self.until.is_some_and(|end| now < end) {
            return false;
        }
        self.until = None;
        self.value = Some(value);
        true
    }
}

pub(super) struct State {
    pub(super) timing: Timing,
    pub(super) endpoint: SocketAddr,
    origin: Instant,
    pub(super) current: Option<Track>,
    pub(super) next: Option<Track>,
    pub(super) deferred_next: Option<Action>,
    pub(super) previous: Option<(u64, Arc<StreamFile>, TrackMeta)>,
    pub(super) lost: Option<RenderError>,
    /// Delivered on unload, after Player has marked the listen as output_lost.
    failed_end: Option<Event>,
    pub(super) events: Vec<Event>,
    pub(super) epoch: u64,
    pub(super) serial: u64,
    pub(super) loading: Option<Instant>,
    pub(super) activated: bool,
    pub(super) transport: Setting<bool>,
    pub(super) playing: bool,
    pub(super) seek_sent: bool,
    pub(super) restart_at: Option<u64>,
    pub(super) settling: Option<Instant>,
    pub(super) carry: Option<(u64, Instant)>,
    pub(super) volume: Setting<u8>,
    pub(super) muted: Setting<bool>,
    pub(super) poll_failed: Option<Instant>,
    pub(super) pending_volume: Option<(Option<u8>, bool)>,
}
impl State {
    pub(super) fn new(endpoint: SocketAddr, timing: Timing) -> Self {
        Self {
            endpoint,
            timing,
            origin: Instant::now(),
            current: None,
            next: None,
            deferred_next: None,
            previous: None,
            lost: None,
            failed_end: None,
            events: Vec::new(),
            epoch: 0,
            serial: 0,
            loading: None,
            activated: false,
            transport: Setting::default(),
            playing: false,
            seek_sent: false,
            restart_at: None,
            settling: None,
            carry: None,
            volume: Setting::default(),
            muted: Setting::default(),
            poll_failed: None,
            pending_volume: None,
        }
    }
    pub(super) fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
    pub(super) fn progress(&self) -> Progress {
        let (span, frames) = match (&self.current, &self.failed_end) {
            (Some(track), _) => (track.span, track.frames),
            (_, Some(Event::Ended { span, frames, .. })) => (*span, *frames),
            _ => (0, 0),
        };
        Progress {
            span,
            frames,
            lost: self
                .lost
                .is_some()
                .then_some("external renderer unavailable"),
        }
    }
    pub(super) fn discard_next(&mut self) -> bool {
        let deferred = self.deferred_next.take().is_some();
        let Some(next) = self.next.take() else {
            return false;
        };
        self.events.push(next.end(self.now(), End::Replaced));
        !deferred
    }
    pub(super) fn reset(&mut self) {
        self.events.extend(self.failed_end.take());
        self.discard_next();
        if let Some(t) = self.current.take() {
            self.events.push(t.end(self.now(), End::Replaced));
        }
        self.previous = None;
        self.lost = None;
        self.loading = None;
        self.activated = false;
        self.transport = Setting::default();
        self.playing = false;
        self.seek_sent = false;
        self.restart_at = None;
        self.settling = None;
        self.carry = None;
        self.poll_failed = None;
        self.epoch = self.epoch.wrapping_add(1);
    }
    pub(super) fn fail(&mut self, error: RenderError) {
        let ended = self
            .current
            .take()
            .map(|track| track.end(self.now(), End::Replaced));
        self.reset();
        self.failed_end = ended;
        self.lost = Some(error);
    }
    pub(super) fn startup_failed(&mut self, now: Instant) -> bool {
        let Some(at) = self.loading else { return false };
        let fetching = self
            .current
            .as_ref()
            .is_some_and(|t| t.file.audio_hits.load(Ordering::Relaxed) > 0);
        let limit = if fetching {
            self.timing.buffering
        } else {
            self.timing.startup
        };
        if now.saturating_duration_since(at) < limit {
            return false;
        }
        let error = if fetching {
            RenderError::output(
                OutputProblemReason::Lost,
                None,
                "the renderer fetched audio but did not start playback",
            )
        } else {
            unreachable(format!(
                "the renderer did not fetch audio from http://{}; check the hub listener, firewall and LAN route",
                self.endpoint
            ))
        };
        self.fail(error);
        true
    }
    /// The same device reported our URI at its new address. Reissue both grants
    /// and resume the current span at its last playhead without counting the gap.
    pub(super) fn relocate(
        &mut self,
        tokens: &StreamTokens,
        endpoint: SocketAddr,
        ip: std::net::IpAddr,
    ) -> Result<Vec<Action>, RenderError> {
        let Some(track) = self.current.as_mut() else {
            return Ok(Vec::new());
        };
        let play = self.transport.value.unwrap_or(self.playing);
        let load = track.reissue(tokens, endpoint, ip, false)?;
        self.restart_at = Some(track.position);
        track.sampled = None;
        self.deferred_next = self
            .next
            .as_mut()
            .map(|t| t.reissue(tokens, endpoint, ip, true))
            .transpose()?;
        self.endpoint = endpoint;
        self.playing = false;
        self.activated = false;
        self.loading = None;
        self.carry = None;
        self.settling = None;
        self.seek_sent = false;
        let mut actions = vec![load];
        if play {
            actions.push(Action::Play);
        }
        Ok(actions)
    }
    pub(super) fn observe_volume(&mut self, info: &upnp::Info, now: Instant) {
        let volume = self.volume.observe(info.volume, now);
        let mute = self.muted.observe(info.muted, now);
        if (volume || mute)
            && let (Some(v), Some(muted)) = (self.volume.value, self.muted.value)
        {
            self.events.push(Event::RemoteVolume {
                volume: f32::from(v) / 100.,
                muted,
            });
        }
    }

    pub(super) fn observe(&mut self, info: &upnp::Info, now: Instant) -> Option<u64> {
        let at = self.now();
        let current = self.current.as_ref()?;
        let playing = info.state == "PLAYING";
        let paused = info.state == "PAUSED_PLAYBACK";
        let owned = current.uri == info.uri;
        if self.restart_at.is_some() && !(self.activated && owned && playing) {
            self.startup_failed(now);
            return None;
        }
        if !current.began && !self.seek_sent && !(self.activated && owned && (playing || paused)) {
            self.startup_failed(now);
            return None;
        }
        let source = info.external_source();
        let joining = self.next.as_ref().is_some_and(|t| t.uri == info.uri);
        if source.is_some() || (!joining && !owned) {
            self.fail(RenderError::output(
                OutputProblemReason::TakenOver,
                source.or_else(|| upnp::source_label(&info.track_source).map(str::to_owned)),
                "playback changed at the renderer",
            ));
            return None;
        }
        if joining {
            let next = self.next.take()?;
            let mut old = self.current.replace(next)?;
            let prior = old.position;
            if let Some(duration) = old.meta.duration_ms.filter(|d| d.abs_diff(prior) <= 2000)
                && let Some(event) = old.sample(duration, now, self.playing)
            {
                self.events.push(event);
            }
            let new = self.current.as_mut()?;
            self.events
                .push(old.end(at, End::Joined { next: new.span }));
            self.previous = Some((old.span, old.file, old.meta));
            self.events.push(Event::Began { span: new.span, at });
            new.began = true;
            new.sampled = Some(now);
            self.carry = Some((prior, now + self.timing.carry_settle));
            self.settling = None;
            self.seek_sent = false;
        }

        let was_playing = self.playing;
        let track = self.current.as_mut()?;
        let starting = !track.began && playing;
        if starting {
            self.events.push(Event::Began {
                span: track.span,
                at,
            });
            track.began = true;
            track.sampled = Some(now);
        }
        if playing || paused {
            self.loading = None;
            self.playing = playing;
            if self.transport.observe(Some(playing), now) {
                self.events.push(if playing {
                    Event::RemoteResumed
                } else {
                    Event::RemotePaused
                });
            }
        }
        let seek = self
            .restart_at
            .take()
            .or_else(|| (starting && !self.seek_sent).then_some(track.start));
        if let Some(ms) = seek.filter(|ms| *ms >= 1000) {
            self.seek_sent = true;
            self.settling = Some(now + self.timing.seek_settle);
            return Some(ms);
        }
        self.observe_volume(info, now);
        let track = self.current.as_mut()?;
        if self.settling.is_some_and(|until| now < until) {
            return None;
        }
        self.settling = None;
        if matches!(info.state.as_str(), "STOPPED" | "NO_MEDIA_PRESENT") {
            let duration = info
                .duration_ms
                .filter(|d| *d > 0)
                .or(track.meta.duration_ms);
            let end = duration.filter(|d| {
                [info.position_ms, Some(track.position)]
                    .into_iter()
                    .flatten()
                    .any(|p| d.abs_diff(p) <= 2000)
            });
            if info.state == "STOPPED"
                && self.playing
                && let Some(end) = end
            {
                if let Some(event) = track.sample(end, now, true) {
                    self.events.push(event);
                }
                self.events.push(track.end(at, End::Drained));
                self.current = None;
                self.discard_next();
            } else {
                self.fail(RenderError::output(
                    OutputProblemReason::TakenOver,
                    None,
                    "playback stopped at the renderer",
                ));
            }
            return None;
        }
        if let Some(p) = info.position_ms
            && track.began
        {
            if let Some((prior, until)) = self.carry
                && now < until
                && p >= prior
                && p > 2000
            {
                self.carry = Some((p, until));
                return None;
            }
            self.carry = None;
            if let Some(event) = track.sample(p, now, was_playing || starting || joining) {
                self.events.push(event);
            }
        }
        None
    }
}
