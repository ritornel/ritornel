//! Has online services asked for all that the library still needs of them: which
//! album a release is, who made it, and pictures. See "The reconciler" in
//! docs/internals/plugins.md.
//!
//! One loop does it all. What is needed is worked out again from the library, the
//! settings and what failed last each time any of it changes, so nothing is queued
//! that a restart could lose. Each service has a lane for each stage, which does one
//! thing after another, so that one that is slow keeps no other waiting. Each looks
//! once more whether its need still stands before it asks, and before it stores what
//! came of it.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ritornel_engine::identification::Policy;
use ritornel_engine::{Error, LibraryStore, reconciliation};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{error, warn};

use crate::artwork::{self, Artwork};
use crate::crediting::{self, Crediting};
use crate::dispatch::{Core, lock, stopped};
use crate::identifying::{self, Identifying};
pub(crate) use attempts::Attempts;
pub(crate) use availability::Availability;
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
pub(crate) use availability::note_answer;
pub(crate) use focus::Focuses;

mod attempts;
mod availability;
mod focus;

/// How long it is until something is asked for again that failed. The client has tried
/// a few times by then, so it is an outage or a lost connection, which last from
/// minutes to hours.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// What services are asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Stage {
    Identification,
    Credits,
    Artwork,
}

impl Stage {
    pub(crate) const ALL: [Self; 3] = [Self::Identification, Self::Credits, Self::Artwork];
}

/// What the loop shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Reconciler {
    /// How often each stage was woken.
    wakes: watch::Sender<BTreeMap<Stage, u64>>,
    #[cfg(all(test, feature = "musicbrainz"))]
    pub(crate) waiting: watch::Sender<Option<Waiting>>,
    /// The stages that something has changed for that nobody waits for.
    late: Mutex<BTreeSet<Stage>>,
    /// The last catalog that a commit showed.
    catalog: AtomicI64,
    /// Who may be asked now.
    pub(crate) availability: Mutex<Availability>,
    /// What failed.
    pub(crate) attempts: Attempts,
    /// What goes first.
    pub(crate) focuses: Focuses,
    pub(crate) identifying: Identifying,
    pub(crate) crediting: Crediting,
    pub(crate) artwork: Artwork,
}

/// What the loop is waiting for. The receivers retain the versions it planned against.
#[cfg(all(test, feature = "musicbrainz"))]
#[derive(Debug)]
pub(crate) struct Waiting {
    pub(crate) wakes: watch::Receiver<BTreeMap<Stage, u64>>,
    pub(crate) looks: watch::Receiver<usize>,
    pub(crate) again: Option<Instant>,
    pub(crate) idle: bool,
}

impl Reconciler {
    /// Has what is needed of a stage worked out again.
    pub(crate) fn wake(&self, stage: Stage) {
        self.wakes
            .send_modify(|wakes| *wakes.entry(stage).or_default() += 1);
    }

    /// The same for what nobody waits for. Unless something that somebody waits for is
    /// planned, it may take a while ([`PLANS_REST`]).
    pub(crate) fn wake_later(&self, stage: Stage) {
        lock(&self.late).insert(stage);
        self.wakes.send_modify(|_| {});
    }

    fn is_late(&self, stage: Stage) -> bool {
        lock(&self.late).contains(&stage)
    }

    /// Whether a plan is owed that may take a while.
    #[cfg(all(test, feature = "musicbrainz"))]
    pub(crate) fn is_any_late(&self) -> bool {
        !lock(&self.late).is_empty()
    }

    pub(crate) fn wake_all(&self) {
        Stage::ALL.into_iter().for_each(|stage| self.wake(stage));
    }

    /// Says which catalog a commit to the library left.
    pub(crate) fn committed(&self, catalog: i64) {
        if self.catalog.swap(catalog, Ordering::AcqRel) != catalog {
            self.wake(Stage::Identification);
        }
    }

    /// Resolves once any stage is woken.
    pub(crate) fn woken(&self) -> watch::Receiver<BTreeMap<Stage, u64>> {
        self.wakes.subscribe()
    }
}

