//! Playback background workers: the effect worker, which delivers finished
//! listens from the outbox to history; and on a satellite, the puller, which
//! pulls the masters the player waits for. Each player itself runs on an
//! independent per-player `PlayerActor` task. See "Audio pipeline" and
//! "Recording a listen" in docs/internals/playback.md, and "Jobs and outbox"
//! in docs/internals/server.md.
//!
//! Neither depends on a connected client: closing every window changes
//! nothing for either.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use ritornel_contract::{ActiveOutputRuntime, AudioRuntime, OutputProblem, RuntimeCounter};
use ritornel_engine::{
    Clock, Entropy, Error as EngineError, Id, Ingested, LibraryStore, SendStamps, ServerStore,
};
#[cfg(any(test, feature = "test-hooks"))]
use ritornel_playback::OutputOpener;
use ritornel_playback::{
    AudioDiagnostic, CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, CallbackGlitches, Delivered,
    DeliveryOutcome, Destination, HostAudio, LocalAudioBackend, MAX_BACKOFF_MS, Output,
    PendingAudioGlitches, Player, PlayerSetup, SystemTimekeeper, Timekeeper, VolumeCurve,
    clock_boot, close_crashed_listens, deliver_listens_with, forget_superseded_resumes,
    forget_unresumable_resumes,
};
use tracing::{debug, error, info, warn};

use crate::dispatch::{Core, lock};

/// The longest the effect worker sleeps with nothing due.
const IDLE: Duration = Duration::from_secs(60);

/// How this run plays, with what the crash tests ask of it.
#[derive(Debug, Clone, Default)]
pub struct PlaybackRun {
    /// The output, or `None` for a server with no player.
    pub output: Option<Output>,
    /// How the player's `0..=1` volume maps to linear output amplitude.
    pub volume_curve: VolumeCurve,
    /// Optional host-side audio gate (e.g. an iOS `AVAudioSession` bridge)
    /// controlling output silence, session activation/deactivation, and resets.
    pub host_audio: Option<HostAudio>,
    /// Custom audio output opener hook (for deterministic stalled-open tests).
    #[cfg(any(test, feature = "test-hooks"))]
    pub opener: Option<OutputOpener>,
    /// For the crash test alone: the server aborts once the playing track
    /// passes this position, without saving anything.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fail_at_position_ms: Option<i64>,
    /// For the record's tests alone: once the playing track passes this
    /// position, saving its listen fails, and playback goes on.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fail_saves_after_ms: Option<i64>,
    /// For the crash test alone: the server aborts once the library has
    /// taken a listen in and before `server.db` lets it go.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fail_after_ingest: bool,
    /// Whether the player is shown in the system's media session, where
    /// the build has one. Only `serve` asks for it.
    pub media_session: bool,
}

/// What wakes a worker, with a deadline.
#[derive(Debug, Default)]
pub(crate) struct Wake {
    pending: Mutex<bool>,
    woken: Condvar,
}

impl Wake {
    /// Wakes the worker. A wake that comes while it is busy is kept.
    pub(crate) fn wake(&self) {
        *lock(&self.pending) = true;
        self.woken.notify_all();
    }

    /// Waits for up to `at_most`. Returns true if a wake was received.
    pub(crate) fn wait(&self, at_most: Duration) -> bool {
        let (mut pending, _) = self
            .woken
            .wait_timeout_while(lock(&self.pending), at_most, |pending| !*pending)
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *pending)
    }

    /// Waits until woken.
    pub(crate) fn wait_forever(&self) {
        let mut pending = self
            .woken
            .wait_while(lock(&self.pending), |pending| !*pending)
            .unwrap_or_else(PoisonError::into_inner);
        *pending = false;
    }
}

/// Sliding window for surfacing coarse audio problems on status and link
/// surfaces so transient glitches clear automatically once playback recovers.
const GLITCH_WINDOW_MS: i64 = 5 * 60 * 1_000;

/// Minimum ring underruns within [`GLITCH_WINDOW_MS`] before surfacing a coarse
/// problem.
const UNDERRUN_PROBLEM_THRESHOLD: u64 = 3;

/// Minimum late callbacks within [`GLITCH_WINDOW_MS`] before surfacing a coarse
/// problem.
const LATE_CALLBACK_PROBLEM_THRESHOLD: u64 = 10;

/// Maximum timestamped buckets retained per sliding glitch window.
const MAX_WINDOW_BUCKETS: usize = 256;

/// Since-boot audio pipeline diagnostic counters collected on the player's
/// control thread and read by `ops.runtime`, `server.status`, and
/// satellite presence pings without taking the player lock.
#[derive(Debug, Default)]
pub(crate) struct AudioTelemetry {
    counts: Mutex<AudioCounts>,
}

#[derive(Debug, Default)]
struct AudioCounts {
    underruns: RuntimeCounter,
    underrun_frames: RuntimeCounter,
    late_callbacks: RuntimeCounter,
    stream_errors: RuntimeCounter,
    bad_packets: RuntimeCounter,
    dropped_callback_events: RuntimeCounter,
    recent_stream_errors: VecDeque<(i64, u64)>,
    recent_underruns: VecDeque<(i64, u64)>,
    recent_late_callbacks: VecDeque<(i64, u64)>,
}

