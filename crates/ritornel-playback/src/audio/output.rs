//! The output side of the pipeline: what runs in the output's real-time
//! callback. It never locks, allocates, waits or does I/O. It takes messages
//! and rings from a lock-free queue, pops frames from the ring of the span
//! it was given, ramps the gain in and out over about 20 ms, applies the
//! player's volume, and says what it did on another lock-free queue: when
//! each span's first frame was handed to the output, and when and how each
//! span ended, with its count. See "Audio pipeline" in
//! docs/internals/playback.md.
//!
//! A ring can carry several tracks joined with no gap. A marker says at
//! which frame of the ring the next one begins, and there one span ends
//! into the next, to the frame.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use ritornel_contract::OutputProblemReason;
use rtrb::{Consumer, Producer};

use crate::arriving::Starving;
use crate::renderer::{End, Event, Played, RenderError};

/// How long a fade in or out lasts.
const RAMP_MS: u32 = 20;

/// Scheduling delay past the audio horizon that counts as a late callback.
const LATE_TOLERANCE_NS: u64 = 20_000_000;

/// Fraction of each buffer's duration (`1 / HORIZON_DECAY_DIVISOR`, ~15,600 ppm)
/// subtracted from carried-over horizon lead on every callback. Early callbacks
/// bank lead that drains at 1/64 of real time; until it drains (about a second
/// after a 15 ms catch-up, up to about 15 seconds after a burst at the cap) a
/// stall is judged against that lead. Because the horizon is always at least
/// `now + buffer`, this rule never reports a late callback that a single-buffer
/// deadline would not.
const HORIZON_DECAY_DIVISOR: u64 = 64;

/// Upper bound on how far ahead of the callback clock the cumulative audio
/// horizon may sit (at least one requested buffer). Covers observed ~170 ms
/// bursts on `AURemoteIO` with headroom while bounding credit under sustained
/// fast callbacks; bursts longer than `MAX_HORIZON_NS + LATE_TOLERANCE_NS`
/// still register as late callbacks.
const MAX_HORIZON_NS: u64 = 250_000_000;

/// How many events the queue up holds: far more than can come between two
/// reads of it, which are a tick apart at most.
pub(crate) const EVENTS: usize = 1024;

/// How a player's `0..=1` volume maps to linear output amplitude.
///
/// Both curves map `0.0` to exact silence (`0.0`) and `1.0` to exact unity
/// (`1.0`). See "Audio pipeline" in docs/internals/playback.md.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VolumeCurve {
    /// `v^3`: matches PipeWire and mpv (−18.1 dB at 50%), with finer trim in
    /// the upper half and a smooth fade to zero.
    #[default]
    Cubic,
    /// 60 dB exponential taper (−3 dB per 5% step above the toe, −30 dB at
    /// 50%), with a continuous linear toe below `0.1` down to exact `0.0`.
    Log,
}

impl VolumeCurve {
    /// Dynamic range of [`Self::Log`], in decibels, above its bottom toe.
    const LOG_DB_RANGE: f32 = 60.0;

    /// Level below which [`Self::Log`] tapers linearly to exact silence.
    const LOG_TOE: f32 = 0.1;

    /// The curve's configuration name (`"cubic"` or `"log"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cubic => "cubic",
            Self::Log => "log",
        }
    }

    /// Converts a `0..=1` player volume to a linear amplitude factor in
    /// `0..=1`.
    pub fn gain(self, volume: f32) -> f32 {
        if volume.is_nan() || volume <= 0.0 {
            return 0.0;
        }
        if volume >= 1.0 {
            return 1.0;
        }
        match self {
            Self::Cubic => volume * volume * volume,
            Self::Log => {
                let exponent = Self::LOG_DB_RANGE / 20.0;
                if volume >= Self::LOG_TOE {
                    10_f32.powf((volume - 1.0) * exponent)
                } else {
                    let at_toe = 10_f32.powf((Self::LOG_TOE - 1.0) * exponent);
                    at_toe * (volume / Self::LOG_TOE)
                }
            }
        }
    }
}

/// Where a joined track begins in a ring, and the span it plays as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Marker {
    /// The frame of the ring, counted from its first.
    pub(crate) at: u64,
    pub(crate) span: u64,
}

/// What a span plays from: its frames, where joined tracks begin, the gate
/// that says whether the next may be run into, and whether its decoder waits
/// for its file to arrive, when running dry is no fault of the pipeline's.
#[derive(Debug)]
pub(crate) struct Feed {
    pub(crate) ring: Consumer<f32>,
    pub(crate) markers: Consumer<Marker>,
    pub(crate) gate: Arc<Gate>,
    pub(crate) starving: Arc<Starving>,
}

/// Whether the output may run on into the track queued in a ring. It holds
/// that track's span while it may; the callback swaps it for [`CROSSED`] as
/// it crosses the marker, and the control side for 0 as it lets the track
/// go. Whichever swap comes first wins, so a track is either heard from its
/// first frame or never.
#[derive(Debug, Default)]
pub(crate) struct Gate(AtomicU64);

/// The gate's value once the callback has run into the track it held.
pub(crate) const CROSSED: u64 = u64::MAX;

impl Gate {
    /// The track queued may be run into.
    pub(crate) fn open(&self, span: u64) {
        self.0.store(span, Ordering::SeqCst);
    }

    /// Lets the track go unless the output has run into it. Whether it did.
    pub(crate) fn close(&self, span: u64) -> bool {
        self.swap(span, 0)
    }

    fn cross(&self, span: u64) -> bool {
        self.swap(span, CROSSED)
    }

    fn swap(&self, span: u64, to: u64) -> bool {
        self.0
            .compare_exchange(span, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
}

/// What the control side tells the callback.
pub(crate) enum Message {
    /// Play this feed as span `span` from now on, in place of whatever
    /// plays. A span that starts a track from its beginning starts at full
    /// gain when played; any other fades in.
    Install {
        span: u64,
        feed: Feed,
        fade_in: bool,
    },
    /// Play nothing.
    Clear,
    /// Hand frames to the output, fading in. Carries the host hold generation
    /// observed when Play was issued so a held callback from an earlier hold
    /// cannot swallow a Play issued after release.
    Play(u64),
    /// Fade out, then hand nothing more until `Play`.
    Pause,
    /// The player's volume as linear amplitude gain, 0 to 1, ramped to.
    Volume(f32),
}

/// A time not yet stamped.
const NOT_YET: u64 = u64::MAX;

/// Now, in nanoseconds on the clock every output stamps its events with:
/// one for the process, so a stamp means the same whichever output made it.
pub(crate) fn now() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_nanos()).unwrap_or(NOT_YET - 1)
}

/// Host-side audio session gate and lifecycle hooks passed from an embedded
/// host (such as iOS) through the playback run to the audio output.
///
/// While held, the output callback writes silence without consuming frames
/// from the ring buffer so nothing is counted as heard, idle close does not
/// drop the output or deactivate the session, and starts (`load`,
/// `load_arriving`, and resuming a paused track via `check_unchanged`) fail
/// with [`OutputProblemReason::TakenOver`].
#[derive(Clone, Default)]
pub struct HostAudio(Arc<HostAudioInner>);

type ActivateFn = dyn Fn() -> Result<(), String> + Send + Sync;
type DeactivateFn = dyn Fn() + Send + Sync;

#[derive(Default)]
struct HostAudioInner {
    /// False when created by an embedded host via `HostAudio::new()`; true for
    /// the internal placeholder used on unmanaged desktop/hub outputs.
    unmanaged: bool,
    /// Even = unheld, odd = held. Advances by 1 on each hold/release edge so a
    /// callback running under an earlier held generation cannot swallow a
    /// `Message::Play` issued after release.
    hold_state: AtomicU64,
    /// Latest even `hold_state` observed by an unheld callback; when behind
    /// `hold_state`, callbacks may still be suspended after a hold.
    confirmed_gen: AtomicU64,
    hard_cut: AtomicBool,
    /// Two separate session facts: `activated` (cleared by a hold or
    /// deactivation, set by a successful activation) says whether the next
    /// start must activate again; `deactivate_owed` (set by a successful
    /// activation, cleared only when the deactivate hook actually runs) keeps
    /// every active period paired with one deactivation even after a hold.
    activated: AtomicBool,
    deactivate_owed: AtomicBool,
    lost: AtomicBool,
    activate: Option<Arc<ActivateFn>>,
    deactivate: Option<Arc<DeactivateFn>>,
}

impl std::fmt::Debug for HostAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostAudio")
            .field("held", &self.is_held())
            .field("lost", &self.is_lost())
            .finish_non_exhaustive()
    }
}

impl HostAudio {
    /// Creates an unheld host audio gate with no hooks.
    ///
    /// Attaching a gate to an output opts it into rebuilding the stream on
    /// `StreamInvalidated` (as stale) instead of reporting the output lost.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn unmanaged() -> Self {
        Self(Arc::new(HostAudioInner {
            unmanaged: true,
            ..HostAudioInner::default()
        }))
    }

    #[cfg(any(feature = "audio-output", test))]
    pub(crate) fn is_managed(&self) -> bool {
        !self.0.unmanaged
    }

    fn copy_inner(&self) -> HostAudioInner {
        HostAudioInner {
            unmanaged: self.0.unmanaged,
            hold_state: AtomicU64::new(self.generation()),
            confirmed_gen: AtomicU64::new(self.0.confirmed_gen.load(Ordering::SeqCst)),
            hard_cut: AtomicBool::new(self.0.hard_cut.load(Ordering::SeqCst)),
            activated: AtomicBool::new(self.0.activated.load(Ordering::SeqCst)),
            deactivate_owed: AtomicBool::new(self.0.deactivate_owed.load(Ordering::SeqCst)),
            lost: AtomicBool::new(self.is_lost()),
            activate: self.0.activate.clone(),
            deactivate: self.0.deactivate.clone(),
        }
    }

    /// Installs a hook called before opening or resuming the output. Returning
    /// `Err` refuses the start with [`OutputProblemReason::TakenOver`].
    pub fn with_activate(
        self,
        activate: impl Fn() -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        let mut inner = self.copy_inner();
        inner.activate = Some(Arc::new(activate));
        Self(Arc::new(inner))
    }

    /// Installs a hook called after the backend closes an open output.
    pub fn with_deactivate(self, deactivate: impl Fn() + Send + Sync + 'static) -> Self {
        let mut inner = self.copy_inner();
        inner.deactivate = Some(Arc::new(deactivate));
        Self(Arc::new(inner))
    }

    /// Engages the hold immediately. Lock-free and safe to call from any thread.
    pub fn hold(&self) {
        let _ = self
            .0
            .hold_state
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
                (state & 1 == 0).then_some(state + 1)
            });
        self.0.hard_cut.store(true, Ordering::SeqCst);
        self.0.activated.store(false, Ordering::SeqCst);
    }

    /// Clears the hold.
    pub fn release(&self) {
        let _ = self
            .0
            .hold_state
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |state| {
                (state & 1 == 1).then_some(state + 1)
            });
    }

    pub(crate) fn generation(&self) -> u64 {
        self.0.hold_state.load(Ordering::SeqCst)
    }

    /// Whether the host currently holds audio output.
    pub fn is_held(&self) -> bool {
        self.generation() & 1 == 1
    }

    /// Marks the active audio output as lost (for example on iOS media
    /// services reset) so it is torn down and reopened on the next start.
    pub fn mark_lost(&self) {
        self.0.lost.store(true, Ordering::SeqCst);
    }

    /// Whether the host has marked the active output as lost.
    pub fn is_lost(&self) -> bool {
        self.0.lost.load(Ordering::SeqCst)
    }

    pub(crate) fn clear_lost(&self) {
        self.0.lost.store(false, Ordering::SeqCst);
    }

    pub(crate) fn take_hard_cut(&self) -> bool {
        self.0.hard_cut.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn may_be_suspended(&self) -> bool {
        let hold_gen = self.generation();
        hold_gen & 1 == 1 || self.0.confirmed_gen.load(Ordering::SeqCst) != hold_gen
    }

    pub(crate) fn confirm_callback(&self, hold_gen: u64) {
        if self.0.confirmed_gen.load(Ordering::Relaxed) != hold_gen {
            self.0.confirmed_gen.store(hold_gen, Ordering::SeqCst);
        }
    }

    pub(crate) fn held_error() -> RenderError {
        RenderError::output(
            OutputProblemReason::TakenOver,
            None,
            "audio output is held by the system",
        )
    }

    pub(crate) fn check_allowed(&self) -> Result<(), RenderError> {
        if self.is_held() {
            return Err(Self::held_error());
        }
        Ok(())
    }

    /// Ensures the host audio session is active, returning whether this call
    /// newly activated it (rather than reusing an already-active session).
    pub(crate) fn activate(&self) -> Result<bool, RenderError> {
        let hold_gen = self.generation();
        if hold_gen & 1 == 1 {
            return Err(Self::held_error());
        }
        if self.0.activated.load(Ordering::SeqCst) {
            return Ok(false);
        }
        if let Some(activate) = &self.0.activate {
            activate().map_err(|detail| {
                RenderError::output(OutputProblemReason::TakenOver, None, detail)
            })?;
        }
        self.0.deactivate_owed.store(true, Ordering::SeqCst);
        self.0.activated.store(true, Ordering::SeqCst);
        if self.generation() != hold_gen {
            self.deactivate_now();
            return Err(Self::held_error());
        }
        Ok(true)
    }

    pub(crate) fn deactivate_now(&self) {
        self.0.activated.store(false, Ordering::SeqCst);
        if self.0.deactivate_owed.swap(false, Ordering::SeqCst)
            && let Some(deactivate) = &self.0.deactivate
        {
            deactivate();
        }
    }

    pub(crate) fn deactivate_on_close(&self) {
        self.0.activated.store(false, Ordering::SeqCst);
        if !self.is_held() || self.is_lost() {
            self.deactivate_now();
        }
    }
}

