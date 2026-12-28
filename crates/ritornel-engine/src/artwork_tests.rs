//! Downloaded covers of an invented album without art of its own: what shows
//! them, what the cache keeps, and what becomes of them when it loses one.

use std::path::PathBuf;

use ritornel_contract::{AlbumRef, IMAGE_SIZES, IdentificationListParams, ListParams};
use ritornel_domain::artwork::{ArtworkRole, KeyKind, OwnArt, Picture};
use ritornel_domain::identify::Identifier;
use ritornel_playback::Catalog as _;

use crate::artwork::{
    ArtworkAnswer, ArtworkOf, ArtworkOffer, AskedBy, OfferId, PersonId, SubjectState,
};
use crate::artwork_choice_tests::choose_own;
use crate::covers::{CoverError, Covers, FetchedPicture};
use crate::scan_tests::Rig;
use crate::testing::{CountingEntropy, FixedClock};
use crate::{Id, LibraryStore, ServerStore};

/// A PNG of this colour, whose size depends on how large it is.
pub(crate) fn png(side: u32, colour: [u8; 3]) -> Vec<u8> {
    png_of((side, side), colour)
}

fn png_of((width, height): (u32, u32), colour: [u8; 3]) -> Vec<u8> {
    let mut written = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(width, height, image::Rgb(colour))
        .write_to(&mut written, image::ImageFormat::Png)
        .unwrap();
    written.into_inner()
}

/// The cache beside the rig's music.
pub(crate) fn covers(rig: &Rig) -> Covers {
    Covers::new(&cache(rig)).unwrap()
}

fn cache(rig: &Rig) -> PathBuf {
    rig.scratch.path().join("cache")
}

fn files_in(rig: &Rig, folder: &str) -> usize {
    std::fs::read_dir(cache(rig).join(folder)).unwrap().count()
}

pub(crate) fn id(scheme: &str, value: &str) -> Identifier {
    Identifier {
        scheme: scheme.to_owned(),
        value: value.to_owned(),
    }
}

/// What a source that is asked by names or a barcode is asked by here.
pub(crate) fn by(kind: KeyKind) -> AskedBy {
    let source = match kind {
        KeyKind::Release | KeyKind::ReleaseGroup => "coverartarchive",
        KeyKind::Barcode | KeyKind::Names => "itunes",
        _ => "discogs",
    };
    AskedBy {
        source: source.to_owned(),
        kind,
        value: format!("the {}", kind.name()),
    }
}

/// The release, as its covers are looked for by it now.
pub(crate) fn subject(library: &LibraryStore, release: Id) -> SubjectState {
    library
        .artwork_record(ArtworkOf::Cover(release))
        .unwrap()
        .unwrap()
        .of
}

/// Stores that the source has these pictures.
pub(crate) fn answer(library: &LibraryStore, release: Id, kind: KeyKind, references: &[&str]) {
    answer_by(library, release, by(kind), references);
}

fn answer_by(library: &LibraryStore, release: Id, by: AskedBy, references: &[&str]) {
    let offers = references.iter().map(|reference| ArtworkOffer {
        reference: (*reference).to_owned(),
        address: Some(format!("https://pictures.invalid/{reference}")),
        size: Some((600, 600)),
        credit: None,
    });
    let answer = ArtworkAnswer {
        of: subject(library, release),
        by,
        cassette_only: false,
        offers: offers.collect(),
    };
    assert!(library.store_artwork_answer(answer).unwrap());
}

pub(crate) fn offer(release: Id, kind: KeyKind, reference: &str) -> OfferId {
    OfferId {
        of: ArtworkOf::Cover(release),
        by: by(kind),
        reference: reference.to_owned(),
    }
}

/// Stores the picture of an offer, unless it came with another, and has it show.
pub(crate) fn show(rig: &Rig, covers: &Covers, offer: &OfferId, picture: Vec<u8>) -> Id {
    let art = store(rig, covers, offer, picture);
    assert!(
        covers
            .show_fetched_picture(&rig.library, &rig.server, offer.clone())
            .unwrap()
    );
    art.or_else(|| on_the_wall(rig)).unwrap()
}

/// Stores the picture of an offer, if that still waits for one.
pub(crate) fn store(rig: &Rig, covers: &Covers, of: &OfferId, picture: Vec<u8>) -> Option<Id> {
    let picture = FetchedPicture::decode(picture).unwrap();
    covers
        .store_fetched_picture(
            &rig.library,
            &rig.server,
            &subject(&rig.library, of.of.library_id().unwrap()),
            of.clone(),
            &picture,
        )
        .unwrap()
}

/// Albums of one song each without art, in the order of these folders.
fn albums(folders: &[&str]) -> (Rig, Vec<Id>) {
    let mut rig = Rig::new();
    for (seed, folder) in (1..).zip(folders) {
        let tags = [("TIT2", "Relay"), ("TPE1", "Moss Arcade"), ("TALB", folder)];
        let bytes = crate::proposal_tests::aiff(75, seed, &tags);
        crate::proposal_tests::write(&mut rig, &format!("{folder}/1.aiff"), &bytes);
    }
    rig.scan();
    let release = |name: &&str| {
        let found = rig.library.read(|db| {
            let of = "SELECT public_uuid FROM release WHERE display_title = ?1";
            Ok(db.query_row(of, [name], |row| row.get("public_uuid"))?)
        });
        Id::from_bytes(found.unwrap())
    };
    let releases = folders.iter().map(release).collect();
    (rig, releases)
}

fn album() -> (Rig, Id) {
    let (rig, releases) = albums(&["Tin Weather"]);
    (rig, releases[0])
}

/// An album that shows a cover found by its names.
fn covered() -> (Rig, Covers, Id, Id) {
    let (rig, release) = album();
    let covers = covers(&rig);
    answer(&rig.library, release, KeyKind::Names, &["front"]);
    let front = offer(release, KeyKind::Names, "front");
    let art = show(&rig, &covers, &front, png(80, [200, 30, 30]));
    (rig, covers, release, art)
}

/// The cover that the wall has for the only album.
pub(crate) fn on_the_wall(rig: &Rig) -> Option<Id> {
    let page = rig
        .library
        .list_albums(&ListParams::default(), false)
        .unwrap();
    page.items[0].image_id.map(Into::into)
}

/// The library's revision, and those of its catalog.
fn revisions(rig: &Rig) -> Vec<String> {
    rig.rows("SELECT rev, catalog_revision, projected_catalog_revision FROM library_meta")
}

#[test]
fn fetched_cover_shows_wherever_an_album_does() {
    let (rig, covers, release, art) = covered();
    let library = &rig.library;
    assert_eq!(on_the_wall(&rig), Some(art));
    let page = library.album_page(AlbumRef::Release { id: release.into() });
    assert_eq!(page.unwrap().unwrap().tile.image_id, Some(art.into()));
    let found = library.search("Tin", 5).unwrap();
    assert_eq!(found.albums[0].image_id, Some(art.into()));
    let found = library.search("Relay", 5).unwrap();
    assert_eq!(found.tracks[0].image_id, Some(art.into()));
    // An artist without a portrait has the cover of a record.
    let artists = library.list_artists(&ListParams::default()).unwrap();
    assert_eq!(artists.items[0].image_id, Some(art.into()));
    let tracks = library.list_tracks(&ListParams::default()).unwrap();
    let track = tracks.items[0].track_id.into();
    // The queue and the operating system's Now Playing.
    assert_eq!(library.track(track).unwrap().unwrap().art, Some(art));
    let now_playing = ritornel_playback::track_art(library, track).unwrap();
    assert_eq!(now_playing, Some(art));
    // A folder that is played.
    let server = rig.rows("SELECT hex(public_uuid) FROM server");
    let server = ritornel_contract::hex::decode_array(&server[0]).unwrap();
    let folder =
        ritornel_playback::folder_tracks(library, "main", "Tin Weather", Id::from_bytes(server));
    assert_eq!(folder.unwrap()[0].art, Some(art));
    let params = IdentificationListParams {
        release_id: Some(release.into()),
        ..Default::default()
    };
    let mut listed = library.identifications(&params, true).unwrap();
    let listed = listed.identifications.pop().unwrap().release.unwrap();
    assert_eq!(listed.image_id, Some(art.into()));
    assert_eq!(library.stats().unwrap().releases_with_cover, 1);

    let rendered = covers.render(library, &rig.server, art, 64).unwrap();
    let decoded = image::load_from_memory(&rendered.bytes).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (64, 64));
}

