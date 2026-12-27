//! The audio pipeline: a decode thread per ring, a ring, and an output
//! that drives the real-time callback. See "Audio pipeline" in
//! docs/internals/playback.md.
//!
//! ```text
//! control (the player)   load / seek / unload, queue next, play / pause ↓   events, progress ↑
//!    │ messages and rings down, events up, through lock-free queues
//! decode thread          file → Symphonia → gain → channels → rubato → ring (about 0.5 s)
//!    │                   then the next track, joined, with a marker where it begins
//! output callback        ring → fade, volume → device; says when each span began and ended
//! ```
//!
//! The output is the system's default device ([`Output::Default`], where
//! the build has one) or the null output, which hands frames to nothing at
//! real-time speed or a multiple of it, for the tests and for a run that
//! must make no sound.

pub(crate) mod decode;
#[cfg(all(
    feature = "audio-output",
    any(target_os = "macos", target_os = "ios", target_os = "linux", windows)
))]
mod device;
mod null;
pub(crate) mod output;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rtrb::{Consumer, Producer, RingBuffer};

pub(crate) use self::decode::NOT_ARRIVED;
use self::decode::{Opened, OutputSpec, Source};
#[cfg(any(test, feature = "test-support"))]
pub use self::null::StepDriver;
use self::output::{Callback, EVENTS, Feed, Gate, Marker, Message, Shared};
pub use self::output::{HostAudio, VolumeCurve};
use crate::arriving::{Arriving, GaveUp, Starving, Wait};
use crate::renderer::{
    End, Event, FileFacts, Format, OpenCancel, OpenScope, OutputRuntime, PendingAudioGlitches,
    Played, Progress, RenderError, Renderer, ReplayGain, TrackMeta, ran_on,
};

/// Default timeout for opening an OS audio output device before declaring it
/// unreachable and isolating the stalled device thread.
#[cfg(all(
    feature = "audio-output",
    any(target_os = "macos", target_os = "ios", target_os = "linux", windows)
))]
pub(super) const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(any(test, feature = "test-support"))]
type OpenerFn =
    dyn Fn(Output, VolumeCurve, &OpenScope<'_>) -> Result<AudioRenderer, RenderError> + Send + Sync;

/// Custom audio output opener hook (used by stalled-open integration tests).
#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct OutputOpener(Arc<OpenerFn>);

#[cfg(any(test, feature = "test-support"))]
impl std::fmt::Debug for OutputOpener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OutputOpener")
    }
}

#[cfg(any(test, feature = "test-support"))]
impl OutputOpener {
    /// Wraps a closure that opens an [`AudioRenderer`] and observes `OpenScope`.
    pub fn new(
        f: impl Fn(Output, VolumeCurve, &OpenScope<'_>) -> Result<AudioRenderer, RenderError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Self(Arc::new(f))
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "audio callback is lock-free and allocation-free, \
              so control and decode threads back off briefly while the ring drains"
)]
fn wait_audio_step(duration: Duration) {
    std::thread::sleep(duration);
}

/// How much audio the ring between the decode thread and the output holds.
const RING_MS: u32 = 500;
/// How long the decode thread parks when the ring buffer is full (10x fewer
/// wakeups than 5 ms polling while keeping 90% of the 500 ms ring buffered;
/// `Decoder::stop` unparks it immediately on stop/seek).
const FILL_WAIT: Duration = Duration::from_millis(50);

/// How long a change waits for the output to take it.
const OUTPUT_WAIT: Duration = Duration::from_secs(2);

/// How long an output told to play may ask for no frames before it counts
/// as lost. A sound server whose device goes away may leave a stream
/// waiting with no error, as PipeWire is expected to when its only sink is
/// unplugged.
/// See "Audio pipeline" in docs/internals/playback.md.
const STALL: Duration = Duration::from_secs(5);

/// How long an output may ask for no frames, while not told to play or
/// since it was told to, before its stream counts as stale. A device asks
/// every few milliseconds whether anything plays or not, so a second of
/// nothing is a stream that will not ask again, as an ALSA stream left
/// behind by a restarted PipeWire is. See "Audio pipeline" in
/// docs/internals/playback.md.
const STALE: Duration = Duration::from_secs(1);

/// What the player is told when the output went away, by a stream error.
const WENT_AWAY: &str = "the output went away";

/// What the player is told when the output stopped asking for sound.
const STALLED: &str = "the output stopped taking sound";

/// Which output a player renders through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// The system's default output device.
    Default,
    /// Nothing: frames are handed to no device, at `speed` times real
    /// time.
    Null {
        /// How many times faster than real time.
        speed: u32,
    },
}

impl Output {
    /// Whether this build can open the system's output device.
    pub const fn has_device() -> bool {
        cfg!(all(
            feature = "audio-output",
            any(
                target_os = "macos",
                target_os = "ios",
                target_os = "linux",
                windows
            )
        ))
    }
}

/// What keeps an output running. Dropping it stops the output.
trait Running: Send + std::fmt::Debug {
    /// Wakes a stepped output's control responder when a control message is
    /// queued. Real-time device and paced null outputs ignore this.
    #[cfg(any(test, feature = "test-support"))]
    fn notify_control(&self) {}
}

/// A local diagnostic collected on the renderer's control thread.
#[derive(Debug)]
pub enum AudioDiagnostic {
    /// Counts since the previous report. Times use the output's clock.
    Callback {
        rate_hz: u32,
        installed_span: u64,
        delta: CallbackGlitches,
        total: CallbackGlitches,
    },
    /// Stream errors since the last report and the latest sampled backend error.
    Stream {
        count: u64,
        total: u64,
        kind: String,
        message: String,
    },
    /// Packets the decoder skipped in a span that otherwise completed.
    SkippedPackets { span: u64, bad_packets: u64 },
}

/// Ring starvation, scheduling gaps and queue overflow on one output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallbackGlitches {
    pub underruns: u64,
    pub underrun_frames: u64,
    pub last_underrun_ns: u64,
    pub late_callbacks: u64,
    pub last_callback_gap_ns: u64,
    pub last_late_prev_requested_frames: u64,
    pub last_late_requested_frames: u64,
    pub last_late_interval_ns: u64,
    pub last_late_render_ns: u64,
    pub dropped_events: u64,
}

impl CallbackGlitches {
    fn since(self, before: Self) -> Option<Self> {
        (self != before).then(|| Self {
            underruns: self.underruns - before.underruns,
            underrun_frames: self.underrun_frames - before.underrun_frames,
            late_callbacks: self.late_callbacks - before.late_callbacks,
            dropped_events: self.dropped_events - before.dropped_events,
            ..self
        })
    }
}

#[derive(Clone)]
struct Report(Arc<dyn Fn(AudioDiagnostic) + Send + Sync>);

impl Report {
    fn new(report: impl Fn(AudioDiagnostic) + Send + Sync + 'static) -> Self {
        Self(Arc::new(report))
    }

    fn emit(&self, diagnostic: AudioDiagnostic) {
        (self.0)(diagnostic);
    }
}

impl Default for Report {
    fn default() -> Self {
        Self(Arc::new(|_| {}))
    }
}

impl std::fmt::Debug for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Report(..)")
    }
}

/// A single backend error retained without formatting it on the stream thread.
trait StreamErrors: Send + std::fmt::Debug {
    fn sample(&mut self) -> Option<(String, String)>;
}

/// Where a decode thread finds the track to join after the one it is
/// decoding. It looks once, as that one ends, and never waits: with none
/// there, it closes the handoff and finishes.
#[derive(Debug, Default)]
struct Handoff(Mutex<Slot>);

