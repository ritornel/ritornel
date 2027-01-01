//! Background `ResolverTask` worker thread, control state, waiters, and
//! explicit resolution scheduling.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, mpsc};
use std::time::Duration;

use ritornel_domain::Policy;

use super::evidence::{EvidenceCache, build_evidence_cache, evidence_key};
use super::plan::Plan;
use super::resident::{Check, ResidentCatalog};
use super::titles::{MOST, unresolved_titles};
use super::{CATALOG_PROJECT_METHOD, ProjectionWait, Resolved, unsigned, versions, watermarks};
use crate::artist_ids::ArtistReader;
use crate::{Error, WriteRequest, Written};

/// Default timeout interactive writers wait for `ResolverTask` to project.
pub(super) const INTERACTIVE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// So many readers of the resident catalog may make the pass after titles begin again. Later
/// ones wait for it, or a client that keeps asking would keep it from ending.
const READS: usize = 10;

/// Maximum retries to pair a SQLite snapshot with a consistent resident catalog.
const CONSISTENCY_ATTEMPTS: usize = 4;

/// Snapshot phase result for [`ResolverHandle::with_consistent_resident`].
pub(super) enum SnapState<S, T> {
    /// Snapshot alone answered the query; no resident lock needed.
    Done(T),
    /// Snapshot must be paired with a resident catalog matching these revisions.
    NeedResident {
        rev: i64,
        cat_rev: i64,
        proj_rev: i64,
        snap: S,
    },
}

fn revs_catalog_consistent(store: &ritornel_store::LibraryStore, rev_a: i64, rev_b: i64) -> bool {
    rev_a == rev_b
        || (rev_a > rev_b && store.write_revs_since(rev_b) == (false, false, false))
        || (rev_b > rev_a && store.write_revs_since(rev_a) == (false, false, false))
}

pub(super) enum ExplicitMode {
    Resolve,
    RebuildDisplay,
}

struct ExplicitJob {
    request: WriteRequest,
    cancel: Option<crate::JobCancel>,
    mode: ExplicitMode,
    reply: mpsc::SyncSender<Result<Option<(Written, Resolved)>, Error>>,
}

#[cfg(feature = "test-helpers")]
#[derive(Default)]
struct TestHooks {
    fail_next_projections: usize,
    before_projection: Option<fn()>,
    pause_gate: Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>,
    post_sync_gate: Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>,
    rehydrate_count: usize,
}

/// Lock-free progress callback invoked with `(done, total)` track counts
/// while a catalog projection runs. Must never perform blocking I/O.
pub(super) type ProgressSink = Arc<dyn Fn(u64, u64) + Send + Sync>;

#[derive(Default)]
struct Control {
    shutdown: bool,
    worker_alive: bool,
    requested_catalog_rev: i64,
    force_pass: bool,
    explicit: VecDeque<ExplicitJob>,
    projected_catalog_rev: i64,
    cycle: u64,
    last_succeeded_cycle: u64,
    last_failed_cycle: u64,
    paused_for_failure: bool,
    /// The titles shown since the last projection, the catalog revision that the last of
    /// them left to be projected, and whether their pass is due.
    titles: usize,
    titled: i64,
    is_due: bool,
    /// How many wait to read the resident catalog, and how many have read it while titles
    /// were still to be resolved.
    readers: usize,
    reads: usize,
    last_resolved: Resolved,
    progress: Option<ProgressSink>,
    #[cfg(feature = "test-helpers")]
    test_hooks: TestHooks,
}

impl Control {
    /// The latest catalog revision that anything was asked for.
    fn latest(&self) -> i64 {
        self.requested_catalog_rev.max(self.titled)
    }

    /// Whether a pass is to end that began with all up to this revision: it could not be
    /// committed any more, or it only `follows` titles and somebody waits for another.
    fn has_passed(&self, revision: i64, follows: bool) -> bool {
        self.latest() > revision || (follows && (!self.explicit.is_empty() || self.is_to_read()))
    }

    /// Whether the pass after titles waits until somebody has read the resident catalog.
    fn is_to_read(&self) -> bool {
        self.readers > 0 && self.reads < READS
    }
}

struct ClearProgress<'a>(&'a ResolverShared);

impl Drop for ClearProgress<'_> {
    fn drop(&mut self) {
        if let Ok(mut ctrl) = self.0.ctrl() {
            ctrl.progress = None;
        }
    }
}

struct WorkerAliveGuard(Arc<ResolverShared>);

impl Drop for WorkerAliveGuard {
    fn drop(&mut self) {
        if let Ok(mut ctrl) = self.0.ctrl() {
            ctrl.worker_alive = false;
            ctrl.explicit.clear();
        }
        self.0.wake_waiters.notify_all();
    }
}

struct ResolverShared {
    store: Arc<ritornel_store::LibraryStore>,
    /// Whether what takes long is to end, as the server is stopping.
    stopping: AtomicBool,
    resident: Mutex<Option<ResidentCatalog>>,
    control: Mutex<Control>,
    wake_worker: Condvar,
    wake_waiters: Condvar,
    evidence_cache: RwLock<Option<Arc<EvidenceCache>>>,
    artists: ArtistReader,
}

