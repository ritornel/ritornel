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

use ritornel_contract::{AlbumCandidates, MatchComparisons, ReleaseId};
use ritornel_engine::credit_sources::{Document, store};
use ritornel_engine::identification::{
    Candidate, Evidence, EvidenceHashes, Failed, Identifier, Mark, Misfit, PendingEvidence, Policy,
    Services, StoredDecision, Versions, check, identify, named,
};
use ritornel_engine::match_candidates::{self, About};
use ritornel_engine::{Error, Id, Job, JobCancel, LibraryStore, Progress};
use ritornel_source::{AlbumSource, CreditSource, DiscSource, ExternalId, SubjectSource};
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::dispatch::{Core, lock, stopped};
use crate::lookup_job::{
    Doing, End, Handover, LOOK_EVERY, RETRY_AFTER, Running, cancel_of, carried, ended_by, finish,
    start_job,
};

/// The kind of the job, as it is stored.
pub(crate) const JOB: &str = "identify";

/// How long a job collects decisions before it stores them together, and how
/// many at most. A crash loses no more than these, and they are looked up
/// again.
const STORE_EVERY: Duration = Duration::from_secs(30);
const STORE_AT: usize = 200;

/// The services that are asked, and the policy that decides by what they say.
/// They share their clients with every other caller, and so the services'
/// limits.
#[derive(Debug, Clone)]
pub(crate) struct Online {
    pub(crate) releases: Arc<dyn CreditSource>,
    discs: Arc<dyn DiscSource>,
    albums: Arc<dyn AlbumSource>,
    pub(crate) subjects: Arc<dyn SubjectSource>,
    pub(crate) policy: Arc<Policy>,
    /// What each decision is made with.
    versions: Versions,
}

impl Online {
    #[cfg(feature = "musicbrainz")]
    pub(crate) fn new<T>(source: Arc<T>, policy: Arc<Policy>) -> Self
    where
        T: CreditSource + DiscSource + AlbumSource + SubjectSource + 'static,
    {
        let services = Services {
            releases: &[&*source],
            discs: &*source,
            albums: &*source,
        };
        let versions = services.versions(&policy);
        Self {
            releases: source.clone(),
            discs: source.clone(),
            albums: source.clone(),
            subjects: source,
            policy,
            versions,
        }
    }

    /// Decides about one release. `ritornel-server identify` does it by this
    /// too, so what it prints is what the job stores. `unanswered` counts the
    /// lookups in a row that got no usable answer. What was said of releases
    /// goes into `said`, to keep.
    pub(crate) async fn identify(
        &self,
        evidence: &Evidence,
        unanswered: &mut u32,
        said: &mut Vec<Document>,
    ) -> Result<Result<StoredDecision, Failed>, Error> {
        let services = Services {
            releases: &[&*self.releases],
            discs: &*self.discs,
            albums: &*self.albums,
        };
        match identify(evidence, &self.policy, services, unanswered, said).await {
            Ok(found) => found.into_stored(evidence, self.versions.clone()).map(Ok),
            Err(failed) => Ok(Err(failed)),
        }
    }

    fn blocked(&self, core: &Core) -> Option<Option<Instant>> {
        let now = Instant::now();
        let key = self.releases.description().key;
        let opens = lock(&core.crediting().trouble).opens(now, key);
        (opens != Some(now)).then_some(opens)
    }

    /// What each decision is made with.
    pub(crate) fn versions(&self) -> &Versions {
        &self.versions
    }

    /// Whether a listener can choose the release that this names.
    pub(crate) fn takes(&self, release: &ExternalId) -> bool {
        self.releases.takes(release)
    }

    /// Looks up the release that a listener names for files with this
    /// evidence, or finds that there is none. It comes with what was said, to
    /// keep.
    pub(crate) async fn named(
        &self,
        release: &Identifier,
        evidence: &Evidence,
    ) -> Result<(Vec<Document>, Option<(Candidate, Option<Misfit>)>), ritornel_source::Error> {
        named(release, evidence, &self.policy, &*self.releases).await
    }