#[derive(Default)]
struct Slot {
    next: Option<(u64, Source)>,
    skipped: Vec<(u64, u64)>,
    /// Set as the decode thread finishes: nothing more joins its ring.
    closed: bool,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slot")
            .field("next", &self.next.as_ref().map(|(span, _)| span))
            .field("closed", &self.closed)
            .finish()
    }
}

impl Handoff {
    fn lock(&self) -> Option<MutexGuard<'_, Slot>> {
        self.0.lock().ok()
    }

    /// Offers the track to join after the one being decoded. Whether it
    /// was taken: a thread that has finished takes nothing more.
    fn offer(&self, span: u64, source: Source) -> bool {
        self.lock().is_some_and(|mut slot| {
            if !slot.closed {
                slot.next = Some((span, source));
            }
            !slot.closed
        })
    }

    /// Takes back a track offered, if the thread has not taken it.
    fn withdraw(&self) -> bool {
        self.lock().and_then(|mut s| s.next.take()).is_some()
    }

    /// The track to join, or none and the handoff closed, at once.
    fn take_or_close(&self) -> Option<(u64, Source)> {
        let mut slot = self.lock()?;
        let next = slot.next.take();
        slot.closed |= next.is_none();
        next
    }

    fn close(&self) {
        if let Some(mut slot) = self.lock() {
            slot.closed = true;
        }
    }
}

/// A decode thread and the ring it fills: a track and those joined after
/// it. It starts when the output first plays, so a track loaded paused
/// takes the next one queued before its decoder can reach its end.
struct Decoder {
    spec: OutputSpec,
    ring_capacity_frames: u64,
    stop: Arc<AtomicBool>,
    handoff: Arc<Handoff>,
    gate: Arc<Gate>,
    starving: Arc<Starving>,
    unstarted: Option<(Source, RingStream)>,
    thread: Option<JoinHandle<Result<(), RenderError>>>,
    failed: Option<String>,
}

impl std::fmt::Debug for Decoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Decoder")
            .field("started", &self.unstarted.is_none())
            .field("handoff", &self.handoff)
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

impl Decoder {
    /// A decoder of `source`, not started, and the feed the callback plays
    /// its ring from.
    fn new(span: u64, source: Source, spec: OutputSpec) -> (Self, Feed) {
        let capacity_frames = usize::try_from(spec.rate * RING_MS / 1000).unwrap_or(24_000);
        let capacity = capacity_frames * spec.channels;
        let (producer, ring) = RingBuffer::<f32>::new(capacity);
        let (marks, markers) = RingBuffer::<Marker>::new(4);
        let stop = Arc::new(AtomicBool::new(false));
        let handoff = Arc::new(Handoff::default());
        let gate = Arc::new(Gate::default());
        let starving = Arc::new(Starving::default());
        let stream = RingStream {
            span,
            producer,
            marks,
            handoff: Arc::clone(&handoff),
            stop: Arc::clone(&stop),
            starving: Arc::clone(&starving),
            channels: spec.channels,
        };
        let decoder = Self {
            spec,
            ring_capacity_frames: u64::try_from(capacity_frames).unwrap_or(0),
            stop,
            handoff,
            gate: Arc::clone(&gate),
            starving: Arc::clone(&starving),
            unstarted: Some((source, stream)),
            thread: None,
            failed: None,
        };
        (
            decoder,
            Feed {
                ring,
                markers,
                gate,
                starving,
            },
        )
    }

    /// Starts decoding, if it has not started.
    fn start(&mut self) {
        let Some((source, mut stream)) = self.unstarted.take() else {
            return;
        };
        let spec = self.spec;
        stream.plays(&source);
        let spawned = std::thread::Builder::new()
            .name("ritornel-decode".to_owned())
            .spawn(move || {
                let stop = Arc::clone(&stream.stop);
                let decoded = decode::run_joined(source, spec, &stop, &mut stream);
                stream.handoff.close();
                stream.starving.fed();
                decoded
                // The producer goes with the thread: the callback sees the
                // ring abandoned, and once it is empty the track has ended.
            });
        match spawned {
            Ok(thread) => self.thread = Some(thread),
            Err(error) => {
                self.handoff.close();
                self.failed = Some(error.to_string());
            }
        }
    }

    fn report_skipped(&self, report: &Report) {
        let Some(skipped) = self
            .handoff
            .lock()
            .map(|mut s| std::mem::take(&mut s.skipped))
        else {
            return;
        };
        for (span, bad_packets) in skipped {
            report.emit(AudioDiagnostic::SkippedPackets { span, bad_packets });
        }
    }

    /// Stops the thread and waits for it.
    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.unstarted = None;
        self.handoff.close();
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
        self.join();
    }

    /// Waits for the thread, keeping why it failed, if it did.
    fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            match thread.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.failed = Some(error.to_string()),
                Err(_) => self.failed = Some("the decoder stopped unexpectedly".to_owned()),
            }
        }
    }
}

/// A track queued to follow the one in hand.
#[derive(Debug)]
struct Queued {
    span: u64,
    opened: Arc<Opened>,
    gain: ReplayGain,
    source_rate_hz: u32,
}

/// A ring, the decoder filling it, and the tracks in it.
#[derive(Debug)]
struct Decoding {
    /// The span in hand, last, and the one that ran into it, if one did:
    /// each with its track's file, held open for a seek, its gain, and its
    /// decoded source sample rate.
    spans: Vec<(u64, Arc<Opened>, ReplayGain, u32)>,
    decoder: Decoder,
    next: Option<Queued>,
    /// Whether the ring was cut where a track let go began: its decoder
    /// runs on into that track, and has not failed by stopping there.
    cut: bool,
}

/// The control side's ends of the queues to and from a callback.
#[derive(Debug)]
struct Ends {
    control: Producer<Message>,
    retired: Consumer<Feed>,
    events: Consumer<Event>,
    stream_errors: Option<Box<dyn StreamErrors>>,
}

/// The queues between the control side and a callback.
fn queues(spec: OutputSpec, shared: &Arc<Shared>) -> (Ends, Callback) {
    let (control, inbox) = RingBuffer::new(64);
    let (retire, retired) = RingBuffer::new(64);
    let (say, events) = RingBuffer::new(EVENTS);
    let callback = Callback::new(
        inbox,
        retire,
        say,
        Arc::clone(shared),
        spec.rate,
        spec.channels,
    );
    let ends = Ends {
        control,
        retired,
        events,
        stream_errors: None,
    };
    (ends, callback)
}

/// A renderer that plays through an output.
#[derive(Debug)]
pub struct AudioRenderer {
    name: String,
    spec: OutputSpec,
    ends: Ends,
    shared: Arc<Shared>,
    decoding: Option<Decoding>,
    /// Outgoing decoder held while `seek` installs its replacement, so an
    /// `abandon` mid-seek can still attribute a failure on it and stop it.
    retiring: Option<Decoding>,
    report: Report,
    last_report: Option<Instant>,
    reported_glitches: CallbackGlitches,
    reported_stream_errors: u64,
    gain: ReplayGain,
    volume_curve: VolumeCurve,
    /// Whether the output was last told to play.
    playing: bool,
    /// When it was, on the output's clock.
    played_at: u64,
    /// `Play` messages sent to the callback.
    plays: u64,
    /// How long it may ask for no frames while playing: [`STALL`], but for
    /// a test.
    stall_after: Duration,
    /// When it was opened, on its clock.
    opened_at: u64,
    /// How long it may ask for no frames while not playing before it is
    /// stale: [`STALE`], but for a test.
    stale_after: Duration,
    /// What the output said, as the renderer has read it, and what the
    /// renderer says itself, in order, until drained.
    said: Vec<Event>,
    /// Spans the renderer took that have not ended.
    given: Vec<u64>,
    /// Why the last ring let go had stopped short, for an end of it the
    /// output says late.
    failed: Option<(u64, String)>,
    // Dropped before retiring `decoding` and `retiring` in `abandon` and
    // `Drop`. If an OS callback still outlives the stream handle (CoreAudio
    // monitor/session upgrades or a `stop_within` timeout), it may observe the
    // abandoned ring, but `collect()` guarantees its late events are never read
    // once `None`.
    running: Option<Box<dyn Running>>,
    #[cfg(test)]
    meanwhile: Option<Meanwhile>,
}

