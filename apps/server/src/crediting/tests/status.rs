//! What `lookups.status` says of the credits while they are fetched.

use ritornel_contract::{LookupToken, Topic};

use super::*;

fn status(rig: &Rig) -> Value {
    rig.call("lookups.status", json!({}))
}

fn service(rig: &Rig, key: &str) -> Value {
    let services = status(rig)["services"].as_array().unwrap().clone();
    services.into_iter().find(|of| of["key"] == key).unwrap()
}

/// How many albums each service is still to be asked about.
fn outstanding(rig: &Rig) -> [u64; 2] {
    let services = status(rig)["credits"]["services"].clone();
    [0, 1].map(|nth: usize| services[nth]["outstanding"].as_u64().unwrap())
}

/// How many albums each service is how far with, as `fetched 1, waiting 2`.
fn states(rig: &Rig) -> [String; 2] {
    let credits = status(rig)["credits"].clone();
    [0, 1].map(|nth: usize| {
        let states = credits["services"][nth]["states"].as_array().unwrap();
        let counts = states.iter().map(|of| of["count"].as_u64().unwrap());
        assert_eq!(counts.sum::<u64>(), credits["albums"], "{credits}");
        let states = states.iter();
        let states = states.map(|of| format!("{} {}", of["state"].as_str().unwrap(), of["count"]));
        states.collect::<Vec<_>>().join(", ")
    })
}

fn activity(rig: &Rig) -> Value {
    status(rig)["credits"]["activity"].clone()
}

/// The topics of the events that were sent since this was last asked.
fn told(rig: &Rig) -> Vec<String> {
    let events = rig.session.drain().into_iter().filter_map(|frame| {
        let Frame::Notification(event) = frame else {
            return None;
        };
        Some(event.params?["topic"].as_str()?.to_owned())
    });
    events.collect()
}

/// A job of this moment, for a test to carry itself. Without the task and the
/// sender of what waits, all that is told is what is told at once.
fn pass(rig: &Rig) -> Pass {
    let stop = Arc::new(AtomicBool::new(false));
    let cancel = rig
        .core
        .with_stores(|stores| stores.server().job_cancel(1, stop).unwrap());
    let services = rig.core.services.providers.credits.clone().unwrap();
    Pass::new(&rig.core, Some((1, cancel.unwrap())), services)
}

/// Matched albums of which nothing is stored that a service said, and no task
/// running.
async fn onboarding(albums: u32, with: With) -> Rig {
    let mut rig = Rig::started(albums, With::NoToken);
    rig.settled(albums as usize).await;
    rig.crash(with).await;
    rig.tamper("DELETE FROM credit_document; DELETE FROM credit_album");
    rig.session.subscribe(&[Topic::Library, Topic::Lookups]);
    rig
}

#[tokio::test]
async fn counts_move_with_each_album() {
    let mut rig = onboarding(2, With::NoToken).await;
    assert_eq!(outstanding(&rig), [2, 0]);
    assert_eq!(states(&rig), ["waiting 2", "no_token 2"]);
    let second = rig.read().albums[1].to.value.clone();
    let asked = rig.asked().len();
    let held = rig.musicbrainz.hold(&second);
    rig.start();
    until("asked about the second", || rig.asked().len() == asked + 2).await;
    assert_eq!(outstanding(&rig), [1, 0]);
    assert_eq!(states(&rig), ["fetched 1, waiting 1", "no_token 2"]);
    assert_eq!(activity(&rig), json!({"state": "running"}));
    // The library's own event waits half a minute.
    until("told", || {
        let told = told(&rig);
        assert!(!told.contains(&"library".to_owned()));
        told.contains(&"lookups".to_owned())
    })
    .await;
    drop(held);
    rig.settled(2).await;
    assert_eq!(outstanding(&rig), [0, 0]);
    until("idle", || activity(&rig) == json!({"state": "idle"})).await;
    rig.stop().await;
}

