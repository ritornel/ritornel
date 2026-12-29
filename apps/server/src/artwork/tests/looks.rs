//! A listener has every service asked about the covers of one album.

use ritornel_contract::{ArtworkKeyState, ArtworkSubject};

use super::*;

fn states(offers: &Value) -> Vec<String> {
    let keys = offers["keys"].as_array().unwrap().iter();
    let text = |of: &Value| of.as_str().unwrap().to_owned();
    keys.map(|key| format!("{} {}", text(&key["askedBy"]), text(&key["state"])))
        .collect()
}

/// The last download finishes after the chooser reads the pending offer but before
/// it reports how far the service is.
#[tokio::test]
async fn pending_picture_still_shows_as_asking() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[("1", RED)]);
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[]);
    let held = fakes.archive.hold("1-1200.jpg");
    let mut rig = matched(1, fakes).await;
    assert!(rig.look(1));
    rig.start();
    until("pending offer", || rig.chooser(1)["tiles"][0].is_object()).await;

    let album = rig.page(1).tile.album;
    let subject = ArtworkSubject::AlbumCover { album };
    let read = rig.core.run_in_flight(move |core| {
        core.with_library(|server, library| {
            let choices = || {
                let choices = library.artwork_choices(subject);
                drop(held);
                let count = core.artwork().looks();
                let over = until("look finished", || *count.borrow() == 0);
                tokio::runtime::Handle::current().block_on(over);
                choices
            };
            chooser::read(core, server, library, choices)
                .unwrap()
                .unwrap()
        })
    });
    let earlier = read.await.unwrap().unwrap();
    let later = rig.chooser(1);
    rig.stop().await;
    assert!(earlier.tiles.tiles[0].picture.is_none());
    assert_eq!(earlier.keys[0].2, ArtworkKeyState::Asking);
    assert!(later["tiles"][0]["imageId"].is_string());
    assert_eq!(states(&later)[0], "release there");
}

/// The background task never asks about it, and nothing but the chooser hears of it.
#[tokio::test]
async fn album_with_its_own_art_is_asked_about() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.prints(1, Some(GREEN));
    fakes.has_fronts(
        &format!("release/{}", release_id(1)),
        &[("1", RED), ("2", BLUE)],
    );
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[("1", RED)]);
    fakes.has_albums("search", &[("Album 1", [90, 90, 10])]);
    let mut rig = matched(1, fakes).await;
    let own = rig.scratch.path().join("music/Album 1/cover.png");
    std::fs::write(own, png([10, 90, 90])).unwrap();
    rig.start_worker();
    rig.rescan();
    until("scanned", || rig.page(1).tile.image_id.is_some()).await;
    rig.start_lookups();
    rig.settled().await;
    let offers = rig.chooser(1);
    let not_asked = [
        "release",
        "release_group",
        "barcode",
        "names",
        "linked_release",
    ];
    assert_eq!(
        states(&offers),
        not_asked.map(|by| format!("{by} not_asked"))
    );
    assert_eq!(rig.fakes.asked_archive(), [""; 0]);
    let (page, art) = (rig.page(1), rig.tile(1)["imageId"].clone());
    rig.told();

    let offers = rig.looked(1).await;
    let there = ["release there", "release_group there", "barcode not_there"];
    let there = [&there[..], &["names there", "linked_release there"]].concat();
    assert_eq!(states(&offers), there);
    let tiles = offers["tiles"].as_array().unwrap();
    assert!(tiles.iter().all(|tile| tile["width"] == SIDE), "{tiles:?}");
    assert_eq!(tiles.len(), 5);
    // The archive told of one picture twice, and is asked for it once.
    let asked = rig.fakes.asked_archive();
    let pictures = asked.iter().filter(|path| *path == "/1-1200.jpg");
    assert_eq!((asked.len(), pictures.count()), (4, 1), "{asked:?}");
    let told = rig.told();
    assert!(!told.is_empty());
    assert!(
        told.iter().all(|of| *of == LibraryChange::ArtworkOffers),
        "{told:?}"
    );
    assert_eq!(
        (rig.page(1).cover_source, &rig.tile(1)["imageId"]),
        (page.cover_source, &art)
    );
    // Nobody has anything to add.
    until("over", || !rig.look(1)).await;
    assert_eq!(rig.fakes.asked_archive(), asked);
    rig.stop().await;
}

