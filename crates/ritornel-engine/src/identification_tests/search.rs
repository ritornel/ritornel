//! The search for an album by its names: what is asked, what is made of it, and
//! how it goes with what the steps before it found.

use super::*;

const SEARCH: &str = "search Tin Weather by Moss Arcade";

/// An edition as a search finds it, by the release that it is.
fn hit(of: &DiscRelease) -> FoundRelease {
    FoundRelease {
        edition: of.edition.clone(),
        album: of.album.clone(),
        title: of.title.clone(),
        album_title: of.album_title.clone(),
        artists: of.artists.clone(),
        year: of.pressing.year,
        kinds: Vec::new(),
        track_count: Some(of.media.iter().map(|of| of.tracks.len()).sum()),
    }
}

/// A source that finds these by their names, and knows none by a disc.
pub(super) fn finds(releases: &[DiscRelease]) -> Fake {
    let mut albums: BTreeMap<String, Vec<DiscRelease>> = BTreeMap::new();
    for release in releases {
        let mut release = release.clone();
        release.media.iter_mut().for_each(|of| of.is_disc = false);
        albums
            .entry(release.album.value.clone())
            .or_default()
            .push(release);
    }
    Fake {
        found: releases.iter().map(hit).collect(),
        albums,
        ..Fake::default()
    }
}

/// Files that no log is beside, and that name no release.
fn bare() -> Evidence {
    let mut evidence = only(&ripped());
    evidence.discs.clear();
    evidence
}

/// By the policy as shipped, with these overrides.
async fn shipped(overrides: &str, evidence: &Evidence, fake: &Fake) -> Identified {
    let policy = Policy::effective(&overrides.parse().unwrap()).unwrap();
    by(&policy, evidence, fake).await.unwrap()
}

/// The step, and the album and edition of what is only suggested.
fn suggested(found: Identified) -> (&'static str, String, String) {
    let Decision::Ask(of) = found.decision else {
        panic!("{found:?}");
    };
    let (album, edition) = (of.found.album.unwrap(), of.found.edition.unwrap());
    (found.step.unwrap(), album.value, edition.value)
}

fn suggests(step: &'static str, album: &str, edition: &str) -> (&'static str, String, String) {
    (step, album.to_owned(), edition.to_owned())
}

#[tokio::test]
async fn album_without_an_id_or_a_log_is_suggested() {
    let one = pressing("2", "g", 1987, &[&FIRST]);
    let later = pressing("1", "g", 1991, &[&FIRST]);
    let longer = pressing("3", "g", 1980, &[&FIRST, &SECOND]);
    let fake = finds(&[later, longer, one]);
    let found = shipped("", &bare(), &fake).await;
    assert_eq!(asked(&fake), [SEARCH, "editions of g"]);
    let Decision::Ask(of) = &found.decision else {
        panic!("{found:?}");
    };
    // Another may fit as well, so it never attaches.
    assert!(!of.complete);
    assert_eq!(suggested(found), suggests("search", "g", "2"));
}

/// Two releases of the same title and tracks. The query decides which is seen.
fn by_artist() -> Fake {
    let album = pressing("1", "g", 1987, &[&FIRST]);
    let mut mix = pressing("2", "h", 1987, &[&FIRST]);
    mix.artists[0].name = "Various Artists".to_owned();
    mix.album_artists.clone_from(&mix.artists);
    Fake {
        filter_by_artist: true,
        ..finds(&[album, mix])
    }
}

#[tokio::test]
async fn compilation_search_uses_various_artists_despite_an_unrelated_tag() {
    let mut evidence = bare();
    let tracks = ["Fern Depot", "Vane", "Copper"];
    for (file, artist) in evidence.album.files.iter_mut().zip(tracks) {
        file.artist = artist.to_owned();
    }
    for tag in ["Soundtrack", "Harbour Records", "DJ Kestrel", "Fern Depot"] {
        evidence.album.artists = vec![tag.to_owned()];
        let fake = by_artist();
        let found = shipped("", &evidence, &fake).await;
        assert_eq!(
            asked(&fake),
            ["search Tin Weather by Various Artists", "editions of h"],
            "{tag}"
        );
        assert_eq!(suggested(found), suggests("search", "h", "2"));
    }
}