/// How long a stage goes by what was planned, in times of what planning it took. So a look
/// at a whole library for each thing that is found takes a small part of the time at most,
/// and a small library waits for milliseconds.
const PLANS_REST: u32 = 20;

/// How much a lane holds at most. A service that is through with it sooner has nothing to do
/// until the next plan, which has what is left.
const MOST_AHEAD: usize = 64;

/// After how long pictures are planned again at the latest once a search had nothing to do.
/// Mostly whatever changed has them planned sooner. But an answer that is too old by now
/// tells nobody.
const NOTHING_DONE: Duration = Duration::from_secs(60);

fn in_an_hour() -> Instant {
    Instant::now() + RETRY_AFTER
}

/// Something to do in one lane.
#[derive(Debug)]
pub(crate) enum Task {
    Identify(Box<identifying::Release>),
    Credit(Box<crediting::Album>),
    Picture(Box<artwork::Search>),
}

/// What there is to do for a stage.
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// What can be asked for now of each service, by its key, in order.
    pub(crate) ready: BTreeMap<String, VecDeque<Task>>,
    /// When something is asked next that may not be now.
    pub(crate) asks_at: Option<Instant>,
    /// When to look again besides, though nothing changes.
    pub(crate) looks_at: Option<Instant>,
    /// Whether any of it is for what somebody has on screen or picked.
    pub(crate) is_awaited: bool,
    /// Until when it stands though something has changed that nobody waits for.
    stands_until: Option<Instant>,
}

impl Plan {
    pub(crate) fn push(&mut self, service: &str, task: Task) {
        let lane = self.ready.entry(service.to_owned()).or_default();
        lane.push_back(task);
    }

    /// The same for no more than a lane holds ([`MOST_AHEAD`]). The next plan has the rest.
    pub(crate) fn push_first(&mut self, service: &str, task: impl FnOnce() -> Task) {
        if self.ready.get(service).map_or(0, VecDeque::len) < MOST_AHEAD {
            self.push(service, task());
        }
    }

    pub(crate) fn waits_until(&mut self, at: Instant) {
        self.asks_at = Some(self.asks_at.map_or(at, |of| of.min(at)));
    }

    /// Nothing before an hour is over, as the library could not be read.
    fn on_hold() -> Self {
        Self::held_until(in_an_hour())
    }

    fn held_until(at: Instant) -> Self {
        Self {
            asks_at: Some(at),
            stands_until: Some(at),
            ..Self::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.ready.values().all(VecDeque::is_empty)
    }

    fn again(&self, is_late: bool) -> Option<Instant> {
        let late = is_late.then(|| self.stands_until.unwrap_or_else(Instant::now));
        self.asks_at
            .into_iter()
            .chain(self.looks_at)
            .chain(late)
            .min()
    }
}

/// Runs `work` on the library, off the async workers. `None` once the server is
/// stopping.
pub(crate) async fn on_library<T: Send + 'static>(
    core: &Arc<Core>,
    work: impl FnOnce(&Core, &LibraryStore) -> Result<T, Error> + Send + 'static,
) -> Result<Option<T>, Error> {
    let done = core.run_in_flight(move |core| core.with_library(|_, library| work(core, library)));
    done.await.flatten().transpose()
}

/// Works out what there is to do for a stage.
async fn plan(core: &Arc<Core>, policy: &Arc<Policy>, stage: Stage) -> Plan {
    let policy = Arc::clone(policy);
    let began = Instant::now();
    let planned = core.run_in_flight(move |core| {
        let focuses = &core.reconciler().focuses;
        let resolved = core.with_library(|_, library| focuses.resolve(library));
        resolved.transpose()?;
        match stage {
            Stage::Identification => identifying::plan(core, &policy),
            Stage::Credits => crediting::plan(core),
            Stage::Artwork => artwork::plan(core),
        }
    });
    match planned.await {
        Some(Ok(plan)) => Plan {
            stands_until: (!plan.is_awaited).then(|| Instant::now() + began.elapsed() * PLANS_REST),
            ..plan
        },
        Some(Err(error)) => {
            warn!(?stage, %error, "what is to be looked up cannot be told now");
            Plan::on_hold()
        }
        // It panicked, or the server is stopping.
        None => Plan::on_hold(),
    }
}

