//! What a listener picks from: the comparison with what is held, the albums that
//! a search finds, and the editions of one.

use ritornel_catalog::match_comparison::{Held, HeldRelease};
use ritornel_contract::{Comparison, MatchComparisons};

use super::by_hand::{choose, matched, refuse};
use super::search::finds;
use super::*;
use crate::credit_sources::{Document, documents, store as keep};
use crate::identification::named;
use crate::match_candidates::{editions, held, search};

/// The release that the one of [`TAG`] was joined to.
const CURRENT: &str = "00000000-0000-4000-8000-0000000000c8";

/// What `identification.compare` gives about the only release.
fn compared(rig: &Rig, policy: &Policy) -> MatchComparisons {
    let release = rig.library.identifiable().unwrap().unwrap();
    let mut ids = release
        .releases
        .iter()
        .map(|(id, _)| *id)
        .chain(release.gone);
    let id = ids.next().unwrap_or_else(|| only_id(rig));
    let page = |id: &Identifier| Some(format!("https://tin.example/{}", id.value));
    held(rig.library.held_matches(id).unwrap(), policy, page)
}

fn only_id(rig: &Rig) -> Id {
    let read = rig.library.read(|connection| {
        let sql = "SELECT public_uuid FROM release";
        Ok(connection.query_row(sql, [], |row| Ok(Id::from_bytes(row.get(0)?)))?)
    });
    read.unwrap()
}

fn edition(of: &Comparison) -> &str {
    &of.candidate.edition.as_ref().unwrap().value
}

/// Keeps what the service says of these releases, as when it was asked who made
/// them.
fn keep_credits(rig: &Rig, fake: &Fake) {
    for release in &fake.releases {
        let id = crate::album_credits::identifier(&release.edition);
        let said = documents("musicbrainz", &FAKE_CREDITS, &id, Some(release));
        keep(&rig.library, said).unwrap();
    }
}

#[tokio::test]
async fn match_is_compared_without_a_service() {
    let rig = set();
    let policy = Policy::shipped().unwrap();
    let mut both = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    both.media[1].tracks[2].length = Some(Duration::from_millis(4_000));
    let mut fake = known(std::slice::from_ref(&both));
    both.media[0].is_disc = false;
    both.media[1].is_disc = true;
    fake.discs.insert(disc_id(&SECOND), vec![both]);
    let decision = decided_by(&policy, &only(&rig), &fake).await;
    assert_eq!(decision.outcome, DecisionOutcome::Attached);
    store(&rig, decision);
    let found = compared(&rig, &policy);
    assert_eq!(found.more, 0);
    let [one] = &found.comparisons[..] else {
        panic!("{found:?}");
    };
    assert_eq!((edition(one), one.pressings, &one.misfit), ("1", 1, &None));
    let places = one.rows.iter().map(|row| {
        let (ours, theirs) = (row.local.as_ref().unwrap(), row.candidate.as_ref().unwrap());
        ((ours.disc, ours.number), (theirs.disc, theirs.number))
    });
    let expected = [(1, 1), (1, 2), (1, 3), (2, 1), (2, 2), (2, 3)].map(|of| (of, of));
    assert_eq!(places.collect::<Vec<_>>(), expected);
    // The file is of 2,000 ms, which is no more off than an ID excuses.
    let last = one.rows.last().unwrap();
    assert_eq!(
        (last.length_delta_ms, last.length_differs),
        (Some(-2_000), false)
    );
}

/// A choice, and those of a tie, have their tracks only where they were kept.
#[tokio::test]
async fn choice_without_a_track_list_is_still_given() {
    let (rig, release) = matched(&attaching("")).await;
    choose(&rig.library, 1, release, TAG).unwrap();
    let policy = Policy::shipped().unwrap();
    let bare = compared(&rig, &policy);
    let [one] = &bare.comparisons[..] else {
        panic!("{bare:?}");
    };
    assert_eq!((edition(one), one.rows.len(), &one.misfit), (TAG, 0, &None));
    keep_credits(&rig, &tagged(&FIRST).1);
    let whole = compared(&rig, &policy);
    assert_eq!(whole.comparisons[0].rows.len(), 3);
    assert_eq!(whole.comparisons[0].misfit, None);
}

