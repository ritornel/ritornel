//! What `lookups.status` says of the identification while it goes on.

use ritornel_contract::{TokenRole, Topic};

use super::*;

pub(super) fn status(rig: &Rig) -> Value {
    rig.call("lookups.status", json!({}))
}

fn stage(rig: &Rig) -> Value {
    status(rig)["identification"].clone()
}

/// Its releases, those undecided, and those outstanding, if that is told.
fn counts(stage: &Value) -> (u64, u64, Option<u64>) {
    let count = |name: &str| stage[name].as_u64();
    let decided = stage["decisions"].as_array().unwrap().iter();
    let decided: u64 = decided.map(|of| of["count"].as_u64().unwrap()).sum();
    let (releases, undecided) = (count("releases").unwrap(), count("undecided").unwrap());
    assert_eq!(releases, undecided + decided, "{stage}");
    (releases, undecided, count("outstanding"))
}

/// Whether clients were told since this was last asked.
pub(super) fn told(session: &Session) -> bool {
    let is_event = |frame: &Frame| {
        let Frame::Notification(event) = frame else {
            return false;
        };
        event.params.as_ref().unwrap()["topic"] == "lookups"
    };
    session.drain().iter().any(is_event)
}

/// Checks the library as the task does when it looks.
fn check_now(rig: &Rig) {
    let policy = policy(&rig.overrides);
    let checked = rig
        .core
        .with_library(|_, library| check_library(&rig.core, library, &policy).unwrap());
    checked.flatten().unwrap();
}

#[tokio::test]
async fn counts_move_together_as_decisions_are_stored() {
    let rig = Rig::with("", |music| write_all_tagged(music, 3));
    let last = rig.read().releases[2].1.identifiers[0][0].value.clone();
    let held = rig.fake.hold(&last);
    let mut pass = rig.pass();
    pass.stored_at = Instant::now() - STORE_EVERY;
    let running = tokio::spawn(pass.run());
    rig.asked_times(3).await;
    // The first is stored. The second is decided too, and only the job knows.
    let stage = stage(&rig);
    assert_eq!(counts(&stage), (3, 2, Some(2)));
    let nothing = |count: u32| {
        json!([{"outcome": "nothing", "step": "file_identifier", "reason": "no_candidate",
            "count": count}])
    };
    assert_eq!(stage["decisions"], nothing(1));
    drop(held);
    running.await.unwrap();
    let stage = super::status::stage(&rig);
    assert_eq!(counts(&stage), (3, 0, Some(0)));
    assert_eq!(stage["decisions"], nothing(3));
}

#[tokio::test]
async fn decision_that_is_not_stored_yet_moves_nothing() {
    let (rig, held, _) = two_decided().await;
    let stage = stage(&rig);
    assert_eq!(counts(&stage), (3, 3, Some(3)));
    assert_eq!(stage["activity"], json!({"state": "running"}));
    drop(held);
    rig.ended(1).await;
    rig.stop().await;
}

#[tokio::test]
async fn release_that_became_another_is_not_counted() {
    let (rig, held, _) = two_decided().await;
    rig.tamper(
        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT max(id), 'release', min(id), 1 FROM release",
    );
    assert_eq!(counts(&stage(&rig)), (2, 2, Some(2)));
    drop(held);
    rig.ended(1).await;
    rig.stop().await;
}

/// A decision that stands is outstanding all the same once another reader or
/// policy is in force, and one that has nothing to be looked up by is not.
#[tokio::test]
async fn outstanding_is_not_what_is_undecided() {
    let rig = decided_four().await;
    rig.look_again().await;
    assert_eq!(counts(&stage(&rig)), (4, 0, Some(0)));
    rig.tamper("UPDATE release_identification SET reader_version = 'another'");
    check_now(&rig);
    assert_eq!(counts(&stage(&rig)), (4, 0, Some(4)));
    rig.stop().await;
}

