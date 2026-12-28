//! Covers that are looked for by a match that is only suggested, and what becomes of them
//! once it is anything else.

use ritornel_domain::artwork::{ArtworkRole, KeyKind};
use ritornel_store::InvalidationSet;

use super::by_hand::{accept, choose, matched};
use super::refused_covers::{offered, on_the_wall, refuse};
use super::*;
use crate::artwork::{ArtworkAnswer, ArtworkOf, NewChoice, PickedPicture};
use crate::artwork_tests::{answer, by, covers, offer, png, show, subject};
use crate::covers::Covers;
use crate::{Error, WriteRequest};

const RED: [u8; 3] = [200, 30, 30];

/// The only release, with "1" of album "g" suggested, in a run that looks for covers by
/// that or not.
async fn suggested(is_on: bool) -> (Rig, Id) {
    let (rig, release) = matched(&asking()).await;
    (in_run(rig, is_on), release)
}

fn asking() -> Policy {
    attaching("disc_id.outcome = \"ask\"")
}

/// The same library in a run with this setting.
fn in_run(mut rig: Rig, is_on: bool) -> Rig {
    rig.library = rig.library.with_suggested_covers(is_on);
    rig
}

/// The suggested release, with a cover that this key found, which shows.
async fn covered_by(kind: KeyKind) -> (Rig, Covers, Id, Id) {
    let (rig, release) = suggested(true).await;
    let covers = covers(&rig);
    offered(&rig, release, &[(kind, "a")]);
    let art = show(&rig, &covers, &offer(release, kind, "a"), png(80, RED));
    (rig, covers, release, art)
}

/// Whether each offer, and then what shows, may be of another edition.
fn unsure(rig: &Rig) -> String {
    let offers = "SELECT edition_unsure FROM artwork_offer ORDER BY key_kind";
    format!("{} {}", rig.rows(offers).concat(), shown(rig))
}

/// The same of what shows.
fn shown(rig: &Rig) -> String {
    rig.rows("SELECT edition_unsure FROM artwork_display")
        .concat()
}

fn start(rig: &Rig, covers: &Covers) {
    let checked = covers.reconcile_displayed_artwork(&rig.library, &rig.server);
    checked.unwrap();
}

#[tokio::test]
async fn suggestion_counts_only_where_the_settings_say_so() {
    for is_on in [false, true] {
        let (rig, release) = suggested(is_on).await;
        let state = subject(&rig.library, release);
        assert_eq!(
            (state.matched().is_some(), state.is_suggested()),
            (is_on, is_on)
        );
        // It is the same in the list of all albums.
        let wanted = rig.library.artwork_wanted(ArtworkRole::Cover).unwrap();
        assert_eq!(wanted.len(), 1);
        assert_eq!(wanted[0].of, state);
        // Credits are not fetched by it.
        assert_eq!(rig.library.credited(|_| true).unwrap().albums, []);
        let answer = ArtworkAnswer {
            of: state,
            by: by(KeyKind::Release),
            cassette_only: false,
            offers: Vec::new(),
        };
        let stored = rig.library.store_artwork_answer(answer);
        assert_eq!(matches!(stored, Err(Error::Invalid(_))), !is_on);
    }
}

#[tokio::test]
async fn refused_suggestion_is_none() {
    let (rig, release) = suggested(true).await;
    refuse(&rig, release);
    assert_eq!(subject(&rig.library, release).matched(), None);
    let wanted = rig.library.artwork_wanted(ArtworkRole::Cover).unwrap();
    assert_eq!(wanted[0].of.matched(), None);
}

#[tokio::test]
async fn whatever_a_suggestion_finds_may_be_of_another_edition() {
    let (rig, covers, release, _) = covered_by(KeyKind::Release).await;
    offered(&rig, release, &[(KeyKind::ReleaseGroup, "b")]);
    assert_eq!(unsure(&rig), "11 1");
    let by_match = "SELECT match_scheme, match_value FROM artwork_lookup";
    let expected = format!("{MUSICBRAINZ}|1");
    assert_eq!(rig.rows(by_match), [expected.clone(), expected]);
    // The same answer once more.
    answer(&rig.library, release, KeyKind::Release, &["a"]);
    assert_eq!(unsure(&rig), "11 1");
    let before = rig.revision();
    start(&rig, &covers);
    assert_eq!(rig.revision(), before);
}

