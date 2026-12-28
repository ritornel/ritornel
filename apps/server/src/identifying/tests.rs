//! The identification of an invented library, against a fake MusicBrainz.

use std::collections::HashSet;
use std::path::Path;

use ritornel_contract::{CommandId, Frame, Request, RequestId, Topic};
use ritornel_engine::identification::{DecisionOutcome, Identifiable};
use ritornel_engine::{Job, JobState, OsEntropy, ScanSettings, SystemClock};
use ritornel_musicbrainz::MusicBrainz;
use ritornel_musicbrainz::fake::FakeMusicBrainz;
use ritornel_source::{BoxFuture, CloseReleases, DiscRelease, Priority};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::*;
use crate::data_dir::DataDir;
use crate::dispatch::corrections::tests::{
    DISC, aiff, fitting_reply, scanned_with, write_disc_as, write_disc_of,
};
use crate::dispatch::{CoreServices, OpenedStores};
use crate::jobs::Worker;
use crate::providers::{catalogue, services_over};
use crate::reconciler::{RETRY_AFTER, run};
use crate::session::{Session, SessionGrant};
use crate::testing::Scratch;

const ALBUM: &str = "Tin Weather";
const ASK: &str = "file_identifier.outcome = \"ask\"\ndisc_id.outcome = \"ask\"";

mod by_hand;
mod candidates;
mod status;

/// How long a test waits for what it checks.
const WAIT: Duration = Duration::from_secs(60);

/// A hub whose music is identified against `fake`.
struct Rig {
    core: Arc<Core>,
    session: Arc<Session>,
    scratch: Scratch,
    fake: FakeMusicBrainz,
    /// What of the shipped policy is changed for it.
    overrides: String,
    running: Option<(Worker, JoinHandle<()>)>,
    boots: u8,
}

/// The policy as shipped with `overrides`, and without a search by name unless
/// they say something of it.
pub(crate) fn policy(overrides: &str) -> Arc<Policy> {
    let policy = searching(overrides);
    Arc::new(Policy::effective(&policy.parse().unwrap()).unwrap())
}

fn searching(overrides: &str) -> String {
    let off = if overrides.contains("search.") {
        ""
    } else {
        "search.on = false\n"
    };
    format!("{off}{overrides}")
}

fn services(fake: &FakeMusicBrainz, overrides: &str) -> CoreServices {
    let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
    let (catalogue, online) = services_over(musicbrainz, policy(overrides));
    CoreServices {
        providers: crate::providers::Providers {
            catalogue: Some(catalogue),
            online: Some(online),
            ..Default::default()
        },
        ..CoreServices::default()
    }
}

/// What sends every request to `fake`, in `config.toml`.
pub(crate) fn at(fake: &FakeMusicBrainz) -> String {
    format!(
        "[musicbrainz]\nurl = \"{}\"\npace_ms = 0\n",
        fake.base_url()
    )
}

/// Writes an album of three files that names this release at MusicBrainz.
pub(crate) fn write_tagged(music: &Path, album: &str, release: &str) {
    write_tagged_by(music, album, release, "Fern Depot");
}

pub(crate) fn write_tagged_by(music: &Path, album: &str, release: &str, artist: &str) {
    let folder = music.join(album);
    std::fs::create_dir_all(&folder).unwrap();
    let id = format!("MusicBrainz Album Id\0{release}");
    for number in 1..=3 {
        let track = number.to_string();
        let tags = [
            ("TIT2", "A Song"),
            ("TPE1", artist),
            ("TALB", album),
            ("TRCK", track.as_str()),
            ("TXXX", &id),
        ];
        let seed = album.bytes().map(u32::from).sum::<u32>() * 10 + number;
        let file = folder.join(format!("{number}.aiff"));
        std::fs::write(file, aiff(70 + 5 * number, seed, &tags)).unwrap();
    }
}

pub(crate) fn release_id(number: u32) -> String {
    format!("00000000-0000-4000-8000-{number:012}")
}

impl Rig {
    /// The invented disc and its log, scanned, with lookups on and nothing
    /// running yet.
    fn new(policy: &str) -> Self {
        Self::with(policy, |music| write_disc_as(&music.join(ALBUM), ALBUM))
    }

    fn with(overrides: &str, write: impl FnOnce(&Path)) -> Self {
        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 200, &fitting_reply().to_string());
        let scratch = Scratch::new();
        write(&scratch.path().join("music"));
        let services = services(&fake, overrides);
        let (core, scratch, session) = scanned_with(scratch, services, Arc::new(SystemClock));
        Self {
            core,
            session,
            scratch,
            fake,
            overrides: overrides.to_owned(),
            running: None,
            boots: 0,
        }
    }

    /// Runs the worker and the task, as a server does.
    fn start(&mut self) {
        self.boots += 1;
        let boot = Id::from_bytes([self.boots; 16]);
        self.core
            .with_stores(|stores| stores.server().requeue_jobs_of_other_runs(boot).unwrap());
        let worker = Worker::start(Arc::clone(&self.core), boot, ScanSettings::default());
        let task = tokio::spawn(run(Arc::clone(&self.core), policy(&self.overrides)));
        self.running = Some((worker.unwrap(), task));
    }

    fn started(policy: &str) -> Self {
        let mut rig = Self::new(policy);
        rig.start();
        rig
    }

    /// Ends the run where it is, with nothing written about it, as a crash
    /// does. The databases are opened again, by a core that is not started.
    async fn crash(&mut self) {
        self.crash_to(&self.overrides.clone(), true).await;
    }

    /// The same, to a server with this policy and with lookups on or off.
    async fn crash_to(&mut self, overrides: &str, lookups: bool) {
        self.overrides = overrides.to_owned();
        let mut services = services(&self.fake, overrides);
        if !lookups {
            services.providers.enabled.value = false;
            services.providers.online = None;
        }
        if let Some((worker, task)) = self.running.take() {
            task.abort();
            let _ = task.await;
            // The task is gone, and the job's own with it.
            self.core.wait_in_flight().await;
            worker.stop();
        }
        (self.core, self.session) = reopened(&self.core, &self.scratch, services);
    }

    /// Starts it again with lookups on or off.
    async fn restart(&mut self, lookups: bool) {
        self.crash_to(&self.overrides.clone(), lookups).await;
        self.start();
    }

    fn read(&self) -> Identifiable {
        let read = self
            .core
            .with_library(|_, library| library.identifiable().unwrap());
        read.flatten().expect("the catalog shows every change")
    }

    /// What is decided, by the album's name in the files.
    fn stored(&self) -> BTreeMap<String, StoredDecision> {
        let mut read = self.read();
        let named = read.releases.into_iter().filter_map(|(id, evidence)| {
            let decision = read.decisions.remove(&id)?;
            Some((evidence.album.names[0].clone(), decision))
        });
        named.collect()
    }

    fn only(&self) -> StoredDecision {
        let mut stored = self.stored();
        assert_eq!(stored.len(), 1, "{stored:?}");
        stored.pop_first().unwrap().1
    }

    /// Changes the library as nothing of the server's would.
    fn tamper(&self, sql: &str) {
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        db.execute_batch(sql).unwrap();
    }

    /// Has the library looked at once more, and waits until nothing is left to do.
    async fn look_again(&self) {
        self.core.reconciler().wake(Stage::Identification);
        self.settled().await;
    }

    /// The jobs that there are for what is looked up by itself, of which none may be.
    fn lookup_jobs(&self) -> Vec<Job> {
        let jobs = self
            .core
            .with_stores(|stores| stores.server().jobs(100).unwrap());
        let mut jobs = jobs.unwrap();
        jobs.retain(|job| job.kind != "scan");
        jobs
    }

    /// Waits until all is identified that can be now.
    async fn settled(&self) {
        idle(&self.core).await;
        assert_eq!(self.lookup_jobs(), []);
    }

    /// When something is asked again by itself.
    fn waits_until(&self) -> Option<Instant> {
        let held = self.core.identifying().held_until();
        held.or_else(|| {
            self.coverage("identification")["earliestRetryAtMs"]
                .as_i64()
                .map(at_ms)
        })
    }

    /// What `library.coverage` says of one measure.
    fn coverage(&self, measure: &str) -> Value {
        crate::testing::measure(&self.call("library.coverage", json!({})), measure)
    }

    /// The paths that were asked about, in order.
    fn asked(&self) -> Vec<String> {
        let seen = self.fake.seen().into_iter();
        seen.map(|seen| {
            let path = seen.path.trim_start_matches("/ws/2/");
            path.split('?').next().unwrap().to_owned()
        })
        .collect()
    }

    async fn asked_times(&self, times: usize) {
        until(&format!("asked {times} times"), || {
            self.fake.seen().len() >= times
        })
        .await;
    }

    fn call(&self, method: &str, params: Value) -> Value {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = self.core.dispatch(&self.session, request) else {
            panic!("a request gets a response");
        };
        response.outcome.unwrap()
    }

    /// Has the running worker scan the folder again, to its end.
    async fn rescan(&self) {
        rescan(&self.core, |method, params| self.call(method, params)).await;
    }

    fn folder(&self) -> std::path::PathBuf {
        self.scratch.path().join("music").join(ALBUM)
    }

    async fn stop(self) {
        self.stop_keeping().await;
    }

    /// Stops it, and gives back the folder it ran in.
    async fn stop_keeping(mut self) -> Scratch {
        self.core.begin_shutdown();
        let (worker, task) = self.running.take().unwrap();
        task.await.unwrap();
        tokio::task::spawn_blocking(move || worker.stop())
            .await
            .unwrap();
        self.scratch
    }
}

/// Has the running worker of this core scan its only folder again, to its end.
pub(crate) async fn rescan(core: &Core, call: impl Fn(&str, Value) -> Value) {
    let sources = call("sources.list", json!({}));
    let command = CommandId::from(ritornel_engine::new_id(1, &OsEntropy).unwrap());
    let params = json!({"commandId": command, "sourceId": sources["sources"][0]["sourceId"]});
    let started = call("library.scan", params);
    let job = started["job"]["jobId"].as_str().unwrap();
    let id: ritornel_contract::JobId = job.parse().unwrap();
    until("scanned", || {
        let job = core.with_stores(|stores| stores.server().job(id.into()).unwrap());
        let job = job.flatten().unwrap();
        assert_ne!(job.state, JobState::Failed, "{:?}", job.error);
        job.state == JobState::Succeeded && !core.is_scanning()
    })
    .await;
}