    /// Whether a listener can ask for the editions of the album that this names.
    pub(crate) fn takes_album(&self, album: &ExternalId) -> bool {
        self.albums.takes_album(album)
    }

    /// Searches for the album of files with this evidence, by these names where
    /// a listener gives any. `None` is that there is no name to search for.
    pub(crate) async fn search(
        &self,
        evidence: &Evidence,
        names: (Option<String>, Option<String>),
    ) -> Result<Option<AlbumCandidates>, ritornel_source::Error> {
        match_candidates::search(evidence, &self.policy, &*self.albums, names).await
    }

    /// Compares files with the editions of an album after the first `offset`, or
    /// finds that there is no such album.
    pub(crate) async fn editions(
        &self,
        files: &About,
        album: &Identifier,
        offset: u32,
    ) -> Result<Option<MatchComparisons>, ritornel_source::Error> {
        let page = (album, offset);
        match_candidates::editions(files, &self.policy, &*self.albums, page).await
    }
}

/// What the task shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Identifying {
    pub(crate) handover: Handover,
    /// How often it was woken. A job reads the library again once this has
    /// changed.
    wakes: AtomicU64,
    /// The last catalog that a commit showed.
    catalog: AtomicI64,
    /// The release that was looked up last. A job starts with the one after
    /// it, so that releases whose lookups always fail keep no other waiting.
    last_attempted: Mutex<Option<Id>>,
    /// What the last check found to identify, and how far the library had come then.
    /// There is none before the first.
    pending: Mutex<Option<(Mark, Arc<PendingEvidence>)>>,
    /// Whether the task has done all there was to do, and waits.
    #[cfg(test)]
    is_waiting: AtomicBool,
}

impl Identifying {
    /// Has the task look at whether there is anything to do.
    pub(crate) fn wake(&self) {
        self.wakes.fetch_add(1, Ordering::AcqRel);
        self.handover.wake.notify_one();
    }

    /// Says which catalog a commit to the library left.
    pub(crate) fn committed(&self, catalog: i64) {
        if self.catalog.swap(catalog, Ordering::AcqRel) != catalog {
            self.wake();
        }
    }

