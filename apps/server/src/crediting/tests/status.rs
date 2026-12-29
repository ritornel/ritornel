//! What `library.coverage` and `providers.list` say of the credits while they are fetched.

use std::collections::BTreeSet;

use ritornel_contract::{CredentialState, ProviderCapability, Topic};

use super::*;

fn service(rig: &Rig, key: &str) -> Value {
    let list = rig.call("providers.list", json!({}));
    let providers = list["providers"].as_array().unwrap().iter();
    providers
        .clone()
        .find(|of| of["key"] == key)
        .unwrap()
        .clone()
}

/// How many releases each provider is still to be asked about.
fn outstanding(rig: &Rig) -> [u64; 2] {
    let providers = rig.coverage()["providers"].clone();
    [0, 1].map(|nth: usize| providers[nth]["outstanding"].as_u64().unwrap())
}

/// How many releases each provider is how far with, as `fetched 1, waiting 2`.
fn states(rig: &Rig) -> [String; 2] {
    let coverage = rig.coverage();
    [0, 1].map(|nth: usize| {
        let provider = &coverage["providers"][nth];
        let counts = provider["states"].as_array().unwrap().iter();
        let counts = counts.map(|of| of["count"].as_u64().unwrap());
        assert_eq!(counts.sum::<u64>(), coverage["total"], "{coverage}");
        crate::testing::states(provider)
    })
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

/// Matched albums of which nothing is stored that a service said, and no reconciler
/// running.
async fn onboarding(albums: u32, with: With) -> Rig {
    let mut rig = Rig::started(albums, With::NoToken);
    rig.settled(albums as usize).await;
    rig.crash(with).await;
    rig.tamper("DELETE FROM credit_document; DELETE FROM credit_album");
    rig.session.subscribe(&[Topic::Library, Topic::Providers]);
    rig
}

#[tokio::test]
async fn counts_move_with_each_album() {
    let mut rig = onboarding(2, With::NoToken).await;
    assert_eq!(outstanding(&rig), [2, 0]);
    assert_eq!(states(&rig), ["waiting 2", "no_credential 2"]);
    let second = rig.read().albums[1].to.value.clone();
    let asked = rig.asked().len();
    let held = rig.musicbrainz.hold(&second);
    rig.start();
    until("asked about the second", || rig.asked().len() == asked + 2).await;
    assert_eq!(outstanding(&rig), [1, 0]);
    assert_eq!(states(&rig), ["fetched 1, waiting 1", "no_credential 2"]);
    let active = service(&rig, "musicbrainz")["active"].clone();
    assert_eq!(active[0]["priority"], "background");
    // The library's own event waits half a minute.
    until("told", || {
        let told = told(&rig);
        assert!(!told.contains(&"library".to_owned()));
        told.contains(&"providers".to_owned())
    })
    .await;
    drop(held);
    rig.settled(2).await;
    assert_eq!(outstanding(&rig), [0, 0]);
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
    // The last is left for both, though Discogs cannot be asked about it yet.
    until("asked about the others", || outstanding(&rig) == [1, 1]).await;
    drop(held);
    let mut before = [1, 1];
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
async fn every_provider_is_named_whether_it_is_asked_or_not() {
    let mut rig = onboarding(1, With::NoLookups).await;
    for (with, told, of_both) in [
        (With::NoLookups, ["off 1", "off 1"], "off 1"),
        (With::NoMusicBrainz, ["off 1", "blocked 1"], "blocked 1"),
        (With::NoDiscogs, ["waiting 1", "off 1"], "waiting 1"),
        (With::NoToken, ["waiting 1", "no_credential 1"], "waiting 1"),
    ] {
        rig.crash(with).await;
        assert_eq!(states(&rig), told);
        assert_eq!(crate::testing::states(&rig.coverage()), of_both);
        let expected = u64::from(told[0] == "waiting 1");
        assert_eq!(outstanding(&rig), [expected, 0], "{told:?}");
        let list = rig.call("providers.list", json!({}));
        assert_eq!(list["enabled"]["value"], with != With::NoLookups);
        assert_eq!(service(&rig, "musicbrainz").get("credential"), None);
        // It is said whether the switches use it or not.
        let state = if with == With::NoToken { "none" } else { "set" };
        assert_eq!(service(&rig, "discogs")["credential"]["state"], state);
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
        let providers = Providers::of(
            &run,
            run.lookups.enabled,
            Some(source),
            &run.artwork.policies().unwrap(),
        );
        let why = providers.why_nobody(&ProviderCapability::Credits, &BTreeSet::new());
        assert_eq!(why.is_some(), is_off, "{:?}", run.lookups);
    }
}

/// An album that is still to be matched says of each provider what one that is matched
/// says: why it is not asked, before that it waits.
#[tokio::test]
async fn album_without_a_match_says_what_is_in_the_way() {
    let rig = Rig::new(1, With::NoToken);
    assert_eq!(states(&rig), ["waiting 1", "no_credential 1"]);
    assert_eq!(outstanding(&rig), [1, 0]);
    crate::testing::pause(&rig.core, Some("musicbrainz"), true);
    assert_eq!(states(&rig), ["paused 1", "no_credential 1"]);
    assert_eq!(outstanding(&rig), [1, 0]);

    let rig = Rig::new(1, With::Token);
    assert_eq!(states(&rig), ["waiting 1", "waiting 1"]);
    lock(&rig.core.reconciler().availability)
        .denied
        .insert("discogs");
    assert_eq!(states(&rig), ["waiting 1", "credential_refused 1"]);
    assert_eq!(outstanding(&rig), [1, 0]);

    let rig = Rig::new(1, With::NoDiscogs);
    assert_eq!(states(&rig), ["waiting 1", "off 1"]);
    let rig = Rig::new(1, With::NoLookups);
    assert_eq!(states(&rig), ["off 1", "off 1"]);
}

#[tokio::test]
async fn unusable_token_is_not_a_missing_one() {
    let run = |token_is_unusable| DiscogsRun {
        token_is_unusable,
        ..DiscogsRun::default()
    };
    assert_eq!(run(true).credential_state(), CredentialState::Unusable);
    assert_eq!(run(false).credential_state(), CredentialState::None);
}

/// The call changes nothing that the reconciler goes by, with something to ask.
#[tokio::test]
async fn call_wakes_and_asks_nobody() {
    let rig = onboarding(2, With::Token).await;
    let crediting = rig.core.crediting();
    let all = || {
        let wakes = rig.core.reconciler().woken().borrow().clone();
        let known = lock(&crediting.known).answers.is_some();
        let in_view = lock(&crediting.in_view).clone();
        let asked = (rig.asked().len(), rig.asked_discogs().len());
        (wakes, known, in_view, asked)
    };
    let before = all();
    for _ in 0..3 {
        assert_eq!(outstanding(&rig), [2, 2]);
        let of = json!({"measure": "credits", "state": "waiting"});
        let subjects = rig.call("library.coverageSubjects", of)["subjects"].clone();
        assert_eq!(subjects.as_array().unwrap().len(), 2);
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
    let plan = rig.plan();
    assert!(plan.looks_at.is_some());
    assert_eq!(plan.asks_at, None);
    rig.stop().await;
}

#[tokio::test]
async fn failed_album_waits_an_hour() {
    let mut rig = onboarding(1, With::Token).await;
    rig.discogs.refuse(edition(1, 3), 400, &[]);
    rig.start();
    rig.settled(1).await;
    let now = ritornel_engine::Clock::now_ms(&SystemClock);
    let wait = rig.coverage()["earliestRetryAtMs"].as_i64().unwrap() - now;
    assert!((3_400_000..=3_600_000).contains(&wait), "{wait}");
    assert_eq!(states(&rig), ["fetched 1", "failed 1"]);
    assert_eq!(outstanding(&rig), [0, 1]);
    rig.stop().await;
}

/// The rest that it had before is over, and is not told once more.
#[tokio::test]
async fn refused_token_is_told() {
    let mut rig = onboarding(1, With::Token).await;
    rig.discogs.refuse(edition(1, 1), 401, &[]);
    let rested = Instant::now();
    lock(&rig.core.reconciler().availability)
        .rests
        .insert("discogs", rested);
    let held = rig.discogs.hold(edition(1, 1));
    let core = Arc::clone(&rig.core);
    let running = tokio::spawn(async move { fetch_all(&core).await });
    until("asked", || rig.asked_discogs().len() == 1).await;
    assert_eq!(service(&rig, "discogs")["credential"]["state"], "set");
    rig.core.provider_hints().take_owed();
    drop(held);
    running.await.unwrap();
    assert!(rig.core.provider_hints().take_owed());
    assert_eq!(rig.core.provider_hints().rests(), 0);
    assert_eq!(service(&rig, "discogs")["credential"]["state"], "refused");
    assert_eq!(states(&rig), ["fetched 1", "credential_refused 1"]);
    assert_eq!(outstanding(&rig), [0, 1]);
    rig.start();
    rig.settled(1).await;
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
    let resting = |rig: &Rig| {
        let waits = service(rig, "musicbrainz")["waits"].clone();
        let wait = waits.get(0).cloned();
        wait.inspect(|wait| assert_eq!(wait["cause"], "hub"))
    };
    let asked = rig.asked().len();
    let last = rig.read().albums[4].to.value.clone();
    let held = rig.musicbrainz.hold(&last);
    let core = Arc::clone(&rig.core);
    let running = tokio::spawn(async move { fetch_all(&core).await });
    until("asked about the last", || rig.asked().len() == asked + 5).await;
    assert_eq!(resting(&rig), None);
    rig.core.provider_hints().take_owed();
    drop(held);
    running.await.unwrap();
    assert!(rig.core.provider_hints().take_owed());

    let worker = Worker::start(
        Arc::clone(&rig.core),
        Id::from_bytes([0x7e; 16]),
        ScanSettings::default(),
    );
    let tasks = vec![
        tokio::spawn(crate::reconciler::run(Arc::clone(&rig.core), policy(""))),
        tokio::spawn(crate::provider_hints::run(Arc::clone(&rig.core))),
    ];
    rig.running = Some((worker.unwrap(), tasks));
    let now = ritornel_engine::Clock::now_ms(&SystemClock);
    let rest = resting(&rig).unwrap()["endsAtMs"].as_i64().unwrap() - now;
    assert!((3_400_000..=3_600_000).contains(&rest), "{rest}");
    rig.settled(5).await;

    rig.tamper("DELETE FROM release_identification");
    rig.wake();
    rig.pass_time(Duration::from_secs(60)).await;
    told(&rig);
    assert!(resting(&rig).is_some());
    rig.pass_time(HOUR).await;
    until("told the rest ended", || rig.session.unsent() > 0).await;
    assert_eq!(told(&rig), ["providers"]);
    assert_eq!(resting(&rig), None);
    rig.stop().await;
}

/// An album is counted once something was asked about it, and not when it was
/// only put off.
#[tokio::test]
async fn album_that_is_put_off_is_not_told() {
    let rig = onboarding(1, With::NoToken).await;
    let services = rig.core.providers().credits.clone().unwrap();
    let source = Arc::clone(&services.sources[0]);
    let album = rig.read().albums.remove(0);
    let is_told = async || {
        rig.core.provider_hints().take_owed();
        let mut fetching = Fetching {
            wakes: rig.core.reconciler().woken(),
            core: &rig.core,
            services: services.clone(),
        };
        fetching.fetch(&*source, &album).await.unwrap();
        rig.core.provider_hints().take_owed()
    };
    let rest = |until| {
        let key = key_of(&*source);
        lock(&rig.core.reconciler().availability)
            .rests
            .insert(key, until);
    };
    rest(Instant::now() + HOUR);
    assert!(!is_told().await);
    rest(Instant::now());
    rig.musicbrainz.refuse(&release_id(1), 400);
    assert!(is_told().await);
    rig.musicbrainz.release(&release_id(1), &described(1, &[]));
    assert!(is_told().await);
}