#[derive(Clone, Copy)]
struct LateCallback {
    gap_ns: u64,
    prev_requested_frames: u64,
    requested_frames: u64,
    interval_ns: u64,
    render_ns: u64,
}

/// What the callback shows the control side besides its events.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    /// Host audio hold and lost flags shared with the callback.
    pub(crate) host: HostAudio,
    /// Odd while the callback publishes progress and glitch counters.
    written: AtomicU64,
    /// The span the callback is playing; 0 for none.
    installed: AtomicU64,
    /// Frames of that span handed to the output.
    consumed: AtomicU64,
    /// When the last of them is done, on the output's clock: 0 for none.
    heard_until: AtomicU64,
    /// Callbacks run, so that the control side can tell the output is
    /// alive.
    pub(crate) callbacks: AtomicU64,
    /// `Play` messages the callback has taken: a stream that has not taken
    /// the last one sent has not run since it was told to play.
    pub(crate) plays: AtomicU64,
    /// When the frames the output last asked for are done playing, on the
    /// output's clock: 0 until it first asks. An output that stops asking
    /// has stalled, and the frames it took end there.
    pub(crate) asked_until: AtomicU64,
    underruns: AtomicU64,
    underrun_frames: AtomicU64,
    last_underrun_ns: AtomicU64,
    late_callbacks: AtomicU64,
    last_callback_gap_ns: AtomicU64,
    last_late_prev_requested_frames: AtomicU64,
    last_late_requested_frames: AtomicU64,
    last_late_interval_ns: AtomicU64,
    last_late_render_ns: AtomicU64,
    dropped_events: AtomicU64,
    /// Capacity of the active decode-to-callback ring in frames (0 when empty).
    ring_capacity_frames: AtomicU64,
    /// Approximate frames buffered in the active ring as last observed by the callback.
    ring_fill_frames: AtomicU64,
    /// Errors the output's stream reported.
    pub(crate) stream_errors: AtomicU64,
    /// Whether the stream reported an unrecoverable error (`DeviceNotAvailable`
    /// or `HostUnavailable`, plus `StreamInvalidated` on unmanaged outputs).
    pub(crate) lost: AtomicBool,
    /// Whether `StreamInvalidated` arrived on a host-managed output, so the
    /// stream is treated as stale and rebuilt rather than reported as lost.
    pub(crate) invalidated: AtomicBool,
    /// Whether the output asked for no frames for too long while told to
    /// play, which loses it as an error would.
    pub(crate) stalled: AtomicBool,
}

impl Shared {
    pub(crate) fn with_host(host: HostAudio) -> Self {
        Self {
            host,
            ..Self::default()
        }
    }

    /// Records a stream invalidation: marks the stream stale on a host-managed
    /// output and lost on an unmanaged output.
    #[cfg(any(feature = "audio-output", test))]
    pub(crate) fn record_stream_invalidation(&self) {
        if self.host.is_managed() {
            self.invalidated.store(true, Ordering::SeqCst);
        } else {
            self.lost.store(true, Ordering::SeqCst);
        }
    }

    fn publish(
        &self,
        span: u64,
        frames: u64,
        last: u64,
        (missing, at): (usize, u64),
        late: Option<LateCallback>,
    ) {
        self.written.fetch_add(1, Ordering::SeqCst);
        if missing != 0 {
            self.underruns.fetch_add(1, Ordering::SeqCst);
            self.underrun_frames
                .fetch_add(missing as u64, Ordering::SeqCst);
            self.last_underrun_ns.store(at, Ordering::SeqCst);
        }
        if let Some(late) = late {
            self.late_callbacks.fetch_add(1, Ordering::SeqCst);
            self.last_callback_gap_ns
                .store(late.gap_ns, Ordering::SeqCst);
            self.last_late_prev_requested_frames
                .store(late.prev_requested_frames, Ordering::SeqCst);
            self.last_late_requested_frames
                .store(late.requested_frames, Ordering::SeqCst);
            self.last_late_interval_ns
                .store(late.interval_ns, Ordering::SeqCst);
            self.last_late_render_ns
                .store(late.render_ns, Ordering::SeqCst);
        }
        self.installed.store(span, Ordering::SeqCst);
        self.consumed.store(frames, Ordering::SeqCst);
        let last = if last == NOT_YET { 0 } else { last };
        self.heard_until.store(last, Ordering::SeqCst);
        self.written.fetch_add(1, Ordering::SeqCst);
    }

    /// The span the callback plays and its frames so far, read together.
    pub(crate) fn progress(&self) -> (u64, u64) {
        let (span, frames, _) = self.heard();
        (span, frames)
    }

    /// The span the callback plays, its frames so far, and when the last
    /// of them is done (0 for none yet), read together.
    pub(crate) fn heard(&self) -> (u64, u64, u64) {
        self.snapshot(|| {
            (
                self.installed.load(Ordering::SeqCst),
                self.consumed.load(Ordering::SeqCst),
                self.heard_until.load(Ordering::SeqCst),
            )
        })
    }

    pub(super) fn glitches(&self) -> super::CallbackGlitches {
        self.snapshot(|| super::CallbackGlitches {
            underruns: self.underruns.load(Ordering::SeqCst),
            underrun_frames: self.underrun_frames.load(Ordering::SeqCst),
            last_underrun_ns: self.last_underrun_ns.load(Ordering::SeqCst),
            late_callbacks: self.late_callbacks.load(Ordering::SeqCst),
            last_callback_gap_ns: self.last_callback_gap_ns.load(Ordering::SeqCst),
            last_late_prev_requested_frames: self
                .last_late_prev_requested_frames
                .load(Ordering::SeqCst),
            last_late_requested_frames: self.last_late_requested_frames.load(Ordering::SeqCst),
            last_late_interval_ns: self.last_late_interval_ns.load(Ordering::SeqCst),
            last_late_render_ns: self.last_late_render_ns.load(Ordering::SeqCst),
            dropped_events: self.dropped_events.load(Ordering::Relaxed),
        })
    }

    pub(super) fn ring_frames(&self) -> (u64, u64) {
        (
            self.ring_capacity_frames.load(Ordering::Relaxed),
            self.ring_fill_frames.load(Ordering::Relaxed),
        )
    }

    pub(super) fn set_ring_frames(&self, capacity_frames: u64, fill_frames: u64) {
        self.ring_capacity_frames
            .store(capacity_frames, Ordering::Relaxed);
        self.ring_fill_frames.store(fill_frames, Ordering::Relaxed);
    }

    fn snapshot<T>(&self, read: impl Fn() -> T) -> T {
        loop {
            let before = self.written.load(Ordering::SeqCst);
            let read = read();
            if before.is_multiple_of(2) && self.written.load(Ordering::SeqCst) == before {
                return read;
            }
            // The callback is between its two writes, a moment from done.
            std::thread::yield_now();
        }
    }
}

/// The state that lives in the callback.
pub(crate) struct Callback {
    inbox: Consumer<Message>,
    retired: Producer<Feed>,
    events: Producer<Event>,
    shared: Arc<Shared>,
    /// What times are read from: [`now`], but for a test.
    clock: fn() -> u64,
    channels: usize,
    rate: u32,
    feed: Option<Feed>,
    /// Compare deadlines only across continuous playback.
    check_gap: bool,
    /// Cumulative deadline of audio handed to the output, on the output's clock.
    /// Unused lead decays each callback and is capped ahead of `now`.
    horizon_ns: u64,
    /// Previous callback's requested frame count and start timestamp.
    prev_requested: u64,
    last_callback_ns: u64,
    /// Frames read from the feed's ring so far.
    read: u64,
    /// The span in hand, 0 for none, and its frames handed over.
    span: u64,
    consumed: u64,
    /// Whether its `Began` and its `Ended` have been said.
    began: bool,
    ended: bool,
    /// When its last frame handed over was done.
    last: u64,
    /// Where the span before ended into this one, while nothing but its
    /// frames has gone out since: its first frame starts there.
    seamless: Option<u64>,
    /// Whether the ring stops at its next marker, the track there let
    /// go: nothing past it is played.
    cut: bool,
    /// Frames left in the outgoing span's fade. The replacement stays at
    /// the front of the inbox until the last of these frames goes out.
    outgoing: usize,
    gain: f32,
    target: f32,
    step: f32,
    /// Whether the span starts a track, so its first frame needs no fade.
    hard_start: bool,
    volume: f32,
    volume_target: f32,
    /// What a test's decoder does just after the callback looks at the
    /// markers for a frame.
    #[cfg(test)]
    meanwhile: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for Callback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Callback")
            .field("span", &self.span)
            .field("consumed", &self.consumed)
            .finish_non_exhaustive()
    }
}

impl Callback {
    pub(crate) fn new(
        inbox: Consumer<Message>,
        retired: Producer<Feed>,
        events: Producer<Event>,
        shared: Arc<Shared>,
        rate: u32,
        channels: usize,
    ) -> Self {
        // The clock starts here, on the control side, so that the callback
        // never waits for it to.
        now();
        let ramp_frames = (rate.max(1) * RAMP_MS / 1000).max(1);
        Self {
            inbox,
            retired,
            events,
            shared,
            clock: now,
            channels: channels.max(1),
            rate: rate.max(1),
            feed: None,
            check_gap: false,
            horizon_ns: 0,
            prev_requested: 0,
            last_callback_ns: 0,
            read: 0,
            span: 0,
            consumed: 0,
            began: false,
            ended: false,
            last: NOT_YET,
            seamless: None,
            cut: false,
            outgoing: 0,
            gain: 0.0,
            target: 0.0,
            step: 1.0 / ramp_frames as f32,
            hard_start: false,
            volume: 1.0,
            volume_target: 1.0,
            #[cfg(test)]
            meanwhile: None,
        }
    }

    /// The samples waiting in the ring it plays, for a test's hold on the
    /// null output.
    pub(crate) fn waiting(&self) -> usize {
        self.feed.as_ref().map_or(0, |feed| feed.ring.slots())
    }

