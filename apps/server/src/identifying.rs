//! Finds out which album at an online service each release of the library is,
//! in the background, and stores what is decided. See "The background job" in
//! docs/internals/identification.md.
//!
//! One task does it all. Whenever the library changes, it checks the stored
//! decisions, which asks no service. When releases are left to identify and
//! lookups are on, it starts a job, and the worker of `jobs.rs`
//! hands that job back to it, so that a scan never waits for a service. What
//! is left to do is worked out from the library each time: a job that is cut
//! off leaves nothing behind but its decisions. What failed is tried again
//! each hour with no job, so that an outage leaves one job and not hundreds.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_contract::ReleaseId;
use ritornel_engine::identification::{
    Candidate, Evidence, EvidenceHashes, Failed, Identifier, Mark, Misfit, Policy, Services,
    StoredDecision, Versions, check, identify, named,
};
use ritornel_engine::{
    Command, Error, Fingerprint, Id, Job, JobCancel, JobState, JobStop, LibraryStore, NewJob,
    Progress, ServerStore,
};
use ritornel_source::{CreditSource, DiscSource, ExternalId};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::dispatch::{Core, lock, stopped};

/// The kind of the job, as it is stored.
pub(crate) const JOB: &str = "identify";

/// How long after a job began or ended the task looks again, while releases
/// are left to identify. The client has tried each lookup a few times by then,
/// so what is left is an outage or a lost connection, which last from minutes
/// to hours. Each time costs one read of the library, and
/// [`UNANSWERED_IN_A_ROW`] lookups when nothing has changed.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// How many lookups in a row may get no usable answer before a job ends: a
/// service that is down gives none to any. There is no usable answer when the
/// service cannot be reached, refuses or does not reply in time, once the
/// client has tried as often as it does, or when its reply cannot be read or
/// contradicts itself. That it has no such disc or release is an answer.
const UNANSWERED_IN_A_ROW: u32 = 5;

/// How long a job collects decisions before it stores them together, and how
/// many at most. A crash loses no more than these, and they are looked up
/// again.
const STORE_EVERY: Duration = Duration::from_secs(30);
const STORE_AT: usize = 200;

/// How long until the end of a job is written again, where that failed.
const WRITE_AGAIN_AFTER: Duration = Duration::from_secs(60);

/// How often it looks for what sends no signal: a job asked to stop, and a
/// scan or a projection that has ended.
const LOOK_EVERY: Duration = Duration::from_millis(200);

/// The services that are asked, and the policy that decides by what they say.
/// They share their clients with every other caller, and so the services'
/// limits.
#[derive(Debug, Clone)]
pub(crate) struct Online {
    releases: Arc<dyn CreditSource>,
    discs: Arc<dyn DiscSource>,
    policy: Arc<Policy>,
    /// What each decision is made with.
    versions: Versions,
}

impl Online {
    #[cfg(feature = "musicbrainz")]
    pub(crate) fn new(
        releases: Arc<dyn CreditSource>,
        discs: Arc<dyn DiscSource>,
        policy: Arc<Policy>,
    ) -> Self {
        let services = Services {
            releases: &[&*releases],
            discs: &*discs,
        };
        let versions = services.versions(&policy);
        Self {
            releases,
            discs,
            policy,
            versions,
        }
    }

    /// Decides about one release. `ritornel-server identify` does it by this
    /// too, so what it prints is what the job stores. `unanswered` counts the
    /// lookups in a row that got no usable answer.
    pub(crate) async fn identify(
        &self,
        evidence: &Evidence,
        unanswered: &mut u32,
    ) -> Result<Result<StoredDecision, Failed>, Error> {
        let services = Services {
            releases: &[&*self.releases],
            discs: &*self.discs,
        };
        match identify(evidence, &self.policy, services, unanswered).await {
            Ok(found) => found.into_stored(evidence, self.versions.clone()).map(Ok),
            Err(failed) => Ok(Err(failed)),
        }
    }

    /// Whether a listener can choose the release that this names.
    pub(crate) fn takes(&self, release: &ExternalId) -> bool {
        self.releases.takes(release)
    }

    /// Looks up the release that a listener names for files with this
    /// evidence, or finds that there is none.
    pub(crate) async fn named(
        &self,
        release: &Identifier,
        evidence: &Evidence,
    ) -> Result<Option<(Candidate, Option<Misfit>)>, ritornel_source::Error> {
        named(release, evidence, &self.policy, &*self.releases).await
    }
}