/// The background task was asking about another album, and is not heard of again
/// before all is asked about this one.
#[tokio::test]
async fn look_goes_before_the_background_task() {
    let fakes = Fakes::start();
    let mut held = Vec::new();
    for n in 1..=4 {
        fakes.describes(n, "CD");
        let paths = [
            format!("release/{}", release_id(n)),
            format!("release-group/{}", group_id(n)),
        ];
        for path in &paths {
            fakes.has_fronts(path, &[]);
        }
        held.push(fakes.archive.hold(&paths[0]));
    }
    let mut rig = matched(4, fakes).await;
    rig.start();
    until("asked", || !rig.fakes.asked_archive().is_empty()).await;
    let first = rig.fakes.asked_archive()[0].clone();
    let n = (1..=4).find(|n| !first.ends_with(&release_id(*n))).unwrap();
    assert!(rig.look(n));
    // Again while it is under way, which asks for nothing twice.
    assert!(rig.look(n));
    drop(held);
    rig.look_is_over(n).await;
    let (archive, itunes) = (rig.fakes.asked_archive(), rig.fakes.itunes.seen());
    let own = [
        first,
        format!("/release/{}", release_id(n)),
        format!("/release-group/{}", group_id(n)),
    ];
    assert_eq!(archive[..3], own);
    let names = format!("Album+{n}");
    assert!(
        itunes[0].path.contains("lookup") && itunes[1].path.contains(&names),
        "{itunes:?}"
    );
    rig.settled().await;
    let archive = rig.fakes.asked_archive();
    let twice = archive.iter().filter(|path| **path == own[1]).count();
    assert_eq!((archive.len(), twice), (8, 1));
    rig.stop().await;
}

/// One service that cannot be reached keeps no other from being asked, and the look
/// ends.
#[tokio::test]
async fn failure_is_told_and_ends_the_look() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let release = format!("release/{}", release_id(1));
    fakes.archive.reply(release.clone(), 503, &[], "");
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[]);
    fakes.has_albums("search", &[("Album 1", GREEN)]);
    let mut rig = matched(1, fakes).await;
    rig.start();
    rig.settled().await;
    assert_eq!(rig.fakes.itunes.seen(), []);
    let offers = rig.looked(1).await;
    let expected = [
        "release not_now",
        "release_group not_there",
        "barcode not_there",
    ];
    let expected = [&expected[..], &["names there", "linked_release not_there"]].concat();
    assert_eq!(states(&offers), expected);
    // The next look tries again what failed.
    rig.fakes.has_fronts(&release, &[("1", RED)]);
    let offers = rig.looked(1).await;
    assert_eq!(states(&offers)[0], "release there");
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

#[tokio::test]
async fn short_cooldown_keeps_the_explicit_look_alive() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let release = format!("release/{}", release_id(1));
    let headers = [("X-RateLimit-Remaining", "0"), ("Retry-After", "15")];
    fakes
        .archive
        .reply(release, 404, &headers, "No cover art found for release");
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[("1", BLUE)]);
    let mut rig = matched(1, fakes).await;
    let own = rig.scratch.path().join("music/Album 1/cover.png");
    std::fs::write(own, png(RED)).unwrap();
    rig.start_worker();
    rig.rescan();
    until("scanned", || rig.page(1).tile.image_id.is_some()).await;
    rig.start_lookups();
    rig.settled().await;
    assert!(rig.look(1));
    until("first answer", || {
        states(&rig.chooser(1))[0] == "release not_there"
    })
    .await;
    assert_eq!(rig.fakes.asked_archive().len(), 1);
    rig.pass_time(Duration::from_secs(16)).await;
    rig.look_is_over(1).await;
    assert_eq!(states(&rig.chooser(1))[1], "release_group there");
    rig.stop().await;
}