impl ResolverShared {
    fn check(&self) -> Result<(), Error> {
        match self.stopping.load(Ordering::Relaxed) {
            true => Err(Error::WriterStopped),
            false => Ok(()),
        }
    }

    fn ctrl(&self) -> Result<MutexGuard<'_, Control>, Error> {
        self.control.lock().map_err(|_| Error::WriterPanicked)
    }

    fn resident(&self) -> Result<MutexGuard<'_, Option<ResidentCatalog>>, Error> {
        match self.resident.lock() {
            Ok(guard) => Ok(guard),
            Err(mut poisoned) => {
                tracing::error!("resident catalog poisoned; rehydrating from SQLite");
                **poisoned.get_mut() = None;
                self.resident.clear_poison();
                drop(poisoned);
                self.resident.lock().map_err(|_| Error::WriterPanicked)
            }
        }
    }

    /// As [`resident`](Self::resident), for somebody who waits for an answer: the pass after
    /// titles gives way to them.
    fn resident_to_read(&self) -> Result<MutexGuard<'_, Option<ResidentCatalog>>, Error> {
        self.ctrl()?.readers += 1;
        let resident = self.resident();
        let mut ctrl = self.ctrl()?;
        ctrl.readers -= 1;
        ctrl.reads += usize::from(ctrl.titled > ctrl.projected_catalog_rev);
        self.wake_worker.notify_one();
        resident
    }
}

/// Handle owning the resident `"catalog-resolver"` worker thread and in-RAM evidence cache.
pub(crate) struct ResolverHandle {
    shared: Arc<ResolverShared>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for ResolverHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolverHandle").finish_non_exhaustive()
    }
}

impl ResolverHandle {
    pub(crate) fn start(store: Arc<ritornel_store::LibraryStore>, artists: ArtistReader) -> Self {
        let wm = store.read(watermarks).unwrap_or_default();
        let titled = store.read(unresolved_titles).ok().flatten();
        let shared = Arc::new(ResolverShared {
            store,
            stopping: AtomicBool::new(false),
            resident: Mutex::new(None),
            control: Mutex::new(Control {
                worker_alive: true,
                // Opening writes nothing: a backlog that a migration or a
                // crash left waits until a caller asks for a projection, as
                // the server's catch-up at startup does.
                requested_catalog_rev: wm.projected_catalog_rev,
                projected_catalog_rev: wm.projected_catalog_rev,
                titled: titled.unwrap_or_default(),
                ..Control::default()
            }),
            wake_worker: Condvar::new(),
            wake_waiters: Condvar::new(),
            evidence_cache: RwLock::new(None),
            artists,
        });
        let worker_shared = Arc::clone(&shared);
        let handle = match std::thread::Builder::new()
            .name("catalog-resolver".to_owned())
            .spawn(move || {
                if let Err(err) = resolver_worker_loop(worker_shared) {
                    tracing::error!(%err, "catalog resolver worker stopped");
                }
            }) {
            Ok(handle) => Some(handle),
            Err(err) => {
                tracing::error!(%err, "failed to start catalog-resolver worker thread");
                if let Ok(mut ctrl) = shared.ctrl() {
                    ctrl.worker_alive = false;
                }
                None
            }
        };
        Self {
            shared,
            worker: Mutex::new(handle),
        }
    }

    pub(crate) fn shutdown(&self) {
        if let Ok(mut ctrl) = self.shared.ctrl() {
            ctrl.shutdown = true;
        }
        self.shared.wake_worker.notify_all();
        self.shared.wake_waiters.notify_all();
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }

    /// Has the catalog read whole from SQLite when it is next needed, for a
    /// change that no write of this process made.
    pub(crate) fn unload(&self) {
        if let Ok(mut resident) = self.shared.resident() {
            *resident = None;
        }
    }

    /// Fails once [`Catalog::stop_resolving`](crate::Catalog::stop_resolving) was called.
    pub(crate) fn check(&self) -> Result<(), Error> {
        self.shared.check()
    }

    pub(super) fn stop_resolving(&self) {
        self.shared.stopping.store(true, Ordering::Relaxed);
    }

    pub(super) fn store(&self) -> &Arc<ritornel_store::LibraryStore> {
        &self.shared.store
    }

    /// Runs `work` against the synced resident catalog without reloading from SQLite. A
    /// stop does not end it, as somebody waits for the answer.
    pub(crate) fn with_resident<T>(
        &self,
        work: impl FnOnce(&ResidentCatalog) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut guard = self.shared.resident_to_read()?;
        work(sync_resident(&self.shared, &mut guard, &|| Ok(()))?)
    }

    /// As [`with_resident`](Self::with_resident), for what the next start does as well: a
    /// stop ends it with [`Error::WriterStopped`].
    pub(crate) fn with_resident_unless_stopped<T>(
        &self,
        work: impl FnOnce(&ResidentCatalog) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut guard = self.shared.resident()?;
        work(sync_resident(&self.shared, &mut guard, &|| self.check())?)
    }