#[tokio::test]
async fn cover_goes_with_a_refused_suggestion() {
    let (rig, _, release, _) = covered_by(KeyKind::Release).await;
    let before = rig.revision();
    let written = refuse(&rig, release);
    let both = InvalidationSet::IDENTIFICATION | InvalidationSet::ARTWORK;
    assert_eq!(written.touched, both);
    assert_eq!(rig.revision(), before + 1);
    assert_eq!(on_the_wall(&rig), None);
    for table in ["artwork_lookup", "artwork_offer", "artwork_display"] {
        assert_eq!(rig.one(&format!("SELECT count(*) FROM {table}")), "0");
    }
}

/// From then on it is as sure as what an attached match finds.
#[tokio::test]
async fn cover_stays_when_its_suggestion_is_accepted() {
    for (kind, is_unsure) in [(KeyKind::Release, "0"), (KeyKind::ReleaseGroup, "1")] {
        for accepts in [accept, choose] {
            let (rig, _, release, art) = covered_by(kind).await;
            let before = rig.revision();
            accepts(&rig.library, 1, release, "1").unwrap();
            assert_eq!(rig.revision(), before + 1);
            assert_eq!(on_the_wall(&rig), Some(art));
            let expected = format!("{is_unsure} {is_unsure}");
            assert_eq!(unsure(&rig), expected, "{kind:?}");
            assert!(!subject(&rig.library, release).is_suggested());
        }
    }
}

/// The names found it too. They still say what they did.
#[tokio::test]
async fn cover_that_names_found_stays_unsure_without_the_suggestion() {
    let (rig, covers, release, art) = covered_by(KeyKind::Release).await;
    offered(&rig, release, &[(KeyKind::Names, "a")]);
    show(
        &rig,
        &covers,
        &offer(release, KeyKind::Names, "a"),
        png(80, RED),
    );
    refuse(&rig, release);
    assert_eq!(on_the_wall(&rig), Some(art));
    assert_eq!(unsure(&rig), "1 1");
}

#[tokio::test]
async fn choice_of_another_release_takes_the_cover_away() {
    let (rig, _, release, _) = covered_by(KeyKind::Release).await;
    choose(&rig.library, 1, release, "2").unwrap();
    assert_eq!(on_the_wall(&rig), None);
}

/// What a new lookup finds takes the place of the suggestion in one write.
#[tokio::test]
async fn cover_follows_the_decision_that_is_stored_next() {
    let evidence = only(&suggested(true).await.0);
    let attached = decided(&evidence, &one()).await;
    let same = decided_by(&asking(), &evidence, &one()).await;
    let other = known(&[pressing("2", "h", 1991, &[&FIRST])]);
    let other = decided_by(&asking(), &evidence, &other).await;
    assert_eq!(other.outcome, DecisionOutcome::Suggested);
    let nothing = decided(&Evidence::default(), &Fake::default()).await;
    for (decision, expected) in [(attached, "0"), (same, "1"), (other, ""), (nothing, "")] {
        let (rig, _, _, _) = covered_by(KeyKind::Release).await;
        let before = rig.revision();
        let outcome = decision.outcome;
        store(&rig, decision);
        assert_eq!(rig.revision(), before + 1);
        assert_eq!(shown(&rig), expected, "{outcome:?}");
    }
}