#[tokio::test]
async fn each_of_a_tie_is_compared() {
    let rig = ripped();
    let policy = Policy::shipped().unwrap();
    let two = [("1", "g"), ("2", "h")].map(|(id, of)| pressing(id, of, 1987, &[&FIRST]));
    store(&rig, decided_by(&policy, &only(&rig), &known(&two)).await);
    let found = compared(&rig, &policy).comparisons;
    let editions: Vec<_> = found.iter().map(edition).collect();
    assert_eq!(editions, ["1", "2"]);
    assert!(found.iter().all(|of| of.rows.is_empty()));
}

/// What the files name and what does not fit is the nearest there is, unless the
/// listener refused it.
#[tokio::test]
async fn rejected_release_says_what_does_not_fit() {
    let mut rig = Rig::new();
    named_by(&mut rig, &[TAG; 3], "Tin Weather");
    let policy = Policy::shipped().unwrap();
    // Nothing is held of it yet.
    assert_eq!(compared(&rig, &policy).comparisons, []);
    let mut fake = tagged(&FIRST).1;
    fake.discs.clear();
    fake.releases[0].tracks[1].title = "Harbour Lights".to_owned();
    fake.releases[0].tracks.extend(tracks(&SECOND[..1]));
    let decision = decided_by(&policy, &only(&rig), &fake).await;
    assert_eq!(decision.outcome, DecisionOutcome::Nothing);
    store(&rig, decision);
    keep_credits(&rig, &fake);
    let found = compared(&rig, &policy);
    let [one] = &found.comparisons[..] else {
        panic!("{found:?}");
    };
    assert_eq!(
        (edition(one), one.misfit.as_deref()),
        (TAG, Some("track_count"))
    );
    let link = one.candidate.link.as_deref();
    assert_eq!(link, Some(&*format!("https://tin.example/{TAG}")));
    let differs: Vec<_> = one.rows.iter().map(|row| row.title_differs).collect();
    assert_eq!(differs, [false, true, false, false]);
    assert_eq!(one.rows[3].local, None);

    let (rig, release) = matched(&attaching("")).await;
    refuse(&rig.library, 1, release, "1").unwrap();
    assert_eq!(compared(&rig, &policy).comparisons, []);
}

/// What is held of an album whose files name the release [`TAG`], which the service
/// answers with the release `edition` of the album `g`.
fn held_by_tag(edition: &str) -> Held {
    let mut rig = Rig::new();
    named_by(&mut rig, &[TAG; 3], "Tin Weather");
    keep(&rig.library, said_of(TAG, edition)).unwrap();
    rig.library.held_matches(only_id(&rig)).unwrap()
}

/// What the service says when it is asked about `named`.
fn said_of(named: &str, edition: &str) -> Vec<Document> {
    let mut release = tagged(&SECOND).1.releases.remove(0);
    release.edition.value = edition.to_owned();
    documents(
        "musicbrainz",
        &FAKE_CREDITS,
        &release_named(named),
        Some(&release),
    )
}

fn release_named(value: &str) -> Identifier {
    Identifier {
        scheme: MUSICBRAINZ.to_owned(),
        value: value.to_owned(),
    }
}

/// The editions that are given of these, and the page of each.
fn given(held: Held) -> Vec<(String, Option<String>)> {
    let page = |id: &Identifier| Some(id.value.clone());
    let found = crate::match_candidates::held(held, &Policy::shipped().unwrap(), page);
    let found = found.comparisons.into_iter().map(|of| of.candidate);
    found
        .map(|of| (of.edition.unwrap().value, of.link))
        .collect()
}

/// Another pressing of the album was, and the files' own ID was not.
#[test]
fn refused_album_is_not_compared_by_the_id_of_its_sibling() {
    assert_eq!(given(held_by_tag(TAG)).len(), 1);
    let mut held = held_by_tag(TAG);
    held.evidence.refused = [album_g(), release_named("1")].into();
    assert_eq!(given(held), []);
}