/// Discogs is asked by what MusicBrainz says, and is still to be asked about
/// every album from the start.
#[tokio::test]
async fn editions_are_outstanding_from_the_start_and_only_fall() {
    let mut rig = onboarding(3, With::Token).await;
    assert_eq!(outstanding(&rig), [3, 3]);
    assert_eq!(states(&rig), ["waiting 3", "waiting 3"]);
    let last = rig.read().albums[2].to.value.clone();
    let held = rig.musicbrainz.hold(&last);
    rig.start();
    until("asked about the last", || outstanding(&rig)[0] == 1).await;
    assert_eq!(outstanding(&rig)[1], 3);
    drop(held);
    let mut before = [1, 3];
    until("asked all", || {
        let now = outstanding(&rig);
        assert!(
            now[0] <= before[0] && now[1] <= before[1],
            "{before:?} {now:?}"
        );
        before = now;
        now == [0, 0]
    })
    .await;
    rig.settled(3).await;
    assert_eq!(states(&rig), ["fetched 3", "fetched 3"]);
    rig.stop().await;
}

/// Nothing leads to its editions, so nobody is ever asked about them.
#[tokio::test]
async fn album_without_a_release_is_outstanding_for_neither() {
    let mut rig = onboarding(1, With::Token).await;
    rig.musicbrainz.refuse(&release_id(1), 404);
    rig.start();
    rig.settled(1).await;
    assert_eq!(outstanding(&rig), [0, 0]);
    assert_eq!(states(&rig), ["absent 1", "blocked 1"]);
    until("idle", || activity(&rig) == json!({"state": "idle"})).await;
    rig.stop().await;
}

/// What an older reader was told shows, and is asked for again.
#[tokio::test]
async fn fetched_album_may_be_outstanding() {
    let mut rig = Rig::started(1, With::Token);
    rig.settled(1).await;
    rig.crash(With::Token).await;
    rig.old_reader("musicbrainz");
    rig.old_reader("discogs");
    assert_eq!(states(&rig), ["fetched 1", "fetched 1"]);
    assert_eq!(outstanding(&rig), [1, 1]);
}

#[tokio::test]
async fn every_service_is_named_whether_it_is_asked_or_not() {
    let mut rig = onboarding(1, With::NoLookups).await;
    for (with, told, state) in [
        (With::NoLookups, ["lookups_off 1", "lookups_off 1"], "off"),
        (With::NoMusicBrainz, ["lookups_off 1", "blocked 1"], "idle"),
        (With::NoDiscogs, ["waiting 1", "lookups_off 1"], "idle"),
        (With::NoToken, ["waiting 1", "no_token 1"], "idle"),
    ] {
        rig.crash(with).await;
        assert_eq!(states(&rig), told);
        let expected = u64::from(told[0] == "waiting 1");
        assert_eq!(outstanding(&rig), [expected, 0], "{told:?}");
        assert_eq!(activity(&rig), json!({ "state": state }));
        let status = status(&rig);
        assert_eq!(status["enabled"]["value"], with != With::NoLookups);
        assert_eq!(service(&rig, "musicbrainz").get("token"), None);
        // It is said whether the switches use it or not.
        let token = if with == With::NoToken { "none" } else { "set" };
        assert_eq!(service(&rig, "discogs")["token"], token);
    }
}

