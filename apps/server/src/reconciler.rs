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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_engine::identification::Policy;
use ritornel_engine::{Error, LibraryStore};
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

mod attempts;
mod availability;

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

/// What is done for a stage.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doing {
    /// It waits for something to change.
    #[default]
    Nothing,
    Asking,
    /// It asks again by itself then.
    WaitingUntil(Instant),
}

/// What the loop shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Reconciler {
    /// How often each stage was woken.
    wakes: watch::Sender<BTreeMap<Stage, u64>>,
    /// The last catalog that a commit showed.
    catalog: AtomicI64,
    doing: Mutex<BTreeMap<Stage, Doing>>,
    /// Who may be asked now.
    pub(crate) availability: Mutex<Availability>,
    /// What failed.
    pub(crate) attempts: Attempts,
    pub(crate) identifying: Identifying,
    pub(crate) crediting: Crediting,
    pub(crate) artwork: Artwork,
}

impl Reconciler {
    /// Has what is needed of a stage worked out again.
    pub(crate) fn wake(&self, stage: Stage) {
        self.wakes
            .send_modify(|wakes| *wakes.entry(stage).or_default() += 1);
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

    pub(crate) fn doing(&self, stage: Stage) -> Doing {
        lock(&self.doing).get(&stage).copied().unwrap_or_default()
    }

    /// Notes what is done for a stage from now on, and tells clients of a change.
    pub(crate) fn does(&self, core: &Core, stage: Stage, doing: Doing) {
        let before = lock(&self.doing).insert(stage, doing);
        if before.unwrap_or_default() != doing {
            core.lookups_changed();
        }
    }
}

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
}

impl Plan {
    pub(crate) fn push(&mut self, service: &str, task: Task) {
        let lane = self.ready.entry(service.to_owned()).or_default();
        lane.push_back(task);
    }

    /// The same for a stage that is planned again after each task, so that no more than the
    /// first of a lane is ever carried out.
    pub(crate) fn push_first(&mut self, service: &str, task: impl FnOnce() -> Task) {
        if !self.ready.contains_key(service) {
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
            ..Self::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.ready.values().all(VecDeque::is_empty)
    }

    fn again(&self) -> Option<Instant> {
        self.asks_at.into_iter().chain(self.looks_at).min()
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
    let planned = core.run_in_flight(move |core| match stage {
        Stage::Identification => identifying::plan(core, &policy),
        Stage::Credits => crediting::plan(core),
        Stage::Artwork => artwork::plan(core),
    });
    match planned.await {
        Some(Ok(plan)) => plan,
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
    // Until when no album is looked up, whatever wakes the stage, as what is found cannot be
    // kept.
    let mut held_until: Option<Instant> = None;
    while !*stop.borrow() {
        // A listener who looks at pictures goes first.
        let is_looking = *looks.borrow_and_update() > 0;
        let woken = wakes.borrow_and_update().clone();
        for stage in Stage::ALL {
            let is_planned = seen.get(&stage) == Some(&woken.get(&stage).copied());
            let again = plans.get(&stage).and_then(Plan::again);
            if !is_planned || again.is_some_and(|at| at <= Instant::now()) {
                seen.insert(stage, woken.get(&stage).copied());
                let mut plan = plan(&core, &policy, stage).await;
                held_until = held_until.filter(|at| *at > Instant::now());
                if let Some(at) = held_until.filter(|_| stage == Stage::Identification) {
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
                if held_until.is_none() {
                    warn!(%error, "what albums were identified as could not be stored yet");
                }
                *plan = Plan::held_until(*held_until.get_or_insert_with(in_an_hour));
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
            let is_busy = lanes.values().any(|(of, _)| *of == stage) || !plan.is_empty();
            let doing = match plan.asks_at {
                _ if is_busy || stage == Stage::Artwork && is_looking => Doing::Asking,
                Some(at) => Doing::WaitingUntil(at),
                None => Doing::Nothing,
            };
            reconciler.does(&core, stage, doing);
        }
        let again = plans.values().filter_map(Plan::again);
        let again = again.chain(core.identifying().stores_at(false)).min();
        tokio::select! {
            biased;
            () = stopped(&mut stop) => break,
            Some(ended) = running.join_next_with_id() => {
                let (id, done) = match ended {
                    Ok((id, done)) => (id, done.map_err(|error| error.to_string())),
                    Err(panicked) => (panicked.id(), Err(panicked.to_string())),
                };
                let Some((stage, service)) = lanes.remove(&id) else { continue };
                match done {
                    Ok(true) => reconciler.wake(stage),
                    Ok(false) => {}
                    Err(why) => {
                        error!(?stage, service, error = %why, "a lookup could not be carried out");
                        let at = match stage {
                            Stage::Identification => *held_until.get_or_insert_with(in_an_hour),
                            Stage::Credits | Stage::Artwork => in_an_hour(),
                        };
                        plans.insert(stage, Plan::held_until(at));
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
