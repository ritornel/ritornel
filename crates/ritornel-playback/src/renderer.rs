//! The renderer interface the player sits on: "prepare, play, pause, seek"
//! going down, and "started, ended" coming up. See "Audio pipeline" in
//! docs/internals/playback.md. The player never sees the decoder, the ring or
//! the output.
//!
//! A track is played in spans: an unbroken run of one track through the
//! output, from a position. Loading a track starts one, each seek replaces
//! it with another, and a track queued to follow is a span the output runs
//! into with no gap. The player numbers each span as it hands it down, and
//! the output says, in order, when each span's first frame was handed over
//! and when and how it ended, with its count of frames. Every span the
//! renderer takes gets exactly one `Ended`, after its `Began` if it had one.
//! That is the whole of what the listen recorder learns.
//!
//! A renderer that drives a device of its own also says what was done at the
//! device itself, as by its remote control: the player follows it, and never
//! takes it for a fault.

use std::fmt::Debug;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError, mpsc};
use std::time::{Duration, Instant};

pub use ritornel_audio::{FileFacts, decode::Format, gain::ReplayGain};
use ritornel_contract::{Id, OutputMode, OutputProblemReason};

use crate::arriving::Arriving;

fn output_unreachable(msg: &str) -> RenderError {
    RenderError::output(OutputProblemReason::Unreachable, None, msg)
}

fn open_poisoned(_: OpenPoisoned) -> RenderError {
    output_unreachable("open cancel state poisoned")
}

/// Returned when an open-coordination mutex or guarded player mutex was
/// poisoned by a prior panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenPoisoned;

#[derive(Debug, Default)]
struct OpenState {
    next_epoch: u64,
    active: Option<u64>,
    cancelled_epoch: u64,
    pending_cancels: usize,
}

/// Coordinates audio output open / file verification state and cancellation for
/// one player slot.
///
/// Tracks whether a slow open is actively running (`is_opening`), lets
/// cancelling commands interrupt the active open without poisoning future
/// opens, blocks new opens while a cancelling command waits for the player
/// lock, and lets non-blocking readers acquire the player mutex without a
/// check-then-lock race (`lock_unless_opening`).
#[derive(Debug, Default)]
pub struct OpenCancel {
    opening: AtomicBool,
    state: Mutex<OpenState>,
    cv: Condvar,
}

/// RAII guard held by a cancelling command (`stop`, `pause`, `clear`,
/// `shutdown`, unlink) while waiting to acquire the player lock.
#[derive(Debug)]
pub struct CancelGuard<'a>(&'a OpenCancel);

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut s) = self.0.lock() {
            s.pending_cancels = s.pending_cancels.saturating_sub(1);
        }
    }
}

/// RAII scope representing one active audio output open or file check attempt.
#[derive(Debug)]
pub struct OpenScope<'a> {
    cancel: &'a OpenCancel,
    epoch: u64,
}

impl Drop for OpenScope<'_> {
    fn drop(&mut self) {
        if let Ok(mut s) = self.cancel.lock() {
            if s.active != Some(self.epoch) {
                return;
            }
            s.active = None;
            self.cancel.opening.store(false, Ordering::Release);
        }
        self.cancel.cv.notify_all();
    }
}

impl OpenScope<'_> {
    fn cancelled_state(&self) -> Result<bool, OpenPoisoned> {
        Ok(self.cancel.lock()?.cancelled_epoch >= self.epoch)
    }

    /// Whether this open attempt has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled_state().unwrap_or(false)
    }

    /// Waits up to `timeout` until cancelled, returning `Ok(true)` if
    /// cancelled or `Err(OpenPoisoned)` if coordination state was poisoned.
    pub fn wait_timeout(&self, timeout: Duration) -> Result<bool, OpenPoisoned> {
        self.wait_until_checked(timeout, || None::<()>)?;
        self.cancelled_state()
    }

    pub(crate) fn wait_until_checked<T>(
        &self,
        timeout: Duration,
        mut poll: impl FnMut() -> Option<T>,
    ) -> Result<Option<T>, OpenPoisoned> {
        let deadline = Instant::now() + timeout;
        let mut s = self.cancel.lock()?;
        loop {
            if s.cancelled_epoch >= self.epoch {
                return Ok(None);
            }
            if let Some(value) = poll() {
                return Ok(Some(value));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            s = self
                .cancel
                .cv
                .wait_timeout(s, left)
                .map_err(|_| OpenPoisoned)?
                .0;
        }
    }

    /// Waits up to `deadline` for a single result from `rx`, aborting early if
    /// this open scope is cancelled.
    pub fn recv_until<T>(
        &self,
        rx: &mpsc::Receiver<Result<T, RenderError>>,
        deadline: Instant,
        stopped_msg: &str,
        timeout_msg: &str,
    ) -> Result<T, RenderError> {
        let got = self
            .wait_until_checked(
                deadline.saturating_duration_since(Instant::now()),
                || match rx.try_recv() {
                    Ok(res) => Some(Ok(res)),
                    Err(mpsc::TryRecvError::Disconnected) => Some(Err(())),
                    Err(mpsc::TryRecvError::Empty) => None,
                },
            )
            .map_err(open_poisoned)?;
        match got {
            Some(Ok(res)) => res,
            Some(Err(())) => Err(output_unreachable(stopped_msg)),
            None if self.cancelled_state().map_err(open_poisoned)? => Err(RenderError::cancelled()),
            None => Err(output_unreachable(timeout_msg)),
        }
    }
}

