//! Covers that are small, or not square.

use super::*;
use crate::crediting::note_answer;

/// The front of a digipak, or one with the spine of its case.
const SPINE: (u32, u32) = (1200, 1020);

/// The scan of a sleeve that is unfolded.
const UNFOLDED: (u32, u32) = (1200, 598);

const SMALL: (u32, u32) = (200, 200);

type Front = (&'static str, [u8; 3], (u32, u32));

/// One album, whose release has these fronts. Its album has none.
async fn with_fronts(fronts: &[Front]) -> Rig {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts_of(&format!("release/{}", release_id(1)), fronts);
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[]);
    matched(1, fakes).await
}

async fn settled_with(fronts: &[Front]) -> Rig {
    let mut rig = with_fronts(fronts).await;
    rig.start();
    rig.settled().await;
    rig
}

impl Rig {
    /// The pictures that the archive was asked for.
    fn asked_pictures(&self) -> usize {
        let asked = self.fakes.asked_archive().into_iter();
        asked.filter(|path| path.ends_with(".jpg")).count()
    }
}

#[tokio::test]
async fn small_cover_gives_way_to_a_large_one_of_a_later_rule() {
    let mut rig = with_fronts(&[("1", RED, SMALL)]).await;
    rig.fakes.has_albums("search", &[("Album 1", GREEN)]);
    rig.start();
    rig.settled().await;
    assert_eq!(rig.source(1).as_deref(), Some("itunes"));
    assert!(is_near(rig.colour(1).await, GREEN));
    assert_eq!(rig.fakes.asked_itunes(), ["/lookup", "/search"]);
    rig.stop().await;
}

/// It is downloaded at once, and not an hour after the first.
#[tokio::test]
async fn small_cover_gives_way_to_the_next_of_its_key() {
    let mut rig = settled_with(&[("1", RED, SMALL), ("2", GREEN, (500, 500))]).await;
    assert!(is_near(rig.colour(1).await, GREEN));
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    rig.stop().await;
}

#[tokio::test]
async fn small_cover_shows_where_there_is_no_other() {
    let mut rig = settled_with(&[("1", RED, SMALL)]).await;
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.fakes.asked_itunes(), ["/lookup", "/search"]);
    let status = rig.status()["kinds"][0].clone();
    assert_eq!(status["outstanding"], 0);
    assert_eq!(status["states"], json!([{"state": "fetched", "count": 1}]));
    rig.stop().await;
}

#[tokio::test]
async fn cover_of_300_pixels_ends_the_search() {
    let mut rig = settled_with(&[("1", RED, (300, 300)), ("2", GREEN, (900, 900))]).await;
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.asked_pictures(), 1);
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    rig.stop().await;
}

/// The search for a larger one fails, and goes on after an hour.
#[tokio::test]
async fn small_cover_shows_while_a_service_is_waited_for() {
    let mut rig = with_fronts(&[("1", RED, SMALL)]).await;
    let group = format!("release-group/{}", group_id(1));
    rig.fakes.archive.reply(group.clone(), 500, &JSON, "{}");
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.status()["activity"]["state"], "waiting");
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    rig.fakes.has_fronts(&group, &[("2", GREEN)]);
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    until("replaced", || {
        rig.page(1).cover_source.unwrap().edition_unsure
    })
    .await;
    assert!(is_near(rig.colour(1).await, GREEN));
    rig.stop().await;
}

/// The next service is left alone after others of its answers failed, so it is not even
/// asked.
#[tokio::test]
async fn small_cover_shows_while_a_service_rests() {
    let mut rig = with_fronts(&[("1", RED, SMALL)]).await;
    let failed: Result<(), _> = Err(SourceError::source("iTunes failed"));
    let outages =
        (0..5).filter_map(|_| note_answer(&rig.core, "itunes", false, failed.as_ref().err()));
    assert_eq!(outages.count(), 1);
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.status()["activity"]["state"], "waiting");
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    rig.stop().await;
}

#[tokio::test]
async fn unfolded_sleeve_gives_way_to_the_next() {
    let mut rig = settled_with(&[("1", RED, UNFOLDED), ("2", GREEN, (500, 500))]).await;
    assert!(is_near(rig.colour(1).await, GREEN));
    let offers = "SELECT status FROM artwork_offer ORDER BY source_order";
    assert_eq!(rig.rows(offers), ["stored", "stored"]);
    rig.stop().await;
}