/// Opens the databases of a core that has ended again, for one that is yet to
/// run anything.
pub(crate) fn reopened(
    core: &Core,
    scratch: &Scratch,
    services: CoreServices,
) -> (Arc<Core>, Arc<Session>) {
    let path = scratch.path().join("data");
    let dir = DataDir::prepare(path).unwrap();
    let server = core.with_stores(|stores| stores.server_handle()).unwrap();
    let identity = server.identity().unwrap().unwrap();
    let library = ritornel_engine::LibraryStore::open(
        &dir.library_db(),
        identity.server_id,
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    );
    let (_, verifier) = crate::credential::ensure(&server, &dir.credential(), None).unwrap();
    let core = Core::new(
        OpenedStores::new(server, Some(library.unwrap())),
        &identity,
        &dir,
        verifier,
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        services,
    )
    .unwrap();
    let session = core.open_session(SessionGrant::OWNER).unwrap();
    session.greet();
    (core, session)
}

/// Waits until nothing is asked for a stage, nor about to be.
pub(crate) async fn idle(core: &Arc<Core>) {
    let is_quiet = || {
        let looked = *core.in_flight_rx().borrow();
        let is_stored = core.identifying().stores_at(true).is_none()
            || lock(&core.identifying().decided).retry_at.is_some()
            || core.is_scanning();
        looked == 0 && is_stored && core.providers().gates().values().all(|gate| gate.is_idle())
    };
    let mut looks = 0;
    // The first look has it take up what it was woken for.
    while looks < 2 {
        until("idle", is_quiet).await;
        pass_time(core, Duration::ZERO).await;
        looks = if is_quiet() { looks + 1 } else { 0 };
    }
}

/// When it is this time by the clock of the machine, by that of the timers.
fn at_ms(at_ms: i64) -> Instant {
    let ahead = at_ms - ritornel_engine::Clock::now_ms(&SystemClock);
    Instant::now() + Duration::from_millis(ahead.max(0).unsigned_abs())
}

/// Lets `time` pass while the reconciler waits and nothing is under way.
pub(crate) async fn pass_time(core: &Core, time: Duration) {
    let looked = core.in_flight_rx();
    until("rested", || *looked.borrow() == 0).await;
    tokio::time::pause();
    // sleep: on the paused clock, which passes only once the reconciler waits for its next
    // turn, so that it has looked at all it was woken for.
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::advance(time).await;
    // sleep: the same, so that what the time has woken has begun.
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::resume();
}

/// Looks until `done`, and says what never happened.
pub(crate) async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + WAIT;
    while !done() {
        assert!(std::time::Instant::now() < deadline, "never {what}");
        // sleep: the stores and the fake send no event.
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn edition(decision: &StoredDecision) -> &str {
    let matched = decision.matched.as_ref().unwrap();
    &matched.edition.as_ref().unwrap().value
}

/// Albums 1 to `count`, each tagged with a release of its own.
fn write_all_tagged(music: &Path, count: u32) {
    for number in 1..=count {
        write_tagged(music, &format!("Album {number}"), &release_id(number));
    }
}

#[tokio::test]
async fn match_is_attached_as_shipped() {
    let rig = Rig::started("");
    rig.settled().await;
    let decision = rig.only();
    assert_eq!(decision.outcome, DecisionOutcome::Attached);
    assert_eq!(
        (decision.step.as_deref(), &decision.reason),
        (Some("disc_id"), &None)
    );
    assert_eq!(edition(&decision), "00000000-0000-4000-8000-0000000000c1");
    let album = decision.matched.unwrap().album.unwrap();
    assert_eq!(album.scheme, "musicbrainz:release-group");
    rig.stop().await;
}

#[tokio::test]
async fn policy_that_only_asks_suggests() {
    let rig = Rig::started(ASK);
    rig.settled().await;
    assert_eq!(rig.only().outcome, DecisionOutcome::Suggested);
    rig.stop().await;
}

#[tokio::test]
async fn tie_and_nothing_are_not_asked_about_again() {
    let mut tie = fitting_reply();
    let mut other = tie["releases"][0].clone();
    other["id"] = json!("00000000-0000-4000-8000-0000000000c3");
    other["release-group"]["id"] = json!("00000000-0000-4000-8000-0000000000b2");
    tie["releases"].as_array_mut().unwrap().push(other);
    let none = json!({"releases": [], "release-count": 0, "release-offset": 0});
    for (disc, outcome, reason) in [
        (tie, DecisionOutcome::Tie, None),
        (json!(null), DecisionOutcome::Nothing, Some("no_candidate")),
    ] {
        let mut rig = Rig::new("");
        if disc.is_null() {
            rig.fake.reply(DISC, 404, r#"{"error":"Not Found"}"#);
            rig.fake.reply("-", 200, &none.to_string());
        } else {
            rig.fake.reply(DISC, 200, &disc.to_string());
        }
        rig.start();
        rig.settled().await;
        let decision = rig.only();
        assert_eq!(
            (decision.outcome, decision.reason.as_deref()),
            (outcome, reason)
        );
        if outcome == DecisionOutcome::Tie {
            let list = rig.call("identification.list", json!({}));
            let id = &list["identifications"][0]["releaseId"];
            let compare = rig.call("identification.compare", json!({"releaseId":id}));
            let candidates = compare["comparisons"].as_array().unwrap();
            assert_eq!(candidates.len(), 2);
            assert!(
                candidates
                    .iter()
                    .all(|of| of["rows"].as_array().unwrap().len() == 3)
            );
        }
        let asked = rig.asked();
        // Nor by the next run of the server, which looks at it all again.
        rig.crash().await;
        rig.start();
        rig.look_again().await;
        assert_eq!(rig.asked(), asked);
        rig.stop().await;
    }
}

#[tokio::test]
async fn nothing_is_asked_with_lookups_off() {
    let mut rig = Rig::new("");
    rig.restart(false).await;
    rig.rescan().await;
    rig.look_again().await;
    assert!(rig.asked().is_empty());
    rig.restart(true).await;
    rig.settled().await;
    assert_eq!(rig.asked().len(), 1);
    rig.stop().await;
}

#[tokio::test]
async fn upgrade_rechecks_toc_suggestions_before_searching_by_name() {
    let previous = "7-83fce0362eeaa80b60f69e3da07c54c1770d99bf";
    for count in [1, 0] {
        let mut rig = Rig::new("search.on = true");
        rig.fake.reply(DISC, 404, r#"{"error":"Not Found"}"#);
        let mut close = fitting_reply();
        close["releases"].as_array_mut().unwrap().truncate(count);
        close["release-count"] = json!(count);
        close["release-offset"] = json!(0);
        rig.fake.reply("-", 200, &close.to_string());
        rig.start();
        rig.settled().await;
        let mut decision = rig.only();
        assert_eq!(decision.step.as_deref(), Some("toc"));
        let requests = rig.asked();
        let searches = || {
            rig.fake
                .seen()
                .iter()
                .filter(|r| r.path.contains("?query="))
                .count()
        };
        assert_eq!(searches(), usize::from(count == 0));
        rig.crash().await;
        let read = rig.read();
        let (id, evidence) = &read.releases[0];
        if count == 1 {
            assert_eq!(decision.outcome, DecisionOutcome::Attached);
            decision.outcome = DecisionOutcome::Suggested;
        }
        decision.versions.policy = previous.to_owned();
        decision.evidence = evidence.hashes_for(previous).unwrap();
        let stored = Arc::new(BTreeMap::from([(*id, decision)]));
        let wrote = rig
            .core
            .with_library(|_, db| db.store_decisions(read.mark, stored));
        assert!(wrote.unwrap().unwrap());
        rig.start();
        rig.settled().await;
        assert_eq!(rig.asked(), [requests.clone(), requests].concat());
        if count == 1 {
            assert_eq!(rig.only().outcome, DecisionOutcome::Attached);
        }
        rig.stop().await;
    }
}

/// A restart asks no sooner, as the service was no better a moment ago.
#[tokio::test]
async fn failed_lookup_waits_its_hour_over_a_restart() {
    let mut rig = Rig::new("");
    rig.fake.reply(DISC, 400, "bad");
    rig.start();
    rig.settled().await;
    assert!(rig.stored().is_empty());
    rig.fake.reply(DISC, 200, &fitting_reply().to_string());
    rig.restart(true).await;
    rig.settled().await;
    assert_eq!(rig.asked().len(), 1);
    let wait = rig.waits_until().unwrap() - Instant::now();
    assert!(wait <= RETRY_AFTER && wait > RETRY_AFTER - Duration::from_secs(60));
    rig.pass_time(RETRY_AFTER).await;
    until("decided", || rig.stored().len() == 1).await;
    assert_eq!(rig.only().outcome, DecisionOutcome::Attached);
    // An answer leaves nothing of the failure.
    rig.settled().await;
    let left = rig
        .core
        .with_stores(|stores| stores.server().provider_failures(0).unwrap());
    assert_eq!(left.unwrap(), []);
    rig.stop().await;
}

/// What it is identified by is another then, so the failure says nothing of it.
#[tokio::test]
async fn failure_holds_back_no_other_files() {
    let mut rig = Rig::new("");
    rig.fake.reply(DISC, 400, "bad");
    rig.start();
    rig.settled().await;
    rig.fake.reply(DISC, 200, &fitting_reply().to_string());
    write_disc_as(&rig.folder(), "Tin Weather!");
    rig.rescan().await;
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.asked().len()), (1, 2));
    rig.stop().await;
}

/// On a paused clock, which moves once every task waits, so that the hour is
/// over at once. No request is under way then: the first has failed.
#[tokio::test]
async fn timer_tries_again_what_failed_after_an_hour() {
    let mut rig = Rig::new("");
    rig.fake.reply(DISC, 400, "bad");
    rig.start();
    rig.settled().await;
    rig.fake.reply(DISC, 200, &fitting_reply().to_string());
    rig.pass_time(Duration::from_secs(3_590)).await;
    assert_eq!(rig.asked().len(), 1);
    rig.pass_time(Duration::from_secs(20)).await;
    until("decided", || rig.stored().len() == 1).await;
    assert_eq!(rig.only().outcome, DecisionOutcome::Attached);
    rig.stop().await;
}

#[tokio::test]
async fn service_that_is_down_is_left_alone() {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 7));
    for number in 1..=7 {
        rig.fake.reply(&release_id(number), 400, "bad");
    }
    rig.start();
    rig.settled().await;
    let first = rig.asked();
    assert_eq!(first.len(), 5);
    // An hour later it goes on with those that were not tried, and gives up
    // after five more failed requests in the shared bucket.
    rig.pass_time(Duration::from_secs(3_601)).await;
    rig.asked_times(10).await;
    rig.settled().await;
    rig.look_again().await;
    let all = rig.asked();
    assert_eq!(all.len(), 10);
    assert!(
        all[5..7].iter().all(|path| !first.contains(path)),
        "{all:?}"
    );
    rig.stop().await;
}

