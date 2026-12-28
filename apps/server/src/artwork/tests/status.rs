//! What `library.coverage` says of covers, and that it changes nothing.

use ritornel_contract::CoverageState;

use super::*;

#[tokio::test]
async fn each_album_is_counted_once() {
    let fakes = Fakes::start();
    for n in 1..=3 {
        fakes.describes(n, "CD");
        fakes.has_fronts(&format!("release-group/{}", group_id(n)), &[]);
    }
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[("1", RED)]);
    fakes.has_fronts(&format!("release/{}", release_id(2)), &[]);
    let failing = format!("release/{}", release_id(3));
    fakes.archive.reply(failing, 500, &JSON, "{}");
    let mut rig = matched(3, fakes).await;
    let counts = |rig: &Rig| {
        let covers = rig.covers();
        let count = |name: &str| covers[name].as_u64().unwrap();
        (states(&covers), count("covered"), count("outstanding"))
    };
    // Nothing runs yet.
    assert_eq!(counts(&rig), ("waiting 3".to_owned(), 0, 3));
    rig.start();
    rig.settled().await;
    let settled = "fetched 1, failed 1, absent 1".to_owned();
    assert_eq!(counts(&rig), (settled, 1, 1));
    assert!(rig.covers()["earliestRetryAtMs"].is_number());
    // Its page says why, and for whom.
    let page = json!({"measure": "covers", "state": "failed"});
    let page = rig.call("library.coverageSubjects", page);
    let subject = &page["subjects"][0];
    assert_eq!(subject["title"], "Album 3");
    assert_eq!(subject["failure"]["provider"], "coverartarchive");
    assert!(page.get("nextCursor").is_none());
    // A hub that asks nobody shows what it has.
    rig.reopen(OFF, "").await;
    assert_eq!(counts(&rig), ("fetched 1, off 2".to_owned(), 1, 0));
}

/// It is said while a provider is asked, and clients hear of it.
#[tokio::test]
async fn request_under_way_is_listed() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let path = format!("release/{}", release_id(1));
    fakes.has_fronts(&path, &[("1", RED)]);
    let held = fakes.archive.hold(&path);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("asked", || !rig.fakes.asked_archive().is_empty()).await;
    let active = rig.provider("coverartarchive")["active"].clone();
    assert_eq!(active.as_array().unwrap().len(), 1);
    assert_eq!(active[0]["priority"], "background");
    rig.session.drain();
    drop(held);
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert_eq!(rig.provider("coverartarchive")["active"], json!([]));
    let is_hint = |frame: Frame| {
        let Frame::Notification(event) = frame else {
            return false;
        };
        event.params.unwrap()["topic"] == "providers"
    };
    until("told", || rig.session.drain().into_iter().any(is_hint)).await;
    // It has no job.
    let jobs = rig.rows_of_jobs();
    assert!(!jobs.iter().any(|kind| kind.contains("art")), "{jobs:?}");
    rig.stop().await;
}

/// Neither how far it is nor a page wakes the task or puts an album first. That is for a
/// client that has it open.
#[tokio::test]
async fn only_focus_puts_an_album_first() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let rig = matched(1, fakes).await;
    let wakes = rig.core.reconciler().woken();
    let of = rig.tile(1)["ref"].clone();
    for _ in 0..3 {
        rig.covers();
        rig.call(
            "library.coverageSubjects",
            json!({"measure": "covers", "state": "waiting"}),
        );
        rig.call("albums.get", json!({ "ref": of }));
        rig.call("albums.credits", json!({ "ref": of }));
        rig.call("artists.get", json!({"artistId": rig.artist_of(1)}));
    }
    assert!(!wakes.has_changed().unwrap());
    let shown = rig.core.artwork().shown.subscribe();
    rig.focus(1);
    assert!(wakes.has_changed().unwrap());
    assert_eq!(rig.fakes.asked_archive(), [""; 0]);
    // It is no other cover, so no player is told again what plays.
    assert!(!shown.has_changed().unwrap());
}