/// The service has joined the release that the files name to another.
#[test]
fn refused_release_is_not_compared_by_an_id_that_was_joined_to_it() {
    let mut held = held_by_tag(CURRENT);
    held.evidence.refused = [release_named(CURRENT)].into();
    assert_eq!(given(held), []);
}

#[test]
fn release_that_the_files_name_twice_is_given_once() {
    let mut held = held_by_tag(CURRENT);
    let by_its_own = said_of(CURRENT, CURRENT).into_iter();
    held.found.extend(by_its_own.map(HeldRelease::Rejected));
    assert_eq!(held.found.len(), 2);
    let once = (CURRENT.to_owned(), Some(CURRENT.to_owned()));
    assert_eq!(given(held), [once]);
}

/// It cannot be looked up by itself, and a listener can still see what it is like.
#[tokio::test]
async fn release_that_misses_a_file_is_compared_with_what_is_there() {
    let rig = ripped();
    let policy = Policy::shipped().unwrap();
    let one = pressing("1", "g", 1987, &[&FIRST]);
    store(&rig, decided_by(&policy, &only(&rig), &known(&[one])).await);
    let mut rig = rig;
    std::fs::remove_file(rig.root().join(FOLDER).join("02 Low Sun.aiff")).unwrap();
    rig.scan();
    let found = held(
        rig.library.held_matches(only_id(&rig)).unwrap(),
        &policy,
        |_| None,
    );
    let one = &found.comparisons[0];
    assert_eq!(one.misfit.as_deref(), Some("track_count"));
    let there: Vec<_> = one.rows.iter().map(|row| row.local.is_some()).collect();
    assert_eq!(there, [true, false, true]);
}

#[test]
fn unknown_release_is_not_found() {
    let rig = ripped();
    let id = Id::from_bytes([9; 16]);
    let held = rig.library.held_matches(id).unwrap_err();
    let about = rig.library.evidence_about(id).unwrap_err();
    for error in [held, about] {
        assert!(matches!(error, crate::Error::NotFound(_)), "{error}");
    }
}

fn listener(fake: Fake) -> Fake {
    Fake {
        interactive: true,
        ..fake
    }
}

#[tokio::test]
async fn search_goes_by_the_files_unless_told_otherwise() {
    let evidence = only(&ripped());
    let policy = Policy::shipped().unwrap();
    let mut others = ["h", "i"].map(|album| pressing(album, album, 1987, &[&FIRST]));
    others[0].title = "Copper Hours".to_owned();
    others[1].artists[0].name = "Fern Depot".to_owned();
    let own = pressing("1", "g", 1991, &[&FIRST]);
    let all = [others[0].clone(), others[1].clone(), own];
    let ask = async |artist: Option<&str>, title: Option<&str>| {
        let fake = listener(finds(&all));
        let names = (artist.map(str::to_owned), title.map(str::to_owned));
        let found = search(&evidence, &policy, &fake, names).await.unwrap();
        let first = found.map(|of| of.albums[0].album.value.clone());
        (asked(&fake), first)
    };
    let found = |asked: &str, first: &str| (vec![asked.to_owned()], Some(first.to_owned()));
    assert_eq!(
        ask(None, None).await,
        found("search Tin Weather by Moss Arcade", "g")
    );
    // The order follows what the listener looks for, and not the tags.
    let by_title = ask(None, Some("Copper Hours")).await;
    assert_eq!(by_title, found("search Copper Hours by Moss Arcade", "h"));
    let by_artist = ask(Some("Fern Depot"), None).await;
    assert_eq!(by_artist, found("search Tin Weather by Fern Depot", "i"));
    let title_alone = ask(Some(""), None).await;
    assert_eq!(title_alone.0, ["search Tin Weather by "]);
    assert_eq!(ask(Some(" "), Some("")).await, (vec![], None));
}