impl Rig {
    /// Lets `time` pass while the task waits and nothing is under way.
    async fn pass_time(&self, time: Duration) {
        let looked = self.core.in_flight_rx();
        until("rested", || *looked.borrow() == 0).await;
        tokio::time::pause();
        // sleep: on the paused clock, which passes only once the task waits
        // for its next turn, so that it has looked at all it was woken for.
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::advance(time).await;
        // sleep: the same, so that what the time has woken has started its
        // job, or has none to start.
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::resume();
    }
}

/// A service that refuses for hours: each hour the task tries, and once it
/// answers every release is decided about. Nothing but the clock starts it.
#[tokio::test]
async fn releases_left_by_a_refusing_service_are_tried_each_hour() {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 7));
    for number in 1..=7 {
        rig.fake.reply(&release_id(number), 503, "slow down");
    }
    rig.start();
    let hour = Duration::from_secs(3_601);
    rig.settled().await;
    rig.settled().await;
    let mut asked = rig.asked().len();
    for _ in 1..=3 {
        rig.pass_time(hour).await;
        until("asked again", || rig.asked().len() > asked).await;
        // The hour is counted from the end of a retry, not from its requests.
        rig.settled().await;
        asked = rig.asked().len();
        assert!(rig.stored().is_empty());
    }
    // The two that the job left were the first of the first hour's.
    let tried: HashSet<String> = rig.asked().into_iter().collect();
    assert_eq!(tried.len(), 7);
    for number in 1..=7 {
        let none = r#"{"error":"Not Found"}"#;
        rig.fake.reply(&release_id(number), 404, none);
    }
    rig.pass_time(hour).await;
    until("decided", || rig.stored().len() == 7).await;
    rig.settled().await;
    // With nothing left there is nothing to wait for.
    let asked = rig.asked().len();
    rig.pass_time(hour).await;
    rig.look_again().await;
    assert_eq!(rig.asked().len(), asked);
    rig.settled().await;
    rig.stop().await;
}

/// What a scan adds is asked about at once, and what failed before is not for it.
#[tokio::test]
async fn new_album_is_asked_about_beside_one_that_failed() {
    let mut rig = Rig::new("");
    rig.fake.reply(DISC, 400, "bad");
    rig.start();
    rig.settled().await;
    rig.rescan().await;
    rig.settled().await;
    assert_eq!(rig.asked().len(), 1);
    // An album that has nothing to be looked up by, and yet is new.
    let music = rig.scratch.path().join("music");
    write_disc_as(&music.join("Bare"), "Bare");
    std::fs::remove_file(music.join("Bare/Tin Weather.log")).unwrap();
    rig.rescan().await;
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.asked().len()), (1, 1));
    rig.stop().await;
}

/// An answer between failures starts the count again.
#[tokio::test]
async fn only_failures_in_a_row_open_the_circuit() {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 9));
    let order = rig.read().releases;
    // The fifth in turn is one that MusicBrainz has not.
    for (place, (_, evidence)) in order.iter().enumerate() {
        if place != 4 {
            let id = &evidence.identifiers[0][0].value;
            rig.fake.reply(id, 400, "bad");
        }
    }
    rig.start();
    rig.settled().await;
    assert_eq!((rig.asked().len(), rig.stored().len()), (9, 1));
    rig.stop().await;
}

/// Nobody can tell whether anything is due, so it is looked at again after the hour.
#[tokio::test]
async fn library_that_cannot_be_looked_at_is_looked_at_again() {
    let mut rig = Rig::new("");
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    db.execute_batch("ALTER TABLE lookup_response RENAME TO put_away")
        .unwrap();
    plan(&rig.core, &policy("")).unwrap_err();
    rig.start();
    rig.pass_time(Duration::from_secs(1)).await;
    db.execute_batch("ALTER TABLE put_away RENAME TO lookup_response")
        .unwrap();
    assert!(rig.asked().is_empty());
    rig.pass_time(Duration::from_secs(3_601)).await;
    rig.settled().await;
    assert_eq!(rig.stored().len(), 1);
    rig.stop().await;
}

#[tokio::test]
async fn most_played_goes_first_and_then_the_newest() {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 4));
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    for (release, evidence) in rig.read().releases {
        let (plays, added) = match evidence.album.names[0].as_str() {
            "Album 1" => (0, 40),
            "Album 2" => (3, 10),
            "Album 3" => (0, 50),
            _ => (9, 20),
        };
        let changed = db.execute(
            "UPDATE release SET plays = ?2, added_at_ms = ?3 WHERE public_uuid = ?1",
            (release.as_bytes(), plays, added),
        );
        assert_eq!(changed.unwrap(), 1);
    }
    drop(db);
    rig.start();
    rig.settled().await;
    let order = [4, 2, 3, 1].map(|number| format!("release/{}", release_id(number)));
    assert_eq!(rig.asked(), order);
    rig.stop().await;
}

/// The match is a suggestion for as long as nothing can be looked up.
#[tokio::test]
async fn retag_that_still_fits_demotes_the_match_until_it_is_looked_up() {
    let mut rig = Rig::started("");
    rig.settled().await;
    let before = rig.only();
    assert_eq!(before.outcome, DecisionOutcome::Attached);
    rig.restart(false).await;
    // Alike enough, and described otherwise all the same.
    write_disc_as(&rig.folder(), "Tin Weather!");
    rig.rescan().await;
    until("demoted", || {
        rig.stored().get("Tin Weather!").is_some_and(|now| {
            now.outcome == DecisionOutcome::Suggested && now.matched == before.matched
        })
    })
    .await;
    assert_eq!(rig.asked().len(), 1);
    rig.restart(true).await;
    rig.settled().await;
    let after = rig.only();
    assert_ne!(after.evidence, before.evidence);
    let evidence = before.evidence;
    assert_eq!(StoredDecision { evidence, ..after }, before);
    assert_eq!(rig.asked().len(), 2);
    rig.stop().await;
}

#[tokio::test]
async fn retag_that_does_not_fit_withdraws_the_match() {
    let mut rig = Rig::started("");
    rig.settled().await;
    // Off, so that nothing is decided anew.
    rig.restart(false).await;
    write_disc_as(&rig.folder(), "Copper Hours");
    rig.rescan().await;
    until("withdrawn", || rig.stored().is_empty()).await;
    // A fresh lookup finds just one difference.
    rig.restart(true).await;
    rig.settled().await;
    let decision = rig.only();
    assert_eq!(decision.outcome, DecisionOutcome::Suggested);
    assert_eq!(decision.reason.as_deref(), Some("album"));
    assert_eq!(rig.asked().len(), 2);
    rig.stop().await;
}

/// An answer of the listener's can change what the files are taken to say,
/// and no scan follows it.
#[tokio::test]
async fn confirmed_correction_is_looked_at_without_a_scan() {
    let rig = Rig::started("");
    rig.settled().await;
    let before = rig.read().decisions;
    // Gone, so that the next look finds something to do.
    rig.tamper("DELETE FROM release_identification");
    let command = |number: u8| CommandId::from(Id::from_bytes([number; 16]));
    let lookup = Request {
        id: RequestId::Number(1),
        method: "curation.lookup".to_owned(),
        params: Some(json!({"commandId": command(0xe2), "folder": ALBUM})),
    };
    let (core, session) = (Arc::clone(&rig.core), Arc::clone(&rig.session));
    let Frame::Response(done) = Core::dispatch_request_async(core, session, lookup).await else {
        panic!("a request gets a response");
    };
    done.outcome.unwrap();
    let proposal = rig.call("curation.list", json!({}))["proposals"][0].clone();
    let confirm = json!({"type": "confirm", "commandId": command(0xe3), "answers": [{
        "proposalId": proposal["proposalId"],
        "mbReleaseGroupId": proposal["candidates"][0]["mbReleaseGroupId"],
        "fingerprint": proposal["fingerprint"],
    }]});
    assert_eq!(rig.call("curation.apply", confirm)["status"], "done");
    rig.settled().await;
    assert_eq!(rig.read().decisions, before);
    assert_eq!(rig.asked().len(), 3);
    rig.stop().await;
}

/// The files are as they were, so the catalog is too.
#[tokio::test]
async fn album_that_gains_a_log_is_identified_by_it() {
    let mut rig = Rig::with("", |music| {
        write_disc_as(&music.join(ALBUM), ALBUM);
        let log = music.join(ALBUM).join("Tin Weather.log");
        std::fs::rename(log, music.join("log")).unwrap();
    });
    rig.start();
    rig.settled().await;
    assert_eq!(rig.only().reason.as_deref(), Some("no_evidence"));
    let log = rig.scratch.path().join("music/log");
    std::fs::rename(log, rig.folder().join("Tin Weather.log")).unwrap();
    rig.rescan().await;
    rig.settled().await;
    assert_eq!(rig.only().outcome, DecisionOutcome::Attached);
    rig.stop().await;
}