fn with_delta(counter: RuntimeCounter, delta: u64, now_ms: i64) -> RuntimeCounter {
    if delta == 0 {
        return counter;
    }
    RuntimeCounter {
        count: counter.count.saturating_add(delta),
        last_seen_at_ms: Some(now_ms),
    }
}

fn record_counter(counter: &mut RuntimeCounter, delta: u64, now_ms: i64) {
    *counter = with_delta(*counter, delta, now_ms);
}

fn prune_window(window: &mut VecDeque<(i64, u64)>, now_ms: i64) {
    while let Some(&(ts, _)) = window.front() {
        if now_ms.saturating_sub(ts) > GLITCH_WINDOW_MS {
            window.pop_front();
        } else {
            break;
        }
    }
}

fn push_window(window: &mut VecDeque<(i64, u64)>, now_ms: i64, delta: u64) {
    if delta == 0 {
        return;
    }
    prune_window(window, now_ms);
    let full = window.len() >= MAX_WINDOW_BUCKETS;
    if let Some((last_ts, last_count)) = window.back_mut()
        && (*last_ts == now_ms || full)
    {
        *last_ts = now_ms;
        *last_count = last_count.saturating_add(delta);
        return;
    }
    window.push_back((now_ms, delta));
}

fn window_total(window: &mut VecDeque<(i64, u64)>, now_ms: i64) -> u64 {
    prune_window(window, now_ms);
    window
        .iter()
        .fold(0_u64, |total, &(_, count)| total.saturating_add(count))
}

impl AudioTelemetry {
    pub(crate) fn record(&self, report: &AudioDiagnostic, now_ms: i64) {
        let mut counts = lock(&self.counts);
        match report {
            AudioDiagnostic::Callback { delta, .. } => {
                record_counter(&mut counts.underruns, delta.underruns, now_ms);
                push_window(&mut counts.recent_underruns, now_ms, delta.underruns);
                record_counter(&mut counts.underrun_frames, delta.underrun_frames, now_ms);
                record_counter(&mut counts.late_callbacks, delta.late_callbacks, now_ms);
                push_window(
                    &mut counts.recent_late_callbacks,
                    now_ms,
                    delta.late_callbacks,
                );
                record_counter(
                    &mut counts.dropped_callback_events,
                    delta.dropped_events,
                    now_ms,
                );
            }
            AudioDiagnostic::Stream { count, .. } => {
                record_counter(&mut counts.stream_errors, *count, now_ms);
                push_window(&mut counts.recent_stream_errors, now_ms, *count);
            }
            AudioDiagnostic::SkippedPackets { bad_packets, .. } => {
                record_counter(&mut counts.bad_packets, *bad_packets, now_ms);
            }
        }
    }

    pub(crate) fn snapshot(
        &self,
        now_ms: i64,
        output: Option<ActiveOutputRuntime>,
        problem: Option<OutputProblem>,
        pending: PendingAudioGlitches,
    ) -> AudioRuntime {
        let counts = lock(&self.counts);
        AudioRuntime {
            underruns: with_delta(counts.underruns, pending.underruns, now_ms),
            underrun_frames: with_delta(counts.underrun_frames, pending.underrun_frames, now_ms),
            late_callbacks: with_delta(counts.late_callbacks, pending.late_callbacks, now_ms),
            stream_errors: with_delta(counts.stream_errors, pending.stream_errors, now_ms),
            bad_packets: with_delta(counts.bad_packets, pending.bad_packets, now_ms),
            dropped_callback_events: with_delta(
                counts.dropped_callback_events,
                pending.dropped_callback_events,
                now_ms,
            ),
            output,
            problem,
        }
    }

    /// Coarse, stable summary of recent audio pipeline problems within the
    /// sliding window. Returns `None` once the window elapses with no new
    /// problems above threshold.
    pub(crate) fn coarse_problem(&self, now_ms: i64) -> Option<String> {
        let mut counts = lock(&self.counts);
        if window_total(&mut counts.recent_stream_errors, now_ms) > 0 {
            return Some("audio output reported recent stream errors".to_owned());
        }
        if window_total(&mut counts.recent_underruns, now_ms) >= UNDERRUN_PROBLEM_THRESHOLD {
            return Some("audio output had repeated recent underruns".to_owned());
        }
        if window_total(&mut counts.recent_late_callbacks, now_ms)
            >= LATE_CALLBACK_PROBLEM_THRESHOLD
        {
            return Some("audio output had repeated late callbacks".to_owned());
        }
        None
    }
}