#[test]
fn colour_is_stored_with_the_picture() {
    let (rig, covers, _, art) = covered();
    let colour = rig.library.image_color(art).unwrap().unwrap();
    assert_eq!(colour.hue, 0);
    // It can be worked out again from the bytes that the cache holds.
    crate::invent::testing::tamper(&rig.library, "UPDATE image SET dominant_color = NULL");
    std::fs::remove_file(cache(&rig).join(format!("covers/{art}.color"))).unwrap();
    let again = covers.color(&rig.library, &rig.server, art).unwrap();
    assert_eq!(again, Some(colour));
}

#[test]
fn own_art_goes_before_a_fetched_cover() {
    let (mut rig, covers, _, art) = covered();
    let own = png(300, [20, 30, 220]);
    std::fs::write(rig.root().join("Tin Weather/cover.png"), &own).unwrap();
    rig.scan();
    let shown = on_the_wall(&rig).unwrap();
    assert_ne!(shown, art);
    assert_eq!(rig.one("SELECT count(*) FROM artwork_display"), "1");
    let roots = rig.server.roots().unwrap();
    assert_eq!(
        rig.library.original_cover(shown, &roots).unwrap(),
        Some(own)
    );
    covers.render(&rig.library, &rig.server, shown, 64).unwrap();
}

/// The bounds are those of the policy, and both reads of what is wanted have them.
#[test]
fn covers_are_wanted_over_small_art_alone() {
    let (mut rig, release) = album();
    let own = png(50, [20, 30, 220]);
    std::fs::write(rig.root().join("Tin Weather/cover.png"), &own).unwrap();
    rig.scan();
    for (width, height, art) in [
        ("240", "240", OwnArt::Small),
        ("299", "299", OwnArt::Small),
        ("299", "120", OwnArt::Small),
        ("300", "272", OwnArt::Usable),
        ("272", "300", OwnArt::Usable),
        ("300", "300", OwnArt::Usable),
        ("360", "360", OwnArt::Usable),
        ("NULL", "NULL", OwnArt::Usable),
    ] {
        let size = format!("UPDATE image SET width = {width}, height = {height}");
        crate::invent::testing::tamper(&rig.library, &size);
        assert_eq!(subject(&rig.library, release).own_art, art, "{width}");
        let wanted = rig.library.artwork_wanted(ArtworkRole::Cover).unwrap();
        let is_wanted = art == OwnArt::Small;
        assert_eq!(!wanted.is_empty(), is_wanted, "{width} x {height}");
    }
}

/// Gives the album's folder a cover of 299 x 299.
fn has_small_art(rig: &mut Rig) {
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(file, png(299, [20, 30, 220])).unwrap();
    rig.scan();
}

/// Has the downloaded cover that shows be of this size, as an earlier version let it.
fn resize_shown(rig: &Rig, (width, height): (&str, &str)) {
    let size = format!(
        "UPDATE image SET width = {width}, height = {height}
         WHERE id = (SELECT image_id FROM artwork_display)"
    );
    crate::invent::testing::tamper(&rig.library, &size);
}

/// The one of the files stays, whether anybody looks for covers or not.
#[test]
fn small_art_goes_before_an_unfit_fetched_cover() {
    for (size, is_unfit) in [
        (("80", "80"), true),
        (("299", "299"), true),
        (("1000", "400"), true),
        (("400", "1000"), true),
        (("1000", "719"), true),
        (("1000", "720"), false),
        (("300", "272"), false),
        (("NULL", "NULL"), false),
    ] {
        let (mut rig, _, release, art) = covered();
        resize_shown(&rig, size);
        has_small_art(&mut rig);
        assert_eq!(on_the_wall(&rig) != Some(art), is_unfit, "{size:?}");
        let left = rig.rows("SELECT reference FROM artwork_display");
        assert_eq!(left.is_empty(), is_unfit, "{size:?}");
        let page = AlbumRef::Release { id: release.into() };
        let page = rig.library.album_page(page).unwrap().unwrap();
        assert_eq!(page.cover_source.is_none(), is_unfit, "{size:?}");
    }
}

/// An earlier version may have let it show.
#[test]
fn unfit_cover_over_small_art_goes_at_start() {
    let (mut rig, release) = album();
    has_small_art(&mut rig);
    let own = on_the_wall(&rig);
    let covers = covers(&rig);
    answer(&rig.library, release, KeyKind::Names, &["front"]);
    let front = offer(release, KeyKind::Names, "front");
    let art = show(&rig, &covers, &front, png(500, [200, 30, 30]));
    resize_shown(&rig, ("1000", "400"));
    assert_eq!(on_the_wall(&rig), Some(art));
    let at = rig.revision();
    for _ in 0..2 {
        let check = covers.reconcile_displayed_artwork(&rig.library, &rig.server);
        check.unwrap();
        assert_eq!((on_the_wall(&rig), rig.revision()), (own, at + 1));
    }
}

#[test]
fn unfit_cover_is_not_shown_over_small_art() {
    let (mut rig, release) = album();
    has_small_art(&mut rig);
    let own = on_the_wall(&rig);
    let covers = covers(&rig);
    let names = ["small", "unfolded", "fit"];
    answer(&rig.library, release, KeyKind::Names, &names);
    let sizes = [(120, 120), (1000, 400), (500, 500)];
    let offers = names.map(|name| offer(release, KeyKind::Names, name));
    for (of, size) in offers.iter().zip(sizes) {
        store(&rig, &covers, of, png_of(size, [200, 30, 30])).unwrap();
    }
    let shows = |of: &OfferId| {
        let shown = covers.show_fetched_picture(&rig.library, &rig.server, of.clone());
        shown.unwrap()
    };
    let [small, unfolded, fit] = &offers;
    assert_eq!((shows(small), shows(unfolded)), (false, false));
    assert_eq!(on_the_wall(&rig), own);
    assert_eq!(rig.one("SELECT count(*) FROM artwork_display"), "0");
    assert!(shows(fit));
    let found = on_the_wall(&rig);
    assert_ne!(found, own);
    // Nor do they take the place of one that may.
    assert_eq!((shows(small), shows(unfolded)), (false, false));
    assert_eq!(on_the_wall(&rig), found);
}

/// A picture of its files is asked for while it cannot be read, and is none that the
/// cache could have.
#[test]
fn art_that_was_chosen_is_not_one_of_the_cache() {
    let (mut rig, release) = album();
    let file = rig.root().join("Tin Weather/cover.png");
    std::fs::write(&file, png(50, [20, 30, 220])).unwrap();
    rig.scan();
    let (covers, art) = (covers(&rig), on_the_wall(&rig).unwrap());
    choose_own(&rig, release);
    let row = "SELECT source, image_id = (SELECT display_image_id FROM release), override_own
               FROM artwork_display";
    let before = rig.rows(row);
    assert_eq!(before, ["own|1|1"]);
    let at = rig.revision();
    std::fs::remove_file(&file).unwrap();
    assert!(covers.render(&rig.library, &rig.server, art, 64).is_err());
    let check = covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    check.unwrap();
    assert_eq!((rig.rows(row), rig.revision()), (before, at));
}