/// Carries a task out. Says whether what is needed of its stage is another by now.
async fn carry(core: Arc<Core>, task: Task) -> Result<bool, Error> {
    match task {
        Task::Identify(release) => identifying::carry(&core, *release).await,
        Task::Credit(album) => crediting::carry(&core, *album).await,
        Task::Picture(search) => artwork::carry(&core, *search).await,
    }
}

/// How often artists and albums are joined by their matches while more of those are on
/// their way.
const JOIN_EVERY: Duration = Duration::from_secs(30);

/// Has the catalog show what the matches say of artists and albums. A scan ends with
/// other files, so nothing is joined while one runs.
async fn join(core: &Arc<Core>, policy: &Arc<Policy>) {
    let policy = Arc::clone(policy);
    let done = core.run_in_flight(move |core| {
        core.with_library(|server, library| -> Result<bool, Error> {
            // No scan is claimed until this is written, as for an answer.
            let answering = core.answering.lock();
            let _answering = answering.unwrap_or_else(PoisonError::into_inner);
            Ok(!server.running("scan")? && reconciliation::reconcile(library, &policy)?)
        })
    });
    // One that a stop ended is left to the next start.
    if let Some(Some(Err(error))) = done.await
        && !matches!(error, Error::WriterStopped)
    {
        warn!(%error, "artists and albums could not be joined by their matches");
    }
}

/// One service, asked for one stage.
type Lane = (Stage, String);