/// Makes the player for this run, as the last run left it, if this run has
/// an output. Listens a dead run left open are closed as crashes either
/// way, so that they are delivered.
#[allow(clippy::too_many_arguments)]
pub(crate) fn restore(
    server: &ServerStore,
    library: Option<&LibraryStore>,
    run: &PlaybackRun,
    server_id: Id,
    run_id: Id,
    clock: &Arc<dyn Clock>,
    entropy: &Arc<dyn Entropy>,
    telemetry: Arc<AudioTelemetry>,
) -> Result<Option<Player>, crate::Error> {
    // Every player's, before any is restored.
    let crashed = close_crashed_listens(server).map_err(crate::Error::Store)?;
    if !crashed.is_empty() {
        info!(
            crashed = crashed.len(),
            "listens an earlier run left open are closed as crashes"
        );
    }
    let unresumable = forget_unresumable_resumes(server).map_err(crate::Error::Store)?;
    if !unresumable.is_empty() {
        warn!(
            listens = unresumable.len(),
            "staged listens that are quarantined or unreadable will not be continued on resume"
        );
    }
    if let Some(library) = library {
        let history = library.history();
        let forgotten =
            forget_superseded_resumes(server, &|record| history.holds_another_record(record))
                .map_err(crate::Error::Store)?;
        if !forgotten.is_empty() {
            warn!(
                listens = forgotten.len(),
                "the library holds another record of listens this server would have continued, \
                 as after a restore from a backup or an ID used again by another endpoint: \
                 what is played next is a play of its own"
            );
        }
    }
    let Some(output) = run.output else {
        return Ok(None);
    };
    // The output is opened when the first track is, so a server restored
    // paused opens no device until it is asked to play.
    let diag_clock = Arc::clone(clock);
    let mut renderer = LocalAudioBackend::new(output)
        .with_volume_curve(run.volume_curve)
        .with_diagnostics(move |report| {
            telemetry.record(&report, diag_clock.now_ms());
            log_audio(report);
        });
    if let Some(host) = run.host_audio.clone() {
        renderer = renderer.with_host_audio(host);
    }
    #[cfg(any(test, feature = "test-hooks"))]
    let renderer = renderer.with_opener(run.opener.clone());
    match SystemTimekeeper.boot() {
        Some(boot) => debug!(%boot, "listens are stamped with the machine's boot"),
        None => warn!(
            "the machine's boot ID cannot be read: listens are stamped with this run's, and one \
             closed by a restart is dated by the wall clock"
        ),
    }
    let setup = PlayerSetup {
        server_id,
        player_id: server_id,
        device: None,
        platform: Some(ritornel_playback::current_platform()),
        run: run_id,
        clock: Arc::clone(clock),
        timekeeper: Arc::new(SystemTimekeeper),
        entropy: Arc::clone(entropy),
        checkpoint_every_ms: CHECKPOINT_EVERY_MS,
        close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
    };
    let (player, _) = Player::restore(
        setup,
        Box::new(renderer),
        server,
        library.map(|library| library.store() as &dyn ritornel_playback::Catalog),
    )
    .map_err(crate::Error::Store)?;
    #[cfg(any(test, feature = "test-hooks"))]
    let player = player
        .with_crash_at(run.fail_at_position_ms)
        .with_save_failure(run.fail_saves_after_ms);
    let state = player.state();
    // Every start of a server with an output says this, so it is not news.
    debug!(
        output = %state.output.0,
        rate = state.output.1,
        status = state.status.as_str(),
        position_ms = state.position_ms,
        queue = state.queue_length,
        "the player is restored"
    );
    Ok(Some(player))
}

fn log_audio(report: AudioDiagnostic) {
    match report {
        AudioDiagnostic::Callback {
            rate_hz,
            installed_span,
            total,
            delta:
                CallbackGlitches {
                    underruns,
                    underrun_frames,
                    last_underrun_ns,
                    late_callbacks,
                    last_callback_gap_ns,
                    dropped_events,
                },
        } => {
            warn!(
                rate_hz,
                installed_span,
                total_underruns = total.underruns,
                total_underrun_frames = total.underrun_frames,
                total_late_callbacks = total.late_callbacks,
                total_dropped_events = total.dropped_events,
                underruns,
                underrun_frames,
                last_underrun_ms = last_underrun_ns as f64 / 1_000_000.0,
                late_callbacks,
                last_gap_ms = last_callback_gap_ns as f64 / 1_000_000.0,
                dropped_events,
                "audio callback glitches"
            );
        }
        AudioDiagnostic::Stream {
            count,
            total,
            kind,
            message,
        } => {
            warn!(count, total, %kind, detail = %message, "audio stream reported an error");
        }
        AudioDiagnostic::SkippedPackets { span, bad_packets } => {
            warn!(span, bad_packets, "decoder skipped corrupt packets");
        }
    }
}

/// Delivers due staged listens from `server.db`'s outbox into `library`
/// synchronously during startup. Used when starting on a restored library so
/// crashed or queued local listens are already in history before a Last.fm
/// import can release the restore hold.
pub(crate) fn deliver_startup_outbox(
    server: &ServerStore,
    library: &LibraryStore,
    clock: &dyn Clock,
    run_id: Id,
) {
    let stamps = || stamps(clock, run_id);
    loop {
        match deliver_to_library(server, library, clock, &stamps, &|| Ok(()), &|_| {}) {
            Ok(done) => {
                if !done.delivered.is_empty() {
                    info!(
                        delivered = done.delivered.len(),
                        duplicates = done.duplicates,
                        "staged listens delivered to history before restore reconciliation"
                    );
                }
                for (listen, problem) in &done.failed {
                    warn!(
                        listen = %listen,
                        error = %problem,
                        "staged listen could not be delivered before restore reconciliation"
                    );
                }
                if done.delivered.is_empty()
                    || done.next_due_ms.is_none_or(|due| due > clock.now_ms())
                {
                    break;
                }
            }
            Err(failed) => {
                warn!(
                    error = %failed,
                    "staged listens could not be delivered before restore reconciliation"
                );
                break;
            }
        }
    }
}