/// What a device is sent is read from the library's own files.
#[test]
fn fetched_cover_is_no_original_for_a_device() {
    let (rig, covers, _, art) = covered();
    covers.render(&rig.library, &rig.server, art, 64).unwrap();
    let roots = rig.server.roots().unwrap();
    assert_eq!(rig.library.original_cover(art, &roots).unwrap(), None);
    assert_eq!(
        rig.one("SELECT count(*) FROM release WHERE display_image_id IS NOT NULL"),
        "0"
    );
}

#[test]
fn covers_leave_the_catalog_where_it_is() {
    let (rig, release) = album();
    let covers = covers(&rig);
    let revision = |column: &str| rig.one(&format!("SELECT {column} FROM library_meta"));
    let catalog = || {
        let of = ["catalog_revision", "projected_catalog_revision"];
        of.map(revision)
    };
    let (before, at) = (catalog(), rig.revision());
    answer(&rig.library, release, KeyKind::Names, &["front"]);
    let front = offer(release, KeyKind::Names, "front");
    show(&rig, &covers, &front, png(80, [200, 30, 30]));
    assert_eq!(rig.revision(), at + 3);
    assert_eq!(catalog(), before);
    // Nothing is due for the resolver.
    let wait = rig.library.catch_up_catalog().unwrap();
    assert_eq!(wait.resolved, crate::Resolved::default());
    assert_eq!(rig.revision(), at + 3);
}

/// Bytes that a file of the library has too are one picture, which stays when
/// the offer goes.
#[test]
fn picture_that_a_file_has_too_is_one_row() {
    let (mut rig, releases) = albums(&["Tin Weather", "Copper Hours"]);
    let same = png(80, [200, 30, 30]);
    std::fs::write(rig.root().join("Copper Hours/cover.png"), &same).unwrap();
    rig.scan();
    let covers = covers(&rig);
    answer(&rig.library, releases[0], KeyKind::Names, &["front"]);
    show(
        &rig,
        &covers,
        &offer(releases[0], KeyKind::Names, "front"),
        same,
    );
    assert_eq!(rig.one("SELECT count(*) FROM image"), "1");
    answer(&rig.library, releases[0], KeyKind::Names, &[]);
    assert_eq!(rig.one("SELECT count(*) FROM artwork_display"), "0");
    assert_eq!(rig.one("SELECT count(*) FROM image"), "1");
}

#[test]
fn new_answer_takes_the_place_of_the_old() {
    let (rig, covers, release, art) = covered();
    // The one that shows is offered still, and keeps its picture.
    answer(&rig.library, release, KeyKind::Names, &["back", "front"]);
    let offers = "SELECT reference, status, source_order FROM artwork_offer ORDER BY source_order";
    assert_eq!(rig.rows(offers), ["back|pending|0", "front|stored|1"]);
    assert_eq!(on_the_wall(&rig), Some(art));
    // It is not any more. The other one is stored, and is not taken for it.
    let back = offer(release, KeyKind::Names, "back");
    let other = store(&rig, &covers, &back, png(90, [20, 200, 30])).unwrap();
    assert_eq!(on_the_wall(&rig), Some(art));
    answer(&rig.library, release, KeyKind::Names, &["back"]);
    assert_eq!(on_the_wall(&rig), None);
    assert_eq!(rig.one("SELECT count(*) FROM image"), "1");
    let shown = covers.show_fetched_picture(&rig.library, &rig.server, back);
    assert!(shown.unwrap());
    assert_eq!(on_the_wall(&rig), Some(other));
    answer(&rig.library, release, KeyKind::Names, &[]);
    assert_eq!(on_the_wall(&rig), None);
    assert_eq!(rig.one("SELECT count(*) FROM image"), "0");
    assert_eq!(rig.one("SELECT outcome FROM artwork_lookup"), "not_there");
}

/// The same picture is somewhere else by now, such as a larger copy of it.
#[test]
fn offer_with_another_address_is_downloaded_again() {
    let (rig, covers, release, art) = covered();
    answer(&rig.library, release, KeyKind::Names, &["front", "back"]);
    let back = offer(release, KeyKind::Names, "back");
    store(&rig, &covers, &back, png(90, [20, 200, 30])).unwrap();
    let moved = |of: &str| ArtworkOffer {
        reference: of.to_owned(),
        address: Some(format!("https://pictures.invalid/large/{of}")),
        size: None,
        credit: None,
    };
    let stays = ArtworkOffer {
        address: Some("https://pictures.invalid/back".to_owned()),
        ..moved("back")
    };
    let answer = ArtworkAnswer {
        of: subject(&rig.library, release),
        by: by(KeyKind::Names),
        cassette_only: false,
        offers: vec![moved("front"), stays],
    };
    let shown = || {
        let record = rig.library.artwork_record(ArtworkOf::Cover(release));
        record.unwrap().unwrap().shown.unwrap()
    };
    let small = shown();
    assert_eq!(small.image, art);
    assert!(rig.library.store_artwork_answer(answer.clone()).unwrap());
    let offers = "SELECT reference, status, image_id IS NULL FROM artwork_offer
                  ORDER BY source_order";
    assert_eq!(rig.rows(offers), ["front|pending|1", "back|stored|0"]);
    // Nor is the size of the smaller one that of the larger.
    let sizes = "SELECT reference, coalesce(width, 0), coalesce(height, 0) FROM artwork_offer
                 ORDER BY source_order";
    assert_eq!(rig.rows(sizes), ["front|0|0", "back|90|90"]);
    assert_eq!(on_the_wall(&rig), None);
    // Nothing else has the smaller one.
    assert_eq!(rig.one("SELECT count(*) FROM image"), "1");
    let front = offer(release, KeyKind::Names, "front");
    let larger = show(&rig, &covers, &front, png(120, [200, 30, 30]));
    assert_ne!(larger, art);
    assert_eq!(on_the_wall(&rig), Some(larger));
    // The same answer again changes nothing.
    assert!(rig.library.store_artwork_answer(answer).unwrap());
    assert_eq!(rig.rows(offers), ["front|stored|0", "back|stored|0"]);
    assert_eq!(on_the_wall(&rig), Some(larger));
    // What was to hide the smaller one leaves this, which has the same name.
    let hide = |shown| rig.library.hide_artwork(ArtworkOf::Cover(release), shown);
    hide(small).unwrap();
    assert_eq!(on_the_wall(&rig), Some(larger));
    hide(shown()).unwrap();
    assert_eq!(on_the_wall(&rig), None);
}

#[test]
fn credit_without_a_link_is_stored_and_shown() {
    let (rig, release) = album();
    let credit = Some(("Moss".to_owned(), None));
    let answer = ArtworkAnswer {
        of: subject(&rig.library, release),
        by: by(KeyKind::Names),
        cassette_only: false,
        offers: vec![ArtworkOffer {
            reference: "front".to_owned(),
            address: Some("https://pictures.invalid/front".to_owned()),
            size: None,
            credit: credit.clone(),
        }],
    };
    assert!(rig.library.store_artwork_answer(answer).unwrap());
    let record = rig
        .library
        .artwork_record(ArtworkOf::Cover(release))
        .unwrap()
        .unwrap();
    assert_eq!(record.answers[0].offers[0].offer.credit, credit);
    let front = offer(release, KeyKind::Names, "front");
    show(&rig, &covers(&rig), &front, png(80, [200, 30, 30]));
    let album = AlbumRef::Release { id: release.into() };
    let page = rig.library.album_page(album).unwrap().unwrap();
    let source = page.cover_source.unwrap();
    let shown = (source.credit.as_deref(), source.credit_url);
    assert_eq!(shown, (Some("Moss"), None));
}