/// The match is demoted, as the files have other tags. What the archive has of it stays,
/// and what others do goes, as they are not asked by a suggestion.
#[tokio::test]
async fn demoted_match_keeps_what_the_archive_has() {
    let kinds = [
        (KeyKind::Release, true),
        (KeyKind::ReleaseGroup, true),
        (KeyKind::Barcode, false),
        (KeyKind::LinkedRelease, false),
    ];
    for (kind, stays) in kinds {
        for is_on in [false, true] {
            let (rig, release) = matched(&attaching("")).await;
            let rig = in_run(rig, is_on);
            let covers = covers(&rig);
            offered(&rig, release, &[(kind, "a")]);
            show(&rig, &covers, &offer(release, kind, "a"), png(80, RED));
            let read = rig.library.identifiable().unwrap().unwrap();
            let settled = rig
                .library
                .settle_decisions(read.mark, [(release, None)].into(), vec![]);
            assert!(settled.unwrap());
            let expected = if stays && is_on { "1" } else { "" };
            assert_eq!(shown(&rig), expected, "{kind:?} {is_on}");
        }
    }
}

#[tokio::test]
async fn withdrawn_suggestion_takes_its_cover_with_it() {
    let (rig, _, release, _) = covered_by(KeyKind::Release).await;
    let read = rig.library.identifiable().unwrap().unwrap();
    let settled = rig
        .library
        .settle_decisions(read.mark, BTreeMap::new(), vec![release]);
    assert!(settled.unwrap());
    assert_eq!(on_the_wall(&rig), None);
}

#[tokio::test]
async fn cover_goes_at_the_start_of_a_run_without_suggestions() {
    let (rig, covers, release, art) = covered_by(KeyKind::Release).await;
    let rig = in_run(rig, false);
    let before = rig.revision();
    start(&rig, &covers);
    assert_eq!(on_the_wall(&rig), None);
    assert_eq!(rig.revision(), before + 1);
    start(&rig, &covers);
    assert_eq!(rig.revision(), before + 1);
    // What was said is there for when it is on again.
    let rig = in_run(rig, true);
    start(&rig, &covers);
    assert_eq!(rig.revision(), before + 1);
    let front = offer(release, KeyKind::Release, "a");
    assert_eq!(show(&rig, &covers, &front, png(80, RED)), art);
    assert_eq!(unsure(&rig), "1 1");
}

/// It was attached while suggestions did not count, and was demoted then.
#[tokio::test]
async fn offer_of_a_former_match_is_unsure_in_a_run_with_suggestions() {
    let (rig, release) = matched(&attaching("")).await;
    let covers = covers(&rig);
    offered(&rig, release, &[(KeyKind::Release, "a")]);
    let read = rig.library.identifiable().unwrap().unwrap();
    let demoted = rig
        .library
        .settle_decisions(read.mark, [(release, None)].into(), vec![]);
    assert!(demoted.unwrap());
    assert_eq!(unsure(&rig), "0 ");
    let rig = in_run(rig, true);
    start(&rig, &covers);
    assert_eq!(unsure(&rig), "1 ");
}

#[tokio::test]
async fn cover_that_the_listener_picked_outlives_the_setting() {
    let (rig, covers, release, art) = covered_by(KeyKind::Release).await;
    let of = ArtworkOf::Cover(release);
    let subject = ritornel_contract::ArtworkSubject::from(of.target().unwrap());
    let seen = rig.library.artwork_choices(subject).unwrap().unwrap().seen;
    let picked = NewChoice::Picture(PickedPicture {
        source: "coverartarchive".to_owned(),
        asset: "a".to_owned(),
        address: Some("https://pictures.invalid/a".to_owned()),
        credit: None,
        link: None,
        hash: None,
        width: None,
        height: None,
        found_by: None,
        edition_unsure: true,
    });
    let request = WriteRequest {
        method: "test.choose",
        command: None,
        client: None,
    };
    let chosen = rig
        .library
        .choose_artwork(request, (of, seen), picked, None, |_, _| String::new());
    chosen.unwrap();
    let rig = in_run(rig, false);
    start(&rig, &covers);
    assert_eq!(on_the_wall(&rig), Some(art));
    refuse(&rig, release);
    assert_eq!(on_the_wall(&rig), Some(art));
}