/// Test-only seam run between the initial `collect()` and `send(Clear)` /
/// `begin()` in healthy `unload()` and `seek()`. Existing hooks cannot reach
/// that window deterministically: `Running::notify_control` fires only after
/// `Clear`/`Install` is already in `ends.control` (where `take_messages` caps
/// the outgoing fade at `before_join` so the callback never crosses into the
/// queued span), and `Report` fires inside `collect_from_output` before
/// `ends.events` is popped.
#[cfg(test)]
struct Meanwhile(Box<dyn FnOnce() + Send>);

#[cfg(test)]
impl std::fmt::Debug for Meanwhile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Meanwhile(..)")
    }
}

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Install { .. } => "Install",
            Self::Clear => "Clear",
            Self::Play(_) => "Play",
            Self::Pause => "Pause",
            Self::Volume(_) => "Volume",
        })
    }
}

impl AudioRenderer {
    /// Opens an output with the default [`VolumeCurve`].
    pub fn open(output: Output) -> Result<Self, RenderError> {
        Self::open_with_curve(output, VolumeCurve::default())
    }

    /// Opens an output using `volume_curve` to scale the player's volume.
    pub fn open_with_curve(output: Output, volume_curve: VolumeCurve) -> Result<Self, RenderError> {
        let cancel = Arc::new(OpenCancel::default());
        let scope = cancel.enter()?;
        Self::open_with_cancel(
            output,
            volume_curve,
            HostAudio::unmanaged(),
            &cancel,
            &scope,
        )
    }

    fn open_with_cancel(
        output: Output,
        volume_curve: VolumeCurve,
        host: HostAudio,
        cancel: &Arc<OpenCancel>,
        scope: &OpenScope<'_>,
    ) -> Result<Self, RenderError> {
        match output {
            Output::Null { speed } => {
                let spec = OutputSpec {
                    rate: 48_000,
                    channels: 2,
                };
                Self::null_with_host(spec, speed, volume_curve, host, None, None)
            }
            Output::Default => Self::open_device(
                Arc::new(Shared::with_host(host)),
                volume_curve,
                cancel,
                scope,
            ),
        }
    }

    #[cfg(test)]
    fn null(
        spec: OutputSpec,
        speed: u32,
        volume_curve: VolumeCurve,
        tap: Option<null::Tap>,
        hold: Option<Arc<null::Hold>>,
    ) -> Result<Self, RenderError> {
        Self::null_with_host(spec, speed, volume_curve, HostAudio::unmanaged(), tap, hold)
    }

    fn null_with_host(
        spec: OutputSpec,
        speed: u32,
        volume_curve: VolumeCurve,
        host: HostAudio,
        tap: Option<null::Tap>,
        hold: Option<Arc<null::Hold>>,
    ) -> Result<Self, RenderError> {
        let shared = Arc::new(Shared::with_host(host));
        let (ends, callback) = queues(spec, &shared);
        let running = null::start(callback, spec, speed.max(1), tap, hold)?;
        Ok(Self::new(
            "null".to_owned(),
            spec,
            ends,
            shared,
            volume_curve,
            Box::new(running),
        ))
    }

    /// A null output of this rate and these channels that keeps every
    /// frame it is handed, for a test to read.
    #[cfg(test)]
    pub(crate) fn tapped(spec: OutputSpec, speed: u32) -> Result<(Self, null::Tap), RenderError> {
        Self::tapped_with_curve(spec, speed, VolumeCurve::default())
    }

    /// As [`tapped`](Self::tapped), with a chosen [`VolumeCurve`].
    #[cfg(test)]
    pub(crate) fn tapped_with_curve(
        spec: OutputSpec,
        speed: u32,
        volume_curve: VolumeCurve,
    ) -> Result<(Self, null::Tap), RenderError> {
        let tap = null::Tap::default();
        Ok((
            Self::null(spec, speed, volume_curve, Some(Arc::clone(&tap)), None)?,
            tap,
        ))
    }

    /// As [`tapped`](Self::tapped), and the output holds once it has
    /// handed over `at` frames, until the test lets it go.
    #[cfg(test)]
    fn held(
        spec: OutputSpec,
        speed: u32,
        at: u64,
    ) -> Result<(Self, null::Tap, Arc<null::Hold>), RenderError> {
        let (tap, hold) = (null::Tap::default(), null::Hold::at(at));
        let renderer = Self::null(
            spec,
            speed,
            VolumeCurve::default(),
            Some(Arc::clone(&tap)),
            Some(Arc::clone(&hold)),
        )?;
        Ok((renderer, tap, hold))
    }