/// How long the thread that pulls masters waits when nothing wakes it.
/// Every call and tick that leaves the player waiting wakes it, so this is
/// only a fallback.
const PULL_IDLE: Duration = Duration::from_secs(30);

/// Delay after a trim, given the last retry that timed out without a wake.
pub(crate) fn trim_retry(previous: Option<Duration>, unchanged: bool) -> Duration {
    match previous {
        Some(delay) if unchanged => (delay * 2).min(PULL_IDLE),
        _ => Duration::from_secs(1),
    }
}

/// The running threads. Dropping them tells them to stop.
#[derive(Debug)]
pub(crate) struct Workers {
    core: Arc<Core>,
    /// This run of the server, the boot ID of last resort.
    run_id: Id,
    stop: Arc<AtomicBool>,
    puller: Option<JoinHandle<()>>,
    deliverer: Option<JoinHandle<()>>,
}

impl Workers {
    /// Starts the puller, if this server has a player of its own, and the
    /// effect worker. Each player runs its own async `PlayerActor` task.
    pub(crate) fn start(core: Arc<Core>, run_id: Id) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let puller = if core.has_player() {
            let (pulling, stop_pulling) = (Arc::clone(&core), Arc::clone(&stop));
            let puller = std::thread::Builder::new()
                .name("ritornel-pull".to_owned())
                .spawn(move || pull(&pulling, &stop_pulling))?;
            Some(puller)
        } else {
            None
        };
        let deliverer = {
            let (core, stop) = (Arc::clone(&core), Arc::clone(&stop));
            std::thread::Builder::new()
                .name("ritornel-outbox".to_owned())
                .spawn(move || deliver(&core, &stop, run_id))?
        };
        // Whatever the last run left is waiting.
        core.deliveries().wake();
        Ok(Self {
            core,
            run_id,
            stop,
            puller,
            deliverer: Some(deliverer),
        })
    }

    /// Stops the threads and waits for them, then shuts the local player down
    /// cleanly and returns the run ID and local player actor handle so the
    /// caller can await the actor and flush final listens once external players
    /// have also finished closing theirs.
    pub(crate) fn stop(mut self) -> (Id, Option<tokio::task::JoinHandle<()>>) {
        self.signal();
        let _cancel = self.core.begin_local_cancel();
        for thread in [self.puller.take(), self.deliverer.take()]
            .into_iter()
            .flatten()
        {
            let worker = thread.thread().clone();
            if thread.join().is_err() {
                error!(
                    worker = worker.name().unwrap_or("unnamed"),
                    "playback worker panicked"
                );
            }
        }
        let actor = self.core.shutdown_player();
        (self.run_id, actor)
    }

    fn signal(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.core.deliveries().wake();
        self.core.pulls().wake();
    }
}

/// Flushes listens closed during shutdown into history or to the hub.
pub(crate) fn deliver_final(core: &Core, run_id: Id) {
    let clock = ritornel_engine::SystemClock;
    if let Some(Err(failed)) = deliver_now(core, &clock, run_id, &|| Ok(())) {
        warn!(error = %failed, "listens could not be delivered before the stop; the next run will");
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.signal();
    }
}

/// The stamps of one send, taken afresh: the machine's boot with its
/// monotonic clock, or this run where the machine's boot cannot be read.
fn stamps(clock: &dyn Clock, run_id: Id) -> SendStamps {
    SendStamps {
        sent_at_ms: clock.now_ms(),
        sent_mono_ms: SystemTimekeeper.mono_ms(),
        sent_boot: clock_boot(&SystemTimekeeper, run_id),
    }
}

fn deliver_to_library(
    server: &ServerStore,
    library: &LibraryStore,
    clock: &dyn Clock,
    stamps: &dyn Fn() -> SendStamps,
    after_ingest: &dyn Fn() -> Result<(), EngineError>,
    on_unresumable: &dyn Fn(Id),
) -> Result<Delivered, EngineError> {
    let history = library.history();
    let dest = Destination {
        library: library.library_id(),
        ingest: &|record| match history.ingest_listen(record, stamps(), None)? {
            Ingested::Stored(_) => Ok(DeliveryOutcome::Stored),
            Ingested::Duplicate => Ok(DeliveryOutcome::Duplicate),
            Ingested::Conflict => Ok(DeliveryOutcome::Conflict),
        },
    };
    let cancel = || false;
    deliver_listens_with(
        server,
        &dest,
        clock,
        after_ingest,
        MAX_BACKOFF_MS,
        &cancel,
        on_unresumable,
    )
}