#[test]
fn key_of_a_match_needs_one() {
    let (rig, release) = album();
    let answer = ArtworkAnswer {
        of: subject(&rig.library, release),
        by: by(KeyKind::Release),
        cassette_only: false,
        offers: Vec::new(),
    };
    let refused = rig.library.store_artwork_answer(answer);
    assert!(matches!(refused, Err(crate::Error::Invalid(_))));
}

/// A source that tells of one picture by two keys is asked for it once.
#[test]
fn picture_of_two_keys_is_downloaded_once() {
    let (rig, covers, release, art) = covered();
    let other = AskedBy {
        value: "other names".to_owned(),
        ..by(KeyKind::Names)
    };
    answer_by(&rig.library, release, other, &["front", "back"]);
    let waiting = "SELECT reference FROM artwork_offer WHERE status = 'pending'";
    assert_eq!(rig.rows(waiting), ["back"]);
    // The other way round, both wait for the one download.
    answer(&rig.library, release, KeyKind::Names, &["front", "back"]);
    assert_eq!(rig.rows(waiting), ["back", "back"]);
    let back = offer(release, KeyKind::Names, "back");
    store(&rig, &covers, &back, png(90, [20, 200, 30])).unwrap();
    assert_eq!(rig.rows(waiting), [""; 0]);
    assert_eq!(on_the_wall(&rig), Some(art));
}

/// The databases are as a backup has them, and the cache is another machine's.
#[test]
fn restored_library_names_no_picture_that_is_not_there() {
    let (rig, covers, _, art) = covered();
    covers.render(&rig.library, &rig.server, art, 64).unwrap();
    let restored = Covers::new(&rig.scratch.path().join("restored/cache")).unwrap();
    let server = ServerStore::open_in_memory(
        std::sync::Arc::new(FixedClock::at(0)),
        std::sync::Arc::new(CountingEntropy::default()),
    )
    .unwrap();
    let (before, asked) = (rig.revision(), rig.rows("SELECT * FROM artwork_lookup"));
    let check = || restored.reconcile_displayed_artwork(&rig.library, &server);
    check().unwrap();
    assert_eq!(rig.revision(), before + 1);
    assert_eq!(on_the_wall(&rig), None);
    let offers = rig.rows("SELECT status, image_id FROM artwork_offer");
    assert_eq!(offers, ["pending|-"]);
    assert_eq!(rig.rows("SELECT * FROM artwork_lookup"), asked);
    assert_eq!(rig.one("SELECT count(*) FROM image"), "0");
    for size in IMAGE_SIZES {
        let served = restored.render(&rig.library, &server, art, *size);
        assert!(matches!(served, Err(CoverError::NotFound)), "{served:?}");
    }
    // There is nothing left to write.
    check().unwrap();
    assert_eq!(rig.revision(), before + 1);
}

#[test]
fn whole_cache_is_checked_without_a_write() {
    let (rig, covers, _, art) = covered();
    let before = revisions(&rig);
    let check = || covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    check().unwrap();
    assert_eq!(revisions(&rig), before);
    assert_eq!(on_the_wall(&rig), Some(art));
    // A file that no row counts would never be removed, so it goes now.
    let stray = cache(&rig).join("pictures/stray");
    std::fs::write(&stray, b"cut short").unwrap();
    let folder = cache(&rig).join("pictures/folder");
    std::fs::create_dir(&folder).unwrap();
    check().unwrap();
    assert!(!stray.exists());
    std::fs::remove_dir(&folder).unwrap();
    assert_eq!(revisions(&rig), before);
    assert_eq!(files_in(&rig, "pictures"), 1);
}

/// The file is gone, or holds other bytes, while the hub runs.
#[test]
fn picture_that_is_lost_is_not_found_and_shows_no_longer() {
    for cut_short in [false, true] {
        let (rig, covers, release, art) = covered();
        let mut files = std::fs::read_dir(cache(&rig).join("pictures")).unwrap();
        let file = files.next().unwrap().unwrap().path();
        if cut_short {
            std::fs::write(&file, b"cut short").unwrap();
        } else {
            std::fs::remove_file(&file).unwrap();
        }
        let before = rig.revision();
        let served = covers.render(&rig.library, &rig.server, art, 64);
        assert!(matches!(served, Err(CoverError::NotFound)), "{served:?}");
        assert_eq!(rig.revision(), before + 1);
        assert_eq!(on_the_wall(&rig), None);
        let kept = "SELECT count(*) FROM picture_cache";
        let kept = rig
            .server
            .read(|db| Ok(db.query_row(kept, [], |row| row.get::<_, i64>(0))?));
        assert_eq!(kept.unwrap(), 0);
        // It can be downloaded again.
        let front = offer(release, KeyKind::Names, "front");
        let again = show(&rig, &covers, &front, png(80, [200, 30, 30]));
        assert_eq!(on_the_wall(&rig), Some(again));
        covers.render(&rig.library, &rig.server, again, 64).unwrap();
    }
}

/// Two keys found it, and neither says where it is. It never waits for a download, and
/// it is not the same as one of its name that does.
#[test]
fn offer_without_an_address_takes_no_picture() {
    let (rig, release) = album();
    let covers = covers(&rig);
    let names = |value: &str| AskedBy {
        value: value.to_owned(),
        ..by(KeyKind::Names)
    };
    for value in ["a", "b"] {
        let front = ArtworkOffer {
            reference: "front".to_owned(),
            address: None,
            size: None,
            credit: None,
        };
        let answer = ArtworkAnswer {
            of: subject(&rig.library, release),
            by: names(value),
            cassette_only: false,
            offers: vec![front],
        };
        assert!(rig.library.store_artwork_answer(answer).unwrap());
    }
    let record = rig.library.artwork_record(ArtworkOf::Cover(release));
    let record = record.unwrap().unwrap();
    let pictures = record.answers.iter().flat_map(|of| &of.offers);
    let pictures: Vec<_> = pictures.map(|of| of.picture).collect();
    assert_eq!(pictures, [Picture::Dropped; 2]);
    let front = |value: &str| OfferId {
        of: ArtworkOf::Cover(release),
        by: names(value),
        reference: "front".to_owned(),
    };
    let store = |value: &str| store(&rig, &covers, &front(value), png(80, [200, 30, 30]));
    assert_eq!(store("a"), None);
    assert_eq!(rig.one("SELECT count(*) FROM image"), "0");
    answer_by(&rig.library, release, names("c"), &["front"]);
    assert!(store("c").is_some());
    let status = "SELECT status FROM artwork_offer ORDER BY lookup_key";
    assert_eq!(rig.rows(status), ["pending", "pending", "stored"]);
}

/// No address is the same as none, so the same answer again leaves what is known.
#[test]
fn offer_without_an_address_keeps_its_size() {
    let (rig, release) = album();
    let answer = |size| {
        let front = ArtworkOffer {
            reference: "front".to_owned(),
            address: None,
            size,
            credit: None,
        };
        let answer = ArtworkAnswer {
            of: subject(&rig.library, release),
            by: by(KeyKind::Names),
            cassette_only: false,
            offers: vec![front],
        };
        assert!(rig.library.store_artwork_answer(answer).unwrap());
    };
    answer(Some((600, 500)));
    answer(None);
    let sizes = "SELECT width, height FROM artwork_offer";
    assert_eq!(rig.rows(sizes), ["600|500"]);
}