    /// Whether unread control messages or an in-progress replacement fade wait
    /// to be processed by the callback.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn has_pending_control(&self) -> bool {
        self.outgoing > 0 || !self.inbox.is_empty()
    }

    fn say(&mut self, event: Event) {
        if self.events.push(event).is_err() {
            self.shared.dropped_events.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Ends the span in hand, at `at`, unless it has ended already.
    fn end(&mut self, at: u64, end: End) {
        if self.span != 0 && !self.ended {
            self.ended = true;
            let (span, frames) = (self.span, self.consumed);
            let played = Played::frames(frames, self.rate);
            self.say(Event::Ended {
                span,
                played,
                at,
                end,
            });
        }
    }

    /// Takes up `span`, nothing of it handed over yet.
    fn start(&mut self, span: u64) {
        self.span = span;
        self.consumed = 0;
        (self.began, self.ended, self.last) = (false, false, NOT_YET);
    }

    /// Hands the feed back to the control side, which frees it, and ends
    /// the spans joined in it that were never reached, but one let go.
    fn let_go(&mut self, at: u64) {
        self.cut = false;
        let Some(mut old) = self.feed.take() else {
            return;
        };
        while let Ok(marker) = old.markers.pop() {
            if !old.gate.cross(marker.span) {
                continue;
            }
            self.say(Event::Ended {
                span: marker.span,
                played: Played::frames(0, self.rate),
                at,
                end: End::Replaced,
            });
        }
        // The queue back holds far more feeds than can be in flight. Were
        // it full, the feed would be freed here, which is slow, not wrong.
        let _ = self.retired.push(old);
    }

    /// Ends the span in hand, and any joined in its ring, as something is
    /// put in its place now, though never before its last frame was done.
    fn replace(&mut self, now: u64) {
        self.check_gap = false;
        let at = if self.last == NOT_YET {
            now
        } else {
            self.last.max(now)
        };
        self.end(at, End::Replaced);
        self.let_go(at);
        self.seamless = None;
    }

    fn take_messages(&mut self, now: u64, held_gen: Option<u64>) {
        while self.outgoing == 0 {
            let Ok(next) = self.inbox.peek() else { return };
            if let (Some(held_gen), Message::Play(play_gen)) = (held_gen, next)
                && *play_gen > held_gen
            {
                return;
            }
            if matches!(next, Message::Clear | Message::Install { .. })
                && self.began
                && !self.ended
                && self.gain > 0.0
                && let Some(feed) = &self.feed
            {
                // Snapshot the available frames before the marker. Its producer
                // publishes a join before writing samples belonging to that join.
                let buffered = feed.ring.slots() / self.channels;
                let before_join = feed.markers.peek().map_or(buffered, |marker| {
                    usize::try_from(marker.at.saturating_sub(self.read)).unwrap_or(usize::MAX)
                });
                let ramp = (self.gain / self.step).ceil() as usize;
                self.outgoing = buffered.min(before_join).min(ramp);
                if self.outgoing > 0 {
                    return;
                }
            }
            let Ok(message) = self.inbox.pop() else {
                return;
            };
            match message {
                Message::Install {
                    span,
                    feed,
                    fade_in,
                } => {
                    self.replace(now);
                    self.feed = Some(feed);
                    self.read = 0;
                    self.gain = 0.0;
                    self.hard_start = !fade_in;
                    self.start(span);
                }
                Message::Clear => {
                    self.replace(now);
                    self.start(0);
                }
                Message::Play(_) => {
                    self.target = 1.0;
                    self.shared.plays.fetch_add(1, Ordering::SeqCst);
                }
                Message::Pause => {
                    self.check_gap = false;
                    self.target = 0.0;
                }
                Message::Volume(volume) => {
                    self.volume_target = volume.clamp(0.0, 1.0);
                    // Nothing is heard yet, so there is nothing to ramp.
                    if self.gain <= 0.0 {
                        self.volume = self.volume_target;
                    }
                }
            }
        }
    }

    /// Ends the span in hand into the next, if the frame about to be read
    /// is the first of a track joined in this ring, and on through any
    /// joined there with nothing in them. Each ended with its last frame,
    /// or at `at` if it had none. A track let go before the output got
    /// there cuts the ring: the one in hand ends there by itself.
    fn cross(&mut self, at: u64) -> bool {
        let mut crossed = false;
        while let Some(feed) = &mut self.feed {
            let next = match feed.markers.peek() {
                Ok(marker) if marker.at <= self.read && !self.cut => marker.span,
                _ => break,
            };
            if !feed.gate.cross(next) {
                self.cut = true;
                break;
            }
            let _ = feed.markers.pop();
            let ended = if self.last == NOT_YET { at } else { self.last };
            self.end(ended, End::Joined { next });
            self.start(next);
            self.seamless = Some(ended);
            crossed = true;
        }
        crossed
    }

    /// How far the gain falls at the next frame as it fades out: by the
    /// usual step, or faster where a track joined in the ring begins
    /// sooner than the fade would end, so that it is out by then. A fade
    /// the join comes too soon for, as when its marker comes late, stops
    /// there.
    fn fade_step(&self) -> f32 {
        let left = (self.feed.as_ref())
            .and_then(|feed| feed.markers.peek().ok())
            .map(|marker| marker.at.saturating_sub(self.read));
        match left {
            Some(left) => self
                .step
                .max((self.gain - self.target) / left.saturating_add(1) as f32),
            None => self.step,
        }
    }

    /// Duration of `frames` frames in nanoseconds at this output's sample rate.
    fn duration_ns(&self, frames: usize) -> u64 {
        (frames as u64).saturating_mul(1_000_000_000) / u64::from(self.rate)
    }

    /// When the frame `frame` of this buffer is handed over, in
    /// nanoseconds on the output's clock.
    fn time_of(&self, now: u64, frame: usize) -> u64 {
        now.saturating_add(self.duration_ns(frame))
    }

    /// Advances the cumulative audio horizon by `requested` frames, decaying
    /// carried-over lead by `buffer_ns / HORIZON_DECAY_DIVISOR` and capping how
    /// far ahead of `now` the horizon may sit.
    fn advance_horizon(&mut self, now: u64, requested: usize) {
        let buffer_ns = self.duration_ns(requested);
        let max_ahead = MAX_HORIZON_NS.max(buffer_ns);
        self.horizon_ns = self
            .horizon_ns
            .saturating_sub(buffer_ns / HORIZON_DECAY_DIVISOR)
            .max(now)
            .saturating_add(buffer_ns)
            .min(now.saturating_add(max_ahead));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn channels(&self) -> usize {
        self.channels
    }

    fn render_held(&mut self, held_gen: u64, out: &mut [f32]) -> usize {
        let now = (self.clock)();
        let _ = self.shared.host.take_hard_cut();
        self.outgoing = 0;
        self.target = 0.0;
        self.gain = 0.0;
        self.take_messages(now, Some(held_gen));
        self.shared.callbacks.fetch_add(1, Ordering::Relaxed);
        let requested = out.len() / self.channels;
        self.prev_requested = requested as u64;
        self.last_callback_ns = now;
        self.advance_horizon(now, requested);
        self.shared
            .asked_until
            .store(self.time_of(now, requested), Ordering::Relaxed);
        self.target = 0.0;
        self.check_gap = false;
        self.seamless = None;
        out.fill(0.0);
        self.shared
            .publish(self.span, self.consumed, self.last, (0, now), None);
        0
    }

    /// Fills `out`, interleaved in the output's channels, and returns how
    /// many frames came from the ring: they are the first of `out`, and the
    /// rest is silence.
    pub(crate) fn render(&mut self, out: &mut [f32]) -> usize {
        // A stalled output is lost for good: should it ask again before it
        // is let go, it is handed silence, and nothing more of any span.
        if self.shared.stalled.load(Ordering::SeqCst) {
            out.fill(0.0);
            return 0;
        }
        let hold_gen = self.shared.host.generation();
        if hold_gen & 1 == 1 {
            return self.render_held(hold_gen, out);
        }
        self.shared.host.confirm_callback(hold_gen);
        let now = (self.clock)();
        if self.shared.host.take_hard_cut() {
            self.outgoing = 0;
            self.gain = 0.0;
            self.check_gap = false;
            self.seamless = None;
        }
        self.take_messages(now, None);
        self.shared.callbacks.fetch_add(1, Ordering::Relaxed);
        let requested = out.len() / self.channels;
        let prev_requested = self.prev_requested;
        let interval_ns = now.saturating_sub(self.last_callback_ns);
        self.prev_requested = requested as u64;
        self.last_callback_ns = now;
        let asked_until = self.time_of(now, requested);
        // Only the time beyond the cumulative audio horizon counts.
        let gap = now.saturating_sub(self.horizon_ns);
        let late = self.check_gap && gap > LATE_TOLERANCE_NS;
        self.advance_horizon(now, requested);
        self.shared
            .asked_until
            .store(asked_until, Ordering::Relaxed);
        let channels = self.channels;
        let mut written = 0;
        // Whether the decoder waited for its file as the ring was last looked
        // at: read before it, so that one that fills the ring just after is
        // not taken to have left it dry.
        let mut waited = false;
        while written < requested {
            let at = self.time_of(now, written);
            waited = (self.feed.as_ref()).is_some_and(|feed| feed.starving.waits());
            // The frame before its marker: a decoder writes a marker before
            // the frames past it, so a frame seen here has its marker seen.
            let avail = (self.feed.as_ref()).map_or(0, |feed| feed.ring.slots() / channels);
            self.cross(at);
            #[cfg(test)]
            if let Some(meanwhile) = self.meanwhile.take() {
                meanwhile();
            }
            // Paused, a span is never begun: what is left of a fade out
            // goes no further than the span heard.
            if self.target <= 0.0 && !self.began {
                self.gain = 0.0;
            }
            let silent = self.gain <= 0.0 && self.target <= 0.0;
            let Some(feed) = self
                .feed
                .as_mut()
                .filter(|_| avail > 0 && !silent && !self.cut)
            else {
                break;
            };
            // Steady-state bulk fast path: read all available frames up to the
            // next gapless marker in one lock-free ring chunk.
            let steady = self.began
                && !self.hard_start
                && self.outgoing == 0
                && self.gain == self.target
                && self.volume == self.volume_target
                && self.gain > 0.0;
            if steady {
                let until_marker = feed.markers.peek().map_or(usize::MAX, |marker| {
                    usize::try_from(marker.at.saturating_sub(self.read)).unwrap_or(usize::MAX)
                });
                // A marker arriving after `self.cross(at)` is handled on the next loop iteration.
                if until_marker == 0 {
                    continue;
                }
                let bulk = (requested - written).min(avail).min(until_marker);
                let Ok(chunk) = feed.ring.read_chunk(bulk * channels) else {
                    break;
                };
                let scale = self.gain * self.volume;
                let (first, second) = chunk.as_slices();
                if let Some(dest) = out.get_mut(written * channels..(written + bulk) * channels) {
                    let (into_first, into_second) = dest.split_at_mut(first.len());
                    for (slot, &sample) in into_first.iter_mut().zip(first) {
                        *slot = (sample * scale).clamp(-1.0, 1.0);
                    }
                    for (slot, &sample) in into_second.iter_mut().zip(second) {
                        *slot = (sample * scale).clamp(-1.0, 1.0);
                    }
                }
                chunk.commit_all();
                written += bulk;
                self.last = self.time_of(now, written);
                self.read += bulk as u64;
                self.consumed += bulk as u64;
                continue;
            }
            let Ok(chunk) = feed.ring.read_chunk(channels) else {
                break;
            };
            // A track played from its beginning starts at full gain, from
            // its first frame.
            if self.hard_start {
                self.hard_start = false;
                self.gain = self.target;
            }
            let scale = self.gain * self.volume;
            let (first, second) = chunk.as_slices();
            if let Some(frame) = out.get_mut(written * channels..(written + 1) * channels) {
                for (slot, &sample) in frame.iter_mut().zip(first.iter().chain(second)) {
                    // Nothing goes over full scale. A sample within it, as
                    // every decoded one is, passes unchanged.
                    *slot = (sample * scale).clamp(-1.0, 1.0);
                }
            }
            chunk.commit_all();
            if !self.began {
                self.began = true;
                let (span, at) = (self.span, self.seamless.unwrap_or(at));
                self.say(Event::Began { span, at });
            }
            written += 1;
            self.last = self.time_of(now, written);
            self.read += 1;
            self.consumed += 1;
            let replacing = self.outgoing > 0;
            if replacing {
                self.gain -= self.gain / self.outgoing as f32;
                self.outgoing -= 1;
            } else if self.gain < self.target {
                self.gain = (self.gain + self.step).min(self.target);
            } else if self.gain > self.target {
                self.gain = (self.gain - self.fade_step()).max(self.target);
            }
            if self.volume < self.volume_target {
                self.volume = (self.volume + self.step).min(self.volume_target);
            } else if self.volume > self.volume_target {
                self.volume = (self.volume - self.step).max(self.volume_target);
            }
            if replacing && self.outgoing == 0 {
                // End and count the outgoing span before crossing any marker.
                // The incoming span can start in this same callback buffer.
                self.take_messages(self.last, None);
            }
        }
        if !self.ended
            && let Some(feed) = &self.feed
        {
            feed.starving.set_taken(self.read);
        }
        let at = self.time_of(now, written);
        // A track that ends where this buffer does ends into the next now.
        self.cross(at);
        if let Some(rest) = out.get_mut(written * channels..)
            && !rest.is_empty()
        {
            rest.fill(0.0);
            self.seamless = None;
        }
        self.settle(at);
        self.check_gap = self.began && !self.ended && self.target > 0.0;
        let starved = written < requested
            && self.check_gap
            && !waited
            && self
                .feed
                .as_ref()
                .is_some_and(|feed| !feed.ring.is_abandoned() && !feed.starving.waits());
        let missing = if starved { requested - written } else { 0 };
        let late = late && (written > 0 || starved);
        let late_info = late.then(|| LateCallback {
            gap_ns: gap,
            prev_requested_frames: prev_requested,
            requested_frames: requested as u64,
            interval_ns,
            render_ns: (self.clock)().saturating_sub(now),
        });
        let (ring_capacity, ring_fill) = self.feed.as_ref().map_or((0, 0), |feed| {
            (
                (feed.ring.buffer().capacity() / self.channels) as u64,
                (feed.ring.slots() / self.channels) as u64,
            )
        });
        self.shared.set_ring_frames(ring_capacity, ring_fill);
        self.shared.publish(
            self.span,
            self.consumed,
            self.last,
            (missing, at),
            late_info,
        );
        written
    }

    /// At the end of a ring its decoder has let go of, a track joined there
    /// with nothing in the ring is reached all the same, and the last one's
    /// audio has run out; so has the track in hand where the ring is cut.
    fn settle(&mut self, at: u64) {
        let Some(feed) = &self.feed else {
            return;
        };
        // Abandoned first: a ring its decoder has let go of gets no more.
        let ran_out = feed.ring.is_abandoned() && feed.ring.slots() < self.channels;
        if !ran_out && !self.cut {
            return;
        }
        if ran_out {
            // Nothing more comes: a track joined where it ran out is reached.
            self.read = u64::MAX;
            self.cross(at);
        }
        let ended = if self.last == NOT_YET { at } else { self.last };
        self.end(ended, End::Drained);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Draws;

    /// A callback at a rate of 1000, on a clock that moves as a device
    /// plays its buffers.
    struct Rig {
        callback: Callback,
        control: Producer<Message>,
        events: Consumer<Event>,
        shared: Arc<Shared>,
        channels: usize,
    }

    thread_local! {
        static CLOCK: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
    }

    fn clock() -> u64 {
        CLOCK.with(std::cell::Cell::get)
    }

    impl Rig {
        fn new(channels: usize) -> Self {
            Self::with_host(channels, HostAudio::unmanaged())
        }

        fn with_host(channels: usize, host: HostAudio) -> Self {
            Self::with_rate_and_host(1000, channels, host)
        }

        fn with_rate_and_host(rate: u32, channels: usize, host: HostAudio) -> Self {
            let (control, inbox) = rtrb::RingBuffer::new(64);
            let (retired, _) = rtrb::RingBuffer::new(64);
            let (said, events) = rtrb::RingBuffer::new(EVENTS);
            let shared = Arc::new(Shared::with_host(host));
            let mut callback =
                Callback::new(inbox, retired, said, Arc::clone(&shared), rate, channels);
            callback.clock = clock;
            CLOCK.with(|now| now.set(1));
            Self {
                callback,
                control,
                events,
                shared,
                channels,
            }
        }

        /// The device plays a buffer: its time passes.
        fn render(&mut self, out: &mut [f32]) -> usize {
            let written = self.callback.render(out);
            self.wait(out.len() / self.channels);
            written
        }

        fn wait(&mut self, ms: usize) {
            self.wait_ns(ms as u64 * 1_000_000);
        }

        fn wait_ns(&mut self, ns: u64) {
            CLOCK.with(|now| now.set(now.get() + ns));
        }

        fn send(&mut self, message: Message) {
            assert!(self.control.push(message).is_ok());
        }

        fn install(&mut self, span: u64, feed: Feed, fade_in: bool) {
            self.send(Message::Install {
                span,
                feed,
                fade_in,
            });
        }

        fn said(&mut self) -> Vec<Event> {
            std::iter::from_fn(|| self.events.pop().ok()).collect()
        }
    }

    /// A feed of `samples`, with these markers, the first of them offered,
    /// and its producer.
    fn feed(samples: &[f32], markers: &[Marker]) -> (Feed, Producer<f32>) {
        let (mut producer, ring) = rtrb::RingBuffer::new(samples.len().max(1) + 64);
        for sample in samples {
            producer.push(*sample).unwrap();
        }
        let (mut marks, markers_ring) = rtrb::RingBuffer::new(8);
        for marker in markers {
            marks.push(*marker).unwrap();
        }
        let gate = Arc::new(Gate::default());
        if let Some(first) = markers.first() {
            gate.open(first.span);
        }
        let feed = Feed {
            ring,
            markers: markers_ring,
            gate,
            starving: Arc::default(),
        };
        (feed, producer)
    }

    #[test]
    fn a_track_let_go_before_the_output_reaches_it_is_never_heard_and_the_one_before_ends_whole() {
        let mut rig = Rig::new(1);
        // Seven frames of one track, then five of the next, both decoded.
        let samples = [0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.9, 0.9, 0.9, 0.9, 0.9];
        let (ring, _producer) = feed(&samples, &[Marker { at: 7, span: 4 }]);
        let gate = Arc::clone(&ring.gate);
        rig.install(3, ring, false);
        rig.send(Message::Play(0));
        let mut out = [0.0; 5];
        assert_eq!(rig.render(&mut out), 5);
        // Let go with the output two frames short of it.
        assert!(gate.close(4));
        assert_eq!(rig.render(&mut out), 2);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 0);
        assert_eq!(out, [0.1, 0.1, 0.0, 0.0, 0.0]);
        assert_eq!(rig.render(&mut out), 0);
        let said = rig.said();
        assert_eq!(ended(&said), [(3, 7, End::Drained)]);
        assert!(
            !said
                .iter()
                .any(|event| matches!(event, Event::Began { span: 4, .. }))
        );
        // Once the output has run into a track, it can no longer be let go.
        let (ring, _producer) = feed(&samples, &[Marker { at: 7, span: 6 }]);
        let gate = Arc::clone(&ring.gate);
        rig.install(5, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 8]), 8);
        assert!(!gate.close(6));
    }

    /// Seven frames of span 3 in a ring, with `next` queued after them and
    /// nothing of it written yet: its decoder is about to write the marker,
    /// then its frames.
    fn about_to_join(next: u64) -> (Feed, Producer<f32>, Producer<Marker>, Arc<Gate>) {
        let (mut producer, ring) = rtrb::RingBuffer::new(64);
        for _ in 0..7 {
            producer.push(0.1).unwrap();
        }
        let (marks, markers) = rtrb::RingBuffer::new(4);
        let gate = Arc::new(Gate::default());
        gate.open(next);
        let feed = Feed {
            ring,
            markers,
            gate: Arc::clone(&gate),
            starving: Arc::default(),
        };
        (feed, producer, marks, gate)
    }

    #[test]
    fn a_track_written_just_after_the_callback_looks_for_its_marker_is_never_heard_once_let_go() {
        let mut rig = Rig::new(1);
        let (ring, mut producer, mut marks, gate) = about_to_join(4);
        rig.install(3, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 7]), 7);
        assert!(gate.close(4));
        rig.callback.meanwhile = Some(Box::new(move || {
            marks.push(Marker { at: 7, span: 4 }).unwrap();
            producer.push(0.9).unwrap();
        }));
        let mut out = [0.0; 2];
        assert_eq!(rig.render(&mut out), 0);
        assert_eq!(rig.render(&mut out), 0);
        assert_eq!(out, [0.0; 2]);
        let said = rig.said();
        assert_eq!(ended(&said), [(3, 7, End::Drained)]);
        assert!(
            !said
                .iter()
                .any(|event| matches!(event, Event::Began { span: 4, .. }))
        );

        // Not let go, that frame is the next track's, and joins to the frame.
        let (ring, mut producer, mut marks, _gate) = about_to_join(6);
        rig.install(5, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 7]), 7);
        rig.callback.meanwhile = Some(Box::new(move || {
            marks.push(Marker { at: 7, span: 6 }).unwrap();
            producer.push(0.9).unwrap();
        }));
        rig.render(&mut out);
        assert_eq!(rig.render(&mut out), 1);
        assert_eq!(out, [0.9, 0.0]);
        // Its decoder let the ring go after that frame.
        assert_eq!(
            ended(&rig.said()),
            [(5, 7, End::Joined { next: 6 }), (6, 1, End::Drained)]
        );
    }

    #[test]
    fn a_track_let_go_is_never_heard_however_its_decoder_races_the_callback() {
        const RACES: usize = 50_000;
        type Job = (Producer<f32>, Producer<Marker>, Arc<AtomicBool>);
        let (jobs, work) = std::sync::mpsc::sync_channel::<Job>(64);
        let decoder = std::thread::Builder::new()
            .spawn(move || {
                while let Ok((mut producer, mut marks, done)) = work.recv() {
                    marks.push(Marker { at: 7, span: 4 }).unwrap();
                    producer.push(0.9).unwrap();
                    done.store(true, Ordering::Release);
                }
            })
            .unwrap();
        let mut rig = Rig::new(1);
        let mut wrong = 0;
        for _ in 0..RACES {
            let (ring, producer, marks, gate) = about_to_join(4);
            rig.install(3, ring, false);
            rig.send(Message::Play(0));
            rig.render(&mut [0.0; 7]);
            assert!(gate.close(4));
            let done = Arc::new(AtomicBool::new(false));
            jobs.send((producer, marks, Arc::clone(&done))).unwrap();
            let mut heard = false;
            loop {
                let written = done.load(Ordering::Acquire);
                let mut out = [0.0];
                rig.render(&mut out);
                heard |= out[0] != 0.0;
                if written {
                    break;
                }
            }
            if heard || ended(&rig.said()) != [(3, 7, End::Drained)] {
                wrong += 1;
            }
        }
        drop(jobs);
        decoder.join().unwrap();
        assert_eq!(wrong, 0, "{wrong} of {RACES} races");
    }

    #[test]
    fn underruns_count_missing_frames_after_playback_begins() {
        let mut rig = Rig::new(2);
        let (ring, mut producer) = feed(&[], &[]);
        rig.install(7, ring, false);
        rig.send(Message::Play(0));
        let mut out = [1.0; 8];
        assert_eq!(rig.render(&mut out), 0);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 0);
        producer.push(0.5).unwrap();
        producer.push(0.5).unwrap();
        assert_eq!(rig.render(&mut out), 1);
        assert_eq!(out, [0.5, 0.5, 0., 0., 0., 0., 0., 0.]);
        assert_eq!(
            rig.shared.last_underrun_ns.load(Ordering::Relaxed),
            5_000_001
        );
        assert_eq!(rig.render(&mut out), 0);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 2);
        assert_eq!(rig.shared.underrun_frames.load(Ordering::Relaxed), 7);
        rig.send(Message::Pause);
        rig.render(&mut out);
        drop(producer);
        rig.send(Message::Play(0));
        rig.render(&mut out);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_ring_dry_for_want_of_what_is_still_arriving_is_no_underrun() {
        let mut rig = Rig::new(1);
        let (feed, mut producer) = feed(&[0.5; 4], &[]);
        let starving = Arc::clone(&feed.starving);
        rig.install(1, feed, false);
        rig.send(Message::Play(0));
        rig.render(&mut [0.0; 4]);
        starving.starves(None);
        rig.render(&mut [0.0; 5]);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 0);
        // What came is played on, and the ring run dry after it is one.
        producer.push(0.5).unwrap();
        starving.fed();
        rig.render(&mut [0.0; 1]);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 0);
        rig.render(&mut [0.0; 5]);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_ring_filled_just_after_it_was_found_dry_for_want_of_more_is_no_underrun() {
        let mut rig = Rig::new(1);
        let (feed, mut producer) = feed(&[0.5; 4], &[]);
        let starving = Arc::clone(&feed.starving);
        rig.install(1, feed, false);
        rig.send(Message::Play(0));
        rig.render(&mut [0.0; 4]);
        starving.starves(None);
        // The decoder hands over what came once the ring has been looked at.
        rig.callback.meanwhile = Some(Box::new(move || {
            producer.push(0.5).unwrap();
            starving.fed();
            std::mem::forget(producer);
        }));
        assert_eq!(rig.render(&mut [0.0; 5]), 0);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 0);
        // Dry again with no wait, it is one.
        assert_eq!(rig.render(&mut [0.0; 5]), 1);
        assert_eq!(rig.shared.underruns.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn gaps_exclude_the_buffer_duration_startup_and_resume() {
        let mut rig = Rig::new(1);
        let (ring, _producer) = feed(&[0.5; 256], &[]);
        rig.install(7, ring, false);
        rig.render(&mut [0.; 32]);
        rig.wait(500);
        rig.send(Message::Play(0));
        rig.render(&mut [0.; 32]);
        rig.wait(20);
        rig.render(&mut [0.; 32]);
        rig.wait(21);
        rig.render(&mut [0.; 32]);
        rig.send(Message::Pause);
        rig.render(&mut [0.; 32]);
        rig.wait(500);
        rig.send(Message::Play(0));
        rig.render(&mut [0.; 32]);
        assert_eq!(rig.shared.late_callbacks.load(Ordering::Relaxed), 1);
        assert_eq!(
            rig.shared.last_callback_gap_ns.load(Ordering::Relaxed),
            21_000_000
        );
    }

    #[test]
    fn a_decoder_closing_between_callbacks_is_a_drain() {
        let mut rig = Rig::new(1);
        let (ring, producer) = feed(&[0.5], &[]);
        rig.install(7, ring, false);
        rig.send(Message::Play(0));
        rig.render(&mut [0.; 1]);
        drop(producer);
        rig.wait(100);
        rig.render(&mut [0.; 2]);
        assert_eq!(
            rig.shared.glitches(),
            super::super::CallbackGlitches::default()
        );
    }

    #[test]
    fn counts_every_event_a_full_queue_refuses() {
        let mut rig = Rig::new(1);
        let (said, mut received) = rtrb::RingBuffer::new(1);
        rig.callback.events = said;
        let (ring, producer) = feed(&[0.5], &[]);
        drop(producer);
        rig.install(7, ring, false);
        rig.send(Message::Play(0));
        rig.render(&mut [0.; 2]);
        assert!(matches!(received.pop(), Ok(Event::Began { .. })));
        assert_eq!(rig.shared.dropped_events.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn polling_reports_deltas_and_flushes_pending_glitches_at_close() {
        use super::super::{AudioDiagnostic, AudioRenderer, Output, Report};
        use std::cell::RefCell;
        use std::time::Duration;
        thread_local! {
            static REPORTS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
        }
        let mut output = AudioRenderer::open(Output::Null { speed: 1 }).unwrap();
        let mut rig = Rig::new(1);
        output.shared = Arc::clone(&rig.shared);
        output.report = Report::new(|report| {
            if let AudioDiagnostic::Callback {
                delta: glitches, ..
            } = report
            {
                REPORTS.with_borrow_mut(|reports| {
                    reports.push((glitches.underruns, glitches.underrun_frames))
                });
            }
        });
        let (ring, _producer) = feed(&[0.5], &[]);
        rig.install(7, ring, false);
        rig.send(Message::Play(0));
        let start = Instant::now();
        rig.render(&mut [0.; 3]);
        output.report_glitches(start, false);
        rig.render(&mut [0.; 4]);
        output.report_glitches(start + Duration::from_secs(1), false);
        rig.render(&mut [0.; 2]);
        output.report_glitches(start + Duration::from_secs(5), false);
        rig.render(&mut [0.; 1]);
        drop(output);
        assert_eq!(REPORTS.take(), [(1, 2), (2, 6), (1, 1)]);
    }

    fn ended(events: &[Event]) -> Vec<(u64, u64, End)> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Ended {
                    span, played, end, ..
                } => Some((*span, played.count(), end.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn frames_are_counted_as_they_are_handed_to_the_output_and_not_while_paused() {
        let mut rig = Rig::new(2);
        let (ring, producer) = feed(&[0.5; 40], &[]);
        rig.install(7, ring, true);
        let mut out = [1.0; 8];
        // Installed and not yet playing: silence, and nothing counted.
        assert_eq!(rig.render(&mut out), 0);
        assert_eq!(out, [0.0; 8]);
        assert_eq!(rig.shared.progress(), (7, 0));
        assert!(rig.said().is_empty());

        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut out), 4);
        assert_eq!(rig.shared.progress(), (7, 4));
        assert!(matches!(rig.said()[..], [Event::Began { span: 7, .. }]));
        // The fade in starts from silence.
        assert_eq!(out[0], 0.0);
        assert!(out[6] > 0.0);

        // The producer finishes: the ring drains and the span says so, once.
        drop(producer);
        for _ in 0..6 {
            rig.render(&mut out);
        }
        assert_eq!(ended(&rig.said()), [(7, 20, End::Drained)]);
    }

    #[test]
    fn a_track_played_from_its_beginning_starts_at_full_gain_and_samples_go_through_unchanged() {
        let mut rig = Rig::new(1);
        let samples: Vec<f32> = (0..30).map(|at| at as f32 / 64.0 - 0.2).collect();
        let (ring, _producer) = feed(&samples, &[]);
        rig.install(1, ring, false);
        rig.send(Message::Play(0));
        let mut out = [0.0; 30];
        assert_eq!(rig.render(&mut out), 30);
        assert_eq!(out.to_vec(), samples);
    }

    #[test]
    fn a_span_replaced_ends_with_its_own_count_and_one_joined_in_its_ring_never_reached_too() {
        let mut rig = Rig::new(1);
        let (ring, _producer) = feed(&[0.25; 30], &[Marker { at: 25, span: 2 }]);
        rig.install(1, ring, true);
        rig.send(Message::Play(0));
        let mut out = [0.0; 10];
        rig.render(&mut out);
        rig.render(&mut out);
        let (next, _next_producer) = feed(&[], &[]);
        rig.install(3, next, true);
        rig.render(&mut out);
        assert_eq!(
            ended(&rig.said()),
            [(1, 25, End::Replaced), (2, 0, End::Replaced)]
        );
        assert_eq!(rig.shared.progress(), (3, 0));
    }

    #[test]
    fn a_joined_track_starts_at_its_marker_to_the_frame_with_no_fade_and_no_gap() {
        let mut rig = Rig::new(1);
        // Seven frames of one track, then five of the next, in one ring.
        let samples = [0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.9, 0.9, 0.9, 0.9, 0.9];
        let (ring, producer) = feed(&samples, &[Marker { at: 7, span: 4 }]);
        rig.install(3, ring, false);
        rig.send(Message::Play(0));
        drop(producer);
        let mut out = [0.0; 5];
        assert_eq!(rig.render(&mut out), 5);
        assert_eq!(rig.render(&mut out), 5);
        // The join fell in this buffer: the first track ended on 7 frames,
        // and the next began where it ended.
        assert_eq!(out, [0.1, 0.1, 0.9, 0.9, 0.9]);
        let said = rig.said();
        assert_eq!(ended(&said), [(3, 7, End::Joined { next: 4 })]);
        let (joined, began) = match said[..] {
            [
                _,
                Event::Ended { at: joined, .. },
                Event::Began { span: 4, at: began },
            ] => (joined, began),
            _ => panic!("{said:?}"),
        };
        assert_eq!(joined, began);
        assert_eq!(rig.shared.progress(), (4, 3));
        assert_eq!(rig.render(&mut out), 2);
        assert_eq!(ended(&rig.said()), [(4, 5, End::Drained)]);
    }

    #[test]
    fn a_track_that_ends_with_the_buffer_begins_the_next_where_it_ended() {
        let mut rig = Rig::new(1);
        let (ring, _producer) = feed(&[0.5; 8], &[Marker { at: 4, span: 9 }]);
        rig.install(8, ring, false);
        rig.send(Message::Play(0));
        rig.render(&mut [0.0; 4]);
        rig.wait(5);
        rig.render(&mut [0.0; 4]);
        let said = rig.said();
        let [
            Event::Began { .. },
            Event::Ended { at: ended, .. },
            Event::Began { span: 9, at: began },
        ] = said[..]
        else {
            panic!("{said:?}");
        };
        // Nothing but its frames went out between them: no gap, whatever
        // the callback's own timing.
        assert_eq!(ended, began);
    }

    #[test]
    fn a_join_reached_as_a_pause_fades_out_ends_there_and_the_next_begins_when_play_resumes() {
        let mut rig = Rig::new(1);
        let (ring, _producer) = feed(&[0.1; 100], &[Marker { at: 40, span: 2 }]);
        rig.install(1, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 20]), 20);
        // The fade out takes the last twenty frames before the join.
        rig.send(Message::Pause);
        assert_eq!(rig.render(&mut [0.0; 20]), 20);
        assert_eq!(rig.render(&mut [0.0; 20]), 0);
        let said = rig.said();
        let Event::Ended { at: joined, .. } = said[1] else {
            panic!("{said:?}");
        };
        assert_eq!(ended(&said), [(1, 40, End::Joined { next: 2 })]);
        rig.wait(5);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 20]), 20);
        let [Event::Began { span: 2, at: began }] = rig.said()[..] else {
            panic!("the next began once");
        };
        assert!(began >= joined + 5_000_000, "{joined} {began}");
    }

    #[test]
    fn a_pause_just_before_a_join_fades_out_by_it_and_the_next_waits_for_play() {
        let mut rig = Rig::new(1);
        let (ring, _producer) = feed(&[0.5; 100], &[Marker { at: 40, span: 2 }]);
        rig.install(1, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 30]), 30);
        // Ten frames before the join: too few for the whole fade.
        rig.send(Message::Pause);
        let mut out = [1.0; 20];
        assert_eq!(rig.render(&mut out), 10);
        // It fades all the way out over those ten, and nothing of the next
        // track is heard.
        assert!(out[0] > 0.45, "{out:?}");
        assert!(
            out[..10].windows(2).all(|pair| pair[1] < pair[0]),
            "{out:?}"
        );
        assert!(out[9] <= 0.05, "{out:?}");
        assert_eq!(out[10..], [0.0; 10]);
        let said = rig.said();
        assert_eq!(ended(&said), [(1, 40, End::Joined { next: 2 })]);
        assert!(
            !said
                .iter()
                .any(|event| matches!(event, Event::Began { span: 2, .. })),
            "{said:?}"
        );
        assert_eq!(rig.render(&mut [0.0; 20]), 0);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 20]), 20);
        assert!(matches!(rig.said()[..], [Event::Began { span: 2, .. }]));
    }

    #[test]
    fn a_track_joined_after_a_pause_began_is_never_begun_while_paused() {
        let mut rig = Rig::new(1);
        // Its marker comes late, once the fade has half gone, as from a
        // decoder that fell behind.
        let (ring, mut producer, mut marks, _gate) = about_to_join(2);
        for _ in 0..33 {
            producer.push(0.1).unwrap();
        }
        rig.install(1, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 30]), 30);
        rig.send(Message::Pause);
        assert_eq!(rig.render(&mut [0.0; 10]), 10);
        marks.push(Marker { at: 40, span: 2 }).unwrap();
        for _ in 0..20 {
            producer.push(0.9).unwrap();
        }
        let mut out = [1.0; 20];
        assert_eq!(rig.render(&mut out), 0);
        assert_eq!(out, [0.0; 20]);
        // Or the join is the first frame of the buffer after the pause.
        let (ring, _producer) = feed(&[0.5; 100], &[Marker { at: 40, span: 4 }]);
        rig.install(3, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 40]), 40);
        rig.send(Message::Pause);
        assert_eq!(rig.render(&mut out), 0);
        let said = rig.said();
        assert!(
            !said
                .iter()
                .any(|event| matches!(event, Event::Began { span: 2 | 4, .. })),
            "{said:?}"
        );
        assert_eq!(
            ended(&said),
            [
                (1, 40, End::Joined { next: 2 }),
                (2, 0, End::Replaced),
                (3, 40, End::Joined { next: 4 })
            ]
        );
        // Played again, the next begins from its first frame.
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 20]), 20);
        assert!(matches!(rig.said()[..], [Event::Began { span: 4, .. }]));
        assert_eq!(rig.shared.progress(), (4, 20));
    }

    #[test]
    fn a_pause_before_a_track_from_its_beginning_is_heard_hands_nothing_over() {
        let mut rig = Rig::new(1);
        // Its decoder has nothing in the ring yet when play and pause come.
        let (ring, mut producer) = feed(&[], &[]);
        rig.install(1, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 5]), 0);
        rig.send(Message::Pause);
        for _ in 0..50 {
            producer.push(0.5).unwrap();
        }
        let mut out = [1.0; 20];
        assert_eq!(rig.render(&mut out), 0);
        assert_eq!(out, [0.0; 20]);
        // Or both come before the output's next buffer.
        let (ring, _producer) = feed(&[0.5; 50], &[]);
        rig.install(2, ring, false);
        rig.send(Message::Play(0));
        rig.send(Message::Pause);
        assert_eq!(rig.render(&mut out), 0);
        assert!(
            rig.said()
                .iter()
                .all(|event| !matches!(event, Event::Began { .. }))
        );
        // Played, each starts at full gain from its first frame.
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut out), 20);
        assert_eq!(out, [0.5; 20]);
    }

    #[test]
    fn volume_curves_hit_exact_endpoints_and_scale_perceptually() {
        for curve in [VolumeCurve::Cubic, VolumeCurve::Log] {
            assert_eq!(curve.gain(0.0), 0.0);
            assert_eq!(curve.gain(-0.5), 0.0);
            assert_eq!(curve.gain(f32::NAN), 0.0);
            assert_eq!(curve.gain(1.0), 1.0);
            assert_eq!(curve.gain(1.5), 1.0);

            // Strictly monotonic across 0..=1.
            let mut previous = 0.0_f32;
            for step in 1..=100 {
                let gain = curve.gain(step as f32 / 100.0);
                assert!(
                    gain > previous,
                    "{curve:?} step {step}: {gain} <= {previous}"
                );
                previous = gain;
            }
            assert_eq!(previous, 1.0);
        }

        // Cubic: v^3 (-18.06 dB at 50%, -60 dB at 10%).
        assert_eq!(VolumeCurve::Cubic.gain(0.5), 0.125);
        assert!((20.0 * VolumeCurve::Cubic.gain(0.1).log10() - (-60.0)).abs() < 1e-4);

        // Log: 60 dB exponential taper (-3 dB per 5% step above 0.1), continuous
        // linear toe from 0.1 down to exact silence.
        for (level, expected_db) in [
            (0.95, -3.0),
            (0.75, -15.0),
            (0.50, -30.0),
            (0.25, -45.0),
            (0.10, -54.0),
        ] {
            let db = 20.0 * VolumeCurve::Log.gain(level).log10();
            assert!(
                (db - expected_db).abs() < 1e-3,
                "log at {level}: got {db} dB, want {expected_db} dB"
            );
        }
        // Linear toe below 0.1: halfway to zero is exact half amplitude (-6.02 dB).
        assert_eq!(
            VolumeCurve::Log.gain(0.05),
            VolumeCurve::Log.gain(0.10) * 0.5
        );
        // Continuous across the 0.1 toe boundary.
        let below = VolumeCurve::Log.gain(0.0999);
        let at_toe = VolumeCurve::Log.gain(0.1);
        assert!(below < at_toe && (at_toe - below) / at_toe < 0.002);
    }

    #[test]
    fn a_volume_set_after_play_and_before_the_first_frame_is_where_that_frame_starts() {
        // Set with play, or once the output has found nothing yet to play.
        for later in [false, true] {
            let mut rig = Rig::new(1);
            let (ring, mut producer) = feed(&[], &[]);
            rig.install(1, ring, false);
            rig.send(Message::Play(0));
            if !later {
                rig.send(Message::Volume(0.5));
            }
            assert_eq!(rig.render(&mut [0.0; 5]), 0);
            if later {
                rig.send(Message::Volume(0.5));
            }
            for _ in 0..20 {
                producer.push(1.0).unwrap();
            }
            let mut out = [0.0; 20];
            assert_eq!(rig.render(&mut out), 20);
            assert_eq!(out, [0.5; 20], "later: {later}");
        }
    }

    #[test]
    fn the_volume_ramps_to_where_it_is_set_and_scales_every_sample() {
        let mut rig = Rig::new(1);
        let (ring, _producer) = feed(&[1.0; 200], &[]);
        rig.install(1, ring, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 5]), 5);
        rig.send(Message::Volume(0.5));
        let mut out = [0.0; 40];
        rig.render(&mut out);
        // Twenty frames of ramp at a rate of 1000, no step bigger than one
        // twentieth, and then the new level.
        assert!(out[0] > 0.9);
        assert!(
            out.windows(2)
                .all(|pair| (pair[0] - pair[1]).abs() <= 0.051)
        );
        assert_eq!(out[39], 0.5);
    }

    #[test]
    fn seek_and_clear_fade_the_outgoing_span_before_replacing_it() {
        for seek in [false, true] {
            let mut rig = Rig::new(2);
            let (old, _writer) = feed(&[0.8; 100], &[]);
            let (new, _next_writer) = feed(&[-0.8; 100], &[]);
            rig.install(1, old, false);
            rig.send(Message::Play(0));
            rig.render(&mut [0.0; 8]);
            if seek {
                rig.install(2, new, true);
            } else {
                rig.send(Message::Clear);
            }

            // The fade spans callbacks and ends part-way through the second.
            let mut out = [0.0; 52];
            rig.render(&mut out[..14]);
            assert_eq!(rig.shared.progress(), (1, 11));
            rig.render(&mut out[14..]);
            for (i, frame) in out.as_chunks::<2>().0.iter().enumerate() {
                let expected = if i < 20 {
                    0.8 * (20 - i) as f32 / 20.0
                } else if seek {
                    -0.8 * (i - 20) as f32 / 20.0
                } else {
                    0.0
                };
                assert!((frame[0] - expected).abs() < 1e-6, "frame {i}: {frame:?}");
                assert_eq!(frame[0], frame[1]);
            }
            assert_eq!(ended(&rig.said()), [(1, 24, End::Replaced)]);
            assert_eq!(rig.shared.progress(), if seek { (2, 6) } else { (0, 0) });
        }
    }

    #[test]
    fn a_pause_fades_out_and_then_holds_the_rest_of_the_ring() {
        let mut rig = Rig::new(1);
        let (ring, _producer) = feed(&[1.0; 200], &[]);
        rig.install(1, ring, true);
        rig.send(Message::Play(0));
        let mut out = [0.0; 40];
        rig.render(&mut out);
        assert_eq!(out[39], 1.0);
        rig.send(Message::Pause);
        rig.render(&mut out);
        // Twenty frames of fade at a rate of 1000, then nothing.
        assert_eq!(rig.shared.progress(), (1, 40 + 20));
        assert_eq!(out[39], 0.0);
        rig.render(&mut out);
        assert_eq!(rig.shared.progress(), (1, 60));
    }

    /// One ring of a few joined tracks as a decoder writes it, its marks
    /// written up to `lead` frames before the frames they mark, as the
    /// resampler can. A track is taken, and marked, only once the renderer
    /// has offered it through the gate; a decoder slower than the renderer
    /// waits for it.
    struct Written {
        producer: Option<Producer<f32>>,
        marks: Producer<Marker>,
        gate: Arc<Gate>,
        /// Where each joined track begins, and its span.
        edges: Vec<(u64, u64)>,
        /// How many have been offered, and marked.
        opened: usize,
        marked: usize,
        /// The track let go, after which nothing more is offered.
        cancelled: Option<u64>,
        lead: u64,
        done: u64,
        total: u64,
    }

    impl Written {
        /// Writes up to `frames` more, and lets the ring go, when all are
        /// in, if `finish` says so. A span marked reaches the callback.
        fn write(&mut self, frames: u64, channels: usize, finish: bool, reached: &mut Vec<u64>) {
            let Some(producer) = &mut self.producer else {
                return;
            };
            let mut left = frames;
            loop {
                while let Some(&(at, span)) = self.edges.get(self.marked) {
                    if at > self.done + self.lead || self.marked >= self.opened {
                        break;
                    }
                    self.marks.push(Marker { at, span }).unwrap();
                    self.marked += 1;
                    reached.push(span);
                }
                let waiting = self.cancelled.is_none()
                    && self.marked >= self.opened
                    && self
                        .edges
                        .get(self.marked)
                        .is_some_and(|(at, _)| *at <= self.done);
                if left == 0 || waiting || self.done == self.total || producer.slots() < channels {
                    break;
                }
                for _ in 0..channels {
                    producer.push(0.5).unwrap();
                }
                self.done += 1;
                left -= 1;
            }
            if finish && self.done == self.total && self.marked == self.edges.len() {
                self.producer = None;
            }
        }

        /// What the renderer does between callbacks: offers the next track
        /// once the one before has been run into, or now and then lets the
        /// one offered go. The track let go, if it was.
        fn offer(&mut self, draws: &mut Draws) -> Option<u64> {
            if self.cancelled.is_some() {
                return None;
            }
            let crossed = self.opened == 0 || self.gate.0.load(Ordering::SeqCst) == CROSSED;
            if crossed && let Some(&(_, span)) = self.edges.get(self.opened) {
                self.gate.open(span);
                self.opened += 1;
            } else if !crossed
                && draws.below(6) == 0
                && let Some(&(_, span)) = self.edges.get(self.opened - 1)
                && self.gate.close(span)
            {
                self.cancelled = Some(span);
            }
            self.cancelled
        }
    }

    #[test]
    fn whatever_the_messages_markers_and_tracks_let_go_every_span_ends_once_in_order_and_the_counts_add_up()
     {
        for seed in 1..=400 {
            let mut draws = Draws::seeded(seed);
            let channels = usize::try_from(draws.below(2)).unwrap() + 1;
            let mut rig = Rig::new(channels);
            let (mut next_span, mut handed) = (1_u64, 0_u64);
            let mut ring: Option<Written> = None;
            let mut lengths = std::collections::HashMap::new();
            let (mut reached, mut cancelled) = (Vec::new(), Vec::new());
            for _ in 0..80 {
                match draws.below(10) {
                    0 | 1 => {
                        let mut edges = Vec::new();
                        let mut total = 0;
                        let first = next_span;
                        for joined in 0..draws.below(3) + 1 {
                            let length = draws.below(40);
                            if joined > 0 {
                                edges.push((total, next_span));
                            }
                            lengths.insert(next_span, length);
                            total += length;
                            next_span += 1;
                        }
                        let (producer, feed) = rtrb::RingBuffer::new(64 * channels);
                        let (marks, markers) = rtrb::RingBuffer::new(8);
                        let gate = Arc::new(Gate::default());
                        let feed = Feed {
                            ring: feed,
                            markers,
                            gate: Arc::clone(&gate),
                            starving: Arc::default(),
                        };
                        rig.install(first, feed, draws.below(2) == 0);
                        reached.push(first);
                        ring = Some(Written {
                            producer: Some(producer),
                            marks,
                            gate,
                            edges,
                            opened: 0,
                            marked: 0,
                            cancelled: None,
                            lead: draws.below(20),
                            done: 0,
                            total,
                        });
                    }
                    2 => {
                        // The renderer stops a ring's decoder before it lets it go.
                        ring = None;
                        rig.send(Message::Clear);
                    }
                    3 => rig.send(Message::Play(0)),
                    4 => rig.send(Message::Pause),
                    5 => rig.send(Message::Volume(0.5)),
                    _ => {}
                }
                if let Some(ring) = &mut ring {
                    if let Some(span) = ring.offer(&mut draws)
                        && !cancelled.contains(&span)
                    {
                        cancelled.push(span);
                    }
                    ring.write(draws.below(30), channels, draws.below(3) == 0, &mut reached);
                }
                let frames = draws.below(25);
                let mut out = vec![0.0; usize::try_from(frames).unwrap() * channels];
                handed += rig.render(&mut out) as u64;
            }
            // Everything is let go at the end.
            rig.send(Message::Clear);
            handed += rig.render(&mut vec![0.0; 21 * channels]) as u64;
            let mut seen: std::collections::HashMap<u64, (bool, bool)> = Default::default();
            let (mut counted, mut last) = (0, 0);
            for event in rig.said() {
                let (span, at) = match event {
                    Event::Began { span, at } | Event::Ended { span, at, .. } => (span, at),
                    remote => panic!("seed {seed}: an output says {remote:?}"),
                };
                assert!(at >= last, "seed {seed}: time went back at {event:?}");
                last = at;
                let (began, ended) = seen.entry(span).or_default();
                assert!(!*ended, "seed {seed}: {event:?} after its span ended");
                match event {
                    Event::Began { .. } => {
                        assert!(!*began, "seed {seed}: span {span} began twice");
                        *began = true;
                    }
                    Event::Ended { played, end, .. } => {
                        let frames = played.count();
                        *ended = true;
                        counted += frames;
                        let whole = lengths[&span];
                        assert!(frames <= whole, "seed {seed}: {span} of {whole}");
                        if matches!(end, End::Joined { .. } | End::Drained) {
                            assert_eq!(frames, whole, "seed {seed}: {span} {end:?}");
                        }
                        assert_eq!(frames > 0, *began, "seed {seed}: span {span}");
                    }
                    _ => {}
                }
            }
            // Every span that reached the callback ended, but none let go
            // was heard or said anything; and the counts are what the output
            // was handed, to the frame.
            let mut ended: Vec<u64> = seen.keys().copied().collect();
            reached.retain(|span| !cancelled.contains(span));
            ended.sort_unstable();
            reached.sort_unstable();
            assert_eq!(ended, reached, "seed {seed}");
            assert!(seen.values().all(|(_, ended)| *ended), "seed {seed}");
            assert_eq!(counted, handed, "seed {seed}");
        }
    }

    #[test]
    fn steady_bulk_render_wraps_ring_clamps_samples_and_splits_at_gapless_marker() {
        let mut rig = Rig::new(2);
        // 8 stereo frames (16 samples) so writing after reading 5 frames wraps the ring.
        let (mut producer, ring) = rtrb::RingBuffer::new(16);
        let (mut marks, markers) = rtrb::RingBuffer::new(4);
        let gate = Arc::new(Gate::default());
        gate.open(2);
        let feed = Feed {
            ring,
            markers,
            gate,
            starving: Arc::new(Starving::default()),
        };
        for sample in [0.25_f32; 10] {
            producer.push(sample).unwrap();
        }
        rig.install(1, feed, false);
        rig.send(Message::Play(0));
        // Drain initial 5 frames so `began` is true, `gain == target`, and ring read index is 10.
        assert_eq!(rig.render(&mut [0.0; 10]), 5);
        assert_eq!(rig.said().len(), 1);

        // Push 4 frames for span 1 (wrapping at index 16 -> 0), marker at frame 9, then 2 frames
        // for span 2. Out-of-range samples sit on both sides of the ring wrap.
        let span1 = [1.5_f32, -1.5, 0.4, -0.4, 0.2, -0.2, 2.0, -2.0];
        let span2 = [0.6_f32, -0.6, -1.25, 1.25];
        for sample in span1 {
            producer.push(sample).unwrap();
        }
        marks.push(Marker { at: 9, span: 2 }).unwrap();
        for sample in span2 {
            producer.push(sample).unwrap();
        }

        let mut out = [0.0_f32; 12];
        assert_eq!(rig.render(&mut out), 6);
        assert_eq!(
            out,
            [
                1.0, -1.0, 0.4, -0.4, 0.2, -0.2, 1.0, -1.0, // span 1 (wrapped + clamped)
                0.6, -0.6, -1.0, 1.0, // span 2 after mid-buffer gapless cross
            ]
        );
        let events = rig.said();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            events[0],
            Event::Ended {
                span: 1,
                played: Played::Frames { count: 9, .. },
                end: End::Joined { next: 2 },
                ..
            }
        ));
        assert!(matches!(events[1], Event::Began { span: 2, .. }));
    }

    #[test]
    fn steady_bulk_render_handles_marker_arriving_after_cross() {
        let mut rig = Rig::new(1);
        let (mut producer, ring) = rtrb::RingBuffer::new(16);
        let (mut marks, markers) = rtrb::RingBuffer::new(4);
        let gate = Arc::new(Gate::default());
        gate.open(2);
        let feed = Feed {
            ring,
            markers,
            gate,
            starving: Arc::new(Starving::default()),
        };
        for sample in [0.25_f32; 4] {
            producer.push(sample).unwrap();
        }
        rig.install(1, feed, false);
        rig.send(Message::Play(0));
        assert_eq!(rig.render(&mut [0.0; 2]), 2);
        let _ = rig.said();

        // Simulate a marker at `self.read` (= 2) becoming visible after `cross(at)` runs.
        rig.callback.meanwhile = Some(Box::new(move || {
            marks.push(Marker { at: 2, span: 2 }).unwrap();
        }));
        let mut out = [0.0_f32; 2];
        assert_eq!(rig.render(&mut out), 2);
        assert_eq!(out, [0.25, 0.25]);
        let events = rig.said();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::Ended {
                span: 1,
                played: Played::Frames { count: 2, .. },
                end: End::Joined { next: 2 },
                ..
            }
        )));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Began { span: 2, .. }))
        );
    }

    #[test]
    fn host_non_resuming_hold_and_release_without_callback_emits_silence() {
        let host = HostAudio::new();
        let mut rig = Rig::with_host(1, host.clone());
        let (ring, _producer) = feed(&[0.5; 200], &[]);
        rig.install(1, ring, false);
        rig.send(Message::Play(host.generation()));
        let mut out = [0.0_f32; 50];
        assert_eq!(rig.render(&mut out), 50);
        assert!(out.iter().all(|sample| *sample == 0.5));

        // Hold, queue Pause, and release with zero callbacks in between:
        // `hard_cut` must suppress the normal 20 ms fade-out when callbacks return.
        host.hold();
        rig.send(Message::Pause);
        host.release();

        out.fill(1.0);
        assert_eq!(rig.render(&mut out), 0);
        assert!(out.iter().all(|sample| *sample == 0.0));
        assert_eq!(rig.shared.progress().1, 50);
    }

    #[test]
    fn host_held_clear_and_replacement_fade_do_not_wedge_callback() {
        let host = HostAudio::new();
        let mut rig = Rig::with_host(1, host.clone());
        let (first, _p1) = feed(&[0.5; 200], &[]);
        rig.install(1, first, false);
        rig.send(Message::Play(host.generation()));
        let mut out = [0.0_f32; 50];
        assert_eq!(rig.render(&mut out), 50);
        assert!(out.iter().all(|sample| *sample == 0.5));

        // Single-callback hold with a pending Clear must zero gain before
        // `take_messages` so `outgoing` does not arm and wedge later messages.
        host.hold();
        rig.send(Message::Clear);
        out.fill(1.0);
        assert_eq!(rig.render(&mut out), 0);
        assert!(out.iter().all(|sample| *sample == 0.0));
        assert_eq!(rig.callback.outgoing, 0);
        host.release();

        let (second, _p2) = feed(&[0.25; 200], &[]);
        rig.install(2, second, false);
        rig.send(Message::Play(host.generation()));
        assert_eq!(rig.render(&mut out), 50);
        assert!(out.iter().all(|sample| *sample == 0.25));
        assert_eq!(rig.shared.progress(), (2, 50));
    }

    #[test]
    fn host_held_callback_does_not_swallow_post_release_play() {
        let host = HostAudio::new();
        let mut rig = Rig::with_host(1, host.clone());
        let (ring, _producer) = feed(&[0.5; 200], &[]);
        rig.install(1, ring, false);
        rig.send(Message::Play(host.generation()));
        let mut out = [0.0_f32; 50];
        assert_eq!(rig.render(&mut out), 50);

        // Callback observes held generation `held_gen`, then release + Play
        // arrive before the held branch drains `inbox`.
        host.hold();
        let held_gen = host.generation();
        rig.send(Message::Pause);
        host.release();
        rig.send(Message::Play(host.generation()));

        out.fill(1.0);
        assert_eq!(rig.callback.render_held(held_gen, &mut out), 0);
        assert!(out.iter().all(|sample| *sample == 0.0));

        // The post-release Play remains queued and starts playback on the next
        // unheld callback.
        assert_eq!(rig.render(&mut out), 50);
        assert!(out.iter().any(|sample| *sample > 0.0));
        assert_eq!(rig.shared.progress().1, 100);
    }

    #[test]
    fn late_callback_records_buffer_period_and_render_timing() {
        let mut rig = Rig::new(1);
        let (ring, _producer) = feed(&[0.5; 256], &[]);
        rig.install(7, ring, false);
        rig.send(Message::Play(0));
        // Previous callback: 32 frames (= 32 ms at 1000 Hz).
        assert_eq!(rig.render(&mut [0.0; 32]), 32);
        // Gap of 21 ms past the 32 ms deadline -> 53 ms interval between starts,
        // with the requested period jumping from 32 to 96 frames and render
        // taking 3 ms on the callback clock.
        rig.wait(21);
        rig.callback.meanwhile = Some(Box::new(|| {
            CLOCK.with(|now| now.set(now.get() + 3_000_000));
        }));
        assert_eq!(rig.render(&mut [0.0; 96]), 96);

        let glitches = rig.shared.glitches();
        assert_eq!(glitches.late_callbacks, 1);
        assert_eq!(glitches.last_callback_gap_ns, 21_000_000);
        assert_eq!(glitches.last_late_prev_requested_frames, 32);
        assert_eq!(glitches.last_late_requested_frames, 96);
        assert_eq!(glitches.last_late_interval_ns, 53_000_000);
        assert_eq!(glitches.last_late_render_ns, 3_000_000);
    }

    fn open_feed(capacity: usize) -> (Feed, Producer<f32>) {
        let (producer, ring) = rtrb::RingBuffer::new(capacity);
        let (_marks, markers) = rtrb::RingBuffer::new(4);
        let feed = Feed {
            ring,
            markers,
            gate: Arc::new(Gate::default()),
            starving: Arc::default(),
        };
        (feed, producer)
    }

    fn refill(producer: &mut Producer<f32>, samples: usize) {
        let count = samples.min(producer.slots());
        if count == 0 {
            return;
        }
        if let Ok(mut chunk) = producer.write_chunk(count) {
            let (first, second) = chunk.as_mut_slices();
            first.fill(0.5);
            second.fill(0.5);
            chunk.commit_all();
        }
    }

    #[test]
    fn burst_callbacks_matching_measured_pattern_report_no_late_callbacks_until_stall() {
        let mut rig = Rig::with_rate_and_host(48_000, 2, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(16_384 * 2);
        rig.install(1, feed, false);
        rig.send(Message::Play(0));

        // 48 kHz stereo, 1024-frame buffers (21.33 ms): bursts of 8 back-to-back
        // callbacks (100 us apart) followed by 165 ms quiet, matching measured
        // AURemoteIO burst cadence.
        let mut out = vec![0.0_f32; 1024 * 2];
        for _ in 0..30 {
            refill(&mut producer, 8 * 1024 * 2);
            for i in 0..8 {
                assert_eq!(rig.callback.render(&mut out), 1024);
                if i < 7 {
                    rig.wait_ns(100_000);
                }
            }
            rig.wait_ns(165_000_000);
        }
        assert_eq!(rig.shared.glitches().late_callbacks, 0);
        assert_eq!(rig.shared.glitches().underruns, 0);

        // Fresh exact-rate bursts (8 * 21.33 ms = 170.67 ms per cycle):
        // zero late callbacks across bursts, then a real stall longer than the
        // audio handed over plus the 20 ms tolerance yields exactly one.
        let mut rig = Rig::with_rate_and_host(48_000, 2, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(16_384 * 2);
        rig.install(2, feed, false);
        rig.send(Message::Play(0));

        for _ in 0..10 {
            refill(&mut producer, 8 * 1024 * 2);
            for i in 0..8 {
                assert_eq!(rig.callback.render(&mut out), 1024);
                if i < 7 {
                    rig.wait_ns(100_000);
                }
            }
            rig.wait_ns(170_000_000);
        }
        assert_eq!(rig.shared.glitches().late_callbacks, 0);

        // Deliver one more burst of 8 (170.67 ms of audio), then stall for
        // 195 ms (> 170.67 ms + 20 ms tolerance).
        refill(&mut producer, 10 * 1024 * 2);
        for i in 0..8 {
            assert_eq!(rig.callback.render(&mut out), 1024);
            if i < 7 {
                rig.wait_ns(100_000);
            }
        }
        rig.wait_ns(195_000_000);
        assert_eq!(rig.callback.render(&mut out), 1024);
        let glitches = rig.shared.glitches();
        assert_eq!(glitches.late_callbacks, 1);
        assert!(
            glitches.last_callback_gap_ns > LATE_TOLERANCE_NS,
            "expected gap > 20 ms, got {}",
            glitches.last_callback_gap_ns
        );
        // Next on-time callback does not double-count the stall.
        rig.wait_ns(21_333_333);
        assert_eq!(rig.callback.render(&mut out), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 1);
    }

    #[test]
    fn steady_one_buffer_per_period_reports_no_late_callbacks_until_stall() {
        let mut rig = Rig::with_rate_and_host(48_000, 2, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(4096 * 2);
        rig.install(1, feed, false);
        rig.send(Message::Play(0));

        let mut out = vec![0.0_f32; 1024 * 2];
        for _ in 0..100 {
            refill(&mut producer, 1024 * 2);
            assert_eq!(rig.callback.render(&mut out), 1024);
            rig.wait_ns(21_333_333);
        }
        assert_eq!(rig.shared.glitches().late_callbacks, 0);

        // Stall 21 ms past the single buffer's deadline.
        rig.wait_ns(21_000_000);
        refill(&mut producer, 2048 * 2);
        assert_eq!(rig.callback.render(&mut out), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 1);
        assert_eq!(rig.shared.glitches().last_callback_gap_ns, 21_000_000);

        // Resuming steady cadence adds no further late callback.
        rig.wait_ns(21_333_333);
        assert_eq!(rig.callback.render(&mut out), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 1);
    }

    #[test]
    fn horizon_decay_drains_clock_drift_and_jitter_lead() {
        // 1. Steady 48 kHz / 512-frame output (10.67 ms) with device clock 1,000 ppm
        // fast over 10,000 callbacks (~107 ms of undecayed drift): lead stays at one
        // buffer, so a 100 ms stall still registers.
        let mut rig = Rig::with_rate_and_host(48_000, 1, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(4096);
        rig.install(1, feed, false);
        rig.send(Message::Play(0));
        let mut out = [0.0_f32; 512];
        let buffer_ns = rig.callback.duration_ns(512);
        let fast_period_ns = buffer_ns - buffer_ns / 1_000;
        for _ in 0..10_000 {
            refill(&mut producer, 512);
            assert_eq!(rig.callback.render(&mut out), 512);
            rig.wait_ns(fast_period_ns);
        }
        assert_eq!(rig.shared.glitches().late_callbacks, 0);
        refill(&mut producer, 1024);
        assert_eq!(rig.callback.render(&mut out), 512);
        assert_eq!(rig.callback.horizon_ns.saturating_sub(clock()), buffer_ns);
        rig.wait_ns(100_000_000);
        assert_eq!(rig.callback.render(&mut out), 512);
        assert_eq!(rig.shared.glitches().late_callbacks, 1);

        // 2. Fast clock (1,000 ppm) plus alternating +/-2 ms jitter: no false alarms,
        // and a 35 ms stall past steady playback still registers.
        let mut rig = Rig::with_rate_and_host(48_000, 1, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(4096);
        rig.install(2, feed, false);
        rig.send(Message::Play(0));
        for i in 0..2_000_u64 {
            refill(&mut producer, 512);
            assert_eq!(rig.callback.render(&mut out), 512);
            let step = if i % 2 == 0 {
                fast_period_ns - 2_000_000
            } else {
                fast_period_ns + 2_000_000
            };
            rig.wait_ns(step);
        }
        assert_eq!(rig.shared.glitches().late_callbacks, 0);
        refill(&mut producer, 1024);
        assert_eq!(rig.callback.render(&mut out), 512);
        rig.wait_ns(35_000_000);
        assert_eq!(rig.callback.render(&mut out), 512);
        assert_eq!(rig.shared.glitches().late_callbacks, 1);

        // 3. Jitter ratchet on 48 kHz / 480-frame (10 ms) buffers: one callback 15 ms
        // late (unflagged) plus catch-up banks ~14.7 ms of lead. Decay removes
        // 10 ms / 64 = 0.156 ms per callback (~94 callbacks / ~1 s to drain fully), so
        // after 50 on-schedule callbacks ~6.9 ms of lead remains: a 30 ms stall yields
        // a ~23.1 ms gap (~3 ms past the 20 ms tolerance), while a 21–25 ms stall
        // would still fall inside the remaining lead until ~1 s has passed.
        let mut rig = Rig::with_rate_and_host(48_000, 1, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(4096);
        rig.install(3, feed, false);
        rig.send(Message::Play(0));
        let mut out_10ms = [0.0_f32; 480];
        refill(&mut producer, 4096);
        assert_eq!(rig.callback.render(&mut out_10ms), 480);
        // Delayed 15 ms past the 10 ms deadline (unflagged).
        rig.wait_ns(25_000_000);
        assert_eq!(rig.callback.render(&mut out_10ms), 480);
        // Catch-up callback and return to the 10 ms periodic grid.
        rig.wait_ns(100_000);
        assert_eq!(rig.callback.render(&mut out_10ms), 480);
        rig.wait_ns(4_900_000);
        assert_eq!(rig.callback.render(&mut out_10ms), 480);
        // 50 callbacks on schedule decay ~7.8 ms of the ~14.7 ms banked lead.
        for _ in 0..50 {
            rig.wait_ns(10_000_000);
            refill(&mut producer, 480);
            assert_eq!(rig.callback.render(&mut out_10ms), 480);
        }
        assert_eq!(rig.shared.glitches().late_callbacks, 0);
        // 30 ms late past the 10 ms buffer (40 ms since previous callback).
        rig.wait_ns(40_000_000);
        refill(&mut producer, 480);
        assert_eq!(rig.callback.render(&mut out_10ms), 480);
        assert_eq!(rig.shared.glitches().late_callbacks, 1);
    }

    #[test]
    fn horizon_cap_allows_bursts_within_bound_and_catches_stalls_past_it() {
        // 1. Lower-bound pin: 11 back-to-back 1024-frame buffers at 48 kHz (~231 ms
        // after decay) followed by 225 ms quiet produces zero late callbacks (would
        // fail if the cap were lowered to 200 ms).
        let mut rig = Rig::with_rate_and_host(48_000, 1, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(16_384);
        rig.install(1, feed, false);
        rig.send(Message::Play(0));
        let mut out_1024 = [0.0_f32; 1024];
        refill(&mut producer, 12 * 1024);
        for i in 0..11 {
            assert_eq!(rig.callback.render(&mut out_1024), 1024);
            if i < 10 {
                rig.wait_ns(100_000);
            }
        }
        rig.wait_ns(225_000_000);
        assert_eq!(rig.callback.render(&mut out_1024), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 0);

        // 2. Burst-side decay pin: 12 back-to-back 1024-frame buffers at 48 kHz
        // (~256 ms) repeated at exact-rate cadence produce zero late callbacks with
        // 1/64 decay (would fail if decay were aggressive, e.g. 1/8).
        let mut rig = Rig::with_rate_and_host(48_000, 1, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(16_384);
        rig.install(2, feed, false);
        rig.send(Message::Play(0));
        let buffer_ns = rig.callback.duration_ns(1024);
        let quiet_ns = 12 * buffer_ns - 11 * 100_000;
        for _ in 0..10 {
            refill(&mut producer, 12 * 1024);
            for i in 0..12 {
                assert_eq!(rig.callback.render(&mut out_1024), 1024);
                if i < 11 {
                    rig.wait_ns(100_000);
                }
            }
            rig.wait_ns(quiet_ns);
        }
        assert_eq!(rig.shared.glitches().late_callbacks, 0);

        // 3. Upper-bound pin: 20 back-to-back 32 ms buffers (~630 ms uncapped) clamp
        // to 250 ms ahead of `now`, so a literal 275 ms stall reports a 25 ms gap
        // (would fail if the cap were removed or raised to 300 ms / 1 s).
        let mut rig = Rig::new(1);
        let (feed, mut producer) = open_feed(1024);
        rig.install(3, feed, false);
        rig.send(Message::Play(0));
        let mut out_32 = [0.0_f32; 32];
        refill(&mut producer, 21 * 32);
        for i in 0..20 {
            assert_eq!(rig.callback.render(&mut out_32), 32);
            if i < 19 {
                rig.wait_ns(100_000);
            }
        }
        rig.wait_ns(275_000_000);
        assert_eq!(rig.callback.render(&mut out_32), 32);
        let glitches = rig.shared.glitches();
        assert_eq!(glitches.late_callbacks, 1);
        assert_eq!(glitches.last_callback_gap_ns, 25_000_000);

        // 4. A single buffer larger than `MAX_HORIZON_NS` (300 ms) is never truncated.
        let mut rig = Rig::new(1);
        let (feed, mut producer) = open_feed(1024);
        rig.install(4, feed, false);
        rig.send(Message::Play(0));
        let mut big = [0.0_f32; 300];
        for _ in 0..5 {
            refill(&mut producer, 300);
            assert_eq!(rig.render(&mut big), 300);
        }
        assert_eq!(rig.shared.glitches().late_callbacks, 0);
    }

    #[test]
    fn hold_and_release_report_no_late_callbacks_until_stall() {
        let host = HostAudio::new();
        let mut rig = Rig::with_rate_and_host(48_000, 1, host.clone());
        let (feed, mut producer) = open_feed(16_384);
        rig.install(1, feed, false);
        rig.send(Message::Play(host.generation()));
        let mut out = [0.0_f32; 1024];

        // Bursty playback before hold.
        refill(&mut producer, 8 * 1024);
        for i in 0..8 {
            assert_eq!(rig.callback.render(&mut out), 1024);
            if i < 7 {
                rig.wait_ns(100_000);
            }
        }
        rig.wait_ns(165_000_000);

        // Hold with callbacks running in a burst, releasing mid-burst.
        host.hold();
        rig.send(Message::Pause);
        for _ in 0..4 {
            assert_eq!(rig.callback.render(&mut out), 0);
            rig.wait_ns(100_000);
        }
        host.release();
        rig.send(Message::Play(host.generation()));
        refill(&mut producer, 8 * 1024);
        for i in 0..4 {
            assert_eq!(rig.callback.render(&mut out), 1024);
            if i < 3 {
                rig.wait_ns(100_000);
            }
        }
        rig.wait_ns(165_000_000);
        refill(&mut producer, 1024);
        assert_eq!(rig.callback.render(&mut out), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 0);

        // Hold with callbacks completely suspended for 500 ms (`hard_cut` path).
        host.hold();
        rig.wait(500);
        host.release();
        rig.send(Message::Play(host.generation()));
        refill(&mut producer, 3 * 1024);
        assert_eq!(rig.callback.render(&mut out), 1024);
        rig.wait_ns(21_333_333);
        assert_eq!(rig.callback.render(&mut out), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 0);

        // A real stall after release is still caught.
        rig.wait(50);
        assert_eq!(rig.callback.render(&mut out), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 1);
    }

    #[test]
    fn pause_and_resume_report_no_late_callbacks_until_stall() {
        let mut rig = Rig::with_rate_and_host(48_000, 1, HostAudio::unmanaged());
        let (feed, mut producer) = open_feed(16_384);
        rig.install(1, feed, false);
        rig.send(Message::Play(0));
        let mut out = [0.0_f32; 1024];

        // Steady playback, then pause: fade-out finishes within one buffer and
        // subsequent paused callbacks emit silence.
        refill(&mut producer, 8 * 1024);
        assert_eq!(rig.callback.render(&mut out), 1024);
        rig.wait_ns(21_333_333);
        rig.send(Message::Pause);
        let faded = rig.callback.render(&mut out);
        assert!(
            faded > 0 && faded < out.len(),
            "expected partial fade-out, got {faded}"
        );
        rig.wait_ns(21_333_333);
        assert_eq!(rig.callback.render(&mut out), 0);

        // Long silent pause followed by resume produces no late callback.
        rig.wait(500);
        rig.send(Message::Play(0));
        assert_eq!(rig.callback.render(&mut out), 1024);
        rig.wait_ns(21_333_333);
        assert_eq!(rig.callback.render(&mut out), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 0);

        // A real stall after resume is still caught.
        rig.wait(50);
        refill(&mut producer, 1024);
        assert_eq!(rig.callback.render(&mut out), 1024);
        assert_eq!(rig.shared.glitches().late_callbacks, 1);
    }
}