impl OpenCancel {
    fn lock(&self) -> Result<MutexGuard<'_, OpenState>, OpenPoisoned> {
        self.state.lock().map_err(|_| OpenPoisoned)
    }

    /// Whether an audio output open or file check is actively executing now.
    pub fn is_opening(&self) -> bool {
        self.opening.load(Ordering::Acquire)
    }

    /// Whether the open-coordination mutex was poisoned by a prior panic.
    pub fn is_poisoned(&self) -> bool {
        self.state.is_poisoned()
    }

    /// Epoch of the currently active open attempt, if any.
    pub fn active_epoch(&self) -> Option<u64> {
        self.lock().ok().and_then(|s| s.active)
    }

    fn lock_or_wake(&self) -> Option<MutexGuard<'_, OpenState>> {
        self.lock().map_err(|_| self.cv.notify_all()).ok()
    }

    /// Cancels `epoch` (without affecting any newer open epoch) and waits until
    /// `epoch` exits its scope.
    pub fn cancel_and_wait_epoch(&self, epoch: u64) {
        let Some(mut s) = self.lock_or_wake() else {
            return;
        };
        if s.active == Some(epoch) {
            s.cancelled_epoch = s.cancelled_epoch.max(epoch);
            self.cv.notify_all();
            while s.active == Some(epoch) {
                let Ok(next) = self.cv.wait(s) else {
                    return;
                };
                s = next;
            }
        }
    }

    fn cancel_pending(&self) {
        let Some(mut s) = self.lock_or_wake() else {
            return;
        };
        s.pending_cancels = s.pending_cancels.saturating_add(1);
        if let Some(epoch) = s.active {
            s.cancelled_epoch = s.cancelled_epoch.max(epoch);
            self.cv.notify_all();
        }
    }

    /// Cancels any active open and prevents new opens from starting until the
    /// returned guard is dropped (once the cancelling command holds the player).
    pub fn begin_cancel(&self) -> CancelGuard<'_> {
        self.cancel_pending();
        CancelGuard(self)
    }

    /// Permanently cancels any active open and rejects future opens (on
    /// player shutdown or server abandon).
    pub fn close(&self) {
        self.cancel_pending();
    }

    /// Begins an audio output open or file check attempt, failing immediately
    /// if a cancelling command is waiting for the player or if state was poisoned.
    pub fn enter(&self) -> Result<OpenScope<'_>, RenderError> {
        let mut s = self.lock().map_err(open_poisoned)?;
        if s.pending_cancels > 0 {
            return Err(RenderError::cancelled());
        }
        s.next_epoch += 1;
        let epoch = s.next_epoch;
        s.active = Some(epoch);
        self.opening.store(true, Ordering::Release);
        // Wake any non-blocking reader waiting in `lock_unless_opening` so it
        // serves its cached snapshot immediately instead of waiting on the open.
        self.cv.notify_all();
        Ok(OpenScope {
            cancel: self,
            epoch,
        })
    }

    fn try_healthy<'a, T>(
        &self,
        mutex: &'a Mutex<T>,
    ) -> Result<Option<MutexGuard<'a, T>>, OpenPoisoned> {
        match mutex.try_lock() {
            Ok(guard) if !self.state.is_poisoned() => Ok(Some(guard)),
            Ok(_) | Err(TryLockError::Poisoned(_)) => Err(OpenPoisoned),
            Err(TryLockError::WouldBlock) => Ok(None),
        }
    }

    /// Acquires `mutex` unless an open is currently active (or starts while
    /// waiting for a fast command to release `mutex`), eliminating check-then-
    /// lock races for non-blocking reads. Returns `Err(OpenPoisoned)` if
    /// `mutex` or coordination state is poisoned.
    pub fn lock_unless_opening<'a, T>(
        &self,
        mutex: &'a Mutex<T>,
    ) -> Result<Option<MutexGuard<'a, T>>, OpenPoisoned> {
        if self.is_opening() {
            return (!(self.state.is_poisoned() || mutex.is_poisoned()))
                .then_some(None)
                .ok_or(OpenPoisoned);
        }
        if let Some(guard) = self.try_healthy(mutex)? {
            return Ok(Some(guard));
        }
        let mut s = self.lock()?;
        loop {
            if mutex.is_poisoned() {
                return Err(OpenPoisoned);
            }
            if s.active.is_some() {
                return Ok(None);
            }
            if let Some(guard) = self.try_healthy(mutex)? {
                return Ok(Some(guard));
            }
            s = self.cv.wait(s).map_err(|_| OpenPoisoned)?;
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    /// Runs `f` while holding the internal coordination mutex for test-only
    /// poison simulation.
    pub fn with_state_for_test(&self, f: impl FnOnce()) {
        if let Ok(_guard) = self.state.lock() {
            f();
        }
    }

    /// Wakes waiters (when a detached OS open or blocking file check finishes,
    /// or when a player lock is released).
    pub fn wake(&self) {
        drop(self.lock());
        self.cv.notify_all();
    }
}

#[derive(Debug, Default)]
struct OpenGateState {
    in_flight: bool,
    waiters: Vec<Arc<OpenCancel>>,
    #[cfg(test)]
    on_waiter: Option<std::sync::mpsc::SyncSender<()>>,
}

/// Bounds detached off-thread blocking work (OS audio opens, UPnP file checks)
/// to at most one in-flight thread while letting quick retries wait cleanly and
/// honor [`OpenScope`] cancellation.
#[derive(Debug, Default)]
pub struct OpenGate(Mutex<OpenGateState>);

/// RAII token releasing an [`OpenGate`] slot and waking waiting callers.
#[derive(Debug)]
pub struct OpenGateGuard(Arc<OpenGate>);

impl Drop for OpenGateGuard {
    fn drop(&mut self) {
        // Drain waiters under the gate lock and wake outside it so we never
        // invert the `OpenCancel::state` -> `OpenGate` lock order.
        let waiters = if let Ok(mut g) = self.0.0.lock() {
            g.in_flight = false;
            std::mem::take(&mut g.waiters)
        } else {
            Vec::new()
        };
        for waiter in waiters {
            waiter.wake();
        }
    }
}

impl OpenGate {
    #[cfg(test)]
    pub(crate) fn arm_waiter_signal(&self) -> std::sync::mpsc::Receiver<()> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if let Ok(mut state) = self.0.lock() {
            state.on_waiter = Some(tx);
        }
        rx
    }

    /// Acquires the single in-flight slot before `deadline`, waking promptly if
    /// `scope` is cancelled or returning an unreachable `RenderError` on timeout.
    pub fn acquire(
        gate: &Arc<Self>,
        cancel: &Arc<OpenCancel>,
        scope: &OpenScope<'_>,
        deadline: Instant,
        busy_msg: &str,
    ) -> Result<OpenGateGuard, RenderError> {
        let gate_poisoned = || output_unreachable("open gate mutex poisoned");
        if let Some(res) = scope
            .wait_until_checked(deadline.saturating_duration_since(Instant::now()), || {
                let Ok(mut state) = gate.0.lock() else {
                    return Some(Err(gate_poisoned()));
                };
                if !state.in_flight {
                    state.in_flight = true;
                    return Some(Ok(OpenGateGuard(Arc::clone(gate))));
                }
                if !state.waiters.iter().any(|w| Arc::ptr_eq(w, cancel)) {
                    state.waiters.push(Arc::clone(cancel));
                }
                #[cfg(test)]
                if let Some(tx) = state.on_waiter.take() {
                    let _ = tx.send(());
                }
                None
            })
            .map_err(open_poisoned)?
        {
            return res;
        }
        gate.0
            .lock()
            .map_err(|_| gate_poisoned())?
            .waiters
            .retain(|w| !Arc::ptr_eq(w, cancel));
        Err(if scope.cancelled_state().map_err(open_poisoned)? {
            RenderError::cancelled()
        } else {
            output_unreachable(busy_msg)
        })
    }
}

/// Audio rendered for a span: exact PCM frames at the output's sample rate
/// for a local audio backend, or elapsed milliseconds for a remote renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Played {
    /// Exact frames handed to a local audio output and its sample rate in Hz.
    Frames {
        /// Number of PCM frames rendered.
        count: u64,
        /// Sample rate in Hz.
        rate_hz: u32,
    },
    /// Elapsed milliseconds observed on a remote renderer.
    Millis(u64),
}

impl Default for Played {
    fn default() -> Self {
        Self::Millis(0)
    }
}

impl Played {
    /// Frame-counted audio at `rate_hz`.
    pub(crate) fn frames(count: u64, rate_hz: u32) -> Self {
        Self::Frames {
            count,
            rate_hz: rate_hz.max(1),
        }
    }