    #[cfg(all(
        feature = "audio-output",
        any(target_os = "macos", target_os = "ios", target_os = "linux", windows)
    ))]
    fn open_device(
        shared: Arc<Shared>,
        volume_curve: VolumeCurve,
        cancel: &Arc<OpenCancel>,
        scope: &OpenScope<'_>,
    ) -> Result<Self, RenderError> {
        let (running, spec, ends) = device::start(&shared, queues, cancel, scope)?;
        Ok(Self::new(
            running.name(),
            spec,
            ends,
            shared,
            volume_curve,
            Box::new(running),
        ))
    }

    #[cfg(not(all(
        feature = "audio-output",
        any(target_os = "macos", target_os = "ios", target_os = "linux", windows)
    )))]
    fn open_device(
        _shared: Arc<Shared>,
        _volume_curve: VolumeCurve,
        _cancel: &Arc<OpenCancel>,
        _scope: &OpenScope<'_>,
    ) -> Result<Self, RenderError> {
        Err(RenderError::new(
            "output",
            "this build has no audio output: it was built without the audio-output feature, or \
             for a system it does not cover",
        ))
    }

    fn new(
        name: String,
        spec: OutputSpec,
        ends: Ends,
        shared: Arc<Shared>,
        volume_curve: VolumeCurve,
        running: Box<dyn Running>,
    ) -> Self {
        Self {
            name,
            spec,
            ends,
            shared,
            decoding: None,
            retiring: None,
            report: Report::default(),
            last_report: None,
            reported_glitches: CallbackGlitches::default(),
            reported_stream_errors: 0,
            gain: ReplayGain::Off,
            volume_curve,
            playing: false,
            played_at: 0,
            plays: 0,
            stall_after: STALL,
            opened_at: output::now(),
            stale_after: STALE,
            said: Vec::new(),
            given: Vec::new(),
            failed: None,
            running: Some(running),
            #[cfg(test)]
            meanwhile: None,
        }
    }

    /// Why the output can play no more, if it cannot: it went away, it
    /// stopped answering, or it stopped asking for frames while told to
    /// play. A stall is marked lost here, for good, as a stream error is
    /// marked where it is heard, so a device that comes back is not played
    /// through until the output is opened again.
    fn lost(&self) -> Option<&'static str> {
        if self.running.is_none() {
            return Some("the output stopped answering");
        }
        if self.shared.lost.load(Ordering::SeqCst) || self.shared.host.is_lost() {
            return Some(WENT_AWAY);
        }
        if self.stalled() {
            self.shared.stalled.store(true, Ordering::SeqCst);
        }
        self.shared
            .stalled
            .load(Ordering::SeqCst)
            .then_some(STALLED)
    }

    /// Whether the output, told to play, has asked for no frames for
    /// [`stall_after`](Self::stall_after): since it last asked, or since it
    /// was told to play if that was later.
    fn stalled(&self) -> bool {
        self.playing
            && !self.shared.host.is_held()
            && self.silent_since(self.played_at) >= self.stall_after
    }

    /// How long the output has asked for no frames: since it last asked,
    /// or since `since` if that was later.
    fn silent_since(&self, since: u64) -> Duration {
        // Now first: a callback that runs between the two reads then counts.
        let now = output::now();
        let asked = self.shared.asked_until.load(Ordering::SeqCst);
        Duration::from_nanos(now.saturating_sub(asked.max(since)))
    }

    /// When the output last took frames, on its clock: when the last it
    /// asked for are done, or now if it never asked. `heard` is when the
    /// last frame of a span is done, where that is known, which leaves out
    /// any silence the output took after it. Either may be a moment ahead
    /// of now, as the output stamps a buffer for when it will play, and so
    /// never before the span's own `Began`.
    fn last_taken(&self, heard: u64) -> u64 {
        match (heard, self.shared.asked_until.load(Ordering::SeqCst)) {
            (0, 0) => output::now(),
            (0, at) | (at, _) => at,
        }
    }

    /// Sends a message to the callback, and says whether it went. The
    /// queue is far larger than the messages in flight; a full one waits
    /// for the callback to read, and one that stays full is an output that
    /// stopped answering.
    fn send(&mut self, mut message: Message) -> bool {
        if self.running.is_none() {
            return false;
        }
        let deadline = Instant::now() + OUTPUT_WAIT;
        loop {
            match self.ends.control.push(message) {
                Ok(()) => {
                    #[cfg(any(test, feature = "test-support"))]
                    if let Some(running) = &self.running {
                        running.notify_control();
                    }
                    return true;
                }
                Err(rtrb::PushError::Full(back)) if Instant::now() < deadline => {
                    message = back;
                    wait_audio_step(Duration::from_millis(1));
                }
                Err(_) => {
                    self.abandon();
                    return false;
                }
            }
        }
    }

    /// Waits until the callback has taken span `span` in.
    fn wait_for(&mut self, span: u64) -> Result<(), RenderError> {
        let deadline = Instant::now() + OUTPUT_WAIT;
        while self.shared.progress().0 != span {
            if self.lost().is_some() || Instant::now() >= deadline {
                let error = RenderError::new(
                    "output",
                    format!(
                        "the output is not running: {} callbacks so far, {} stream errors",
                        self.shared.callbacks.load(Ordering::Relaxed),
                        self.shared.stream_errors.load(Ordering::Relaxed)
                    ),
                );
                self.abandon();
                return Err(error);
            }
            wait_audio_step(Duration::from_millis(1));
        }
        Ok(())
    }

    /// The output stopped answering: it is let go, so that it says nothing
    /// more, and each span it had ends here with what it was seen to play.
    fn abandon(&mut self) {
        if let Some(running) = self.running.take() {
            // Collect before stopping so a hold noticed before teardown emits
            // `RemotePaused` ahead of any end emitted during `drop(running)`,
            // then stop the output before retiring the decoders.
            self.collect_from_output();
            drop(running);
            self.collect_from_output();
        }
        let (installed, consumed, heard) = self.shared.heard();
        // Its spans end when it last took frames, as its own ends do: for
        // one that stalled, seconds before it was let go.
        for span in self.given.clone() {
            let (frames, at) = if span == installed {
                (consumed, self.last_taken(heard))
            } else {
                (0, self.last_taken(0))
            };
            self.ended_at(span, frames, at);
        }
        self.shared.set_ring_frames(0, 0);
        self.stop_decoders();
    }

    fn stop_decoders(&mut self) {
        for mut decoding in [self.decoding.take(), self.retiring.take()]
            .into_iter()
            .flatten()
        {
            decoding.decoder.stop();
            decoding.decoder.report_skipped(&self.report);
        }
    }

    fn report_glitches(&mut self, now: Instant, closing: bool) {
        if !closing
            && self
                .last_report
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(5))
        {
            return;
        }
        let snapshot = self.shared.glitches();
        if let Some(delta) = snapshot.since(self.reported_glitches) {
            self.report.emit(AudioDiagnostic::Callback {
                rate_hz: self.spec.rate,
                installed_span: self.shared.progress().0,
                delta,
                total: snapshot,
            });
            self.reported_glitches = snapshot;
            self.last_report = Some(now);
        }
        let errors = self.shared.stream_errors.load(Ordering::Acquire);
        if errors != self.reported_stream_errors
            && let Some((kind, message)) = self
                .ends
                .stream_errors
                .as_mut()
                .and_then(|errors| errors.sample())
        {
            self.report.emit(AudioDiagnostic::Stream {
                count: errors - self.reported_stream_errors,
                total: errors,
                kind,
                message,
            });
            self.reported_stream_errors = errors;
            self.last_report = Some(now);
        }
    }

    /// Reads what the output said, in order: a span that ran into the one
    /// queued makes that the track in hand, and one whose audio ran out
    /// because its decoder failed says so. Once the output has been abandoned
    /// (`running` is `None`), nothing more is read from it.
    fn collect(&mut self) {
        if self.running.is_none() {
            return;
        }
        self.collect_from_output();
    }

    /// Reads events from the output regardless of `self.running`. Only
    /// [`abandon`](Self::abandon) calls this directly, immediately before and
    /// after dropping the running handle; all other callers go through
    /// [`collect`](Self::collect).
    fn collect_from_output(&mut self) {
        self.report_glitches(Instant::now(), false);
        if let Some(decoding) = &self.decoding {
            decoding.decoder.report_skipped(&self.report);
        }
        while let Ok(mut feed) = self.ends.retired.pop() {
            // Marked by a decoder after the output let its ring go.
            while let Ok(marker) = feed.markers.pop() {
                self.ended_here(marker.span, 0);
            }
        }
        self.collect_events();
        if self.shared.host.is_held() && self.playing {
            self.playing = false;
            self.send(Message::Pause);
            self.said.push(Event::RemotePaused);
        }
    }

    /// Reads callback events from `ends.events`, advancing gapless joins and
    /// attributing decoder failures, without popping `ends.retired` feeds
    /// whose decoders have not been stopped yet.
    fn collect_events(&mut self) {
        while let Ok(event) = self.ends.events.pop() {
            let event = match event {
                Event::Ended {
                    span,
                    played,
                    at,
                    end,
                } => {
                    self.given.retain(|given| *given != span);
                    let end = match end {
                        End::Joined { next } => {
                            self.joined(next);
                            End::Joined { next }
                        }
                        End::Drained => self.failure(span).map_or(End::Drained, End::Failed),
                        end => end,
                    };
                    Event::Ended {
                        span,
                        played,
                        at,
                        end,
                    }
                }
                other => other,
            };
            self.said.push(event);
        }
    }

    fn joined(&mut self, next: u64) {
        for decoding in [&mut self.decoding, &mut self.retiring]
            .into_iter()
            .flatten()
        {
            if let Some(queued) = decoding.next.take_if(|queued| queued.span == next) {
                decoding.spans.push((
                    queued.span,
                    queued.opened,
                    queued.gain,
                    queued.source_rate_hz,
                ));
                if decoding.spans.len() > 2 {
                    decoding.spans.remove(0);
                }
                return;
            }
        }
    }

    /// Why the span's decoder stopped short, if it did. Its audio has run
    /// out, so its thread has ended.
    fn failure(&mut self, span: u64) -> Option<String> {
        if let Some((_, why)) = self.failed.take_if(|(failed, _)| *failed == span) {
            return Some(why);
        }
        for decoding in [&mut self.decoding, &mut self.retiring]
            .into_iter()
            .flatten()
        {
            if !decoding.cut
                && decoding
                    .spans
                    .last()
                    .is_some_and(|(last, ..)| *last == span)
            {
                decoding.decoder.join();
                return decoding.decoder.failed.clone();
            }
        }
        None
    }

    /// A span the output will say nothing more of ends here, if it has not
    /// ended already.
    fn ended_here(&mut self, span: u64, frames: u64) {
        self.ended_at(span, frames, output::now());
    }

    /// As [`ended_here`](Self::ended_here), with its last frame done at
    /// `at`.
    fn ended_at(&mut self, span: u64, frames: u64, at: u64) {
        if !self.given.contains(&span) {
            return;
        }
        self.given.retain(|given| *given != span);
        self.said.push(Event::Ended {
            span,
            played: Played::frames(frames, self.spec.rate),
            at,
            end: End::Replaced,
        });
    }

    /// Stops a ring's decoder once the output has let the ring go, so that
    /// it never runs dry while it plays, and lets a track queued after it
    /// go: one the decoder never took ends here.
    fn retire(&mut self, mut decoding: Decoding) {
        decoding.decoder.stop();
        decoding.decoder.report_skipped(&self.report);
        if let Some(queued) = decoding.next.take()
            && decoding.decoder.handoff.withdraw()
        {
            self.ended_here(queued.span, 0);
        }
        if let (Some(why), Some((span, ..))) = (decoding.decoder.failed, decoding.spans.last()) {
            self.failed = Some((*span, why));
        }
        self.collect();
    }

    /// Lets the loaded track go for the one to be loaded in its place.
    fn make_way(&mut self) -> Result<(), RenderError> {
        if self.decoding.is_some() {
            self.unload();
        }
        if self.running.is_none() {
            return Err(RenderError::new("output", "the output stopped answering"));
        }
        Ok(())
    }

    fn load_opened(
        &mut self,
        opened: Opened,
        start_ms: u64,
        span: u64,
    ) -> Result<Format, RenderError> {
        let source = Self::source(&opened, start_ms, self.gain)?;
        let format = source.info.clone();
        // A track is loaded paused. A seek keeps whatever the output was
        // doing, so the pause is said here and not in the ring's change.
        self.pause();
        self.begin(span, Arc::new(opened), self.gain, source, start_ms > 0)?;
        Ok(format)
    }

    /// Whether a track can be queued to follow the one loaded.
    fn takes_next(&mut self) -> bool {
        self.collect();
        self.decoding
            .as_ref()
            .is_some_and(|decoding| decoding.next.is_none())
    }

    fn queue_opened(&mut self, opened: Opened, span: u64) -> Result<Option<Format>, RenderError> {
        let source = Self::source(&opened, 0, self.gain)?;
        let format = source.info.clone();
        let source_rate_hz = format.sample_rate_hz;
        let gain = self.gain;
        let Some(decoding) = &mut self.decoding else {
            return Ok(None);
        };
        // A decoder that has finished takes nothing more: the track loads
        // once this one's audio runs out.
        decoding.decoder.gate.open(span);
        if !decoding.decoder.handoff.offer(span, source) {
            return Ok(None);
        }
        decoding.next = Some(Queued {
            span,
            opened: Arc::new(opened),
            gain,
            source_rate_hz,
        });
        self.given.push(span);
        Ok(Some(format))
    }

    /// Opens a track's file at `start_ms`, at the ReplayGain `gain` asks
    /// for.
    fn source(opened: &Opened, start_ms: u64, gain: ReplayGain) -> Result<Source, RenderError> {
        let mut source = Source::of(opened, start_ms)?;
        source.set_replay_gain(gain);
        Ok(source)
    }

    /// Starts span `span` of a track's file, already open at its position,
    /// and hands its ring to the callback.
    fn begin(
        &mut self,
        span: u64,
        opened: Arc<Opened>,
        gain: ReplayGain,
        source: Source,
        fade_in: bool,
    ) -> Result<(), RenderError> {
        if self.running.is_none() {
            return Err(RenderError::new("output", "the output stopped answering"));
        }
        let source_rate_hz = source.info.sample_rate_hz;
        let (mut decoder, feed) = Decoder::new(span, source, self.spec);
        self.shared.set_ring_frames(decoder.ring_capacity_frames, 0);
        if self.playing {
            decoder.start();
        }
        self.decoding = Some(Decoding {
            spans: vec![(span, opened, gain, source_rate_hz)],
            decoder,
            next: None,
            cut: false,
        });
        self.given.push(span);
        if !self.send(Message::Install {
            span,
            feed,
            fade_in,
        }) {
            return Err(RenderError::new("output", "the output stopped answering"));
        }
        self.wait_for(span)
    }
}

