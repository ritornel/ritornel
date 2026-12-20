//! The system's default output device, through cpal, in shared mode: one
//! stream at the device's own rate and channels, opened as 32-bit float.
//! The stream lives on a thread of its own, which holds it until the
//! output is dropped. See "Audio pipeline" in docs/internals/playback.md.
//!
//! Only the default device is used. A stream that errors, or a default
//! that changes, is not followed while the stream is open; the player
//! closes an idle or stale output, and play opens the default again.

use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use super::decode::OutputSpec;
use super::output::{Callback, Shared};
use super::{Ends, Running};
use crate::renderer::{OpenCancel, OpenGate, OpenScope, RenderError};

/// How long dropping an output waits for its thread to close the stream.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// The running device. Dropping it stops the stream.
#[derive(Debug)]
pub(super) struct DeviceOutput {
    name: String,
    stop: Option<mpsc::SyncSender<()>>,
    /// Closes once the thread has closed the stream.
    closed: mpsc::Receiver<()>,
}

impl Running for DeviceOutput {}

impl DeviceOutput {
    pub(super) fn name(&self) -> String {
        self.name.clone()
    }

    /// Stops the stream, waiting up to `within` for its thread to close it.
    /// The thread is never joined: one still closing is left to finish on
    /// its own, so that a system driver that never returns cannot hold the
    /// player up, and nor can the thread's teardown after the stream (on
    /// Windows, cpal's `CoUninitialize`).
    fn stop_within(&mut self, within: Duration) {
        // The thread waits on this channel, and ends when it closes.
        if self.stop.take().is_none() {
            return;
        }
        if let Err(mpsc::RecvTimeoutError::Timeout) = self.closed.recv_timeout(within) {
            tracing::warn!(
                output = %self.name,
                "the audio output is still closing; left to finish"
            );
        }
    }
}

impl Drop for DeviceOutput {
    fn drop(&mut self) {
        self.stop_within(CLOSE_TIMEOUT);
    }
}

fn output_error(error: impl std::fmt::Display) -> RenderError {
    RenderError::new("output", error.to_string())
}

/// The device's default configuration, taken as 32-bit float. CoreAudio's
/// default is always float, and so is WASAPI's shared-mode mix format and
/// that of ALSA's `default` device behind PipeWire or PulseAudio. A device whose default is
/// another format (an ALSA hardware device with no sound server) is asked for float at
/// the same rate and channels, and refused if it has none.
fn float_config(device: &cpal::Device) -> Result<cpal::SupportedStreamConfig, RenderError> {
    let config = device.default_output_config().map_err(output_error)?;
    if config.sample_format() == cpal::SampleFormat::F32 {
        return Ok(config);
    }
    device
        .supported_output_configs()
        .map_err(output_error)?
        .filter(|range| {
            range.sample_format() == cpal::SampleFormat::F32
                && range.channels() == config.channels()
        })
        .find_map(|range| range.try_with_sample_rate(config.sample_rate()))
        .ok_or_else(|| {
            output_error(format!(
                "the default output takes {} samples, not 32-bit float",
                config.sample_format()
            ))
        })
}

#[derive(Debug)]
struct ErrorSample {
    received: rtrb::Consumer<cpal::Error>,
    latest: Option<cpal::Error>,
}

impl super::StreamErrors for ErrorSample {
    fn sample(&mut self) -> Option<(String, String)> {
        // An error coalesced while the slot was full may publish its count
        // just after a poll. Keep the sample available for that count.
        if let Ok(error) = self.received.pop() {
            self.latest = Some(error);
        }
        let error = self.latest.as_ref()?;
        Some((error.kind().to_string(), error.to_string()))
    }
}

fn record_error(error: cpal::Error, errors: &Shared, samples: &mut rtrb::Producer<cpal::Error>) {
    match error.kind() {
        cpal::ErrorKind::StreamInvalidated => errors.record_stream_invalidation(),
        cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::HostUnavailable => {
            errors.lost.store(true, Ordering::SeqCst);
        }
        _ => {}
    }
    let _ = samples.push(error);
    errors.stream_errors.fetch_add(1, Ordering::Release);
}