/// The cache has lost a picture, or a part of it, that the library has as stored.
/// It is downloaded again.
#[test]
fn offer_without_its_picture_waits_for_it_again() {
    let (rig, release) = album();
    let covers = covers(&rig);
    answer(&rig.library, release, KeyKind::Names, &["front"]);
    let front = offer(release, KeyKind::Names, "front");
    let show = || {
        let shown = covers.show_fetched_picture(&rig.library, &rig.server, front.clone());
        shown.unwrap()
    };
    let status = || rig.one("SELECT status FROM artwork_offer");
    assert!(!show());
    let picture = png(80, [200, 30, 30]);
    let hash = FetchedPicture::decode(picture.clone())
        .unwrap()
        .content_hash();
    let file = cache(&rig)
        .join("pictures")
        .join(ritornel_contract::hex::encode(&hash));
    let damage: [&dyn Fn(); 3] = [
        &|| std::fs::write(&file, &picture[..picture.len() - 1]).unwrap(),
        &|| std::fs::remove_file(&file).unwrap(),
        &|| {
            rig.server
                .transact(|tx, _, _| Ok(tx.execute("DELETE FROM picture_cache", [])?))
                .map(drop)
                .unwrap()
        },
    ];
    for damage in damage {
        store(&rig, &covers, &front, picture.clone()).unwrap();
        damage();
        assert_eq!(status(), "stored");
        assert!(!show());
        assert_eq!(status(), "pending");
        assert_eq!(on_the_wall(&rig), None);
    }
    store(&rig, &covers, &front, picture.clone()).unwrap();
    assert!(show());
}

#[test]
fn cover_that_shows_already_is_not_written_again() {
    let (rig, covers, release, art) = covered();
    let before = revisions(&rig);
    let front = offer(release, KeyKind::Names, "front");
    let again = covers.show_fetched_picture(&rig.library, &rig.server, front);
    assert!(again.unwrap());
    assert_eq!(revisions(&rig), before);
    assert_eq!(on_the_wall(&rig), Some(art));
}

/// What a listener said goes before the album's own art and before what is
/// fetched later.
#[test]
fn override_goes_before_own_art() {
    let (mut rig, covers, release, art) = covered();
    let own = png(300, [20, 30, 220]);
    std::fs::write(rig.root().join("Tin Weather/cover.png"), &own).unwrap();
    rig.scan();
    let own = on_the_wall(&rig);
    assert_ne!(own, Some(art));
    let set = |to: &str| {
        let set = format!("UPDATE artwork_display SET {to}");
        crate::invent::testing::tamper(&rig.library, &set);
    };
    let covered = || rig.library.stats().unwrap().releases_with_cover;
    set("override_own = 1");
    assert_eq!((on_the_wall(&rig), covered()), (Some(art), 1));
    set("image_id = NULL, source = NULL, reference = NULL, edition_unsure = 0");
    assert_eq!((on_the_wall(&rig), covered()), (None, 0));
    let front = offer(release, KeyKind::Names, "front");
    let shown = covers.show_fetched_picture(&rig.library, &rig.server, front);
    assert!(!shown.unwrap());
    answer(&rig.library, release, KeyKind::Names, &[]);
    assert_eq!((on_the_wall(&rig), covered()), (None, 0));
    assert_eq!(rig.one("SELECT count(*) FROM artwork_display"), "1");
}

/// The picture used longest ago goes first, with its scaled copies. One that
/// shows stays however old it is.
#[test]
fn eviction_spares_what_shows() {
    let (rig, release) = album();
    let names = ["shown", "old", "used", "new"];
    answer(&rig.library, release, KeyKind::Names, &names);
    let picture = |at: usize| png(80, [200, 40 * u8::try_from(at).unwrap(), 30]);
    // Room for two, of about one size.
    let covers = covers(&rig).with_picture_budget(2 * picture(0).len() as u64 + 20);
    let keep = |at: usize| {
        rig.clock.set(1_000 + i64::try_from(at).unwrap());
        let of = offer(release, KeyKind::Names, names[at]);
        store(&rig, &covers, &of, picture(at)).unwrap()
    };
    let render = |art| covers.render(&rig.library, &rig.server, art, 64);
    let shown = keep(0);
    let front = offer(release, KeyKind::Names, "shown");
    let shows = covers.show_fetched_picture(&rig.library, &rig.server, front);
    assert!(shows.unwrap());
    let [old, used] = [1, 2].map(keep);
    render(old).unwrap();
    rig.clock.set(2_000);
    render(used).unwrap();
    let stored = || rig.rows("SELECT reference FROM artwork_offer WHERE status = 'stored'");
    assert_eq!(stored().len(), 3);
    assert!(covers.cached(old, 64).is_some());
    // The next two make one too many, and then another.
    let new = keep(3);
    rig.clock.set(3_000);
    render(new).unwrap();
    let other_names = AskedBy {
        value: "other names".to_owned(),
        ..by(KeyKind::Names)
    };
    answer_by(&rig.library, release, other_names.clone(), &["last"]);
    let last = OfferId {
        by: other_names,
        ..offer(release, KeyKind::Names, "last")
    };
    store(&rig, &covers, &last, png(80, [9, 9, 200])).unwrap();
    assert_eq!(covers.cached(old, 64), None);
    assert!(matches!(render(old), Err(CoverError::NotFound)));
    let mut left = stored();
    left.sort();
    assert_eq!(files_in(&rig, "pictures"), left.len());
    assert!(left.contains(&"shown".to_owned()), "{left:?}");
    assert!(!left.contains(&"old".to_owned()), "{left:?}");
    render(shown).unwrap();
}

/// One that is larger than the budget takes no room from a smaller one, however
/// much later it was used.
#[test]
fn oversized_picture_leaves_the_smaller_ones() {
    let (rig, release) = album();
    let names = ["small", "large", "last"];
    answer(&rig.library, release, KeyKind::Names, &names);
    let small = png(80, [200, 30, 30]);
    let mut large = small.clone();
    large.resize(small.len() * 4, 0);
    let covers = covers(&rig).with_picture_budget(small.len() as u64 * 2);
    for (at, (name, picture)) in (1..).zip(names.iter().zip([small, large])) {
        rig.clock.set(at * 1_000);
        store(
            &rig,
            &covers,
            &offer(release, KeyKind::Names, name),
            picture,
        )
        .unwrap();
    }
    rig.clock.set(3_000);
    let last = offer(release, KeyKind::Names, "last");
    store(&rig, &covers, &last, png(80, [9, 9, 200])).unwrap();
    let stored = "SELECT reference FROM artwork_offer WHERE status = 'stored' ORDER BY 1";
    assert_eq!(rig.rows(stored), ["last", "small"]);
}

/// Its offer went while it was on its way, so it is held to the budget as any
/// other that nothing wants.
#[test]
fn picture_that_comes_too_late_has_no_room_of_its_own() {
    let (rig, release) = album();
    let covers = covers(&rig).with_picture_budget(0);
    let late = offer(release, KeyKind::Names, "gone");
    assert_eq!(store(&rig, &covers, &late, png(80, [9, 9, 200])), None);
    assert_eq!(files_in(&rig, "pictures"), 0);
}