/// The listener still sees it, and can have it.
#[tokio::test]
async fn unfolded_sleeve_shows_only_once_it_is_picked() {
    let mut rig = settled_with(&[("1", RED, UNFOLDED)]).await;
    assert_eq!(rig.source(1), None);
    let absent = json!([{"state": "absent", "count": 1}]);
    assert_eq!(rig.status()["kinds"][0]["states"], absent);
    let tiles = rig.chooser(1)["tiles"].clone();
    assert_eq!(tiles[0]["width"], UNFOLDED.0);
    assert_eq!(tiles[0]["isAutomatic"], false);
    rig.picks("coverartarchive", 0);
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

/// An earlier version of the server had it show.
#[tokio::test]
async fn unfolded_sleeve_that_shows_goes() {
    for has_other in [false, true] {
        let mut rig = settled_with(&[("1", RED, (500, 500))]).await;
        assert!(is_near(rig.colour(1).await, RED));
        rig.stop().await;
        let library = rig.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        db.execute("UPDATE image SET width = 1000", []).unwrap();
        drop(db);
        if has_other {
            rig.fakes.has_albums("search", &[("Album 1", GREEN)]);
        }
        rig.reopen(ON, "").await;
        rig.start();
        let other = has_other.then_some("itunes");
        until("gone", || rig.source(1).as_deref() == other).await;
        rig.settled().await;
        assert_eq!(rig.source(1).as_deref(), other);
        rig.stop().await;
    }
}

/// Another key tells of the same picture, but nothing is stored by that, so it says nothing
/// of the one that shows. Its rule is off, so nobody finds out.
#[tokio::test]
async fn unfolded_sleeve_goes_whatever_an_offer_without_a_picture_says() {
    for status in ["pending", "dropped"] {
        let mut rig = settled_with(&[("1", RED, (500, 500))]).await;
        rig.stop().await;
        let library = rig.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        db.execute("UPDATE image SET width = 1000", []).unwrap();
        db.execute(
            "INSERT INTO artwork_lookup
               (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, outcome,
                match_scheme, match_value, asked_at_ms, rev)
             SELECT subject_kind, subject_key, entity_id, source, 'release_group', ?1, outcome,
                    match_scheme, match_value, asked_at_ms, rev
             FROM artwork_lookup WHERE key_kind = 'release'",
            [group_id(1)],
        )
        .unwrap();
        let added = db.execute(
            "INSERT INTO artwork_offer
               (subject_kind, subject_key, entity_id, source, key_kind, lookup_key, reference,
                source_order, address, edition_unsure, cassette_only, status, updated_at_ms, rev)
             SELECT subject_kind, subject_key, entity_id, source, 'release_group', ?1, reference,
                    source_order, address, 1, cassette_only, ?2, updated_at_ms, rev
             FROM artwork_offer WHERE key_kind = 'release'",
            (group_id(1), status),
        );
        assert_eq!(added.unwrap(), 1);
        drop(db);
        let is_off = "coverartarchive.release_group.on = false";
        rig.reopen(ON, is_off).await;
        assert!(rig.source(1).is_some());
        rig.start();
        rig.settled().await;
        assert_eq!(rig.source(1), None, "{status}");
        rig.stop().await;
    }
}

#[tokio::test]
async fn square_front_goes_before_one_with_its_spine() {
    let mut rig = settled_with(&[("1", RED, SPINE), ("2", GREEN, (1200, 1180))]).await;
    assert!(is_near(rig.colour(1).await, GREEN));
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    rig.stop().await;
}

#[tokio::test]
async fn digipak_stays_where_no_other_front_is_better() {
    for others in [
        &[][..],
        &[("2", GREEN, (1200, 1032))],
        &[("2", GREEN, (250, 250))],
    ] {
        let fronts = [&[("1", RED, SPINE)][..], others].concat();
        let mut rig = settled_with(&fronts).await;
        assert!(is_near(rig.colour(1).await, RED), "{others:?}");
        assert_eq!(rig.asked_pictures(), fronts.len());
        assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
        rig.stop().await;
    }
}

/// Nor is anything waited for that may not be better.
#[tokio::test]
async fn digipak_shows_while_the_next_front_cannot_be_had() {
    let mut rig = with_fronts(&[("1", RED, SPINE), ("2", GREEN, (1200, 1200))]).await;
    let copy = "2-1200.jpg".to_owned();
    rig.fakes.archive.reply(copy, 503, &[], "");
    rig.start();
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.status()["kinds"][0]["outstanding"], 0);
    rig.stop().await;
}