    /// Rendered duration in whole milliseconds.
    pub(crate) fn to_ms(self) -> i64 {
        let ms = match self {
            Self::Frames { count, rate_hz } => {
                count.saturating_mul(1000) / u64::from(rate_hz.max(1))
            }
            Self::Millis(ms) => ms,
        };
        i64::try_from(ms).unwrap_or(i64::MAX)
    }

    /// Raw count (frames or milliseconds) for delta tracking within one span.
    pub(crate) fn count(self) -> u64 {
        match self {
            Self::Frames { count, .. } | Self::Millis(count) => count,
        }
    }

    /// Whether any audio has been rendered.
    pub(crate) fn is_nonzero(self) -> bool {
        self.count() > 0
    }

    /// Subtracts `earlier` raw units within the same span, keeping the unit.
    pub(crate) fn saturating_sub(self, earlier: u64) -> Self {
        match self {
            Self::Frames { count, rate_hz } => Self::Frames {
                count: count.saturating_sub(earlier),
                rate_hz,
            },
            Self::Millis(ms) => Self::Millis(ms.saturating_sub(earlier)),
        }
    }

    /// Combines two rendered spans, accumulating raw units when compatible.
    pub(crate) fn combine(self, added: Self) -> (i64, Self) {
        if !added.is_nonzero() {
            return (0, self);
        }
        match (self, added) {
            (
                Self::Frames {
                    count: a,
                    rate_hz: hz,
                },
                Self::Frames {
                    count: b,
                    rate_hz: r,
                },
            ) if hz.max(1) == r.max(1) => (0, Self::frames(a.saturating_add(b), hz)),
            (Self::Millis(a), Self::Millis(b)) => (0, Self::Millis(a.saturating_add(b))),
            (prev, next) => (prev.to_ms(), next),
        }
    }
}

/// What a track is, for a renderer whose device fetches the file itself and
/// shows what it plays. A renderer that decodes the file ignores it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackMeta {
    /// The title.
    pub title: Option<String>,
    /// The artist credit, as one string.
    pub artist: Option<String>,
    /// The album's title.
    pub album: Option<String>,
    /// The length.
    pub duration_ms: Option<u64>,
    /// The cover of its release.
    pub art_id: Option<Id>,
    /// The file's media type, where its name says.
    pub mime: Option<String>,
    /// The file's length in bytes, tags included.
    pub size_bytes: u64,
    /// Its sample rate.
    pub sample_rate_hz: Option<u32>,
    /// Its bit depth, where it has one.
    pub bit_depth: Option<u32>,
    /// Its channels.
    pub channels: Option<u32>,
}

/// The media type of an audio file, by its extension.
pub(crate) fn mime_of(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "m4a" | "m4b" | "mp4" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" | "wave" => "audio/wav",
        "aif" | "aiff" | "aifc" => "audio/aiff",
        "wma" => "audio/x-ms-wma",
        "dsf" => "audio/x-dsf",
        "dff" => "audio/x-dff",
        "ape" => "audio/x-ape",
        "wv" => "audio/x-wavpack",
        _ => return None,
    })
}

/// How a span ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// It ran into span `next`, joined to it with no gap: its track played
    /// to its end.
    Joined {
        /// The span that plays now.
        next: u64,
    },
    /// A device advanced to the prepared span before this track finished.
    Skipped {
        /// The span that plays now.
        next: u64,
    },
    /// Its audio ran out: its track played to its end.
    Drained,
    /// Its audio ran out early, because the file could not be read on.
    Failed(String),
    /// Something was put in its place: a seek, a skip, a stop.
    Replaced,
}

/// What the output did, in the order it did it. Times are nanoseconds on
/// the renderer's own clock, [`Renderer::now`].
///
/// The `Remote` events are of what was done at the device, never of what the
/// player asked for: a renderer does not answer the player's own commands
/// with them.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The span's first frame was handed to the output.
    Began {
        /// The span.
        span: u64,
        /// When.
        at: u64,
    },
    /// The span ended, having rendered `played` of audio.
    Ended {
        /// The span.
        span: u64,
        /// Audio of it rendered before ending.
        played: Played,
        /// When its last frame was done, or when it was replaced.
        at: u64,
        /// How.
        end: End,
    },
    /// A control point moved the playhead during this span. `played` counts
    /// only audio heard through the old position; playback continues from
    /// `position_ms`.
    RemoteSeek {
        /// The span whose playhead moved.
        span: u64,
        /// Cumulative audio heard in this span before the jump.
        played: Played,
        /// The new playhead in milliseconds from the start of the track.
        position_ms: u64,
    },
    /// The device was paused at the device.
    RemotePaused,
    /// The device was played on at the device, from where it was paused.
    RemoteResumed,
    /// The device's volume, as it was set at the device, or as it was when
    /// the renderer first read it.
    RemoteVolume {
        /// The volume, 0 to 1.
        volume: f32,
        /// Whether it is muted.
        muted: bool,
    },
}

/// Whether the output ran into a next track in what it said: once it has,
/// letting that track go is too late, though the player has not heard.
pub(crate) fn ran_on(said: &[Event]) -> bool {
    said.iter().any(|event| {
        matches!(
            event,
            Event::Ended {
                end: End::Joined { .. } | End::Skipped { .. },
                ..
            }
        )
    })
}

/// Live output pipeline metrics when an audio output is currently open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRuntime {
    /// Device or output name.
    pub name: String,
    /// Output sample rate in Hz.
    pub sample_rate_hz: u32,
    /// Output channel count.
    pub channels: u32,
    /// Whether the active decoder is resampling to match the output rate.
    pub resampling: bool,
    /// Ring buffer capacity between decoder and callback, in frames.
    pub ring_capacity_frames: u64,
    /// Current frames buffered in the ring.
    pub ring_fill_frames: u64,
}

/// Unreported glitch deltas currently sitting on an open audio output (before
/// the next periodic diagnostics flush), read in memory without mutating
/// renderer state or emitting log lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingAudioGlitches {
    /// Unreported ring underruns on the active output.
    pub underruns: u64,
    /// Unreported silence frames substituted during underruns.
    pub underrun_frames: u64,
    /// Unreported late audio callbacks.
    pub late_callbacks: u64,
    /// Unreported backend stream errors.
    pub stream_errors: u64,
    /// Unreported bad packets skipped by the decoder.
    pub bad_packets: u64,
    /// Unreported callback events dropped because the event ring filled.
    pub dropped_callback_events: u64,
}

/// How far the span in hand has played: for the position, and for a
/// listen saved while it plays. Its count is final only in its `Ended`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// The span the output is playing; 0 for none.
    pub span: u64,
    /// Audio of it rendered so far.
    pub played: Played,
    /// Whether the output is waiting to begin or settle (for example, an
    /// external player loading a stream or completing a seek) so the playhead
    /// is not yet advancing.
    pub waiting: bool,
    /// Whether it waits for more of its file to arrive, with all that has
    /// handed over.
    pub starved: bool,
    /// Why the output can play no more, where it cannot: a device
    /// unplugged or taken by the system, or one that stopped taking sound
    /// while playing. Nothing more is heard through it, and the next load
    /// opens the output afresh.
    pub lost: Option<&'static str>,
}

