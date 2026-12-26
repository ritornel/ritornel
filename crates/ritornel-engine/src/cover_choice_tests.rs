//! What a listener has an album show, as the ledger keeps it and as it follows the
//! files that it was said about.

use ritornel_contract::AlbumRef;
use ritornel_domain::artwork::KeyKind;

use crate::artwork::{CoverChoice, CoverChoices, PickedCover};
use crate::artwork_tests::{answer, covers, offer, on_the_wall, png, store};
use crate::covers::{Covers, FetchedPicture};
use crate::proposal_tests::{aiff, write};
use crate::scan_tests::Rig;
use crate::{Error, Id, WriteRequest};

const RED: [u8; 3] = [200, 30, 30];

fn release(rig: &Rig, title: &str) -> Id {
    let found = rig.library.read(|db| {
        let of = "SELECT public_uuid FROM release WHERE display_title = ?1";
        Ok(db.query_row(of, [title], |row| row.get("public_uuid"))?)
    });
    Id::from_bytes(found.unwrap())
}

/// A song of an album. The same `seed` is the same sound.
fn song(rig: &mut Rig, path: &str, seed: u32, album: &str) {
    let tags = [("TIT2", "Relay"), ("TPE1", "Moss Arcade"), ("TALB", album)];
    write(rig, path, &aiff(75, seed, &tags));
}

/// An album of two songs without art, whose names found these pictures. The first is
/// downloaded.
fn album(references: &[&str]) -> (Rig, Covers, Id) {
    let mut rig = Rig::new();
    song(&mut rig, "Tin Weather/1.aiff", 1, "Tin Weather");
    song(&mut rig, "Tin Weather/2.aiff", 2, "Tin Weather");
    rig.scan();
    let (covers, of) = (covers(&rig), release(&rig, "Tin Weather"));
    answer(&rig.library, of, KeyKind::Names, references);
    let front = offer(of, KeyKind::Names, references[0]);
    store(&rig, &covers, &front, png(80, RED)).unwrap();
    (rig, covers, of)
}

fn choices(rig: &Rig, release: Id) -> CoverChoices {
    let of = AlbumRef::Release { id: release.into() };
    rig.library.cover_choices(of).unwrap().unwrap()
}

fn choose(rig: &Rig, release: Id, choice: CoverChoice) -> Result<(), Error> {
    let request = WriteRequest {
        method: "test.choose",
        command: None,
        client: None,
    };
    let shown = (release, choices(rig, release).seen);
    let chosen = rig
        .library
        .choose_cover(request, shown, choice, None, |_, _| String::new());
    chosen.map(drop)
}

/// The picture of this name that iTunes has.
fn picked(reference: &str, bytes: Option<Vec<u8>>) -> CoverChoice {
    let picture = bytes.map(|bytes| FetchedPicture::decode(bytes).unwrap());
    CoverChoice::Picture(PickedCover {
        source: "itunes".to_owned(),
        asset: reference.to_owned(),
        address: format!("https://pictures.invalid/{reference}"),
        credit: None,
        link: None,
        hash: picture.map(|of| ritornel_contract::hex::encode(&of.content_hash())),
        width: None,
        height: None,
        found_by: None,
        edition_unsure: true,
    })
}

/// What shows by a listener's word: `-` for no picture.
fn chosen(rig: &Rig) -> Vec<String> {
    rig.rows("SELECT reference FROM artwork_display WHERE override_own = 1")
}

fn is_in_force(rig: &Rig, release: Id) -> bool {
    choices(rig, release).chosen.is_some()
}

/// The tags make another release of the same files.
#[test]
fn choice_follows_its_files_through_a_retag() {
    let (mut rig, _, before) = album(&["front"]);
    choose(&rig, before, picked("front", Some(png(80, RED)))).unwrap();
    let art = on_the_wall(&rig).unwrap();
    for (name, seed) in [("1", 1), ("2", 2)] {
        song(
            &mut rig,
            &format!("Tin Weather/{name}.aiff"),
            seed,
            "Copper Hours",
        );
    }
    rig.scan();
    assert_eq!(on_the_wall(&rig), Some(art));
    assert_eq!(chosen(&rig), ["front"]);
    assert!(is_in_force(&rig, release(&rig, "Copper Hours")));
}