/// They are one client, so what ends one ends the other, and one limiter
/// paces both.
#[tokio::test]
async fn reconciler_and_listener_ask_through_one_client() {
    let rig = Rig::new("");
    let evidence = rig.read().releases.remove(0).1;
    let online = rig.core.providers().online.clone().unwrap();
    online
        .identify(&evidence, &mut Vec::new(), &|| Priority::Background)
        .await
        .unwrap()
        .unwrap();
    let catalogue = rig.core.providers().catalogue.clone();
    catalogue.unwrap().stop();
    let ended = online
        .identify(&evidence, &mut Vec::new(), &|| Priority::Background)
        .await
        .unwrap();
    ended.unwrap_err();
    assert_eq!(rig.asked().len(), 1);
}

#[tokio::test]
async fn album_whose_files_are_all_away_keeps_its_match() {
    let mut rig = Rig::with("", |music| {
        write_disc_as(&music.join(ALBUM), ALBUM);
        write_tagged(music, "Album 1", &release_id(1));
    });
    rig.start();
    rig.settled().await;
    let (before, asked) = (rig.read().decisions, rig.asked());
    let away = rig.scratch.path().join("away");
    std::fs::rename(rig.folder(), &away).unwrap();
    for (from, to, there) in [(None, None, 1), (Some(&away), Some(rig.folder()), 2)] {
        if let Some((from, to)) = from.zip(to) {
            std::fs::rename(from, to).unwrap();
        }
        rig.rescan().await;
        rig.look_again().await;
        let read = rig.read();
        assert_eq!(
            (read.releases.len(), read.decisions),
            (there, before.clone())
        );
    }
    assert_eq!(rig.asked(), asked);
    rig.stop().await;
}

#[tokio::test]
async fn answer_about_files_that_changed_is_dropped() {
    let mut rig = Rig::new("");
    let held = rig.fake.hold(DISC);
    rig.start();
    rig.asked_times(1).await;
    // Another disc than the one asked about, which MusicBrainz has not.
    write_disc_as(&rig.folder(), "Copper Hours");
    rig.rescan().await;
    drop(held);
    rig.settled().await;
    // What is kept is of the files as they are now.
    assert_eq!(rig.asked().len(), 2);
    let decision = rig.stored().remove("Copper Hours").unwrap();
    assert_eq!(decision.reason.as_deref(), Some("album"));
    rig.stop().await;
}

#[tokio::test]
async fn answer_is_stored_when_only_other_files_changed() {
    let mut rig = Rig::new("");
    let held = rig.fake.hold(DISC);
    rig.start();
    rig.asked_times(1).await;
    let music = rig.scratch.path().join("music");
    write_tagged(&music, "Album 1", &release_id(1));
    rig.rescan().await;
    drop(held);
    rig.settled().await;
    assert_eq!(rig.stored().len(), 2);
    let once = |of: &str| rig.asked().iter().filter(|path| path.contains(of)).count();
    assert_eq!((once(DISC), once(&release_id(1))), (1, 1));
    rig.stop().await;
}

#[tokio::test]
async fn nothing_is_asked_during_a_scan() {
    let mut rig = Rig::new("");
    let core = Arc::clone(&rig.core);
    let scanning = core.enter_scan();
    rig.start();
    rig.settled().await;
    assert!(rig.asked().is_empty() && core.identifying().pending().is_none());
    drop(scanning);
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.asked().len()), (1, 1));
    drop(core);
    rig.stop().await;
}

#[tokio::test]
async fn crash_before_the_answer_comes_has_it_asked_again() {
    let mut rig = Rig::new("");
    let held = rig.fake.hold(DISC);
    rig.start();
    rig.asked_times(1).await;
    rig.crash().await;
    drop(held);
    assert!(rig.stored().is_empty());
    rig.start();
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.asked().len()), (1, 2));
    rig.stop().await;
}

/// No tag, answer, reply or release is written, and what the library shows
/// is what it showed.
#[tokio::test]
async fn only_the_decisions_are_written() {
    let mut rig = Rig::new("");
    let dump = |rig: &Rig| -> Vec<(String, i64, i64)> {
        let db = rusqlite::Connection::open(rig.scratch.path().join("data/library.db")).unwrap();
        let mut names = db
            .prepare(
                "SELECT m.name FROM sqlite_schema m
                 WHERE m.type = 'table' AND m.name NOT LIKE 'search_text%'
                   AND EXISTS (SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'rev')",
            )
            .unwrap();
        let names: Vec<String> = names
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut dump = Vec::new();
        for name in names {
            let of = db.query_row(
                &format!("SELECT count(*), coalesce(max(rev), 0) FROM {name}"),
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            );
            let (rows, rev) = of.unwrap();
            dump.push((name, rows, rev));
        }
        dump
    };
    let shown = |rig: &Rig| rig.call("albums.list", json!({}))["items"].clone();
    let (before, albums) = (dump(&rig), shown(&rig));
    rig.start();
    rig.settled().await;
    let after = dump(&rig);
    let changed: Vec<&str> = before
        .iter()
        .zip(&after)
        .filter(|(before, after)| before != after)
        .map(|(_, after)| after.0.as_str())
        .collect();
    // The library's own count of its writes, the log of them, and how far artists and
    // albums were joined.
    let own = ["library_meta", "library_revision", "library_setting"];
    assert_eq!(changed, [&own[..], &["release_identification"]].concat());
    assert_eq!(shown(&rig), albums);
    rig.stop().await;
}

/// A server on `data`, with the settings there, and started with
/// `--no-lookups` or without.
async fn served(data: &Path, no_lookups: bool) -> crate::Server {
    let held = crate::HeldDir::take(data.to_owned()).unwrap();
    let env = crate::testing::env(&[]);
    // As `serve` would, but for what this machine has.
    let flags = crate::config::Flags {
        no_lookups,
        no_volumes: true,
        no_media_session: true,
        no_watch: true,
        ..Default::default()
    };
    let settings = crate::config::load(data, &flags, &env).unwrap();
    crate::Server::start_run(
        held,
        crate::Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        crate::Bounds::default(),
        crate::Run {
            keep_awake: false,
            ..crate::serve::configured(&settings)
        },
    )
    .await
    .unwrap()
}

/// Every outcome stored in the library on `data`, once its server has stopped.
fn outcomes(data: &Path) -> Vec<String> {
    let db = rusqlite::Connection::open(data.join("library.db")).unwrap();
    let mut all = db
        .prepare("SELECT outcome FROM release_identification")
        .unwrap();
    let all = all.query_map([], |row| row.get(0)).unwrap();
    all.collect::<Result<_, _>>().unwrap()
}

/// From a server's own start to a backup of it that is put back.
#[tokio::test]
async fn server_identifies_unless_its_file_or_its_run_says_not_to() {
    use ritornel_client::Client;
    use ritornel_contract::methods::{LibraryCreate, LibraryScan, ServerBackup, SourcesAdd};
    let scratch = Scratch::new();
    let [data, music, backups, restored] =
        ["data", "music", "backups", "restored"].map(|name| scratch.path().join(name));
    write_disc_as(&music.join(ALBUM), ALBUM);
    for dir in [&data, &backups, &restored] {
        std::fs::create_dir(dir).unwrap();
    }
    let fake = FakeMusicBrainz::start();
    fake.reply(DISC, 200, &fitting_reply().to_string());
    let config = |more: &str| {
        let (backups, fake) = (backups.to_str().unwrap(), at(&fake));
        format!("backup_dir = {backups:?}\n{more}{fake}")
    };
    // The first says nothing of lookups.
    let policy = "[identification]\npolicy.disc_id.outcome = \"attach\"\n";
    let [silent, on, off, without] = [
        "",
        "[lookups]\nenabled = true\n",
        "[lookups]\nenabled = false\n",
        "[lookups]\nmusicbrainz = false\n",
    ]
    .map(|lookups| config(&format!("{lookups}{policy}")));
    std::fs::write(data.join("config.toml"), &off).unwrap();

    let connect = async |server: &crate::Server| {
        let (outgoing, incoming) = server.connect_in_memory(ritornel_contract::TokenRole::Owner);
        let client = Client::over_memory(outgoing, incoming);
        let hello = json!({"name": "test", "kind": "cli", "version": "1",
            "contractVersion": ritornel_contract::CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION});
        let hello = serde_json::from_value(hello).unwrap();
        client.hello(&hello).await.unwrap();
        client
    };
    fn params<T: serde::de::DeserializeOwned>(key: u8, more: Value) -> T {
        let mut params = json!({"commandId": CommandId::from(Id::from_bytes([key; 16]))});
        let more = more.as_object().unwrap().clone();
        params.as_object_mut().unwrap().extend(more);
        serde_json::from_value(params).unwrap()
    }
    let server = served(&data, false).await;
    let client = connect(&server).await;
    let created = client.call::<LibraryCreate>(&params(1, json!({}))).await;
    created.unwrap();
    let add = params(2, json!({"name": "music", "path": music.to_str().unwrap()}));
    let added = client.call::<SourcesAdd>(&add).await.unwrap();
    let scan = params(3, json!({"sourceId": added.source.source_id}));
    client.call::<LibraryScan>(&scan).await.unwrap();
    until("scanned", || {
        let db = rusqlite::Connection::open(data.join("server.db")).unwrap();
        let ended = "SELECT count(*) FROM job WHERE kind = 'scan' AND state = 'succeeded'";
        db.query_row(ended, [], |row| row.get::<_, i64>(0)).unwrap() == 1
    })
    .await;
    server.stop().await.unwrap();
    assert!(outcomes(&data).is_empty());

    // Nor does it ask with the flag, whatever the file says.
    for (file, no_lookups) in [
        (&silent, true),
        (&on, true),
        (&off, false),
        (&without, false),
    ] {
        std::fs::write(data.join("config.toml"), file).unwrap();
        let server = served(&data, no_lookups).await;
        let providers = server.core().providers();
        // Nor is anybody asked for a listener.
        assert!(providers.online.is_none(), "{file}");
        assert!(providers.catalogue.is_none(), "{file}");
        server.stop().await.unwrap();
    }
    assert!(outcomes(&data).is_empty());
    assert!(fake.seen().is_empty());

    std::fs::write(data.join("config.toml"), &silent).unwrap();
    let server = served(&data, false).await;
    until("identified", || outcomes(&data).len() == 1).await;
    let client = connect(&server).await;
    let taken = client.call::<ServerBackup>(&params(4, json!({}))).await;
    let taken = std::path::PathBuf::from(taken.unwrap().backup.path.unwrap());
    server.stop().await.unwrap();
    assert_eq!(outcomes(&data), ["attached"]);
    // Its credits are asked for besides.
    let discs = || {
        let seen = fake.seen().into_iter();
        seen.filter(|seen| seen.path.contains("/discid/")).count()
    };
    assert_eq!(discs(), 1);

    // A restored hub does as any other. Nothing is decided in it, so that
    // there is something to ask about.
    for file in ["server.db", "library.db", "config.toml"] {
        std::fs::copy(taken.join(file), restored.join(file)).unwrap();
    }
    let library = rusqlite::Connection::open(restored.join("library.db")).unwrap();
    let dropped = library.execute("DELETE FROM release_identification", []);
    assert_eq!(dropped.unwrap(), 1);
    drop(library);
    let server = served(&restored, false).await;
    until("identified", || outcomes(&restored).len() == 1).await;
    server.stop().await.unwrap();
    assert_eq!(outcomes(&restored), ["attached"]);
    assert_eq!(discs(), 2);
}