#[tokio::test]
async fn featured_guests_leave_the_album_searchable_by_artist() {
    let mut evidence = bare();
    for (file, guest) in evidence
        .album
        .files
        .iter_mut()
        .zip(["Fern Depot", "Vane", "Copper"])
    {
        file.artist = format!("Moss Arcade feat. {guest}");
    }
    for tags in [vec!["Moss Arcade".to_owned()], vec![]] {
        evidence.album.artists = tags;
        let fake = by_artist();
        let found = shipped("", &evidence, &fake).await;
        assert_eq!(asked(&fake), [SEARCH, "editions of g"]);
        assert_eq!(suggested(found), suggests("search", "g", "1"));
    }
}

/// An album of this many editions, of which only the last is what the files are.
fn many_editions(count: usize) -> Fake {
    let other = |number: usize| {
        let of = if number == count { &FIRST } else { &SECOND };
        pressing(&number.to_string(), "g", 1987, &[of])
    };
    finds(&(1..=count).map(other).collect::<Vec<_>>())
}

#[tokio::test]
async fn editions_after_the_first_page_are_looked_at() {
    let fake = many_editions(60);
    let found = shipped("", &bare(), &fake).await;
    assert_eq!(suggested(found), suggests("search", "g", "60"));
    let pages = [
        "editions of g",
        "editions of g after 25",
        "editions of g after 50",
    ];
    assert_eq!(asked(&fake)[1..], pages);
}

/// Nobody has looked at the rest, so it is no answer that nothing fits.
#[tokio::test]
async fn album_with_more_editions_than_are_looked_at_is_no_miss() {
    let fake = many_editions(101);
    let failed = by(&Policy::shipped().unwrap(), &bare(), &fake).await;
    assert_eq!(failed.unwrap_err().step, "search");
    assert_eq!(asked(&fake).len(), 5);
}

/// Of 50 editions it gave 25, none of which fits.
#[tokio::test]
async fn album_that_is_gone_after_a_page_is_no_miss() {
    let mut fake = many_editions(50);
    fake.ends_after = Some(25);
    let failed = by(&Policy::shipped().unwrap(), &bare(), &fake).await;
    assert_eq!(failed.unwrap_err().step, "search");
    assert_eq!(
        asked(&fake)[1..],
        ["editions of g", "editions of g after 25"]
    );
}

/// As when one is added while the pages are read. As many are listed as there are, and one of
/// them is not among them.
#[tokio::test]
async fn edition_that_two_pages_list_is_no_miss() {
    let mut fake = many_editions(50);
    let listed = fake.albums.get_mut("g").unwrap();
    listed[49] = listed[24].clone();
    let failed = by(&Policy::shipped().unwrap(), &bare(), &fake).await;
    assert_eq!(failed.unwrap_err().step, "search");
    assert_eq!(asked(&fake).len(), 3);
}

/// The one that fits moves to the page that was given already. All that the second page says
/// goes with its own count.
#[tokio::test]
async fn album_that_loses_an_edition_between_pages_is_no_miss() {
    let other = |number: usize| {
        let of = if number == 26 { &FIRST } else { &SECOND };
        pressing(&number.to_string(), "g", 1987, &[of])
    };
    let mut fake = finds(&(1..=50).map(other).collect::<Vec<_>>());
    fake.loses_first = true;
    let failed = by(&Policy::shipped().unwrap(), &bare(), &fake).await;
    assert_eq!(failed.unwrap_err().step, "search");
    assert_eq!(asked(&fake).len(), 3);
}