    /// Pairs a SQLite snapshot with a synced resident catalog, retrying up to
    /// [`CONSISTENCY_ATTEMPTS`] times when concurrent catalog or curation writes
    /// land in between. Never falls through mismatched; returns
    /// [`Error::PlanStale`] if consistency is not reached.
    pub(super) fn with_consistent_resident<S, T>(
        &self,
        mut read_snap: impl FnMut() -> Result<SnapState<S, T>, Error>,
        mut compute: impl FnMut(S, &ResidentCatalog) -> Result<T, Error>,
    ) -> Result<T, Error> {
        for _ in 0..CONSISTENCY_ATTEMPTS {
            let (rev, cat_rev, proj_rev, snap) = match read_snap()? {
                SnapState::Done(done) => return Ok(done),
                SnapState::NeedResident {
                    rev,
                    cat_rev,
                    proj_rev,
                    snap,
                } => (rev, cat_rev, proj_rev, snap),
            };
            let mut guard = self.shared.resident_to_read()?;
            let state = sync_resident(&self.shared, &mut guard, &|| Ok(()))?;
            if state.shown.catalog_revision == cat_rev
                && state.shown.projected_catalog_revision == proj_rev
                && revs_catalog_consistent(&self.shared.store, rev, state.hydrated_rev)
            {
                return compute(snap, state);
            }
        }
        Err(Error::PlanStale)
    }

    /// Counts one more title that is to be shown. Says whether it may be, before a pass.
    pub(super) fn count_title(&self) -> Result<bool, Error> {
        let mut ctrl = self.shared.ctrl()?;
        ctrl.titles += 1;
        Ok(ctrl.titles <= MOST)
    }

    /// Has the library resolved after titles that this catalog revision showed.
    pub(crate) fn follow_titles(&self, catalog_rev: i64) -> Result<(), Error> {
        let mut ctrl = self.shared.ctrl()?;
        ctrl.titled = ctrl.titled.max(catalog_rev);
        ctrl.is_due = true;
        self.shared.wake_worker.notify_one();
        Ok(())
    }

    pub(crate) fn request_and_wait(
        &self,
        target_catalog_rev: i64,
        force_pass: bool,
        timeout: Option<Duration>,
        progress: Option<ProgressSink>,
    ) -> Result<ProjectionWait, Error> {
        let _clear_progress = progress.is_some().then(|| ClearProgress(&self.shared));
        let mut ctrl = self.shared.ctrl()?;
        if let Some(sink) = progress {
            ctrl.progress = Some(sink);
        }
        // Who asks for no more than titles waits for the pass that they have.
        if (ctrl.projected_catalog_rev + 1..=ctrl.titled).contains(&target_catalog_rev) {
            ctrl.is_due = true;
        } else {
            ctrl.requested_catalog_rev = ctrl.requested_catalog_rev.max(target_catalog_rev);
        }
        ctrl.force_pass |= force_pass;
        let start_cycle = ctrl.cycle;
        let projected = |c: &Control| {
            c.projected_catalog_rev >= target_catalog_rev
                && (!force_pass || c.last_succeeded_cycle > start_cycle)
        };
        let waiting = |c: &mut Control| {
            !projected(c) && !c.shutdown && c.worker_alive && c.last_failed_cycle <= start_cycle
        };
        if waiting(&mut ctrl) {
            ctrl.paused_for_failure = false;
            self.shared.wake_worker.notify_one();
            let wake = &self.shared.wake_waiters;
            ctrl = match timeout {
                Some(limit) => {
                    wake.wait_timeout_while(ctrl, limit, waiting)
                        .map_err(|_| Error::WriterPanicked)?
                        .0
                }
                None => wake
                    .wait_while(ctrl, waiting)
                    .map_err(|_| Error::WriterPanicked)?,
            };
        }
        let projected = projected(&ctrl);
        Ok(ProjectionWait {
            projected,
            projected_catalog_revision: ctrl.projected_catalog_rev,
            resolved: if projected {
                ctrl.last_resolved
            } else {
                Resolved::default()
            },
        })
    }

    pub(super) fn run_explicit(
        &self,
        request: WriteRequest,
        cancel: Option<crate::JobCancel>,
        mode: ExplicitMode,
    ) -> Result<Option<(Written, Resolved)>, Error> {
        let (reply, rx) = mpsc::sync_channel(1);
        let mut ctrl = self.shared.ctrl()?;
        if ctrl.shutdown || !ctrl.worker_alive {
            return Err(Error::WriterStopped);
        }
        ctrl.explicit.push_back(ExplicitJob {
            request,
            cancel,
            mode,
            reply,
        });
        self.shared.wake_worker.notify_one();
        // If control is poisoned, queued jobs still own their reply senders.
        // The worker wakes these waiters on exit even if it cannot drain the queue.
        loop {
            match rx.try_recv() {
                Ok(result) => return result,
                Err(mpsc::TryRecvError::Disconnected) => return Err(Error::WriterStopped),
                Err(mpsc::TryRecvError::Empty) => {
                    ctrl = self
                        .shared
                        .wake_waiters
                        .wait(ctrl)
                        .map_err(|_| Error::WriterPanicked)?;
                }
            }
        }
    }