/// Whatever it is told, such a build asks nobody beyond this machine. There is
/// no library here, so that nothing is asked by itself.
#[tokio::test]
async fn build_with_the_test_hooks_asks_a_fake_or_nobody() {
    let mirror = "[musicbrainz]\nurl = \"http://mirror.example/ws/2\"\n";
    for (file, identifies) in [("[lookups]\nenabled = true\n", false), (mirror, true)] {
        let scratch = Scratch::new();
        std::fs::write(scratch.path().join("config.toml"), file).unwrap();
        let server = served(scratch.path(), false).await;
        let providers = server.core().providers();
        assert_eq!(providers.online.is_some(), identifies, "{file}");
        let Some(catalogue) = &providers.catalogue else {
            assert!(!identifies);
            server.stop().await.unwrap();
            continue;
        };
        let question = catalogue.disc(DISC);
        let asked = catalogue.ask(&question, Priority::Interactive);
        assert_eq!(
            asked.await.unwrap_err().to_string(),
            "MusicBrainz is not asked by a test build (RITORNEL_TEST_LOOPBACK_ONLY)",
            "{file}"
        );
        server.stop().await.unwrap();
    }
}

/// The release that the files of `write_tagged` are, by this ID.
pub(crate) fn fitting_release(id: &str) -> Value {
    let artist = json!([{"name": "Fern Depot",
        "artist": {"id": release_id(9), "name": "Fern Depot"}}]);
    let track = |number: u32| {
        json!({"title": "A Song", "length": (70 + 5 * number) * 1_000 / 75,
            "recording": {"id": release_id(10 + number), "relations": []}})
    };
    json!({
        "id": id, "title": "Album 1", "disambiguation": "", "artist-credit": artist,
        "relations": [],
        "release-group": {"id": release_id(3), "title": "Album 1", "secondary-types": [],
            "artist-credit": artist, "relations": []},
        "media": [{"track-count": 3, "tracks": [track(1), track(2), track(3)]}],
    })
}

/// MusicBrainz has merged the release that the files name into another, and
/// sends whoever asks for it there, with the query they came with.
#[tokio::test]
async fn album_tagged_with_a_merged_release_is_the_one_it_became() {
    let mut rig = Rig::with("", |music| write_tagged(music, "Album 1", &release_id(1)));
    rig.fake.merge(&release_id(1), &release_id(2));
    let became = release_id(2);
    rig.fake.release(&became, &fitting_release(&became));
    rig.start();
    rig.settled().await;
    let decided = rig.only();
    assert_eq!(decided.outcome, DecisionOutcome::Attached, "{decided:?}");
    assert_eq!(edition(&decided), release_id(2));
    assert_eq!(rig.asked().len(), 2);
    // It stands when the library is read again.
    rig.restart(false).await;
    rig.rescan().await;
    assert_eq!(edition(&rig.only()), release_id(2));
    rig.stop().await;
}

/// The redirect is followed as it is given, so what comes back is not all
/// that was asked for, and cannot be read.
#[tokio::test]
async fn merged_release_is_a_failure_when_its_redirect_drops_the_query() {
    let mut rig = Rig::with("", |music| write_tagged(music, "Album 1", &release_id(1)));
    let there = format!("/ws/2/release/{}", release_id(2));
    let moved = [("Location", there.as_str())];
    rig.fake.reply_page_with(&release_id(1), 0, 301, &moved, "");
    let became = release_id(2);
    rig.fake.release(&became, &fitting_release(&became));
    rig.start();
    rig.settled().await;
    assert!(rig.stored().is_empty());
    let last = rig.fake.seen().pop().unwrap();
    assert_eq!(last.path, there);
    rig.stop().await;
}

/// On the real clock, since the requests are on the network. Two clients would
/// send both at once.
#[tokio::test]
async fn listener_and_background_keep_one_pace() {
    let rig = Rig::new("");
    let evidence = rig.read().releases.remove(0).1;
    let url = rig.fake.base_url();
    let server = crate::MusicBrainzServer::new(Some(&url), Some(1_000)).unwrap();
    let (catalogue, online) = catalogue(&server, policy("")).unwrap();
    let question = catalogue.disc(DISC);
    let mut said = Vec::new();
    let began = Instant::now();
    let (listener, background) = tokio::join!(
        catalogue.ask(&question, Priority::Interactive),
        online.identify(&evidence, &mut said, &|| Priority::Background),
    );
    listener.unwrap();
    background.unwrap().unwrap();
    assert_eq!(rig.asked().len(), 2);
    assert!(began.elapsed() >= Duration::from_secs(1));
}

/// Each release's album, edition, step and outcome are the same by the
/// developer's command and by a hub, on one library and one policy.
#[cfg(feature = "invent")]
#[tokio::test]
async fn command_and_hub_agree() {
    let policy = "toc.on = false\ndisc_id.outcome = \"attach\"";
    let mut rig = Rig::with(policy, |music| {
        for album in [ALBUM, "Copper Hours"] {
            write_disc_as(&music.join(album), album);
        }
        write_tagged(music, "Album 1", &release_id(1));
    });
    rig.start();
    rig.settled().await;
    let read = rig.read();
    let mut stored = BTreeMap::new();
    for (release, of) in read.decisions {
        let line = json!({
            "release": ritornel_contract::ReleaseId::from(release),
            "step": of.step,
            "outcome": of.outcome.as_str(),
            "reason": of.reason,
            "album": of.matched.as_ref().and_then(|of| of.album.clone()),
            "edition": of.matched.and_then(|of| of.edition),
        });
        stored.insert(line["release"].to_string(), line);
    }
    let data = rig.scratch.path().join("data");
    let config = format!(
        "[identification.policy]\n{}\n{}",
        searching(policy),
        at(&rig.fake)
    );
    std::fs::write(data.join("config.toml"), config).unwrap();
    rig.core.begin_shutdown();
    let (worker, task) = rig.running.take().unwrap();
    task.await.unwrap();
    worker.stop();
    let said = tokio::task::spawn_blocking(move || {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let args = ["identify", "--data-dir", data.to_str().unwrap()];
        let env = crate::testing::env(&[]);
        let code = crate::run(args.map(Into::into), &env, &mut out, &mut err);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        String::from_utf8(out).unwrap()
    })
    .await
    .unwrap();
    let said: BTreeMap<String, Value> = said
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .map(|line| (line["release"].to_string(), line))
        .collect();
    assert_eq!(said, stored);
    assert_eq!(said.len(), 3);
}

#[tokio::test]
async fn start_with_nothing_to_do_asks_nobody() {
    let mut rig = Rig::started("");
    rig.settled().await;
    for on in [false, true] {
        rig.restart(on).await;
        rig.look_again().await;
        assert_eq!(rig.asked().len(), 1, "lookups on: {on}");
    }
    rig.stop().await;
}

#[tokio::test]
async fn releases_that_always_fail_starve_no_other() {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 7));
    let order: Vec<String> = rig
        .read()
        .releases
        .iter()
        .map(|(_, evidence)| evidence.identifiers[0][0].value.clone())
        .collect();
    for id in &order {
        rig.fake.reply(id, 400, "bad");
    }
    rig.start();
    rig.settled().await;
    rig.pass_time(Duration::from_secs(3_601)).await;
    rig.asked_times(10).await;
    rig.settled().await;
    // The last two are well again, and every other fails for good.
    for id in &order[5..] {
        rig.fake.reply(id, 404, r#"{"error":"Not Found"}"#);
    }
    rig.pass_time(Duration::from_secs(3_601)).await;
    until("decided", || rig.stored().len() == 2).await;
    rig.stop().await;
}

/// Those without anything to ask about are decided without the service, and
/// say nothing of whether it answers.
#[tokio::test]
async fn release_decided_without_a_lookup_does_not_start_the_count_again() {
    let mut rig = Rig::with("", |music| {
        for number in 1..=12 {
            write_tagged(music, &format!("Album {number}"), &release_id(number));
            write_disc_as(
                &music.join(format!("Bare {number}")),
                &format!("Bare {number}"),
            );
            std::fs::remove_file(music.join(format!("Bare {number}/Tin Weather.log"))).unwrap();
        }
    });
    for number in 1..=12 {
        rig.fake.reply(&release_id(number), 400, "bad");
    }
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    for (release, evidence) in rig.read().releases {
        // Turn about: one to ask about and one bare.
        let name = &evidence.album.names[0];
        let number: i64 = name.split(' ').next_back().unwrap().parse().unwrap();
        let plays = 100 - 2 * number - i64::from(name.starts_with("Bare"));
        let set = "UPDATE release SET plays = ?2 WHERE public_uuid = ?1";
        db.execute(set, (release.as_bytes(), plays)).unwrap();
    }
    rig.start();
    rig.settled().await;
    assert_eq!(rig.asked().len(), 5);
    rig.stop().await;
}