#[tokio::test]
async fn search_tells_albums_of_one_name_apart() {
    let evidence = only(&ripped());
    let mut all = vec![
        pressing("1", "g", 1991, &[&FIRST, &SECOND]),
        pressing("2", "g", 1987, &[&FIRST]),
        pressing("3", "h", 1987, &[&SECOND, &FIRST]),
    ];
    all[1].title = "Tin Weather (Deluxe)".to_owned();
    all[1].album_title = Some("Tin Weather".to_owned());
    let mut fake = listener(finds(&all));
    fake.found[0].kinds = vec!["Album".to_owned(), "Live".to_owned()];
    let policy = Policy::shipped().unwrap();
    let found = search(&evidence, &policy, &fake, (None, None)).await;
    let albums = found.unwrap().unwrap().albums;
    let told = albums
        .iter()
        .map(|of| (&*of.album.value, of.year, &of.track_counts[..], of.editions));
    let expected = [
        ("g", Some(1987), &[3, 6][..], 2),
        ("h", Some(1987), &[6], 1),
    ];
    assert_eq!(told.collect::<Vec<_>>(), expected);
    assert_eq!(
        (&*albums[0].title, &*albums[0].artist),
        ("Tin Weather", "Moss Arcade")
    );
    assert_eq!(albums[0].kinds, ["Album", "Live"]);
}

fn album_g() -> Identifier {
    Identifier {
        scheme: "musicbrainz:release-group".to_owned(),
        value: "g".to_owned(),
    }
}

/// The editions of the album `g`, beside these files.
async fn editions_of(evidence: &Evidence, releases: &[DiscRelease]) -> MatchComparisons {
    let fake = listener(finds(releases));
    let policy = Policy::shipped().unwrap();
    let found = editions((evidence, 7), &policy, &fake, &album_g()).await;
    assert_eq!(asked(&fake), ["editions of g"]);
    let found = found.unwrap().unwrap();
    assert_eq!(found.library_revision, 7);
    found
}

#[tokio::test]
async fn editions_that_fit_go_first() {
    let mut vinyl = pressing("1", "g", 1980, &[&FIRST]);
    vinyl.media[0]
        .tracks
        .iter_mut()
        .for_each(|of| of.length = None);
    let longer = pressing("2", "g", 1981, &[&FIRST, &SECOND]);
    let later = pressing("4", "g", 1991, &[&FIRST]);
    let mut drifted = pressing("3", "g", 1982, &[&FIRST]);
    drifted.media[0].tracks[1].length = Some(Duration::from_secs(9));
    // The same tracks on two discs, which the files are not on.
    let mut split = pressing("5", "g", 1979, &[&FIRST[..2], &FIRST[2..]]);
    split.media[1].is_disc = false;
    let mut evidence = only(&ripped());
    for file in &mut evidence.album.files {
        file.disc = Some(1);
    }
    let found = editions_of(&evidence, &[vinyl, longer, drifted, later, split]).await;
    let told = found.comparisons.iter();
    let told: Vec<_> = told.map(|of| (edition(of), of.misfit.as_deref())).collect();
    let expected = [
        ("4", None),
        ("5", Some("discs")),
        ("3", Some("lengths")),
        ("2", Some("track_count")),
        ("1", Some("unknown_length")),
    ];
    assert_eq!(told, expected);
    let unknown = &found.comparisons[4].rows;
    assert!(
        unknown
            .iter()
            .all(|row| row.length_delta_ms.is_none() && !row.length_differs)
    );
}

#[tokio::test]
async fn pressings_with_one_track_list_are_one() {
    let evidence = only(&ripped());
    let twins = ["3", "1", "2"].map(|id| pressing(id, "g", 1987, &[&FIRST]));
    let other = pressing("4", "g", 1987, &[&FIRST, &SECOND]);
    let found = editions_of(&evidence, &[&twins[..], &[other]].concat()).await;
    let told = found
        .comparisons
        .iter()
        .map(|of| (edition(of), of.pressings));
    assert_eq!(told.collect::<Vec<_>>(), [("1", 3), ("4", 1)]);
    assert_eq!(found.more, 0);
}

/// Of many, the best are listed, and the others are counted.
#[tokio::test]
async fn editions_left_out_are_counted() {
    let evidence = only(&ripped());
    let mut all: Vec<_> = (10..30)
        .map(|id| {
            let mut release = pressing(&id.to_string(), "g", 1987, &[&FIRST]);
            release.media[0].tracks[0].title = format!("Reel {id}");
            release
        })
        .collect();
    all.push(pressing("99", "g", 1999, &[&FIRST]));
    let found = editions_of(&evidence, &all).await;
    assert_eq!((found.comparisons.len(), found.more), (15, 6));
    assert_eq!(edition(&found.comparisons[0]), "99");
}