/// What the decode thread writes into: the ring, its markers, and where a
/// next track is handed over.
struct RingStream {
    span: u64,
    producer: Producer<f32>,
    marks: Producer<Marker>,
    handoff: Arc<Handoff>,
    stop: Arc<AtomicBool>,
    starving: Arc<Starving>,
    channels: usize,
}

impl RingStream {
    /// `source` is read by this stream's thread from now on, which waits for
    /// what has not arrived of it.
    fn plays(&self, source: &Source) {
        source
            .wait
            .play(Arc::clone(&self.starving), Arc::clone(&self.stop));
    }
}

impl decode::Stream for RingStream {
    /// Writes frames into the ring, waiting while it is full, until all are in
    /// or `stop` is set. Only whole frames are written.
    fn write(&mut self, frames: &[f32]) -> bool {
        let channels = self.channels.max(1);
        let mut rest = frames;
        while !rest.is_empty() {
            if self.stop.load(Ordering::SeqCst) {
                return false;
            }
            let room = self.producer.slots().min(rest.len());
            let room = room - room % channels;
            if room == 0 {
                std::thread::park_timeout(FILL_WAIT);
                continue;
            }
            let Ok(mut chunk) = self.producer.write_chunk(room) else {
                continue;
            };
            let (first, second) = chunk.as_mut_slices();
            let (head, tail) = rest.split_at(room);
            let (into_first, into_second) = head.split_at(first.len().min(head.len()));
            first.copy_from_slice(into_first);
            if let Some(second) = second.get_mut(..into_second.len()) {
                second.copy_from_slice(into_second);
            }
            // Count before commit so `taken <= written` holds at every instant.
            self.starving.note_written((room / channels) as u64);
            chunk.commit_all();
            // Clear `waits` once frames enter the ring, before a later park
            // could let the callback drain this chunk while `waits` stayed set.
            self.starving.fed();
            rest = tail;
        }
        true
    }

    fn next(&mut self) -> Option<(u64, Source)> {
        if self.stop.load(Ordering::SeqCst) {
            return None;
        }
        let next = self.handoff.take_or_close();
        if let Some((_, source)) = &next {
            self.plays(source);
        }
        next
    }

    fn skipped_packets(&mut self, count: u64) {
        if let Some(mut slot) = self.handoff.lock() {
            slot.skipped.push((self.span, count));
        }
    }