#[tokio::test]
async fn search_alone_never_attaches() {
    let fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    let all = "file_identifier.outcome = \"attach\"\ntoc.outcome = \"attach\"";
    for overrides in [
        "",
        all,
        "order = [\"search\", \"disc_id\", \"toc\", \"file_identifier\"]",
    ] {
        let found = shipped(overrides, &bare(), &fake).await;
        assert_eq!(suggested(found).0, "search", "{overrides}");
    }
}

#[tokio::test]
async fn two_albums_found_by_name_are_a_tie() {
    let two = ["g", "h"].map(|album| pressing(album, album, 1987, &[&FIRST]));
    let fake = finds(&two);
    let found = tied(shipped("", &bare(), &fake).await);
    assert_eq!(found, ("search", vec!["g".to_owned(), "h".to_owned()]));
}

/// Names say little, so an ID's excuses are none here.
#[tokio::test]
async fn only_an_exact_fit_is_suggested() {
    let release = || pressing("1", "g", 1987, &[&FIRST]);
    let mut drifted = release();
    let track = &mut drifted.media[0].tracks[0];
    track.length = track.length.map(|length| length + Duration::from_secs(5));
    let mut unknown = release();
    unknown.media[0].tracks[1].length = None;
    let mut live = release();
    live.version_notes.push("Live".to_owned());
    let longer = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    for (release, misfit) in [
        (drifted, Misfit::Lengths),
        (unknown, Misfit::UnknownLength),
        (live, Misfit::Version),
        (longer, Misfit::TrackCount),
    ] {
        let found = shipped("", &bare(), &finds(&[release])).await;
        assert_eq!(found, nothing(Some("search"), misfit));
    }
    let none = shipped("", &bare(), &Fake::default()).await;
    assert_eq!(none, nothing(Some("search"), Misfit::NoCandidate));
}

/// Every known disc has to be a medium of what is found.
#[tokio::test]
async fn found_album_has_the_discs_that_are_known() {
    let evidence = only(&set());
    let whole = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    let found = shipped("", &evidence, &finds(&[whole])).await;
    assert_eq!(suggested(found), suggests("search", "g", "1"));
    // The same six tracks on one disc.
    let mut flat = pressing("1", "g", 1987, &[&FIRST]);
    flat.media[0].tracks.extend(tracks(&SECOND));
    let found = shipped("", &evidence, &finds(&[flat])).await;
    assert_eq!(found, nothing(Some("search"), Misfit::Discs));
}

/// One search, and the editions of three albums at most.
#[tokio::test]
async fn requests_for_an_album_are_few() {
    let mut all: Vec<_> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|album| pressing(album, album, 1987, &[&FIRST, &SECOND]))
        .collect();
    let fake = finds(&all);
    shipped("", &bare(), &fake).await;
    let editions = ["a", "b", "c"].map(|album| format!("editions of {album}"));
    assert_eq!(asked(&fake)[0], SEARCH);
    assert_eq!(asked(&fake)[1..], editions);
    // An album of another name could not fit, so it is not asked about.
    for other in &mut all[..4] {
        other.title = "Copper Hours".to_owned();
    }
    let fake = finds(&all);
    shipped("", &bare(), &fake).await;
    assert_eq!(asked(&fake), [SEARCH, "editions of e"]);
}

#[tokio::test]
async fn nothing_is_searched_without_names_or_files_enough() {
    let fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    let mut nameless = bare();
    nameless.album.names = vec!["Unknown Album".to_owned()];
    let found = shipped("", &nameless, &fake).await;
    assert_eq!(found, nothing(None, Misfit::NoEvidence));
    let mut short = bare();
    short.album.files.pop();
    let found = shipped("", &short, &fake).await;
    assert_eq!(found, nothing(Some("search"), Misfit::TooFewFiles));
    assert!(asked(&fake).is_empty());
}