/// What the task shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Identifying {
    wake: Notify,
    /// The job the worker claimed, until the task takes it.
    claimed: Mutex<Option<(Job, Arc<AtomicBool>)>>,
    /// How often it was woken. A job reads the library again once this has
    /// changed.
    wakes: AtomicU64,
    /// The last catalog that a commit showed.
    catalog: AtomicI64,
    /// The release that was looked up last. A job starts with the one after
    /// it, so that releases whose lookups always fail keep no other waiting.
    last_attempted: Mutex<Option<Id>>,
    /// Whether the task has done all there was to do, and waits.
    #[cfg(test)]
    is_waiting: AtomicBool,
}

impl Identifying {
    /// Has the task look at whether there is anything to do.
    pub(crate) fn wake(&self) {
        self.wakes.fetch_add(1, Ordering::AcqRel);
        self.wake.notify_one();
    }

    /// Says which catalog a commit to the library left.
    pub(crate) fn committed(&self, catalog: i64) {
        if self.catalog.swap(catalog, Ordering::AcqRel) != catalog {
            self.wake();
        }
    }

    /// Hands over a job that the worker claimed.
    pub(crate) fn claim(&self, job: Job, shutdown: &Arc<AtomicBool>) {
        *lock(&self.claimed) = Some((job, Arc::clone(shutdown)));
        self.wake();
    }
}

/// The releases to identify, in the order to do it.
type Pending = Vec<(Id, Evidence)>;

/// What was left of a release to identify, when a job or a retry ended.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Left {
    /// What it was to be identified by. With other files it is new work.
    evidence: EvidenceHashes,
    /// Whether a lookup of it has failed, and not only never begun.
    tried: bool,
}

/// What the task remembers from one look to the next.
#[derive(Debug, Default)]
struct State {
    /// How far the library had come when it last looked. There is nothing new
    /// to do until that changes.
    seen: Option<Mark>,
    /// When to look again though it has not, as releases are left. While it
    /// has yet to look, a job was cancelled or the look failed, and no job is
    /// started before then.
    retry_at: Option<Instant>,
    /// The releases that are no new work, and so have no job started for them.
    left: BTreeMap<Id, Left>,
}

/// What a look found to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Work {
    None,
    /// Releases that no job has had. A job was started, unless on hold.
    New,
    /// Only what a job or a retry left.
    Left,
}

impl State {
    /// Has the task look at once, as when an hour has passed.
    fn look_now(&mut self) {
        (self.seen, self.retry_at) = (None, None);
    }
}

/// Runs until the server stops. `policy` says which decisions stand, also
/// where no service can be asked.
pub(crate) async fn run(core: Arc<Core>, policy: Arc<Policy>) {
    let mut stop = core.shutdown_signal();
    let mut state = State::default();
    while !*stop.borrow() {
        let claimed = lock(&core.identifying().claimed).take();
        if let Some((job, shutdown)) = claimed {
            run_job(&core, job, shutdown, &mut state).await;
            continue;
        }
        if look_again(&core, &policy, &mut state).await {
            retry(&core, &mut state).await;
            continue;
        }
        let retry_at = state.retry_at;
        #[cfg(test)]
        core.identifying().is_waiting.store(true, Ordering::Release);
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            () = core.identifying().wake.notified() => {}
            () = tokio::time::sleep_until(retry_at.unwrap_or_else(Instant::now)),
                if retry_at.is_some() => state.look_now(),
        }
        #[cfg(test)]
        core.identifying()
            .is_waiting
            .store(false, Ordering::Release);
    }
}

/// Looks, and says whether it is time to try again what was left.
async fn look_again(core: &Arc<Core>, policy: &Arc<Policy>, state: &mut State) -> bool {
    let seen = state.seen;
    let hold = seen.is_none().then_some(state.retry_at).flatten();
    let is_due = seen.is_none() && hold.is_none();
    let (policy, left) = (Arc::clone(policy), state.left.clone());
    let looked = core.run_in_flight(move |core| look(core, &policy, seen, &left, hold.is_some()));
    let in_an_hour = Instant::now() + RETRY_AFTER;
    match looked.await {
        Some(Ok(None)) => {}
        Some(Ok(Some((_, Work::Left)))) if is_due => return true,
        Some(Ok(Some((mark, work)))) => {
            state.seen = Some(mark);
            state.retry_at = match work {
                Work::None => None,
                Work::New => Some(hold.unwrap_or(in_an_hour)),
                Work::Left => Some(state.retry_at.unwrap_or(in_an_hour)),
            };
        }
        Some(Err(failed)) => {
            warn!(error = %failed, "albums cannot be identified now");
            state.retry_at.get_or_insert(in_an_hour);
        }
        // It panicked, or the server is stopping.
        None => {
            state.retry_at.get_or_insert(in_an_hour);
        }
    }
    false
}