    fn mark(&mut self, at: u64, span: u64) {
        self.span = span;
        // One track is queued at a time, so there is always room.
        let _ = self.marks.push(Marker { at, span });
    }
}

impl Renderer for AudioRenderer {
    fn rate(&self) -> u32 {
        self.spec.rate
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn channels(&self) -> u32 {
        u32::try_from(self.spec.channels).unwrap_or(2)
    }

    fn load(
        &mut self,
        path: &Path,
        facts: FileFacts,
        _meta: &TrackMeta,
        start_ms: u64,
        span: u64,
    ) -> Result<Format, RenderError> {
        self.shared.host.check_allowed()?;
        self.make_way()?;
        self.load_opened(Opened::open(path, Some(facts))?, start_ms, span)
    }

    fn load_arriving(
        &mut self,
        path: &Path,
        arriving: &Arc<Arriving>,
        _meta: &TrackMeta,
        start_ms: u64,
        span: u64,
    ) -> Result<Format, RenderError> {
        self.shared.host.check_allowed()?;
        self.make_way()?;
        let opened = Opened::arriving(path, Arc::clone(arriving), &Arc::default())?;
        self.load_opened(opened, start_ms, span)
    }

    fn play(&mut self) {
        self.playing = true;
        self.played_at = output::now();
        if let Some(decoding) = &mut self.decoding {
            decoding.decoder.start();
        }
        let hold_gen = self.shared.host.generation();
        if self.send(Message::Play(hold_gen)) {
            self.plays += 1;
        }
    }

    fn pause(&mut self) {
        self.playing = false;
        self.send(Message::Pause);
    }

    fn seek(&mut self, of: u64, position_ms: u64, span: u64) -> Result<(), RenderError> {
        self.collect();
        let track = self.decoding.as_ref().and_then(|decoding| {
            let (_, opened, gain, _) = decoding.spans.iter().find(|(span, ..)| *span == of)?;
            Some((Arc::clone(opened), *gain))
        });
        let Some((opened, gain)) = track else {
            return Err(RenderError::new("output", "that track is not loaded"));
        };
        // The new position is opened before the span in hand is touched,
        // so a seek that cannot open it leaves that span playing on. It
        // reads the file the track was loaded from, which must not have
        // been written to since.
        opened.unchanged()?;
        let source = Self::source(&opened, position_ms, gain)?;
        self.retiring = self.decoding.take();
        #[cfg(test)]
        if let Some(meanwhile) = self.meanwhile.take() {
            (meanwhile.0)();
        }
        let begun = self.begin(span, opened, gain, source, true);
        if begun.is_ok() {
            self.collect_events();
        }
        if let Some(old) = self.retiring.take() {
            self.retire(old);
        }
        begun
    }

    fn unload(&mut self) {
        self.collect();
        // Read before the output is told it plays no more, which a stall
        // is measured against. A stale or host-suspended output would never
        // take the change.
        let lost = self.lost().is_some() || self.stale() || self.host_suspended();
        // With nothing loaded, nothing plays, so nothing can stall.
        self.playing = false;
        if self.decoding.is_none() {
            return;
        }
        if lost {
            self.abandon();
            return;
        }
        #[cfg(test)]
        if let Some(meanwhile) = self.meanwhile.take() {
            (meanwhile.0)();
        }
        if self.send(Message::Clear) {
            // On a timeout the output is let go, and says no more.
            if self.wait_for(0).is_ok() {
                self.collect_events();
            }
        }
        self.shared.set_ring_frames(0, 0);
        if let Some(old) = self.decoding.take() {
            self.retire(old);
        }
    }

    fn drain(&mut self) -> Vec<Event> {
        self.collect();
        std::mem::take(&mut self.said)
    }

    fn progress(&self) -> Progress {
        let (span, frames) = self.shared.progress();
        let starved = span != 0
            && self
                .decoding
                .as_ref()
                .is_some_and(|decoding| decoding.decoder.starving.is_starved());
        Progress {
            span,
            played: Played::frames(frames, self.spec.rate),
            waiting: starved,
            starved,
            lost: self.lost(),
        }
    }

    fn now(&self) -> u64 {
        output::now()
    }

    fn host_held(&self) -> bool {
        self.shared.host.is_held()
    }

    fn host_suspended(&self) -> bool {
        self.lost().is_none()
            && (self.shared.host.is_held()
                || (!self.playing && self.shared.host.may_be_suspended()))
    }

    fn stale(&self) -> bool {
        if self.running.is_none() || (self.decoding.is_some() && self.lost().is_some()) {
            return false;
        }
        if self.shared.invalidated.load(Ordering::SeqCst) {
            return true;
        }
        if self.playing {
            // Now first: a callback that takes the play between the two
            // reads then counts. One that ran as the play was sent, but
            // before it arrived, does not.
            let now = output::now();
            let taken = self.shared.plays.load(Ordering::SeqCst);
            taken < self.plays
                && Duration::from_nanos(now.saturating_sub(self.played_at)) >= self.stale_after
        } else {
            self.silent_since(self.opened_at) >= self.stale_after
        }
    }

    fn set_replay_gain(&mut self, gain: ReplayGain) {
        self.gain = gain;
    }

    fn set_volume(&mut self, volume: f32) {
        self.send(Message::Volume(self.volume_curve.gain(volume)));
    }

    fn queue_next(
        &mut self,
        path: &Path,
        facts: FileFacts,
        _meta: &TrackMeta,
        span: u64,
    ) -> Result<Option<Format>, RenderError> {
        if !self.takes_next() {
            return Ok(None);
        }
        self.queue_opened(Opened::open(path, Some(facts))?, span)
    }

    fn queue_next_arriving(
        &mut self,
        path: &Path,
        arriving: &Arc<Arriving>,
        _meta: &TrackMeta,
        span: u64,
    ) -> Result<Option<Format>, RenderError> {
        if !self.takes_next() {
            return Ok(None);
        }
        let opened = Opened::arriving(path, Arc::clone(arriving), &Arc::default())?;
        self.queue_opened(opened, span)
    }

    fn cut_off(&self) -> Option<String> {
        self.decoding.as_ref()?.decoder.starving.cut_off()
    }

    fn cancel_next(&mut self) -> bool {
        self.collect();
        // The output has run into the next, and the player has not heard.
        if ran_on(&self.said) {
            return false;
        }
        let Some(decoding) = &mut self.decoding else {
            return true;
        };
        let Some(span) = decoding.next.as_ref().map(|queued| queued.span) else {
            return true;
        };
        // Its decoder may have it, and still the output has not run into
        // it: the ring is cut there, and its decoder takes nothing more.
        let taken = !decoding.decoder.handoff.withdraw();
        if !decoding.decoder.gate.close(span) {
            return false;
        }
        if taken {
            decoding.decoder.handoff.close();
            decoding.cut = true;
        }
        decoding.next = None;
        self.ended_here(span, 0);
        true
    }

    fn check_unchanged(&self, of: u64) -> Result<(), RenderError> {
        if !self.playing {
            self.shared.host.check_allowed()?;
        }
        let Some(opened) = self.decoding.as_ref().and_then(|decoding| {
            decoding
                .spans
                .iter()
                .find(|(span, ..)| *span == of)
                .map(|(_, opened, ..)| opened)
                .or_else(|| {
                    decoding
                        .next
                        .as_ref()
                        .filter(|queued| queued.span == of)
                        .map(|queued| &queued.opened)
                })
        }) else {
            return Ok(());
        };
        opened.unchanged()
    }

    fn output_runtime(&self) -> Option<OutputRuntime> {
        self.running.as_ref()?;
        let installed = self.shared.progress().0;
        let resampling = self
            .decoding
            .as_ref()
            .and_then(|decoding| {
                decoding
                    .spans
                    .iter()
                    .find(|(span, ..)| *span == installed)
                    .or_else(|| decoding.spans.last())
                    .map(|(.., source_rate_hz)| *source_rate_hz != self.spec.rate)
            })
            .unwrap_or(false);
        let (ring_capacity_frames, ring_fill_frames) = self.shared.ring_frames();
        let ring_capacity_frames = if ring_capacity_frames > 0 {
            ring_capacity_frames
        } else {
            self.decoding
                .as_ref()
                .map_or(0, |decoding| decoding.decoder.ring_capacity_frames)
        };
        Some(OutputRuntime {
            name: self.name.clone(),
            sample_rate_hz: self.spec.rate,
            channels: u32::try_from(self.spec.channels).unwrap_or(2),
            resampling,
            ring_capacity_frames,
            ring_fill_frames,
        })
    }

    fn pending_glitches(&self) -> PendingAudioGlitches {
        let glitches = self.shared.glitches();
        let bad_packets = self.decoding.as_ref().map_or(0, |decoding| {
            decoding
                .decoder
                .handoff
                .0
                .lock()
                .map(|slot| slot.skipped.iter().map(|(_, count)| *count).sum())
                .unwrap_or(0)
        });
        let stream_errors = self
            .shared
            .stream_errors
            .load(Ordering::Acquire)
            .saturating_sub(self.reported_stream_errors);
        PendingAudioGlitches {
            underruns: glitches
                .underruns
                .saturating_sub(self.reported_glitches.underruns),
            underrun_frames: glitches
                .underrun_frames
                .saturating_sub(self.reported_glitches.underrun_frames),
            late_callbacks: glitches
                .late_callbacks
                .saturating_sub(self.reported_glitches.late_callbacks),
            stream_errors,
            bad_packets,
            dropped_callback_events: glitches
                .dropped_events
                .saturating_sub(self.reported_glitches.dropped_events),
        }
    }
}

impl Drop for AudioRenderer {
    fn drop(&mut self) {
        self.running = None;
        self.stop_decoders();
        self.report_glitches(Instant::now(), true);
    }
}

/// What became of readying a master that is still arriving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readied {
    /// What it takes to play it from there is here.
    Ready,
    /// It is here, and cannot be played: opening it says why.
    Unplayable,
    /// It was no longer wanted.
    Unwanted,
    /// No more of it was coming, for this reason.
    CutOff(String),
}