#[tokio::test]
async fn refused_album_is_not_asked_about_again() {
    let two = ["g", "h"].map(|album| pressing(album, album, 1987, &[&FIRST]));
    let mut evidence = bare();
    let refuse = |scheme: &str, value: &str| Identifier {
        scheme: scheme.to_owned(),
        value: value.to_owned(),
    };
    evidence.refused = [refuse("musicbrainz:release-group", "g")].into();
    let fake = finds(&two);
    let found = shipped("", &evidence, &fake).await;
    assert_eq!(suggested(found), suggests("search", "h", "h"));
    assert_eq!(asked(&fake), [SEARCH, "editions of h"]);
    let refused = shipped("", &evidence, &finds(&two[..1])).await;
    assert_eq!(refused, nothing(Some("search"), Misfit::Refused));
}

#[tokio::test]
async fn failed_search_is_no_nothing() {
    for broken in [SEARCH, "editions of g"] {
        let mut fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
        fake.broken = Some(broken.to_owned());
        let failed = by(&Policy::shipped().unwrap(), &bare(), &fake).await;
        assert_eq!(failed.unwrap_err().step, "search", "{broken}");
    }
}

/// The disc's contents and the album's names each suggest one.
fn closest_and_named(close_to: &[DiscRelease], named: &[DiscRelease]) -> Fake {
    Fake {
        close: close(close_to).close,
        ..finds(named)
    }
}

#[tokio::test]
async fn toc_suggestion_skips_search_even_when_incomplete() {
    let evidence = only(&ripped());
    let all = ["g", "h", "i"].map(|album| pressing(album, album, 1987, &[&FIRST]));
    for cut_off in [false, true] {
        let mut fake = closest_and_named(&all[..1], &all[1..]);
        if cut_off {
            fake.cut_off = vec![disc_id(&FIRST)];
        }
        let found = shipped("", &evidence, &fake).await;
        assert_eq!(suggested(found), suggests("toc", "g", "g"));
        assert!(!asked(&fake).iter().any(|request| request == SEARCH));
    }
}

#[tokio::test]
async fn search_preserves_a_disc_rejection() {
    let evidence = only(&ripped());
    let mut drifted = pressing("1", "g", 1987, &[&FIRST]);
    drifted.media[0].tracks[0].length = Some(Duration::from_secs(999));
    let mut live = pressing("2", "h", 1987, &[&FIRST]);
    live.version_notes.push("Live".to_owned());
    for mut fake in [
        finds(&[]),
        finds(std::slice::from_ref(&drifted)),
        finds(&[live]),
    ] {
        fake.discs = known(std::slice::from_ref(&drifted)).discs;
        let found = shipped("", &evidence, &fake).await;
        assert_eq!(found, nothing(Some("disc_id"), Misfit::Lengths));
        assert!(asked(&fake).iter().any(|request| request == SEARCH));
    }
    let found = shipped("", &evidence, &finds(&[drifted])).await;
    assert_eq!(found, nothing(Some("search"), Misfit::Lengths));
    let found = shipped("", &evidence, &Fake::default()).await;
    assert_eq!(found, nothing(Some("toc"), Misfit::NoCandidate));
}

#[tokio::test]
async fn nothing_is_searched_for_once_there_is_an_album_or_a_tie() {
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let two = [one.clone(), pressing("2", "h", 1987, &[&FIRST])];
    let ripped = only(&ripped());
    let (named, mut near) = tagged(&FIRST);
    // One that fits less than exactly is an album too.
    let track = &mut near.releases[0].tracks[1];
    track.length = track.length.map(|length| length + Duration::from_secs(5));
    near.discs.clear();
    for (evidence, fake) in [
        (&named, tagged(&FIRST).1),
        (&named, near),
        (&ripped, known(&two[..1])),
        (&ripped, known(&two)),
        (&ripped, close(&two)),
    ] {
        let found = shipped("", evidence, &fake).await;
        let is_settled = matches!(found.decision, Decision::Attach(_) | Decision::Tie(_));
        assert!(is_settled, "{found:?}");
        assert!(!asked(&fake).contains(&SEARCH.to_owned()));
    }
}