/// Each count is of the rows that `identification.list` has.
#[tokio::test]
async fn decisions_are_counted_as_they_are_listed() {
    let rig = decided_four().await;
    let mut listed = BTreeMap::<String, u64>::new();
    let list = rig.call("identification.list", json!({}));
    for row in list["identifications"].as_array().unwrap() {
        let of = json!([row["outcome"], row["step"], row["reason"]]);
        *listed.entry(of.to_string()).or_default() += 1;
    }
    let stage = stage(&rig);
    let counted = stage["decisions"].as_array().unwrap().iter().map(|of| {
        let kind = json!([of["outcome"], of["step"], of["reason"]]);
        (kind.to_string(), of["count"].as_u64().unwrap())
    });
    assert_eq!(counted.collect::<BTreeMap<_, _>>(), listed);
    assert_eq!(listed.len(), 2);
    // One that cannot be read counts as none.
    rig.tamper("UPDATE release_identification SET basis_json = '{}' WHERE basis_json IS NOT NULL");
    assert_eq!(counts(&super::status::stage(&rig)).1, 1);
    rig.stop().await;
}

/// The library was not looked at yet, and the call does not do it either.
#[tokio::test]
async fn call_starts_nothing_before_the_first_check() {
    let mut rig = Rig::new("");
    let wakes = rig.core.identifying().wakes.load(Ordering::Acquire);
    for _ in 0..3 {
        let stage = stage(&rig);
        assert_eq!(counts(&stage), (1, 1, None));
        assert_eq!(stage["activity"], json!({"state": "idle"}));
    }
    assert_eq!(rig.core.identifying().wakes.load(Ordering::Acquire), wakes);
    assert!(rig.core.identifying().pending().is_none());
    assert!(rig.jobs().is_empty() && rig.asked().is_empty());
    rig.restart(false).await;
    let stage = stage(&rig);
    assert_eq!(counts(&stage), (1, 1, Some(0)));
    assert_eq!(stage["activity"], json!({"state": "off"}));
    rig.stop().await;
}

/// Whether the stage waits, and for about an hour from now.
fn waits_an_hour(activity: &Value) -> bool {
    let now = ritornel_engine::Clock::now_ms(&SystemClock);
    let next = activity["nextAtMs"].as_i64().map(|at| at - now);
    activity["state"] == "waiting" && next.is_some_and(|ms| (3_400_000..=3_600_000).contains(&ms))
}

/// A job that is queued has a time to look for it again. That is told only once
/// it is what the task waits for.
#[tokio::test]
async fn queued_job_is_running_until_it_is_cancelled() {
    let rig = Rig::new("");
    rig.session.subscribe(&[Topic::Lookups]);
    // Without the worker, nobody hands the job over.
    let task = tokio::spawn(run(Arc::clone(&rig.core), policy("")));
    until("queued", || !rig.jobs().is_empty()).await;
    rig.waiting().await;
    assert!(told(&rig.session));
    let activity = || stage(&rig)["activity"].clone();
    assert_eq!(activity(), json!({"state": "running"}));
    rig.cancel_job();
    assert!(told(&rig.session));
    let now = activity();
    assert!(waits_an_hour(&now), "{now}");
    rig.core.begin_shutdown();
    task.await.unwrap();
}

/// A job that runs goes on until it notices, and its end is told.
#[tokio::test]
async fn cancelling_a_running_job_changes_nothing_yet() {
    let rig = Rig::new("");
    start_job(&rig.core, JOB).unwrap();
    let boot = Id::from_bytes([1; 16]);
    let worker = Worker::start(Arc::clone(&rig.core), boot, ScanSettings::default());
    // Nobody takes it from the worker.
    until("claimed", || rig.jobs()[0].state == JobState::Running).await;
    rig.session.subscribe(&[Topic::Lookups]);
    rig.cancel_job();
    assert!(!told(&rig.session));
    assert_eq!(stage(&rig)["activity"], json!({"state": "running"}));
    rig.core.begin_shutdown();
    tokio::task::spawn_blocking(move || worker.unwrap().stop())
        .await
        .unwrap();
}

