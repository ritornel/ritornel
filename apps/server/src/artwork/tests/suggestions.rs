//! Covers of an album whose match is only suggested.

use super::*;

/// What an ID in the files names is left to the listener.
const ASK: &str = "file_identifier.outcome = \"ask\"";

/// One album, of which the archive has this for the suggested release and for its album,
/// in a run that looks for covers by that or not.
fn suggested(is_on: bool, release: &[(&str, [u8; 3])], group: &[(&str, [u8; 3])]) -> Rig {
    let mut fakes = Fakes::start();
    fakes.identification = ASK;
    fakes.suggested_covers = is_on;
    fakes.describes(1, "CD");
    fakes.prints(1, Some(BLUE));
    fakes.has_fronts(&format!("release/{}", release_id(1)), release);
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), group);
    for kind in ["lookup", "search"] {
        fakes.has_albums(kind, &[("Album 1", GREEN)]);
    }
    Rig::new(1, fakes)
}

/// The same with the cover of the release, which shows.
async fn covered() -> Rig {
    let mut rig = suggested(true, &[("1", RED)], &[]);
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    rig
}

impl Rig {
    /// Which service the cover is of, and whether it may be another edition's.
    fn shows(&self) -> Option<(String, bool)> {
        let source = self.page(1).cover_source;
        source.map(|of| (of.source, of.edition_unsure))
    }

