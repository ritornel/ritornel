//! Background `ResolverTask` worker thread, control state, waiters, and
//! explicit resolution scheduling.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, mpsc};
use std::time::{Duration, Instant};

use ritornel_domain::Policy;

use super::evidence::{EvidenceCache, build_evidence_cache, evidence_key};
use super::plan::Plan;
use super::resident::ResidentCatalog;
use super::{CATALOG_PROJECT_METHOD, ProjectionWait, Resolved, unsigned, versions, watermarks};
use crate::artist_ids::ArtistReader;
use crate::{Error, WriteRequest, Written};

/// Default timeout interactive writers wait for `ResolverTask` to project.
pub(super) const INTERACTIVE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the resident catalog is kept after its last use. It takes gigabytes in a large
/// library, and a listener who corrects one album after another should not wait for it.
const RESIDENT_KEPT: Duration = Duration::from_secs(5 * 60);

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
    last_resolved: Resolved,
    /// When the resident catalog is let go, if there is one.
    lets_go_at: Option<Instant>,
    progress: Option<ProgressSink>,
    #[cfg(feature = "test-helpers")]
    test_hooks: TestHooks,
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

    /// Runs `work` against the synced resident catalog without reloading from SQLite.
    pub(crate) fn with_resident<T>(
        &self,
        work: impl FnOnce(&ResidentCatalog) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut guard = self.shared.resident()?;
        work(sync_resident(&self.shared, &mut guard)?)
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
            let mut guard = self.shared.resident()?;
            let state = sync_resident(&self.shared, &mut guard)?;
            if state.shown.catalog_revision == cat_rev
                && state.shown.projected_catalog_revision == proj_rev
                && revs_catalog_consistent(&self.shared.store, rev, state.hydrated_rev)
            {
                return compute(snap, state);
            }
        }
        Err(Error::PlanStale)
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
        ctrl.requested_catalog_rev = ctrl.requested_catalog_rev.max(target_catalog_rev);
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
) -> Result<&'a mut ResidentCatalog, Error> {
    let lets_go_at = Instant::now() + RESIDENT_KEPT;
    if shared.ctrl()?.lets_go_at.replace(lets_go_at).is_none() {
        // The worker waits for as long now.
        shared.wake_worker.notify_one();
    }
    match guard {
        None => {
            shared.check()?;
            Ok(guard.insert(ResidentCatalog::hydrate(&shared.store, shared.artists)?))
        }
        Some(state) => {
            let (_, _, rehydrated) = state.sync_durable(&shared.store)?;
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

struct CycleJob {
    request: WriteRequest,
    cancel: Option<crate::JobCancel>,
    wipe_display: bool,
    explicit: bool,
}

/// Waits until the worker is woken, or until the resident catalog was let go as nothing
/// used it for a while.
fn wait_for_work<'a>(
    shared: &'a ResolverShared,
    mut ctrl: MutexGuard<'a, Control>,
) -> Result<MutexGuard<'a, Control>, Error> {
    let wake = &shared.wake_worker;
    let Some(at) = ctrl.lets_go_at else {
        return wake.wait(ctrl).map_err(|_| Error::WriterPanicked);
    };
    let left = at.saturating_duration_since(Instant::now());
    if !left.is_zero() {
        let woken = wake.wait_timeout(ctrl, left);
        return Ok(woken.map_err(|_| Error::WriterPanicked)?.0);
    }
    // Whoever uses it has it locked, and may wait for `ctrl`.
    let Ok(mut resident) = shared.resident.try_lock() else {
        ctrl.lets_go_at = Some(Instant::now() + RESIDENT_KEPT);
        return Ok(ctrl);
    };
    ctrl.lets_go_at = None;
    let unused = resident.take();
    drop((resident, ctrl));
    drop(unused);
    shared.ctrl()
}

