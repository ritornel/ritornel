//! Translate device samples to span events. The playhead can seek independently of audio heard.

use super::*;
use std::sync::atomic::Ordering;

const CLOCK_SLACK_MS: u64 = 1500;
pub(super) const MAX_PAUSE_RETRIES: u8 = 3;

/// Unmet startup pause waiting for the renderer to enter `PLAYING` before retrying `Pause`.
#[derive(Clone, Copy)]
pub(super) struct PendingPause {
    pub(super) remaining: u8,
    pub(super) until: Instant,
}

/// Follow-up SOAP action requested by [`State::observe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ObserveAction {
    InitialSeek(u64),
    RetryPause,
}

/// Progress of an idle-close check before releasing a loaded UPnP session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum CloseState {
    #[default]
    Idle,
    Checking,
    Ready,
}

/// Classification of a fresh UPnP sample shared by [`State::observe`] and
/// guarded `Stop`/`Pause` commands so both follow one ownership decision.
pub(super) enum SampleVerdict {
    /// Renderer holds our media and `observe` processes it normally.
    Ours,
    /// Unconfirmed startup tolerating a non-ready sample. Guarded commands
    /// still go out only while `our_uri` is true.
    Starting { our_uri: bool },
    /// Unconfirmed startup past its deadline (`Unreachable` or `Lost`).
    StartupFailed(RenderError),
    /// Natural end-of-track (`STOPPED` within 2 s of duration while playing).
    Drained(u64),
    /// Renderer is no longer ours (`TakenOver`).
    TakenOver(RenderError),
}

impl SampleVerdict {
    pub(super) fn allows_command(&self) -> bool {
        matches!(self, Self::Ours | Self::Starting { our_uri: true })
    }
}

/// Session ownership state classified against a fresh UPnP sample.
#[derive(Clone)]
pub(super) struct Ownership {
    current_uri: String,
    next_uri: Option<String>,
    endpoint: SocketAddr,
    relocated_from: Option<String>,
    stage: LoadedStage,
    fetching: bool,
    position_ms: u64,
    duration_ms: Option<u64>,
}

impl Ownership {
    fn owned(&self, info: &upnp::Info) -> bool {
        info.uri == self.current_uri
    }

    fn joining(&self, info: &upnp::Info) -> bool {
        self.next_uri.as_deref() == Some(info.uri.as_str())
    }

    fn is_foreign(&self, info: &upnp::Info) -> bool {
        info.external_source().is_some() || (!self.joining(info) && !self.owned(info))
    }

    fn startup_error(&self, timing: Timing, now: Instant) -> Option<RenderError> {
        let at = self.stage.startup_deadline()?;
        let limit = if self.fetching {
            timing.buffering
        } else {
            timing.startup
        };
        if now.saturating_duration_since(at) < limit {
            return None;
        }
        Some(if self.fetching {
            RenderError::output(
                OutputProblemReason::Lost,
                None,
                "the renderer fetched audio but did not start playback",
            )
        } else {
            unreachable(format!(
                "the renderer did not fetch audio from http://{}; \
                 check the hub listener, firewall and LAN route",
                self.endpoint
            ))
        })
    }

    /// While startup has no running deadline (paused or URI-only reload) and
    /// our URI has not been confirmed yet, tolerate stale STOPPED/NO_MEDIA_PRESENT/
    /// TRANSITIONING samples and stale URIs from prior stream grants while still
    /// recognizing another source actively playing or paused.
    fn confirmed_startup_takeover(&self, info: &upnp::Info) -> bool {
        if !matches!(info.state.as_str(), "PLAYING" | "PAUSED_PLAYBACK") {
            return false;
        }
        let stale_own_uri = !self.owned(info)
            && (info
                .uri
                .starts_with(&format!("http://{}/v1/stream/", self.endpoint))
                || self.relocated_from.as_deref() == Some(info.uri.as_str()));
        info.external_source().is_some()
            || (self.is_foreign(info) && !info.uri.is_empty() && !stale_own_uri)
    }

    fn eof_end(&self, info: &upnp::Info) -> Option<u64> {
        if info.state != "STOPPED" || !self.stage.is_playing() || !self.owned(info) {
            return None;
        }
        let duration = info.duration_ms.filter(|d| *d > 0).or(self.duration_ms)?;
        [info.position_ms, Some(self.position_ms)]
            .into_iter()
            .flatten()
            .any(|p| duration.abs_diff(p) <= 2000)
            .then_some(duration)
    }

