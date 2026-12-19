//! `preparing.json`: what the server is doing before it listens, while that
//! takes more than a moment, so that a client can say so in place of
//! "not connected". See "Process lifecycle" in docs/internals/server.md.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ritornel_contract::local::{self, PreparingPhase};
use tracing::warn;

use crate::server_json;

/// Minimum interval between progress rewrites within an already-published
/// phase, matching the desktop app's 250 ms `preparing.json` poll.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct ActivePhase {
    phase: PreparingPhase,
    started_at: Instant,
    generation: u64,
}

struct Published {
    done: Option<u64>,
    total: Option<u64>,
    at: Instant,
    generation: u64,
}

struct State {
    active: Option<ActivePhase>,
    ended_at: Option<Instant>,
    published: Option<Published>,
    last_attempt: Option<(u64, Instant)>,
    warned_generation: Option<u64>,
    next_generation: u64,
    stopped: bool,
}

struct Shared {
    path: PathBuf,
    min_wait: Duration,
    progress_interval: Duration,
    done: AtomicU64,
    total: AtomicU64,
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn set_progress(&self, done: u64, total: u64) {
        self.done.store(done.min(total), Ordering::Release);
        self.total.store(total, Ordering::Release);
    }

    fn counts(&self) -> (Option<u64>, Option<u64>) {
        let total = self.total.load(Ordering::Acquire);
        if total == 0 {
            return (None, None);
        }
        let done = self.done.load(Ordering::Acquire).min(total);
        (Some(done), Some(total))
    }
}

/// Publishes pre-listen startup phases and measured progress counts atomically
/// to `preparing.json`, skipping phases shorter than one readiness poll.
/// Dropping it joins the publisher thread and removes the file, which the
/// server does once `server.json` is written.
pub(crate) struct Steps {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for Steps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Steps")
            .field("path", &self.shared.path)
            .finish_non_exhaustive()
    }
}

impl Steps {
    pub(crate) fn with_delay(path: &Path, min_wait: Duration) -> Self {
        Self::with_timing(path, min_wait, PROGRESS_INTERVAL)
    }

    fn with_timing(path: &Path, min_wait: Duration, progress_interval: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                path: path.to_owned(),
                min_wait,
                progress_interval,
                done: AtomicU64::new(0),
                total: AtomicU64::new(0),
                state: Mutex::new(State {
                    active: None,
                    ended_at: None,
                    published: None,
                    last_attempt: None,
                    warned_generation: None,
                    next_generation: 0,
                    stopped: false,
                }),
                wake: Condvar::new(),
            }),
            worker: Mutex::new(None),
        }
    }

    /// Marks the start of `phase`, resetting any previous progress count. The
    /// file is written only if `phase` stays active for at least `min_wait`.
    pub(crate) fn begin(&self, phase: PreparingPhase) {
        self.ensure_worker();
        let Ok(mut state) = self.shared.state.lock() else {
            return;
        };
        self.shared.done.store(0, Ordering::Release);
        self.shared.total.store(0, Ordering::Release);
        state.next_generation = state.next_generation.wrapping_add(1);
        state.ended_at = None;
        state.last_attempt = None;
        state.active = Some(ActivePhase {
            phase,
            started_at: Instant::now(),
            generation: state.next_generation,
        });
        self.shared.wake.notify_all();
    }

    /// Marks the end of the current phase. If the phase was shorter than
    /// `min_wait`, nothing is written for it; if it had already been published,
    /// the publisher retires the file once no new phase starts within
    /// `min_wait`.
    pub(crate) fn end_phase(&self) {
        let Ok(mut state) = self.shared.state.lock() else {
            return;
        };
        if state.active.take().is_some() {
            state.ended_at = Some(Instant::now());
            self.shared.wake.notify_all();
        }
    }

    /// Updates the lock-free `(done, total)` counters for the current phase.
    /// Safe to invoke from inside a SQLite transaction because it performs no
    /// locking or I/O.
    pub(crate) fn set_progress(&self, done: u64, total: u64) {
        self.shared.set_progress(done, total);
    }

    /// Returns a lock-free progress sink backed by this `Steps` instance.
    pub(crate) fn progress_sink(&self) -> Arc<dyn Fn(u64, u64) + Send + Sync> {
        let shared = Arc::clone(&self.shared);
        Arc::new(move |done, total| shared.set_progress(done, total))
    }

    /// Enters `phase` and returns a guard that ends it on drop.
    pub(crate) fn enter(&self, phase: PreparingPhase) -> PhaseGuard<'_> {
        self.begin(phase);
        PhaseGuard { steps: self }
    }

    /// Returns a guard that ends whichever phase is active when dropped.
    pub(crate) fn end_on_drop(&self) -> PhaseGuard<'_> {
        PhaseGuard { steps: self }
    }

    fn ensure_worker(&self) {
        let Ok(mut slot) = self.worker.lock() else {
            return;
        };
        if slot.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        match std::thread::Builder::new()
            .name("preparing-status".to_owned())
            .spawn(move || publish_loop(shared))
        {
            Ok(handle) => *slot = Some(handle),
            Err(error) => warn!(%error, "could not start preparing-status publisher"),
        }
    }
}