/// Both switches off is as good as no lookups for this stage. So is a Discogs
/// without a token, as it is none to ask.
#[tokio::test]
async fn stage_is_off_when_nobody_is_left_to_ask() {
    let fake = FakeMusicBrainz::start();
    let token = Token::find(|_| Some("SENTINEL".to_owned()), Path::new("")).unwrap();
    for (musicbrainz, discogs, has_token, is_off) in [
        (true, true, true, false),
        (false, true, true, false),
        (true, false, false, false),
        (false, false, true, true),
        (false, true, false, true),
    ] {
        let run = crate::Run {
            lookups: Lookups {
                enabled: true,
                musicbrainz,
                discogs,
                ..Default::default()
            },
            discogs: DiscogsRun {
                token: has_token.then(|| token.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let asked = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let source = services_over(asked, policy(""));
        let providers = Providers::lookups(
            &run,
            run.lookups.enabled,
            Some(source),
            &run.artwork.policies().unwrap(),
        );
        assert_eq!(
            providers.credits.unwrap().is_off(),
            is_off,
            "{:?}",
            run.lookups
        );
    }
}

#[tokio::test]
async fn unusable_token_is_not_a_missing_one() {
    let run = |token_is_unusable| DiscogsRun {
        token_is_unusable,
        ..DiscogsRun::default()
    };
    assert_eq!(run(true).token_state(), LookupToken::Unusable);
    assert_eq!(run(false).token_state(), LookupToken::None);
}

/// The call changes nothing that the task goes by, with something to ask.
#[tokio::test]
async fn call_wakes_and_asks_nobody() {
    let rig = onboarding(2, With::Token).await;
    let crediting = rig.core.crediting();
    let all = || {
        let wakes = *crediting.wakes.borrow();
        let known = lock(&crediting.known).answers.is_some();
        let looked_at = lock(&crediting.looked_at).clone();
        let asked = (rig.asked().len(), rig.asked_discogs().len());
        (wakes, known, looked_at, rig.jobs().len(), asked)
    };
    let before = all();
    for _ in 0..3 {
        assert_eq!(outstanding(&rig), [2, 2]);
    }
    assert_eq!(all(), before);
    assert_eq!(told(&rig), [""; 0]);
}

/// When clients are next told of credits is no time that anything is asked at.
#[tokio::test]
async fn time_to_tell_is_not_told_as_a_wait() {
    let rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    until("looked", || {
        lock(&rig.core.crediting().known).answers.is_some()
    })
    .await;
    {
        let mut known = lock(&rig.core.crediting().known);
        known.answers = Some(BTreeMap::new());
        known.told_at = Some(Instant::now());
    }
    let looked = rig
        .core
        .with_library(|_, _| ())
        .map(|()| look(&rig.core, None));
    let Some(Ok(Next::Look { again, asks_at })) = looked else {
        panic!("nothing is left to ask");
    };
    assert!(again.is_some());
    assert_eq!(asks_at, None);
    until("idle", || activity(&rig) == json!({"state": "idle"})).await;
    rig.stop().await;
}

/// A cancelled job holds the next one back, which matters only when there is
/// something to ask.
#[test]
fn hold_alone_is_no_wait() {
    let now = Instant::now();
    let [soon, late] = [10, 60].map(|minutes| now + Duration::from_secs(minutes * 60));
    let nothing = |again| Left {
        again,
        ..Left::default()
    };
    for (again, hold, asks_at) in [
        (None, None, None),
        (None, Some(late), None),
        (Some(soon), None, Some(soon)),
        (Some(soon), Some(late), Some(late)),
        (Some(late), Some(soon), Some(late)),
    ] {
        assert_eq!(nothing(again).asks_at(hold), asks_at);
    }
}

/// What a job that was cancelled left waits for the hold to end.
#[tokio::test]
async fn hold_is_the_wait_of_what_could_be_asked() {
    let rig = onboarding(1, With::Token).await;
    let late = Instant::now() + HOUR;
    let Ok(Next::Look { asks_at, .. }) = look(&rig.core, Some(late)) else {
        panic!("it is on hold");
    };
    assert_eq!(asks_at, Some(late));
    assert!(rig.jobs().is_empty());
}

#[tokio::test]
async fn failed_album_waits_an_hour() {
    let mut rig = onboarding(1, With::Token).await;
    rig.discogs.refuse(edition(1, 3), 400, &[]);
    rig.start();
    rig.settled(1).await;
    until("waiting", || activity(&rig)["state"] == "waiting").await;
    let now = ritornel_engine::Clock::now_ms(&SystemClock);
    let wait = activity(&rig)["nextAtMs"].as_i64().unwrap() - now;
    assert!((3_400_000..=3_600_000).contains(&wait), "{wait}");
    assert_eq!(states(&rig), ["fetched 1", "failed 1"]);
    assert_eq!(outstanding(&rig), [0, 1]);
    rig.stop().await;
}

/// The rest that it had before is over, and is not told once more.
#[tokio::test]
async fn refused_token_is_told_at_once() {
    let mut rig = onboarding(1, With::Token).await;
    rig.discogs.refuse(edition(1, 1), 401, &[]);
    let rested = Instant::now();
    lock(&rig.core.crediting().trouble)
        .rests
        .insert("discogs", rested);
    let held = rig.discogs.hold(edition(1, 1));
    let running = tokio::spawn(pass(&rig).run());
    until("asked", || rig.asked_discogs().len() == 1).await;
    assert_eq!(service(&rig, "discogs")["token"], "set");
    told(&rig);
    drop(held);
    running.await.unwrap();
    assert_eq!(told(&rig), ["lookups"]);
    assert_eq!(rig.core.lookup_hints().rests(), 0);
    assert_eq!(service(&rig, "discogs")["token"], "refused");
    assert_eq!(states(&rig), ["fetched 1", "token_refused 1"]);
    assert_eq!(outstanding(&rig), [0, 1]);
    rig.start();
    rig.settled(1).await;
    until("idle", || activity(&rig) == json!({"state": "idle"})).await;
    rig.stop().await;
}

/// A service that is down is left alone for an hour. The end of that is told
/// also when no album is left that it could be asked about.
#[tokio::test]
async fn rest_is_told_as_it_starts_and_ends() {
    let mut rig = onboarding(5, With::NoToken).await;
    for n in 1..=5 {
        rig.musicbrainz.refuse(&release_id(n), 400);
    }
    let resting = |rig: &Rig| service(rig, "musicbrainz").get("resting").cloned();
    let asked = rig.asked().len();
    let last = rig.read().albums[4].to.value.clone();
    let held = rig.musicbrainz.hold(&last);
    let running = tokio::spawn(pass(&rig).run());
    until("asked about the last", || rig.asked().len() == asked + 5).await;
    assert_eq!(resting(&rig), None);
    told(&rig);
    drop(held);
    running.await.unwrap();
    assert_eq!(told(&rig), ["lookups"]);

    // Without the task that would match the albums again.
    let worker = Worker::start(
        Arc::clone(&rig.core),
        Id::from_bytes([0x7e; 16]),
        ScanSettings::default(),
    );
    let tasks = vec![
        tokio::spawn(run(Arc::clone(&rig.core))),
        tokio::spawn(crate::lookup_hints::run(Arc::clone(&rig.core))),
    ];
    rig.running = Some((worker.unwrap(), tasks));
    let now = ritornel_engine::Clock::now_ms(&SystemClock);
    let rest = resting(&rig).unwrap()["endsAtMs"].as_i64().unwrap() - now;
    assert!((3_400_000..=3_600_000).contains(&rest), "{rest}");
    until("waiting", || activity(&rig)["state"] == "waiting").await;

    rig.tamper("DELETE FROM release_identification");
    rig.core.crediting().wake();
    until("idle", || activity(&rig) == json!({"state": "idle"})).await;
    rig.pass_time(Duration::from_secs(60)).await;
    told(&rig);
    assert!(resting(&rig).is_some());
    rig.pass_time(HOUR).await;
    assert_eq!(told(&rig), ["lookups"]);
    assert_eq!(resting(&rig), None);
    rig.stop().await;
}

/// An album is counted once something was asked about it, and not when it was
/// only put off.
#[tokio::test]
async fn album_that_is_put_off_is_not_told() {
    let rig = onboarding(1, With::NoToken).await;
    let services = rig.core.services.providers.credits.clone().unwrap();
    let source = Arc::clone(&services.sources[0]);
    let album = rig.read().albums.remove(0);
    let is_told = async || {
        rig.core.lookup_hints().sent();
        let mut pass = Pass::new(&rig.core, None, services.clone());
        pass.fetch(&*source, &album).await.unwrap();
        rig.core.lookup_hints().is_owed()
    };
    let rest = |until| {
        let key = key_of(&*source);
        lock(&rig.core.crediting().trouble).rests.insert(key, until);
    };
    rest(Instant::now() + HOUR);
    assert!(!is_told().await);
    rest(Instant::now());
    rig.musicbrainz.refuse(&release_id(1), 400);
    assert!(is_told().await);
    rig.musicbrainz.release(&release_id(1), &described(1, &[]));
    assert!(is_told().await);
}
