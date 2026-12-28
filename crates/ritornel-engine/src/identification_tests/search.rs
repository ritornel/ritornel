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
        media: of.media.len(),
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
    // Three tracks suffice for a suggestion even with every page in hand.
    assert!(of.complete);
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

#[tokio::test]
async fn edition_budget_still_allows_title_review() {
    let fake = many_editions(301);
    let result = shipped("", &bare(), &fake).await;
    asks(result, "search", "titles");
    assert_eq!(asked(&fake).len(), 13);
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
async fn three_files_never_attach_by_name() {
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

/// One difference may be reviewed even though no edition fits strictly.
#[tokio::test]
async fn search_names_one_difference() {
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
        match misfit {
            Misfit::UnknownLength => asks(found, "search", "unknown_length"),
            Misfit::Version => asks(found, "search", "album_type"),
            Misfit::TrackCount => asks(found, "search", "part_of_set"),
            _ => rejected(found, "search", misfit),
        }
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
    assert_eq!(attached(found).0, "search");
    // The same six tracks on one disc.
    let mut flat = pressing("1", "g", 1987, &[&FIRST]);
    flat.media[0].tracks.extend(tracks(&SECOND));
    let found = shipped("", &evidence, &finds(&[flat])).await;
    rejected(found, "search", Misfit::Discs);
}

/// A custom album limit can reduce the search budget.
#[tokio::test]
async fn requests_for_an_album_are_few() {
    let mut all: Vec<_> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|album| pressing(album, album, 1987, &[&FIRST, &SECOND]))
        .collect();
    let fake = finds(&all);
    let result = shipped("search.max_albums = 3", &bare(), &fake).await;
    assert_eq!(tied(result).1, ["a", "b", "c"]);
    let editions = ["a", "b", "c"].map(|album| format!("editions of {album}"));
    assert_eq!(asked(&fake)[0], SEARCH);
    assert_eq!(asked(&fake)[1..], editions);
    // An album of another name could not fit, so it is not asked about.
    for other in &mut all[..4] {
        other.title = "Copper Hours".to_owned();
        other.artists[0].name = "Wind Terrace".to_owned();
    }
    let fake = finds(&all);
    shipped("", &bare(), &fake).await;
    assert_eq!(asked(&fake), [SEARCH, "editions of e"]);
}

#[tokio::test]
async fn name_search_needs_names_but_can_check_two_files() {
    let fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    let mut nameless = bare();
    nameless.album.names = vec!["Unknown Album".to_owned()];
    let found = shipped("", &nameless, &fake).await;
    assert_eq!(found, nothing(None, Misfit::NoEvidence));
    let mut short = bare();
    short.album.files.pop();
    let found = shipped("", &short, &fake).await;
    rejected(found, "search", Misfit::TrackCount);
    assert_eq!(asked(&fake), [SEARCH, "editions of g"]);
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
        let found = shipped("toc.outcome = \"ask\"", &evidence, &fake).await;
        assert_eq!(suggested(found), suggests("toc", "g", "g"));
        assert!(!asked(&fake).iter().any(|request| request == SEARCH));
    }
}