fn resolver_worker_loop(shared: Arc<ResolverShared>) -> Result<(), Error> {
    let _alive = WorkerAliveGuard(Arc::clone(&shared));
    let policy = Policy::current();
    loop {
        let (explicit, cycle_requested) = {
            let mut ctrl = shared.ctrl()?;
            loop {
                if ctrl.shutdown {
                    return Ok(());
                }
                if let Some(job) = ctrl.explicit.pop_front() {
                    ctrl.force_pass = false;
                    ctrl.paused_for_failure = false;
                    break (Some(job), ctrl.requested_catalog_rev);
                }
                if ctrl.force_pass
                    || (ctrl.requested_catalog_rev > ctrl.projected_catalog_rev
                        && !ctrl.paused_for_failure)
                {
                    ctrl.force_pass = false;
                    break (None, ctrl.requested_catalog_rev);
                }
                ctrl = wait_for_work(&shared, ctrl)?;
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
                },
            ),
        };
        let (result, new_proj_rev) = {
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
                run_projection_cycle(&shared, &mut resident, &policy, job)
            }));
            match outcome {
                Ok(res) => {
                    let proj = resident.as_ref().map(|r| r.projected_catalog_rev);
                    (res, proj)
                }
                Err(_) => {
                    *resident = None;
                    tracing::error!(
                        "catalog resolver worker panicked during projection; reset resident state"
                    );
                    (Err(Error::WriterPanicked), None)
                }
            }
        };
        {
            let mut ctrl = shared.ctrl()?;
            ctrl.cycle += 1;
            match &result {
                Ok(outcome) => {
                    if let Some(proj) = new_proj_rev {
                        ctrl.projected_catalog_rev = proj;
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
    let mut tries = 0usize;
    loop {
        if let Some(cancel) = &job.cancel {
            cancel.check()?;
        }
        let state = sync_resident(shared, resident)?;
        let (target_cat_rev, db_proj_rev) = (
            state.shown.catalog_revision,
            state.shown.projected_catalog_revision,
        );
        let synced_rev = state.hydrated_rev;
        #[cfg(feature = "test-helpers")]
        {
            let gate = shared.ctrl()?.test_hooks.post_sync_gate.take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.recv();
            }
        }
        let meta_stale = state.shown.derived_schema_version
            != ritornel_store::DERIVED_SCHEMA_VERSION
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

        // A job has its own word for a stop, and may be cancelled too.
        let check = || match &job.cancel {
            Some(cancel) => cancel.check(),
            None => shared.check(),
        };
        let resolution = ritornel_domain::resolve_unless(&state.library, policy, &check)?;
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
        match shared.store.commit_catalog_projection(
            job.request,
            target_cat_rev,
            new_entities,
            job.cancel.clone(),
            move |projection, allocated| plan.project(projection, allocated, progress.as_deref()),
        ) {
            Ok(commit) => {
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
                return Ok(Some((commit.written, done)));
            }
            Err(Error::PlanStale) if tries < 5 => tries += 1,
            Err(err) => return Err(err),
        }
    }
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
        };
        ResolverHandle::start(Arc::new(store), artists)
    }

    fn poison_resident(resolver: &ResolverHandle) {
        let shared = &resolver.shared;
        let mut guard = shared.resident().unwrap();
        let state = sync_resident(shared, &mut guard).unwrap();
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

    /// Has the time come for the catalog to be let go, and waits until the worker did.
    fn let_go(resolver: &ResolverHandle) {
        let shared = &resolver.shared;
        shared.ctrl().unwrap().lets_go_at = Some(Instant::now());
        shared.wake_worker.notify_one();
        let deadline = Instant::now() + Duration::from_secs(60);
        while shared.ctrl().unwrap().lets_go_at.is_some() {
            assert!(Instant::now() < deadline, "the catalog was never let go");
            // sleep: the worker tells nobody.
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(shared.resident().unwrap().is_none());
    }

    #[test]
    fn unused_resident_is_let_go() {
        let resolver = resolver();
        resolver.with_resident(|_| Ok(())).unwrap();
        assert!(resolver.shared.resident().unwrap().is_some());
        let_go(&resolver);
        // It is read again for the next who asks, also once a scan had it unloaded.
        resolver.with_resident(|_| Ok(())).unwrap();
        resolver.unload();
        resolver.with_resident(|_| Ok(())).unwrap();
        assert!(resolver.shared.resident().unwrap().is_some());
        resolver.unload();
        let_go(&resolver);
    }

    /// Whoever uses the catalog has it locked, and keeps it.
    #[test]
    fn resident_in_use_is_kept() {
        let resolver = resolver();
        let shared = &resolver.shared;
        let kept = resolver.with_resident(|_| {
            let due = Instant::now();
            shared.ctrl()?.lets_go_at = Some(due);
            shared.wake_worker.notify_one();
            let deadline = due + Duration::from_secs(60);
            while shared.ctrl()?.lets_go_at == Some(due) {
                assert!(Instant::now() < deadline, "the worker never looked");
                // sleep: the worker tells nobody.
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(shared.ctrl()?.lets_go_at)
        });
        assert!(kept.unwrap().is_some());
        assert!(shared.resident().unwrap().is_some());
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
        let request = WriteRequest {
            method: "test.resolve",
            command: None,
            client: None,
        };
        resolver
            .run_explicit(request, None, ExplicitMode::Resolve)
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
        let resolve = || {
            let request = WriteRequest {
                method: "test.resolve",
                command: None,
                client: None,
            };
            resolver.run_explicit(request, None, ExplicitMode::Resolve)
        };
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