/// One of its files is on another album by now. The choice waits, and comes back
/// with the file.
#[test]
fn choice_waits_while_its_files_are_apart() {
    let (mut rig, _, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    for (album, shows) in [("Copper Hours", 0), ("Tin Weather", 1)] {
        song(&mut rig, "Tin Weather/2.aiff", 2, album);
        rig.scan();
        assert_eq!(chosen(&rig).len(), shows, "{album}");
    }
    // Another file on the album is no less of a change.
    song(&mut rig, "Tin Weather/3.aiff", 3, "Tin Weather");
    rig.scan();
    assert_eq!(chosen(&rig), [""; 0]);
    std::fs::remove_file(rig.root().join("Tin Weather/3.aiff")).unwrap();
    rig.scan();
    // Its file is missing, and may be so for now.
    assert_eq!(chosen(&rig), [""; 0]);
}

/// It was made over the art that the files had then.
#[test]
fn other_art_of_the_files_goes_before_a_choice() {
    let (mut rig, _, of) = album(&["front"]);
    let file = rig.root().join("Tin Weather/cover.png");
    let (blue, green) = (png(50, [20, 30, 220]), png(50, [20, 200, 30]));
    let has = |rig: &mut Rig, art: Option<&[u8]>| {
        match art {
            Some(art) => std::fs::write(&file, art).unwrap(),
            None => std::fs::remove_file(&file).unwrap(),
        }
        rig.scan();
    };
    has(&mut rig, Some(&blue));
    let own = "SELECT display_image_id FROM release";
    let before = rig.rows(own);
    choose(&rig, of, CoverChoice::Nothing).unwrap();
    assert_eq!(
        (on_the_wall(&rig), chosen(&rig)),
        (None, vec!["-".to_owned()])
    );
    // The files have what they had, and so does a device.
    assert_eq!(rig.rows(own), before);
    has(&mut rig, Some(&green));
    assert!(on_the_wall(&rig).is_some());
    assert!(!is_in_force(&rig, of));
    has(&mut rig, None);
    assert!(!is_in_force(&rig, of));
    has(&mut rig, Some(&blue));
    assert_eq!(on_the_wall(&rig), None);
    assert!(is_in_force(&rig, of));
}

/// Nothing is written for a scan that changes neither.
#[test]
fn choice_that_shows_already_is_not_written_again() {
    let (mut rig, covers, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    let row = "SELECT rev, shown_at_ms FROM artwork_display";
    let before = rig.rows(row);
    song(&mut rig, "Copper Hours/1.aiff", 9, "Copper Hours");
    rig.scan();
    assert_eq!(rig.rows(row), before);
    let at = rig.revision();
    let check = covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    check.unwrap();
    assert_eq!(rig.revision(), at);
}

/// It was picked before it was downloaded, and shows once it is.
#[test]
fn pick_shows_once_its_offer_is_downloaded() {
    let (rig, covers, of) = album(&["front", "back"]);
    choose(&rig, of, picked("back", None)).unwrap();
    assert_eq!(chosen(&rig), ["-"]);
    let missing = rig.library.missing_picks().unwrap();
    assert_eq!((missing.len(), missing[0].release), (1, of));
    let back = offer(of, KeyKind::Names, "back");
    let art = store(&rig, &covers, &back, png(90, [20, 200, 30]));
    assert_eq!(on_the_wall(&rig), art);
    assert_eq!(chosen(&rig), ["back"]);
    assert_eq!(rig.library.missing_picks().unwrap(), []);
}

/// Neither the budget nor the end of its offer takes a picked picture, also while
/// another shows.
#[test]
fn cache_keeps_a_pick_that_waits() {
    let (mut rig, covers, of) = album(&["front", "back"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(50, [20, 30, 220])).unwrap();
    rig.scan();
    assert_eq!(chosen(&rig), [""; 0]);
    let covers = covers.with_picture_budget(0);
    let back = offer(of, KeyKind::Names, "back");
    store(&rig, &covers, &back, png(90, [20, 200, 30])).unwrap();
    answer(&rig.library, of, KeyKind::Names, &["back"]);
    std::fs::remove_file(&file).unwrap();
    rig.scan();
    let art = on_the_wall(&rig).unwrap();
    let served = covers.render(&rig.library, &rig.server, art, 64);
    served.unwrap();
    assert_eq!(chosen(&rig), ["front"]);
}

/// The bytes of a choice that waits are gone too, as after a restore. It names no
/// picture when it comes back.
#[test]
fn restored_choice_shows_nothing_until_it_has_its_picture() {
    let (mut rig, covers, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(50, [20, 30, 220])).unwrap();
    rig.scan();
    let pictures = rig.scratch.path().join("cache/pictures");
    for file in std::fs::read_dir(pictures).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
    let check = covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    check.unwrap();
    std::fs::remove_file(&file).unwrap();
    rig.scan();
    assert_eq!(
        (on_the_wall(&rig), chosen(&rig)),
        (None, vec!["-".to_owned()])
    );
    let missing = rig.library.missing_picks().unwrap().remove(0);
    let picture = FetchedPicture::decode(png(80, RED)).unwrap();
    let stored = covers.store_picked_picture(&rig.library, &rig.server, &missing, &picture);
    assert_eq!(on_the_wall(&rig), stored.unwrap());
    // Its offer has it too.
    assert_eq!(rig.one("SELECT status FROM artwork_offer"), "stored");
}

/// A file of the album has the very picture that was picked, so the cache need not.
#[test]
fn pick_that_a_file_has_too_outlasts_the_cache() {
    let (mut rig, covers, of) = album(&["front"]);
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(80, RED)).unwrap();
    rig.scan();
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    let art = on_the_wall(&rig).unwrap();
    std::fs::remove_dir_all(rig.scratch.path().join("cache/pictures")).unwrap();
    std::fs::create_dir(rig.scratch.path().join("cache/pictures")).unwrap();
    let check = || covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    check().unwrap();
    let at = rig.revision();
    check().unwrap();
    assert_eq!(
        (rig.revision(), chosen(&rig)),
        (at, vec!["front".to_owned()])
    );
    let served = covers.render(&rig.library, &rig.server, art, 64);
    served.unwrap();
}

/// The listener chose anew while it was on its way.
#[test]
fn picture_of_an_earlier_pick_is_not_shown() {
    let (rig, covers, of) = album(&["front", "back"]);
    choose(&rig, of, picked("back", None)).unwrap();
    let missing = rig.library.missing_picks().unwrap().remove(0);
    choose(&rig, of, CoverChoice::Nothing).unwrap();
    let picture = FetchedPicture::decode(png(90, [20, 200, 30])).unwrap();
    let stored = covers.store_picked_picture(&rig.library, &rig.server, &missing, &picture);
    assert_eq!(stored.unwrap(), None);
    assert_eq!(on_the_wall(&rig), None);
}

/// No album is identified again by it, and none waits to be.
#[test]
fn choice_of_a_cover_is_no_evidence() {
    let (rig, _, of) = album(&["front"]);
    let mark = rig.library.identification_mark().unwrap();
    assert!(mark.is_some());
    let catalog = "SELECT catalog_revision, projected_catalog_revision FROM library_meta";
    let before = rig.rows(catalog);
    choose(&rig, of, CoverChoice::Nothing).unwrap();
    choose(&rig, of, CoverChoice::Automatic).unwrap();
    assert_eq!(rig.library.identification_mark().unwrap(), mark);
    assert_eq!(rig.rows(catalog), before);
}