/// Waits until the master still arriving that is to be kept at `path` can be
/// opened at `start_ms` and played for `ahead_ms` without waiting, for as long
/// as it is `wanted`. It reads as opening and decoding it there read, so a
/// renderer that then loads it finds all it needs here. It is called off the
/// player.
pub fn ready(
    path: &Path,
    arriving: &Arc<Arriving>,
    (start_ms, ahead_ms): (u64, u64),
    wanted: impl Fn() -> bool + Send + Sync + 'static,
) -> Readied {
    let wait = Arc::new(Wait::while_wanted(wanted));
    let read = || -> Result<(), RenderError> {
        let opened = Opened::arriving(path, Arc::clone(arriving), &wait)?;
        let mut source = Source::waiting(&opened, start_ms, &wait)?;
        let mut frames = 0;
        while source.next()? {
            let (rate, channels) = source.spec();
            frames += source.frames().len() / channels.max(1);
            if frames as u64 * 1000 >= ahead_ms * u64::from(rate) {
                break;
            }
        }
        Ok(())
    };
    let read = read();
    match (wait.gave_up(), read) {
        (Some(GaveUp::CutOff(why)), _) => Readied::CutOff(why.clone()),
        (Some(GaveUp::Unwanted | GaveUp::NotHere), _) => Readied::Unwanted,
        (None, Ok(())) => Readied::Ready,
        (None, Err(_)) => Readied::Unplayable,
    }
}

/// Local audio backend: opens the system device (or null output) on first
/// track load, so a server restored paused or never asked to play never opens
/// a device. One that goes away or is closed while idle is released, and the
/// next load opens a fresh output with a bounded open timeout.
#[derive(Debug)]
pub struct LocalAudioBackend {
    report: Report,
    output: Output,
    volume_curve: VolumeCurve,
    host: HostAudio,
    #[cfg(any(test, feature = "test-support"))]
    opener: Option<OutputOpener>,
    cancel: Arc<OpenCancel>,
    opened: Option<AudioRenderer>,
    gain: ReplayGain,
    volume: f32,
    /// What an output let go of said last.
    said: Vec<Event>,
    /// The name, rate and channels of the output closed last, said until
    /// one is opened again.
    closed: Option<(String, u32, u32)>,
}

impl LocalAudioBackend {
    /// The local backend, not yet open.
    pub fn new(output: Output) -> Self {
        Self {
            output,
            report: Report::default(),
            volume_curve: VolumeCurve::default(),
            host: HostAudio::unmanaged(),
            #[cfg(any(test, feature = "test-support"))]
            opener: None,
            cancel: Arc::new(OpenCancel::default()),
            opened: None,
            gain: ReplayGain::Off,
            volume: 1.0,
            said: Vec::new(),
            closed: None,
        }
    }

    /// Attaches a host-side audio gate controlling silence, activation, and resets.
    pub fn with_host_audio(mut self, host: HostAudio) -> Self {
        self.host = host;
        self
    }

    /// Installs a custom output opener (for stalled-open isolation tests).
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_opener(mut self, opener: Option<OutputOpener>) -> Self {
        self.opener = opener;
        self
    }