#[tokio::test]
async fn one_unreadable_decision_stops_nothing() {
    let mut rig = Rig::with("", |music| {
        write_disc_as(&music.join(ALBUM), ALBUM);
        write_tagged(music, "Album 1", &release_id(1));
    });
    rig.start();
    rig.settled().await;
    rig.crash().await;
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    rig.tamper("UPDATE release_identification SET basis_json = '{}' WHERE basis_json IS NOT NULL");
    write_tagged(&rig.scratch.path().join("music"), "Album 2", &release_id(2));
    rig.start();
    rig.rescan().await;
    until("decided", || {
        db.query_row("SELECT count(*) FROM release_identification", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
            == 3
    })
    .await;
    rig.stop().await;
}

/// Three albums, the lookup of the last of them held, so that two are decided
/// and not stored. Returns their names in the order they are tried.
async fn two_decided() -> (Rig, std::sync::mpsc::SyncSender<()>, Vec<String>) {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 3));
    let releases = rig.read().releases.into_iter();
    let order: Vec<(String, String)> = releases
        .map(|(_, evidence)| {
            let id = evidence.identifiers[0][0].value.clone();
            (evidence.album.names[0].clone(), id)
        })
        .collect();
    let held = rig.fake.hold(&order[2].1);
    rig.start();
    rig.asked_times(3).await;
    assert!(rig.stored().is_empty());
    (rig, held, order.into_iter().map(|(name, _)| name).collect())
}

impl Rig {
    /// How many times decisions were written.
    fn writes(&self) -> i64 {
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        let count = "SELECT count(*) FROM library_revision WHERE method = 'library.identify'";
        db.query_row(count, [], |row| row.get(0)).unwrap()
    }

    /// Changes the title of this album, which its tagged release does not
    /// change.
    async fn retitle(&self, album: &str, to: &str) {
        let music = self.scratch.path().join("music");
        let number: u32 = album.split(' ').next_back().unwrap().parse().unwrap();
        std::fs::remove_dir_all(music.join(album)).unwrap();
        write_tagged(&music, to, &release_id(number));
        self.rescan().await;
    }
}

#[tokio::test]
async fn decisions_are_stored_together_once_nothing_is_left() {
    let (rig, held, _) = two_decided().await;
    drop(held);
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.writes()), (3, 1));
    rig.stop().await;
}

/// Has the decisions made so far wait since then.
fn decided_since(rig: &Rig, since: Instant) {
    lock(&rig.core.identifying().decided).since = Some(since);
}

#[tokio::test]
async fn decisions_that_are_due_are_stored_before_the_next_lookup() {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 3));
    let last = rig.read().releases[2].1.identifiers[0][0].value.clone();
    let held = rig.fake.hold(&last);
    decided_since(&rig, Instant::now() - STORE_EVERY);
    rig.start();
    rig.asked_times(3).await;
    // The first was due by then, and the second not for another 30 seconds.
    assert_eq!((rig.stored().len(), rig.writes()), (1, 1));
    drop(held);
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.writes()), (3, 2));
    rig.stop().await;
}

/// Opened after it was decided, or before.
#[tokio::test]
async fn album_that_is_opened_does_not_wait_to_be_stored() {
    let (rig, held, order) = two_decided().await;
    let release = |name: &str| {
        let read = rig.read().releases.into_iter();
        let mut of = read.filter(|(_, evidence)| evidence.album.names[0] == name);
        ritornel_contract::ReleaseId::from(of.next().unwrap().0)
    };
    let outcome = |name: &str| {
        let album = json!({"ref": {"type": "release", "id": release(name)}});
        rig.call("albums.credits", album)["identification"]["outcome"].clone()
    };
    assert_eq!(outcome(&order[2]), "pending");
    assert_eq!(rig.writes(), 0);
    assert_eq!(outcome(&order[0]), "nothing");
    // The other goes with it.
    assert_eq!((rig.stored().len(), rig.writes()), (2, 1));
    let one = json!({"releaseId": release(&order[2])});
    let listed = rig.call("identification.list", one);
    assert_eq!(listed["identifications"][0]["outcome"], "pending");
    drop(held);
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.writes()), (3, 2));
    assert_eq!(outcome(&order[2]), "nothing");
    rig.stop().await;
}

impl Rig {
    /// What the page of the release at this place, by the plays, says that it is.
    fn opened(&self, place: usize) -> Value {
        self.outcome_of(self.read().releases[place].0)
    }

    fn outcome_of(&self, release: Id) -> Value {
        let release = ritornel_contract::ReleaseId::from(release);
        let album = json!({"ref": {"type": "release", "id": release}});
        self.call("albums.credits", album)["identification"]["outcome"].clone()
    }
}

/// As while a scan goes on, which has changed others.
#[tokio::test]
async fn album_that_is_opened_is_stored_though_the_library_has_changed() {
    let (rig, held, _) = two_decided().await;
    // Nothing tells the reconciler, so the last check is of the library before.
    rig.tamper(
        "UPDATE library_meta SET catalog_revision = catalog_revision + 1,
           projected_catalog_revision = projected_catalog_revision + 1",
    );
    assert_eq!(rig.opened(0), "nothing");
    assert_eq!(rig.stored().len(), 1);
    // The other waits for the next check.
    assert_eq!(lock(&rig.core.identifying().decided).batch.len(), 1);
    drop(held);
    rig.look_again().await;
    assert_eq!((rig.stored().len(), rig.asked().len()), (3, 3));
    rig.stop().await;
}

/// The scan has stored other files, and the catalog has yet to show them.
#[tokio::test]
async fn album_that_is_opened_is_stored_while_the_catalog_is_behind() {
    let (rig, held, _) = two_decided().await;
    rig.tamper("UPDATE library_meta SET catalog_revision = catalog_revision + 1");
    let mark = |library: &LibraryStore| library.identification_mark().unwrap();
    assert_eq!(
        rig.core.with_library(|_, library| mark(library)),
        Some(None)
    );
    let decided = lock(&rig.core.identifying().decided).batch.clone();
    let (&release, _) = decided.first_key_value().unwrap();
    assert_eq!(rig.outcome_of(release), "nothing");
    let left = lock(&rig.core.identifying().decided).batch.len();
    assert_eq!((left, rig.writes()), (1, 1));
    drop(held);
    rig.stop().await;
}

/// Neither is a decision about files that are others by now, nor one about an album that a
/// listener has chosen.
#[tokio::test]
async fn decision_that_does_not_stand_is_not_stored_for_whoever_opens_it() {
    let (rig, held, _) = two_decided().await;
    let decided = lock(&rig.core.identifying().decided).batch.clone();
    let (&release, decision) = decided.first_key_value().unwrap();
    let store = |decision: &StoredDecision| {
        let store = |library: &LibraryStore| library.store_decision(release, decision.clone());
        rig.core.with_library(|_, library| store(library).unwrap())
    };
    let mut other = decision.clone();
    other.evidence.describing[0] ^= 1;
    assert_eq!(store(&other), Some(false));
    drop(held);
    rig.settled().await;
    let id = ritornel_contract::ReleaseId::from(release);
    let listed = rig.call("identification.list", json!({"releaseId": id}));
    let choice = json!({
        "commandId": CommandId::from(ritornel_engine::new_id(1, &OsEntropy).unwrap()),
        "releaseId": id, "seen": listed["identifications"][0]["seen"], "mode": "look_up",
        "named": {"scheme": "musicbrainz:release", "value": release_id(1)},
    });
    let fitting = fitting_release(&release_id(1));
    rig.fake.release(&release_id(1), &fitting);
    let request = Request {
        id: RequestId::Number(2),
        method: "identification.choose".to_owned(),
        params: Some(choice),
    };
    let (core, session) = (Arc::clone(&rig.core), Arc::clone(&rig.session));
    let answer = Core::dispatch_request_async(core, session, request).await;
    let Frame::Response(answer) = answer else {
        panic!("a request gets a response");
    };
    answer.outcome.unwrap();
    assert_eq!(store(decision), Some(false));
    assert_eq!(rig.outcome_of(release), "chosen");
    rig.stop().await;
}

/// Whoever read that it waits reads it again.
#[tokio::test]
async fn album_whose_decision_was_just_stored_is_read_again() {
    let (rig, held, _) = two_decided().await;
    let release = rig.read().releases[0].0;
    let is_new = || {
        let open = |library: &LibraryStore| settle(&rig.core, library, release).unwrap();
        rig.core.with_library(|_, library| open(library)).unwrap()
    };
    store_decided(&rig.core).await.unwrap();
    assert!(is_new());
    drop(held);
    rig.settled().await;
    rig.stop().await;
}

/// A lookup that takes long keeps none of those before it.
#[tokio::test]
async fn decisions_are_stored_after_30_seconds_whatever_is_under_way() {
    let (rig, held, _) = two_decided().await;
    let second = Duration::from_secs(1);
    decided_since(&rig, Instant::now() + second - STORE_EVERY);
    // So that it sees by when they are due.
    rig.core.reconciler().wake(Stage::Credits);
    rig.pass_time(second).await;
    until("stored", || rig.stored().len() == 2).await;
    assert_eq!(rig.asked().len(), 3);
    drop(held);
    rig.settled().await;
    rig.stop().await;
}

/// Has no decision stored from now on, until it is dropped.
const BROKEN: &str = "CREATE TRIGGER broken BEFORE INSERT ON release_identification
    BEGIN SELECT RAISE(ABORT, 'broken'); END";

impl Rig {
    fn retry_at(&self) -> Option<Instant> {
        lock(&self.core.identifying().decided).retry_at
    }

    /// Wakes the stages over and over, and has the reconciler look each time.
    async fn wakes(&self, stages: &[Stage]) {
        for _ in 0..3 {
            for stage in stages {
                self.core.reconciler().wake(*stage);
                self.pass_time(Duration::ZERO).await;
            }
        }
    }
}

