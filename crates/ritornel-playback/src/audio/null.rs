//! The null output: a thread that asks the callback for frames as a device
//! would, at real-time speed or a multiple of it, and hands them to
//! nothing. It makes no sound and needs no device, so the tests, a server
//! with no speakers and a silent trial run all use it.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::Running;
use super::decode::OutputSpec;
use super::output::Callback;
use crate::renderer::RenderError;

#[derive(Debug, Default)]
struct Signal(Mutex<()>, Condvar);

impl Signal {
    fn sync_notify(&self) {
        drop(self.0.lock());
        self.1.notify_all();
    }

    fn wait(&self, timeout: Option<Duration>, mut pred: impl FnMut() -> bool) {
        if let Ok(g) = self.0.lock() {
            if let Some(d) = timeout {
                let _ = self.1.wait_timeout_while(g, d, |_| pred());
            } else {
                drop(self.1.wait_while(g, |_| pred()));
            }
        }
    }
}

/// How much audio each pass asks for, as a device's buffer would.
const PERIOD_MS: u32 = 10;

/// The running null output. Dropping it stops the thread.
#[derive(Debug)]
pub(super) struct NullOutput {
    stop: Arc<AtomicBool>,
    stop_wake: Arc<Signal>,
    hold: Option<Arc<Hold>>,
    thread: Option<JoinHandle<()>>,
}

impl Running for NullOutput {}

impl Drop for NullOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.stop_wake.sync_notify();
        if let Some(hold) = &self.hold {
            hold.wake.sync_notify();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What a test reads the frames handed to the null output from.
pub(super) type Tap = Arc<std::sync::Mutex<Vec<f32>>>;

/// For a test: a hold on the null output. Once the output has handed over
/// `at` frames it asks for no more, as a device that has stopped would,
/// until it is let go, and meanwhile it says how many samples wait in the
/// ring it plays. A test then acts at a frame it chose, however slowly the
/// machine runs. Held, it takes no messages, so a call that waits for the
/// output to take one, as a load, a seek or an unload does, waits in vain.
#[derive(Debug)]
pub(super) struct Hold {
    at: u64,
    let_go: AtomicBool,
    wake: Signal,
    /// The samples waiting while held; `usize::MAX` until it holds.
    waiting: AtomicUsize,
}

impl Hold {
    #[cfg(test)]
    pub(super) fn at(frames: u64) -> Arc<Self> {
        Arc::new(Self {
            at: frames,
            let_go: AtomicBool::new(false),
            wake: Signal::default(),
            waiting: AtomicUsize::new(usize::MAX),
        })
    }

    /// The samples waiting in the ring, once the output holds.
    #[cfg(test)]
    pub(super) fn waiting(&self) -> Option<usize> {
        Some(self.waiting.load(Ordering::SeqCst)).filter(|waiting| *waiting != usize::MAX)
    }

    #[cfg(test)]
    pub(super) fn let_go(&self) {
        self.let_go.store(true, Ordering::SeqCst);
        self.wake.sync_notify();
    }

    fn holds(&self, handed: u64) -> bool {
        handed >= self.at && !self.let_go.load(Ordering::SeqCst)
    }
}

/// Starts the null output, which drives `callback` at `speed` times real
/// time. With a tap, every frame the callback hands over is kept there, for
/// a test to hold to what was decoded; with a hold, it stops where the
/// test says.
pub(super) fn start(
    mut callback: Callback,
    spec: OutputSpec,
    speed: u32,
    tap: Option<Tap>,
    hold: Option<Arc<Hold>>,
) -> Result<NullOutput, RenderError> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_wake = Arc::new(Signal::default());
    let thread = {
        let stop = Arc::clone(&stop);
        let stop_wake = Arc::clone(&stop_wake);
        let hold = hold.clone();
        std::thread::Builder::new()
            .name("ritornel-null-output".to_owned())
            .spawn(move || {
                let frames = usize::try_from(spec.rate * PERIOD_MS / 1000).unwrap_or(480);
                let mut buffer = vec![0.0_f32; frames * spec.channels];
                let mut started = Instant::now();
                let mut rendered: u64 = 0;
                let mut handed: u64 = 0;
                let per_second = f64::from(spec.rate) * f64::from(speed);
                while !stop.load(Ordering::SeqCst) {
                    if let Some(hold) = &hold
                        && hold.holds(handed)
                    {
                        hold.waiting.store(callback.waiting(), Ordering::SeqCst);
                        let held = || hold.holds(handed) && !stop.load(Ordering::SeqCst);
                        hold.wake.wait(Some(Duration::from_millis(2)), held);
                        // Paced afresh once let go.
                        (started, rendered) = (Instant::now(), 0);
                        continue;
                    }
                    // Hold the tap across render so any event emitted during
                    // this pass (such as `End::Drained`) cannot be observed
                    // before its samples are appended to the tap.
                    let tap_guard = tap.as_ref().and_then(|tap| tap.lock().ok());
                    let written = callback.render(&mut buffer);
                    handed += written as u64;
                    if let Some(mut guard) = tap_guard
                        && let Some(frames) = buffer.get(..written * spec.channels)
                    {
                        guard.extend_from_slice(frames);
                    }
                    rendered += frames as u64;
                    // Paced against the start, so that the rate holds
                    // however long each pass takes.
                    let due = Duration::from_secs_f64(rendered as f64 / per_second);
                    if let Some(wait) = due.checked_sub(started.elapsed()) {
                        stop_wake.wait(Some(wait), || !stop.load(Ordering::SeqCst));
                    }
                }
            })
            .map_err(|error| RenderError::new("output", error.to_string()))?
    };
    Ok(NullOutput {
        stop,
        stop_wake,
        hold,
        thread: Some(thread),
    })
}