/// Another album has the same picture in a file, which cannot be read now. What
/// was rendered of it is all that there is to serve.
#[test]
fn copies_of_a_files_picture_outlast_the_downloaded_one() {
    // With the ID of a picture that the library dropped before, and without.
    for dropped in [false, true] {
        let (mut rig, releases) = albums(&["Tin Weather", "Copper Hours"]);
        let same = png(80, [200, 30, 30]);
        std::fs::write(rig.root().join("Copper Hours/cover.png"), &same).unwrap();
        rig.scan();
        let covers = covers(&rig);
        let names = ["front", "dropped"];
        answer(&rig.library, releases[0], KeyKind::Names, &names);
        let front = offer(releases[0], KeyKind::Names, "front");
        let art = store(&rig, &covers, &front, same).unwrap();
        covers.render(&rig.library, &rig.server, art, 64).unwrap();
        std::fs::rename(rig.root(), rig.scratch.path().join("offline")).unwrap();
        if dropped {
            let gone = offer(releases[0], KeyKind::Names, "dropped");
            store(&rig, &covers, &gone, png(80, [9, 9, 200])).unwrap();
            answer(&rig.library, releases[0], KeyKind::Names, &["front"]);
        }
        let covers = covers.with_picture_budget(0);
        answer(&rig.library, releases[1], KeyKind::Names, &["another"]);
        let another = offer(releases[1], KeyKind::Names, "another");
        store(&rig, &covers, &another, png(80, [20, 200, 30])).unwrap();
        let pending = "SELECT status FROM artwork_offer WHERE reference = 'front'";
        assert_eq!(rig.one(pending), "pending");
        assert_eq!(files_in(&rig, "pictures"), 1);
        let row = "SELECT count(*) FROM image p JOIN release r ON r.display_image_id = p.id";
        assert_eq!(rig.one(row), "1");
        assert!(covers.cached(art, 64).is_some());
        assert!(cache(&rig).join(format!("covers/{art}.color")).exists());
    }
}

/// The library lets go of a picture's ID with the last offer that has it. Its
/// scaled copies go later, with its bytes.
#[test]
fn copies_of_a_dropped_picture_go_with_its_bytes() {
    let (rig, covers, release, art) = covered();
    covers.render(&rig.library, &rig.server, art, 64).unwrap();
    answer(&rig.library, release, KeyKind::Names, &["next"]);
    assert_eq!(rig.one("SELECT count(*) FROM image"), "0");
    assert!(covers.cached(art, 64).is_some());
    let covers = covers.with_picture_budget(0);
    let next = offer(release, KeyKind::Names, "next");
    let next = store(&rig, &covers, &next, png(80, [9, 9, 200])).unwrap();
    assert_eq!(covers.cached(art, 64), None);
    assert_eq!(files_in(&rig, "pictures"), 1);
    covers.render(&rig.library, &rig.server, next, 64).unwrap();
}

/// The same pixels in two files are told by one hash, whatever the bytes are.
#[test]
fn pixel_hash_is_of_what_is_seen() {
    let (rig, release) = album();
    let covers = covers(&rig);
    let names = ["plain", "alpha", "wider"];
    answer(&rig.library, release, KeyKind::Names, &names);
    let write = |picture: image::DynamicImage| {
        let mut written = std::io::Cursor::new(Vec::new());
        picture
            .write_to(&mut written, image::ImageFormat::Png)
            .unwrap();
        written.into_inner()
    };
    let grey = image::DynamicImage::new_rgb8(8, 4);
    let same = image::DynamicImage::from(grey.to_rgba8());
    let wider = image::DynamicImage::new_rgb8(4, 8);
    for (name, picture) in names.iter().zip([grey, same, wider]) {
        let of = offer(release, KeyKind::Names, name);
        store(&rig, &covers, &of, write(picture)).unwrap();
    }
    let hashes = "SELECT count(*) AS files, count(DISTINCT pixel_hash) AS seen FROM picture_cache";
    let counted = rig.server.read(|db| {
        Ok(db.query_row(hashes, [], |row| {
            Ok((row.get::<_, i64>("files")?, row.get::<_, i64>("seen")?))
        })?)
    });
    assert_eq!(counted.unwrap(), (3, 2));
}

/// Nobody in the library is that person, and what shows for them is kept as any picture
/// that shows is.
#[test]
fn portrait_of_somebody_credited_is_kept_while_it_shows() {
    let (rig, _) = albums(&["Low Tide"]);
    let covers = covers(&rig).with_picture_budget(0);
    let id = Id::from_bytes([7; 16]);
    let people = [PersonId::MusicBrainz(id), PersonId::Discogs(72)];
    let portraits = || {
        let people = people.into_iter().collect();
        let shown = rig
            .library
            .credits_snapshot(|at| at.portraits(&people, |_| true));
        shown.unwrap().into_keys().collect::<Vec<_>>()
    };
    for (person, colour) in people.into_iter().zip([[200, 30, 30], [30, 200, 30]]) {
        let of = ArtworkOf::Person(person);
        let state = rig.library.artwork_record(of).unwrap().unwrap().of;
        let by = by(KeyKind::LinkedArtist);
        let offers = ["shown", "spare"].map(|reference| ArtworkOffer {
            reference: reference.to_owned(),
            address: Some(format!("https://pictures.invalid/{reference}")),
            size: None,
            credit: None,
        });
        let answer = ArtworkAnswer {
            of: state.clone(),
            by: by.clone(),
            cassette_only: false,
            offers: offers.to_vec(),
        };
        assert!(rig.library.store_artwork_answer(answer).unwrap());
        for (side, reference) in [(80, "shown"), (81, "spare")] {
            let offer = OfferId {
                of,
                by: by.clone(),
                reference: reference.to_owned(),
            };
            let picture = FetchedPicture::decode(png(side, colour)).unwrap();
            let stored = covers.store_fetched_picture(
                &rig.library,
                &rig.server,
                &state,
                offer.clone(),
                &picture,
            );
            assert!(stored.unwrap().is_some());
            if reference == "shown" {
                let shown = covers.show_fetched_picture(&rig.library, &rig.server, offer);
                assert!(shown.unwrap());
            }
        }
    }
    assert_eq!(portraits(), people);
    // There is room for what shows, and for what came last.
    assert_eq!(files_in(&rig, "pictures"), 3);
    std::fs::remove_dir_all(cache(&rig).join("pictures")).unwrap();
    let covers = Covers::new(&cache(&rig)).unwrap();
    covers
        .reconcile_displayed_artwork(&rig.library, &rig.server)
        .unwrap();
    assert_eq!(portraits(), []);
    let images = rig.library.read(|db| {
        let count = "SELECT count(*) AS images FROM image";
        Ok(db.query_row(count, [], |row| row.get::<_, i64>("images"))?)
    });
    assert_eq!(images.unwrap(), 0);
}

