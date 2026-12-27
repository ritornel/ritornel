//! What changes while covers are looked for, or between two runs of the server.

use super::*;
use crate::crediting::note_answer;

/// It came in while another was looked up. The archive has its cover, so its names
/// are nobody's business.
#[tokio::test]
async fn new_album_is_identified_before_its_names_are_sent() {
    let fakes = Fakes::start();
    for n in 1..=2 {
        fakes.describes(n, "CD");
        fakes.has_fronts(&format!("release/{}", release_id(n)), &[("1", RED)]);
    }
    fakes.has_albums("search", &[("Album 2", GREEN)]);
    let held = fakes.musicbrainz.hold(&release_id(1));
    let mut rig = Rig::started(1, fakes);
    until("asked which album it is", || {
        !rig.fakes.musicbrainz.seen().is_empty()
    })
    .await;
    write_tagged(&rig.scratch.path().join("music"), "Album 2", &release_id(2));
    rig.rescan();
    until("scanned", || {
        rig.titles().contains(&"Album 2".to_owned()) && !rig.core.is_scanning()
    })
    .await;
    // Nothing can be done for it yet, by the task as by what clients are told.
    let services = rig.core.services.providers.artwork.clone().unwrap();
    assert!(plan(&rig.core, &services).unwrap().now.is_empty());
    let waiting = json!({"kind": "cover", "subjects": 2, "outstanding": 2,
        "states": [{"state": "waiting", "count": 2}]});
    assert_eq!(rig.status()["kinds"][0], waiting);
    drop(held);
    until("covered", || (1..=2).all(|n| rig.source(n).is_some())).await;
    rig.settled().await;
    assert_eq!(rig.source(2).as_deref(), Some("coverartarchive"));
    assert_eq!(rig.fakes.itunes.seen(), []);
    rig.stop().await;
}

/// Nobody after it is asked, and nothing is left to do.
#[tokio::test]
async fn cover_of_a_service_that_is_off_keeps_its_place() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    // The second is never downloaded, and never will be.
    let fronts = [("1", RED), ("2", BLUE)];
    fakes.has_fronts(&format!("release/{}", release_id(1)), &fronts);
    for kind in ["lookup", "search"] {
        fakes.has_albums(kind, &[("Album 1", GREEN)]);
    }
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    let asked = rig.fakes.asked_archive();
    let without = Lookups {
        coverartarchive: false,
        ..ON
    };
    rig.reopen(without, "").await;
    rig.start();
    rig.settled().await;
    assert_eq!(rig.fakes.itunes.seen(), []);
    assert_eq!(rig.fakes.asked_archive(), asked);
    assert_eq!(rig.source(1).as_deref(), Some("coverartarchive"));
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.status()["kinds"][0]["outstanding"], 0);
    rig.stop().await;
}

/// It is passed over for the next one, and nothing asks for it again and again.
#[tokio::test]
async fn offer_without_an_address_is_never_downloaded() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let fronts = [("1", RED), ("2", GREEN)];
    fakes.has_fronts(&format!("release/{}", release_id(1)), &fronts);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.stop().await;
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    db.execute_batch(
        "DELETE FROM artwork_display;
         UPDATE artwork_offer SET address = NULL, status = 'pending', image_id = NULL
         WHERE source_order = 0",
    )
    .unwrap();
    drop(db);
    rig.reopen(ON, "").await;
    rig.start();
    until("covered again", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, GREEN));
    let asked = rig.fakes.asked_archive();
    assert_eq!(asked[1..], ["/1-1200.jpg", "/2-1200.jpg"]);
    assert_eq!(rig.status()["kinds"][0]["outstanding"], 0);
    rig.stop().await;
}

/// iTunes is still asked by barcode, and does not take names.
#[tokio::test]
async fn cover_by_names_keeps_its_place_once_none_are_sent() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.prints(1, Some(BLUE));
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[]);
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[]);
    fakes.has_albums("search", &[("Album 1", GREEN)]);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    let asked = rig.fakes.asked_itunes();
    let without = Lookups {
        itunes_names: false,
        ..ON
    };
    rig.reopen(without, "").await;
    rig.start();
    rig.settled().await;
    assert_eq!(rig.source(1).as_deref(), Some("itunes"));
    assert_eq!(rig.fakes.asked_itunes(), asked);
    assert_eq!(rig.fakes.asked_pictures_of_discogs(), 0);
    assert_eq!(rig.status()["kinds"][0]["outstanding"], 0);
    rig.stop().await;
}

/// The settings that leave Discogs alone to be asked for pictures.
const DISCOGS: Lookups = Lookups {
    coverartarchive: false,
    itunes: false,
    ..ON
};