    pub(super) fn classify(
        &self,
        info: &upnp::Info,
        timing: Timing,
        now: Instant,
    ) -> SampleVerdict {
        let playing = info.state == "PLAYING";
        let paused = info.state == "PAUSED_PLAYBACK";
        let owned = self.owned(info);
        if let LoadedStage::Starting {
            activated,
            deadline,
            restart_at,
            confirmed,
            ..
        } = self.stage
            // `confirmed` counts only while no startup deadline is running.
            && !(confirmed && deadline.is_none())
        {
            let ready = activated && owned && (playing || (restart_at.is_none() && paused));
            if !ready && !(deadline.is_none() && self.confirmed_startup_takeover(info)) {
                return match self.startup_error(timing, now) {
                    Some(error) => SampleVerdict::StartupFailed(error),
                    None => SampleVerdict::Starting {
                        our_uri: !self.is_foreign(info),
                    },
                };
            }
        }
        if self.is_foreign(info) {
            return SampleVerdict::TakenOver(RenderError::output(
                OutputProblemReason::TakenOver,
                info.external_source()
                    .or_else(|| upnp::source_label(&info.track_source).map(str::to_owned)),
                "playback changed at the renderer",
            ));
        }
        if matches!(info.state.as_str(), "STOPPED" | "NO_MEDIA_PRESENT") {
            return match self.eof_end(info) {
                Some(end) => SampleVerdict::Drained(end),
                None => SampleVerdict::TakenOver(RenderError::output(
                    OutputProblemReason::TakenOver,
                    None,
                    "playback stopped at the renderer",
                )),
            };
        }
        SampleVerdict::Ours
    }
}

pub(super) struct Track {
    pub(super) lease: Lease,
    pub(super) endpoint: SocketAddr,
    pub(super) file: Arc<StreamFile>,
    pub(super) uri: String,
    pub(super) span: u64,
    pub(super) start: u64,
    pub(super) position: u64,
    pub(super) meta: TrackMeta,
    pub(super) heard_ms: u64,
    pub(super) began: bool,
    pub(super) sampled: Option<Instant>,
}