/// An edition of so many tracks with titles of the greatest size that is shown.
fn wordy(id: u32, tracks: usize) -> DiscRelease {
    let mut release = pressing(&id.to_string(), "g", 1987, &[&FIRST]);
    let mut track = release.media[0].tracks[0].clone();
    track.title = format!("{id} {}", "雨".repeat(400));
    release.media[0].tracks = vec![track; tracks];
    release
}

/// How many bytes an answer has, which is what one may have or less.
fn bytes(of: &MatchComparisons) -> usize {
    let bytes = serde_json::to_vec(of).unwrap().len();
    assert!(bytes <= 512 * 1024, "{bytes}");
    bytes
}

/// However long the track lists are together, an answer has no more of them than
/// it holds.
#[tokio::test]
async fn answer_ends_before_it_is_too_large() {
    let evidence = only(&ripped());
    let found = editions_of(&evidence, &[1, 2, 3].map(|id| wordy(id, 600))).await;
    assert!(bytes(&found) > 256 * 1024);
    assert_eq!((found.comparisons.len(), found.more), (1, 2));
    assert_eq!(found.comparisons[0].rows.len(), 600);
}

#[tokio::test]
async fn edition_too_large_for_an_answer_has_no_rows() {
    let evidence = only(&ripped());
    let huge = wordy(1, 1_600);
    let found = editions_of(&evidence, std::slice::from_ref(&huge)).await;
    bytes(&found);
    let [one] = &found.comparisons[..] else {
        panic!("{} listed", found.comparisons.len());
    };
    assert_eq!((edition(one), one.rows.len(), found.more), ("1", 0, 0));
    assert_eq!(one.misfit.as_deref(), Some("track_count"));
    assert_eq!(one.candidate.track_count, 1_600);
    // It keeps no other out.
    let found = editions_of(&evidence, &[huge, wordy(2, 600)]).await;
    bytes(&found);
    let rows = found.comparisons.iter().map(|of| of.rows.len());
    assert_eq!(rows.collect::<Vec<_>>(), [0, 600]);
}

/// Files that say that all are on one disc, and the same tracks on two.
#[tokio::test]
async fn split_over_other_discs_is_told_alike_everywhere() {
    let policy = Policy::shipped().unwrap();
    let mut evidence = only(&ripped());
    evidence.discs.clear();
    for file in &mut evidence.album.files {
        file.disc = Some(1);
    }
    let whole = pressing("1", "g", 1987, &[&FIRST]);
    let split = pressing("1", "g", 1987, &[&FIRST[..2], &FIRST[2..]]);
    for (release, misfit) in [(whole, None), (split, Some(Misfit::Discs))] {
        let name = misfit.map(Misfit::name);
        let listed = editions_of(&evidence, std::slice::from_ref(&release)).await;
        assert_eq!(listed.comparisons[0].misfit.as_deref(), name);

        // A listener can choose it all the same, and is told.
        let mut chosen = tagged(&FIRST).1.releases.remove(0);
        chosen.disc_tracks = release.media.iter().map(|of| of.tracks.len()).collect();
        let id = crate::album_credits::identifier(&chosen.edition);
        let fake = listener(Fake {
            releases: vec![chosen],
            ..Fake::default()
        });
        let (_, found) = named(&id, &evidence, &policy, &fake).await.unwrap();
        assert_eq!(found.unwrap().1, misfit);

        let found = by(&policy, &evidence, &finds(&[release])).await.unwrap();
        match misfit {
            None => assert!(matches!(found.decision, Decision::Ask(_)), "{found:?}"),
            Some(misfit) => assert_eq!(found, nothing(Some("search"), misfit)),
        }
    }
}

#[tokio::test]
async fn unknown_album_has_no_editions() {
    let fake = listener(Fake::default());
    let policy = Policy::shipped().unwrap();
    let evidence = only(&ripped());
    let found = editions((&evidence, 1), &policy, &fake, &album_g()).await;
    assert_eq!(found, Ok(None));
}