    pub(crate) fn evidence(&self) -> Result<(u64, Arc<EvidenceCache>), Error> {
        let (rev, key) = self.shared.store.read(evidence_key)?;
        let prev = self
            .shared
            .evidence_cache
            .read()
            .ok()
            .and_then(|guard| guard.as_ref().map(Arc::clone));
        if let Some(cache) = prev.as_ref()
            && cache.key == key
        {
            return Ok((unsigned(rev), Arc::clone(cache)));
        }
        let (built_rev, built) = build_evidence_cache(self, prev.as_deref())?;
        let built = Arc::new(built);
        if let Ok(mut guard) = self.shared.evidence_cache.write() {
            *guard = Some(Arc::clone(&built));
        }
        Ok((unsigned(built_rev), built))
    }

    /// Pairs an [`EvidenceCache`] snapshot with a SQLite read verified against
    /// the same [`evidence_key`], retrying up to [`CONSISTENCY_ATTEMPTS`] times
    /// and returning [`Error::PlanStale`] if concurrent writes prevent a match.
    pub(crate) fn evidence_with<T>(
        &self,
        mut query: impl FnMut(&rusqlite::Connection) -> Result<T, Error>,
    ) -> Result<(u64, Arc<EvidenceCache>, T), Error> {
        for _ in 0..CONSISTENCY_ATTEMPTS {
            let (_, cache) = self.evidence()?;
            let matched = self.shared.store.read_snapshot(|conn| {
                let (rev, key) = evidence_key(conn)?;
                if key != cache.key {
                    return Ok(None);
                }
                Ok(Some((unsigned(rev), query(conn)?)))
            })?;
            if let Some((rev, value)) = matched {
                return Ok((rev, cache, value));
            }
        }
        Err(Error::PlanStale)
    }
}

#[cfg(feature = "test-helpers")]
impl crate::Catalog {
    pub fn stop_resolver(&self) {
        self.resolver.shutdown();
    }

    /// Holds the cache allocation so tests can compare its identity across writes.
    pub fn evidence_snapshot(&self) -> Result<(u64, Arc<impl Send + Sync>), Error> {
        self.resolver.evidence()
    }

    pub fn clear_evidence_cache(&self) {
        if let Ok(mut guard) = self.resolver.shared.evidence_cache.write() {
            *guard = None;
        }
    }

    pub fn fail_next_catalog_projections(&self, count: usize) {
        if let Ok(mut ctrl) = self.resolver.shared.ctrl() {
            ctrl.test_hooks.fail_next_projections = count;
        }
    }

    pub fn on_next_catalog_projection(&self, hook: fn()) {
        if let Ok(mut ctrl) = self.resolver.shared.ctrl() {
            ctrl.test_hooks.before_projection = Some(hook);
        }
    }

    pub fn install_catalog_pause_gate(&self) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        if let Ok(mut ctrl) = self.resolver.shared.ctrl() {
            ctrl.test_hooks.pause_gate = Some((entered_tx, release_rx));
        }
        (entered_rx, release_tx)
    }

    pub fn install_post_sync_gate(&self) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        if let Ok(mut ctrl) = self.resolver.shared.ctrl() {
            ctrl.test_hooks.post_sync_gate = Some((entered_tx, release_rx));
        }
        (entered_rx, release_tx)
    }

    /// How many wait to read the resident catalog, and how many have while titles wait.
    pub fn resident_readers(&self) -> (usize, usize) {
        (self.resolver.shared.ctrl()).map_or((0, 0), |c| (c.readers, c.reads))
    }

    pub fn resident_rehydrate_count(&self) -> usize {
        self.resolver
            .shared
            .ctrl()
            .map_or(0, |c| c.test_hooks.rehydrate_count)
    }
}

impl Drop for ResolverHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn sync_resident<'a>(
    shared: &ResolverShared,
    guard: &'a mut Option<ResidentCatalog>,
    check: Check<'_>,
) -> Result<&'a mut ResidentCatalog, Error> {
    match guard {
        None => {
            let read = ResidentCatalog::hydrate(&shared.store, shared.artists, check)?;
            Ok(guard.insert(read))
        }
        Some(state) => {
            let (_, _, rehydrated) = state.sync_durable(&shared.store, check)?;
            #[cfg(feature = "test-helpers")]
            if rehydrated {
                shared.ctrl()?.test_hooks.rehydrate_count += 1;
            }
            #[cfg(not(feature = "test-helpers"))]
            let _ = rehydrated;
            Ok(state)
        }
    }
}

#[derive(Clone)]
struct CycleJob {
    request: WriteRequest,
    cancel: Option<crate::JobCancel>,
    wipe_display: bool,
    explicit: bool,
    /// The catalog revision that showed titles, where that is all that this is for.
    follows: Option<i64>,
}