/// Ends the active phase in [`Steps`] when dropped.
pub(crate) struct PhaseGuard<'a> {
    steps: &'a Steps,
}

impl Drop for PhaseGuard<'_> {
    fn drop(&mut self) {
        self.steps.end_phase();
    }
}

impl Drop for Steps {
    fn drop(&mut self) {
        if let Ok(mut state) = self.shared.state.lock() {
            state.stopped = true;
            state.active = None;
            self.shared.wake.notify_all();
        }
        if let Ok(mut slot) = self.worker.lock()
            && let Some(handle) = slot.take()
        {
            let _ = handle.join();
        }
        let _ = server_json::remove(&self.shared.path);
    }
}

enum Action {
    Write(ActivePhase, (Option<u64>, Option<u64>)),
    Retire,
}

fn publish_loop(shared: Arc<Shared>) {
    loop {
        let action = {
            let Ok(mut state) = shared.state.lock() else {
                return;
            };
            loop {
                if state.stopped {
                    return;
                }
                let Some(active) = state.active.clone() else {
                    if state.published.is_some() {
                        let retire_at =
                            state.ended_at.unwrap_or_else(Instant::now) + shared.min_wait;
                        let now = Instant::now();
                        if now < retire_at {
                            let Ok((guard, _)) = shared
                                .wake
                                .wait_timeout(state, retire_at.saturating_duration_since(now))
                            else {
                                return;
                            };
                            state = guard;
                            continue;
                        }
                        break Action::Retire;
                    }
                    let Ok(guard) = shared.wake.wait(state) else {
                        return;
                    };
                    state = guard;
                    continue;
                };
                let now = Instant::now();
                let last_attempt = state
                    .last_attempt
                    .filter(|(g, _)| *g == active.generation)
                    .map(|(_, at)| at);
                let published = state
                    .published
                    .as_ref()
                    .filter(|p| p.generation == active.generation);
                if let Some(published) = published {
                    let counts = shared.counts();
                    if counts != (published.done, published.total) {
                        let next_at = last_attempt
                            .map_or(published.at, |attempt| attempt.max(published.at))
                            + shared.progress_interval;
                        if now < next_at {
                            let Ok((guard, _)) = shared
                                .wake
                                .wait_timeout(state, next_at.saturating_duration_since(now))
                            else {
                                return;
                            };
                            state = guard;
                            continue;
                        }
                        break Action::Write(active, counts);
                    }
                    let Ok((guard, _)) = shared.wake.wait_timeout(state, shared.progress_interval)
                    else {
                        return;
                    };
                    state = guard;
                } else {
                    let ready_at = active.started_at + shared.min_wait;
                    let retry_at = last_attempt.map_or(ready_at, |attempt| {
                        (attempt + shared.progress_interval).max(ready_at)
                    });
                    if now < retry_at {
                        let Ok((guard, _)) = shared
                            .wake
                            .wait_timeout(state, retry_at.saturating_duration_since(now))
                        else {
                            return;
                        };
                        state = guard;
                        continue;
                    }
                    let counts = shared.counts();
                    break Action::Write(active, counts);
                }
            }
        };
        match action {
            Action::Retire => {
                let _ = server_json::remove(&shared.path);
                let Ok(mut state) = shared.state.lock() else {
                    return;
                };
                if state.active.is_none() {
                    state.published = None;
                }
            }
            Action::Write(active, (done, total)) => {
                let progress = done.zip(total);
                let contents =
                    local::PreparingJson::new(std::process::id(), active.phase, progress);
                let result = server_json::write_ephemeral(&shared.path, &contents);
                let now = Instant::now();
                let Ok(mut state) = shared.state.lock() else {
                    return;
                };
                let still_current = !state.stopped
                    && state
                        .active
                        .as_ref()
                        .is_some_and(|a| a.generation == active.generation);
                if still_current {
                    state.last_attempt = Some((active.generation, now));
                }
                match result {
                    Ok(()) => {
                        if still_current {
                            state.published = Some(Published {
                                done,
                                total,
                                at: now,
                                generation: active.generation,
                            });
                        } else {
                            // The phase ended or advanced while this write was
                            // in flight: remove the obsolete file immediately.
                            let _ = server_json::remove(&shared.path);
                            if state.active.is_none() {
                                state.published = None;
                            }
                        }
                    }
                    Err(error) => {
                        if state
                            .published
                            .as_ref()
                            .is_some_and(|p| p.generation != active.generation)
                        {
                            let _ = server_json::remove(&shared.path);
                            state.published = None;
                        }
                        if state.warned_generation != Some(active.generation) {
                            state.warned_generation = Some(active.generation);
                            warn!(%error, "could not say what the server is preparing");
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Scratch;

    fn read_file(path: &Path) -> Option<local::PreparingJson> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn wait_for(
        path: &Path,
        check: impl Fn(&local::PreparingJson) -> bool,
    ) -> local::PreparingJson {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(said) = read_file(path)
                && check(&said)
            {
                return said;
            }
            assert!(
                Instant::now() < deadline,
                "preparing.json never reached the expected state"
            );
            // sleep: polling the background publisher's atomic file write; bounded by deadline.
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn skips_phases_shorter_than_min_wait() {
        let scratch = Scratch::new();
        let path = scratch.path().join(local::PREPARING_JSON);
        let steps = Steps::with_timing(&path, Duration::from_secs(60), Duration::from_millis(5));
        assert!(!path.exists(), "nothing is said before a step");

        steps.begin(PreparingPhase::Backup);
        steps.end_phase();
        steps.begin(PreparingPhase::Catalog);
        steps.set_progress(10, 100);
        steps.end_phase();
        assert!(
            !path.exists(),
            "short steps must not write preparing.json while Steps is alive"
        );
        drop(steps);
        assert!(!path.exists(), "short steps must not write preparing.json");
    }

    #[test]
    fn retires_completed_phase_before_drop() {
        let scratch = Scratch::new();
        let path = scratch.path().join(local::PREPARING_JSON);
        let steps = Steps::with_timing(&path, Duration::from_millis(10), Duration::from_millis(5));

        steps.begin(PreparingPhase::Catalog);
        steps.set_progress(50, 100);
        let said = wait_for(&path, |s| {
            s.phase == Some(PreparingPhase::Catalog) && s.done == Some(50) && s.total == Some(100)
        });
        assert_eq!(said.done, Some(50));
        assert_eq!(said.total, Some(100));

        steps.end_phase();
        let deadline = Instant::now() + Duration::from_secs(10);
        while path.exists() {
            assert!(
                Instant::now() < deadline,
                "completed phase should retire preparing.json before Steps drops"
            );
            // sleep: polling publisher retirement after min_wait; bounded by deadline.
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(steps);
    }

    #[test]
    fn publishes_phases_and_counts_and_cleans_up_on_drop() {
        let scratch = Scratch::new();
        let path = scratch.path().join(local::PREPARING_JSON);
        let steps = Steps::with_timing(&path, Duration::ZERO, Duration::from_millis(5));

        steps.begin(PreparingPhase::Catalog);
        steps.set_progress(400, 1_200);
        let said = wait_for(&path, |s| {
            s.phase == Some(PreparingPhase::Catalog)
                && s.done == Some(400)
                && s.total == Some(1_200)
        });
        assert_eq!(said.step, local::Preparing::Migration);
        assert_eq!(said.pid, std::process::id());

        steps.set_progress(900, 1_200);
        let updated = wait_for(&path, |s| s.done == Some(900));
        assert_eq!(updated.total, Some(1_200));

        steps.begin(PreparingPhase::History);
        let hist = wait_for(&path, |s| {
            s.phase == Some(PreparingPhase::History) && s.done.is_none() && s.total.is_none()
        });
        assert_eq!(hist.step, local::Preparing::History);

        drop(steps);
        assert!(!path.exists());
    }

    #[cfg(feature = "invent")]
    #[tokio::test(flavor = "multi_thread")]
    async fn real_slow_start_reports_catalog_history_and_gain_progress() {
        use std::sync::atomic::AtomicBool;

        use ritornel_engine::invent::{self, Plan, PlaysPlan};
        use ritornel_engine::{LibraryStore, OsEntropy, ServerStore, SystemClock, WriteRequest};

        let scratch = Scratch::new();
        let data_dir = scratch.path().join("data");
        let root = scratch.path().join("music");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&root).unwrap();

        let clock: Arc<dyn ritornel_engine::Clock> = Arc::new(SystemClock);
        let entropy: Arc<dyn ritornel_engine::Entropy> = Arc::new(OsEntropy);
        let server_db = data_dir.join("server.db");
        let library_db = data_dir.join("library.db");
        let server_store = ServerStore::open(&server_db, clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = server_store.ensure_identity("Studio Mac").unwrap();
        let create = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (library, _) = LibraryStore::create(
            &library_db,
            &identity,
            create,
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        server_store.claim_library(library.library_id()).unwrap();
        let now_ms = 1_750_000_000_000;
        let plan = Plan {
            albums: 20,
            seed: 7,
            root: root.clone(),
            now_ms,
            cover_sides: (16, 16),
        };
        let seeded = invent::seed(&library, &server_store, &plan, |_, _| {}).unwrap();
        assert!(seeded.tracks > 0);
        let plays_plan = PlaysPlan {
            plays: 550,
            years: 2,
            seed: 7,
            zone_name: "UTC".to_owned(),
            now_ms,
        };
        invent::invent_plays(&library, &plays_plan, |_, _| {}).unwrap();

        // Mark catalog, history, and ReplayGain as needing a startup rebuild
        // just as an older derived version would leave them.
        library.close().unwrap();
        server_store.close().unwrap();
        let conn = rusqlite::Connection::open(&library_db).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             DELETE FROM search_text;
             DELETE FROM artist_tile_shelf;
             DELETE FROM track;
             DELETE FROM release;
             DELETE FROM release_group;
             UPDATE library_meta SET projected_catalog_revision = 0, history_rebuild_pending = 1
               WHERE id = 1;
             UPDATE source_item_facts SET gain_read = 0;",
        )
        .unwrap();
        drop(conn);

        // First prove deterministic monotonic progress directly through the
        // library's rebuild APIs on a copy, without depending on timing.
        let direct_dir = scratch.path().join("direct");
        std::fs::create_dir_all(&direct_dir).unwrap();
        std::fs::copy(&library_db, direct_dir.join("library.db")).unwrap();
        let direct = LibraryStore::open(
            &direct_dir.join("library.db"),
            identity.server_id,
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        let catalog_ticks = Arc::new(Mutex::new(Vec::<(u64, u64)>::new()));
        let catalog_capture = Arc::clone(&catalog_ticks);
        let catalog_started = Arc::new(AtomicBool::new(false));
        let started_flag = Arc::clone(&catalog_started);
        let wait = direct
            .catch_up_catalog_unbounded_with(
                move || started_flag.store(true, Ordering::SeqCst),
                Some(Arc::new(move |done, total| {
                    catalog_capture.lock().unwrap().push((done, total));
                })),
            )
            .unwrap();
        assert!(wait.projected);
        assert!(catalog_started.load(Ordering::SeqCst));
        {
            let catalog_ticks = catalog_ticks.lock().unwrap();
            assert!(
                !catalog_ticks.is_empty(),
                "catalog rebuild should report measured track counts"
            );
            for pair in catalog_ticks.windows(2) {
                assert!(pair[0].0 <= pair[1].0 && pair[0].1 == pair[1].1);
            }
            assert_eq!(
                catalog_ticks.last().map(|&(d, t)| (d, t)),
                Some((seeded.tracks as u64, seeded.tracks as u64))
            );
        }

        let mut history_ticks = Vec::new();
        let req = WriteRequest {
            method: "history.rebuild",
            command: None,
            client: None,
        };
        direct
            .history()
            .rebuild_history_with_progress(
                req,
                false,
                |done, total| history_ticks.push((done, total)),
                |_| String::new(),
            )
            .unwrap();
        assert!(
            history_ticks.len() >= 2,
            "expected multiple play batches: {history_ticks:?}"
        );
        for pair in history_ticks.windows(2) {
            assert!(pair[0].0 <= pair[1].0 && pair[0].1 == pair[1].1);
        }
        assert_eq!(
            history_ticks.last().map(|&(d, t)| d == t && t > 0),
            Some(true)
        );

        let mut gain_ticks = Vec::new();
        let gain_read = direct
            .read_replay_gain_with_progress(|| {}, |done, total| gain_ticks.push((done, total)))
            .unwrap();
        assert_eq!(gain_read, seeded.tracks as u64);
        assert_eq!(
            gain_ticks.last().copied(),
            Some((seeded.tracks as u64, seeded.tracks as u64))
        );
        direct.close().unwrap();

        // Now run a real server start on the original scratch directory and
        // confirm every observed `preparing.json` snapshot is valid and that
        // the file is removed once `server.json` is published.
        let held = crate::HeldDir::take(data_dir.clone()).unwrap();
        let watch_dir = data_dir.clone();
        let done_flag = Arc::new(AtomicBool::new(false));
        let watch_done = Arc::clone(&done_flag);
        let watcher = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while !watch_done.load(Ordering::Acquire) {
                if let Some(status) = ritornel_client::local::preparing(&watch_dir)
                    && seen.last() != Some(&status)
                {
                    seen.push(status);
                }
                // sleep: polls preparing.json until done_flag stops the watcher.
                std::thread::sleep(Duration::from_millis(2));
            }
            seen
        });
        let bounds = crate::Bounds {
            preparing_delay: Duration::ZERO,
            ..crate::Bounds::default()
        };
        let run = crate::Run {
            playback: crate::PlaybackRun {
                output: Some(crate::Output::Null { speed: 1 }),
                ..crate::PlaybackRun::default()
            },
            ..crate::Run::default()
        };
        let server =
            crate::Server::start_run(held, crate::Listen::on_port(0), clock, entropy, bounds, run)
                .await
                .unwrap();
        done_flag.store(true, Ordering::Release);
        let seen = watcher.join().unwrap();
        assert!(
            !data_dir.join(local::PREPARING_JSON).exists(),
            "preparing.json must be removed once server.json is published"
        );
        assert!(data_dir.join(local::SERVER_JSON).exists());
        assert!(
            !seen.is_empty(),
            "real slow start with zero delay must publish preparing.json snapshots"
        );
        let phase_rank = |phase: &PreparingPhase| match phase {
            PreparingPhase::Backup => 0,
            PreparingPhase::Migration => 1,
            PreparingPhase::Catalog => 2,
            PreparingPhase::History => 3,
            PreparingPhase::Gain => 4,
            PreparingPhase::Unrecognized(_) => 5,
        };
        let mut last_rank = 0;
        for status in &seen {
            let rank = phase_rank(&status.phase);
            assert!(
                rank >= last_rank,
                "phases must advance monotonically: {seen:?}"
            );
            last_rank = rank;
            if let Some((done, total)) = status.progress() {
                assert!(done <= total && total > 0, "{status:?}");
            }
        }
        server.stop().await.unwrap();
    }

    #[test]
    fn failed_write_retry_delay_is_scoped_to_one_generation() {
        let scratch = Scratch::new();
        let missing_dir = scratch.path().join("missing");
        let path = missing_dir.join(local::PREPARING_JSON);
        // Large progress_interval would suppress the next phase if last_attempt
        // leaked across generations.
        let steps = Steps::with_timing(&path, Duration::from_millis(5), Duration::from_secs(60));
        steps.begin(PreparingPhase::Catalog);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let warned = steps
                .shared
                .state
                .lock()
                .unwrap()
                .warned_generation
                .is_some();
            if warned {
                break;
            }
            assert!(Instant::now() < deadline, "first write attempt never ran");
            // sleep: waiting for publisher thread's failed write attempt; bounded by deadline.
            std::thread::sleep(Duration::from_millis(5));
        }

        // Create the directory and start a new phase: it must publish promptly
        // without waiting 60s on the previous generation's failed attempt.
        std::fs::create_dir_all(&missing_dir).unwrap();
        steps.begin(PreparingPhase::History);
        let said = wait_for(&path, |s| s.phase == Some(PreparingPhase::History));
        assert_eq!(said.phase, Some(PreparingPhase::History));
        drop(steps);
    }
}