/// Why an output cannot be played through, where that is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputFault {
    /// Why.
    pub reason: OutputProblemReason,
    /// What took the device over, as the device names it.
    pub source: Option<String>,
}

/// Why a track could not be opened or moved in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderError {
    /// What the queue entry is marked with: `unsupported_format`,
    /// `unreadable`, `missing` or `file_changed`; or `output`, where the
    /// output failed, or `not_arrived`, where the file is still arriving: no
    /// track is to blame then, and neither marks anything.
    pub reason: &'static str,
    /// What happened, for the log.
    pub message: String,
    /// What is wrong with the output, where it failed and that is known.
    pub fault: Option<OutputFault>,
}

impl RenderError {
    pub(crate) fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            fault: None,
        }
    }

    /// The output failed, for `reason`: `source` is what took it over, where
    /// the device names it.
    pub fn output(
        reason: OutputProblemReason,
        source: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            fault: Some(OutputFault { reason, source }),
            ..Self::new("output", message)
        }
    }

    /// Whether what it needs of the file has not arrived yet.
    pub(crate) fn is_not_arrived(&self) -> bool {
        self.reason == super::audio::NOT_ARRIVED
    }

    /// Opening the audio output was cancelled before it completed.
    pub fn cancelled() -> Self {
        Self::new("cancelled", "opening the audio output was cancelled")
    }

    /// Whether opening the audio output was cancelled by a newer command.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.reason == "cancelled"
    }

    /// Whether the output failed, rather than the track.
    pub(crate) fn is_output(&self) -> bool {
        self.reason == "output"
    }
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason, self.message)
    }
}

impl From<ritornel_audio::decode::DecodeError> for RenderError {
    fn from(error: ritornel_audio::decode::DecodeError) -> Self {
        Self::new(error.reason, error.message)
    }
}

/// Which of an output's volume and mute a change is of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumeAsked {
    /// Its volume.
    pub volume: bool,
    /// Its mute.
    pub muted: bool,
}

impl VolumeAsked {
    /// Both.
    pub const BOTH: Self = Self {
        volume: true,
        muted: true,
    };
}

/// An output the player renders through.
pub trait Renderer: Debug + Send {
    /// Attaches a cancellation coordinator checked when opening the output.
    fn set_open_cancel(&mut self, _cancel: Arc<OpenCancel>) {}
    /// Output frames a second.
    fn rate(&self) -> u32;
    /// What the output is, for the player's state: `default`, `null`.
    fn name(&self) -> String;
    /// Its channels.
    fn channels(&self) -> u32;
    /// How it plays.
    fn mode(&self) -> OutputMode {
        OutputMode::Shared
    }
    /// Opens a track as span `span`, to play from `start_ms`, paused, and
    /// returns what it is. The file opened must still be the one the
    /// library read, by `facts`, or it is refused as `file_changed`, and
    /// every span of the track reads that file, whatever takes its path
    /// later. A track already loaded must have been unloaded. `meta` is what
    /// a device that fetches the file shows.
    fn load(
        &mut self,
        path: &Path,
        facts: FileFacts,
        meta: &TrackMeta,
        start_ms: u64,
        span: u64,
    ) -> Result<Format, RenderError>;
    /// As [`load`](Self::load), from a master still arriving that is to be
    /// kept at `path`. It is not waited for: one whose start, or whose place
    /// to start from, is not here yet is refused as `not_arrived`. The track
    /// then plays as more arrives, and waits where it must
    /// ([`Progress::starved`]).
    fn load_arriving(
        &mut self,
        path: &Path,
        _arriving: &Arc<Arriving>,
        _meta: &TrackMeta,
        _start_ms: u64,
        _span: u64,
    ) -> Result<Format, RenderError> {
        Err(RenderError::new(
            "unreadable",
            format!("{} is still arriving", path.display()),
        ))
    }
    /// Plays the loaded track.
    fn play(&mut self);
    /// Pauses it. The frames already on their way are faded out and
    /// counted; nothing more is handed to the output until `play`.
    fn pause(&mut self);
    /// Pauses playback when handing off to another player. Defaults to
    /// [`pause`](Self::pause); remote renderers can verify ownership first.
    fn pause_for_handoff(&mut self) {
        self.pause();
    }
    /// Silences playback during clean shutdown right before [`unload`](Self::unload).
    /// Defaults to [`pause`](Self::pause); remote renderers that stop in `unload`
    /// override this as a no-op so shutdown sends no separate unguarded `Pause`.
    fn pause_for_shutdown(&mut self) {
        self.pause();
    }
    /// Plays the track of span `of` from `position_ms`, as span `span`, in
    /// place of whatever plays now, and lets a track queued to follow go.
    /// Naming the track keeps the player's choice even if the output has
    /// just run on into the next. An error changes nothing.
    fn seek(&mut self, of: u64, position_ms: u64, span: u64) -> Result<(), RenderError>;
    /// Lets the loaded track go, and a track queued to follow it.
    fn unload(&mut self);
    /// What the output did since it was last asked, in order.
    fn drain(&mut self) -> Vec<Event>;
    /// How far the span in hand has played.
    fn progress(&self) -> Progress;
    /// Why the output can play no more, where `progress` says it cannot.
    fn lost(&self) -> Option<RenderError> {
        self.progress()
            .lost
            .map(|why| RenderError::output(OutputProblemReason::Lost, None, why))
    }
    /// Now, on the clock events are stamped with.
    fn now(&self) -> u64;

    /// Lets the output go, so that its device can sleep and other programs
    /// can have it, with what was loaded let go as `unload` lets it go. The
    /// next load opens the output again, and until then its name, rate and
    /// channels stay those it had. Whether the output is closed now: one
    /// that cannot be closed keeps what it has loaded.
    fn close(&mut self) -> bool {
        false
    }

    /// Like [`close`](Self::close), when the player is about to reopen the
    /// output immediately under a playing track and wants to keep any active
    /// host session alive across the rebuild.
    fn close_for_reopen(&mut self) -> bool {
        self.close()
    }

    /// Whether a host-side audio gate currently holds this renderer's output.
    fn host_held(&self) -> bool {
        false
    }

    /// Whether a host-side hold may have suspended callbacks on this output
    /// (held now, or paused after a release before an unheld callback runs).
    fn host_suspended(&self) -> bool {
        self.host_held()
    }

    /// Notifies the renderer after a host-side audio hold has been released or
    /// after an attempted rebuild leaves no output open, so any owed host
    /// deactivation can run once.
    fn host_released(&mut self) {}

    /// Whether the output's stream is stale and should be rebuilt: not told to
    /// play, it has stopped asking for frames; told to play, it has not asked
    /// once since; or on a host-managed output, the OS invalidated the stream
    /// (for example on a route reconfiguration). Always false once the output
    /// has a confirmed loss so loss reporting outranks quiet recovery.
    fn stale(&self) -> bool {
        false
    }

    /// The ReplayGain the tracks loaded or queued from now on play at.
    fn set_replay_gain(&mut self, _gain: ReplayGain) {}