fn resolver_worker_loop(shared: Arc<ResolverShared>) -> Result<(), Error> {
    let _alive = WorkerAliveGuard(Arc::clone(&shared));
    let policy = Policy::current();
    loop {
        let (explicit, follows, cycle_requested) = {
            let mut ctrl = shared.ctrl()?;
            loop {
                if ctrl.shutdown {
                    return Ok(());
                }
                if let Some(job) = ctrl.explicit.pop_front() {
                    ctrl.force_pass = false;
                    ctrl.paused_for_failure = false;
                    break (Some(job), None, ctrl.requested_catalog_rev);
                }
                if ctrl.force_pass
                    || (ctrl.requested_catalog_rev > ctrl.projected_catalog_rev
                        && !ctrl.paused_for_failure)
                {
                    ctrl.force_pass = false;
                    break (None, None, ctrl.requested_catalog_rev);
                }
                if ctrl.is_due && !ctrl.is_to_read() {
                    ctrl.is_due = false;
                    break (None, Some(ctrl.titled), ctrl.requested_catalog_rev);
                }
                ctrl = shared
                    .wake_worker
                    .wait(ctrl)
                    .map_err(|_| Error::WriterPanicked)?;
            }
        };

        #[cfg(feature = "test-helpers")]
        {
            let gate = shared.ctrl()?.test_hooks.pause_gate.take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.recv();
                if shared.ctrl()?.shutdown {
                    if let Some(job) = explicit {
                        let _ = job.reply.send(Err(Error::WriterStopped));
                    }
                    return Ok(());
                }
            }
            let fail = {
                let mut ctrl = shared.ctrl()?;
                if ctrl.test_hooks.fail_next_projections > 0 {
                    ctrl.test_hooks.fail_next_projections -= 1;
                    true
                } else {
                    false
                }
            };
            if fail {
                if let Some(job) = explicit {
                    let _ = job.reply.send(Err(Error::FailPoint));
                }
                let mut ctrl = shared.ctrl()?;
                ctrl.cycle += 1;
                ctrl.last_failed_cycle = ctrl.cycle;
                ctrl.paused_for_failure = true;
                shared.wake_waiters.notify_all();
                continue;
            }
        }

        let (reply, job) = match explicit {
            Some(job) => (
                Some(job.reply),
                CycleJob {
                    request: job.request,
                    cancel: job.cancel,
                    wipe_display: matches!(job.mode, ExplicitMode::RebuildDisplay),
                    explicit: true,
                    follows: None,
                },
            ),
            None => (
                None,
                CycleJob {
                    request: WriteRequest {
                        method: CATALOG_PROJECT_METHOD,
                        command: None,
                        client: None,
                    },
                    cancel: None,
                    wipe_display: false,
                    explicit: false,
                    follows,
                },
            ),
        };
        let mut tries = 0usize;
        // What is in memory is let go between two passes, for whoever waits to read it.
        let (result, new_proj_rev) = loop {
            let (asked, reads) = {
                let ctrl = shared.ctrl()?;
                (ctrl.latest(), ctrl.reads)
            };
            let passed = {
                let mut resident = match shared.resident() {
                    Ok(guard) => guard,
                    Err(err) => {
                        if let Some(tx) = reply {
                            let _ = tx.send(Err(err));
                        }
                        return Err(Error::WriterPanicked);
                    }
                };
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    #[cfg(feature = "test-helpers")]
                    let hook = shared.ctrl()?.test_hooks.before_projection.take();
                    #[cfg(feature = "test-helpers")]
                    if let Some(hook) = hook {
                        hook();
                    }
                    run_projection_cycle(&shared, &mut resident, &policy, job.clone())
                }));
                match outcome {
                    Ok(res) => {
                        let proj = resident.as_ref().map(|r| r.projected_catalog_rev);
                        (res, proj)
                    }
                    Err(_) => {
                        *resident = None;
                        tracing::error!(
                            "catalog resolver worker panicked during projection; \
                             reset resident state"
                        );
                        (Err(Error::WriterPanicked), None)
                    }
                }
            };
            if !matches!(passed.0, Err(Error::PlanStale)) {
                break passed;
            }
            // To begin again as the catalog moved on is no failure, however often.
            let mut ctrl = shared.ctrl()?;
            if follows.is_some() && (ctrl.has_passed(asked, true) || ctrl.reads > reads) {
                ctrl.is_due = true;
                break (Ok(None), passed.1);
            }
            tries += usize::from(!ctrl.has_passed(asked, false));
            if tries > 5 {
                break passed;
            }
        };
        {
            let mut ctrl = shared.ctrl()?;
            ctrl.cycle += 1;
            match &result {
                Ok(outcome) => {
                    if let Some(proj) = new_proj_rev {
                        ctrl.projected_catalog_rev = proj;
                        if outcome.is_some() {
                            ctrl.titles = 0;
                            ctrl.reads = 0;
                        }
                        if outcome.is_none()
                            && ctrl.requested_catalog_rev == cycle_requested
                            && ctrl.requested_catalog_rev > proj
                        {
                            ctrl.requested_catalog_rev = proj;
                        }
                    }
                    ctrl.last_succeeded_cycle = ctrl.cycle;
                    ctrl.paused_for_failure = false;
                    ctrl.last_resolved = outcome.as_ref().map_or(Resolved::default(), |(_, r)| *r);
                }
                Err(err) => {
                    if reply.is_none() && !matches!(err, Error::WriterStopped) {
                        tracing::error!(%err, "background catalog projection failed");
                    }
                    ctrl.last_failed_cycle = ctrl.cycle;
                    ctrl.paused_for_failure = true;
                }
            }
            if let Some(tx) = reply {
                let _ = tx.send(result);
            }
            shared.wake_waiters.notify_all();
        }
    }
}

