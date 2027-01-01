//! What a listener has an album show, as the ledger keeps it and as it follows the
//! files that it was said about.

use std::collections::HashMap;

use ritornel_contract::{AlbumRef, ArtworkSubject};
use ritornel_domain::artwork::KeyKind;

use ritornel_store::{InvalidationSet, WriteScope};

use crate::artwork::{
    AlbumCoverInput, ArtworkAnswer, ArtworkChoices, ArtworkOf, ArtworkOffer, ArtworkPolicy,
    ArtworkRole, LookedFor as _, NewChoice, OfferId, PickedPicture,
};
use crate::artwork_tests::{answer, covers, offer, on_the_wall, png, show, store, subject};
use crate::artwork_tiles::tiles;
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

fn choices(rig: &Rig, release: Id) -> ArtworkChoices {
    let album = AlbumRef::Release { id: release.into() };
    let of = ArtworkSubject::AlbumCover { album };
    rig.library.artwork_choices(of).unwrap().unwrap()
}

fn choose(rig: &Rig, release: Id, choice: NewChoice) -> Result<(), Error> {
    let request = WriteRequest {
        method: "test.choose",
        command: None,
        client: None,
    };
    let shown = (ArtworkOf::Cover(release), choices(rig, release).seen);
    let chosen = rig
        .library
        .choose_artwork(request, shown, choice, None, |_, _| String::new());
    chosen.map(drop)
}

/// Has the album show no cover. Says whether it does now.
pub(crate) fn hide_cover(rig: &Rig, release: Id) -> bool {
    match choose(rig, release, NewChoice::Nothing) {
        Ok(()) | Err(Error::AlreadyChosen) => true,
        // Its files are others than were shown.
        Err(Error::PlanStale) => false,
        Err(error) => panic!("{error}"),
    }
}

/// Has the only artist show no portrait.
pub(crate) fn hide_portrait(rig: &Rig) {
    let artists = rig.library.list_artists(&Default::default()).unwrap().items;
    let artist_id = artists[0].artist_id;
    let of = ArtworkSubject::ArtistPortrait { artist_id };
    let seen = rig.library.artwork_choices(of).unwrap().unwrap().seen;
    let request = WriteRequest {
        method: "test.choose",
        command: None,
        client: None,
    };
    let shown = (ArtworkOf::Portrait(artist_id.into()), seen);
    let chosen = rig
        .library
        .choose_artwork(request, shown, NewChoice::Nothing, None, |_, _| {
            String::new()
        });
    chosen.unwrap();
}

/// Has the album show the cover of its files.
pub(crate) fn choose_own(rig: &Rig, release: Id) {
    choose(rig, release, NewChoice::Own).unwrap();
}

/// The picture of this name that iTunes has.
fn picked(reference: &str, bytes: Option<Vec<u8>>) -> NewChoice {
    let picture = bytes.map(|bytes| FetchedPicture::decode(bytes).unwrap());
    NewChoice::Picture(PickedPicture {
        source: "itunes".to_owned(),
        asset: reference.to_owned(),
        address: Some(format!("https://pictures.invalid/{reference}")),
        credit: None,
        link: None,
        hash: picture.map(|of| ritornel_contract::hex::encode(&of.content_hash())),
        width: None,
        height: None,
        found_by: None,
        edition_unsure: true,
    })
}

/// The same, once it is not known where that is.
fn picked_nowhere(reference: &str, bytes: Vec<u8>) -> NewChoice {
    match picked(reference, Some(bytes)) {
        NewChoice::Picture(picked) => NewChoice::Picture(PickedPicture {
            address: None,
            ..picked
        }),
        choice => choice,
    }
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
    choose(&rig, of, NewChoice::Nothing).unwrap();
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
    assert_eq!((missing.len(), missing[0].of), (1, ArtworkOf::Cover(of)));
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
    let stored = covers.store_picked_picture(&rig.library, &rig.server, &missing, &picture, false);
    assert_eq!(on_the_wall(&rig), stored.unwrap());
    // Its offer has it too.
    let status = "SELECT status FROM artwork_offer WHERE key_kind = 'names'";
    assert_eq!(rig.one(status), "stored");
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
    choose(&rig, of, NewChoice::Nothing).unwrap();
    let picture = FetchedPicture::decode(png(90, [20, 200, 30])).unwrap();
    let stored = covers.store_picked_picture(&rig.library, &rig.server, &missing, &picture, false);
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
    choose(&rig, of, NewChoice::Nothing).unwrap();
    choose(&rig, of, NewChoice::Automatic).unwrap();
    assert_eq!(rig.library.identification_mark().unwrap(), mark);
    assert_eq!(rig.rows(catalog), before);
}

