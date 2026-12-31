//! Covers of the files themselves that are small.

use super::*;

const YELLOW: [u8; 3] = [200, 200, 30];

/// One album, whose files have a cover of this size. The archive has these fronts for its
/// release, and nobody else has any.
async fn with_own(own: (u32, u32), fronts: &[(&str, [u8; 3], (u32, u32))]) -> Rig {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts_of(&format!("release/{}", release_id(1)), fronts);
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[]);
    let mut rig = Rig::over(fakes, ON, "", |music| {
        write_tagged(music, "Album 1", &release_id(1));
        std::fs::write(music.join("Album 1/cover.png"), png_of(YELLOW, own)).unwrap();
    });
    rig.start();
    rig.settled().await;
    // Nobody is asked in the place of a service whose reply never came.
    assert_eq!(rig.failures(), 0);
    rig
}

const LARGE: [(&str, [u8; 3], (u32, u32)); 1] = [("1", GREEN, (500, 500))];

impl Rig {
    /// That the cover of the files shows, and nobody is credited for it.
    async fn assert_own_shows(&self) {
        assert!(is_near(self.colour(1).await, YELLOW));
        assert_eq!(self.page(1).cover_source, None);
    }

    async fn assert_found_shows(&self) {
        assert!(is_near(self.colour(1).await, GREEN));
        assert_eq!(self.source(1).as_deref(), Some("coverartarchive"));
    }
}

#[tokio::test]
async fn small_cover_gives_way_to_a_large_one() {
    let mut rig = with_own((200, 200), &LARGE).await;
    rig.assert_found_shows().await;
    // The files have what they had, and so does a device.
    assert_ne!(rig.own_art(), ["none"]);
    let tiles = rig.chooser(1)["tiles"].clone();
    let is_automatic = |tile: usize| tiles[tile]["isAutomatic"] == true;
    assert_eq!(tiles[0]["kind"], "own");
    assert_eq!((is_automatic(0), is_automatic(1)), (false, true));
    assert_eq!(rig.in_force(), ("automatic".into(), vec![false; 2]));
    rig.stop().await;
}

#[tokio::test]
async fn nobody_is_asked_about_a_cover_of_300_pixels() {
    for own in [(300, 272), (300, 300)] {
        let mut rig = with_own(own, &LARGE).await;
        rig.assert_own_shows().await;
        assert_eq!(rig.fakes.asked_archive(), [""; 0]);
        assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
        assert_eq!(states(&rig.covers()), "local 1");
        assert_eq!(rig.covers()["outstanding"], 0);
        rig.stop().await;
    }
}

#[tokio::test]
async fn small_cover_stays_where_no_better_one_is_found() {
    for fronts in [
        &[][..],
        &[("1", GREEN, (220, 220))],
        &[("1", GREEN, (1200, 598))],
    ] {
        let mut rig = with_own((200, 200), fronts).await;
        rig.assert_own_shows().await;
        // All were asked for one.
        assert_eq!(rig.fakes.asked_itunes(), ["/lookup", "/search"]);
        assert_eq!(rig.rows("SELECT source FROM artwork_display"), [""; 0]);
        assert_eq!(rig.in_force().0, "own");
        // Another may still be found, so picking it is a choice.
        assert_eq!(rig.chooser(1)["tiles"][0]["isAutomatic"], false);
        assert_eq!(states(&rig.covers()), "local 1");
        rig.stop().await;
    }
}

#[tokio::test]
async fn small_cover_shows_until_a_lost_one_is_downloaded_again() {
    let mut rig = with_own((200, 200), &LARGE).await;
    let art = rig.page(1).tile.image_id.unwrap();
    for file in std::fs::read_dir(rig.scratch.path().join("data/cache/pictures")).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
    for file in std::fs::read_dir(rig.scratch.path().join("data/cache/covers")).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
    assert!(rig.core.cover(art.into(), 64).await.is_err());
    rig.assert_own_shows().await;
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    until("covered", || rig.source(1).is_some()).await;
    rig.assert_found_shows().await;
    rig.stop().await;
}

#[tokio::test]
async fn small_cover_is_kept_where_no_better_one_is_found() {
    let mut rig = with_own((200, 200), &[]).await;
    let own = json!({"type": "tile", "tileId": "own"});
    let first = rig.chooses(own.clone());
    assert_eq!(rig.in_force(), ("own".into(), vec![true]));
    rig.undoes(&first).unwrap();
    assert_eq!(rig.in_force(), ("own".into(), vec![false]));

    rig.chooses(json!({"type": "none"}));
    assert_eq!(rig.page(1).tile.image_id, None);
    let chosen = rig.chooses(own);
    rig.assert_own_shows().await;
    assert_eq!(rig.chooser(1)["decisionId"], chosen);
    assert_eq!(rig.in_force(), ("own".into(), vec![true]));
    assert_eq!(states(&rig.covers()), "chosen 1");
    rig.stop().await;
}

#[tokio::test]
async fn choice_of_the_small_cover_is_kept_and_undone() {
    let mut rig = with_own((200, 200), &LARGE).await;
    let own = json!({"type": "tile", "tileId": "own"});
    let chosen = rig.chooses(own.clone());
    rig.assert_own_shows().await;
    let offers = rig.chooser(1);
    assert_eq!(offers["decisionId"], chosen);
    assert_eq!(offers["pickState"], Value::Null);
    assert_eq!(rig.in_force(), ("own".into(), vec![true, false]));
    rig.settled().await;
    rig.assert_own_shows().await;
    assert_eq!(states(&rig.covers()), "chosen 1");

    rig.undoes(&chosen).unwrap();
    rig.assert_found_shows().await;
    assert_eq!(rig.in_force(), ("automatic".into(), vec![false; 2]));

    rig.chooses(own.clone());
    let automatic = rig.chooses(json!({"type": "automatic"}));
    rig.assert_found_shows().await;
    rig.undoes(&automatic).unwrap();
    rig.assert_own_shows().await;

    // In place of a pick, which its undo puts back.
    rig.picks("coverartarchive", 0);
    let chosen = rig.chooses(own);
    rig.assert_own_shows().await;
    rig.undoes(&chosen).unwrap();
    rig.assert_found_shows().await;
    assert_eq!(rig.in_force().0, "picked");
    rig.stop().await;
}

/// It is what shows without a choice from then on.
#[tokio::test]
async fn larger_cover_of_the_files_ends_the_choice_and_the_search() {
    let mut rig = with_own((200, 200), &LARGE).await;
    rig.chooses(json!({"type": "tile", "tileId": "own"}));
    std::fs::write(rig.cover_file(), png_of(BLUE, (1000, 1000))).unwrap();
    rig.scanned_until("replaced", |rig| rig.chooser(1)["decisionId"].is_null())
        .await;
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, BLUE));
    assert_eq!(rig.page(1).cover_source, None);
    assert_eq!(rig.in_force(), ("own".into(), vec![false; 2]));
    assert_eq!(states(&rig.covers()), "local 1");
    rig.stop().await;
}