/// Delivers the listens whose turn has come: into the library, on a hub,
/// or to the hub, on a satellite. `None` on a server with neither.
fn deliver_now(
    core: &Core,
    clock: &dyn Clock,
    run_id: Id,
    after_ingest: &dyn Fn() -> Result<(), EngineError>,
) -> Option<Result<Delivered, EngineError>> {
    let stamps = || stamps(clock, run_id);
    core.with_library(|server, library| {
        deliver_to_library(server, library, clock, &stamps, after_ingest, &|id| {
            core.forget_live_resumes(id);
        })
    })
    .or_else(|| core.deliver_to_hub(clock, &stamps, after_ingest))
}

/// Reads what the current entry shows and fetches what the player waits for,
/// one master at a time, with the player let go meanwhile, and hands each back
/// to it as soon as it can be opened. It ends with what is still being pulled
/// let go of.
fn pull(core: &Arc<Core>, stop: &Arc<AtomicBool>) {
    let mut deferred = Vec::new();
    let mut previous_retry = None;
    while !stop.load(Ordering::SeqCst) {
        let retry = core.tend_masters(&mut deferred, previous_retry.take());
        core.show_current();
        let Some((fetch, hub)) = core.wanted_master() else {
            if !core.pulls().wait(retry.unwrap_or(PULL_IDLE)) {
                previous_retry = retry;
            }
            continue;
        };
        let wanted: crate::hub_catalog::Wanted = {
            let (core, stop) = (Arc::clone(core), Arc::clone(stop));
            Arc::new(move || !stop.load(Ordering::SeqCst) && core.awaits(fetch))
        };
        let outcome = hub.fetch(fetch, &wanted).map_err(|error| error.to_string());
        if let Err(why) = &outcome {
            // Let go of, or asked for again, meanwhile.
            if !wanted() {
                continue;
            }
            warn!(appearance = %fetch.appearance, %why, "a master could not be pulled from the hub");
        }
        if !stop.load(Ordering::SeqCst) {
            core.master_fetched(&hub, fetch, outcome);
        }
    }
    core.masters().stop();
}