fn undo(rig: &Rig, decision: Id, automatic: Vec<(String, OfferId)>) -> Result<(), Error> {
    let request = WriteRequest {
        method: "test.undo",
        command: None,
        client: None,
    };
    let undone = rig
        .library
        .undo_artwork_choice(request, decision, automatic, |_| String::new());
    undone.map(drop)
}

fn decision(rig: &Rig, release: Id) -> Id {
    choices(rig, release).chosen.unwrap().id
}

/// Puts the second song on an album of its own, or back.
fn part(rig: &mut Rig, album: &str) {
    song(rig, "Tin Weather/2.aiff", 2, album);
    rig.scan();
}

fn lose_pictures(rig: &Rig, covers: &Covers) {
    let pictures = rig.scratch.path().join("cache/pictures");
    for file in std::fs::read_dir(pictures).unwrap() {
        std::fs::remove_file(file.unwrap().path()).unwrap();
    }
    covers
        .reconcile_displayed_artwork(&rig.library, &rig.server)
        .unwrap();
}

/// The album has art of its own for a while, so a choice made without waits.
fn wait_a_while(rig: &mut Rig, art: &[u8]) {
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, art).unwrap();
    rig.scan();
    std::fs::remove_file(&file).unwrap();
    rig.scan();
}

fn images(rig: &Rig) -> String {
    rig.one("SELECT count(*) FROM image")
}

