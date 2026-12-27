//! What becomes of downloaded covers when the match they were found by is refused.

use ritornel_contract::{IdentificationListParams, ListParams};
use ritornel_domain::artwork::KeyKind;
use ritornel_store::InvalidationSet;

use super::by_hand::{attached_match, seen};
use super::*;
use crate::artwork::{ArtworkAnswer, ArtworkOf, ArtworkOffer, AskedBy, OfferId};
use crate::artwork_tests::{answer, by, covers, id, offer, png, show, store as fetch, subject};
use crate::{WriteRequest, Written};

pub(super) fn refuse(rig: &Rig, release: Id) -> Written {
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

pub(super) fn on_the_wall(rig: &Rig) -> Option<Id> {
    let page = rig
        .library
        .list_albums(&ListParams::default(), false)
        .unwrap();
    page.items[0].image_id.map(Into::into)
}

/// Stores one offer for each of these keys.
pub(super) fn offered(rig: &Rig, release: Id, kinds: &[(KeyKind, &str)]) {
    for (kind, reference) in kinds {
        answer(&rig.library, release, *kind, &[reference]);
    }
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

/// Which cover comes next is for the policy to say, and whether it is held for the
/// cache: here its file is gone.
#[tokio::test]
async fn no_other_cover_takes_the_place() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    offered(
        &rig,
        release,
        &[(KeyKind::Release, "a"), (KeyKind::Names, "c")],
    );
    let by_names = offer(release, KeyKind::Names, "c");
    fetch(&rig, &covers, &by_names, png(90, [20, 200, 30])).unwrap();
    let front = offer(release, KeyKind::Release, "a");
    show(&rig, &covers, &front, png(80, [200, 30, 30]));
    std::fs::remove_dir_all(rig.scratch.path().join("cache/pictures")).unwrap();
    refuse(&rig, release);
    assert_eq!(on_the_wall(&rig), None);
    assert_eq!(rig.one("SELECT count(*) FROM artwork_display"), "0");
    assert_eq!(rig.rows("SELECT key_kind FROM artwork_lookup"), ["names"]);
    let left = rig.rows("SELECT reference, status FROM artwork_offer");
    assert_eq!(left, ["c|stored"]);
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

/// Nobody needs to be asked for another. What the names found stays.
#[tokio::test]
async fn cover_goes_with_the_choice_that_found_it() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    let choice = by_hand::choose(&rig.library, 1, release, "2").unwrap();
    let (match_key, names) = (KeyKind::Release, KeyKind::Names);
    offered(&rig, release, &[(match_key, "a"), (names, "c")]);
    let front = offer(release, match_key, "a");
    show(&rig, &covers, &front, png(80, [200, 30, 30]));
    // Another choice takes its place, and is undone while the names' cover shows.
    let other = by_hand::choose(&rig.library, 2, release, "1").unwrap();
    assert_ne!(choice, other);
    assert_eq!(on_the_wall(&rig), None);
    let by_names = offer(release, names, "c");
    let art = show(&rig, &covers, &by_names, png(90, [20, 200, 30]));
    by_hand::undo(&rig.library, 3, other).unwrap();
    assert_eq!(on_the_wall(&rig), Some(art));
}

/// A match that was undone leaves what it found, which is of no match in force: it
/// does not show again, even where it has the very picture that showed.
#[tokio::test]
async fn cover_of_an_undone_match_does_not_come_back() {
    for same in [false, true] {
        let (rig, release) = attached_match().await;
        let covers = covers(&rig);
        let (red, green) = (png(80, [200, 30, 30]), png(90, [20, 200, 30]));
        let undone = by_hand::choose(&rig.library, 1, release, "2").unwrap();
        let reference = if same { "a" } else { "b" };
        answer(&rig.library, release, KeyKind::Barcode, &[reference]);
        let old = offer(release, KeyKind::Barcode, reference);
        let picture = if same { &red } else { &green };
        show(&rig, &covers, &old, picture.clone());
        by_hand::undo(&rig.library, 2, undone).unwrap();
        by_hand::choose(&rig.library, 3, release, "1").unwrap();
        // The same source, asked by another barcode.
        let now = AskedBy {
            value: "another barcode".to_owned(),
            ..by(KeyKind::Barcode)
        };
        rig.library
            .store_artwork_answer(ArtworkAnswer {
                of: subject(&rig.library, release),
                by: now.clone(),
                cassette_only: false,
                offers: vec![ArtworkOffer {
                    reference: "a".to_owned(),
                    address: Some("https://pictures.invalid/a".to_owned()),
                    size: None,
                    credit: None,
                }],
            })
            .unwrap();
        let front = OfferId {
            by: now,
            ..offer(release, KeyKind::Barcode, "a")
        };
        show(&rig, &covers, &front, red);
        offered(&rig, release, &[(KeyKind::Names, "c")]);
        refuse(&rig, release);
        assert_eq!(on_the_wall(&rig), None, "same: {same}");
        answer(&rig.library, release, KeyKind::Names, &[]);
        assert_eq!(on_the_wall(&rig), None, "same: {same}");
        assert_eq!(rig.one("SELECT count(*) FROM artwork_display"), "0");
    }
}

/// An undone match, the one in force and the names all found the picture that
/// shows. The undone one neither keeps it nor has its credit shown.
#[tokio::test]
async fn undone_match_does_not_keep_a_cover() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    let found = |kind, credit: &str| {
        let key = AskedBy {
            value: format!("the key of {credit}"),
            ..by(kind)
        };
        let answer = ArtworkAnswer {
            of: subject(&rig.library, release),
            by: key.clone(),
            cassette_only: false,
            offers: vec![ArtworkOffer {
                reference: "a".to_owned(),
                address: Some("https://pictures.invalid/a".to_owned()),
                size: None,
                credit: Some((
                    credit.to_owned(),
                    Some("https://pictures.invalid".to_owned()),
                )),
            }],
        };
        rig.library.store_artwork_answer(answer.clone()).unwrap();
        let of = OfferId {
            of: ArtworkOf::Cover(release),
            by: key,
            reference: "a".to_owned(),
        };
        show(&rig, &covers, &of, png(80, [200, 30, 30]));
        answer
    };
    let shown = || rig.rows("SELECT credit_line, edition_unsure FROM artwork_display");
    let undone = by_hand::choose(&rig.library, 1, release, "2").unwrap();
    found(KeyKind::Barcode, "undone");
    by_hand::undo(&rig.library, 2, undone).unwrap();
    by_hand::choose(&rig.library, 3, release, "1").unwrap();
    let names = found(KeyKind::Names, "names");
    found(KeyKind::Barcode, "accepted");
    assert_eq!(shown(), ["accepted|0"]);
    refuse(&rig, release);
    assert_eq!(shown(), ["names|1"]);
    answer_none(&rig, release, names);
    assert_eq!(shown(), [""; 0]);
    assert_eq!(on_the_wall(&rig), None);
}