    /// What was to be identified when the library was last checked, if it was in
    /// this run. Some of it may be decided since, or be no more. Once the library has
    /// come further than the mark, it may lack what is new.
    pub(crate) fn pending(&self) -> Option<(Mark, Arc<PendingEvidence>)> {
        lock(&self.pending).clone()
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
    /// The shared circuit is open or the operator has paused requests.
    Blocked(Option<Instant>),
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
        if let Some((job, shutdown)) = core.identifying().handover.take() {
            run_job(&core, job, shutdown, &mut state).await;
            continue;
        }
        if look_again(&core, &policy, &mut state).await {
            retry(&core, &mut state).await;
            continue;
        }
        let retry_at = state.retry_at;
        core.identifying().handover.does(&core, retry_at);
        #[cfg(test)]
        core.identifying().is_waiting.store(true, Ordering::Release);
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            () = core.identifying().handover.wake.notified() => {}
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
                Work::Blocked(until) => until,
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
    let lookups = core.services.providers.online.is_some();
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
    if let Some(online) = core.services.providers.online.as_ref()
        && let Some(until) = online.blocked(core)
    {
        return Ok(Some((mark, Work::Blocked(until))));
    }
    for (release, evidence) in &pending {
        let had = left.get(release).map(|of| of.evidence);
        if had != Some(evidence.hashes()?) {
            if !hold {
                start_job(core, JOB)?;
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
    let Some(online) = core.services.providers.online.clone() else {
        return;
    };
    let mut pass = Pass::new(core, None, online);
    pass.left.clone_from(&state.left);
    core.identifying().handover.does(core, Doing::Asking);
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
    let online = core.services.providers.online.as_ref();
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
            // Nothing is outstanding while nobody is asked, whatever is found.
            if online.is_some() {
                let pending = checked.pending.iter();
                let pending = pending.map(|(id, evidence)| Ok((*id, evidence.hashes()?)));
                let pending: PendingEvidence = pending.collect::<Result<_, Error>>()?;
                let pending = Some((mark, Arc::new(pending)));
                let before =
                    std::mem::replace(&mut *lock(&core.identifying().pending), pending.clone());
                if before != pending {
                    core.lookup_hints().counted();
                    // No name is sent for a cover before its album was looked at here,
                    // also where there turns out to be nothing to identify it by.
                    core.artwork().wake();
                }
            }
            return Ok(Some((mark, checked.pending)));
        }
    }
}

/// Runs a claimed job to its end.
async fn run_job(core: &Arc<Core>, job: Job, shutdown: Arc<AtomicBool>, state: &mut State) {
    let Some(cancel) = cancel_of(core, job.id, shutdown).await else {
        return;
    };
    let mut unanswered = Vec::new();
    let end = match (cancel, core.services.providers.online.clone()) {
        (Err(failed), _) => End::Failed(failed.to_string()),
        // A run that had lookups on left it.
        (_, None) => End::Cancelled,
        (Ok(cancel), Some(online)) => {
            let pass = Pass::new(core, Some((job.id, cancel)), online);
            let Some((end, failed)) = carry(pass, state).await else {
                return;
            };
            warn_failures(&failed);
            let named = |(id, (album, Failed { step, error }))| {
                let why = format!("{album}: {error} ({step})");
                (ReleaseId::from(id).to_string(), "failed", why)
            };
            unanswered = failed.into_iter().map(named).collect();
            end
        }
    };
    let handover = &core.identifying().handover;
    handover.does_after_job(state.retry_at);
    finish(core, (job.id, job.public_id), end, unanswered).await;
}

/// Keep album names in the job detail. Only the service error goes in the log.
type Failures = BTreeMap<Id, (String, Failed)>;

fn warn_failures(failures: &Failures) {
    if let Some((_, Failed { step, error })) = failures.values().next() {
        warn!(failed = failures.len(), step, %error, "some albums could not be identified");
    }
}

/// Carries out a pass, and remembers what it left. Returns how it ended, and
/// the releases that a lookup failed for, or nothing as the server stops.
async fn carry(pass: Pass, state: &mut State) -> Option<(End, Failures)> {
    let mut deferred = None;
    let (end, failed) = match carried(pass.run()).await {
        (End::Stopping, None) => return None,
        (end, None) => (end, BTreeMap::new()),
        (end, Some(pass)) => {
            if matches!(end, End::Done) {
                deferred = pass.deferred.values().copied().min();
            }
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
    };
    let is_done = matches!(end, End::Done) && failed.is_empty();
    let retry = (!is_done).then(|| Instant::now() + RETRY_AFTER);
    state.retry_at = retry.into_iter().chain(deferred).min();
    Some((end, failed))
}

/// One go through the releases to identify: a job, or a retry of what one left.
struct Pass {
    running: Running,
    online: Online,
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
    failed: Failures,
    /// A search-only cooldown leaves other ways to identify albums available.
    deferred: BTreeMap<Id, Instant>,
    /// The decisions that are yet to be stored.
    batch: Arc<BTreeMap<Id, StoredDecision>>,
    /// When decisions were last stored, or this began.
    stored_at: Instant,
}

impl Pass {
    fn new(core: &Arc<Core>, job: Option<(i64, JobCancel)>, online: Online) -> Self {
        Self {
            running: Running {
                core: Arc::clone(core),
                job,
                progress: Progress::default(),
            },
            online,
            mark: None,
            wakes: 0,
            left: BTreeMap::new(),
            pending: BTreeMap::new(),
            failed: BTreeMap::new(),
            deferred: BTreeMap::new(),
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
        let mut unanswered = u32::from(self.running.job.is_none());
        loop {
            let (mark, mut pending) = self.read().await?;
            self.have_read(mark, &pending)?;
            pending.retain(|(id, _)| {
                !self.failed.contains_key(id)
                    && !self.batch.contains_key(id)
                    && !self.deferred.contains_key(id)
            });
            self.running.progress.total = Some(self.running.progress.done + pending.len() as i64);
            self.running.save_progress().await?;
            let mut current = true;
            for (release, evidence) in pending {
                current = self.wakes
                    == self
                        .running
                        .core
                        .identifying()
                        .wakes
                        .load(Ordering::Acquire)
                    && (!self.store_is_due() || self.store().await?);
                if !current {
                    break;
                }
                if let Some(stop) = self.running.is_stopped() {
                    return Err(stop);
                }
                if let Some(Some(until)) = self.online.blocked(&self.running.core) {
                    self.deferred.insert(release, until);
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
        *lock(&self.running.core.identifying().last_attempted) = Some(release);
        let mut said = Vec::new();
        let found = tokio::select! {
            // Looked at first, each time this goes on, so that nothing is
            // sent once it is to stop.
            biased;
            end = self.running.stopped() => Err(end),
            found = self.online.identify(evidence, unanswered, &mut said) => Ok(found),
        };
        // Whatever comes of it, it says who made the album too.
        let keep = |_: &Core, library: &LibraryStore| store(library, said);
        self.running.library(keep).await?;
        let found = found?;
        if let Some(stop) = self.running.is_stopped() {
            return Err(stop);
        }
        let mut end = Ok(());
        match found.map_err(|failed| End::Failed(failed.to_string()))? {
            Ok(decision) => {
                Arc::make_mut(&mut self.batch).insert(release, decision);
                self.pending.remove(&release);
                if self.running.job.is_none() && *unanswered == 0 {
                    end = Err(End::Answered);
                }
            }
            Err(Failed { step, error }) => {
                let key = self.online.releases.description().key;
                let now = Instant::now();
                let trouble = lock(&self.running.core.crediting().trouble);
                if trouble.hub_opens(now, key) != Some(now) {
                    end = Err(End::Failed(error.to_string()));
                } else if error.is_busy() {
                    // A search alone may have run out of quota before its first send.
                    let until = if error.is_held() {
                        error.retry_after().and_then(|wait| now.checked_add(wait))
                    } else {
                        trouble.provider_wait(now, key)
                    };
                    if let Some(until) = until {
                        self.deferred.insert(release, until);
                        return Ok(());
                    }
                }
                if error.is_held() {
                    return Err(End::Failed(error.to_string()));
                }
                debug!(release = %release, step, %error, "a release was not identified");
                let album = evidence.album.names.first().map_or("", String::as_str);
                self.running.progress.failed += 1;
                self.failed
                    .insert(release, (album.to_owned(), Failed { step, error }));
            }
        }
        self.running.progress.done += 1;
        self.running.save_progress().await?;
        end
    }

    /// Checks the library, once no scan runs and the catalog shows it all.
    async fn read(&mut self) -> Result<(Mark, Pending), End> {
        loop {
            self.wakes = self
                .running
                .core
                .identifying()
                .wakes
                .load(Ordering::Acquire);
            if let Some(read) = self.check().await? {
                return Ok(read);
            }
            tokio::select! {
                biased;
                end = self.running.stopped() => return Err(end),
                () = tokio::time::sleep(LOOK_EVERY) => {}
            }
        }
    }

    async fn check(&self) -> Result<Option<(Mark, Pending)>, End> {
        let policy = Arc::clone(&self.online.policy);
        self.running
            .library(move |core, library| check_library(core, library, &policy))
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
        if self.running.job.is_none() {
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
            if !self.running.library(store).await? {
                return Ok(false);
            }
            self.batch = Arc::default();
        }
        self.stored_at = Instant::now();
        Ok(true)
    }
}

#[cfg(all(test, feature = "musicbrainz"))]
pub(crate) mod tests;
