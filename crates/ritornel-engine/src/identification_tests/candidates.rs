//! What a listener picks from: the comparison with what is held, the albums that
//! a search finds, and the editions of one.

use ritornel_catalog::match_comparison::{Held, HeldRelease};
use ritornel_contract::{Comparison, MatchComparisons};
use ritornel_domain::identify::File;

use super::by_hand::{choose, matched, refuse};
use super::search::finds;
use super::*;
use crate::credit_sources::{Document, documents, store as keep};
use crate::identification::named;
use crate::match_candidates::{About, editions, held, search};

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
    assert!(found.iter().all(|of| of.rows.len() == 3));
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

/// What says how a release stands, as `identification.list` has it.
fn context(of: &MatchComparisons) -> (Option<&str>, Option<&str>) {
    (of.step.as_deref(), of.reason.as_deref())
}

#[tokio::test]
async fn comparison_says_how_the_release_stands() {
    let policy = Policy::shipped().unwrap();
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let other = pressing("2", "h", 1987, &[&FIRST]);
    let near = |releases: &[DiscRelease], cut_off: Vec<String>| Fake {
        close: BTreeMap::from([(disc_id(&FIRST), releases.to_vec())]),
        cut_off,
        ..Fake::default()
    };
    let is_cut_off = vec![disc_id(&FIRST)];
    let both = [one.clone(), other];
    for (fake, outcome, expected) in [
        (
            super::one(),
            DecisionOutcome::Attached,
            (Some("disc_id"), None),
        ),
        // Nothing differs, and it is only suggested.
        (
            near(std::slice::from_ref(&one), is_cut_off),
            DecisionOutcome::Suggested,
            (Some("toc"), Some("incomplete_answer")),
        ),
        (known(&both), DecisionOutcome::Tie, (Some("disc_id"), None)),
    ] {
        let rig = ripped();
        let decision = decided_by(&policy, &only(&rig), &fake).await;
        assert_eq!(decision.outcome, outcome);
        store(&rig, decision);
        let found = compared(&rig, &policy);
        assert_eq!(context(&found), expected);
        assert_eq!(found.local_artist.as_deref(), Some("Moss Arcade"));
        assert_eq!(found.local_has_disc_layout, Some(true));
        assert_eq!(found.next_offset, None);
        let rows = found.comparisons.iter().flat_map(|of| &of.rows);
        assert!(
            rows.into_iter()
                .all(|row| !row.title_differs && !row.length_differs)
        );
    }
}

/// Files without a log, that name a release by another artist.
#[tokio::test]
async fn comparison_says_who_the_files_are_by() {
    let mut rig = Rig::new();
    named_by(&mut rig, &[TAG; 3], "Tin Weather");
    let policy = Policy::shipped().unwrap();
    let mut fake = tagged(&FIRST).1;
    fake.discs.clear();
    fake.releases[0].artists[0].name = "Fern Depot".to_owned();
    fake.releases[0].album_artists[0].name = "Fern Depot".to_owned();
    store(&rig, decided_by(&policy, &only(&rig), &fake).await);
    keep_credits(&rig, &fake);
    let found = compared(&rig, &policy);
    assert_eq!(context(&found), (Some("file_identifier"), Some("artist")));
    assert_eq!(found.local_artist.as_deref(), Some("Moss Arcade"));
    assert_eq!(found.comparisons[0].candidate.artist, "Fern Depot");
    assert_eq!(found.comparisons[0].misfit.as_deref(), Some("artist"));
    assert_eq!(found.local_has_disc_layout, Some(false));
}