/// What it is matched to would lead to a cover, which nobody is asked for then.
#[tokio::test]
async fn unidentified_album_waits_for_no_cover_that_nobody_is_asked_for() {
    let rig = Rig::new(1, Fakes::start());
    let told = || {
        let covers = rig.covers();
        (states(&covers), covers["outstanding"].clone())
    };
    assert_eq!(told(), ("waiting 1".into(), json!(1)));
    for key in ["coverartarchive", "itunes", "discogs"] {
        rig.sets(json!({"key": key, "on": false}));
    }
    assert_eq!(told(), ("off 1".into(), json!(0)));
    rig.sets(json!({"key": "musicbrainz", "pause": true}));
    assert_eq!(told(), ("off 1".into(), json!(0)));
    assert_eq!(rig.coverage("identification")["outstanding"], 1);
}

#[tokio::test]
async fn providers_are_named_with_their_switches() {
    let lookups = Lookups {
        coverartarchive: false,
        itunes_names: false,
        ..OFF
    };
    let rig = Rig::with(1, Fakes::start(), lookups, "");
    let list = rig.call("providers.list", json!({}));
    let providers = list["providers"].as_array().unwrap().iter();
    let keys: Vec<_> = providers.map(|of| of["key"].as_str().unwrap()).collect();
    assert_eq!(
        keys,
        [
            "musicbrainz",
            "coverartarchive",
            "itunes",
            "fanarttv",
            "theaudiodb",
            "wikimedia",
            "discogs"
        ]
    );
    assert_eq!(
        rig.provider("coverartarchive"),
        json!({"key": "coverartarchive", "name": "Cover Art Archive",
            "capabilities": ["covers"],
            "on": {"value": false, "setBy": "default"}, "paceMs": 1_100,
            "url": {"value": "https://coverartarchive.org/", "setBy": "default"},
            "options": {}, "pause": false, "waits": [], "active": []})
    );
    let itunes = rig.provider("itunes");
    assert_eq!(itunes["paceMs"], 3_200);
    assert_eq!(itunes["url"]["value"], "https://itunes.apple.com/");
    assert_eq!(itunes["options"]["searchByNames"]["value"], false);
}

/// Thirty days later a service that had nothing is asked again.
#[tokio::test]
async fn nothing_there_is_asked_again_after_its_days() {
    let fakes = Fakes::start();
    fakes.musicbrainz.refuse(&release_id(1), 404);
    let mut rig = Rig::started(1, fakes);
    until("asked", || !rig.fakes.asked_itunes().is_empty()).await;
    rig.settled().await;
    assert_eq!(states(&rig.covers()), "absent 1");
    let plan = rig.plan();
    let ahead = plan.looks_at.unwrap() - Instant::now();
    let days = Duration::from_secs(30 * 24 * 60 * 60);
    assert!(ahead <= days && ahead > days - HOUR, "{ahead:?}");
    assert_eq!(plan.asks_at, None);
    // As if it had been said that long ago.
    rig.stop().await;
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    db.execute("UPDATE artwork_lookup SET asked_at_ms = 0", [])
        .unwrap();
    drop(db);
    rig.fakes.has_albums("search", &[("Album 1", GREEN)]);
    rig.reopen(ON, "").await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    assert_eq!(rig.fakes.asked_itunes().len(), 2);
    rig.stop().await;
}

/// An album that nothing leads anywhere from is no album that nobody has a cover of.
#[tokio::test]
async fn far_tells_absent_from_never_asked() {
    let fakes = Fakes::start();
    fakes.musicbrainz.refuse(&release_id(1), 404);
    let off = Lookups {
        itunes_names: false,
        ..ON
    };
    let mut rig = Rig::with(1, fakes, off, "");
    rig.start();
    rig.settled().await;
    assert_eq!(
        rig.covers()["states"][0]["state"],
        CoverageState::Blocked.as_str()
    );
    rig.stop().await;
}

impl Rig {
    fn rows_of_jobs(&self) -> Vec<String> {
        let jobs = self.core.with_stores(|stores| stores.server().jobs(100));
        let jobs = jobs.unwrap().unwrap();
        jobs.into_iter().map(|job| job.kind).collect()
    }

    /// The first artist of the library.
    fn artist_of(&self, _: u32) -> Value {
        self.call("artists.list", json!({}))["items"][0]["artistId"].clone()
    }
}