/// Runs until the server stops. `policy` says which decisions stand, also where no
/// service can be asked.
pub(crate) async fn run(core: Arc<Core>, policy: Arc<Policy>) {
    let reconciler = core.reconciler();
    let mut stop = core.shutdown_signal();
    let mut wakes = reconciler.woken();
    let mut looks = core.artwork().looks();
    let mut seen = BTreeMap::new();
    let mut plans: BTreeMap<Stage, Plan> = BTreeMap::new();
    let mut running = JoinSet::new();
    let mut lanes: HashMap<tokio::task::Id, Lane> = HashMap::new();
    let mut joins_at = Instant::now();
    while !*stop.borrow() {
        #[cfg(all(test, feature = "musicbrainz"))]
        reconciler.waiting.send_replace(None);
        // A listener who looks at pictures goes first.
        let is_looking = *looks.borrow_and_update() > 0;
        let woken = wakes.borrow_and_update().clone();
        for stage in Stage::ALL {
            let is_planned = seen.get(&stage) == Some(&woken.get(&stage).copied());
            let is_late = reconciler.is_late(stage);
            let again = plans.get(&stage).and_then(|plan| plan.again(is_late));
            if !is_planned || again.is_some_and(|at| at <= Instant::now()) {
                seen.insert(stage, woken.get(&stage).copied());
                lock(&reconciler.late).remove(&stage);
                let mut plan = plan(&core, &policy, stage).await;
                if stage == Stage::Identification
                    && let Some(at) = core.identifying().held_until()
                {
                    plan = Plan::held_until(at);
                }
                plans.insert(stage, plan);
            }
        }
        for (&stage, plan) in &mut plans {
            let is_idle = plan.is_empty() && !lanes.values().any(|(of, _)| *of == stage);
            // What was decided is not kept back once nothing more is on its way. While a scan
            // runs more may be, and the library is seldom as it was checked.
            let stores_at = core.identifying().stores_at(is_idle && !core.is_scanning());
            if stage == Stage::Identification
                && stores_at.is_some_and(|at| at <= Instant::now())
                && let Err(error) = identifying::store_decided(&core).await
            {
                let (at, is_new) = core.identifying().hold();
                if is_new {
                    warn!(%error, "what albums were identified as could not be stored yet");
                }
                *plan = Plan::held_until(at);
            }
            for (service, tasks) in &mut plan.ready {
                let lane = (stage, service.clone());
                let waits = stage == Stage::Artwork && is_looking;
                if waits || lanes.values().any(|of| *of == lane) {
                    continue;
                }
                if let Some(task) = tasks.pop_front() {
                    let task = running.spawn(carry(Arc::clone(&core), task));
                    lanes.insert(task.id(), lane);
                }
            }
        }
        let is_matching = [Stage::Identification, Stage::Credits].iter().any(|stage| {
            let has_more = plans.get(stage).is_some_and(|plan| !plan.is_empty());
            has_more || lanes.values().any(|(of, _)| of == stage)
        });
        if !is_matching || joins_at <= Instant::now() {
            join(&core, &policy).await;
            joins_at = Instant::now() + JOIN_EVERY;
        }
        let again = plans.iter();
        let again = again.filter_map(|(stage, plan)| plan.again(reconciler.is_late(*stage)));
        let again = again.chain(core.identifying().stores_at(false));
        let again = again.chain(is_matching.then_some(joins_at)).min();
        // Tests can advance time once the deadline is fixed. Even if select! yields
        // before polling the timer, sleep_until still uses that absolute deadline.
        #[cfg(all(test, feature = "musicbrainz"))]
        reconciler.waiting.send_replace(Some(Waiting {
            wakes: wakes.clone(),
            looks: looks.clone(),
            again,
            idle: running.is_empty(),
        }));
        tokio::select! {
            biased;
            () = stopped(&mut stop) => break,
            Some(ended) = running.join_next_with_id() => {
                // All that ended while a plan was made, so that no lane waits for another plan.
                let others = std::iter::from_fn(|| running.try_join_next_with_id());
                for ended in std::iter::once(ended).chain(others) {
                    let (id, done) = match ended {
                        Ok((id, done)) => (id, done.map_err(|error| error.to_string())),
                        Err(panicked) => (panicked.id(), Err(panicked.to_string())),
                    };
                    let Some((stage, service)) = lanes.remove(&id) else { continue };
                    match done {
                        // The lanes go on with what is planned.
                        Ok(true) if stage == Stage::Artwork => reconciler.wake_later(stage),
                        Ok(true) => reconciler.wake(stage),
                        Ok(false) if stage == Stage::Artwork => {
                            let plan = plans.entry(stage).or_default();
                            plan.waits_until(Instant::now() + NOTHING_DONE);
                        }
                        Ok(false) => {}
                        Err(why) => {
                            error!(
                                ?stage, service, error = %why,
                                "a lookup could not be carried out"
                            );
                            let at = match stage {
                                Stage::Identification => core.identifying().hold().0,
                                Stage::Credits | Stage::Artwork => in_an_hour(),
                            };
                            plans.insert(stage, Plan::held_until(at));
                        }
                    }
                }
            }
            _ = wakes.changed() => {}
            _ = looks.changed() => {}
            () = tokio::time::sleep_until(again.unwrap_or_else(Instant::now)),
                if again.is_some() => {}
        }
    }
    // Each ends by itself, as nothing more is sent.
    while running.join_next().await.is_some() {}
    if let Err(error) = identifying::store_decided(&core).await {
        warn!(%error, "what albums were identified as could not be stored");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn plan_stands_for_a_while_unless_somebody_waits() {
        let now = Instant::now();
        let later = now + Duration::from_secs(10);
        let plan = |stands_until| Plan {
            stands_until,
            ..Plan::default()
        };
        assert_eq!(plan(Some(later)).again(false), None);
        assert_eq!(plan(Some(later)).again(true), Some(later));
        assert_eq!(plan(None).again(true), Some(now));
    }

    #[test]
    fn shutdown_leaves_a_look_to_the_next_start() {
        let policy = Policy::shipped().unwrap();
        for stops in [false, true] {
            let (core, _scratch) = crate::testing::core();
            crate::testing::create_library(&core);
            if stops {
                core.begin_shutdown();
            }
            let look = |_: &_, library: &_| reconciliation::reconcile(library, &policy);
            let is_stopped = matches!(core.with_library(look), Some(Err(Error::WriterStopped)));
            assert_eq!(is_stopped, stops);
        }
    }
}
