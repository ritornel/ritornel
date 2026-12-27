//! What `lookups.status` says of covers, and that it changes nothing.

use super::*;

#[tokio::test]
async fn stage_counts_each_album_once() {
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
    let kinds = |states: Value, outstanding: u32| {
        json!({"kind": "cover", "subjects": 3, "states": states,
            "outstanding": outstanding})
    };
    // Nothing runs yet.
    let waiting = json!([{"state": "waiting", "count": 3}]);
    assert_eq!(rig.status()["kinds"][0], kinds(waiting, 3));
    assert_eq!(rig.status()["activity"], json!({"state": "idle"}));
    rig.start();
    rig.settled().await;
    let states = json!([{"state": "fetched", "count": 1}, {"state": "absent", "count": 1},
        {"state": "failed", "count": 1}]);
    assert_eq!(rig.status()["kinds"][0], kinds(states, 1));
    assert_eq!(rig.status()["activity"]["state"], "waiting");
    assert_eq!(
        rig.status()["searchByNames"],
        json!({"value": true, "setBy": "default"})
    );
    // A hub that asks nobody shows what it has.
    rig.reopen(OFF, "").await;
    let states = json!([{"state": "fetched", "count": 1}, {"state": "lookups_off", "count": 2}]);
    assert_eq!(rig.status()["kinds"][0], kinds(states, 0));
    assert_eq!(rig.status()["activity"], json!({"state": "off"}));
}

/// It is said while a service is asked, and clients hear of it.
#[tokio::test]
async fn stage_is_running_while_a_service_is_asked() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let path = format!("release/{}", release_id(1));
    fakes.has_fronts(&path, &[("1", RED)]);
    let held = fakes.archive.hold(&path);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("asked", || !rig.fakes.asked_archive().is_empty()).await;
    assert_eq!(rig.status()["activity"], json!({"state": "running"}));
    rig.session.drain();
    drop(held);
    until("covered", || rig.source(1).is_some()).await;
    until("idle", || {
        rig.status()["activity"] == json!({"state": "idle"})
    })
    .await;
    let hinted = rig.session.drain().into_iter().any(|frame| {
        let Frame::Notification(event) = frame else {
            return false;
        };
        event.params.unwrap()["topic"] == "lookups"
    });
    assert!(hinted);
    // It has no job.
    let jobs = rig.rows_of_jobs();
    assert!(!jobs.iter().any(|kind| kind.contains("art")), "{jobs:?}");
    rig.stop().await;
}

/// Asking how far it is neither wakes the task nor puts an album first.
#[tokio::test]
async fn status_changes_nothing() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let rig = matched(1, fakes).await;
    let wakes = rig.core.artwork().wakes.subscribe();
    for _ in 0..3 {
        rig.status();
    }
    assert!(!wakes.has_changed().unwrap());
    let shown = rig.core.artwork().shown.subscribe();
    assert_eq!(*lock(&rig.core.artwork().looked_at), None);
    assert_eq!(rig.fakes.asked_archive(), [""; 0]);
    rig.call("albums.get", json!({"ref": rig.tile(1)["ref"]}));
    assert!(wakes.has_changed().unwrap());
    // It is no other cover, so no player is told again what plays.
    assert!(!shown.has_changed().unwrap());
    assert!(lock(&rig.core.artwork().looked_at).is_some());
}

#[tokio::test]
async fn services_are_named_with_their_switches() {
    let lookups = Lookups {
        coverartarchive: false,
        itunes_names: false,
        ..OFF
    };
    let rig = Rig::with(1, Fakes::start(), lookups, "");
    let status = rig.call("lookups.status", json!({}));
    let services = status["services"].as_array().unwrap();
    let keys: Vec<_> = services
        .iter()
        .map(|of| of["key"].as_str().unwrap())
        .collect();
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
        services[1],
        json!({"key": "coverartarchive", "name": "Cover Art Archive",
            "on": {"value": false, "setBy": "default"}, "paceMs": 1_100,
            "url": {"value": "https://coverartarchive.org/", "setBy": "default"}})
    );
    assert_eq!(services[2]["paceMs"], 3_200);
    assert_eq!(services[2]["url"]["value"], "https://itunes.apple.com/");
    assert_eq!(status["artwork"]["searchByNames"]["value"], false);
}

/// Thirty days later a service that had nothing is asked again. Until then the
/// stage is idle.
#[tokio::test]
async fn nothing_there_is_asked_again_after_its_days() {
    let fakes = Fakes::start();
    fakes.musicbrainz.refuse(&release_id(1), 404);
    let mut rig = Rig::started(1, fakes);
    until("asked", || !rig.fakes.asked_itunes().is_empty()).await;
    rig.settled().await;
    assert_eq!(rig.status()["activity"], json!({"state": "idle"}));
    assert_eq!(
        rig.status()["kinds"][0]["states"],
        json!([{"state": "absent", "count": 1}])
    );
    let services = rig.core.services.providers.artwork.clone().unwrap();
    let plan = plan(&rig.core, &services).unwrap();
    let ahead = plan.asks_again.unwrap() - Instant::now();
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

impl Rig {
    fn rows_of_jobs(&self) -> Vec<String> {
        let jobs = self.core.with_stores(|stores| stores.server().jobs(100));
        let jobs = jobs.unwrap().unwrap();
        jobs.into_iter().map(|job| job.kind).collect()
    }
}