/// Checks the stored decisions if the library has changed, and starts a job if
/// lookups are on and there is new work, unless that is on `hold`. Returns how
/// far the library had come and what there is to do, or nothing when there was
/// nothing to look at.
fn look(
    core: &Core,
    policy: &Policy,
    seen: Option<Mark>,
    left: &BTreeMap<Id, Left>,
    hold: bool,
) -> Result<Option<(Mark, Work)>, Error> {
    let lookups = core.services.online.is_some();
    let checked = core.with_library(|_, library| {
        if !lookups && !library.any_decision()? {
            return Ok(None);
        }
        let mark = library.identification_mark()?;
        if seen.is_some() && seen == mark {
            return Ok(None);
        }
        check_library(core, library, policy)
    });
    let Some(Some((mark, pending))) = checked.transpose()? else {
        return Ok(None);
    };
    if !lookups || pending.is_empty() {
        return Ok(Some((mark, Work::None)));
    }
    for (release, evidence) in &pending {
        let had = left.get(release).map(|of| of.evidence);
        if had != Some(evidence.hashes()?) {
            if !hold {
                start_job(core)?;
            }
            return Ok(Some((mark, Work::New)));
        }
    }
    Ok(Some((mark, Work::Left)))
}

/// Tries what was left again, with no job to show for it, until a lookup is
/// answered and something decided. What was never tried is new work from then
/// on, and has a job as any other.
async fn retry(core: &Arc<Core>, state: &mut State) {
    let Some(online) = core.services.online.clone() else {
        return;
    };
    let mut pass = Pass::new(core, None, online);
    pass.left.clone_from(&state.left);
    let ended = carry(pass, state).await;
    match ended {
        Some((End::Overtaken, _)) => state.look_now(),
        Some((End::Answered, _)) => {
            state.left.retain(|_, left| left.tried);
            state.look_now();
        }
        Some((End::Failed(why), _)) => debug!(error = %why, "albums can still not be identified"),
        _ => {}
    }
}

/// Checks the stored decisions against the library and the policy in force,
/// and withdraws or demotes those that do not stand. Returns how far the library had come
/// and the releases to identify, in the order to do it. There is nothing while
/// a scan runs or the catalog has yet to show the last change: the end of
/// either wakes the task.
fn check_library(
    core: &Core,
    library: &LibraryStore,
    policy: &Policy,
) -> Result<Option<(Mark, Pending)>, Error> {
    let online = core.services.online.as_ref();
    let reader = online.map(|online| online.versions.reader.as_str());
    loop {
        if core.is_scanning() {
            return Ok(None);
        }
        let Some(mut read) = library.identifiable()? else {
            return Ok(None);
        };
        let mark = read.mark;
        let last = *lock(&core.identifying().last_attempted);
        if let Some(at) = read.releases.iter().position(|(id, _)| Some(*id) == last) {
            read.releases.rotate_left(at + 1);
        }
        let checked = check(read, policy, reader)?;
        // Otherwise the library has changed since it was read.
        if checked.demoted.is_empty() && checked.withdrawn.is_empty()
            || library.settle_decisions(mark, checked.demoted, checked.withdrawn)?
        {
            return Ok(Some((mark, checked.pending)));
        }
    }
}

/// Queues a job, unless one is queued or running.
fn start_job(core: &Core) -> Result<(), Error> {
    let started = core.with_stores(|stores| {
        let command = Command {
            id: core.new_id()?,
            fingerprint: Fingerprint::of(JOB, &[]),
        };
        let new = NewJob {
            kind: JOB,
            dedupe_key: "library".to_owned(),
            target: core.server_id(),
            target_kind: "server",
            params_json: "{}".to_owned(),
            session: None,
        };
        let (job, created) = stores.server().start_job(command, JOB, new)?;
        if created {
            core.publish_stored_job(stores, &job);
        }
        Ok::<_, Error>(())
    });
    started.transpose()?;
    core.jobs().wake();
    Ok(())
}

/// How a job ended.
#[derive(Debug)]
enum End {
    /// Every release was tried.
    Done,
    /// It is a retry, and something was decided by an answer.
    Answered,
    /// It is a retry, and the library has new work, which is for a job.
    Overtaken,
    /// It was asked to stop, or this run asks no service.
    Cancelled,
    /// The server is stopping. The next run takes the job up again.
    Stopping,
    /// It could not go on.
    Failed(String),
}