/// They are kept, and tried again after 30 seconds and no sooner, whatever else goes on.
#[tokio::test]
async fn decisions_that_cannot_be_stored_are_tried_again_when_it_is_time() {
    let (rig, held, _) = two_decided().await;
    rig.tamper(BROKEN);
    drop(held);
    until("put off", || rig.waits_until().is_some()).await;
    let (retry_at, waits_until) = (rig.retry_at(), rig.waits_until());
    assert!(retry_at.is_some());
    rig.session.subscribe(&[Topic::Providers]);
    rig.session.drain();
    let others = [Stage::Credits, Stage::Artwork, Stage::Identification];
    rig.wakes(&others).await;
    assert_eq!((rig.retry_at(), rig.waits_until()), (retry_at, waits_until));
    // Nor is a client told each time.
    assert_eq!(rig.session.drain(), []);
    assert_eq!(rig.stored().len(), 0);
    rig.pass_time(STORE_EVERY).await;
    until("tried again", || rig.retry_at() > retry_at).await;
    // The hour is that of the first failure.
    assert_eq!(rig.waits_until(), waits_until);
    rig.tamper("DROP TRIGGER broken");
    rig.pass_time(STORE_EVERY).await;
    until("stored", || rig.stored().len() == 3).await;
    assert_eq!(rig.asked().len(), 3);
    rig.stop().await;
}

/// What it would find could not be kept.
#[tokio::test]
async fn nothing_is_looked_up_for_an_hour_after_a_failed_write() {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 4));
    let third = rig.read().releases[2].1.identifiers[0][0].value.clone();
    let held = rig.fake.hold(&third);
    rig.start();
    rig.asked_times(3).await;
    rig.tamper(BROKEN);
    decided_since(&rig, Instant::now() - STORE_EVERY);
    rig.core.reconciler().wake(Stage::Credits);
    until("failed", || rig.retry_at().is_some()).await;
    // The one that was under way ends, and is no reason to go on.
    drop(held);
    until("put off", || rig.waits_until().is_some()).await;
    rig.wakes(&[Stage::Identification]).await;
    assert_eq!(rig.asked().len(), 3);
    // Nor is it that they are stored by then.
    rig.tamper("DROP TRIGGER broken");
    rig.pass_time(STORE_EVERY).await;
    until("stored", || rig.stored().len() == 3).await;
    rig.wakes(&[Stage::Identification]).await;
    assert_eq!(rig.asked().len(), 3);
    rig.pass_time(RETRY_AFTER).await;
    until("went on", || rig.stored().len() == 4).await;
    rig.stop().await;
}

/// The library is another than was checked, and is not checked before the scan ends.
#[tokio::test]
async fn decisions_are_not_tried_on_every_wake_during_a_scan() {
    let (rig, held, _) = two_decided().await;
    let scanning = rig.core.enter_scan();
    rig.tamper(
        "UPDATE library_meta SET catalog_revision = catalog_revision + 1,
           projected_catalog_revision = projected_catalog_revision + 1",
    );
    drop(held);
    until("decided", || {
        lock(&rig.core.identifying().decided).batch.len() == 3
    })
    .await;
    rig.wakes(&Stage::ALL).await;
    assert_eq!((rig.retry_at(), rig.stored().len()), (None, 0));
    // Once they are due they are tried, and that once.
    decided_since(&rig, Instant::now() - STORE_EVERY);
    rig.wakes(&[Stage::Credits]).await;
    let retry_at = rig.retry_at();
    assert!(retry_at.is_some());
    rig.wakes(&Stage::ALL).await;
    assert_eq!((rig.retry_at(), rig.stored().len()), (retry_at, 0));
    assert_eq!(rig.waits_until(), None);
    drop(scanning);
    rig.look_again().await;
    assert_eq!((rig.stored().len(), rig.asked().len()), (3, 3));
    rig.stop().await;
}

/// Each decision is stored if its own release is as it was.
#[tokio::test]
async fn library_that_changes_costs_a_batch_only_what_changed() {
    let (rig, held, order) = two_decided().await;
    rig.retitle(&order[0], "Copper Hours").await;
    drop(held);
    rig.settled().await;
    let stored = rig.stored();
    let names: Vec<&str> = stored.keys().map(String::as_str).collect();
    let mut expected = ["Copper Hours", &order[1], &order[2]];
    expected.sort_unstable();
    assert_eq!(names, expected);
    // Only the changed one was asked about twice.
    assert_eq!(rig.asked().len(), 4);
    rig.stop().await;
}

/// It was next when it went.
#[tokio::test]
async fn release_that_is_gone_is_not_asked_about() {
    let mut rig = Rig::with("", |music| write_all_tagged(music, 2));
    let order = rig.read().releases;
    let held = rig.fake.hold(&order[0].1.identifiers[0][0].value);
    rig.start();
    rig.asked_times(1).await;
    let last = &order[1].1.album.names[0];
    std::fs::remove_dir_all(rig.scratch.path().join("music").join(last)).unwrap();
    rig.rescan().await;
    drop(held);
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.asked().len()), (1, 1));
    rig.stop().await;
}

#[tokio::test]
async fn crash_loses_no_more_than_the_batch() {
    let (mut rig, held, _) = two_decided().await;
    rig.crash().await;
    drop(held);
    assert_eq!((rig.stored().len(), rig.writes()), (0, 0));
    rig.start();
    rig.settled().await;
    assert_eq!((rig.stored().len(), rig.asked().len()), (3, 6));
    rig.stop().await;
}

/// A server before this one made jobs of what it looked up by itself.
#[tokio::test]
async fn lookup_job_of_an_earlier_version_ends_and_is_not_carried_out() {
    for kind in ["identify", "credits"] {
        let mut rig = Rig::started("");
        rig.settled().await;
        rig.crash().await;
        let left = rig.core.with_stores(|stores| {
            let command = ritornel_engine::Command {
                id: Id::from_bytes([0xee; 16]),
                fingerprint: ritornel_engine::Fingerprint::of(kind, &[]),
            };
            let new = ritornel_engine::NewJob {
                kind,
                dedupe_key: "library".to_owned(),
                target: rig.core.server_id(),
                target_kind: "server",
                params_json: "{}".to_owned(),
                session: None,
            };
            let server = stores.server();
            server.start_job(command, kind, new).unwrap();
            // It was under way.
            server
                .claim_job(Id::from_bytes([0x99; 16]))
                .unwrap()
                .unwrap()
        });
        assert_eq!(left.unwrap().kind, kind);
        rig.start();
        until("ended", || {
            rig.lookup_jobs().iter().all(|job| job.state.ended())
        })
        .await;
        let jobs = rig.lookup_jobs();
        assert_eq!((jobs.len(), jobs[0].state), (1, JobState::Canceled));
        assert_eq!(rig.asked().len(), 1);
        rig.stop().await;
    }
}

/// The library is read once more for it.
#[tokio::test]
async fn stop_stores_nothing_about_files_that_changed() {
    let (rig, _held, order) = two_decided().await;
    rig.retitle(&order[0], "Copper Hours").await;
    let checks = || lock(&rig.core.identifying().decided).batch.len();
    until("dropped", || checks() == 1).await;
    let library = rig.scratch.path().join("data/library.db");
    let scratch = rig.stop_keeping().await;
    let db = rusqlite::Connection::open(library).unwrap();
    let count = "SELECT count(*) FROM release_identification";
    let stored: i64 = db.query_row(count, [], |row| row.get(0)).unwrap();
    assert_eq!(stored, 1);
    drop(scratch);
}

#[tokio::test]
async fn stop_stores_what_was_decided() {
    let (rig, _held, _) = two_decided().await;
    let library = rig.scratch.path().join("data/library.db");
    let core = Arc::clone(&rig.core);
    let scratch = rig.stop_keeping().await;
    drop(core);
    let db = rusqlite::Connection::open(library).unwrap();
    let count = "SELECT count(*) FROM release_identification";
    let stored: i64 = db.query_row(count, [], |row| row.get(0)).unwrap();
    assert_eq!(stored, 2);
    drop(scratch);
}

/// What was decided before is checked while a lookup is under way.
#[tokio::test]
async fn library_that_changes_is_checked_during_a_lookup() {
    let rig = Rig::started("");
    rig.settled().await;
    let _held = [1, 2].map(|number| rig.fake.hold(&release_id(number)));
    write_all_tagged(&rig.scratch.path().join("music"), 2);
    rig.rescan().await;
    rig.asked_times(2).await;
    std::fs::remove_file(rig.folder().join("Tin Weather.log")).unwrap();
    rig.rescan().await;
    until("withdrawn", || !rig.stored().contains_key(ALBUM)).await;
    rig.stop().await;
}

/// Reading every file's tags for nothing would slow each start down.
#[tokio::test]
async fn library_is_not_read_for_no_decision_with_lookups_off() {
    let mut rig = Rig::new("");
    let versions = rig.core.providers().online.clone().unwrap().versions;
    rig.crash_to("", false).await;
    let is_read = || {
        let plan = plan(&rig.core, &policy("")).unwrap();
        assert!(plan.ready.is_empty());
        lock(&rig.core.identifying().checked).is_some()
    };
    assert!(!is_read());
    // With one it is read, and nobody is asked.
    let read = rig.read();
    let tie = ritornel_engine::identification::Identified {
        step: Some("disc_id"),
        decision: ritornel_engine::identification::Decision::Tie(Vec::new()),
    };
    let tie = tie.into_stored(&read.releases[0].1, versions).unwrap();
    let all = BTreeMap::from([(read.releases[0].0, tie)]);
    let stored = rig
        .core
        .with_library(|_, library| library.store_decisions(read.mark, all.into()));
    assert!(stored.unwrap().unwrap());
    assert!(is_read());
}

impl Rig {
    /// A call that is refused: its code.
    fn refused(&self, method: &str, params: Value) -> ritornel_contract::ErrorCode {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = self.core.dispatch(&self.session, request) else {
            panic!("a request gets a response");
        };
        response.outcome.unwrap_err().data.code
    }
}