fn run_projection_cycle(
    shared: &ResolverShared,
    resident: &mut Option<ResidentCatalog>,
    policy: &Policy,
    job: CycleJob,
) -> Result<Option<(Written, Resolved)>, Error> {
    // A job has its own word for a stop, and may be cancelled too. What else was asked for
    // is finished.
    let (cancel, is_asked_for) = (job.cancel.clone(), job.explicit);
    let check = || match &cancel {
        Some(cancel) => cancel.check(),
        None if is_asked_for => Ok(()),
        None => shared.check(),
    };
    check()?;
    let asked = shared.ctrl()?.latest();
    let state = sync_resident(shared, resident, &check)?;
    let (target_cat_rev, db_proj_rev) = (
        state.shown.catalog_revision,
        state.shown.projected_catalog_revision,
    );
    let synced_rev = state.hydrated_rev;
    // A scan resolves what it found itself, once it has it all.
    let is_scanned = |due| target_cat_rev > due && shared.store.write_revs_since(due).1;
    if job.follows.is_some_and(is_scanned) {
        return Ok(None);
    }
    #[cfg(feature = "test-helpers")]
    {
        let gate = shared.ctrl()?.test_hooks.post_sync_gate.take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.recv();
        }
    }
    let meta_stale = state.shown.derived_schema_version != ritornel_store::DERIVED_SCHEMA_VERSION
        || state.shown.normalizer_version != super::NORMALIZER_VERSION;
    let versions_stale = meta_stale
        || state
            .shown
            .versions
            .as_ref()
            .is_some_and(|v| *v != versions(policy.version));
    let wipe_display = job.wipe_display
        || state.shown.derived_schema_version != ritornel_store::DERIVED_SCHEMA_VERSION;
    let behind = db_proj_rev < target_cat_rev;
    let has_unbound = state
        .library
        .items
        .iter()
        .any(|it| !it.retired && it.audio.is_some() && it.current.is_none());
    if !wipe_display
        && !behind
        && !versions_stale
        && !has_unbound
        && state.pending_facts.is_empty()
        && !job.explicit
    {
        return Ok(None);
    }

    // Where the catalog changed since, this projection could not be committed.
    let latest = asked.max(target_cat_rev);
    let check = || match shared.ctrl()?.has_passed(latest, job.follows.is_some()) {
        true => Err(Error::PlanStale),
        false => check(),
    };
    let resolution = ritornel_domain::resolve_unless(&state.library, policy, &check)?;
    // Nothing but titles is new in what was synced, whichever of them this was begun for.
    if shared.store.read(unresolved_titles)? == Some(target_cat_rev) {
        state.shown.check_titles(&resolution);
    }
    let plan = Plan::build(
        resolution,
        &state.library,
        &state.shown,
        policy.version,
        state.pending_facts.clone(),
        wipe_display,
    );
    if plan.is_empty() && !behind && !wipe_display {
        return Ok(None);
    }
    let new_entities = plan.new_entities();
    let progress = shared.ctrl().ok().and_then(|c| c.progress.clone());
    let commit = shared.store.commit_catalog_projection(
        job.request,
        target_cat_rev,
        new_entities,
        job.cancel.clone(),
        move |projection, allocated| plan.project(projection, allocated, progress.as_deref()),
    )?;
    if let (Some(patch), Some(delta)) = (commit.output, commit.delta) {
        let done = patch.resolved;
        state.apply_committed(
            &shared.store,
            synced_rev,
            commit.written.revision,
            commit.projected_catalog_revision,
            patch,
            delta,
        );
        return Ok(Some((commit.written, done)));
    }
    *resident = None;
    let done: Resolved = serde_json::from_str(&commit.written.result_json)?;
    Ok(Some((commit.written, done)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver() -> ResolverHandle {
        let clock = Arc::new(ritornel_store::SystemClock);
        let entropy = Arc::new(ritornel_store::OsEntropy);
        let server = crate::ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (hub, _) = server.ensure_identity("desk").unwrap();
        let create = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (store, _) = ritornel_store::LibraryStore::create_in_memory(
            &hub,
            create,
            |_| String::new(),
            clock,
            entropy,
        )
        .unwrap();
        let artists = ArtistReader {
            is_mbid: |_| true,
            is_placeholder: |_| false,
            read: |_| Vec::new(),
            read_discogs: |_| None,
        };
        ResolverHandle::start(Arc::new(store), artists)
    }

    fn poison_resident(resolver: &ResolverHandle) {
        let shared = &resolver.shared;
        let mut guard = shared.resident().unwrap();
        let state = sync_resident(shared, &mut guard, &|| Ok(())).unwrap();
        state
            .raw_curation
            .push((1, "dirty".to_owned(), String::new()));
        let panic = catch_unwind(AssertUnwindSafe(move || {
            let _guard = guard;
            panic!("poison the resident");
        }));
        assert!(panic.is_err());
        assert!(shared.resident.is_poisoned());
    }

    fn seed(store: &ritornel_store::LibraryStore, scope: ritornel_store::WriteScope, folder: i64) {
        use crate::resolver_task::evidence::tests::seed_folder_with_audio;
        let request = WriteRequest {
            method: "test.seed",
            command: None,
            client: None,
        };
        let scoped = request.scoped(scope, ritornel_store::InvalidationSet::NONE);
        let written = store.write(scoped, move |write| {
            let (connection, rev) = (write.connection(), write.rev());
            if folder == 0 {
                connection.execute_batch(
                    "INSERT INTO source
                         (id, role, public_uuid, server_id, kind, name, created_at_ms, rev)
                     VALUES (10, 'root', randomblob(16), (SELECT id FROM server LIMIT 1),
                             'master', 'main', 1000, 1);
                     INSERT INTO source
                         (id, role, public_uuid, kind, name, root_id, created_at_ms, rev)
                     VALUES (1, 'items', randomblob(16), 'folder', 'main', 10, 1000, 1);",
                )?;
            }
            seed_folder_with_audio(connection, 1, &folder.to_string(), folder * 10 + 1, rev);
            Ok(String::new())
        });
        written.unwrap();
    }

    fn resolve_request() -> WriteRequest {
        WriteRequest {
            method: "test.resolve",
            command: None,
            client: None,
        }
    }

    fn no_artists() -> ArtistReader {
        ArtistReader {
            is_mbid: |_| true,
            is_placeholder: |_| false,
            read: |_| Vec::new(),
            read_discogs: |_| None,
        }
    }

    /// What a pass comes to where this is asked for while it is under way. Nothing is
    /// written meanwhile, so nothing but being asked can end it.
    #[cfg(feature = "test-helpers")]
    fn ends(follows: Option<i64>, ask: impl FnOnce(&ResolverHandle) + Send) -> bool {
        let (_dir, _db, store) = crate::resolver_task::evidence::tests::test_store();
        seed(&store, ritornel_store::WriteScope::Arbitrary, 0);
        let resolver = &ResolverHandle::start(Arc::clone(&store), no_artists());
        // The worker would take what is asked for.
        resolver.shutdown();
        let shared = &resolver.shared;
        let mut resident = shared.resident().unwrap();
        let job = CycleJob {
            request: resolve_request(),
            cancel: None,
            wipe_display: false,
            explicit: follows.is_none(),
            follows,
        };
        let (entered, held) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        shared.ctrl().unwrap().test_hooks.post_sync_gate = Some((entered, resume));
        let passed = std::thread::scope(|scope| {
            scope.spawn(move || {
                held.recv_timeout(Duration::from_secs(60)).unwrap();
                ask(resolver);
                release.send(()).unwrap();
            });
            run_projection_cycle(shared, &mut resident, &Policy::current(), job)
        });
        match passed {
            Err(Error::PlanStale) => true,
            passed => {
                assert!(passed.unwrap().is_some());
                false
            }
        }
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn pass_ends_where_a_newer_catalog_is_asked_for() {
        let newer = |resolver: &ResolverHandle| resolver.follow_titles(i64::MAX).unwrap();
        assert!(ends(None, newer));
        assert!(!ends(None, |_| {}));
    }

    /// Any other one has its turn before that.
    #[cfg(feature = "test-helpers")]
    #[test]
    fn pass_after_titles_gives_way_to_a_job() {
        let job = |resolver: &ResolverHandle| {
            let (reply, _) = mpsc::sync_channel(1);
            let job = ExplicitJob {
                request: resolve_request(),
                cancel: None,
                mode: ExplicitMode::Resolve,
                reply,
            };
            resolver.shared.ctrl().unwrap().explicit.push_back(job);
        };
        assert!(ends(Some(i64::MAX), job));
        assert!(!ends(None, job));
    }

    /// The pass runs here and not in the worker, which would catch the panic. It was begun
    /// for another title than the last, which came before it read the library.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "was shown with another title")]
    fn wrong_title_shown_ahead_fails_a_debug_build() {
        use ritornel_store::{InvalidationSet, WriteScope};
        let (_dir, _db, store) = crate::resolver_task::evidence::tests::test_store();
        seed(&store, WriteScope::Arbitrary, 0);
        let resolver = ResolverHandle::start(Arc::clone(&store), no_artists());
        let mut resident = resolver.shared.resident().unwrap();
        let pass = |resident: &mut Option<ResidentCatalog>, follows: Option<i64>| {
            let job = CycleJob {
                request: resolve_request(),
                cancel: None,
                wipe_display: false,
                explicit: follows.is_none(),
                follows,
            };
            run_projection_cycle(&resolver.shared, resident, &Policy::current(), job).unwrap()
        };
        assert!(pass(&mut resident, None).is_some());
        let titled = WriteRequest {
            method: crate::resolver_task::titles::METHOD,
            ..resolve_request()
        };
        let scoped = titled.scoped(WriteScope::CurationOnly, InvalidationSet::NONE);
        let written = store.write(scoped, |write| {
            write.advance_catalog_revision();
            Ok(String::new())
        });
        let shown = &mut resident.as_mut().unwrap().shown;
        let song = shown.recordings.keys().next().unwrap().raw();
        shown.take_titles([vec![(song, Some("Wrong".to_owned()))], Vec::new()]);
        pass(&mut resident, Some(written.unwrap().catalog_revision - 1));
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn pass_after_titles_gives_way_to_so_many_readers() {
        let reader = |reads: usize| {
            move |resolver: &ResolverHandle| {
                let mut ctrl = resolver.shared.ctrl().unwrap();
                (ctrl.readers, ctrl.reads) = (1, reads);
            }
        };
        assert!(ends(Some(i64::MAX), reader(0)));
        assert!(!ends(Some(i64::MAX), reader(READS)));
        assert!(!ends(None, reader(0)), "somebody waits for any other");
    }

    /// Whoever asks for no more than titles waits for the pass that they have, which
    /// leaves a scan's files alone. It is no pass of their own, which would not.
    #[test]
    fn asking_for_titles_is_asking_for_their_pass() {
        let resolver = resolver();
        let shared = &resolver.shared;
        let resident = shared.resident().unwrap();
        resolver.follow_titles(1_000).unwrap();
        let wait = |revision| {
            let limit = Some(Duration::ZERO);
            let waited = resolver.request_and_wait(revision, false, limit, None);
            assert!(!waited.unwrap().projected);
            shared.ctrl().unwrap().requested_catalog_rev
        };
        let before = shared.ctrl().unwrap().requested_catalog_rev;
        assert_eq!(wait(1_000), before);
        assert_eq!(wait(1_001), 1_001);
        drop(resident);
    }

    /// A scan that found a large folder is cancelled while its files are read into the
    /// catalog in memory, at each of them: that is as it was, and is whole the next time.
    #[test]
    fn load_that_is_cut_off_leaves_the_resident_as_it_was() {
        use crate::resolver_task::evidence::tests::test_store;
        use ritornel_store::WriteScope;
        let (_dir, _db, store) = test_store();
        let artists = no_artists();
        seed(&store, WriteScope::Arbitrary, 0);
        let resolver = ResolverHandle::start(Arc::clone(&store), artists);
        let shared = &resolver.shared;
        let mut resident = shared.resident().unwrap();
        let synced = |of: &ResidentCatalog| (of.library.items.len(), of.hydrated_rev);
        let mut before = synced(sync_resident(shared, &mut resident, &|| Ok(())).unwrap());
        assert_eq!(before.0, 3);
        // The new files alone, and the whole library, as a write of any scope has it.
        for (scope, folder) in [(WriteScope::ItemsOnly, 1), (WriteScope::Arbitrary, 2)] {
            seed(&store, scope, folder);
            let mut asks = 0;
            loop {
                let left = std::cell::Cell::new(asks);
                let check = || match left.replace(left.get() - 1) {
                    0 => Err(Error::WriterStopped),
                    _ => Ok(()),
                };
                let ended = sync_resident(shared, &mut resident, &check).map(|of| synced(of));
                asks += 1;
                if let Ok(after) = ended {
                    assert_eq!(after.0, before.0 + 3);
                    before = after;
                    break;
                }
                assert!(matches!(ended, Err(Error::WriterStopped)));
                assert_eq!(synced(resident.as_ref().unwrap()), before);
            }
            assert!(asks > 3, "each of the files is asked before: {asks}");
        }
    }

    #[test]
    fn poisoned_resident_rehydrates_reads() {
        let resolver = resolver();
        poison_resident(&resolver);
        resolver
            .with_resident(|state| {
                assert!(state.raw_curation.is_empty());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn poisoned_resident_rehydrates_projection() {
        let resolver = resolver();
        poison_resident(&resolver);
        resolver
            .run_explicit(resolve_request(), None, ExplicitMode::Resolve)
            .unwrap();
        poison_resident(&resolver);
        let projected = resolver
            .request_and_wait(0, true, Some(Duration::from_secs(5)), None)
            .unwrap();
        assert!(projected.projected);
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn poisoned_control_releases_queued_callers() {
        let resolver = resolver();
        let shared = &resolver.shared;
        let (entered, paused) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        shared.ctrl().unwrap().test_hooks.pause_gate = Some((entered, resume));
        let resolve = || resolver.run_explicit(resolve_request(), None, ExplicitMode::Resolve);
        std::thread::scope(|scope| {
            let active = scope.spawn(resolve);
            paused.recv().unwrap();
            let queued = scope.spawn(resolve);
            let ctrl = shared
                .wake_worker
                .wait_while(shared.ctrl().unwrap(), |c| c.explicit.is_empty())
                .unwrap();
            let panic = catch_unwind(AssertUnwindSafe(move || {
                let _ctrl = ctrl;
                panic!("poison control with a job still queued");
            }));
            assert!(panic.is_err());
            release.send(()).unwrap();
            for caller in [active, queued] {
                assert!(matches!(caller.join().unwrap(), Err(Error::WriterPanicked)));
            }
        });
    }

    #[test]
    fn consistency_exhaustion_returns_plan_stale_instead_of_mismatched_read() {
        let resolver = resolver();
        let mut snap_calls = 0usize;
        let mut compute_calls = 0usize;
        let res: Result<(), Error> = resolver.with_consistent_resident(
            || {
                snap_calls += 1;
                let wm = resolver.store().read(watermarks)?;
                Ok(SnapState::NeedResident {
                    rev: wm.rev,
                    cat_rev: wm.catalog_rev + 99,
                    proj_rev: wm.projected_catalog_rev,
                    snap: (),
                })
            },
            |_, _| {
                compute_calls += 1;
                Ok(())
            },
        );
        assert!(matches!(res, Err(Error::PlanStale)));
        assert_eq!(snap_calls, 4);
        assert_eq!(compute_calls, 0);
    }
}