/// Runs a claimed job to its end.
async fn run_job(core: &Arc<Core>, job: Job, shutdown: Arc<AtomicBool>, state: &mut State) {
    let (row, job_id) = (job.id, job.public_id);
    let cancel = core
        .run_in_flight(move |core| crate::jobs::cancel_handle(core, row, &shutdown))
        .await;
    let Some(Some(cancel)) = cancel else {
        return;
    };
    let mut unanswered = Vec::new();
    let end = match (cancel, core.services.online.clone()) {
        (Err(failed), _) => End::Failed(failed.to_string()),
        // A run that had lookups on left it.
        (_, None) => End::Cancelled,
        (Ok(cancel), Some(online)) => {
            let pass = Pass::new(core, Some((row, cancel)), online);
            let Some((end, failed)) = carry(pass, state).await else {
                return;
            };
            let named = |(id, why)| (ReleaseId::from(id).to_string(), "failed", why);
            unanswered = failed.into_iter().map(named).collect();
            end
        }
    };
    let (job_state, why) = match end {
        End::Stopping => return,
        // Only a retry ends as the last two, and it has no job.
        End::Done | End::Answered | End::Overtaken => (JobState::Succeeded, None),
        End::Cancelled => (JobState::Canceled, None),
        End::Failed(why) => {
            warn!(job_id = %job_id, error = %why, "albums could not all be identified");
            (JobState::Failed, Some(why))
        }
    };
    write_end(core, job_id, move |server| {
        server.add_job_items(row, unanswered.clone())?;
        Ok(None)
    })
    .await;
    write_end(core, job_id, move |server| {
        server.finish_job(row, job_state, why.clone()).map(Some)
    })
    .await;
}

/// Carries out a pass, and remembers what it left. Returns how it ended, and
/// the releases that a lookup failed for, or nothing as the server stops.
async fn carry(pass: Pass, state: &mut State) -> Option<(End, BTreeMap<Id, String>)> {
    // In a task of its own, so that one that panics ends as failed and the
    // next one runs.
    let mut running = JoinSet::new();
    running.spawn(pass.run());
    let (end, failed) = match running.join_next().await? {
        Ok((end, pass)) => {
            if let Some(mark) = pass.mark {
                state.seen = Some(mark);
                let had = std::mem::take(&mut state.left);
                let left = pass.pending.into_iter().map(|(release, evidence)| {
                    let before = had.get(&release).filter(|of| of.evidence == evidence);
                    let tried =
                        pass.failed.contains_key(&release) || before.is_some_and(|of| of.tried);
                    (release, Left { evidence, tried })
                });
                state.left = left.collect();
            }
            (end, pass.failed)
        }
        Err(failed) => (End::Failed(failed.to_string()), BTreeMap::new()),
    };
    let is_done = matches!(end, End::Done) && failed.is_empty();
    state.retry_at = (!is_done).then(|| Instant::now() + RETRY_AFTER);
    Some((end, failed))
}

/// Writes part of a job's end, again and again until it is written or the
/// server stops: nothing else ends a job that this task claimed, and while it
/// runs no other can start.
async fn write_end(
    core: &Arc<Core>,
    job_id: Id,
    write: impl Fn(&ServerStore) -> Result<Option<Job>, Error> + Clone + Send + 'static,
) {
    let mut stop = core.shutdown_signal();
    loop {
        let write = write.clone();
        let written = core.run_in_flight(move |core| {
            core.with_stores(|stores| {
                let ended = write(stores.server())?;
                if let Some(job) = &ended {
                    core.publish_stored_job(stores, job);
                }
                Ok::<_, Error>(ended)
            })
        });
        match written.await.flatten() {
            Some(Ok(Some(job))) => {
                info!(job_id = %job_id, state = job.state.as_str(), "a job ended");
                return;
            }
            Some(Ok(None)) => return,
            Some(Err(failed)) => {
                error!(job_id = %job_id, error = %failed, "a job's end could not be saved yet");
            }
            // It panicked, or the stores are closed as the server stops.
            None => {}
        }
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            () = tokio::time::sleep(WRITE_AGAIN_AFTER) => {}
        }
    }
}