/// An ID says more than lengths or names, whichever step comes first.
#[tokio::test]
async fn later_attachment_takes_the_place_of_a_suggestion_of_its_album() {
    let evidence = only(&ripped());
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let one = std::slice::from_ref(&one);
    let mut fake = closest_and_named(one, one);
    fake.discs = known(one).discs;
    for order in [
        "order = [\"toc\", \"search\", \"disc_id\", \"file_identifier\"]",
        "order = [\"search\", \"disc_id\", \"toc\", \"file_identifier\"]",
    ] {
        let found = shipped(order, &evidence, &fake).await;
        assert_eq!(attached(found).0, "disc_id", "{order}");
    }
    // An ID that may only suggest still keeps the name search out.
    let two = [one[0].clone(), pressing("2", "h", 1987, &[&FIRST])];
    let mut fake = finds(&two[1..]);
    fake.discs = known(one).discs;
    let found = shipped("disc_id.outcome = \"ask\"", &evidence, &fake).await;
    assert_eq!(suggested(found).0, "disc_id");
    assert!(!asked(&fake).iter().any(|request| request == SEARCH));
}

const SEARCH_FIRST: &str = "order = [\"search\", \"file_identifier\", \"disc_id\", \"toc\"]";

/// The files name two pressings of the album that the search suggests, which is no
/// tie of one.
#[tokio::test]
async fn suggestion_gives_way_to_a_tie_of_its_album() {
    let (mut evidence, tags) = tagged(&FIRST);
    evidence.discs.clear();
    let named = |value: &str| Identifier {
        scheme: MUSICBRAINZ.to_owned(),
        value: value.to_owned(),
    };
    evidence.identifiers[0].push(named("other"));
    let mut fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    fake.releases = [TAG, "other"]
        .map(|value| {
            let mut release = tags.releases[0].clone();
            release.edition.value = value.to_owned();
            release
        })
        .to_vec();
    let both = vec![TAG.to_owned(), "other".to_owned()];
    let found = tied(shipped(SEARCH_FIRST, &evidence, &fake).await);
    assert_eq!(found, ("file_identifier", both.clone()));
    assert_eq!(tied(shipped("", &evidence, &fake).await).1, both);
    // One of another album is a tie of three.
    for release in &mut fake.releases {
        release.album.as_mut().unwrap().value = "h".to_owned();
    }
    let found = tied(shipped(SEARCH_FIRST, &evidence, &fake).await).1;
    assert_eq!(found, ["1", TAG, "other"]);
}

/// Not even for the ID of its own album.
#[tokio::test]
async fn looser_attachment_replaces_no_exact_suggestion() {
    let (mut evidence, tags) = tagged(&FIRST);
    evidence.discs.clear();
    let mut fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    fake.releases = tags.releases;
    let track = &mut fake.releases[0].tracks[1];
    track.length = track.length.map(|length| length + Duration::from_secs(5));
    let found = shipped(SEARCH_FIRST, &evidence, &fake).await;
    assert_eq!(suggested(found), suggests("search", "g", "1"));
    assert_eq!(asked(&fake).last().unwrap(), TAG);
}

/// That another may fit as well as the first is no reason to drop the first.
#[tokio::test]
async fn unsure_suggestion_and_another_album_are_a_tie() {
    let (mut evidence, tags) = tagged(&FIRST);
    // More IDs than are tried, so what they name is not all.
    evidence.identifiers[0].push(Identifier {
        scheme: MUSICBRAINZ.to_owned(),
        value: "other".to_owned(),
    });
    let mut fake = finds(&[]);
    fake.releases = tags.releases;
    fake.discs = known(&[pressing("2", "h", 1987, &[&FIRST])]).discs;
    for outcome in ["attach", "ask"] {
        let policy =
            format!("file_identifier.max_identifiers = 1\ndisc_id.outcome = \"{outcome}\"");
        let found = tied(shipped(&policy, &evidence, &fake).await);
        assert_eq!(found, ("disc_id", vec![TAG.to_owned(), "2".to_owned()]));
    }
}