/// The download waits behind a question about another album, whose answer is that
/// the token is refused.
#[tokio::test]
async fn waiting_download_is_not_sent_once_the_token_is_refused() {
    let fakes = Fakes::start();
    for n in 1..=2 {
        fakes.describes(n, "CD");
    }
    fakes.prints(1, Some(BLUE));
    fakes.discogs.refuse(edition(2, 1), 401, &[]);
    let mut rig = matched(1, fakes).await;
    rig.reopen(DISCOGS, "").await;
    write_tagged(&rig.scratch.path().join("music"), "Album 2", &release_id(2));
    let held = rig.fakes.discogs.hold(edition(2, 1));
    rig.start_without_covers();
    rig.rescan();
    let asked = format!("/releases/{}", edition(2, 1));
    until("asked about the second", || {
        rig.fakes.discogs.seen().iter().any(|of| of.path == asked)
    })
    .await;
    rig.start_covers();
    // Next is its download.
    until("had an offer", || rig.offers() == ["pending"]).await;
    drop(held);
    until("refused", || {
        let status = rig.call("lookups.status", json!({}));
        let services = status["services"].as_array().unwrap().clone();
        services.iter().any(|of| of["token"] == "refused")
    })
    .await;
    until("idle", || rig.status()["activity"]["state"] == "idle").await;
    assert_eq!(rig.fakes.asked_pictures_of_discogs(), 0);
    assert_eq!(rig.offers(), ["pending"]);
    assert_eq!(rig.source(1), None);
    rig.stop().await;
}

/// The same where the service is left alone for an hour from then on.
#[tokio::test]
async fn waiting_download_is_not_sent_once_the_service_rests() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.prints(1, Some(BLUE));
    let mut rig = matched(1, fakes).await;
    rig.reopen(DISCOGS, "").await;
    let core = Arc::clone(&rig.core);
    let held = rig.fakes.discogs.hold(123);
    let client = core
        .services
        .providers
        .credits
        .as_ref()
        .unwrap()
        .sources
        .last()
        .unwrap()
        .clone();
    let flight = tokio::spawn(async move {
        let id = ExternalId::new("discogs:release", "123");
        client.release_credits(&id, Priority::Interactive).await
    });
    until("in flight", || {
        rig.fakes
            .discogs
            .seen()
            .iter()
            .any(|of| of.path == "/releases/123")
    })
    .await;
    rig.start();
    until("waiting to download", || rig.offers() == ["pending"]).await;
    assert_eq!(rig.offers(), ["pending"]);
    let failed: Result<(), _> = Err(SourceError::source("Discogs failed"));
    let outages =
        (0..5).filter_map(|_| note_answer(&core, "discogs", false, failed.as_ref().err()));
    assert_eq!(outages.count(), 1);
    drop(held);
    let _ = flight.await.unwrap();
    until("waiting", || rig.status()["activity"]["state"] == "waiting").await;
    assert_eq!(rig.fakes.asked_pictures_of_discogs(), 0);
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    until("covered", || rig.source(1).is_some()).await;
    rig.stop().await;
}

/// With lookups off nothing else would take its cover away.
#[tokio::test]
async fn undone_match_takes_its_cover_with_it_while_lookups_are_off() {
    let fakes = Fakes::start();
    fakes.musicbrainz.refuse(&release_id(1), 404);
    fakes.has_albums("search", &[("Album 1", GREEN)]);
    fakes.has_fronts(&format!("release/{}", release_id(2)), &[("1", RED)]);
    let mut rig = Rig::started(1, fakes);
    until("covered by its names", || rig.source(1).is_some()).await;
    rig.settled().await;
    rig.fakes.describes(2, "CD");
    let decision = rig.choose(2).await;
    until("covered by its match", || {
        rig.source(1).as_deref() == Some("coverartarchive")
    })
    .await;
    rig.settled().await;
    let asked = (
        rig.fakes.asked_archive(),
        rig.fakes.itunes.seen(),
        rig.fakes.musicbrainz.seen().len(),
    );
    rig.reopen(OFF, "").await;
    let fetched = json!([{"state": "fetched", "count": 1}]);
    assert_eq!(rig.status()["kinds"][0]["states"], fetched);
    let undo = json!({
        "commandId": CommandId::from(Id::from_bytes([0xd3; 16])), "decisionId": decision,
    });
    rig.call("identification.undo", undo);
    let page = rig.call("albums.get", json!({"ref": rig.tile(1)["ref"]}));
    assert_eq!(page.get("coverSource"), None);
    assert_eq!(rig.page(1).tile.image_id, None);
    let off = json!([{"state": "lookups_off", "count": 1}]);
    assert_eq!(rig.status()["kinds"][0]["states"], off);
    // What its names found is there for when lookups are on.
    let by_names = "SELECT status FROM artwork_offer WHERE key_kind = 'names'";
    assert_eq!(rig.rows(by_names), ["stored"]);
    let now = (
        rig.fakes.asked_archive(),
        rig.fakes.itunes.seen(),
        rig.fakes.musicbrainz.seen().len(),
    );
    assert_eq!(now, asked);
}

/// A client finds out that the cache has lost a cover. The counts are others then,
/// though nobody is asked.
#[tokio::test]
async fn lost_cover_is_counted_while_lookups_are_off() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[("1", RED)]);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    rig.reopen(OFF, "").await;
    let art = rig.page(1).tile.image_id.unwrap();
    for entry in std::fs::read_dir(rig.scratch.path().join("data/cache/pictures")).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    assert!(!rig.core.lookup_hints().is_owed());
    let lost = rig.core.cover(art.into(), 64).await;
    assert_eq!(lost, Err(crate::NoCover::NotFound));
    assert!(rig.core.lookup_hints().is_owed());
}

