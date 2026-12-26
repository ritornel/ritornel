//! What becomes of downloaded covers when the match they were found by is refused.

use ritornel_contract::{IdentificationListParams, ListParams};
use ritornel_domain::artwork::KeyKind;
use ritornel_store::InvalidationSet;

use super::by_hand::{attached_match, seen};
use super::*;
use crate::artwork_tests::{answer, covers, id, offer, png, show, store as fetch};
use crate::{WriteRequest, Written};

const ALBUM: &str = "musicbrainz:release-group";

fn refuse(rig: &Rig, release: Id) -> Written {
    let request = WriteRequest {
        method: "test.refuse",
        command: None,
        client: None,
    };
    let shown = (release, seen(&rig.library, release));
    let refused = rig
        .library
        .refuse_match(request, shown, id(MUSICBRAINZ, "1"), |_, _| String::new());
    refused.unwrap()
}

fn on_the_wall(rig: &Rig) -> Option<Id> {
    let page = rig.library.list_albums(&ListParams::default()).unwrap();
    page.items[0].image_id.map(Into::into)
}

/// Stores one offer for each of these keys, by the match that they come from.
fn offered(rig: &Rig, release: Id, kinds: &[(KeyKind, &str)]) {
    for (kind, reference) in kinds {
        let matched = match kind {
            KeyKind::Names => None,
            KeyKind::ReleaseGroup => Some(id(&album_scheme(rig), "g")),
            _ => Some(id(MUSICBRAINZ, "1")),
        };
        answer(&rig.library, release, *kind, matched, &[reference]);
    }
}

fn album_scheme(rig: &Rig) -> String {
    let scheme = rig.one("SELECT album_scheme FROM release_identification");
    assert_eq!(scheme, ALBUM);
    scheme
}

#[tokio::test]
async fn covers_found_by_the_match_go_with_it() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    offered(
        &rig,
        release,
        &[(KeyKind::Release, "a"), (KeyKind::ReleaseGroup, "b")],
    );
    let front = offer(release, KeyKind::Release, "a");
    show(&rig, &covers, &front, png(80, [200, 30, 30]));
    let before = rig.revision();
    let written = refuse(&rig, release);
    let both = InvalidationSet::IDENTIFICATION | InvalidationSet::ARTWORK;
    assert_eq!(written.touched, both);
    assert_eq!(rig.revision(), before + 1);
    assert_eq!(on_the_wall(&rig), None);
    for table in [
        "artwork_lookup",
        "artwork_offer",
        "artwork_display",
        "image",
    ] {
        assert_eq!(rig.one(&format!("SELECT count(*) FROM {table}")), "0");
    }
}

#[tokio::test]
async fn stored_cover_found_by_names_takes_the_place() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    offered(
        &rig,
        release,
        &[(KeyKind::Release, "a"), (KeyKind::Names, "c")],
    );
    let by_names = offer(release, KeyKind::Names, "c");
    let other = fetch(&rig, &covers, &by_names, png(90, [20, 200, 30])).unwrap();
    let front = offer(release, KeyKind::Release, "a");
    show(&rig, &covers, &front, png(80, [200, 30, 30]));
    refuse(&rig, release);
    assert_eq!(on_the_wall(&rig), Some(other));
    assert_eq!(rig.rows("SELECT key_kind FROM artwork_lookup"), ["names"]);
    assert_eq!(rig.rows("SELECT reference FROM artwork_offer"), ["c"]);
    assert_eq!(rig.one("SELECT edition_unsure FROM artwork_display"), "1");
    assert_eq!(rig.one("SELECT count(*) FROM image"), "1");
}

/// A cover that shows is not taken for another when the names found it as well,
/// but it may now be another edition's.
#[tokio::test]
async fn cover_that_names_found_too_stays() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    let same = png(80, [200, 30, 30]);
    offered(
        &rig,
        release,
        &[(KeyKind::Barcode, "a"), (KeyKind::Names, "a")],
    );
    let by_names = offer(release, KeyKind::Names, "a");
    fetch(&rig, &covers, &by_names, same.clone()).unwrap();
    let art = show(&rig, &covers, &offer(release, KeyKind::Barcode, "a"), same);
    assert_eq!(rig.one("SELECT edition_unsure FROM artwork_display"), "0");
    refuse(&rig, release);
    assert_eq!(on_the_wall(&rig), Some(art));
    assert_eq!(rig.one("SELECT edition_unsure FROM artwork_display"), "1");
}

/// A cover found by a match before this one is of no match that is in force.
#[tokio::test]
async fn cover_of_an_earlier_match_does_not_take_the_place() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    offered(&rig, release, &[(KeyKind::Release, "a")]);
    let earlier = Some(id(MUSICBRAINZ, "earlier"));
    answer(&rig.library, release, KeyKind::Barcode, earlier, &["b"]);
    let old = offer(release, KeyKind::Barcode, "b");
    fetch(&rig, &covers, &old, png(90, [20, 200, 30])).unwrap();
    let front = offer(release, KeyKind::Release, "a");
    show(&rig, &covers, &front, png(80, [200, 30, 30]));
    refuse(&rig, release);
    assert_eq!(on_the_wall(&rig), None);
}

/// It was on its way when the match was refused.
#[tokio::test]
async fn late_picture_of_a_refused_match_is_not_stored() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    offered(&rig, release, &[(KeyKind::Release, "a")]);
    refuse(&rig, release);
    let before = rig.revision();
    let front = offer(release, KeyKind::Release, "a");
    let late = fetch(&rig, &covers, &front, png(80, [200, 30, 30]));
    assert_eq!(late, None);
    assert_eq!(rig.revision(), before);
}

/// A cover that comes in while the listener looks changes nothing that they
/// decide by.
#[tokio::test]
async fn cover_does_not_make_what_was_seen_stale() {
    let (rig, release) = attached_match().await;
    let shown = seen(&rig.library, release);
    let covers = covers(&rig);
    offered(&rig, release, &[(KeyKind::Names, "c")]);
    let front = offer(release, KeyKind::Names, "c");
    let art = show(&rig, &covers, &front, png(80, [200, 30, 30]));
    assert_eq!(seen(&rig.library, release), shown);
    let params = IdentificationListParams::default();
    let listed = rig.library.identifications(&params, true).unwrap();
    let here = listed.identifications[0].release.as_ref().unwrap();
    assert_eq!(here.image_id, Some(art.into()));
}