/// Only that one is left for an hour, and not all that the archive has by the key.
#[tokio::test]
async fn front_after_one_that_cannot_be_had_is_tried() {
    let fronts = [
        ("1", RED, SPINE),
        ("2", BLUE, (1200, 1200)),
        ("3", GREEN, (600, 600)),
    ];
    let mut rig = with_fronts(&fronts).await;
    let copy = "2-1200.jpg".to_owned();
    rig.fakes.archive.reply(copy, 503, &[], "");
    rig.start();
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, GREEN));
    assert_eq!(rig.fakes.asked_archive().last().unwrap(), "/3-1200.jpg");
    assert_eq!(rig.status()["kinds"][0]["outstanding"], 0);
    rig.stop().await;
}

/// The hour of the small cover that is stored is not what is waited for.
#[tokio::test]
async fn service_that_failed_is_waited_for_and_no_stored_cover() {
    let mut rig = with_fronts(&[("1", RED, SMALL)]).await;
    let group = format!("release-group/{}", group_id(1));
    rig.fakes.archive.reply(group, 500, &JSON, "{}");
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    let failed_at = Instant::now() + HOUR / 2;
    for ((_, _, picture), at) in lock(&rig.core.artwork().tried).iter_mut() {
        if picture.is_none() {
            *at = failed_at;
        }
    }
    let services = rig.core.services.providers.artwork.clone().unwrap();
    let plan = plan(&rig.core, &services).unwrap();
    assert_eq!(plan.asks_at, Some(failed_at + RETRY_AFTER));
    rig.stop().await;
}

#[tokio::test]
async fn broken_front_counts_among_the_four() {
    let fronts = ["1", "2", "3", "4"].map(|name| (name, RED, SPINE));
    let fronts = [&fronts[..], &[("5", GREEN, (1200, 1200))]].concat();
    let mut rig = with_fronts(&fronts).await;
    for broken in 2..=4 {
        let copy = format!("{broken}-1200.jpg");
        rig.fakes.archive.reply(copy, 200, &[], "no picture");
    }
    rig.start();
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.asked_pictures(), 4);
    let offers = "SELECT status FROM artwork_offer ORDER BY source_order";
    let statuses = ["stored", "dropped", "dropped", "dropped", "pending"];
    assert_eq!(rig.rows(offers), statuses);
    rig.stop().await;
}

#[tokio::test]
async fn four_fronts_of_a_key_are_downloaded_at_most() {
    let names = ["1", "2", "3", "4", "5", "6"];
    let fronts = names.map(|name| (name, RED, SPINE));
    let mut rig = settled_with(&fronts).await;
    assert_eq!(rig.asked_pictures(), 4);
    let first = "SELECT reference FROM artwork_display";
    assert_eq!(rig.rows(first), ["1"]);
    rig.stop().await;
}

/// The cache has lost all of them, as it lets go of those that do not show.
#[tokio::test]
async fn only_the_cover_that_shows_is_downloaded_again() {
    let fronts = [
        ("1", BLUE, UNFOLDED),
        ("2", RED, SPINE),
        ("3", GREEN, (1200, 1200)),
    ];
    let mut rig = settled_with(&fronts).await;
    assert_eq!(rig.asked_pictures(), 3);
    rig.stop().await;
    for entry in std::fs::read_dir(rig.scratch.path().join("data/cache/pictures")).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    rig.reopen(ON, "").await;
    assert_eq!(rig.source(1), None);
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, GREEN));
    let asked = rig.fakes.asked_archive();
    assert_eq!(rig.asked_pictures(), 4);
    assert_eq!(asked.last().unwrap(), "/3-1200.jpg");
    rig.stop().await;
}