/// Four albums, of which the second is attached, and what is decided of all.
async fn decided_four() -> Rig {
    let mut rig = Rig::with("", |music| {
        write_disc_as(&music.join(ALBUM), ALBUM);
        for number in 1..=3 {
            write_tagged(music, &format!("Album {number}"), &release_id(number));
        }
    });
    rig.start();
    rig.settled().await;
    rig
}

#[tokio::test]
async fn list_says_what_was_decided_a_page_at_a_time() {
    let rig = decided_four().await;
    let list = |params: Value| rig.call("identification.list", params);
    let all = list(json!({}));
    let rows = all["identifications"].as_array().unwrap().clone();
    assert_eq!(rows.len(), 4);
    assert!(all.get("nextReleaseId").is_none());
    assert!(all["libraryRevision"].as_u64().unwrap() > 0);
    let attached: Vec<&Value> = rows
        .iter()
        .filter(|row| row["outcome"] == "attached")
        .collect();
    let [attached] = attached[..] else {
        panic!("{rows:?}");
    };
    assert!(attached["decidedAtMs"].as_u64().unwrap() > 0);
    let mut row = attached.clone();
    let row = row.as_object_mut().unwrap();
    row.remove("decidedAtMs");
    let here = row.remove("release").unwrap();
    assert_eq!(here["title"], "Tin Weather");
    assert_eq!(here["trackCount"], 3);
    assert_eq!(here["missingTrackCount"], 0);
    assert_eq!(row.remove("seen").unwrap().as_str().unwrap().len(), 64);
    assert!(here["artist"].is_string());
    assert_eq!(
        json!(row),
        json!({
            "releaseId": attached["releaseId"], "outcome": "attached", "step": "disc_id",
            "state": "matched",
            "matched": {
                "album": {"scheme": "musicbrainz:release-group",
                          "value": "00000000-0000-4000-8000-0000000000b1"},
                "edition": {"scheme": "musicbrainz:release",
                            "value": "00000000-0000-4000-8000-0000000000c1"},
                "title": "Tin Weather", "artist": "Moss Arcade", "year": 2004,
                "formats": [], "trackCount": 3,
                "link": "https://musicbrainz.org/release/00000000-0000-4000-8000-0000000000c1",
            },
            "tied": [], "dormantChoices": [], "moreDormantChoices": 0,
            "refusals": [], "moreRefusals": 0,
        })
    );

    // A page at a time, it is the same list.
    let mut paged = Vec::new();
    let mut params = json!({"limit": 1});
    loop {
        let page = list(params.clone());
        let rows = page["identifications"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        paged.extend(rows.iter().cloned());
        assert!(paged.len() <= 4, "the pages never end");
        let Some(next) = page.get("nextReleaseId") else {
            break;
        };
        assert_eq!(*next, rows[0]["releaseId"]);
        params["beforeReleaseId"] = next.clone();
    }
    assert_eq!(paged, rows);
    // The release that came last is first.
    let db = rusqlite::Connection::open(rig.scratch.path().join("data/library.db")).unwrap();
    let mut newest = db
        .prepare("SELECT public_uuid FROM entity WHERE kind = 'release' ORDER BY id DESC")
        .unwrap();
    let newest = newest.query_map([], |row| row.get(0)).unwrap();
    let newest = newest.map(|id| ritornel_contract::ReleaseId::from(Id::from_bytes(id.unwrap())));
    let listed: Vec<&Value> = rows.iter().map(|row| &row["releaseId"]).collect();
    assert_eq!(json!(listed), json!(newest.collect::<Vec<_>>()));

    // By outcome, with pages of their own, and by release.
    let nothing = list(json!({"outcome": "nothing", "limit": 2}));
    assert_eq!(nothing["identifications"].as_array().unwrap().len(), 2);
    let rest = list(json!({"outcome": "nothing", "limit": 2,
                           "beforeReleaseId": nothing["nextReleaseId"]}));
    assert_eq!(rest["identifications"].as_array().unwrap().len(), 1);
    assert!(rest.get("nextReleaseId").is_none());
    let one = list(json!({"releaseId": attached["releaseId"]}));
    assert_eq!(one["identifications"], json!([attached]));
    let other = json!({"releaseId": attached["releaseId"], "outcome": "tie"});
    assert_eq!(list(other)["identifications"], json!([]));
    rig.stop().await;
}

#[tokio::test]
async fn list_refuses_what_it_cannot_read() {
    use ritornel_contract::ErrorCode;
    let rig = Rig::new("");
    let nobody = ritornel_contract::ReleaseId::from(Id::from_bytes([9; 16]));
    // An entity that is no release says nothing of when one came.
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    let other = "SELECT public_uuid FROM entity WHERE kind = 'recording' LIMIT 1";
    let other: [u8; 16] = db.query_row(other, [], |row| row.get(0)).unwrap();
    let other = ritornel_contract::ReleaseId::from(Id::from_bytes(other));
    for (params, code) in [
        (json!({"limit": 0}), ErrorCode::Invalid),
        (json!({"limit": 501}), ErrorCode::Invalid),
        (json!({"outcome": "maybe"}), ErrorCode::Invalid),
        (json!({"beforeReleaseId": nobody}), ErrorCode::NotFound),
        (json!({"beforeReleaseId": other}), ErrorCode::NotFound),
    ] {
        let refused = rig.refused("identification.list", params.clone());
        assert_eq!(refused, code, "{params}");
    }
    // One that is not known, or not yet decided about, is in no list.
    for params in [json!({"releaseId": nobody}), json!({"limit": 500})] {
        let list = rig.call("identification.list", params);
        assert_eq!(list["identifications"], json!([]));
    }
}

/// An album that a service knows by no release is listed by its own ID.
#[tokio::test]
async fn list_has_an_album_without_a_release() {
    let rig = decided_four().await;
    let attached = json!({"outcome": "attached"});
    let listed = || rig.call("identification.list", attached.clone())["identifications"].clone();
    let mut expected = listed();
    rig.tamper(
        "UPDATE release_identification SET edition_scheme = NULL, edition_value = NULL,
           album_scheme = 'discogs:master', album_value = '70020002'
         WHERE outcome = 'attached'",
    );
    let matched = expected[0]["matched"].as_object_mut().unwrap();
    matched.remove("edition").unwrap();
    matched["album"] = json!({"scheme": "discogs:master", "value": "70020002"});
    let now = listed();
    expected[0]["seen"] = now[0]["seen"].clone();
    assert_eq!(now, expected);
    // A release that was joined to another is no album of its own.
    rig.tamper(
        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT i.release_id, 'release', o.release_id, 1
         FROM release_identification i JOIN release_identification o ON o.outcome = 'nothing'
         WHERE i.outcome = 'attached' LIMIT 1",
    );
    assert_eq!(listed(), json!([]));
    rig.stop().await;
}

/// A row that cannot be read is in no page, and ends none.
#[tokio::test]
async fn list_passes_over_what_cannot_be_read() {
    let rig = decided_four().await;
    rig.tamper("UPDATE release_identification SET basis_json = '{}' WHERE basis_json IS NOT NULL");
    let page = rig.call("identification.list", json!({"limit": 3}));
    assert_eq!(page["identifications"].as_array().unwrap().len(), 3);
    assert!(page.get("nextReleaseId").is_none());
    rig.stop().await;
}

/// As its configuration says, and off where it has nobody to ask.
#[tokio::test]
async fn list_says_whether_lookups_are_on() {
    let mut rig = Rig::new("");
    for lookups in [true, false] {
        rig.crash_to("", lookups).await;
        let list = rig.call("identification.list", json!({}));
        assert_eq!(list["automaticLookups"], lookups);
    }
}

/// Discs asked about at MusicBrainz, and for whom each was.
#[derive(Debug)]
struct Discs {
    source: MusicBrainz,
    asked_for: Mutex<Vec<Priority>>,
}

impl DiscSource for Discs {
    fn description(&self) -> &ritornel_source::Description {
        DiscSource::description(&self.source)
    }

    fn reader_version(&self) -> u32 {
        self.source.reader_version()
    }

    fn disc_releases<'a>(
        &'a self,
        disc_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<DiscRelease>, ritornel_source::Error>> {
        lock(&self.asked_for).push(priority);
        self.source.disc_releases(disc_id, priority)
    }

    fn close_releases<'a>(
        &'a self,
        toc: &'a ritornel_source::Toc,
        priority: Priority,
    ) -> BoxFuture<'a, Result<CloseReleases, ritornel_source::Error>> {
        self.source.close_releases(toc, priority)
    }
}

/// Its client goes while the first disc is asked about, and nobody waits for the second.
#[tokio::test]
async fn disc_after_the_focus_is_gone_goes_first_no_more() {
    let mut rig = Rig::with("", |music| {
        let album = music.join(ALBUM);
        write_disc_of(&album.join("CD 1"), ALBUM, "1", [75, 120, 90]);
        write_disc_of(&album.join("CD 2"), ALBUM, "2", [80, 110, 95]);
    });
    rig.fake.reply(DISC, 404, r#"{"error":"Not Found"}"#);
    let discs = Arc::new(Discs {
        source: MusicBrainz::on_loopback(&rig.fake.base_url()).unwrap(),
        asked_for: Mutex::default(),
    });
    let mut services = services(&rig.fake, "");
    services.providers.online.as_mut().unwrap().discs = discs.clone();
    (rig.core, rig.session) = reopened(&rig.core, &rig.scratch, services);
    let releases = rig.read().releases.into_iter();
    let releases: Vec<_> = releases.map(|(id, _)| id).collect();
    let [release] = releases[..] else {
        panic!("both discs are of one release: {releases:?}");
    };
    let release = ritornel_contract::ReleaseId::from(release);
    let subject = json!({"type": "release", "id": release});
    rig.call("focus", json!({ "subject": subject }));
    let held = rig.fake.hold(DISC);
    rig.start();
    rig.asked_times(1).await;
    rig.core.close_session(&rig.session);
    drop(held);
    until("asked about both", || lock(&discs.asked_for).len() == 2).await;
    assert_eq!(
        *lock(&discs.asked_for),
        [Priority::InView, Priority::Background]
    );
    rig.stop().await;
}