/// Display mutations for `person_portrait` touch `InvalidationSet::CREDITS`, while album
/// covers, artist portraits and artist headers touch `InvalidationSet::ARTWORK`; losing a
/// picture shared by both touches both domains in one commit.
#[test]
fn person_portrait_display_mutations_touch_credits_not_artwork() {
    use std::sync::{Arc, Mutex};

    use ritornel_contract::hex;
    use ritornel_store::InvalidationSet;

    let mut rig = Rig::new();
    let tags = [
        ("TIT2", "Relay"),
        ("TPE1", "Moss Arcade"),
        ("TALB", "Tin Weather"),
        (
            "TXXX",
            "MusicBrainz Artist Id\x0000000000-0000-4000-8000-0000000000a1",
        ),
    ];
    let bytes = crate::proposal_tests::aiff(75, 1, &tags);
    crate::proposal_tests::write(&mut rig, "Tin Weather/1.aiff", &bytes);
    rig.scan();
    let release = Id::from_bytes(
        rig.library
            .read(|db| {
                let of = "SELECT public_uuid FROM release WHERE display_title = 'Tin Weather'";
                Ok(db.query_row(of, [], |row| row.get("public_uuid"))?)
            })
            .unwrap(),
    );
    let covers = covers(&rig);
    let touched = Arc::new(Mutex::new(Vec::<InvalidationSet>::new()));
    let recorded = Arc::clone(&touched);
    rig.library.on_commit(Arc::new(move |committed| {
        if !committed.touched.is_empty() {
            recorded.lock().unwrap().push(committed.touched);
        }
    }));
    let take = || std::mem::take(&mut *touched.lock().unwrap());

    let person = ArtworkOf::Person(PersonId::Discogs(72));
    let person_state = rig.library.artwork_record(person).unwrap().unwrap().of;
    let person_by = by(KeyKind::LinkedArtist);
    let make_offer = |reference: &str| ArtworkOffer {
        reference: reference.to_owned(),
        address: Some(format!("https://pictures.invalid/{reference}")),
        size: Some((600, 600)),
        credit: None,
    };
    let store_and_show = |of: ArtworkOf,
                          state: &SubjectState,
                          asked_by: &AskedBy,
                          reference: &str,
                          bytes: Vec<u8>| {
        let offer = OfferId {
            of,
            by: asked_by.clone(),
            reference: reference.to_owned(),
        };
        let picture = FetchedPicture::decode(bytes).unwrap();
        covers
            .store_fetched_picture(&rig.library, &rig.server, state, offer.clone(), &picture)
            .unwrap()
            .unwrap();
        assert!(
            covers
                .show_fetched_picture(&rig.library, &rig.server, offer)
                .unwrap()
        );
    };

    // 1. Showing a person portrait emits CREDITS only.
    assert!(
        rig.library
            .store_artwork_answer(ArtworkAnswer {
                of: person_state.clone(),
                by: person_by.clone(),
                cassette_only: false,
                offers: vec![make_offer("p1")],
            })
            .unwrap()
    );
    let shared_bytes = png(320, [200, 30, 30]);
    store_and_show(
        person,
        &person_state,
        &person_by,
        "p1",
        shared_bytes.clone(),
    );
    assert_eq!(take(), [InvalidationSet::CREDITS]);

    // 2. Replacing the answer without "p1" clears display via settle_by -> CREDITS only.
    assert!(
        rig.library
            .store_artwork_answer(ArtworkAnswer {
                of: person_state.clone(),
                by: person_by.clone(),
                cassette_only: false,
                offers: vec![make_offer("p2")],
            })
            .unwrap()
    );
    assert_eq!(take(), [InvalidationSet::CREDITS]);

    // 3. Showing "p2" then hiding via hide_artwork -> CREDITS only.
    store_and_show(
        person,
        &person_state,
        &person_by,
        "p2",
        shared_bytes.clone(),
    );
    assert_eq!(take(), [InvalidationSet::CREDITS]);
    let shown = rig
        .library
        .artwork_record(person)
        .unwrap()
        .unwrap()
        .shown
        .unwrap();
    rig.library.hide_artwork(person, shown).unwrap();
    assert_eq!(take(), [InvalidationSet::CREDITS]);

    // 4. Showing an album cover emits ARTWORK only.
    let cover_of = ArtworkOf::Cover(release);
    let cover_state = subject(&rig.library, release);
    let cover_by = by(KeyKind::Names);
    answer(&rig.library, release, KeyKind::Names, &["front"]);
    store_and_show(
        cover_of,
        &cover_state,
        &cover_by,
        "front",
        shared_bytes.clone(),
    );
    assert_eq!(take(), [InvalidationSet::ARTWORK]);

    // 5. Artist portrait and header still emit ARTWORK only.
    let artist_id: Id = rig
        .library
        .read(|db| {
            let uuid: [u8; 16] =
                db.query_row("SELECT public_uuid FROM artist LIMIT 1", [], |row| {
                    row.get("public_uuid")
                })?;
            Ok(Id::from_bytes(uuid))
        })
        .unwrap();
    for (of, reference, colour) in [
        (ArtworkOf::Portrait(artist_id), "ap", [30, 200, 30]),
        (ArtworkOf::Header(artist_id), "ah", [30, 30, 200]),
    ] {
        let state = rig.library.artwork_record(of).unwrap().unwrap().of;
        let asked_by = by(KeyKind::Artist);
        assert!(
            rig.library
                .store_artwork_answer(ArtworkAnswer {
                    of: state.clone(),
                    by: asked_by.clone(),
                    cassette_only: false,
                    offers: vec![make_offer(reference)],
                })
                .unwrap()
        );
        store_and_show(of, &state, &asked_by, reference, png(320, colour));
        assert_eq!(take(), [InvalidationSet::ARTWORK]);
    }

    // 6. forget_pictures for an album-cover-only image emits ARTWORK only.
    let only_cover_bytes = png(320, [180, 120, 40]);
    answer(&rig.library, release, KeyKind::Names, &["front2"]);
    take();
    store_and_show(
        cover_of,
        &cover_state,
        &cover_by,
        "front2",
        only_cover_bytes,
    );
    assert_eq!(take(), [InvalidationSet::ARTWORK]);
    let cover_hash = rig
        .library
        .read(|db| {
            let hash: [u8; 32] = db.query_row(
                "SELECT p.content_hash FROM artwork_display d JOIN image p ON p.id = d.image_id
                 WHERE d.subject_kind = 'album_cover'",
                [],
                |row| row.get("content_hash"),
            )?;
            Ok(hash)
        })
        .unwrap();
    let cover_file = cache(&rig).join(format!("pictures/{}", hex::encode(&cover_hash)));
    std::fs::remove_file(cover_file).unwrap();
    covers
        .reconcile_displayed_artwork(&rig.library, &rig.server)
        .unwrap();
    assert_eq!(take(), [InvalidationSet::ARTWORK]);

    // 7. forget_pictures for a picture shared by BOTH an album_cover and a person_portrait
    // emits CREDITS | ARTWORK.
    answer(&rig.library, release, KeyKind::Names, &["front3"]);
    store_and_show(
        cover_of,
        &cover_state,
        &cover_by,
        "front3",
        shared_bytes.clone(),
    );
    assert!(
        rig.library
            .store_artwork_answer(ArtworkAnswer {
                of: person_state.clone(),
                by: person_by.clone(),
                cassette_only: false,
                offers: vec![make_offer("p3")],
            })
            .unwrap()
    );
    store_and_show(person, &person_state, &person_by, "p3", shared_bytes);
    take();
    let shared_hash = rig
        .library
        .read(|db| {
            let hash: [u8; 32] = db.query_row(
                "SELECT p.content_hash FROM artwork_display d JOIN image p ON p.id = d.image_id
                 WHERE d.subject_kind = 'person_portrait'",
                [],
                |row| row.get("content_hash"),
            )?;
            Ok(hash)
        })
        .unwrap();
    let shared_file = cache(&rig).join(format!("pictures/{}", hex::encode(&shared_hash)));
    std::fs::remove_file(shared_file).unwrap();
    covers
        .reconcile_displayed_artwork(&rig.library, &rig.server)
        .unwrap();
    assert_eq!(
        take(),
        [InvalidationSet::CREDITS | InvalidationSet::ARTWORK]
    );
}