impl Track {
    /// A capability stays pinned to its original peer for its entire lifetime.
    fn reissue(
        &mut self,
        tokens: &StreamTokens,
        endpoint: SocketAddr,
        ip: std::net::IpAddr,
    ) -> Result<(), RenderError> {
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
        Ok(())
    }
    pub(super) fn set_uri(&self, next: bool) -> DirectAction {
        let cover = self
            .meta
            .art_id
            .map(|_| self.lease.url(self.endpoint, "cover.jpg"));
        DirectAction::Uri {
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
    /// Returns any `RemoteSeek` event and whether the device clock moved past priming.
    fn sample(
        &mut self,
        position: u64,
        now: Instant,
        audible: bool,
        playing_now: bool,
    ) -> (Option<Event>, bool) {
        let elapsed = self.elapsed_ms(now);
        // Preserve the sample timestamp across brief whole-second boundary
        // jitter while actively playing so the next tick that crosses two
        // seconds credits honestly (this widens elapsed bounds by up to one poll).
        if playing_now && position == self.position && elapsed < CLOCK_SLACK_MS {
            self.sampled.get_or_insert(now);
            return (None, false);
        }
        self.sampled = Some(now);
        let advance = position.saturating_sub(self.position);
        let available = if audible { elapsed } else { 0 };
        let jumped = self.position.saturating_sub(position) > CLOCK_SLACK_MS
            || advance > available.saturating_add(CLOCK_SLACK_MS);
        let heard = advance.min(available);
        self.heard_ms = self.heard_ms.saturating_add(heard);
        let moved = heard > 0 || jumped;
        if jumped {
            self.position = position;
            let event = Event::RemoteSeek {
                span: self.span,
                played: Played::Millis(self.heard_ms),
                position_ms: position,
            };
            (Some(event), moved)
        } else {
            self.position += heard;
            (None, moved)
        }
    }
}

/// Gapless next track queued on the renderer. Owns its stream `Lease`;
/// dropping or replacing it revokes the stream grant.
pub(super) struct QueuedNext {
    pub(super) track: Box<Track>,
    pub(super) advertised: bool,
}

/// Mutually exclusive clock-reconciliation sub-states once playback is active.
#[derive(Clone, Copy)]
pub(super) enum PlaybackClock {
    /// Waiting for the device clock to move once after startup, relocation, or seek.
    Priming,
    /// Normal playback or pause; playhead advances freely.
    Steady,
    /// Explicit `DirectAction::Seek` queued and awaiting its SOAP reply.
    SeekPending { serial: u64, from_rel: Option<u64> },
    /// Seek succeeded; ignoring stale positions until `until` or arrival.
    Settling {
        until: Instant,
        from_rel: Option<u64>,
    },
    /// Just joined a prepared next track; ignoring the prior track's trailing `RelTime`.
    CarryOver { prior: u64, until: Instant },
}

/// Mutually exclusive transport and clock-reconciliation stage of a loaded track.
#[derive(Clone, Copy)]
pub(super) enum LoadedStage {
    /// Waiting for first matching `PLAYING` (or `PAUSED_PLAYBACK` unless relocating).
    Starting {
        activated: bool,
        deadline: Option<Instant>,
        /// Target position when relocating after a device IP change.
        restart_at: Option<u64>,
        /// Bounded retry state when a startup `Pause` was refused or unanswered.
        pause_retry: Option<PendingPause>,
        /// Whether the renderer already confirmed holding this track's URI in
        /// `PAUSED_PLAYBACK`, so a later `STOPPED` or foreign sample is no
        /// longer a stale startup artefact.
        confirmed: bool,
    },
    /// Active playback or pause after startup.
    Active { playing: bool, clock: PlaybackClock },
}

impl LoadedStage {
    pub(super) fn is_playing(self) -> bool {
        matches!(self, Self::Active { playing: true, .. })
    }
    fn waiting(self, began: bool) -> bool {
        !began
            || !matches!(
                self,
                Self::Active {
                    playing: true,
                    clock: PlaybackClock::Steady | PlaybackClock::CarryOver { .. },
                }
            )
    }
    pub(super) fn startup_deadline(self) -> Option<Instant> {
        match self {
            Self::Starting { deadline, .. } => deadline,
            Self::Active { .. } => None,
        }
    }
    pub(super) fn has_pending_pause(self) -> bool {
        matches!(
            self,
            Self::Starting {
                pause_retry: Some(_),
                ..
            }
        )
    }
}

/// Active UPnP track session owning its stream grant(s) and transport tracking.
pub(super) struct LoadedSession {
    pub(super) current: Track,
    pub(super) next: Option<QueuedNext>,
    pub(super) previous: Option<(u64, Arc<StreamFile>, TrackMeta)>,
    pub(super) stage: LoadedStage,
    pub(super) transport: Setting<bool>,
    pub(super) last_rel: Option<u64>,
    pub(super) poll_failed: Option<Instant>,
    /// Prior own stream URI replaced by a relocation whose endpoint may differ.
    pub(super) relocated_from: Option<String>,
    /// State of an in-flight or completed idle-close verification.
    pub(super) close: CloseState,
}

impl LoadedSession {
    pub(super) fn new(track: Track) -> Self {
        Self {
            current: track,
            next: None,
            previous: None,
            stage: LoadedStage::Starting {
                activated: false,
                deadline: None,
                restart_at: None,
                pause_retry: None,
                confirmed: false,
            },
            transport: Setting::default(),
            last_rel: None,
            poll_failed: None,
            relocated_from: None,
            close: CloseState::Idle,
        }
    }

    pub(super) fn ownership(&self) -> Ownership {
        Ownership {
            current_uri: self.current.uri.clone(),
            next_uri: self
                .next
                .as_ref()
                .filter(|n| n.advertised)
                .map(|n| n.track.uri.clone()),
            endpoint: self.current.endpoint,
            relocated_from: self.relocated_from.clone(),
            stage: self.stage,
            fetching: self.current.file.audio_hits.load(Ordering::Relaxed) > 0,
            position_ms: self.current.position,
            duration_ms: self.current.meta.duration_ms,
        }
    }
}

/// Exhaustive UPnP renderer track lifecycle state machine.
///
/// Stream grants (`Lease`), gapless lookahead, startup/relocation deadlines,
/// seek settling, and poll failure tracking live exclusively in `Loaded`, so
/// stopping, draining, unloading, or faulting automatically drops and revokes
/// all stream grants and clears all track-scoped state.
pub(super) enum TrackPhase {
    Idle,
    Faulted {
        error: RenderError,
        failed_end: Option<Event>,
    },
    Loaded(Box<LoadedSession>),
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
    origin: Instant,
    wake: Arc<Notify>,
    pub(super) phase: TrackPhase,
    pub(super) events: Vec<Event>,
    pub(super) epoch: u64,
    pub(super) serial: u64,
    /// Set on TakenOver so the next load stops the competing source first.
    pub(super) was_taken_over: bool,
    pub(super) volume: Setting<u8>,
    pub(super) muted: Setting<bool>,
    pub(super) pending_volume: Option<(Option<u8>, Option<bool>)>,
}
impl State {
    pub(super) fn new(timing: Timing, wake: Arc<Notify>) -> Self {
        Self {
            timing,
            origin: Instant::now(),
            wake,
            phase: TrackPhase::Idle,
            events: Vec::new(),
            epoch: 0,
            serial: 0,
            was_taken_over: false,
            volume: Setting::default(),
            muted: Setting::default(),
            pending_volume: None,
        }
    }
    pub(super) fn loaded(&self) -> Option<&LoadedSession> {
        match &self.phase {
            TrackPhase::Loaded(s) => Some(s),
            _ => None,
        }
    }
    pub(super) fn loaded_mut(&mut self) -> Option<&mut LoadedSession> {
        match &mut self.phase {
            TrackPhase::Loaded(s) => Some(s),
            _ => None,
        }
    }
    pub(super) fn lost(&self) -> Option<RenderError> {
        match &self.phase {
            TrackPhase::Faulted { error, .. } => Some(error.clone()),
            _ => None,
        }
    }
    pub(super) fn now(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
    pub(super) fn progress(&self) -> Progress {
        let (span, played, waiting, lost) = match &self.phase {
            TrackPhase::Loaded(s) => (
                s.current.span,
                Played::Millis(s.current.heard_ms),
                s.stage.waiting(s.current.began),
                None,
            ),
            TrackPhase::Faulted { failed_end, .. } => {
                let (span, played) = match failed_end {
                    Some(Event::Ended { span, played, .. }) => (*span, *played),
                    _ => (0, Played::default()),
                };
                (span, played, false, Some("external renderer unavailable"))
            }
            TrackPhase::Idle => (0, Played::default(), false, None),
        };
        Progress {
            span,
            played,
            waiting,
            starved: false,
            lost,
        }
    }
    pub(super) fn emit(&mut self, event: Event) {
        self.events.push(event);
        self.wake.notify_one();
    }
    pub(super) fn finish_close_check(&mut self, next: CloseState) {
        if let Some(session) = self.loaded_mut()
            && session.close == CloseState::Checking
        {
            session.close = next;
            self.wake.notify_one();
        }
    }
    pub(super) fn finish_seek(&mut self, serial: Option<u64>, ok: bool, now: Instant) {
        let settle = self.timing.seek_settle;
        let Some(session) = self.loaded_mut() else {
            return;
        };
        let LoadedStage::Active { clock, .. } = &mut session.stage else {
            return;
        };
        let from_rel = match (*clock, serial) {
            (
                PlaybackClock::SeekPending {
                    serial: p,
                    from_rel,
                },
                Some(cmd),
            ) if p == cmd => from_rel,
            (PlaybackClock::Settling { from_rel, .. }, None) => from_rel,
            _ => return,
        };
        if ok || serial.is_some() {
            session.current.sampled = Some(now);
        }
        *clock = if ok {
            PlaybackClock::Settling {
                until: now + settle,
                from_rel,
            }
        } else {
            PlaybackClock::Priming
        };
    }
    pub(super) fn pause_retry_accepted(&mut self, now: Instant) {
        let settle = self.timing.control_settle;
        let Some(session) = self.loaded_mut() else {
            return;
        };
        if let LoadedStage::Starting { pause_retry, .. } = &mut session.stage {
            *pause_retry = None;
            session.transport.command(false, now + settle);
        }
    }
    pub(super) fn discard_next(&mut self) -> bool {
        let Some(next) = self.loaded_mut().and_then(|s| s.next.take()) else {
            return false;
        };
        self.emit(next.track.end(self.now(), End::Replaced));
        next.advertised
    }
    fn leave_phase(&mut self) -> Option<Event> {
        let at = self.now();
        self.epoch = self.epoch.wrapping_add(1);
        match std::mem::replace(&mut self.phase, TrackPhase::Idle) {
            TrackPhase::Idle => None,
            TrackPhase::Faulted { failed_end, .. } => {
                self.events.extend(failed_end);
                None
            }
            TrackPhase::Loaded(mut s) => {
                if let Some(next) = s.next.take() {
                    self.emit(next.track.end(at, End::Replaced));
                }
                Some(s.current.end(at, End::Replaced))
            }
        }
    }
    pub(super) fn reset(&mut self) {
        let ended = self.leave_phase();
        self.events.extend(ended);
    }
    pub(super) fn fail(&mut self, error: RenderError) {
        let taken_over = error
            .fault
            .as_ref()
            .is_some_and(|f| f.reason == OutputProblemReason::TakenOver);
        let failed_end = self.leave_phase();
        if taken_over {
            self.was_taken_over = true;
        }
        self.phase = TrackPhase::Faulted { error, failed_end };
        self.wake.notify_one();
    }
    pub(super) fn startup_failed(&mut self, now: Instant) -> bool {
        let Some(error) = self
            .loaded()
            .and_then(|s| s.ownership().startup_error(self.timing, now))
        else {
            return false;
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
    ) -> Result<Vec<DirectAction>, RenderError> {
        let Some(s) = self.loaded_mut() else {
            return Ok(Vec::new());
        };
        let old_uri = s.current.uri.clone();
        let play = s.transport.value.unwrap_or_else(|| s.stage.is_playing());
        s.current.reissue(tokens, endpoint, ip)?;
        let load = s.current.set_uri(false);
        s.current.sampled = None;
        if let Some(next) = &mut s.next {
            next.track.reissue(tokens, endpoint, ip)?;
            next.advertised = false;
        }
        s.stage = LoadedStage::Starting {
            activated: false,
            deadline: None,
            restart_at: Some(s.current.position),
            pause_retry: None,
            confirmed: false,
        };
        s.close = CloseState::Idle;
        s.relocated_from = Some(old_uri);
        let mut actions = vec![load];
        if play {
            actions.push(DirectAction::Play);
        }
        Ok(actions)
    }
    pub(super) fn take_deferred_next(&mut self) -> Option<DirectAction> {
        let next = self
            .loaded_mut()
            .filter(|s| s.stage.is_playing())?
            .next
            .as_mut()
            .filter(|n| !n.advertised)?;
        next.advertised = true;
        Some(next.track.set_uri(true))
    }
    pub(super) fn poll_interval(&self) -> Duration {
        let active = self.loaded().is_some_and(|s| {
            s.stage.is_playing()
                || s.stage.startup_deadline().is_some()
                || s.stage.has_pending_pause()
                || s.transport.value == Some(true)
        });
        if active {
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
        let changed = self.volume.observe(info.volume, now) | self.muted.observe(info.muted, now);
        if changed && let Some(v) = self.volume.value {
            // A device may have no mute to report.
            self.emit(Event::RemoteVolume {
                volume: f32::from(v) / 100.,
                muted: self.muted.value.unwrap_or(false),
            });
        }
    }

    pub(super) fn observe(&mut self, info: &upnp::Info, now: Instant) -> Option<ObserveAction> {
        let at = self.now();
        let playing = info.state == "PLAYING";
        let paused = info.state == "PAUSED_PLAYBACK";
        if let Some(s) = self.loaded_mut()
            && let LoadedStage::Starting { pause_retry, .. } = &mut s.stage
            && let Some(retry) = *pause_retry
            && (now >= retry.until || (s.current.uri == info.uri && paused))
        {
            *pause_retry = None;
        }
        let owner = self.loaded()?.ownership();
        let owned = owner.owned(info);
        let joining = owner.joining(info);
        match owner.classify(info, self.timing, now) {
            SampleVerdict::Starting { .. } => return None,
            SampleVerdict::StartupFailed(error) | SampleVerdict::TakenOver(error) => {
                self.fail(error);
                return None;
            }
            SampleVerdict::Drained(end) => {
                self.observe_volume(info, now);
                let TrackPhase::Loaded(mut s) =
                    std::mem::replace(&mut self.phase, TrackPhase::Idle)
                else {
                    return None;
                };
                if !s.current.finish_if_reached(end, now)
                    && let Some(event) = s.current.sample(end, now, true, false).0
                {
                    self.emit(event);
                }
                self.emit(s.current.end(at, End::Drained));
                if let Some(next) = s.next.take() {
                    self.emit(next.track.end(at, End::Replaced));
                }
                return None;
            }
            SampleVerdict::Ours => {}
        }
        let TrackPhase::Loaded(s) = &mut self.phase else {
            return None;
        };
        if let LoadedStage::Starting { pause_retry, .. } = &mut s.stage
            && playing
            && let Some(retry) = pause_retry
        {
            if retry.remaining > 0 {
                retry.remaining -= 1;
                return Some(ObserveAction::RetryPause);
            }
            *pause_retry = None;
        }
        let mut emit = |event: Event| {
            self.events.push(event);
            self.wake.notify_one();
        };
        if joining {
            let was_playing = s.stage.is_playing();
            let next = s.next.take()?;
            let mut old = std::mem::replace(&mut s.current, *next.track);
            let prior = old.position;
            let early = old
                .meta
                .duration_ms
                .is_some_and(|d| !was_playing || !old.finish_if_reached(d, now));
            let new_span = s.current.span;
            let end = if early {
                End::Skipped { next: new_span }
            } else {
                End::Joined { next: new_span }
            };
            let ended = old.end(at, end);
            s.current.began = true;
            s.current.sampled = Some(now);
            s.previous = Some((old.span, old.file, old.meta));
            s.stage = LoadedStage::Active {
                playing: was_playing,
                clock: PlaybackClock::CarryOver {
                    prior,
                    until: now + self.timing.carry_settle,
                },
            };
            emit(ended);
            emit(Event::Began { span: new_span, at });
        }
        let mut initial_seek = None;
        let was_playing = s.stage.is_playing();
        if let LoadedStage::Starting {
            deadline,
            restart_at,
            confirmed,
            ..
        } = &mut s.stage
        {
            if playing {
                let target = restart_at.unwrap_or(s.current.start);
                initial_seek = (target >= 1000).then_some(target);
                let clock = match initial_seek {
                    Some(_) => PlaybackClock::Settling {
                        until: now + self.timing.seek_settle,
                        from_rel: info.position_ms,
                    },
                    None => PlaybackClock::Priming,
                };
                s.stage = LoadedStage::Active {
                    playing: true,
                    clock,
                };
                s.relocated_from = None;
            } else if paused {
                *deadline = None;
                *confirmed = true;
            }
        }
        if owned
            && playing
            && !matches!(
                s.stage,
                LoadedStage::Active {
                    clock: PlaybackClock::CarryOver { .. },
                    ..
                }
            )
            && s.current.meta.duration_ms.is_none()
        {
            s.current.meta.duration_ms = info.duration_ms.filter(|ms| *ms > 0);
        }
        if !s.current.began && playing {
            s.current.began = true;
            s.current.sampled.get_or_insert(now);
            emit(Event::Began {
                span: s.current.span,
                at,
            });
        }
        if playing || paused {
            if let LoadedStage::Active {
                playing: stage_playing,
                ..
            } = &mut s.stage
            {
                *stage_playing = playing;
            }
            if s.transport.observe(Some(playing), now) {
                emit(if playing {
                    Event::RemoteResumed
                } else {
                    Event::RemotePaused
                });
            }
        }
        if let Some(ms) = initial_seek {
            return Some(ObserveAction::InitialSeek(ms));
        }
        self.observe_volume(info, now);
        let TrackPhase::Loaded(s) = &mut self.phase else {
            return None;
        };
        if let LoadedStage::Active { clock, .. } = &mut s.stage
            && let PlaybackClock::Settling { until, from_rel } = *clock
        {
            if now < until {
                let arrived = playing
                    && info.position_ms.is_some_and(|p| {
                        // Reject a clock still frozen at the exact pre-seek sample.
                        let frozen =
                            from_rel == Some(p) && p.abs_diff(s.current.position) > CLOCK_SLACK_MS;
                        let elapsed = s.current.elapsed_ms(now);
                        !frozen
                            && s.current.position.saturating_sub(p) <= CLOCK_SLACK_MS
                            && p.saturating_sub(s.current.position)
                                <= elapsed.saturating_add(CLOCK_SLACK_MS)
                    });
                if !arrived {
                    return None;
                }
            }
            *clock = PlaybackClock::Priming;
        }
        if let Some(p) = info.position_ms
            && s.current.began
        {
            if let LoadedStage::Active { clock, .. } = &mut s.stage
                && let PlaybackClock::CarryOver { prior, until } = clock
            {
                if now < *until && p >= *prior && p > 2000 {
                    *prior = p;
                    return None;
                }
                *clock = PlaybackClock::Steady;
            }
            s.last_rel = Some(p);
            let before = s.current.heard_ms;
            let (event, moved) = s.current.sample(p, now, was_playing || playing, playing);
            if moved
                && let LoadedStage::Active {
                    clock: clock @ PlaybackClock::Priming,
                    ..
                } = &mut s.stage
            {
                *clock = PlaybackClock::Steady;
            }
            if let Some(event) = event {
                self.emit(event);
            } else if s.current.heard_ms > before {
                self.wake.notify_one();
            }
        }
        None
    }
}