/// It would put back one that was about the other file too, for which there is a later
/// one.
#[test]
fn undo_is_stale_once_a_file_of_what_it_puts_back_has_another_choice() {
    let (mut rig, _, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    part(&mut rig, "Copper Hours");
    let (one, other) = (release(&rig, "Tin Weather"), release(&rig, "Copper Hours"));
    choose(&rig, one, NewChoice::Nothing).unwrap();
    let first = decision(&rig, one);
    choose(&rig, other, NewChoice::Nothing).unwrap();
    let undone = undo(&rig, first, Vec::new());
    assert!(matches!(undone, Err(Error::PlanStale)), "{undone:?}");
    part(&mut rig, "Tin Weather");
    assert_eq!(chosen(&rig), [""; 0]);
}

#[test]
fn undo_puts_back_each_choice_that_was_replaced() {
    let (mut rig, _, _) = album(&["front"]);
    part(&mut rig, "Copper Hours");
    for title in ["Tin Weather", "Copper Hours"] {
        choose(&rig, release(&rig, title), NewChoice::Nothing).unwrap();
    }
    part(&mut rig, "Tin Weather");
    let both = release(&rig, "Tin Weather");
    choose(&rig, both, NewChoice::Nothing).unwrap();
    undo(&rig, decision(&rig, both), Vec::new()).unwrap();
    assert_eq!(chosen(&rig), [""; 0]);
    part(&mut rig, "Copper Hours");
    assert_eq!(chosen(&rig), ["-", "-"]);
}

/// What it was worked out from is another by now. That is no reason to refuse the undo.
#[test]
fn undo_shows_an_automatic_cover_only_as_it_was_seen() {
    let (rig, _, of) = album(&["front"]);
    let front = || offer(of, KeyKind::Names, "front");
    for (is_seen, shows) in [(false, false), (true, true)] {
        choose(&rig, of, NewChoice::Nothing).unwrap();
        let mut seen = choices(&rig, of).seen;
        if !is_seen {
            seen.clear();
        }
        undo(&rig, decision(&rig, of), vec![(seen, front())]).unwrap();
        assert!(!is_in_force(&rig, of));
        assert_eq!(on_the_wall(&rig).is_some(), shows);
    }
}

/// A file had the very picture once. That is nowhere to have it from.
#[test]
fn picture_of_an_earlier_revision_does_not_stand_in_for_a_lost_pick() {
    let (mut rig, covers, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    let art = on_the_wall(&rig).unwrap();
    wait_a_while(&mut rig, &png(80, RED));
    assert!(is_in_force(&rig, of));
    assert_eq!(on_the_wall(&rig), Some(art));
    assert!(rig.library.picture_sources(art).unwrap().is_empty());
    assert_ne!(rig.rows("SELECT image_id FROM revision_image"), [""; 0]);
    let is_missing = |rig: &Rig| {
        assert_eq!(chosen(rig), ["-"]);
        assert_eq!(rig.library.missing_picks().unwrap().len(), 1);
    };
    lose_pictures(&rig, &covers);
    is_missing(&rig);
    // Nor when it is looked at again.
    song(&mut rig, "Copper Hours/1.aiff", 9, "Copper Hours");
    rig.scan();
    is_missing(&rig);
}

fn execute(rig: &Rig, sql: &'static str) {
    let request = WriteRequest {
        method: "test.execute",
        command: None,
        client: None,
    };
    let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    let written = rig.library.write(scoped, move |write| {
        assert_eq!(write.connection().execute(sql, [])?, 1);
        Ok(String::new())
    });
    written.unwrap();
}

/// The picture of the pick is an artist's portrait too, in a folder of those.
fn portray(rig: &Rig) {
    execute(
        rig,
        "INSERT INTO artist_image (artist_id, kind, image_id, folder_id, path, matched_by, rev)
         SELECT (SELECT min(id) FROM artist), 'portrait', d.image_id,
                (SELECT min(id) FROM source), 'portrait.png', 'name', d.rev
         FROM artwork_display d WHERE d.override_own = 1",
    );
}

/// It is in a folder of portraits, and served from there.
#[test]
fn pick_that_is_a_portrait_too_outlasts_the_cache() {
    let (rig, covers, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    portray(&rig);
    lose_pictures(&rig, &covers);
    assert_eq!(chosen(&rig), ["front"]);
}

/// It was picked before it was downloaded, so the choice does not say that a file of the
/// album has the very picture.
#[test]
fn hashless_pick_that_a_file_has_too_outlasts_the_cache() {
    let (mut rig, covers, of) = album(&["front", "back"]);
    let green = png(90, [20, 200, 30]);
    std::fs::write(rig.root().join("Tin Weather/cover.png"), &green).unwrap();
    rig.scan();
    choose(&rig, of, picked("back", None)).unwrap();
    let art = store(&rig, &covers, &offer(of, KeyKind::Names, "back"), green);
    assert!(art.is_some());
    lose_pictures(&rig, &covers);
    let at = rig.revision();
    lose_pictures(&rig, &covers);
    assert_eq!(rig.revision(), at);
    assert_eq!(
        (on_the_wall(&rig), chosen(&rig)),
        (art, vec!["back".into()])
    );
    // Its offer is to be downloaded again all the same.
    let status = "SELECT status FROM artwork_offer WHERE key_kind = 'names'";
    assert_eq!(rig.rows(status), ["pending", "pending"]);
}

/// Once the portrait is gone as well, nobody has its bytes.
#[test]
fn hashless_pick_is_a_portrait_for_as_long_as_that_lasts() {
    let (rig, covers, of) = album(&["front", "back"]);
    choose(&rig, of, picked("back", None)).unwrap();
    let back = offer(of, KeyKind::Names, "back");
    let art = store(&rig, &covers, &back, png(90, [20, 200, 30])).unwrap();
    portray(&rig);
    lose_pictures(&rig, &covers);
    assert_eq!(on_the_wall(&rig), Some(art));
    execute(&rig, "DELETE FROM artist_image");
    let served = covers.render(&rig.library, &rig.server, art, 64);
    assert!(served.is_err());
    assert_eq!(chosen(&rig), ["-"]);
    assert_eq!(rig.library.missing_picks().unwrap().len(), 1);
}

/// What shows was behind the choices, and the lost picture is one that no offer has.
#[test]
fn choices_are_projected_when_only_they_have_something_to_write() {
    let (rig, covers, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    execute(&rig, "DELETE FROM artwork_display");
    let lost = covers.while_held(&rig.library, &rig.server, &[[7; 32]], || Ok(()));
    assert_eq!(lost.unwrap(), None);
    assert_eq!(chosen(&rig), ["front"]);
}

/// Neither a backup nor an undo is to find a picture that nobody has the bytes of.
#[test]
fn picture_goes_with_the_choice_that_alone_had_it() {
    let (rig, covers, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    answer(&rig.library, of, KeyKind::Names, &[]);
    assert_eq!(
        (chosen(&rig), images(&rig)),
        (vec!["front".into()], "1".into())
    );
    choose(&rig, of, NewChoice::Nothing).unwrap();
    assert_eq!(images(&rig), "0");
    lose_pictures(&rig, &covers);
    undo(&rig, decision(&rig, of), Vec::new()).unwrap();
    assert_eq!(chosen(&rig), ["-"]);
    assert_eq!(rig.library.missing_picks().unwrap().len(), 1);
}

/// The pick was replaced, and nothing in the library has its picture.
fn replaced_pick(rig: &Rig, of: Id) -> Id {
    choose(rig, of, picked("front", Some(png(80, RED)))).unwrap();
    answer(&rig.library, of, KeyKind::Names, &[]);
    choose(rig, of, NewChoice::Nothing).unwrap();
    assert_eq!(images(rig), "0");
    decision(rig, of)
}

fn is_served(rig: &Rig, covers: &Covers) {
    let art = on_the_wall(rig).unwrap();
    let served = covers.render(&rig.library, &rig.server, art, 64);
    served.unwrap();
    assert_eq!(chosen(rig), ["front"]);
}

/// The album has got art of its own by the time that the pick is put back.
#[test]
fn pick_that_is_put_back_while_it_waits_shows_from_the_cache() {
    let (mut rig, covers, of) = album(&["front"]);
    let none = replaced_pick(&rig, of);
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(50, [20, 30, 220])).unwrap();
    rig.scan();
    undo(&rig, none, Vec::new()).unwrap();
    covers.show_held_picks(&rig.library, &rig.server).unwrap();
    assert!(!is_in_force(&rig, of));
    std::fs::remove_file(&file).unwrap();
    rig.scan();
    is_served(&rig, &covers);
}

/// The bytes in its record are enough, and what is kept of it says no address either.
#[test]
fn pick_without_an_address_shows_from_the_cache() {
    let (rig, covers, of) = album(&["front"]);
    choose(&rig, of, picked_nowhere("front", png(80, RED))).unwrap();
    answer(&rig.library, of, KeyKind::Names, &[]);
    choose(&rig, of, NewChoice::Nothing).unwrap();
    undo(&rig, decision(&rig, of), Vec::new()).unwrap();
    assert_eq!(chosen(&rig), ["-"]);
    covers.show_held_picks(&rig.library, &rig.server).unwrap();
    is_served(&rig, &covers);
    let held = "SELECT key_kind || ' ' || status || ' ' || coalesce(address, 'nowhere')
                FROM artwork_offer";
    assert_eq!(rig.rows(held), ["picked stored nowhere"]);
    let at = rig.revision();
    let check = covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    check.unwrap();
    assert_eq!(rig.revision(), at);
}

/// The server stopped right after the undo was written.
#[test]
fn pick_that_is_put_back_shows_from_the_cache_after_a_restart() {
    let (rig, covers, of) = album(&["front"]);
    undo(&rig, replaced_pick(&rig, of), Vec::new()).unwrap();
    assert_eq!(chosen(&rig), ["-"]);
    let check = || covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    check().unwrap();
    is_served(&rig, &covers);
    let at = rig.revision();
    check().unwrap();
    assert_eq!(rig.revision(), at);
}

/// The same while the album has art of its own.
#[test]
fn waiting_pick_that_is_put_back_is_kept_by_a_restart() {
    let (mut rig, covers, of) = album(&["front"]);
    let none = replaced_pick(&rig, of);
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(50, [20, 30, 220])).unwrap();
    rig.scan();
    undo(&rig, none, Vec::new()).unwrap();
    let check = covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    check.unwrap();
    std::fs::remove_file(&file).unwrap();
    rig.scan();
    is_served(&rig, &covers);
}

/// It was picked before it was downloaded, so the choice does not say which bytes it
/// is. Its offer went, and the choice waited for a while.
#[test]
fn pick_keeps_a_picture_that_came_after_it() {
    let (mut rig, covers, of) = album(&["front", "back"]);
    choose(&rig, of, picked("back", None)).unwrap();
    let back = offer(of, KeyKind::Names, "back");
    let art = store(&rig, &covers, &back, png(90, [20, 200, 30]));
    assert!(art.is_some());
    answer(&rig.library, of, KeyKind::Names, &["front"]);
    wait_a_while(&mut rig, &png(50, [20, 30, 220]));
    assert!(is_in_force(&rig, of));
    assert_eq!(on_the_wall(&rig), art);
    // Neither is it offered again.
    let found = choices(&rig, of);
    let offers = found.record.answers.iter().flat_map(|of| &of.offers);
    let offers: Vec<_> = offers.map(|of| &*of.offer.reference).collect();
    assert_eq!(offers, ["front"]);
    let pictures = found.pictures.into_keys().map(|(_, reference)| reference);
    assert_eq!(pictures.collect::<Vec<_>>(), ["front"]);
}

/// The pick waits, and its picture shows as any that is found does, until no source
/// has it.
#[test]
fn picture_that_only_a_waiting_pick_has_is_no_automatic_cover() {
    let (mut rig, covers, of) = album(&["front"]);
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(50, [20, 30, 220])).unwrap();
    rig.scan();
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    std::fs::remove_file(&file).unwrap();
    rig.scan();
    assert!(!is_in_force(&rig, of));
    let front = offer(of, KeyKind::Names, "front");
    let shown = covers.show_fetched_picture(&rig.library, &rig.server, front);
    assert!(shown.unwrap());
    answer(&rig.library, of, KeyKind::Names, &[]);
    assert_eq!(on_the_wall(&rig), None);
}

/// Nothing else says that the picture is there, as its offer is gone.
#[test]
fn seen_changes_with_the_picture_of_a_pick() {
    let (rig, covers, of) = album(&["front"]);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    answer(&rig.library, of, KeyKind::Names, &[]);
    let seen = choices(&rig, of).seen;
    lose_pictures(&rig, &covers);
    assert_ne!(choices(&rig, of).seen, seen);
}

/// The tile has it, and so has what is kept of the pick and what shows by it.
#[test]
fn credit_without_a_link_stays_with_a_pick() {
    let (rig, covers, of) = album(&["front"]);
    let input = AlbumCoverInput {
        artist: "Moss Arcade",
        title: "Tin Weather",
        matched: None,
    };
    let policy = ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap();
    let by = policy.rules().find_map(|rule| input.key_of(rule));
    let by = by.unwrap().asked_by();
    let answer = ArtworkAnswer {
        of: subject(&rig.library, of),
        by: by.clone(),
        cassette_only: false,
        offers: vec![ArtworkOffer {
            reference: "back".to_owned(),
            address: Some("https://pictures.invalid/back".to_owned()),
            size: None,
            credit: Some(("Moss".to_owned(), None)),
        }],
    };
    assert!(rig.library.store_artwork_answer(answer).unwrap());
    let back = OfferId {
        of: ArtworkOf::Cover(of),
        by,
        reference: "back".to_owned(),
    };
    store(&rig, &covers, &back, png(90, [20, 200, 30])).unwrap();
    let tile = tiles(&input, &policy, &choices(&rig, of), &HashMap::new())
        .tiles
        .remove(0);
    let source = &tile.sources[0];
    let credit = (source.credit.as_deref(), source.credit_url.as_deref());
    assert_eq!(credit, (Some("Moss"), None));
    let pick = tile.pick.unwrap();
    choose(&rig, of, NewChoice::Picture(pick.clone())).unwrap();
    let kept = choices(&rig, of).chosen.unwrap().picked().cloned();
    assert_eq!(kept, Some(pick));
    let shown = "SELECT credit_line, credit_url IS NULL FROM artwork_display";
    assert_eq!(rig.rows(shown), ["Moss|1"]);
}

/// The small cover of the files is a choice, for as long as they have that one.
#[test]
fn choice_of_small_art_goes_with_it() {
    let (mut rig, covers, of) = album(&["front", "large"]);
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(200, [20, 30, 220])).unwrap();
    rig.scan();
    let own = on_the_wall(&rig);
    let large = offer(of, KeyKind::Names, "large");
    let found = show(&rig, &covers, &large, png(500, [20, 200, 30]));
    assert_eq!(on_the_wall(&rig), Some(found));
    choose_own(&rig, of);
    assert_eq!((on_the_wall(&rig), chosen(&rig)), (own, vec!["own".into()]));
    let again = choose(&rig, of, NewChoice::Own);
    assert!(matches!(again, Err(Error::AlreadyChosen)));
    let wanted = rig.library.artwork_wanted(ArtworkRole::Cover).unwrap();
    assert_eq!(wanted, []);
    // Another small one is not what was chosen.
    std::fs::write(&file, png(210, [20, 30, 220])).unwrap();
    rig.scan();
    assert!(!is_in_force(&rig, of));
    assert_eq!(chosen(&rig), [""; 0]);
    std::fs::write(&file, png(200, [20, 30, 220])).unwrap();
    rig.scan();
    assert_eq!((on_the_wall(&rig), chosen(&rig)), (own, vec!["own".into()]));
}

/// It shows without one.
#[test]
fn art_that_is_not_small_is_no_choice() {
    let (mut rig, _, of) = album(&["front"]);
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(300, [20, 30, 220])).unwrap();
    rig.scan();
    let own = on_the_wall(&rig);
    let refused = choose(&rig, of, NewChoice::Own);
    assert!(matches!(refused, Err(Error::AlreadyChosen)));
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    assert_ne!(on_the_wall(&rig), own);
    choose_own(&rig, of);
    assert_eq!((on_the_wall(&rig), chosen(&rig)), (own, vec![]));
}