    /// Creates a local backend already bound to a deterministic stepped null
    /// output, outside `audio-output`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stepped(rate: u32, channels: usize) -> (Self, StepDriver) {
        Self::stepped_with_host(rate, channels, HostAudio::unmanaged())
    }

    /// As [`stepped`](Self::stepped), with a shared [`HostAudio`] gate.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stepped_with_host(rate: u32, channels: usize, host: HostAudio) -> (Self, StepDriver) {
        let spec = OutputSpec {
            rate: rate.max(1),
            channels: channels.max(1),
        };
        let shared = Arc::new(Shared::with_host(host.clone()));
        let (ends, callback) = queues(spec, &shared);
        let (running, driver) = null::start_stepped(callback);
        let mut backend = Self::new(Output::Null { speed: 1 }).with_host_audio(host);
        let opened = backend.opened.insert(AudioRenderer::new(
            "null".to_owned(),
            spec,
            ends,
            shared,
            VolumeCurve::default(),
            Box::new(running),
        ));
        // A stepped test output only advances when driven by `StepDriver`, so
        // however long a test takes to drive it, it is neither stalled nor
        // stale. A stale one would be let go for an output nobody steps.
        opened.stall_after = Duration::MAX;
        opened.stale_after = Duration::MAX;
        (backend, driver)
    }

    /// Receives local diagnostics on the control thread when the output is polled or closed.
    pub fn with_diagnostics(
        mut self,
        report: impl Fn(AudioDiagnostic) + Send + Sync + 'static,
    ) -> Self {
        self.report = Report::new(report);
        self
    }

    /// Sets the [`VolumeCurve`] used each time the output opens.
    pub fn with_volume_curve(mut self, volume_curve: VolumeCurve) -> Self {
        self.volume_curve = volume_curve;
        self
    }

    /// Lets an output go that went away, or whose stream went stale, which
    /// would never take a track loaded.
    fn let_go_if_lost(&mut self) {
        if let Some(mut lost) = self
            .opened
            .take_if(|opened| opened.lost().is_some() || opened.stale())
        {
            lost.unload();
            self.said.extend(lost.drain());
            self.closed = None;
            drop(lost);
            self.host.deactivate_on_close();
            self.host.clear_lost();
        }
    }

    fn open_output(&self, scope: &OpenScope<'_>) -> Result<AudioRenderer, RenderError> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(opener) = &self.opener {
            return (opener.0)(self.output, self.volume_curve, scope);
        }
        AudioRenderer::open_with_cancel(
            self.output,
            self.volume_curve,
            self.host.clone(),
            &self.cancel,
            scope,
        )
    }

    /// The output, opened if it is not open, to load a track on.
    fn open(&mut self) -> Result<&mut AudioRenderer, RenderError> {
        self.host.check_allowed()?;
        self.let_go_if_lost();
        let opened = match self.opened.take() {
            Some(opened) => {
                if let Err(error) = self.host.activate() {
                    self.opened = Some(opened);
                    return Err(error);
                }
                opened
            }
            None => {
                let scope = self.cancel.enter()?;
                self.host.clear_lost();
                let hold_gen = self.host.generation();
                let activated_here = self.host.activate()?;
                let mut opened = match self.open_output(&scope) {
                    Ok(opened) => opened,
                    Err(error) => {
                        if activated_here {
                            self.host.deactivate_now();
                        }
                        return Err(error);
                    }
                };
                if self.host.generation() != hold_gen {
                    drop(opened);
                    if activated_here {
                        self.host.deactivate_now();
                    }
                    return Err(HostAudio::held_error());
                }
                opened.report = self.report.clone();
                opened.set_volume(self.volume);
                opened
            }
        };
        let opened = self.opened.insert(opened);
        opened.set_replay_gain(self.gain);
        Ok(opened)
    }
}

impl Renderer for LocalAudioBackend {
    fn set_open_cancel(&mut self, cancel: Arc<OpenCancel>) {
        self.cancel = cancel;
    }

    fn rate(&self) -> u32 {
        match (&self.opened, &self.closed) {
            (Some(opened), _) => opened.rate(),
            (None, Some((_, rate, _))) => *rate,
            (None, None) => 0,
        }
    }

    fn name(&self) -> String {
        match (&self.opened, &self.closed, self.output) {
            (Some(opened), ..) => opened.name(),
            (None, Some((name, ..)), _) => name.clone(),
            (None, None, Output::Default) => "default".to_owned(),
            (None, None, Output::Null { .. }) => "null".to_owned(),
        }
    }

    fn channels(&self) -> u32 {
        match (&self.opened, &self.closed) {
            (Some(opened), _) => opened.channels(),
            (None, Some((.., channels))) => *channels,
            (None, None) => 0,
        }
    }

    fn load(
        &mut self,
        path: &Path,
        facts: FileFacts,
        meta: &TrackMeta,
        start_ms: u64,
        span: u64,
    ) -> Result<Format, RenderError> {
        self.open()?.load(path, facts, meta, start_ms, span)
    }

    fn load_arriving(
        &mut self,
        path: &Path,
        arriving: &Arc<Arriving>,
        meta: &TrackMeta,
        start_ms: u64,
        span: u64,
    ) -> Result<Format, RenderError> {
        self.open()?
            .load_arriving(path, arriving, meta, start_ms, span)
    }

    fn play(&mut self) {
        if let Some(opened) = &mut self.opened {
            opened.play();
        }
    }

    fn pause(&mut self) {
        if let Some(opened) = &mut self.opened {
            opened.pause();
        }
    }

    fn seek(&mut self, of: u64, position_ms: u64, span: u64) -> Result<(), RenderError> {
        match &mut self.opened {
            Some(opened) => opened.seek(of, position_ms, span),
            None => Err(RenderError::new("output", "no output is open")),
        }
    }

    fn unload(&mut self) {
        if let Some(opened) = &mut self.opened {
            opened.unload();
        }
        self.let_go_if_lost();
    }

    fn drain(&mut self) -> Vec<Event> {
        let mut said = std::mem::take(&mut self.said);
        if let Some(opened) = &mut self.opened {
            said.extend(opened.drain());
        }
        said
    }

    fn progress(&self) -> Progress {
        self.opened
            .as_ref()
            .map_or_else(Progress::default, Renderer::progress)
    }

    fn now(&self) -> u64 {
        output::now()
    }

    fn close(&mut self) -> bool {
        if let Some(mut opened) = self.opened.take() {
            self.closed = Some((opened.name(), opened.rate(), opened.channels()));
            opened.unload();
            self.said.extend(opened.drain());
        }
        self.host.deactivate_on_close();
        self.host.clear_lost();
        true
    }

    fn close_for_reopen(&mut self) -> bool {
        if let Some(mut opened) = self.opened.take() {
            self.closed = Some((opened.name(), opened.rate(), opened.channels()));
            opened.unload();
            self.said.extend(opened.drain());
        }
        true
    }

    fn host_held(&self) -> bool {
        self.host.is_held()
    }

    fn host_suspended(&self) -> bool {
        self.opened.as_ref().is_some_and(Renderer::host_suspended)
    }

    fn host_released(&mut self) {
        if self.opened.is_none() && !self.host.is_held() {
            self.host.deactivate_now();
        }
    }

    fn stale(&self) -> bool {
        self.opened.as_ref().is_some_and(Renderer::stale)
    }

    fn set_replay_gain(&mut self, gain: ReplayGain) {
        self.gain = gain;
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
        if let Some(opened) = &mut self.opened {
            opened.set_volume(volume);
        }
    }

    fn queue_next(
        &mut self,
        path: &Path,
        facts: FileFacts,
        meta: &TrackMeta,
        span: u64,
    ) -> Result<Option<Format>, RenderError> {
        match &mut self.opened {
            Some(opened) => {
                opened.set_replay_gain(self.gain);
                opened.queue_next(path, facts, meta, span)
            }
            None => Ok(None),
        }
    }

    fn queue_next_arriving(
        &mut self,
        path: &Path,
        arriving: &Arc<Arriving>,
        meta: &TrackMeta,
        span: u64,
    ) -> Result<Option<Format>, RenderError> {
        match &mut self.opened {
            Some(opened) => {
                opened.set_replay_gain(self.gain);
                opened.queue_next_arriving(path, arriving, meta, span)
            }
            None => Ok(None),
        }
    }

    fn cut_off(&self) -> Option<String> {
        self.opened.as_ref().and_then(Renderer::cut_off)
    }

    fn cancel_next(&mut self) -> bool {
        !ran_on(&self.said) && self.opened.as_mut().is_none_or(Renderer::cancel_next)
    }

    fn check_unchanged(&self, of: u64) -> Result<(), RenderError> {
        match &self.opened {
            Some(opened) => {
                if !opened.playing {
                    let _ = self.host.activate()?;
                }
                opened.check_unchanged(of)
            }
            None => Ok(()),
        }
    }

    fn output_runtime(&self) -> Option<OutputRuntime> {
        self.opened.as_ref().and_then(Renderer::output_runtime)
    }

    fn pending_glitches(&self) -> PendingAudioGlitches {
        self.opened
            .as_ref()
            .map_or_else(PendingAudioGlitches::default, Renderer::pending_glitches)
    }
}

impl Drop for LocalAudioBackend {
    fn drop(&mut self) {
        self.opened = None;
        self.host.deactivate_now();
    }
}

#[cfg(test)]
mod tests;