/// One go through the releases to identify: a job, or a retry of what one left.
struct Pass {
    core: Arc<Core>,
    /// The job's row, and what stops it. A retry has none.
    job: Option<(i64, JobCancel)>,
    online: Online,
    progress: Progress,
    /// How far the library had come when it was last read.
    mark: Option<Mark>,
    /// How often the task had been woken before that.
    wakes: u64,
    /// What a retry is of. A job has every release there is.
    left: BTreeMap<Id, Left>,
    /// What each release is identified by that is not decided yet.
    pending: BTreeMap<Id, EvidenceHashes>,
    /// The releases that a lookup failed for, and why. They are not tried
    /// again by this pass.
    failed: BTreeMap<Id, String>,
    /// The decisions that are yet to be stored.
    batch: Arc<BTreeMap<Id, StoredDecision>>,
    /// When decisions were last stored, or this began.
    stored_at: Instant,
}

impl Pass {
    fn new(core: &Arc<Core>, job: Option<(i64, JobCancel)>, online: Online) -> Self {
        Self {
            core: Arc::clone(core),
            job,
            online,
            progress: Progress::default(),
            mark: None,
            wakes: 0,
            left: BTreeMap::new(),
            pending: BTreeMap::new(),
            failed: BTreeMap::new(),
            batch: Arc::default(),
            stored_at: Instant::now(),
        }
    }

    async fn run(mut self) -> (End, Self) {
        let Err(mut end) = self.identify_all().await else {
            return (End::Done, self);
        };
        // What was decided before the end is still good.
        let stored = self.store().await;
        if matches!(stored, Ok(false))
            && let Ok(Some((mark, pending))) = self.check().await
        {
            if let Err(End::Overtaken) = self.have_read(mark, &pending) {
                end = End::Overtaken;
            }
            let _ = self.store().await;
        }
        if !self.batch.is_empty() {
            let lost = self.batch.len();
            debug!(lost, "decisions were not stored, and are to be made again");
        }
        (end, self)
    }

    /// Tries every release that is to be identified, and errs with what ended
    /// it before that.
    async fn identify_all(&mut self) -> Result<(), End> {
        // A retry comes after a lookup that got no answer.
        let mut unanswered = u32::from(self.job.is_none());
        loop {
            let (mark, mut pending) = self.read().await?;
            self.have_read(mark, &pending)?;
            pending.retain(|(id, _)| !self.failed.contains_key(id) && !self.batch.contains_key(id));
            self.progress.total = Some(self.progress.done + pending.len() as i64);
            self.save_progress().await?;
            let mut current = true;
            for (release, evidence) in pending {
                current = self.wakes == self.core.identifying().wakes.load(Ordering::Acquire)
                    && (!self.store_is_due() || self.store().await?);
                if !current {
                    break;
                }
                self.try_one(release, &evidence, &mut unanswered).await?;
            }
            // Once the library has changed, it is read again.
            if current && self.store().await? {
                return Ok(());
            }
        }
    }

    /// Looks one release up.
    async fn try_one(
        &mut self,
        release: Id,
        evidence: &Evidence,
        unanswered: &mut u32,
    ) -> Result<(), End> {
        *lock(&self.core.identifying().last_attempted) = Some(release);
        let found = tokio::select! {
            // Looked at first, each time this goes on, so that nothing is
            // sent once it is to stop.
            biased;
            end = self.stopped() => return Err(end),
            found = self.online.identify(evidence, unanswered) => found,
        };
        if let Some(stop) = self.is_stopped() {
            return Err(stop);
        }
        self.progress.done += 1;
        let mut end = Ok(());
        match found.map_err(|failed| End::Failed(failed.to_string()))? {
            Ok(decision) => {
                Arc::make_mut(&mut self.batch).insert(release, decision);
                self.pending.remove(&release);
                if self.job.is_none() && *unanswered == 0 {
                    end = Err(End::Answered);
                }
            }
            Err(Failed { step, error }) => {
                debug!(release = %release, step, %error, "a release was not identified");
                let album = evidence.album.names.first().map_or("", String::as_str);
                self.failed
                    .insert(release, format!("{album}: {error} ({step})"));
                self.progress.failed += 1;
                if *unanswered >= UNANSWERED_IN_A_ROW {
                    end = Err(End::Failed(error.to_string()));
                }
            }
        }
        self.save_progress().await?;
        end
    }

    /// Checks the library, once no scan runs and the catalog shows it all.
    async fn read(&mut self) -> Result<(Mark, Pending), End> {
        loop {
            self.wakes = self.core.identifying().wakes.load(Ordering::Acquire);
            if let Some(read) = self.check().await? {
                return Ok(read);
            }
            tokio::select! {
                biased;
                end = self.stopped() => return Err(end),
                () = tokio::time::sleep(LOOK_EVERY) => {}
            }
        }
    }