    /// The player's own volume, 0 to 1, taken up at once with a short
    /// ramp.
    fn set_volume(&mut self, _volume: f32) {}

    /// The player's own volume, and whether it is muted: what the player
    /// asks for. A device with a mute of its own takes the two apart, so
    /// that its volume is kept while it is muted; any other plays at 0.
    /// `asked` says which of the two the change is of: a device that keeps
    /// its own is sent no other, which the player may not know.
    fn set_output_volume(&mut self, volume: f32, muted: bool, asked: VolumeAsked) {
        let _ = asked;
        self.set_volume(if muted { 0.0 } else { volume });
    }

    /// Opens the track to play straight after the loaded one as span
    /// `span`, with no gap, held to `facts` as `load` is. `Ok(None)` when it
    /// cannot be joined: this renderer cannot join tracks, one is queued
    /// already, or the decoder has read past the loaded track's end. It is
    /// then loaded once the loaded track's audio runs out.
    fn queue_next(
        &mut self,
        _path: &Path,
        _facts: FileFacts,
        _meta: &TrackMeta,
        _span: u64,
    ) -> Result<Option<Format>, RenderError> {
        Ok(None)
    }

    /// As [`queue_next`](Self::queue_next), from a master still arriving, held
    /// to be here as [`load_arriving`](Self::load_arriving) is.
    fn queue_next_arriving(
        &mut self,
        _path: &Path,
        _arriving: &Arc<Arriving>,
        _meta: &TrackMeta,
        _span: u64,
    ) -> Result<Option<Format>, RenderError> {
        Ok(None)
    }

    /// Why no more of the file is arriving, while the track waits for it.
    fn cut_off(&self) -> Option<String> {
        None
    }

    /// Lets the queued track go, even once its decoder has it. `false` only
    /// when the output has run into it: until then the loaded track ends
    /// where it would have, and nothing of the queued one is heard.
    fn cancel_next(&mut self) -> bool {
        true
    }

    /// Verifies that the file backing loaded span `of` has not changed since
    /// it was opened. Used before resuming on a kept-open output so a file
    /// rewritten during a short pause is not played under a stale identity.
    fn check_unchanged(&self, _of: u64) -> Result<(), RenderError> {
        Ok(())
    }

    /// Live output pipeline specification and ring buffer fill when the output
    /// is currently open.
    fn output_runtime(&self) -> Option<OutputRuntime> {
        None
    }

    /// Reads unreported glitch deltas on an open output purely in memory,
    /// without mutating renderer state or emitting log lines.
    fn pending_glitches(&self) -> PendingAudioGlitches {
        PendingAudioGlitches::default()
    }
}

#[cfg(test)]
pub(crate) mod fake {
    //! A renderer with no audio: tracks have the lengths a test gives
    //! them, and time passes when the test says so. It joins a queued
    //! track to the one before it only when the test asks it to, and, as
    //! the real decoder does, takes the next once it has read to within
    //! half a second of a track's end. It stamps events on the test's
    //! monotonic clock, and keeps them all for a test to hold listens to.

    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use super::{
        End, Event, FileFacts, Format, OutputMode, OutputProblemReason, Played, Progress,
        RenderError, Renderer, ReplayGain, TrackMeta, VolumeAsked, ran_on,
    };
    use crate::timekeeping::Timekeeper;

    /// What the catalog in the tests says of every file.
    pub(crate) const FACTS: FileFacts = FileFacts {
        size_bytes: 1000,
        mtime_ms: 0,
    };

    /// The output rate the fake counts frames at: one a millisecond.
    pub(crate) const RATE: u32 = 1000;

    /// What moves a test's clocks on by so many milliseconds.
    type Clocks = Arc<dyn Fn(i64) + Send + Sync>;

    /// How far ahead of the output the decoder reads: the real ring.
    const LEAD_MS: u64 = 500;

    /// The span in hand.
    #[derive(Debug, Clone)]
    struct Span {
        span: u64,
        path: PathBuf,
        /// Where its audio runs out: its end, or where its file fails.
        end: u64,
        failed: bool,
        at_ms: u64,
        frames: u64,
        began: bool,
        ended: bool,
        /// Whether its decoder has started reading ahead.
        started: bool,
    }

    impl Span {
        /// Whether the decoder has read to its end: a next queued by then
        /// is taken, though it can still be let go, and none can be queued
        /// after.
        fn read_out(&self) -> bool {
            self.ended || (self.started && self.at_ms + LEAD_MS >= self.end)
        }
    }