/// Verified MusicBrainz -> Discogs links share stored portrait downloads in both
/// `write_answer` and `store_offered_picture`, while unlinked subjects stay isolated.
#[test]
fn verified_cross_provider_links_share_downloaded_portrait_offers() {
    use crate::artist_links::store_links;
    use crate::artwork::ARTIST;
    use crate::identification::Identifier;
    use ritornel_source::{SubjectKind, SubjectLinks};

    let (rig, _) = albums(&["Low Tide"]);
    let covers = covers(&rig);
    let mbid = Id::from_bytes([9; 16]);
    store_links(
        &rig.library,
        "musicbrainz",
        Identifier::given(ARTIST, &mbid.to_string()),
        Some(SubjectLinks {
            kind: SubjectKind::Person,
            wikidata: None,
            discogs: Some("72".to_owned()),
        }),
    )
    .unwrap();

    let mb_person = ArtworkOf::Person(PersonId::MusicBrainz(mbid));
    let discogs_person = ArtworkOf::Person(PersonId::Discogs(72));
    let unlinked = ArtworkOf::Person(PersonId::Discogs(99));
    let offer_by = AskedBy {
        source: "discogs".to_owned(),
        kind: KeyKind::LinkedArtist,
        value: "72".to_owned(),
    };
    let one_offer = ArtworkOffer {
        reference: "https://pictures.invalid/72.png".to_owned(),
        address: Some("https://pictures.invalid/72.png".to_owned()),
        size: Some((80, 80)),
        credit: Some((
            "Data provided by Discogs".to_owned(),
            Some("https://www.discogs.com/artist/72".to_owned()),
        )),
    };

    // Case 1: both pending before download -> `store_offered_picture` fills both peers,
    // and leaves an unlinked subject pending.
    for of in [mb_person, discogs_person, unlinked] {
        let state = rig.library.artwork_record(of).unwrap().unwrap().of;
        assert!(
            rig.library
                .store_artwork_answer(ArtworkAnswer {
                    of: state,
                    by: offer_by.clone(),
                    cassette_only: false,
                    offers: vec![one_offer.clone()],
                })
                .unwrap()
        );
    }
    let mb_state = rig.library.artwork_record(mb_person).unwrap().unwrap().of;
    let picture = FetchedPicture::decode(png(80, [40, 120, 200])).unwrap();
    let stored_id = covers
        .store_fetched_picture(
            &rig.library,
            &rig.server,
            &mb_state,
            OfferId {
                of: mb_person,
                by: offer_by.clone(),
                reference: one_offer.reference.clone(),
            },
            &picture,
        )
        .unwrap()
        .unwrap();

    let linked_rec = rig.library.artwork_record(discogs_person).unwrap().unwrap();
    assert_eq!(linked_rec.answers[0].offers[0].picture, Picture::Stored);
    assert_eq!(linked_rec.answers[0].offers[0].image, Some(stored_id));

    let unlinked_rec = rig.library.artwork_record(unlinked).unwrap().unwrap();
    assert_eq!(unlinked_rec.answers[0].offers[0].picture, Picture::Pending);

    // Case 2: peer already stored before a new `store_artwork_answer` arrives ->
    // `write_answer` reuses the stored offer immediately.
    let discogs_state = rig
        .library
        .artwork_record(discogs_person)
        .unwrap()
        .unwrap()
        .of;
    assert!(
        rig.library
            .store_artwork_answer(ArtworkAnswer {
                of: discogs_state.clone(),
                by: offer_by.clone(),
                cassette_only: false,
                offers: Vec::new(),
            })
            .unwrap()
    );
    assert!(
        rig.library
            .store_artwork_answer(ArtworkAnswer {
                of: discogs_state,
                by: offer_by,
                cassette_only: false,
                offers: vec![one_offer],
            })
            .unwrap()
    );
    let reused = rig.library.artwork_record(discogs_person).unwrap().unwrap();
    assert_eq!(reused.answers[0].offers[0].picture, Picture::Stored);
    assert_eq!(reused.answers[0].offers[0].image, Some(stored_id));
}

/// `person_portraits` reuses a library artist's folder portrait (without spurious credit),
/// respects `override_own` (including an explicit hide), and obeys `may_have`.
#[test]
fn person_portraits_reuse_folder_portrait_and_respect_override_and_may_have() {
    use std::collections::BTreeSet;

    use crate::artist_links::{may_have_portrait, store_links};
    use crate::artwork::ARTIST;
    use crate::identification::Identifier;
    use ritornel_source::{SubjectKind, SubjectLinks};
    use ritornel_store::{InvalidationSet, WriteScope};

    let (rig, release) = album();
    let covers = covers(&rig);
    let mbid = Id::from_bytes([11; 16]);
    let write_req = |method| {
        crate::WriteRequest {
            method,
            command: None,
            client: None,
        }
        .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
    };
    let (artist_id, artist_uuid): (i64, Id) = rig
        .library
        .read(|db| {
            Ok(db.query_row(
                "SELECT id, public_uuid FROM artist ORDER BY id LIMIT 1",
                [],
                |row| Ok((row.get("id")?, Id::from_bytes(row.get("public_uuid")?))),
            )?)
        })
        .unwrap();
    answer(&rig.library, release, KeyKind::Names, &["folder-src"]);
    let folder_art = store(
        &rig,
        &covers,
        &offer(release, KeyKind::Names, "folder-src"),
        png(90, [10, 140, 210]),
    )
    .unwrap();
    rig.library
        .write(write_req("test.artist_setup"), move |write| {
            let db = write.connection();
            db.execute(
                "INSERT INTO artist_key (key_kind, key_value, artist_id, rev)
                 VALUES ('mbid', ?1, ?2, ?3)",
                (mbid.to_string(), artist_id, write.rev()),
            )?;
            db.execute(
                "INSERT INTO artist_image
                   (artist_id, kind, image_id, folder_id, path, matched_by, rev)
                 SELECT ?1, 'portrait', id, (SELECT min(id) FROM source),
                        'portrait.png', 'mbid', ?3
                 FROM image WHERE public_uuid = ?2",
                (artist_id, folder_art.as_bytes(), write.rev()),
            )?;
            Ok(String::new())
        })
        .unwrap();
    store_links(
        &rig.library,
        "musicbrainz",
        Identifier::given(ARTIST, &mbid.to_string()),
        Some(SubjectLinks {
            kind: SubjectKind::Person,
            wikidata: None,
            discogs: Some("88".to_owned()),
        }),
    )
    .unwrap();

    let people = BTreeSet::from([PersonId::MusicBrainz(mbid), PersonId::Discogs(88)]);
    let read = || {
        rig.library
            .credits_snapshot(|at| at.portraits(&people, may_have_portrait))
            .unwrap()
    };

    // Folder portrait is reused for both the MBID and verified Discogs ID without credit.
    let shown = read();
    for person in &people {
        let (art, source) = &shown[person];
        assert_eq!(*art, folder_art);
        assert_eq!(source.credit, None);
    }

    // An explicit `override_own = 1` hide (`image_id = NULL`) suppresses the folder portrait.
    rig.library
        .write(write_req("test.hide_artist"), move |write| {
            write.connection().execute(
                "INSERT INTO artwork_display
                   (subject_kind, subject_key, entity_id, override_own, edition_unsure,
                    shown_at_ms, rev)
                 VALUES ('artist_portrait', ?1, ?2, 1, 0, ?3, ?4)",
                (
                    artist_uuid.to_string(),
                    artist_id,
                    write.now_ms(),
                    write.rev(),
                ),
            )?;
            Ok(String::new())
        })
        .unwrap();
    assert!(read().is_empty());

    // Remove the hide, then mark the entity as `Other`: `may_have` still blocks reuse.
    rig.library
        .write(write_req("test.unhide_artist"), move |write| {
            write.connection().execute(
                "DELETE FROM artwork_display WHERE subject_kind = 'artist_portrait'",
                [],
            )?;
            Ok(String::new())
        })
        .unwrap();
    assert_eq!(read().len(), 2);
    store_links(
        &rig.library,
        "musicbrainz",
        Identifier::given(ARTIST, &mbid.to_string()),
        Some(SubjectLinks {
            kind: SubjectKind::Other,
            wikidata: None,
            discogs: Some("88".to_owned()),
        }),
    )
    .unwrap();
    assert!(read().is_empty());
}