/// The listener's choice was found by no step.
#[tokio::test]
async fn choice_has_no_step() {
    let (rig, release) = matched(&attaching("")).await;
    let edition = |rig: &Rig| {
        let about = rig.library.evidence_about(release).unwrap();
        about.matched.map(|of| of.value)
    };
    assert_eq!(edition(&rig).as_deref(), Some("1"));
    choose(&rig.library, 1, release, TAG).unwrap();
    assert_eq!(edition(&rig).as_deref(), Some(TAG));
    let found = compared(&rig, &Policy::shipped().unwrap());
    assert_eq!(context(&found), (None, None));
    // What was found before is gone with the choice.
    refuse(&rig.library, 2, release, TAG).unwrap();
    assert_eq!(edition(&rig), None);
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

/// These files, whose match is the release of this ID.
fn about(evidence: &Evidence, matched: Option<&str>) -> About {
    About {
        evidence: evidence.clone(),
        matched: matched.map(release_named),
        library_revision: 7,
    }
}

/// The editions of the album `g`, beside these files.
async fn editions_of(evidence: &Evidence, releases: &[DiscRelease]) -> MatchComparisons {
    page_of(&about(evidence, None), releases, 0).await
}

/// The same after the first `offset` of them.
async fn page_of(of: &About, releases: &[DiscRelease], offset: u32) -> MatchComparisons {
    let fake = listener(finds(releases));
    let policy = Policy::shipped().unwrap();
    let found = editions(of, &policy, &fake, (&album_g(), offset)).await;
    let after = match offset {
        0 => String::new(),
        _ => format!(" after {offset}"),
    };
    assert_eq!(asked(&fake), [format!("editions of g{after}")]);
    let found = found.unwrap().unwrap();
    assert_eq!(found.library_revision, 7);
    // How the release stands is for `identification.compare` to say.
    assert_eq!((&found.step, &found.reason), (&None, &None));
    assert_eq!(
        (&found.local_artist, found.local_has_disc_layout),
        (&None, None)
    );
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

/// The match is the one that a client knows the group by, wherever its rank is.
#[tokio::test]
async fn pressing_that_is_the_match_stands_for_its_twins() {
    let evidence = only(&ripped());
    let twins = [("1", 1987), ("2", 1999), ("3", 2007)];
    let twins = twins.map(|(id, year)| pressing(id, "g", year, &[&FIRST]));
    let other = pressing("4", "g", 1987, &[&FIRST, &SECOND]);
    let all = [&twins[..], &[other]].concat();
    for (matched, expected) in [
        (None, "1"),
        (Some("1"), "1"),
        (Some("2"), "2"),
        (Some("3"), "3"),
        // It is another group's, or none of these.
        (Some("4"), "1"),
        (Some("9"), "1"),
    ] {
        let found = page_of(&about(&evidence, matched), &all, 0).await;
        let told = found
            .comparisons
            .iter()
            .map(|of| (edition(of), of.pressings));
        assert_eq!(told.collect::<Vec<_>>(), [(expected, 3), ("4", 1)]);
        let first = &found.comparisons[0];
        let year = twins.iter().find(|of| of.edition.value == expected);
        assert_eq!(first.candidate.year, year.unwrap().pressing.year);
        assert_eq!((first.rows.len(), &first.misfit), (3, &None));
    }
}

/// The editions that are given of these, where the match is "2", with what does not
/// fit and how many pressings each stands for.
async fn beside_a_match(
    evidence: &Evidence,
    all: &[DiscRelease],
) -> Vec<(String, Option<String>, u32)> {
    let found = page_of(&about(evidence, Some("2")), all, 0).await;
    let told = found.comparisons.into_iter();
    told.map(|of| (edition(&of).to_owned(), of.misfit, of.pressings))
        .collect()
}

/// Lengths of one second in whole seconds may be on both sides of what fits.
#[tokio::test]
async fn match_that_does_not_fit_has_no_rank_of_a_twin() {
    let mut evidence = only(&ripped());
    evidence.album.files[0].length_ms = Some(130_000);
    let of = |id: &str, year, length| {
        let mut release = pressing(id, "g", year, &[&FIRST]);
        release.media[0].tracks[0].length = Some(Duration::from_millis(length));
        release
    };
    let all = [
        of("1", 1980, 132_900),
        of("2", 1981, 133_100),
        of("3", 1999, 130_000),
    ];
    let expected = [
        ("3".to_owned(), None, 1),
        ("2".to_owned(), Some("lengths".to_owned()), 2),
    ];
    assert_eq!(beside_a_match(&evidence, &all).await, expected);
}

/// Nor is a disambiguation part of a track list.
#[tokio::test]
async fn match_of_another_version_has_no_rank_of_a_twin() {
    let evidence = only(&ripped());
    let mut all = [("1", 1980), ("2", 1981), ("3", 1999)]
        .map(|(id, year)| pressing(id, "g", year, &[&FIRST]));
    all[1].disambiguation = Some("Live".to_owned());
    all[2].media[0].tracks[0].length = Some(Duration::from_secs(2));
    let expected = [
        ("3".to_owned(), None, 1),
        ("2".to_owned(), Some("version".to_owned()), 2),
    ];
    assert_eq!(beside_a_match(&evidence, &all).await, expected);
}

/// Every edition is on some page, each with the best of its own first.
#[tokio::test]
async fn editions_are_given_in_pages() {
    let evidence = only(&ripped());
    let mut all: Vec<_> = (10..44)
        .map(|id| {
            let mut release = pressing(&id.to_string(), "g", 1987, &[&FIRST]);
            release.media[0].tracks[0].title = format!("Reel {id}");
            release
        })
        .collect();
    all[24] = pressing("99", "g", 1999, &[&FIRST]);
    let of = about(&evidence, None);
    let first = page_of(&of, &all, 0).await;
    assert_eq!((first.comparisons.len(), first.more), (25, 9));
    assert_eq!(first.next_offset, Some(25));
    assert_eq!(edition(&first.comparisons[0]), "99");
    let last = page_of(&of, &all, 25).await;
    assert_eq!((last.comparisons.len(), last.more), (9, 0));
    assert_eq!(last.next_offset, None);
    let pages = first.comparisons.iter().chain(&last.comparisons);
    let given: std::collections::BTreeSet<_> = pages.map(edition).collect();
    assert_eq!(given.len(), 34);
    // The album has no more by now.
    let none = page_of(&of, &all, 34).await;
    assert_eq!((none.comparisons.len(), none.more), (0, 0));
    assert_eq!(none.next_offset, None);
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
/// it holds, and every edition.
#[tokio::test]
async fn answer_has_the_rows_that_it_has_room_for() {
    let evidence = only(&ripped());
    let found = editions_of(&evidence, &[1, 2, 3].map(|id| wordy(id, 600))).await;
    assert!(bytes(&found) > 256 * 1024);
    let rows = found.comparisons.iter().map(|of| of.rows.len());
    assert_eq!(rows.collect::<Vec<_>>(), [600, 0, 0]);
    assert_eq!(found.more, 0);
}

/// Many files have as many rows beside each edition, though it has few tracks.
#[tokio::test]
async fn page_too_large_for_its_rows_has_every_edition() {
    let mut evidence = only(&ripped());
    let file = evidence.album.files[0].clone();
    let files = (1..=160).map(|number| File {
        title: format!("Reel {number} from the Quarry Road weather station"),
        number: Some(number),
        ..file.clone()
    });
    evidence.album.files = files.collect();
    let all: Vec<_> = (10..36)
        .map(|id| {
            let mut release = pressing(&id.to_string(), "g", 1987, &[&FIRST]);
            let track = release.media[0].tracks[0].clone();
            let tracks = (1..=10).map(|number| Track {
                title: format!("Edition {id} reel {number}"),
                ..track.clone()
            });
            release.media[0].tracks = tracks.collect();
            release
        })
        .collect();
    let of = about(&evidence, None);
    for (count, more, next) in [(26, 1, Some(25)), (25, 0, None)] {
        let page = page_of(&of, &all[..count], 0).await;
        assert!(bytes(&page) > 256 * 1024);
        assert_eq!((page.more, page.next_offset), (more, next));
        let given = page.comparisons.iter().map(edition);
        let ids = all[..25].iter().map(|of| of.edition.value.as_str());
        assert_eq!(given.collect::<Vec<_>>(), ids.collect::<Vec<_>>());
        let with_rows = page.comparisons.iter().take_while(|of| !of.rows.is_empty());
        let with_rows = with_rows.count();
        assert!((1..25).contains(&with_rows), "{with_rows}");
        let (whole, bare) = page.comparisons.split_at(with_rows);
        assert!(whole.iter().all(|of| of.rows.len() >= 160));
        assert!(bare.iter().all(|of| of.rows.is_empty()));
        assert!(bare.iter().all(|of| of.candidate.track_count == 10));
    }
    let last = page_of(&of, &all, 25).await;
    let [one] = &last.comparisons[..] else {
        panic!("{} listed", last.comparisons.len());
    };
    assert_eq!((edition(one), last.more, last.next_offset), ("35", 0, None));
    assert!(!one.rows.is_empty());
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
            Some(misfit) => rejected(found, "search", misfit),
        }
    }
}

#[tokio::test]
async fn unknown_album_has_no_editions() {
    let fake = listener(Fake::default());
    let policy = Policy::shipped().unwrap();
    let evidence = only(&ripped());
    let of = about(&evidence, None);
    let found = editions(&of, &policy, &fake, (&album_g(), 0)).await;
    assert_eq!(found, Ok(None));
}

#[tokio::test]
async fn nearest_rejection_survives_a_read_and_is_never_offered() {
    let rig = ripped();
    let policy = Policy::shipped().unwrap();
    let mut of = pressing("near", "g", 2000, &[&FIRST]);
    of.media[0].tracks[0].length = Some(Duration::from_secs(52));
    let mut farther = pressing("far", "f", 1987, &[&FIRST]);
    farther.media[0].tracks[0].length = Some(Duration::from_secs(72));
    let decision = decided_by(&policy, &only(&rig), &finds(&[farther, of])).await;
    assert_eq!(decision.outcome, DecisionOutcome::Nothing);
    store(&rig, decision.clone());
    let stored = rig.library.identifiable().unwrap().unwrap().decisions;
    assert_eq!(stored[&only_id(&rig)], decision);
    let result = compared(&rig, &policy);
    assert_eq!(result.near_delta.as_deref(), Some("Track 1 · -51 s"));
    assert_eq!(edition(&result.comparisons[0]), "near");
    assert_eq!(result.comparisons[0].rows.len(), 3);
    let row = rig
        .library
        .identifications(&Default::default(), true)
        .unwrap()
        .identifications
        .remove(0);
    assert!(row.matched.is_none() && row.tied.is_empty());
    assert_eq!(row.near.unwrap().delta, "Track 1 · -51 s");
    crate::invent::testing::tamper(
        &rig.library,
        "UPDATE release_identification SET near_json='{}'",
    );
    assert!(
        rig.library
            .identifiable()
            .unwrap()
            .unwrap()
            .decisions
            .is_empty()
    );
}

#[tokio::test]
async fn attachment_clears_saved_rejection() {
    let rig = ripped();
    let policy = Policy::shipped().unwrap();
    let mut of = pressing("near", "g", 2000, &[&FIRST]);
    of.media[0].tracks[0].length = Some(Duration::from_secs(52));
    let evidence = only(&rig);
    let missed = decided_by(&policy, &evidence, &finds(&[of])).await;
    store(&rig, missed);
    let cleared = "SELECT near_json IS NULL FROM release_identification";
    assert_eq!(rig.one(cleared), "0");
    let attached = decided_by(&policy, &evidence, &one()).await;
    assert_eq!(attached.outcome, DecisionOutcome::Attached);
    store(&rig, attached.clone());
    assert_eq!(rig.one(cleared), "1");
    let stored = rig.library.identifiable().unwrap().unwrap().decisions;
    assert_eq!(stored[&only_id(&rig)], attached);
    assert!(compared(&rig, &policy).near_delta.is_none());
}