    /// A span the fake was given.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Given {
        pub(crate) span: u64,
        pub(crate) path: PathBuf,
        pub(crate) from_ms: u64,
        /// For a seek, the span whose track it plays.
        pub(crate) seek_of: Option<u64>,
        /// When, on the test's monotonic clock.
        pub(crate) at_ms: i64,
    }

    #[derive(Default)]
    struct State {
        lengths: HashMap<PathBuf, Result<u64, &'static str>>,
        cuts: HashMap<PathBuf, u64>,
        /// Whether the output went away.
        lost: bool,
        /// Whether the output cannot be opened.
        refused: bool,
        cancel_next: bool,
        /// How long the output plays on during the next seek, before it
        /// stops answering.
        stalls: Option<u64>,
        /// Files that are no longer what the catalog says, by path.
        replaced: HashMap<PathBuf, FileFacts>,
        /// Whether the file loaded was written to where it is.
        rewritten: bool,
        loaded: Option<Span>,
        playing: bool,
        loads: Vec<(PathBuf, u64)>,
        /// Whether a queued track is joined to the one before it.
        gapless: bool,
        /// The span queued to follow, and its track.
        next: Option<(u64, PathBuf)>,
        gain: ReplayGain,
        /// The gain each track was opened at, loaded or queued.
        gains: Vec<(PathBuf, ReplayGain)>,
        volume: Option<f32>,
        /// The clock time passes on.
        clock: Option<Arc<dyn Timekeeper>>,
        /// How long the output plays on during each call the player makes,
        /// as a callback runs while the player is busy, and what moves the
        /// test's clocks by as much.
        meanwhile: Option<(u64, Clocks)>,
        /// Whether the output went away and was let go: it then has no rate,
        /// as an output not yet opened again has none.
        gone: bool,
        /// When the output stopped asking for frames, if it did, and whether
        /// each output opened from now on stops at once too.
        stale_at: Option<i64>,
        stays_stale: bool,
        /// When it was last told to play.
        played_at: i64,
        /// Whether the output is open, and how often it was closed.
        open: bool,
        closes: usize,
        /// What the player has not drained yet, and all that was ever said.
        said: Vec<Event>,
        history: Vec<Event>,
        given: Vec<Given>,
        /// What each track loaded or queued was said to be.
        metas: Vec<TrackMeta>,
        /// Whether it stands for a device that fetches the file itself.
        direct: bool,
        /// What the output is lost to, where it was taken over.
        taken_over: Option<String>,
        /// Whether the device does not answer.
        unreachable: bool,
        /// What is done at the device after so many drains more.
        later: Option<(usize, Event)>,
        output_volume: Option<(f32, bool)>,
        /// Whether the device is waiting to start or settle.
        waiting: bool,
        /// How far into its track a file still arriving has come, if one is,
        /// and why no more of it is coming.
        arrived: Option<u64>,
        /// Why no more of it is coming.
        cut_off: Option<String>,
        /// Custom output name when overridden by a test (`"fake"` otherwise).
        name: Option<String>,
    }

    impl std::fmt::Debug for State {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("State")
                .field("loaded", &self.loaded)
                .field("next", &self.next)
                .finish_non_exhaustive()
        }
    }

    fn stamp(ms: i64) -> u64 {
        u64::try_from(ms).unwrap_or(0) * 1_000_000
    }

    impl State {
        fn now_ms(&self) -> i64 {
            self.clock.as_ref().map_or(0, |clock| clock.mono_ms())
        }

        /// How long a stale output has asked for nothing: since it stopped,
        /// or since it was told to play if that was later.
        fn silent_for(&self) -> Option<i64> {
            let since = self.stale_at?;
            let since = if self.playing {
                since.max(self.played_at)
            } else {
                since
            };
            Some(self.now_ms() - since)
        }

        /// Whether the track in hand waits for more of its file.
        fn starved(&self) -> bool {
            let span = self.loaded.as_ref().filter(|span| !span.ended);
            span.zip(self.arrived)
                .is_some_and(|(span, arrived)| span.at_ms >= arrived && arrived < span.end)
        }

        fn say(&mut self, event: Event) {
            self.history.push(event.clone());
            self.said.push(event);
        }

        /// What was done at the device takes effect there, and is said.
        fn hear(&mut self, event: Event) {
            match event {
                Event::RemotePaused => self.playing = false,
                Event::RemoteResumed => self.playing = true,
                _ => {}
            }
            self.say(event);
        }

        fn give(&mut self, span: u64, path: &Path, from_ms: u64, seek_of: Option<u64>) {
            let at_ms = self.now_ms();
            self.given.push(Given {
                span,
                path: path.to_owned(),
                from_ms,
                seek_of,
                at_ms,
            });
        }

        /// Ends the span in hand, and the one queued, as replaced at `at`.
        fn let_go(&mut self, at: u64) {
            if let Some(span) = self.loaded.take().filter(|span| !span.ended) {
                self.say(Event::Ended {
                    span: span.span,
                    played: Played::frames(span.frames, RATE),
                    at,
                    end: End::Replaced,
                });
            }
            if let Some((span, _)) = self.next.take() {
                self.say(Event::Ended {
                    span,
                    played: Played::frames(0, RATE),
                    at,
                    end: End::Replaced,
                });
            }
        }

        fn install(&mut self, span: u64, path: &Path, from_ms: u64, started: bool) {
            let length = match self.lengths.get(path) {
                Some(Ok(length)) => *length,
                _ => 0,
            };
            let cut = self.cuts.get(path).copied().filter(|cut| *cut < length);
            self.loaded = Some(Span {
                span,
                path: path.to_owned(),
                end: cut.unwrap_or(length),
                failed: cut.is_some(),
                at_ms: from_ms.min(length),
                frames: 0,
                began: false,
                ended: false,
                started,
            });
        }

        /// The span in hand reaches its end at `at`: on into the one
        /// queued, or its audio runs out.
        fn reach_end(&mut self, mut span: Span, at: u64) {
            let next = self.next.take();
            let end = match next {
                Some((next, path)) if !span.failed => {
                    self.install(next, &path, 0, true);
                    End::Joined { next }
                }
                next => {
                    if let Some((next, _)) = next {
                        self.say(Event::Ended {
                            span: next,
                            played: Played::frames(0, RATE),
                            at,
                            end: End::Replaced,
                        });
                    }
                    span.ended = true;
                    self.loaded = Some(span.clone());
                    if span.failed {
                        End::Failed("the fake cut it".to_owned())
                    } else {
                        End::Drained
                    }
                }
            };
            self.say(Event::Ended {
                span: span.span,
                played: Played::frames(span.frames, RATE),
                at,
                end,
            });
        }
    }

    /// The test's handle on the fake.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct Fake(Arc<Mutex<State>>);

    impl Fake {
        fn state(&self) -> std::sync::MutexGuard<'_, State> {
            self.0.lock().unwrap()
        }

        /// A track at `path` that is `length_ms` long.
        pub(crate) fn track(&self, path: impl Into<PathBuf>, length_ms: u64) {
            self.state().lengths.insert(path.into(), Ok(length_ms));
        }

        /// A track whose file cannot be read past `at_ms`.
        pub(crate) fn cut(&self, path: impl Into<PathBuf>, at_ms: u64) {
            self.state().cuts.insert(path.into(), at_ms);
        }

        /// Joins a queued track to the one before it, as the real output
        /// does.
        pub(crate) fn gapless(&self) {
            self.state().gapless = true;
        }

        /// Stamps what is heard on `clock`, which a test moves on after
        /// each `advance`.
        pub(crate) fn clocked(&self, clock: Arc<dyn Timekeeper>) {
            self.state().clock = Some(clock);
        }

        /// Another file takes the place of the one at `path`.
        pub(crate) fn replace(&self, path: impl Into<PathBuf>, facts: FileFacts) {
            self.state().replaced.insert(path.into(), facts);
        }

        /// The output goes away: nothing more is heard until a track is
        /// loaded again.
        pub(crate) fn lose_output(&self) {
            let mut state = self.state();
            state.lost = true;
            state.playing = false;
        }

        /// The output stops asking for frames, with no error, as a stream
        /// does that a sound server restarted under: until it is opened
        /// again, nothing is heard, it is stale a second later, and played,
        /// it stalls five seconds after it was told to.
        pub(crate) fn go_stale(&self) {
            let mut state = self.state();
            state.stale_at = Some(state.now_ms());
        }

        /// As [`go_stale`](Self::go_stale), and every output opened from now
        /// on stops as it opens.
        pub(crate) fn stay_stale(&self) {
            self.go_stale();
            self.state().stays_stale = true;
        }

        /// It stands for a network device, which fetches the file itself.
        pub(crate) fn direct(&self) {
            self.state().direct = true;
        }

        /// Changes the output name reported by [`Renderer::name`].
        pub(crate) fn set_name(&self, name: &str) {
            self.state().name = Some(name.to_owned());
        }

        /// The renderer says `event` of its device.
        pub(crate) fn remote(&self, event: Event) {
            self.state().hear(event);
        }

        /// The device advances to its queued track before the current one ends.
        pub(crate) fn skip_to_next(&self) {
            let mut state = self.state();
            let span = state.loaded.take().unwrap();
            let (next, path) = state.next.take().unwrap();
            let at = stamp(state.now_ms());
            state.install(next, &path, 0, true);
            state.say(Event::Ended {
                span: span.span,
                played: Played::frames(span.frames, RATE),
                at,
                end: End::Skipped { next },
            });
        }

        /// The renderer says `event` of its device when it is drained after
        /// `drains` times more.
        pub(crate) fn remote_after(&self, drains: usize, event: Event) {
            self.state().later = Some((drains, event));
        }

        /// The volume and the mute the output was last asked for.
        pub(crate) fn output_volume(&self) -> Option<(f32, bool)> {
            self.state().output_volume
        }

        /// Something else plays on the device now.
        pub(crate) fn take_over(&self, source: &str) {
            self.state().taken_over = Some(source.to_owned());
            self.lose_output();
        }

        /// The device does not answer: no track can be loaded on it.
        pub(crate) fn unreachable(&self, unreachable: bool) {
            self.state().unreachable = unreachable;
        }

        /// Whether the device is waiting to start or settle.
        pub(crate) fn set_waiting(&self, waiting: bool) {
            self.state().waiting = waiting;
        }

        /// What each track loaded or queued was said to be, in order.
        pub(crate) fn metas(&self) -> Vec<TrackMeta> {
            self.state().metas.clone()
        }

        /// How often the output was closed.
        pub(crate) fn closes(&self) -> usize {
            self.state().closes
        }

        /// The output cannot be opened while `refused`: every load fails
        /// as the output's fault.
        pub(crate) fn refuse_output(&self, refused: bool) {
            self.state().refused = refused;
        }

        pub(crate) fn cancel_next(&self) {
            self.state().cancel_next = true;
        }

        /// The next seek plays on for `ms`, as the output did before it
        /// stopped answering, and then fails as the output's fault.
        pub(crate) fn stall_at_seek(&self, ms: u64) {
            self.state().stalls = Some(ms);
        }

        /// The file loaded is written to where it is.
        pub(crate) fn rewrite_loaded(&self) {
            self.state().rewritten = true;
        }

        /// A file at `path` that cannot be opened, for `reason`.
        pub(crate) fn broken(&self, path: impl Into<PathBuf>, reason: &'static str) {
            self.state().lengths.insert(path.into(), Err(reason));
        }

        /// The file loaded, or loaded next, has come this far into its track.
        pub(crate) fn arrived(&self, ms: u64) {
            let mut state = self.state();
            (state.arrived, state.cut_off) = (Some(ms), None);
        }

        /// No more of the file that is arriving is coming.
        pub(crate) fn cut_off(&self, why: &str) {
            self.state().cut_off = Some(why.to_owned());
        }

        /// Refuses a place in a track that has not come as far.
        fn has_arrived(state: &State, at_ms: u64) -> Result<(), RenderError> {
            match state.arrived {
                Some(arrived) if at_ms >= arrived => Err(RenderError::new(
                    crate::audio::NOT_ARRIVED,
                    "the fake says so",
                )),
                _ => Ok(()),
            }
        }

        /// Lets `ms` of time pass from the clock's now: a playing track is
        /// heard for that long, up to its end, and on into a queued track
        /// joined to it.
        pub(crate) fn advance(&self, ms: u64) {
            let mut state = self.state();
            let base = state.now_ms();
            let at = |elapsed: u64| stamp(base + i64::try_from(elapsed).unwrap_or(0));
            let mut elapsed = 0;
            while state.playing && !state.lost && state.stale_at.is_none() && elapsed < ms {
                let Some(mut span) = state.loaded.clone().filter(|span| !span.ended) else {
                    break;
                };
                let here = span.end.min(state.arrived.unwrap_or(u64::MAX));
                let heard = (ms - elapsed).min(here.saturating_sub(span.at_ms));
                if heard > 0 && !span.began {
                    span.began = true;
                    state.say(Event::Began {
                        span: span.span,
                        at: at(elapsed),
                    });
                }
                span.at_ms += heard;
                span.frames += heard * u64::from(RATE) / 1000;
                elapsed += heard;
                if span.at_ms < span.end {
                    state.loaded = Some(span);
                    break;
                }
                state.reach_end(span, at(elapsed));
            }
        }

        /// The output plays on for `ms` during each call the player makes,
        /// as its callback does while the player is busy; `clocks` moves the
        /// test's clocks on by as much.
        pub(crate) fn meanwhile(&self, ms: u64, clocks: impl Fn(i64) + Send + Sync + 'static) {
            self.state().meanwhile = Some((ms, Arc::new(clocks)));
        }

        fn plays_on(&self) {
            let meanwhile = self.state().meanwhile.clone();
            if let Some((ms, clocks)) = meanwhile {
                self.advance(ms);
                clocks(i64::try_from(ms).unwrap_or(0));
            }
        }

        /// Whether the output is playing.
        pub(crate) fn playing(&self) -> bool {
            let state = self.state();
            state.playing && state.loaded.is_some()
        }

        /// Every load, with the position it started at.
        pub(crate) fn loads(&self) -> Vec<(PathBuf, u64)> {
            self.state().loads.clone()
        }

        /// The gain each track was opened at, loaded or queued, in order.
        pub(crate) fn gains(&self) -> Vec<(PathBuf, ReplayGain)> {
            self.state().gains.clone()
        }

        /// The volume the output was last given.
        pub(crate) fn volume(&self) -> Option<f32> {
            self.state().volume
        }

        /// The track queued to follow, if one is.
        pub(crate) fn queued(&self) -> Option<PathBuf> {
            self.state().next.as_ref().map(|(_, path)| path.clone())
        }

        /// How long the span in hand has still to play, while it plays.
        pub(crate) fn left(&self) -> Option<u64> {
            let state = self.state();
            let span = state.loaded.as_ref().filter(|span| !span.ended)?;
            state.playing.then(|| span.end.saturating_sub(span.at_ms))
        }

        /// The track the output plays, while its audio lasts.
        pub(crate) fn in_hand(&self) -> Option<PathBuf> {
            let state = self.state();
            let span = state.loaded.as_ref().filter(|span| !span.ended)?;
            Some(span.path.clone())
        }

        /// All the fake has said, and every span it was given.
        pub(crate) fn timeline(&self) -> (Vec<Event>, Vec<Given>) {
            let state = self.state();
            (state.history.clone(), state.given.clone())
        }

        /// The renderer the player is given.
        pub(crate) fn renderer(&self) -> Box<dyn Renderer> {
            Box::new(self.clone())
        }

        fn length_of(state: &State, path: &Path, facts: FileFacts) -> Result<u64, RenderError> {
            let length = match state.lengths.get(path) {
                Some(Ok(length)) => *length,
                Some(Err(reason)) => return Err(RenderError::new(reason, "the fake says so")),
                None => return Err(RenderError::new("missing", "no such fake track")),
            };
            if state.replaced.get(path).copied().unwrap_or(FACTS) != facts {
                return Err(RenderError::new("file_changed", "another file is there"));
            }
            Ok(length)
        }
    }

    fn format(length: u64) -> Format {
        Format {
            codec: "fake".to_owned(),
            sample_rate_hz: 44_100,
            channels: 2,
            bits: Some(16),
            duration_ms: Some(length),
        }
    }

    impl Renderer for Fake {
        fn rate(&self) -> u32 {
            if self.state().gone { 0 } else { RATE }
        }

        fn name(&self) -> String {
            self.state()
                .name
                .clone()
                .unwrap_or_else(|| "fake".to_owned())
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
            self.plays_on();
            let mut state = self.state();
            if std::mem::take(&mut state.cancel_next) {
                return Err(RenderError::cancelled());
            }
            // A file that cannot be read says so first, as one whose copy is
            // nowhere to be reached does before any output is opened.
            let length = Self::length_of(&state, path, facts)?;
            if state.refused {
                return Err(RenderError::new("output", "no output device is there"));
            }
            if state.unreachable {
                return Err(RenderError::output(
                    OutputProblemReason::Unreachable,
                    None,
                    "the device does not answer",
                ));
            }
            let now = stamp(state.now_ms());
            state.let_go(now);
            state.taken_over = None;
            state.rewritten = false;
            (state.lost, state.gone) = (false, false);
            state.stale_at = state.stays_stale.then(|| state.now_ms());
            state.open = true;
            state.playing = false;
            state.give(span, path, start_ms, None);
            state.metas.push(meta.clone());
            state.install(span, path, start_ms, false);
            state.loads.push((path.to_owned(), start_ms));
            let gain = state.gain;
            state.gains.push((path.to_owned(), gain));
            Ok(format(length))
        }

        fn load_arriving(
            &mut self,
            path: &Path,
            _: &Arc<super::Arriving>,
            meta: &TrackMeta,
            start_ms: u64,
            span: u64,
        ) -> Result<Format, RenderError> {
            Self::has_arrived(&self.state(), start_ms)?;
            self.load(path, FACTS, meta, start_ms, span)
        }

        fn cut_off(&self) -> Option<String> {
            let state = self.state();
            state.cut_off.clone().filter(|_| state.starved())
        }

        fn play(&mut self) {
            self.plays_on();
            let mut state = self.state();
            state.playing = true;
            state.played_at = state.now_ms();
            if let Some(span) = &mut state.loaded {
                span.started = true;
            }
        }

        fn pause(&mut self) {
            self.plays_on();
            self.state().playing = false;
        }

        fn seek(&mut self, of: u64, position_ms: u64, span: u64) -> Result<(), RenderError> {
            self.plays_on();
            if std::mem::take(&mut self.state().cancel_next) {
                return Err(RenderError::cancelled());
            }
            let stalls = self.state().stalls.take();
            if let Some(ms) = stalls {
                self.advance(ms);
                return Err(RenderError::new("output", "the output stopped answering"));
            }
            let mut state = self.state();
            if state.stale_at.is_some() {
                return Err(RenderError::new("output", "the output stopped answering"));
            }
            if state.rewritten {
                return Err(RenderError::new("file_changed", "it was written to"));
            }
            let Some(track) = state.given.iter().find(|given| given.span == of) else {
                return Err(RenderError::new("output", "no such span"));
            };
            let path = track.path.clone();
            Self::has_arrived(&state, position_ms)?;
            let (now, playing) = (stamp(state.now_ms()), state.playing);
            state.let_go(now);
            state.give(span, &path, position_ms, Some(of));
            state.install(span, &path, position_ms, playing);
            Ok(())
        }

        fn unload(&mut self) {
            self.plays_on();
            let mut state = self.state();
            let now = stamp(state.now_ms());
            state.let_go(now);
            state.playing = false;
            // A lost output is let go, as `LocalAudioBackend` lets it go.
            state.gone |= state.lost;
        }

        fn check_unchanged(&self, of: u64) -> Result<(), RenderError> {
            let mut state = self.state();
            if std::mem::take(&mut state.cancel_next) {
                return Err(RenderError::cancelled());
            }
            if state.rewritten && state.loaded.as_ref().is_some_and(|span| span.span == of) {
                return Err(RenderError::new("file_changed", "it was written to"));
            }
            Ok(())
        }

        fn drain(&mut self) -> Vec<Event> {
            let mut state = self.state();
            if let Some((left, event)) = state.later.take() {
                if left == 0 {
                    state.hear(event);
                } else {
                    state.later = Some((left - 1, event));
                }
            }
            std::mem::take(&mut state.said)
        }

        fn set_output_volume(&mut self, volume: f32, muted: bool, _: VolumeAsked) {
            let direct = {
                let mut state = self.state();
                state.output_volume = Some((volume, muted));
                state.direct
            };
            // A device has a mute of its own.
            self.set_volume(if muted && !direct { 0.0 } else { volume });
        }

        fn mode(&self) -> OutputMode {
            if self.state().direct {
                OutputMode::Direct
            } else {
                OutputMode::Shared
            }
        }

        fn lost(&self) -> Option<RenderError> {
            let why = self.progress().lost?;
            let source = self.state().taken_over.clone();
            let reason = match source {
                Some(_) => OutputProblemReason::TakenOver,
                None => OutputProblemReason::Lost,
            };
            Some(RenderError::output(reason, source, why))
        }

        fn close(&mut self) -> bool {
            self.unload();
            let mut state = self.state();
            if std::mem::take(&mut state.open) {
                state.closes += 1;
            }
            true
        }

        fn stale(&self) -> bool {
            self.state().silent_for() >= Some(1_000)
        }

        fn progress(&self) -> Progress {
            let state = self.state();
            let (span, frames) = state
                .loaded
                .as_ref()
                .filter(|span| !span.ended)
                .map_or((0, 0), |span| (span.span, span.frames));
            let stalled = state.silent_for() >= Some(5_000) && state.playing;
            Progress {
                span,
                played: Played::frames(frames, RATE),
                waiting: span != 0 && (state.waiting || state.starved()),
                starved: state.starved(),
                lost: if state.lost && state.taken_over.is_some() {
                    Some("something else plays on the device")
                } else if state.lost {
                    Some("the output went away")
                } else {
                    stalled.then_some("the output stopped taking sound")
                },
            }
        }

        fn now(&self) -> u64 {
            stamp(self.state().now_ms())
        }

        fn set_replay_gain(&mut self, gain: ReplayGain) {
            self.state().gain = gain;
        }

        fn set_volume(&mut self, volume: f32) {
            self.state().volume = Some(volume);
        }

        fn queue_next(
            &mut self,
            path: &Path,
            facts: FileFacts,
            meta: &TrackMeta,
            span: u64,
        ) -> Result<Option<Format>, RenderError> {
            self.plays_on();
            let mut state = self.state();
            let open = state
                .loaded
                .as_ref()
                .is_some_and(|loaded| !loaded.read_out());
            if !state.gapless || state.next.is_some() || !open {
                return Ok(None);
            }
            let length = Self::length_of(&state, path, facts)?;
            state.give(span, path, 0, None);
            state.metas.push(meta.clone());
            state.next = Some((span, path.to_owned()));
            let gain = state.gain;
            state.gains.push((path.to_owned(), gain));
            Ok(Some(format(length)))
        }

        fn cancel_next(&mut self) -> bool {
            self.plays_on();
            let mut state = self.state();
            if ran_on(&state.said) {
                return false;
            }
            if let Some((span, _)) = state.next.take() {
                let at = stamp(state.now_ms());
                state.say(Event::Ended {
                    span,
                    played: Played::frames(0, RATE),
                    at,
                    end: End::Replaced,
                });
            }
            true
        }
    }
}