/// The source has nothing any more by the key of this answer.
fn answer_none(rig: &Rig, release: Id, before: ArtworkAnswer) {
    let empty = ArtworkAnswer {
        of: subject(&rig.library, release),
        offers: Vec::new(),
        ..before
    };
    assert!(rig.library.store_artwork_answer(empty).unwrap());
}

/// Nothing found or refused says anything of a cover that the listener picked.
#[tokio::test]
async fn picked_cover_stays_as_it_is() {
    let (rig, release) = attached_match().await;
    let covers = covers(&rig);
    offered(&rig, release, &[(KeyKind::Barcode, "a")]);
    let front = offer(release, KeyKind::Barcode, "a");
    let art = show(&rig, &covers, &front, png(80, [200, 30, 30]));
    let pick = "UPDATE artwork_display SET override_own = 1, credit_line = 'picked'";
    crate::invent::testing::tamper(&rig.library, pick);
    let shown = || rig.rows("SELECT * FROM artwork_display");
    let picked = shown();
    // Offered with another credit, not offered, and of a refused match.
    offered(&rig, release, &[(KeyKind::Barcode, "a")]);
    assert_eq!(shown(), picked);
    answer(&rig.library, release, KeyKind::Barcode, &[]);
    assert_eq!(shown(), picked);
    refuse(&rig, release);
    assert_eq!(shown(), picked);
    assert_eq!(on_the_wall(&rig), Some(art));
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

/// What a new lookup found takes the place of the match in one write, which nobody
/// needs to follow with another: covers may be looked for no more.
#[tokio::test]
async fn cover_goes_when_another_decision_is_stored() {
    let same = decided(&only(&attached_match().await.0), &one()).await;
    let other = known(&[pressing("2", "h", 1991, &[&FIRST])]);
    let other = decided(&only(&attached_match().await.0), &other).await;
    assert_eq!(other.outcome, DecisionOutcome::Attached);
    let nothing = decided(&Evidence::default(), &Fake::default()).await;
    assert_eq!(nothing.outcome, DecisionOutcome::Nothing);
    let suggested = StoredDecision {
        outcome: DecisionOutcome::Suggested,
        ..same.clone()
    };
    for (decision, stays) in [
        (same, true),
        (other, false),
        (nothing, false),
        (suggested, false),
    ] {
        let outcome = decision.outcome;
        let (rig, release) = attached_match().await;
        let covers = covers(&rig);
        offered(&rig, release, &[(KeyKind::Release, "a")]);
        let front = offer(release, KeyKind::Release, "a");
        let art = show(&rig, &covers, &front, png(80, [200, 30, 30]));
        let (tell, told) = std::sync::mpsc::channel();
        let hear = move |committed: crate::Committed| tell.send(committed.touched).unwrap();
        rig.library.on_commit(std::sync::Arc::new(hear));
        let before = rig.revision();
        store(&rig, decision);
        assert_eq!(rig.revision(), before + 1);
        let mut touched = InvalidationSet::IDENTIFICATION;
        if !stays {
            touched |= InvalidationSet::ARTWORK;
        }
        assert_eq!(
            told.try_iter().collect::<Vec<_>>(),
            [touched],
            "{outcome:?}"
        );
        assert_eq!(on_the_wall(&rig), stays.then_some(art), "{outcome:?}");
    }
}