/// The tile of the files' own cover: whether it is the automatic one, and the chosen one.
fn own_tile(rig: &Rig, release: Id) -> (bool, bool) {
    let album = AlbumCoverInput {
        artist: "Moss Arcade",
        title: "Tin Weather",
        matched: None,
    };
    let policy = ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap();
    let tiles = tiles(&album, &policy, &choices(rig, release), &HashMap::new()).tiles;
    assert_eq!((&*tiles[0].id, &tiles[0].pick), ("own", &None));
    (tiles[0].is_automatic, tiles[0].is_chosen)
}

/// Gives the album's folder a cover of this size, and the album nothing that may show
/// in its place.
fn with_art(side: u32) -> (Rig, Covers, Id, Option<Id>) {
    let (mut rig, covers, of) = album(&["front", "large"]);
    std::fs::write(rig.root().join("Tin Weather/cover.png"), png(side, RED)).unwrap();
    rig.scan();
    let own = on_the_wall(&rig);
    (rig, covers, of, own)
}

#[test]
fn small_art_is_kept_before_a_better_cover_is_found() {
    let (rig, covers, of, own) = with_art(299);
    // It shows, but only until then.
    assert_eq!(own_tile(&rig, of), (false, false));
    choose_own(&rig, of);
    assert_eq!(own_tile(&rig, of), (false, true));
    let wanted = rig.library.artwork_wanted(ArtworkRole::Cover).unwrap();
    assert_eq!(wanted, []);
    let large = offer(of, KeyKind::Names, "large");
    store(&rig, &covers, &large, png(500, [20, 200, 30])).unwrap();
    let shown = covers.show_fetched_picture(&rig.library, &rig.server, large);
    assert!(!shown.unwrap());
    assert_eq!((on_the_wall(&rig), chosen(&rig)), (own, vec!["own".into()]));
}