/// Nothing is outstanding then, whatever a check finds.
#[tokio::test]
async fn check_with_lookups_off_counts_nothing() {
    let mut rig = Rig::new("");
    rig.crash_to("", false).await;
    check_now(&rig);
    assert!(rig.core.identifying().pending().is_none());
    assert!(!rig.core.lookup_hints().is_owed());
    rig.crash_to("", true).await;
    check_now(&rig);
    assert!(rig.core.lookup_hints().is_owed());
}

/// What failed waits an hour, and is then asked with no job to show for it.
#[tokio::test]
async fn retry_is_running_without_a_job() {
    let mut rig = Rig::new("");
    rig.fake.reply(DISC, 400, "bad");
    rig.session.subscribe(&[Topic::Lookups]);
    rig.start();
    rig.ended(1).await;
    rig.waiting().await;
    let stage = |rig: &Rig| super::status::stage(rig);
    assert_eq!(counts(&stage(&rig)), (1, 1, Some(1)));
    let activity = stage(&rig)["activity"].clone();
    assert!(waits_an_hour(&activity), "{activity}");
    let held = rig.fake.hold(DISC);
    told(&rig.session);
    rig.pass_time(RETRY_AFTER).await;
    rig.asked_times(2).await;
    assert!(told(&rig.session));
    assert_eq!(stage(&rig)["activity"], json!({"state": "running"}));
    drop(held);
    rig.waiting().await;
    assert!(told(&rig.session));
    assert_eq!(rig.jobs().len(), 1);
    rig.stop().await;
}

/// Its address may name a server on the listener's own network.
#[tokio::test]
async fn address_is_for_whoever_manages_folders() {
    let rig = Rig::new("");
    let owner = status(&rig)["services"][0].clone();
    assert_eq!(
        owner,
        json!({
            "key": "musicbrainz", "name": "MusicBrainz", "paceMs": 1100,
            "on": {"value": true, "setBy": "default"},
            "url": {"value": "https://musicbrainz.org/ws/2/", "setBy": "default"},
        })
    );
    let session = rig
        .core
        .open_session(SessionGrant::for_role(TokenRole::Personal))
        .unwrap();
    session.greet();
    let request = Frame::Request(Request {
        id: RequestId::Number(1),
        method: "lookups.status".to_owned(),
        params: None,
    });
    let Some(Frame::Response(response)) = rig.core.dispatch(&session, request) else {
        panic!("a request gets a response");
    };
    let url = &response.outcome.unwrap()["services"][0]["url"];
    assert_eq!(*url, json!({"setBy": "default"}));
}

/// By a clock that stands still, the same time is read again and again.
#[tokio::test(start_paused = true)]
async fn next_time_is_by_the_clock_of_the_run() {
    #[derive(Debug)]
    struct Still;
    impl ritornel_engine::Clock for Still {
        fn now_ms(&self) -> i64 {
            1_700_000_000_000
        }
    }
    let fake = FakeMusicBrainz::start();
    let scratch = Scratch::new();
    write_tagged(&scratch.path().join("music"), "Album 1", &release_id(1));
    let (core, _scratch, session) = scanned_with(scratch, services(&fake, ""), Arc::new(Still));
    let at = Instant::now() + Duration::from_secs(90);
    core.identifying().handover.does(&core, Some(at));
    let read = || {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: "lookups.status".to_owned(),
            params: None,
        });
        let Some(Frame::Response(response)) = core.dispatch(&session, request) else {
            panic!("a request gets a response");
        };
        response.outcome.unwrap()["identification"]["activity"].clone()
    };
    for next_at in [1_700_000_090_000_u64, 1_700_000_090_000] {
        assert_eq!(read(), json!({"state": "waiting", "nextAtMs": next_at}));
    }
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(read()["nextAtMs"], json!(1_700_000_060_000_u64));
}