impl Fakes {
    fn asked_pictures_of_discogs(&self) -> usize {
        let seen = self.discogs.seen();
        seen.iter().filter(|of| of.path.contains("picture")).count()
    }
}

impl Rig {
    fn titles(&self) -> Vec<String> {
        self.rows("SELECT coalesce(display_title, '') FROM release WHERE tile_key IS NOT NULL")
    }

    fn offers(&self) -> Vec<String> {
        self.rows("SELECT status FROM artwork_offer")
    }
}

/// A long wait at the archive must not hold up independent covers.
#[tokio::test]
async fn archive_wait_leaves_itunes_free_before_and_after_restart() {
    let fakes = Fakes::start();
    fakes.describes(2, "CD");
    fakes.musicbrainz.refuse(&release_id(1), 404);
    fakes.musicbrainz.refuse(&release_id(3), 404);
    fakes.has_albums("search", &[("Album 1", GREEN), ("Album 3", BLUE)]);
    let path = format!("release/{}", release_id(2));
    let held = fakes.archive.hold(&path);
    fakes
        .archive
        .refuse_once(path, 429, &[("Retry-After", "3600")]);
    let mut rig = matched(2, fakes).await;
    rig.call("albums.get", json!({"ref": rig.tile(2)["ref"]}));
    rig.start();
    until("archive started", || !rig.fakes.asked_archive().is_empty()).await;
    assert!(rig.fakes.asked_itunes().is_empty());
    drop(held);
    until("independent cover", || {
        rig.source(1).as_deref() == Some("itunes")
    })
    .await;
    assert_eq!(rig.source(2), None);
    rig.reopen(ON, "").await;
    let status = rig.call("lookups.status", json!({}));
    assert!(status["services"][1]["resting"]["endsAtMs"].is_number());
    write_tagged(&rig.scratch.path().join("music"), "Album 3", &release_id(3));
    rig.start();
    rig.rescan();
    until("third album", || {
        rig.titles().contains(&"Album 3".to_owned())
    })
    .await;
    until("cover after restart", || {
        rig.source(3).as_deref() == Some("itunes")
    })
    .await;
    assert_eq!(rig.fakes.asked_archive().len(), 1);
    assert_eq!(rig.source(2), None);
    rig.stop().await;
}

/// The request that begins a cooldown waits for its end, and not for the hour of what
/// failed: the list of an album's pictures, and the download of one.
#[tokio::test]
async fn refused_request_is_asked_again_when_the_cooldown_ends() {
    let list = format!("release/{}", release_id(1));
    for refused in [&list, "1-1200.jpg"] {
        let fakes = Fakes::start();
        fakes.describes(1, "CD");
        fakes.has_fronts(&list, &[("1", RED)]);
        fakes
            .archive
            .refuse_once(refused.to_owned(), 429, &[("Retry-After", "120")]);
        let mut rig = matched(1, fakes).await;
        rig.start();
        let times = || {
            let asked = rig.fakes.asked_archive();
            asked.iter().filter(|path| path.ends_with(refused)).count()
        };
        until("refused", || times() == 1).await;
        rig.settled().await;
        assert!(lock(&rig.core.artwork().tried).is_empty(), "{refused}");
        assert_eq!((times(), rig.source(1)), (1, None));
        rig.pass_time(Duration::from_secs(121)).await;
        until("covered", || rig.source(1).is_some()).await;
        assert_eq!(times(), 2);
        assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
        rig.stop().await;
    }
}

#[tokio::test]
async fn paused_archive_keeps_its_place_without_a_token_error() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let mut rig = matched(1, fakes).await;
    rig.core
        .with_stores(|s| s.server().pause_provider(Some("coverartarchive"), true))
        .unwrap()
        .unwrap();
    rig.reopen(ON, "").await;
    let offers = rig.chooser(1);
    assert_eq!(offers["keys"][0]["state"], "not_now");
    let services = rig.core.services.providers.artwork.as_ref().unwrap();
    let pending = plan(&rig.core, services).unwrap();
    assert!(pending.now.is_empty());
    assert_eq!(pending.asks_at, None);
    assert!(rig.fakes.asked_itunes().is_empty());
    assert!(rig.fakes.asked_archive().is_empty());
}

#[tokio::test]
async fn credit_wake_between_redirects_does_not_restart_the_download() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let path = format!("release/{}", release_id(1));
    fakes
        .archive
        .reply(path.clone(), 302, &[("Location", "/list")], "");
    fakes.has_fronts("list", &[("1", RED)]);
    let held = fakes.archive.hold(&path);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("first archive hop", || {
        !rig.fakes.asked_archive().is_empty()
    })
    .await;
    rig.core.artwork().wake();
    drop(held);
    until("cover", || rig.source(1).is_some()).await;
    let sent = rig.fakes.asked_archive();
    assert_eq!(sent.iter().filter(|p| p.ends_with(&path)).count(), 1);
    assert!(sent.iter().any(|p| p == "/list"));
    rig.stop().await;
}