#[cfg(any(test, feature = "test-support"))]
mod stepped {
    use std::sync::{Arc, Mutex};

    use super::{Callback, Running};

    type RenderScope = fn(&mut dyn FnMut());
    type SharedCb = Arc<Mutex<(Callback, Option<RenderScope>)>>;

    fn run_render(cb: &mut Callback, scope: Option<RenderScope>, out: &mut [f32]) -> usize {
        let mut rendered = 0;
        match scope {
            Some(wrap) => wrap(&mut || rendered = cb.render(out)),
            None => rendered = cb.render(out),
        }
        rendered
    }

    /// Deterministic stepped null output available outside `audio-output`.
    /// Steady-state audio advances only via [`StepDriver`], while control
    /// messages (and any short replacement fade-out needed to install a new
    /// span) are drained immediately on send so paused commands never stall.
    pub(in crate::audio) struct SteppedOutput(SharedCb);

    impl std::fmt::Debug for SteppedOutput {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("SteppedOutput")
        }
    }

    impl Running for SteppedOutput {
        fn notify_control(&self) {
            let Ok(mut inner) = self.0.lock() else {
                return;
            };
            let (cb, scope) = &mut *inner;
            run_render(cb, *scope, &mut []);
            let mut fade = [0.0_f32; 64];
            let step = (fade.len() / cb.channels().clamp(1, fade.len())) * cb.channels().max(1);
            let Some(slice) = fade.get_mut(..step) else {
                return;
            };
            for _ in 0..4096 {
                if !cb.has_pending_control() {
                    break;
                }
                run_render(cb, *scope, slice);
            }
        }
    }

    /// Test driver for the stepped null output: renders frames directly on the
    /// calling thread while keeping actor control commands responsive.
    #[derive(Clone)]
    pub struct StepDriver(SharedCb);

    impl std::fmt::Debug for StepDriver {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("StepDriver")
        }
    }

    impl StepDriver {
        /// Installs an optional scope wrapper invoked around every
        /// `Callback::render` call, including control-driven renders.
        pub fn set_render_scope(&self, scope: Option<RenderScope>) {
            if let Ok(mut inner) = self.0.lock() {
                inner.1 = scope;
            }
        }

        /// Runs the real audio callback directly on the calling thread into
        /// `out` (interleaved channels), returning frames read from the ring.
        pub fn render_into(&self, out: &mut [f32]) -> usize {
            let Ok(mut inner) = self.0.lock() else {
                return 0;
            };
            let (cb, scope) = &mut *inner;
            run_render(cb, *scope, out)
        }
    }

    pub(in crate::audio) fn start_stepped(callback: Callback) -> (SteppedOutput, StepDriver) {
        let shared = Arc::new(Mutex::new((callback, None)));
        (SteppedOutput(Arc::clone(&shared)), StepDriver(shared))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub use self::stepped::StepDriver;
#[cfg(any(test, feature = "test-support"))]
pub(super) use self::stepped::start_stepped;