#[test]
fn small_art_is_kept_in_place_of_no_cover() {
    let (rig, _, of, own) = with_art(299);
    choose(&rig, of, NewChoice::Nothing).unwrap();
    assert_eq!(on_the_wall(&rig), None);
    assert_eq!(own_tile(&rig, of), (false, false));
    choose_own(&rig, of);
    assert_eq!((on_the_wall(&rig), chosen(&rig)), (own, vec!["own".into()]));
    assert_eq!(own_tile(&rig, of), (false, true));
}

#[test]
fn tile_of_art_that_is_not_small_is_automatic() {
    let (rig, _, of, own) = with_art(300);
    assert_eq!(own_tile(&rig, of), (true, false));
    choose(&rig, of, NewChoice::Nothing).unwrap();
    assert_eq!(own_tile(&rig, of), (true, false));
    choose_own(&rig, of);
    assert_eq!((on_the_wall(&rig), chosen(&rig)), (own, vec![]));
}

/// It is as small as the files' own, which only what shows by itself gives way to.
#[test]
fn small_pick_stays_over_small_art() {
    let (mut rig, covers, of, own) = with_art(299);
    choose(&rig, of, picked("front", Some(png(80, RED)))).unwrap();
    let art = on_the_wall(&rig);
    assert_ne!(art, own);
    song(&mut rig, "Low Tide/1.aiff", 3, "Low Tide");
    rig.scan();
    covers
        .reconcile_displayed_artwork(&rig.library, &rig.server)
        .unwrap();
    assert_eq!(chosen(&rig), ["front"]);
    let shown = "SELECT i.public_uuid FROM artwork_display d JOIN image i ON i.id = d.image_id";
    let shown = rig
        .library
        .read(|db| Ok(db.query_row(shown, [], |row| row.get(0))?));
    assert_eq!(Some(Id::from_bytes(shown.unwrap())), art);
}