/// The hub that wrote this order knew of no search.
#[tokio::test]
async fn order_without_the_search_has_it_last() {
    let order = "order = [\"disc_id\", \"file_identifier\", \"toc\"]";
    let fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    let found = shipped(order, &only(&ripped()), &fake).await;
    assert_eq!(suggested(found).0, "search");
    assert_eq!(asked(&fake).len(), 4);
}

/// Its stored form says how it was found, and stands as any other.
#[tokio::test]
async fn suggestion_by_name_is_stored_as_incomplete() {
    let rig = ripped();
    let policy = Policy::shipped().unwrap();
    let fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    let decision = decided_by(&policy, &only(&rig), &fake).await;
    assert_eq!(decision.outcome, DecisionOutcome::Suggested);
    let why = (decision.step.as_deref(), decision.reason.as_deref());
    assert_eq!(why, (Some("search"), Some("incomplete_answer")));
    assert_eq!(decision.matched.as_ref().unwrap().media, [3]);
    store(&rig, decision);
    assert_eq!(fate_by(&rig, &policy, READER), SETTLED);
    let off = Policy::effective(&"search.on = false".parse().unwrap()).unwrap();
    assert_eq!(fate_by(&rig, &off, READER), WITHDRAWN);
}

/// An album without an ID or a log, whose files say that they are on these discs.
fn put_on_discs(rig: &mut Rig, discs: [&str; 3]) {
    for ((number, song), disc) in (1..).zip(FIRST).zip(discs) {
        let track = number.to_string();
        let tags = [
            ("TIT2", song.0),
            ("TPE1", "Moss Arcade"),
            ("TALB", "Tin Weather"),
            ("TRCK", &track),
            ("TPOS", disc),
        ];
        let bytes = aiff(song.1, 10 + number, &tags);
        write(rig, &format!("{FOLDER}/{number}.aiff"), &bytes);
    }
    rig.scan();
}

/// What `identification.compare` says against the match that is held.
fn held_misfit(rig: &Rig, policy: &Policy) -> Option<String> {
    let id = rig.library.identifiable().unwrap().unwrap().releases[0].0;
    let held = rig.library.held_matches(id).unwrap();
    let found = crate::match_candidates::held(held, policy, |_| None);
    found.comparisons[0].misfit.clone()
}

/// The check, the comparison and a new search all go by the discs alike.
#[tokio::test]
async fn suggestion_is_withdrawn_once_the_files_are_on_other_discs() {
    let mut rig = Rig::new();
    put_on_discs(&mut rig, ["1", "1", "1"]);
    let policy = Policy::shipped().unwrap();
    let fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    let decision = decided_by(&policy, &only(&rig), &fake).await;
    assert_eq!(decision.outcome, DecisionOutcome::Suggested);
    store(&rig, decision);
    assert_eq!(fate_by(&rig, &policy, READER), SETTLED);
    assert_eq!(held_misfit(&rig, &policy), None);

    put_on_discs(&mut rig, ["1", "1", "2"]);
    assert_eq!(held_misfit(&rig, &policy).as_deref(), Some("discs"));
    assert_eq!(fate_by(&rig, &policy, READER), WITHDRAWN);
    let again = by(&policy, &only(&rig), &fake).await.unwrap();
    assert_eq!(again, nothing(Some("search"), Misfit::Discs));
}

#[tokio::test]
async fn album_that_fitted_nothing_is_due_once_its_discs_are_put_right() {
    let mut rig = Rig::new();
    put_on_discs(&mut rig, ["1", "1", "2"]);
    let policy = Policy::shipped().unwrap();
    let fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    let decision = decided_by(&policy, &only(&rig), &fake).await;
    assert_eq!(decision.reason.as_deref(), Some("discs"));
    store(&rig, decision);
    assert_eq!(fate_by(&rig, &policy, READER), SETTLED);

    put_on_discs(&mut rig, ["1", "1", "1"]);
    assert_eq!(fate_by(&rig, &policy, READER), WITHDRAWN);
    let again = by(&policy, &only(&rig), &fake).await.unwrap();
    assert_eq!(suggested(again), suggests("search", "g", "1"));
}