    fn keys(&self) -> Vec<String> {
        let offers = self.chooser(1);
        let keys = offers["keys"].as_array().unwrap().iter();
        keys.map(|key| key["askedBy"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn archive(edition_unsure: bool) -> Option<(String, bool)> {
    Some(("coverartarchive".to_owned(), edition_unsure))
}

#[tokio::test]
async fn archive_is_not_asked_by_a_suggestion_unless_it_is_on() {
    let mut rig = suggested(false, &[("1", RED)], &[]);
    rig.start();
    rig.settled().await;
    let outcome = "SELECT outcome FROM release_identification";
    assert_eq!(rig.rows(outcome), ["suggested"]);
    assert_eq!(rig.fakes.asked_archive(), [""; 0]);
    assert_eq!(rig.fakes.asked_itunes(), ["/search"]);
    assert_eq!(rig.shows(), Some(("itunes".to_owned(), true)));
    assert_eq!(rig.keys(), ["names"]);
    rig.stop().await;
}

/// It is the cover of the very release, if that is what the album is.
#[tokio::test]
async fn cover_of_the_suggested_release_may_be_of_another_edition() {
    let mut rig = covered().await;
    assert_eq!(rig.shows(), archive(true));
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    assert_eq!(crate::testing::states(&rig.covers()), "fetched 1");
    rig.stop().await;
}

/// Nothing is asked by what only credits would say.
#[tokio::test]
async fn names_are_all_that_is_left_after_the_archive() {
    let mut rig = suggested(true, &[], &[]);
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert_eq!(rig.fakes.asked_archive().len(), 2);
    assert_eq!(rig.fakes.asked_itunes(), ["/search"]);
    assert_eq!(rig.shows(), Some(("itunes".to_owned(), true)));
    assert_eq!(rig.fakes.discogs.seen().len(), 0);
    rig.stop().await;
}

#[tokio::test]
async fn refused_suggestion_takes_its_cover_with_it() {
    let mut rig = covered().await;
    rig.told();
    rig.refuse();
    assert_eq!(rig.page(1).tile.image_id, None);
    let told = rig.told();
    assert_eq!(
        told,
        [LibraryChange::Identification, LibraryChange::Artwork]
    );
    rig.settled().await;
    assert_eq!(rig.shows(), Some(("itunes".to_owned(), true)));
    rig.stop().await;
}

#[tokio::test]
async fn accepted_suggestion_makes_its_cover_sure() {
    let mut rig = covered().await;
    let asked = rig.fakes.asked_archive();
    let art = rig.page(1).tile.image_id;
    rig.choose(1).await;
    assert_eq!(rig.shows(), archive(false));
    rig.settled().await;
    assert_eq!(rig.shows(), archive(false));
    assert_eq!(rig.page(1).tile.image_id, art);
    // It is not looked for again.
    assert_eq!(rig.fakes.asked_archive(), asked);
    rig.stop().await;
}

/// The archive has it by the album too, and may still have another edition's there.
#[tokio::test]
async fn cover_of_the_accepted_album_stays_unsure() {
    let mut rig = suggested(true, &[], &[("1", RED)]);
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert_eq!(rig.shows(), archive(true));
    rig.choose(1).await;
    assert_eq!(rig.shows(), archive(true));
    rig.stop().await;
}

#[tokio::test]
async fn another_release_takes_the_cover_of_the_suggestion_away() {
    let mut rig = covered().await;
    rig.fakes.describes(2, "CD");
    let other = format!("release/{}", release_id(2));
    rig.fakes.has_fronts(&other, &[("2", BLUE)]);
    let held = rig.fakes.archive.hold(&other);
    rig.choose(2).await;
    assert_eq!(rig.page(1).tile.image_id, None);
    drop(held);
    until("covered", || rig.shows() == archive(false)).await;
    assert!(is_near(rig.colour(1).await, BLUE));
    rig.stop().await;
}

/// Also where nobody is asked for another.
#[tokio::test]
async fn cover_goes_once_the_setting_is_off() {
    let mut rig = covered().await;
    rig.fakes.suggested_covers = false;
    rig.reopen(OFF, "").await;
    assert_eq!(rig.page(1).tile.image_id, None);
    assert_eq!(rig.keys(), ["names"]);
    assert_eq!(crate::testing::states(&rig.covers()), "off 1");
}

#[tokio::test]
async fn picked_cover_stays_once_the_setting_is_off() {
    let mut rig = covered().await;
    rig.picks("coverartarchive", 0);
    rig.fakes.suggested_covers = false;
    rig.reopen(ON, "").await;
    assert!(is_near(rig.colour(1).await, RED));
    rig.start();
    rig.settled().await;
    assert!(is_near(rig.colour(1).await, RED));
    assert_eq!(rig.shows(), archive(true));
    rig.stop().await;
}

/// The album has art of its own, so only a look asks.
#[tokio::test]
async fn chooser_has_what_the_archive_has_of_a_suggestion() {
    let mut rig = suggested(true, &[("1", RED)], &[("2", BLUE)]);
    let own = rig.scratch.path().join("music/Album 1/cover.png");
    std::fs::write(own, png([10, 90, 90])).unwrap();
    rig.start_worker();
    rig.rescan();
    until("scanned", || rig.page(1).tile.image_id.is_some()).await;
    rig.start_lookups();
    rig.settled().await;
    assert_eq!(rig.fakes.asked_archive(), [""; 0]);
    let offers = rig.looked(1).await;
    assert_eq!(rig.keys(), ["release", "release_group", "names"]);
    let tiles = offers["tiles"].as_array().unwrap()[1..].iter();
    let sources = tiles.map(|tile| {
        let source = &tile["sources"][0];
        (source["key"].clone(), source["editionUnsure"].clone())
    });
    let expected = ["coverartarchive", "coverartarchive", "itunes"];
    let expected = expected.map(|key| (json!(key), json!(true)));
    assert_eq!(sources.collect::<Vec<_>>(), expected);
    rig.stop().await;
}

/// What is known of the suggested release puts the archive's cover of a cassette last, so
/// iTunes goes first, and does so too when its turn comes.
#[tokio::test]
async fn suggested_cassette_comes_after_what_has_its_names() {
    for is_open in [false, true] {
        let mut rig = suggested(true, &[("1", RED)], &[]);
        rig.fakes.describes(1, "Cassette");
        rig.reopen(ON, "coverartarchive.release_group.on = false")
            .await;
        if is_open {
            rig.focus(1);
        }
        rig.start();
        rig.settled().await;
        assert_eq!(rig.fakes.asked_itunes(), ["/search"]);
        assert_eq!(rig.fakes.asked_archive(), [""; 0]);
        assert_eq!(rig.shows(), Some(("itunes".to_owned(), true)));
        rig.stop().await;
    }
}

/// An album is planned by a look at all of them, and asked about by one at it alone. If one
/// had anything that the other lacks, they could differ about who is next.
#[tokio::test]
async fn album_is_read_alone_as_it_is_with_all_others() {
    let mut suggestion = suggested(true, &[], &[]);
    suggestion.start();
    suggestion.settled().await;
    suggestion.stop().await;
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    // The second is found nowhere.
    let matches = matched(2, fakes).await;
    // How many of the releases they are matched to and of those that link to are known.
    for (rig, known) in [(suggestion, (1, 0)), (matches, (1, 1))] {
        let known_of = |core: &Core, library: &LibraryStore| {
            let (releases, wanted) = Releases::read(core, library).unwrap();
            let mut known = (0, 0);
            for record in wanted {
                let with_all = releases.album(record).unwrap();
                let record = library.artwork_record(with_all.of()).unwrap().unwrap();
                let alone = one(core, library, record).unwrap().unwrap();
                let is_unidentified = with_all.is_unidentified;
                let alone = Wanted {
                    is_unidentified,
                    ..alone
                };
                assert_eq!(format!("{alone:?}"), format!("{with_all:?}"));
                known.0 += usize::from(with_all.release.is_some());
                known.1 += with_all.linked.len();
            }
            known
        };
        let read = rig
            .core
            .with_library(|_, library| known_of(&rig.core, library));
        assert_eq!(read, Some(known));
    }
}