fn deliver(core: &Core, stop: &AtomicBool, run_id: Id) {
    let clock = ritornel_engine::SystemClock;
    while !stop.load(Ordering::SeqCst) {
        let after_ingest = || {
            #[cfg(any(test, feature = "test-hooks"))]
            if core.services.fail_after_ingest {
                crate::fail_point();
            }
            Ok(())
        };
        let done = deliver_now(core, &clock, run_id, &after_ingest);
        let wait = match done {
            Some(Ok(done)) => {
                if !done.delivered.is_empty() {
                    // A play that counts may now be scrobbled.
                    core.wake_scrobbler();
                    info!(
                        delivered = done.delivered.len(),
                        sent_again = done.duplicates,
                        "listens delivered"
                    );
                }
                for (listen, reason) in &done.failed {
                    warn!(listen_id = %listen, %reason, "a listen could not be delivered; it is tried again");
                }
                done.next_due_ms.map_or(IDLE, |due| {
                    let wait = due.saturating_sub(clock.now_ms()).max(0);
                    Duration::from_millis(u64::try_from(wait).unwrap_or(0)).min(IDLE)
                })
            }
            Some(Err(failed)) => {
                error!(error = %failed, "delivering listens failed");
                IDLE
            }
            // No library and no hub: nothing can be delivered until there
            // is one.
            None => IDLE,
        };
        core.deliveries().wait(wait);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_engine::{Id, LibraryStore, OsEntropy, ServerStore, WriteRequest};
    use ritornel_playback::{close_crashed_listens, undelivered_listens};

    use super::deliver_startup_outbox;
    use crate::testing::{Scratch, SetClock};

    #[test]
    fn unchanged_cache_evictions_back_off_until_the_worker_wakes_or_files_change() {
        use super::trim_retry;
        use std::time::Duration;

        let mut previous = None;
        for seconds in [1, 2, 4, 8, 16, 30, 30] {
            let delay = trim_retry(previous, true);
            assert_eq!(delay, Duration::from_secs(seconds));
            previous = Some(delay);
        }
        assert_eq!(trim_retry(previous, false), Duration::from_secs(1));
        assert_eq!(trim_retry(None, true), Duration::from_secs(1));
    }

    #[test]
    fn deliver_startup_outbox_drains_due_local_outbox_rows_synchronously() {
        let t0 = 1_794_776_400_000_i64;
        let scratch = Scratch::new();
        let server_path = scratch.path().join("server.db");
        let library_path = scratch.path().join("library.db");
        let clock = Arc::new(SetClock::at(t0));
        let entropy = Arc::new(OsEntropy);
        let server = ServerStore::open(&server_path, clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (library, _) = LibraryStore::create(
            &library_path,
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        let listener = library.history().default_listener().unwrap().unwrap();
        let account = library
            .history()
            .ensure_service_account("lastfm", "someone", None)
            .unwrap();

        // Seed one track in `library.db` so the staged listen resolves cleanly.
        let app_id = Id::from_bytes([0x11; 16]);
        let asset_id = Id::from_bytes([0x12; 16]);
        let item_id = Id::from_bytes([0x13; 16]);
        let listen_id = Id::from_bytes([0x14; 16]);
        let old_boot = Id::from_bytes([0x15; 16]);
        drop(library);
        {
            let lib = rusqlite::Connection::open(&library_path).unwrap();
            ritornel_store::cold::register(&lib).unwrap();
            lib.execute(
                "INSERT INTO source (role, public_uuid, server_id, name, kind, created_at_ms, rev)
                 VALUES ('root', ?1, (SELECT id FROM server WHERE public_uuid = ?2),
                         'music', 'master', 0, 1)",
                (
                    Id::from_bytes([0x21; 16]).as_bytes(),
                    identity.server_id.as_bytes(),
                ),
            )
            .unwrap();
            lib.execute(
                "INSERT INTO source (role, public_uuid, kind, name, root_id, created_at_ms, rev)
                 VALUES ('items', ?1, 'folder', 'music', 1, 0, 1)",
                [Id::from_bytes([0x22; 16]).as_bytes()],
            )
            .unwrap();
            let source = lib.last_insert_rowid();
            lib.execute(
                "INSERT INTO artist_credit (display_text, rev) VALUES ('Moss Arcade', 1)",
                [],
            )
            .unwrap();
            let credit = lib.last_insert_rowid();
            let group_pid = Id::from_bytes([0x23; 16]);
            lib.execute(
                "INSERT INTO entity (kind, public_uuid, rev) VALUES ('release_group', ?1, 1)",
                [group_pid.as_bytes()],
            )
            .unwrap();
            let group = lib.last_insert_rowid();
            lib.execute(
                "INSERT INTO release_group (id, public_uuid, rev) VALUES (?1, ?2, 1)",
                (group, group_pid.as_bytes()),
            )
            .unwrap();
            let release_pid = Id::from_bytes([0x24; 16]);
            lib.execute(
                "INSERT INTO entity (kind, public_uuid, rev) VALUES ('release', ?1, 1)",
                [release_pid.as_bytes()],
            )
            .unwrap();
            let release = lib.last_insert_rowid();
            lib.execute(
                "INSERT INTO release (id, public_uuid, release_group_id, display_title, rev)
                 VALUES (?1, ?2, ?3, 'Tin Weather', 1)",
                (release, release_pid.as_bytes(), group),
            )
            .unwrap();
            let recording_pid = Id::from_bytes([0x25; 16]);
            lib.execute(
                "INSERT INTO entity (kind, public_uuid, rev) VALUES ('recording', ?1, 1)",
                [recording_pid.as_bytes()],
            )
            .unwrap();
            let recording = lib.last_insert_rowid();
            lib.execute(
                "INSERT INTO recording
                   (id, public_uuid, display_title, display_artist_credit_id, rev)
                 VALUES (?1, ?2, 'Paper Kites', ?3, 1)",
                (recording, recording_pid.as_bytes(), credit),
            )
            .unwrap();
            lib.execute(
                "INSERT INTO entity (kind, public_uuid, rev) VALUES ('track', ?1, 1)",
                [app_id.as_bytes()],
            )
            .unwrap();
            let appearance = lib.last_insert_rowid();
            lib.execute(
                "INSERT INTO track
                   (id, public_uuid, recording_id, release_id, display_title,
                    display_artist_credit_id, display_disc_number, display_track_number,
                    display_duration_ms, rev)
                 VALUES (?1, ?2, ?3, ?4, 'Paper Kites', ?5, 1, 1, 240000, 1)",
                (appearance, app_id.as_bytes(), recording, release, credit),
            )
            .unwrap();
            lib.execute(
                "INSERT INTO audio_asset
                   (public_uuid, hash_scheme, audio_hash, codec, sample_rate_hz, channel_layout,
                    bit_depth, lossless, duration_ms, rev)
                 VALUES (?1, 1, ?2, 'flac', 44100, 'stereo', 16, 1, 240000, 1)",
                (asset_id.as_bytes(), Id::from_bytes([0x26; 16]).as_bytes()),
            )
            .unwrap();
            let asset = lib.last_insert_rowid();
            lib.execute(
                "INSERT INTO source_item
                   (public_uuid, source_id, item_kind, provider_key, size_bytes, mtime_ms,
                    first_seen_at_ms, rev)
                 VALUES (?1, ?2, 'file', '01.flac', 1000, 0, 0, 1)",
                (item_id.as_bytes(), source),
            )
            .unwrap();
            let item = lib.last_insert_rowid();
            lib.execute(
                "INSERT INTO source_item_revision
                   (source_item_id, revision_number, payload_hash, payload_zstd, audio_asset_id,
                    observed_at_ms, rev)
                 VALUES (?1, 1, ?2, zstd_compress('{}'), ?3, 0, 1)",
                (item, Id::from_bytes([0x27; 16]).as_bytes(), asset),
            )
            .unwrap();
            let revision = lib.last_insert_rowid();
            lib.execute(
                "UPDATE source_item SET current_revision_id = ?2, current_recording_id = ?3
                 WHERE id = ?1",
                (item, revision, recording),
            )
            .unwrap();
            lib.execute(
                "INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                     VALUES (?1, ?2, ?3, 'new', 1)",
                (item, recording, appearance),
            )
            .unwrap();
        }
        // Mark the library copy as backed up (creates per-account hold).
        assert!(ritornel_engine::backup::hold_sending(&library_path, t0).unwrap());

        // Stage an open listen in `server.db`, as a backup taken mid-playback holds.
        drop(server);
        {
            let srv = rusqlite::Connection::open(&server_path).unwrap();
            srv.execute(
                "INSERT INTO observation_outbox (
                   observation_uuid, queue_entry_uuid, listener_uuid, played_on_server_uuid,
                   player_uuid,
                   track_uuid, audio_asset_uuid, copy_kind, source_item_uuid,
                   source_revision_number, started_at_ms, zone_name, started_mono_ms,
                   boot_uuid, start_reason, continues_observation_uuid, start_position_ms,
                   track_duration_ms, played_ms, heard_ranges_json, max_position_ms,
                   context_kind, shuffle, checkpoint_position_ms, checkpoint_at_ms,
                   checkpoint_mono_ms, end_position_ms, end_reason, ended_at_ms,
                   ended_mono_ms)
                 VALUES (?1, NULL, ?2, ?3, ?3, ?4, ?5, 'master', ?6, 1, ?7, 'America/New_York',
                   1000, ?8, 'user_pick', NULL, 0, 240000, 180000, '[[0,180000]]', 180000,
                   'album', 0, 180000, ?9, NULL, NULL, NULL, NULL, NULL)",
                rusqlite::params![
                    listen_id.as_bytes(),
                    listener.as_bytes(),
                    identity.server_id.as_bytes(),
                    app_id.as_bytes(),
                    asset_id.as_bytes(),
                    item_id.as_bytes(),
                    t0 - 180_000,
                    old_boot.as_bytes(),
                    t0,
                ],
            )
            .unwrap();
        }

        // Reopen both stores as startup does: close crashed listens and drain
        // synchronously before workers start.
        clock.set(t0 + 60_000);
        let server = ServerStore::open(&server_path, clock.clone(), entropy.clone()).unwrap();
        let library =
            LibraryStore::open(&library_path, identity.server_id, clock.clone(), entropy).unwrap();
        assert!(
            library
                .history()
                .opened_restored(Some(account))
                .unwrap()
                .is_some()
        );
        assert_eq!(close_crashed_listens(&server).unwrap(), [listen_id]);
        assert_eq!(undelivered_listens(&server).unwrap(), 1);

        deliver_startup_outbox(&server, &library, &*clock, Id::from_bytes([0x99; 16]));

        assert_eq!(undelivered_listens(&server).unwrap(), 0);
        let recent = library.history().recent_plays(listener, 10, None).unwrap();
        assert_eq!(recent.len(), 1);
    }

    #[test]
    fn audio_telemetry_accumulates_merges_pending_and_clears_windowed_problems() {
        use super::{AudioTelemetry, GLITCH_WINDOW_MS};
        use ritornel_playback::{AudioDiagnostic, CallbackGlitches, PendingAudioGlitches};

        let telemetry = AudioTelemetry::default();
        assert_eq!(telemetry.coarse_problem(1_000), None);

        // Two underruns and nine late callbacks stay below the coarse problem threshold.
        telemetry.record(
            &AudioDiagnostic::Callback {
                rate_hz: 48_000,
                installed_span: 1,
                delta: CallbackGlitches {
                    underruns: 2,
                    underrun_frames: 512,
                    last_underrun_ns: 0,
                    late_callbacks: 9,
                    last_callback_gap_ns: 0,
                    dropped_events: 0,
                },
                total: CallbackGlitches::default(),
            },
            1_000,
        );
        assert_eq!(telemetry.coarse_problem(1_000), None);

        // A third underrun within the window trips a stable problem string.
        telemetry.record(
            &AudioDiagnostic::Callback {
                rate_hz: 48_000,
                installed_span: 1,
                delta: CallbackGlitches {
                    underruns: 1,
                    underrun_frames: 256,
                    last_underrun_ns: 0,
                    late_callbacks: 0,
                    last_callback_gap_ns: 0,
                    dropped_events: 0,
                },
                total: CallbackGlitches::default(),
            },
            2_000,
        );
        assert_eq!(
            telemetry.coarse_problem(2_000).as_deref(),
            Some("audio output had repeated recent underruns")
        );

        // Additional underruns keep the exact same stable text.
        telemetry.record(
            &AudioDiagnostic::Callback {
                rate_hz: 48_000,
                installed_span: 1,
                delta: CallbackGlitches {
                    underruns: 5,
                    underrun_frames: 1024,
                    last_underrun_ns: 0,
                    late_callbacks: 0,
                    last_callback_gap_ns: 0,
                    dropped_events: 0,
                },
                total: CallbackGlitches::default(),
            },
            2_500,
        );
        assert_eq!(
            telemetry.coarse_problem(2_500).as_deref(),
            Some("audio output had repeated recent underruns")
        );

        // Once the window elapses with no new glitches, coarse_problem clears.
        let after_window = 2_500 + GLITCH_WINDOW_MS + 1;
        assert_eq!(telemetry.coarse_problem(after_window), None);

        // Ten late callbacks in the window trip the late-callback problem and clear after the window.
        telemetry.record(
            &AudioDiagnostic::Callback {
                rate_hz: 48_000,
                installed_span: 1,
                delta: CallbackGlitches {
                    underruns: 0,
                    underrun_frames: 0,
                    last_underrun_ns: 0,
                    late_callbacks: 10,
                    last_callback_gap_ns: 0,
                    dropped_events: 0,
                },
                total: CallbackGlitches::default(),
            },
            after_window,
        );
        assert_eq!(
            telemetry.coarse_problem(after_window).as_deref(),
            Some("audio output had repeated late callbacks")
        );

        // Any stream error in the window takes priority and clears after the window.
        telemetry.record(
            &AudioDiagnostic::Stream {
                count: 1,
                total: 1,
                kind: "device".to_owned(),
                message: "unplugged".to_owned(),
            },
            after_window + 1_000,
        );
        telemetry.record(
            &AudioDiagnostic::SkippedPackets {
                span: 1,
                bad_packets: 3,
            },
            after_window + 2_000,
        );
        assert_eq!(
            telemetry.coarse_problem(after_window + 2_000).as_deref(),
            Some("audio output reported recent stream errors")
        );
        assert_eq!(
            telemetry.coarse_problem(after_window + 1_000 + GLITCH_WINDOW_MS + 1),
            None
        );

        // Snapshot merges unreported pending deltas without mutating stored totals.
        let pending = PendingAudioGlitches {
            underruns: 1,
            underrun_frames: 128,
            late_callbacks: 2,
            stream_errors: 0,
            bad_packets: 4,
            dropped_callback_events: 1,
        };
        let snap = telemetry.snapshot(after_window + 3_000, None, None, pending);
        assert_eq!(snap.underruns.count, 9);
        assert_eq!(snap.underruns.last_seen_at_ms, Some(after_window + 3_000));
        assert_eq!(snap.underrun_frames.count, 1920);
        assert_eq!(snap.late_callbacks.count, 21);
        assert_eq!(snap.stream_errors.count, 1);
        assert_eq!(
            snap.stream_errors.last_seen_at_ms,
            Some(after_window + 1_000)
        );
        assert_eq!(snap.bad_packets.count, 7);
        assert_eq!(snap.dropped_callback_events.count, 1);

        // A subsequent snapshot with no pending deltas sees only the recorded totals.
        let snap_plain = telemetry.snapshot(
            after_window + 4_000,
            None,
            None,
            PendingAudioGlitches::default(),
        );
        assert_eq!(snap_plain.underruns.count, 8);
        assert_eq!(snap_plain.bad_packets.count, 3);
        assert_eq!(snap_plain.dropped_callback_events.count, 0);
        assert_eq!(snap_plain.dropped_callback_events.last_seen_at_ms, None);
    }

    #[test]
    fn audio_telemetry_saturates_and_ignores_zero_deltas() {
        use super::AudioTelemetry;
        use ritornel_playback::{AudioDiagnostic, CallbackGlitches, PendingAudioGlitches};

        let telemetry = AudioTelemetry::default();
        telemetry.record(
            &AudioDiagnostic::Callback {
                rate_hz: 48_000,
                installed_span: 1,
                delta: CallbackGlitches::default(),
                total: CallbackGlitches::default(),
            },
            1_000,
        );
        telemetry.record(
            &AudioDiagnostic::Stream {
                count: 0,
                total: 0,
                kind: "device".to_owned(),
                message: String::new(),
            },
            1_000,
        );
        telemetry.record(
            &AudioDiagnostic::SkippedPackets {
                span: 1,
                bad_packets: 0,
            },
            1_000,
        );
        let empty = telemetry.snapshot(2_000, None, None, PendingAudioGlitches::default());
        assert_eq!(empty.underruns.last_seen_at_ms, None);
        assert_eq!(empty.stream_errors.last_seen_at_ms, None);
        assert_eq!(empty.bad_packets.last_seen_at_ms, None);

        telemetry.record(
            &AudioDiagnostic::SkippedPackets {
                span: 1,
                bad_packets: u64::MAX - 2,
            },
            3_000,
        );
        telemetry.record(
            &AudioDiagnostic::SkippedPackets {
                span: 1,
                bad_packets: 10,
            },
            4_000,
        );
        // Zero delta after a positive count must preserve the previous timestamp.
        telemetry.record(
            &AudioDiagnostic::SkippedPackets {
                span: 1,
                bad_packets: 0,
            },
            5_000,
        );
        let saturated = telemetry.snapshot(
            6_000,
            None,
            None,
            PendingAudioGlitches {
                bad_packets: 5,
                ..PendingAudioGlitches::default()
            },
        );
        assert_eq!(saturated.bad_packets.count, u64::MAX);
        assert_eq!(saturated.bad_packets.last_seen_at_ms, Some(6_000));

        let plain = telemetry.snapshot(7_000, None, None, PendingAudioGlitches::default());
        assert_eq!(plain.bad_packets.count, u64::MAX);
        assert_eq!(plain.bad_packets.last_seen_at_ms, Some(4_000));
    }
}