#[tokio::test]
async fn services_that_are_not_asked_say_why() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let mut rig = matched(1, fakes).await;
    let offers = |rig: &Rig| rig.chooser(1);
    rig.reopen(OFF, "").await;
    rig.start();
    assert!(!rig.look(1));
    let all = ["release", "release_group", "barcode", "names"];
    let off = all.map(|by| format!("{by} off"));
    // Its release has no picture there, as was told before.
    assert_eq!(states(&offers(&rig))[..4], off);
    let without_names = Lookups {
        coverartarchive: false,
        itunes_names: false,
        ..ON
    };
    rig.reopen(without_names, "").await;
    let expected = [
        "release off",
        "release_group off",
        "barcode not_asked",
        "names off",
    ];
    assert_eq!(states(&offers(&rig))[..4], expected);
    rig.reopen(ON, "").await;
    let services = rig.fakes.services_without_token();
    (rig.core, rig.session) = reopened(&rig.core, &rig.scratch, services);
    assert_eq!(states(&offers(&rig))[4], "linked_release no_token");
}

#[tokio::test]
async fn refused_token_is_told() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.prints(1, Some(BLUE));
    let rig = matched(1, fakes).await;
    let refused: Result<(), _> = Err(SourceError::source("the token is refused"));
    crate::reconciler::note_answer(&rig.core, "discogs", true, refused.as_ref().err());
    let offers = rig.chooser(1);
    assert_eq!(states(&offers)[4], "linked_release token_refused");
}

/// The listener picks what is there while iTunes is still asked. Its answer counts.
#[tokio::test]
async fn choice_that_is_made_meanwhile_loses_no_answer() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[("1", RED)]);
    fakes.has_albums("search", &[("Album 1", GREEN)]);
    let mut rig = matched(1, fakes).await;
    rig.start();
    rig.settled().await;
    let held = rig.fakes.itunes.hold("search");
    assert!(rig.look(1));
    until("asked by names", || {
        rig.fakes.asked_itunes().contains(&"/search".to_owned())
    })
    .await;
    rig.picks("coverartarchive", 0);
    drop(held);
    rig.look_is_over(1).await;
    let offers = rig.chooser(1);
    assert_eq!(states(&offers)[3], "names there");
    let tiles = offers["tiles"].as_array().unwrap();
    assert_eq!((tiles.len(), &tiles[1]["width"]), (2, &json!(SIDE)));
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

/// It is asked by the barcode at that time.
#[tokio::test]
async fn names_that_are_off_are_not_asked_by() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let mut rig = matched(1, fakes).await;
    let without_names = Lookups {
        coverartarchive: false,
        itunes_names: false,
        ..ON
    };
    rig.reopen(without_names, "").await;
    let held = rig.fakes.itunes.hold("lookup");
    assert!(rig.look(1));
    rig.start();
    until("asked", || !rig.fakes.asked_itunes().is_empty()).await;
    let found = states(&rig.chooser(1));
    drop(held);
    rig.look_is_over(1).await;
    rig.stop().await;
    assert_eq!(found[2..4], ["barcode asking", "names off"]);
    assert_eq!(rig.fakes.asked_itunes(), ["/lookup"]);
}

#[tokio::test]
async fn service_whose_pictures_are_none_has_none() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let release = format!("release/{}", release_id(1));
    fakes.has_fronts(&release, &[("1", RED), ("2", RED)]);
    for picture in ["1-1200.jpg", "2-1200.jpg"] {
        fakes.archive.reply(picture.to_owned(), 404, &[], "gone");
    }
    let mut rig = matched(1, fakes).await;
    rig.start();
    let offers = rig.looked(1).await;
    assert_eq!(states(&offers)[0], "release not_there");
    assert_eq!(offers["tiles"], json!([]));
    rig.stop().await;
}
