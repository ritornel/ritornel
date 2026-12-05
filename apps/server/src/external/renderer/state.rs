//! Translate device samples to span events. The playhead can seek independently of audio heard.

use super::*;
use std::sync::atomic::Ordering;

const CLOCK_SLACK_MS: u64 = 1500;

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
    /// True after a fresh load, seek or relocation until the device's clock
    /// advances; false across a gapless join so the playhead keeps gliding.
    pub(super) priming: bool,
    pub(super) heard_ms: u64,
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
        self.priming = !next;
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
            played: Played::Millis(self.heard_ms),
            at,
            end,
        }
    }

    fn elapsed_ms(&self, now: Instant) -> u64 {
        self.sampled.map_or(0, |at| {
            u64::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u64::MAX)
        })
    }

    /// A confirmed boundary can supply the final partial second that REL_TIME omitted.
    fn finish_if_reached(&mut self, duration: u64, now: Instant) -> bool {
        let end = duration.max(self.position);
        let remaining = end - self.position;
        if remaining > self.elapsed_ms(now).saturating_add(CLOCK_SLACK_MS) {
            return false;
        }
        self.heard_ms = self.heard_ms.saturating_add(remaining);
        self.position = end;
        true
    }

    /// A seconds-only clock can round down or cross its next second between polls.
    /// Credit at most the elapsed time and carry a small forward difference to the next poll.
    fn sample(
        &mut self,
        position: u64,
        now: Instant,
        audible: bool,
        playing_now: bool,
    ) -> Option<Event> {
        let elapsed = self.elapsed_ms(now);
        // Preserve the sample timestamp across brief whole-second boundary
        // jitter while actively playing so the next tick that crosses two
        // seconds credits honestly (this widens elapsed bounds by up to one poll).
        if playing_now && position == self.position && elapsed < CLOCK_SLACK_MS {
            self.sampled.get_or_insert(now);
            return None;
        }
        self.sampled = Some(now);
        let advance = position.saturating_sub(self.position);
        let available = if audible { elapsed } else { 0 };
        let jumped = self.position.saturating_sub(position) > CLOCK_SLACK_MS
            || advance > available.saturating_add(CLOCK_SLACK_MS);
        let heard = advance.min(available);
        self.heard_ms = self.heard_ms.saturating_add(heard);
        if heard > 0 || jumped {
            self.priming = false;
        }
        if jumped {
            self.position = position;
            Some(Event::RemoteSeek {
                span: self.span,
                played: Played::Millis(self.heard_ms),
                position_ms: position,
            })
        } else {
            self.position += heard;
            None
        }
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
    wake: Arc<Notify>,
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
    pub(super) last_rel: Option<u64>,
    pub(super) seek_from_rel: Option<u64>,
    /// Set on TakenOver so the next load stops the competing source first.
    pub(super) was_taken_over: bool,
    pub(super) carry: Option<(u64, Instant)>,
    pub(super) volume: Setting<u8>,
    pub(super) muted: Setting<bool>,
    pub(super) poll_failed: Option<Instant>,
    pub(super) pending_volume: Option<(Option<u8>, Option<bool>)>,
}
impl State {
    pub(super) fn new(endpoint: SocketAddr, timing: Timing, wake: Arc<Notify>) -> Self {
        Self {
            endpoint,
            timing,
            origin: Instant::now(),
            wake,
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
            last_rel: None,
            seek_from_rel: None,
            was_taken_over: false,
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
        let (span, played, waiting) = match (&self.current, &self.failed_end) {
            (Some(track), _) => (
                track.span,
                Played::Millis(track.heard_ms),
                !track.began
                    || !self.playing
                    || self.restart_at.is_some()
                    || self.settling.is_some()
                    || track.priming,
            ),
            (_, Some(Event::Ended { span, played, .. })) => (*span, *played, false),
            _ => (0, Played::default(), false),
        };
        Progress {
            span,
            played,
            waiting,
            starved: false,
            lost: self
                .lost
                .is_some()
                .then_some("external renderer unavailable"),
        }
    }
    pub(super) fn emit(&mut self, event: Event) {
        self.events.push(event);
        self.wake.notify_one();
    }
    pub(super) fn discard_next(&mut self) -> bool {
        let deferred = self.deferred_next.take().is_some();
        let Some(next) = self.next.take() else {
            return false;
        };
        let ended = next.end(self.now(), End::Replaced);
        self.emit(ended);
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
        self.last_rel = None;
        self.seek_from_rel = None;
        self.carry = None;
        self.poll_failed = None;
        self.epoch = self.epoch.wrapping_add(1);
    }
    pub(super) fn fail(&mut self, error: RenderError) {
        let taken_over = error
            .fault
            .as_ref()
            .is_some_and(|f| f.reason == OutputProblemReason::TakenOver);
        let ended = self
            .current
            .take()
            .map(|track| track.end(self.now(), End::Replaced));
        self.reset();
        if taken_over {
            self.was_taken_over = true;
        }
        self.failed_end = ended;
        self.lost = Some(error);
        self.wake.notify_one();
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
    pub(super) fn poll_interval(&self) -> Duration {
        if self.current.is_some()
            && (self.playing || self.loading.is_some() || self.transport.value == Some(true))
        {
            self.timing.poll
        } else {
            self.timing.poll.saturating_mul(5)
        }
    }
    pub(super) fn forget_volume(&mut self) {
        self.volume = Setting::default();
        self.muted = Setting::default();
        self.pending_volume = None;
    }
    pub(super) fn observe_volume(&mut self, info: &upnp::Info, now: Instant) {
        let volume = self.volume.observe(info.volume, now);
        let mute = self.muted.observe(info.muted, now);
        if (volume || mute)
            && let Some(v) = self.volume.value
        {
            // A device may have no mute to report.
            let muted = self.muted.value.unwrap_or(false);
            self.emit(Event::RemoteVolume {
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
            let new = self.current.as_mut()?;
            let early = old
                .meta
                .duration_ms
                .is_some_and(|duration| !self.playing || !old.finish_if_reached(duration, now));
            let end = if early {
                End::Skipped { next: new.span }
            } else {
                End::Joined { next: new.span }
            };
            let ended = old.end(at, end);
            let new_span = new.span;
            new.began = true;
            new.sampled = Some(now);
            self.previous = Some((old.span, old.file, old.meta));
            self.emit(ended);
            self.emit(Event::Began { span: new_span, at });
            self.carry = Some((prior, now + self.timing.carry_settle));
            self.settling = None;
            self.seek_sent = false;
        }

        let was_playing = self.playing;
        let track = self.current.as_mut()?;
        if owned && playing && self.carry.is_none() && track.meta.duration_ms.is_none() {
            track.meta.duration_ms = info.duration_ms.filter(|ms| *ms > 0);
        }
        let starting = !track.began && playing;
        let started = starting.then_some(track.span);
        if starting {
            track.began = true;
            track.sampled.get_or_insert(now);
        }
        if let Some(span) = started {
            self.emit(Event::Began { span, at });
        }
        if playing || paused {
            self.loading = None;
            self.playing = playing;
            if self.transport.observe(Some(playing), now) {
                self.emit(if playing {
                    Event::RemoteResumed
                } else {
                    Event::RemotePaused
                });
            }
        }
        let seek = self
            .restart_at
            .take()
            .or_else(|| (starting && !self.seek_sent).then_some(self.current.as_ref()?.start));
        if let Some(ms) = seek.filter(|ms| *ms >= 1000) {
            self.seek_sent = true;
            self.settling = Some(now + self.timing.seek_settle);
            self.seek_from_rel = info.position_ms;
            return Some(ms);
        }
        self.observe_volume(info, now);
        let track = self.current.as_mut()?;
        if self.settling.is_some_and(|until| now < until) {
            let arrived = playing
                && info.position_ms.is_some_and(|p| {
                    // Reject a clock still frozen at the exact pre-seek sample.
                    let frozen = self.seek_from_rel == Some(p)
                        && p.abs_diff(track.position) > CLOCK_SLACK_MS;
                    let elapsed = track.elapsed_ms(now);
                    !frozen
                        && track.position.saturating_sub(p) <= CLOCK_SLACK_MS
                        && p.saturating_sub(track.position)
                            <= elapsed.saturating_add(CLOCK_SLACK_MS)
                });
            if !arrived {
                return None;
            }
        }
        self.settling = None;
        self.seek_from_rel = None;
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
                let sampled = if !track.finish_if_reached(end, now) {
                    track.sample(end, now, true, false)
                } else {
                    None
                };
                let drained = track.end(at, End::Drained);
                if let Some(event) = sampled {
                    self.emit(event);
                }
                self.emit(drained);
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
            self.last_rel = Some(p);
            let before = track.heard_ms;
            let event = track.sample(p, now, was_playing || playing, playing);
            let advanced = track.heard_ms > before;
            if let Some(event) = event {
                self.emit(event);
            } else if advanced {
                self.wake.notify_one();
            }
        }
        None
    }
}