#[tokio::test]
async fn search_checks_rivals_before_waiving_disc_lengths() {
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
        assert_eq!(attached(found).0, "disc_id");
        assert!(asked(&fake).iter().any(|request| request == SEARCH));
    }
    let found = shipped("", &evidence, &finds(&[drifted])).await;
    rejected(found, "search", Misfit::Lengths);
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
        let found = shipped(&format!("{order}\ntoc.outcome = \"ask\""), &evidence, &fake).await;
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
async fn short_album_suggestion_with_complete_pages_has_no_failure() {
    let rig = ripped();
    let policy = Policy::shipped().unwrap();
    let fake = finds(&[pressing("1", "g", 1987, &[&FIRST])]);
    let decision = decided_by(&policy, &only(&rig), &fake).await;
    assert_eq!(decision.outcome, DecisionOutcome::Suggested);
    let why = (decision.step.as_deref(), decision.reason.as_deref());
    assert_eq!(why, (Some("search"), Some("short_release")));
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
    rejected(again, "search", Misfit::Discs);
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

const FOUR: [Song; 4] = [FIRST[0], FIRST[1], FIRST[2], SECOND[0]];

fn four() -> Evidence {
    let mut evidence = bare();
    let mut last = evidence.album.files[0].clone();
    last.title = FOUR[3].0.to_owned();
    last.length_ms = Some(1_400);
    last.number = Some(4);
    evidence.album.files.push(last);
    evidence.identifiers.push(Vec::new());
    evidence
}

fn page(offset: u32, count: u32, hits: &[FoundRelease]) -> ritornel_source::SearchPage {
    ritornel_source::SearchPage {
        offset: Some(offset),
        count: Some(count),
        returned: hits.len() as u32,
        hits: hits.to_vec(),
    }
}

#[tokio::test]
async fn contiguous_search_pages_are_required() {
    let evidence = four();
    let first = pressing("1", "g", 1987, &[&FOUR]);
    let second = pressing("2", "h", 1987, &[&SECOND]);
    let mut fake = finds(&[first, second]);
    let hits = fake.found.clone();
    fake.pages.insert(0, page(0, 2, &hits[..1]));
    let last = page(1, 2, &hits[1..]);
    fake.pages.insert(1, last.clone());
    assert_eq!(attached(shipped("", &evidence, &fake).await).0, "search");
    assert_eq!(
        asked(&fake),
        [SEARCH, SEARCH, "editions of g", "editions of h"]
    );
    let asks = shipped("search.outcome = \"ask\"", &evidence, &fake).await;
    assert_eq!(suggested(asks).0, "search");

    for bad in [
        page(0, 2, &hits[1..]),
        page(1, 2, &hits[..1]),
        page(1, 3, &hits[1..]),
        page(1, 2, &[]),
        ritornel_source::SearchPage {
            hits: Vec::new(),
            ..last.clone()
        },
        ritornel_source::SearchPage {
            count: None,
            ..last
        },
    ] {
        fake.pages.insert(1, bad);
        let found = shipped("", &evidence, &fake).await;
        assert!(
            matches!(found.decision, Decision::Ask(ref of) if !of.complete),
            "{found:?}"
        );
    }
    fake.pages.insert(0, page(0, 3, &hits[..1]));
    fake.pages.insert(1, page(1, 3, &hits[1..]));
    fake.asked.lock().unwrap().clear();
    assert_eq!(suggested(shipped("", &evidence, &fake).await).0, "search");
    assert_eq!(asked(&fake).iter().filter(|q| *q == SEARCH).count(), 2);
}

#[tokio::test]
async fn search_opens_six_groups_and_twelve_pages_in_total() {
    let evidence = four();
    for (groups, pages, attaches) in [(6, 12, true), (6, 13, false), (7, 7, false)] {
        let mut all = vec![pressing("best", "g", 1987, &[&FOUR])];
        for group in 1..groups {
            let count = if group == 1 {
                (pages - groups) * 25 + 1
            } else {
                1
            };
            for i in 0..count {
                all.push(pressing(
                    &format!("{group}-{i}"),
                    &group.to_string(),
                    1987,
                    &[&SECOND],
                ));
            }
        }
        let fake = finds(&all);
        let decision = shipped("", &evidence, &fake).await.decision;
        assert_eq!(matches!(decision, Decision::Attach(_)), attaches);
        assert_eq!(matches!(decision, Decision::Ask(_)), !attaches);
        assert_eq!(asked(&fake).len(), 1 + if groups == 7 { 6 } else { 12 });
    }
}

#[tokio::test]
async fn another_title_by_the_same_artist_can_be_a_set() {
    let evidence = four();
    let one = pressing("1", "g", 1987, &[&FOUR]);
    let mut set = pressing("2", "h", 1987, &[&SECOND, &FOUR]);
    set.title = "Harbour Lights / Tin Weather".to_owned();
    let fake = finds(&[one.clone(), set.clone()]);
    assert_eq!(suggested(shipped("", &evidence, &fake).await).0, "search");
    assert!(asked(&fake).iter().any(|q| q == "editions of h"));
    set.media[1].tracks[0].title = "Other Light".to_owned();
    let fake = finds(&[one.clone(), set.clone()]);
    assert_eq!(attached(shipped("", &evidence, &fake).await).0, "search");
    set.media[1].tracks = tracks(&FOUR);
    set.artists[0].name = "Wind Terrace".to_owned();
    set.album_artists.clone_from(&set.artists);
    let fake = finds(&[one, set]);
    assert_eq!(attached(shipped("", &evidence, &fake).await).0, "search");
}

#[tokio::test]
async fn disc_evidence_can_hold_an_exact_search_match() {
    let mut evidence = four();
    evidence.discs.push(disc(&FOUR, 0));
    let mut one = pressing("1", "g", 1987, &[&FOUR]);
    let other = pressing("2", "h", 1987, &[&SECOND]);
    let mut fake = finds(std::slice::from_ref(&one));
    fake.discs.insert(disc_id(&FOUR), vec![other]);
    assert_eq!(suggested(shipped("", &evidence, &fake).await).0, "search");
    one.pressing.formats = vec!["Digital Media".to_owned()];
    let fake = finds(std::slice::from_ref(&one));
    assert_eq!(suggested(shipped("", &evidence, &fake).await).0, "search");
    let fake = Fake {
        close: BTreeMap::from([(disc_id(&FOUR), vec![one])]),
        ..Fake::default()
    };
    assert_eq!(suggested(shipped("", &evidence, &fake).await).0, "toc");
}

#[tokio::test]
async fn waived_lengths_require_a_complete_rival_check() {
    let evidence = only(&ripped());
    let mut disc = pressing("1", "g", 1987, &[&FIRST]);
    disc.media[0].tracks[0].length = Some(Duration::from_secs(120));
    let rival = pressing("2", "h", 1987, &[&FIRST]);
    let mut fake = finds(&[disc.clone(), rival]);
    fake.discs = known(std::slice::from_ref(&disc)).discs;
    let result = shipped("", &evidence, &fake).await;
    assert_eq!(suggested(result).0, "disc_id");
    assert_eq!(
        asked(&fake),
        [
            disc_id(&FIRST),
            SEARCH.to_owned(),
            "editions of h".to_owned()
        ]
    );
    fake.pages.insert(0, page(0, 2, &fake.found[..1]));
    assert_eq!(suggested(shipped("", &evidence, &fake).await).0, "disc_id");
    for (groups, editions, attaches) in [(3, 1, true), (4, 1, false), (1, 26, false)] {
        let mut others = Vec::new();
        for group in 0..groups {
            for i in 0..editions {
                others.push(pressing(
                    &format!("alt-{group}-{i}"),
                    &group.to_string(),
                    1987,
                    &[&SECOND],
                ));
            }
        }
        let mut fake = finds(&others);
        fake.discs = known(std::slice::from_ref(&disc)).discs;
        let result = shipped("", &evidence, &fake).await;
        assert_eq!(matches!(result.decision, Decision::Attach(_)), attaches);
        assert_eq!(matches!(result.decision, Decision::Ask(_)), !attaches);
        assert_eq!(asked(&fake).len(), 2 + groups.min(3));
    }
}

#[tokio::test]
async fn offline_retag_keeps_a_valid_length_waiver() {
    let mut rig = ripped();
    let mut disc = pressing("1", "g", 1987, &[&FIRST]);
    disc.media[0].tracks[0].length = Some(Duration::from_secs(120));
    let fake = known(&[disc]);
    let policy = Policy::shipped().unwrap();
    let matched = decided_by(&policy, &only(&rig), &fake).await;
    assert_eq!(matched.outcome, DecisionOutcome::Attached);
    assert!(matched.matched.as_ref().unwrap().relaxed);
    store(&rig, matched);
    retag(&mut rig, "Tin Weather!");
    assert_eq!(fate_by(&rig, &policy, READER), SETTLED);
    retag(&mut rig, "Other Light");
    assert_eq!(fate_by(&rig, &policy, READER), WITHDRAWN);
}

#[tokio::test]
async fn track_credits_guard_both_text_steps() {
    let mut evidence = four();
    evidence.album.artists = vec!["Various Artists".to_owned()];
    let mut release = pressing("1", "g", 1987, &[&FOUR]);
    release.artists[0].name = "Various Artists".to_owned();
    release.album_artists.clone_from(&release.artists);
    release.media[0].track_artists = vec![moss_arcade(); 4];
    for matching in [true, false] {
        if !matching {
            release.media[0].track_artists[2].clear();
        }
        let result = shipped("", &evidence, &finds(std::slice::from_ref(&release))).await;
        assert_eq!(matches!(result.decision, Decision::Attach(_)), matching);
        let mut rip = evidence.clone();
        rip.discs.push(disc(&FOUR, 0));
        let fake = Fake {
            close: BTreeMap::from([(disc_id(&FOUR), vec![release.clone()])]),
            ..Fake::default()
        };
        let result = shipped("", &rip, &fake).await;
        assert_eq!(result.step, Some("toc"));
        assert_eq!(matches!(result.decision, Decision::Ask(_)), !matching);
    }
}

#[tokio::test]
async fn composer_alias_without_a_role_needs_confirmation() {
    let mut evidence = four();
    let mut release = pressing("1", "g", 1987, &[&FOUR]);
    let full = "Ida Mary Lute";
    evidence.album.artists = vec![full.to_owned()];
    for (file, track) in evidence
        .album
        .files
        .iter_mut()
        .zip(&mut release.media[0].tracks)
    {
        file.artist = full.to_owned();
        file.title = format!("Op. 12: {}", file.title);
        track.title.clone_from(&file.title);
    }
    for credit in ["I. M. Lute", "Lute"] {
        release.artists[0].name = credit.to_owned();
        release.artists[0].own_name = Some(full.to_owned());
        release.album_artists.clone_from(&release.artists);
        let fake = finds(std::slice::from_ref(&release));
        assert_eq!(suggested(shipped("", &evidence, &fake).await).0, "search");
        let mut rip = evidence.clone();
        rip.discs.push(disc(&FOUR, 0));
        let mut fake = Fake::default();
        fake.close.insert(disc_id(&FOUR), vec![release.clone()]);
        assert_eq!(suggested(shipped("", &rip, &fake).await).0, "toc");
    }
}

#[tokio::test]
async fn conductor_tag_can_identify_the_performance() {
    let mut evidence = four();
    let mut release = pressing("1", "g", 1987, &[&FOUR]);
    let mut conductor = moss_arcade().remove(0);
    conductor.name = "Ida Lute".to_owned();
    release.artists.push(conductor);
    release.media[0].track_artists = vec![release.artists.clone(); 4];
    for (i, title) in ["Op. 12: I. Largo", "II. Presto"].iter().enumerate() {
        evidence.album.files[i].title = title.to_string();
        release.media[0].tracks[i].title = title.to_string();
    }
    let fake = finds(&[release]);
    assert_eq!(suggested(shipped("", &evidence, &fake).await).0, "search");
    let tagged = only(&single(
        &[("TPE3", "Ida Lute"), ("TCOM", "Moss Arcade")],
        "rip.log",
        &log(&FIRST, 0),
    ));
    assert_eq!(tagged.performers, ["Ida Lute"]);
    assert_eq!(tagged.composers, ["Moss Arcade"]);
    evidence.performers = tagged.performers;
    evidence.composers = tagged.composers;
    assert_eq!(attached(shipped("", &evidence, &fake).await).0, "search");
}

#[tokio::test]
async fn hidden_file_does_not_make_a_one_track_id_safe() {
    let mut evidence = bare();
    evidence.album.files.truncate(2);
    evidence.album.files[0].hidden = true;
    evidence.discs = vec![disc(&FIRST[1..2], 1)];
    let fake = Fake::default();
    let result = shipped("", &evidence, &fake).await;
    assert!(matches!(
        result.decision,
        Decision::Nothing(Misfit::TooFewFiles, None)
    ));
    assert!(asked(&fake).is_empty());
}

#[tokio::test]
async fn missing_edition_behind_a_stable_count_holds_the_match() {
    let mut fake = finds(&[pressing("1", "g", 1987, &[&FOUR])]);
    fake.found[0].edition.value = "gone".to_owned();
    let result = shipped("", &four(), &fake).await;
    assert!(matches!(result.decision, Decision::Ask(of) if !of.complete));
}

#[tokio::test]
async fn search_cutoffs_settle_a_miss_but_broken_pages_retry() {
    let evidence = four();
    let policy = Policy::shipped().unwrap();
    let hits = ["1", "2", "3"].map(|id| pressing(id, "g", 1987, &[&SECOND]));
    let mut fake = finds(&hits);
    fake.pages.insert(0, page(0, 3, &fake.found[..1]));
    fake.pages.insert(1, page(1, 3, &fake.found[1..2]));
    let result = shipped("", &evidence, &fake).await;
    rejected(result, "search", Misfit::TrackCount);
    assert_eq!(asked(&fake), [SEARCH, SEARCH, "editions of g"]);
    fake.pages.insert(0, page(0, 2, &fake.found[..1]));
    let mut dropped = page(1, 2, &fake.found[1..2]);
    dropped.hits.clear();
    fake.pages.insert(1, dropped);
    let result = shipped("", &evidence, &fake).await;
    rejected(result, "search", Misfit::TrackCount);
    for bad in [
        page(0, 2, &fake.found[1..2]),
        page(1, 3, &fake.found[1..2]),
        page(1, 2, &fake.found[..1]),
        page(1, 2, &[]),
    ] {
        fake.pages.insert(1, bad);
        assert_eq!(
            by(&policy, &evidence, &fake).await.unwrap_err().step,
            "search"
        );
    }
}

#[tokio::test]
async fn other_groups_sharing_one_name_are_compared() {
    let mut boxed = pressing("box", "h", 1987, &[&SECOND, &FOUR]);
    boxed.title = "Collected Lanterns".to_owned();
    let fake = finds(&[boxed, pressing("short", "g", 1987, &[&SECOND])]);
    let result = shipped("", &four(), &fake).await;
    rejected(result, "search", Misfit::TrackCount);
    assert_eq!(asked(&fake), [SEARCH, "editions of g", "editions of h"]);
}

#[tokio::test]
async fn rival_search_failures_reach_the_reconciler() {
    let mut disc = pressing("1", "g", 1987, &[&FIRST]);
    disc.media[0].tracks[0].length = Some(Duration::from_secs(120));
    let evidence = only(&ripped());
    let policy = Policy::shipped().unwrap();
    let mut fake = known(&[disc]);
    fake.search_held = true;
    let failed = by(&policy, &evidence, &fake).await.unwrap_err();
    assert!(failed.error.is_held());
    assert_eq!(failed.error.retry_after(), Some(Duration::from_secs(60)));
    fake.search_held = false;
    fake.broken = Some(SEARCH.to_owned());
    let failed = by(&policy, &evidence, &fake).await.unwrap_err();
    assert_eq!(failed.error.to_string(), "could not be reached");
    fake.broken = None;
    assert_eq!(attached(shipped("", &evidence, &fake).await).0, "disc_id");
}

#[tokio::test]
async fn rival_in_disc_reply_saves_the_name_search() {
    let mut disc = pressing("1", "g", 1987, &[&FIRST]);
    disc.media[0].tracks[0].length = Some(Duration::from_secs(120));
    // Same track list, but no disc ID for the medium that would fit.
    let mut rival = pressing("2", "h", 1987, &[&FIRST]);
    rival.media[0].is_disc = false;
    let fake = known(&[disc, rival]);
    let result = shipped("", &only(&ripped()), &fake).await;
    assert_eq!(suggested(result).0, "disc_id");
    assert_eq!(asked(&fake), [disc_id(&FIRST)]);
}

#[tokio::test]
async fn safe_pressing_stands_for_a_cue_only_rip() {
    let mut evidence = four();
    let mut cue = disc(&FOUR, 0);
    cue.logged = false;
    evidence.discs.push(cue);
    let mut digital = pressing("1", "g", 1980, &[&FOUR]);
    digital.pressing.formats = vec!["Digital Media".to_owned()];
    let mut marked = pressing("2", "g", 1981, &[&FOUR]);
    marked.media[0].tracks[0].title.push_str(" (Explicit)");
    let cd = pressing("3", "g", 1987, &[&FOUR]);
    let all = [digital, marked, cd];
    let fake = finds(&all);
    assert_eq!(attached(shipped("", &evidence, &fake).await).2, "3");
    let mut fake = Fake::default();
    fake.close.insert(disc_id(&FOUR), all.to_vec());
    assert_eq!(attached(shipped("", &evidence, &fake).await).2, "3");
    fake.discs
        .insert(disc_id(&FOUR), vec![all[0].clone(), all[2].clone()]);
    assert_eq!(attached(shipped("", &evidence, &fake).await).2, "3");
}

#[tokio::test]
async fn equal_differences_tie_across_groups_in_either_order() {
    let mut a = pressing("1", "a", 1987, &[&FOUR]);
    a.title = "Velvet Shoals".into();
    let mut b = pressing("2", "b", 1989, &[&FOUR]);
    b.media[0].tracks[0].length = None;
    let mut later = a.clone();
    later.edition.value = "3".into();
    later.pressing.year = Some(1998);
    for candidates in [[later.clone(), a.clone(), b.clone()], [b, a, later]] {
        let result = shipped("", &four(), &finds(&candidates)).await;
        assert_eq!(tied(result).1, ["1", "2"]);
    }
}

#[tokio::test]
async fn whole_program_outranks_a_partial_set() {
    let set = pressing("1", "a", 1987, &[&FOUR, &SECOND]);
    let mut closer = pressing("2", "b", 2000, &[&FOUR]);
    closer.media[0].tracks[3].length = Some(Duration::from_secs(12));
    let result = shipped("", &four(), &finds(&[set, closer])).await;
    asks(result, "search", "lengths");
}

#[tokio::test]
async fn strict_short_programs_only_ask() {
    for n in 1..=2 {
        let mut short = bare();
        short.album.files.truncate(n);
        let release = pressing("1", "g", 1987, &[&FIRST[..n]]);
        let result = shipped("", &short, &finds(&[release])).await;
        asks(result, "search", "short_release");
    }
}

#[tokio::test]
async fn strict_match_skips_groups_sharing_only_one_name() {
    let mut releases = vec![pressing("1", "g", 1987, &[&FOUR])];
    for i in 0..7 {
        let id = format!("other-{i}");
        let mut other = pressing(&id, &id, 1994, &[&FOUR]);
        other.title = format!("Copper Hills {i}");
        releases.push(other);
        let id = format!("namesake-{i}");
        let mut namesake = pressing(&id, &id, 1994, &[&FOUR]);
        namesake.artists[0].name = format!("Fern Choir {i}");
        namesake.album_artists.clone_from(&namesake.artists);
        releases.push(namesake);
    }
    let fake = finds(&releases);
    let result = shipped("", &four(), &fake).await;
    assert_eq!(asked(&fake), [SEARCH, "editions of g"]);
    assert_eq!(attached(result).2, "1");
}

#[tokio::test]
async fn conflicting_disc_blocks_a_second_difference() {
    let mut evidence = four();
    evidence.discs.push(disc(&FOUR, 0));
    let mut candidate = pressing("1", "g", 1987, &[&FOUR]);
    candidate.title = "Copper Hills".into();
    let mut fake = finds(&[candidate]);
    let conflict = pressing("2", "h", 1987, &[&SECOND]);
    fake.discs.insert(disc_id(&FOUR), vec![conflict]);
    let result = shipped("", &evidence, &fake).await;
    rejected(result, "search", Misfit::Album);
}

#[tokio::test]
async fn download_only_blocks_a_second_difference_on_a_rip() {
    let mut evidence = four();
    evidence.discs.push(disc(&FOUR, 0));
    let mut candidate = pressing("1", "g", 1987, &[&FOUR]);
    candidate.title = "Copper Hills".into();
    candidate.pressing.formats = vec!["Digital Media".into()];
    let fake = finds(&[candidate]);
    let result = shipped("", &evidence, &fake).await;
    rejected(result, "search", Misfit::Album);
}

#[tokio::test]
async fn expansion_exact_fit_requires_review() {
    // Search lists the edition artist alone. Only the group credits the
    // artist from the files, so all four tracks first fit in the expansion.
    let mut edition = pressing("1", "g", 1987, &[&FOUR]);
    edition.artists[0].name = "Wind Terrace".into();
    let fake = finds(&[edition]);
    let result = shipped("", &four(), &fake).await;
    assert_eq!(asked(&fake), [SEARCH, "editions of g"]);
    asks(result, "search", "search_details");
}

fn stale_expansion(candidate: DiscRelease, missing: bool) -> Fake {
    let mut other = pressing("2", "z", 1989, &[&FOUR]);
    other.title = "Copper Hills".into();
    let mut fake = finds(&[candidate, other]);
    if missing {
        fake.albums.remove("z");
    } else {
        // The edition that led here has moved. The replacement would
        // compete with the suggestion if we kept the inconsistent page.
        fake.albums.get_mut("z").unwrap()[0].edition.value = "3".into();
    }
    fake
}

#[tokio::test]
async fn expansion_missing_group_keeps_suggestion() {
    let mut of = pressing("1", "g", 1987, &[&FOUR]);
    of.media[0].tracks[1].length = None;
    let fake = stale_expansion(of, true);
    let result = shipped("", &four(), &fake).await;
    assert_eq!(asked(&fake), [SEARCH, "editions of g", "editions of z"]);
    asks(result, "search", "unknown_length");
}

#[tokio::test]
async fn expansion_stale_group_leaves_a_miss_settled() {
    let fake = stale_expansion(pressing("1", "g", 1987, &[&SECOND]), false);
    let result = shipped("", &four(), &fake).await;
    assert_eq!(asked(&fake), [SEARCH, "editions of g", "editions of z"]);
    rejected(result, "search", Misfit::TrackCount);
}

async fn short_cd_rejection(download: bool, reason: &str, delta: &str) {
    let songs = &FIRST[..2];
    let mut evidence = bare();
    evidence.album.files.truncate(2);
    evidence.identifiers.truncate(2);
    evidence.discs.push(disc(songs, 0));
    let mut of = pressing("1", "g", 1987, &[songs]);
    if download {
        of.pressing.formats = vec!["Digital Media".into()];
    }
    let mut fake = finds(&[of]);
    if !download {
        let other = pressing("2", "h", 1989, &[&SECOND]);
        fake.discs.insert(disc_id(songs), vec![other]);
    }
    let decision = decided_by(&Policy::shipped().unwrap(), &evidence, &fake).await;
    assert_eq!(decision.outcome, DecisionOutcome::Nothing);
    let near = decision.near.unwrap();
    assert_eq!(near.candidate.summary.edition.unwrap().value, "1");
    assert_eq!(
        (decision.reason.as_deref(), near.delta.as_str()),
        (Some(reason), delta)
    );
}

#[tokio::test]
async fn short_cd_rejection_names_download_only() {
    short_cd_rejection(
        true,
        "download_only",
        "MusicBrainz lists a download for this CD rip",
    )
    .await;
}

#[tokio::test]
async fn short_cd_rejection_names_disc_conflict() {
    short_cd_rejection(false, "disc_conflict", "The CD ID points to another album").await;
}