type Queues = (Ends, Callback);

/// The device running, what it takes, and the control side's queues.
type Started = (DeviceOutput, OutputSpec, Ends);

/// Guards against piling up wedged OS audio open threads while letting a quick
/// reopen wait cleanly for a just-cancelled device thread to finish.
static OPEN_GATE: OnceLock<Arc<OpenGate>> = OnceLock::new();

struct WakeOnDrop(Arc<OpenCancel>);
impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        self.0.wake();
    }
}

/// Opens the default output device and starts its stream within
/// [`super::OPEN_TIMEOUT`], stopping early if `scope` is cancelled. On timeout
/// or cancel, a wedged OS audio thread is detached so callers never block, any
/// late stream is dropped immediately, and new opens wait cleanly rather than
/// piling up detached OS threads.
pub(super) fn start(
    shared: &Arc<Shared>,
    queues: fn(OutputSpec, &Arc<Shared>) -> Queues,
    cancel: &Arc<OpenCancel>,
    scope: &OpenScope<'_>,
) -> Result<Started, RenderError> {
    if scope.is_cancelled() {
        return Err(RenderError::cancelled());
    }
    let deadline = Instant::now() + super::OPEN_TIMEOUT;
    let guard = OpenGate::acquire(
        OPEN_GATE.get_or_init(Default::default),
        cancel,
        scope,
        deadline,
        "a previous audio output open is still waiting on the system driver",
    )?;
    let (ready_tx, ready_rx) =
        mpsc::sync_channel::<Result<(OutputSpec, String, Ends), RenderError>>(1);
    let (stop, stopped) = mpsc::sync_channel::<()>(1);
    let (ending, closed) = mpsc::sync_channel::<()>(0);
    let errors = Arc::clone(shared);
    let wake = Arc::clone(cancel);
    std::thread::Builder::new()
        .name("ritornel-output".to_owned())
        .spawn(move || {
            // Dropped once the stream is, before the thread's own teardown.
            let _ending = ending;
            let guard = guard;
            let wake = WakeOnDrop(wake);
            let open = || -> Result<(cpal::Stream, OutputSpec, String, Ends), RenderError> {
                let device = cpal::default_host()
                    .default_output_device()
                    .ok_or_else(|| output_error("there is no default output device"))?;
                let config = float_config(&device)?;
                let spec = OutputSpec {
                    rate: config.sample_rate(),
                    channels: usize::from(config.channels()),
                };
                let name = device
                    .description()
                    .map_or_else(|_| "default".to_owned(), |d| d.name().to_owned());
                let (mut samples, received) = rtrb::RingBuffer::new(1);
                let (mut ends, mut callback) = queues(spec, &errors);
                ends.stream_errors = Some(Box::new(ErrorSample {
                    received,
                    latest: None,
                }));
                let stream_config = cpal::StreamConfig {
                    channels: config.channels(),
                    sample_rate: config.sample_rate(),
                    buffer_size: cpal::BufferSize::Default,
                };
                // Only an error that ends the stream loses the output. On
                // Windows, cpal also says so here when its thread could not
                // be given audio scheduling or a time-critical priority,
                // and plays on at normal priority.
                let stream = device
                    .build_output_stream::<f32, _, _>(
                        stream_config,
                        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                            callback.render(data);
                        },
                        move |error| record_error(error, &errors, &mut samples),
                        None,
                    )
                    .and_then(|stream| stream.play().map(|()| stream))
                    .map_err(output_error)?;
                Ok((stream, spec, name, ends))
            };
            let opened = open();
            drop(guard);
            match opened {
                Ok((stream, spec, name, ends)) => {
                    let sent = ready_tx.send(Ok((spec, name, ends))).is_ok();
                    drop(wake);
                    if sent {
                        let _ = stopped.recv();
                    }
                    drop(stream);
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            }
        })
        .map_err(output_error)?;
    let (spec, name, ends) = scope.recv_until(
        &ready_rx,
        deadline,
        "the output thread stopped",
        "opening the audio output timed out",
    )?;
    let output = DeviceOutput {
        name,
        stop: Some(stop),
        closed,
    };
    Ok((output, spec, ends))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use cpal::traits::{DeviceTrait, HostTrait};

    use super::float_config;

    #[test]
    fn repeated_stream_errors_keep_a_sample_and_the_full_count() {
        use super::super::StreamErrors;
        use super::{ErrorSample, Ordering, Shared, record_error};
        use crate::audio::HostAudio;
        use cpal::{Error, ErrorKind};
        let shared = Shared::with_host(HostAudio::unmanaged());
        let (mut sent, received) = rtrb::RingBuffer::new(1);
        let mut sample = ErrorSample {
            received,
            latest: None,
        };
        for _ in 0..3 {
            record_error(
                Error::with_message(ErrorKind::RealtimeDenied, "priority unavailable"),
                &shared,
                &mut sent,
            );
        }
        assert_eq!(shared.stream_errors.load(Ordering::Relaxed), 3);
        assert!(!shared.lost.load(Ordering::Relaxed));
        assert_eq!(
            sample.sample(),
            Some((
                ErrorKind::RealtimeDenied.to_string(),
                "priority unavailable".into()
            ))
        );
        record_error(
            Error::new(ErrorKind::DeviceNotAvailable),
            &shared,
            &mut sent,
        );
        assert!(shared.lost.load(Ordering::Relaxed));
        assert_eq!(shared.stream_errors.load(Ordering::Relaxed), 4);
        assert_eq!(
            sample.sample().unwrap().0,
            ErrorKind::DeviceNotAvailable.to_string()
        );
    }

    #[test]
    fn stream_invalidation_marks_stale_only_with_host_gate_and_device_loss_stays_lost() {
        use super::{Ordering, Shared, record_error};
        use crate::audio::HostAudio;
        use cpal::{Error, ErrorKind};

        // No gate: DeviceChanged is ignored; StreamInvalidated and DeviceNotAvailable lose it.
        let unmanaged = Shared::with_host(HostAudio::unmanaged());
        let (mut sent, _received) = rtrb::RingBuffer::new(4);
        record_error(
            Error::with_message(ErrorKind::DeviceChanged, "Audio route changed"),
            &unmanaged,
            &mut sent,
        );
        assert!(!unmanaged.lost.load(Ordering::SeqCst));
        assert!(!unmanaged.invalidated.load(Ordering::SeqCst));
        record_error(
            Error::with_message(ErrorKind::StreamInvalidated, "Audio route changed"),
            &unmanaged,
            &mut sent,
        );
        assert!(unmanaged.lost.load(Ordering::SeqCst));
        assert!(!unmanaged.invalidated.load(Ordering::SeqCst));

        // Gate attached (both unheld and held): StreamInvalidated marks invalidated (not lost),
        // while DeviceNotAvailable and HostUnavailable still mark lost.
        for hold in [false, true] {
            let host = HostAudio::new();
            if hold {
                host.hold();
            }
            let managed = Shared::with_host(host);
            let (mut sent, _received) = rtrb::RingBuffer::new(4);
            record_error(
                Error::with_message(ErrorKind::DeviceChanged, "Audio route changed"),
                &managed,
                &mut sent,
            );
            assert!(!managed.lost.load(Ordering::SeqCst));
            assert!(!managed.invalidated.load(Ordering::SeqCst));
            record_error(
                Error::with_message(ErrorKind::StreamInvalidated, "Audio route changed"),
                &managed,
                &mut sent,
            );
            assert!(!managed.lost.load(Ordering::SeqCst));
            assert!(managed.invalidated.load(Ordering::SeqCst));
            record_error(
                Error::with_message(ErrorKind::DeviceNotAvailable, "No suitable audio route"),
                &managed,
                &mut sent,
            );
            assert!(managed.lost.load(Ordering::SeqCst));
        }

        let managed = Shared::with_host(HostAudio::new());
        let (mut sent, _received) = rtrb::RingBuffer::new(4);
        record_error(Error::new(ErrorKind::HostUnavailable), &managed, &mut sent);
        assert!(managed.lost.load(Ordering::SeqCst));
        assert!(!managed.invalidated.load(Ordering::SeqCst));
    }

    /// Holds its thread's end, after the stream is closed, until its sender
    /// is dropped, as cpal's `CoUninitialize` on Windows can.
    struct Teardown(mpsc::Receiver<()>);

    impl Drop for Teardown {
        fn drop(&mut self) {
            let _ = self.0.recv();
        }
    }

    thread_local! {
        static TEARDOWN: std::cell::RefCell<Option<Teardown>> =
            const { std::cell::RefCell::new(None) };
    }

    /// What a test holds of an output's thread.
    struct Held {
        /// Sent or dropped, lets the stopped thread close its stream.
        unwedge: mpsc::SyncSender<()>,
        /// Says the stream has been closed.
        closed: mpsc::Receiver<()>,
        /// Dropped, lets the thread's teardown finish.
        teardown: mpsc::SyncSender<()>,
    }

    /// An output whose thread, once stopped, closes its stream only when
    /// let, and then holds its teardown until let.
    fn wedgeable() -> (super::DeviceOutput, Held) {
        let (stop, stopped) = mpsc::sync_channel::<()>(1);
        let (ending, ended) = mpsc::sync_channel::<()>(0);
        let (unwedge, wedged) = mpsc::sync_channel::<()>(1);
        let (closing, closed) = mpsc::sync_channel::<()>(1);
        let (teardown, tearing) = mpsc::sync_channel::<()>(0);
        std::thread::Builder::new()
            .spawn(move || {
                TEARDOWN.with(|held| *held.borrow_mut() = Some(Teardown(tearing)));
                let _ending = ending;
                let _ = stopped.recv();
                let _ = wedged.recv();
                let _ = closing.send(());
            })
            .unwrap();
        let output = super::DeviceOutput {
            name: "test".to_owned(),
            stop: Some(stop),
            closed: ended,
        };
        let held = Held {
            unwedge,
            closed,
            teardown,
        };
        (output, held)
    }

    /// Runs `stop_within(within)` on a thread of its own, and says whether
    /// it returned within a minute.
    fn stops(mut output: super::DeviceOutput, within: Duration) -> bool {
        let (returned, stopped) = mpsc::sync_channel::<()>(1);
        let _stopping = std::thread::Builder::new()
            .spawn(move || {
                output.stop_within(within);
                let _ = returned.send(());
            })
            .unwrap();
        stopped.recv_timeout(Duration::from_secs(60)).is_ok()
    }

    /// Stopping the output returns while its thread is wedged closing the
    /// stream, and leaves the thread to finish on its own.
    #[test]
    fn stop_leaves_wedged_thread() {
        let (output, held) = wedgeable();
        assert!(
            stops(output, Duration::from_millis(10)),
            "stopping the output never returned"
        );
        assert!(held.closed.try_recv().is_err(), "the stream closed early");
        held.unwedge.send(()).unwrap();
        held.closed.recv().unwrap();
    }

    /// Stopping the output waits for the stream to close, and not for the
    /// teardown of its thread after that.
    #[test]
    fn stop_waits_for_close_not_teardown() {
        let (output, held) = wedgeable();
        drop(held.unwedge);
        assert!(
            stops(output, Duration::from_secs(60)),
            "stopping the output waited on the thread's teardown"
        );
        held.closed.try_recv().unwrap();
        drop(held.teardown);
    }

    /// Opens the system's default output and builds a stream on it, never
    /// starting it, so nothing is played. It touches a real device, so no
    /// run of the tests does it unasked:
    ///
    /// ```text
    /// cargo test -p ritornel-playback --features audio-output \
    ///     -- --ignored the_default_output_opens
    /// ```
    #[test]
    #[ignore = "opens the system's default output device"]
    fn the_default_output_opens() {
        let host = cpal::default_host();
        let device = host.default_output_device().unwrap();
        let config = float_config(&device).unwrap();
        let stream = device
            .build_output_stream::<f32, _, _>(
                config.config(),
                |data: &mut [f32], _: &cpal::OutputCallbackInfo| data.fill(0.0),
                |_: cpal::Error| {},
                None,
            )
            .unwrap();
        drop(stream);
    }
}