    async fn check(&self) -> Result<Option<(Mark, Pending)>, End> {
        let policy = Arc::clone(&self.online.policy);
        self.library(move |core, library| check_library(core, library, &policy))
            .await
    }

    /// Drops the decisions about releases whose evidence is another than they
    /// were made by. Errs, once that is done, for a retry that is overtaken by
    /// new work, of which it remembers nothing.
    fn have_read(&mut self, mark: Mark, pending: &[(Id, Evidence)]) -> Result<(), End> {
        self.mark = Some(mark);
        let hashes = pending.iter().map(|(id, now)| Ok((*id, now.hashes()?)));
        let hashes: Result<BTreeMap<_, _>, Error> = hashes.collect();
        self.pending = ended_by(Some(hashes))?;
        if self.job.is_none() {
            let left = &self.left;
            self.pending
                .retain(|id, now| left.get(id).is_some_and(|of| of.evidence == *now));
        }
        let is_overtaken = self.pending.len() < pending.len();
        if !self.batch.is_empty() {
            Arc::make_mut(&mut self.batch).retain(|release, decision| {
                let still = self.pending.get(release) == Some(&decision.evidence);
                if still {
                    self.pending.remove(release);
                }
                still
            });
        }
        if is_overtaken {
            return Err(End::Overtaken);
        }
        Ok(())
    }

    fn store_is_due(&self) -> bool {
        !self.batch.is_empty()
            && (self.batch.len() >= STORE_AT || self.stored_at.elapsed() >= STORE_EVERY)
    }

    /// Stores the decisions made so far, all together. Returns `false`, with
    /// nothing stored, when the library has changed since it was read.
    async fn store(&mut self) -> Result<bool, End> {
        if let Some(mark) = self.mark
            && !self.batch.is_empty()
        {
            let batch = Arc::clone(&self.batch);
            let store =
                move |_: &Core, library: &LibraryStore| library.store_decisions(mark, batch);
            if !self.library(store).await? {
                return Ok(false);
            }
            self.batch = Arc::default();
        }
        self.stored_at = Instant::now();
        Ok(true)
    }

    async fn save_progress(&self) -> Result<(), End> {
        let Some((job, _)) = self.job else {
            return Ok(());
        };
        let progress = self.progress.clone();
        let saved = self
            .core
            .run_in_flight(move |core| {
                core.with_stores(|stores| {
                    let job = stores.server().save_progress(job, progress)?;
                    core.publish_stored_job(stores, &job);
                    Ok(())
                })
            })
            .await;
        ended_by(saved.flatten())
    }

    /// Runs `work` on the library, off the async workers.
    async fn library<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Core, &LibraryStore) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, End> {
        let done = self
            .core
            .run_in_flight(move |core| core.with_library(|_, library| work(core, library)));
        ended_by(done.await.flatten())
    }

    /// How this ends if the job is asked to stop, or the server is.
    fn is_stopped(&self) -> Option<End> {
        let job = self.job.as_ref().and_then(|(_, cancel)| cancel.stopped());
        let is_stopping = *self.core.shutdown_signal().borrow();
        job.map(End::from)
            .or_else(|| is_stopping.then_some(End::Stopping))
    }

    /// Resolves once it is to stop.
    async fn stopped(&self) -> End {
        let mut stop = self.core.shutdown_signal();
        loop {
            if let Some(end) = self.is_stopped() {
                return end;
            }
            tokio::select! {
                biased;
                () = stopped(&mut stop) => return End::Stopping,
                () = tokio::time::sleep(LOOK_EVERY) => {}
            }
        }
    }
}

impl From<JobStop> for End {
    fn from(stop: JobStop) -> Self {
        match stop {
            JobStop::Cancelled => Self::Cancelled,
            JobStop::Shutdown => Self::Stopping,
        }
    }
}

/// What a use of the stores gave, or how it ends the job. They are closed
/// once the server is stopping.
fn ended_by<T>(done: Option<Result<T, Error>>) -> Result<T, End> {
    match done {
        Some(Ok(done)) => Ok(done),
        Some(Err(Error::JobStopped(stop))) => Err(stop.into()),
        Some(Err(failed)) => Err(End::Failed(failed.to_string())),
        None => Err(End::Stopping),
    }
}

#[cfg(all(test, feature = "musicbrainz"))]
mod tests;
