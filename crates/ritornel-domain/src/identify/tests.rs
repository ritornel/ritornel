use super::*;

mod compare;
mod review;
mod search;
mod tiers;

const MOSS: &str = "Moss Arcade";
const WEATHER: &str = "Tin Weather";

const TITLES: [&str; 10] = [
    "Low Sun",
    "Relay",
    "Harbour",
    "Quarry Road",
    "Paper Tides",
    "Static",
    "Copper",
    "Vane",
    "Ember Field",
    "Northbound",
];

fn policy(overrides: &str) -> Policy {
    Policy::effective(&overrides.parse().unwrap()).unwrap()
}

fn texts(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// A length of its own for each place, far from the others'.
fn length(place: usize) -> Option<u64> {
    Some(120_000 + 20_000 * place as u64)
}

/// The first `count` tracks of "Tin Weather" by Moss Arcade, as files.
fn files(count: usize) -> Album {
    let files = TITLES.iter().take(count).enumerate();
    Album {
        names: texts(&[WEATHER]),
        artists: texts(&[MOSS]),
        files: files
            .map(|(place, title)| File {
                title: (*title).to_owned(),
                artist: MOSS.to_owned(),
                length_ms: length(place),
                ..File::default()
            })
            .collect(),
    }
}

/// The release those files are.
fn release(count: usize) -> Candidate {
    let tracks = TITLES.iter().take(count).enumerate();
    Candidate {
        edition: Some(identifier("tin", "1")),
        album: None,
        title: WEATHER.to_owned(),
        artist: MOSS.to_owned(),
        year: None,
        country: None,
        formats: Vec::new(),
        link: None,
        album_title: None,
        version_notes: Vec::new(),
        disambiguation: None,
        artists: texts(&[MOSS]),
        tracks: tracks
            .map(|(place, title)| CandidateTrack {
                artists: Vec::new(),
                hidden: false,
                title: (*title).to_owned(),
                length_ms: length(place),
            })
            .collect(),
        media: Vec::new(),
        edition_track_count: None,
        composers: Vec::new(),
        non_audio: Vec::new(),
        barcode: None,
        relaxed: false,
    }
}

/// A track that is none of the files.
fn extra(place: usize) -> CandidateTrack {
    CandidateTrack {
        artists: Vec::new(),
        hidden: false,
        title: "Weather Report".to_owned(),
        length_ms: length(place),
    }
}

fn identifier(scheme: &str, value: &str) -> Identifier {
    Identifier {
        scheme: scheme.to_owned(),
        value: value.to_owned(),
    }
}

/// The step that tries the identifiers in the files.
fn file_identifier(policy: &Policy) -> FileIdentifier<'_> {
    let found = policy.steps().find_map(|step| match step {
        Step::FileIdentifier(step) => Some(step),
        _ => None,
    });
    found.unwrap()
}

/// The test with these settings changed.
fn judged_by(settings: &str, album: &Album, candidate: &Candidate) -> Result<(), Misfit> {
    let policy = policy(settings);
    let found = fit(album, candidate, policy.limits())?;
    assert_eq!(found, Fit::Exact);
    Ok(())
}

fn judged(album: &Album, candidate: &Candidate) -> Result<(), Misfit> {
    judged_by("", album, candidate)
}

#[test]
fn single_fits_as_an_album_does() {
    for tracks in 1..=3 {
        assert_eq!(judged(&files(tracks), &release(tracks)), Ok(()));
    }
    // The one track it has must be the very one.
    let mut other = release(1);
    other.tracks[0].title = "Copper Hours".to_owned();
    assert_eq!(judged(&files(1), &other), Err(Misfit::Titles));
    let mut other = release(1);
    other.tracks[0].length_ms = length(9);
    assert_eq!(judged(&files(1), &other), Err(Misfit::Lengths));
}

#[test]
fn every_file_needs_its_track_and_every_track_a_file() {
    assert_eq!(judged(&files(4), &release(5)), Err(Misfit::TrackCount));
    assert_eq!(judged(&files(5), &release(4)), Err(Misfit::TrackCount));
    let mut none = release(4);
    none.tracks.clear();
    assert_eq!(judged(&files(4), &none), Err(Misfit::TrackCount));
}

#[test]
fn nothing_fits_a_release_without_tracks() {
    assert_eq!(judged(&files(0), &release(0)), Err(Misfit::TrackCount));
}

#[test]
fn each_length_is_within_the_tolerance() {
    for (off, expected) in [
        (3_000, Ok(())),
        (-3_000, Ok(())),
        (3_001, Err(Misfit::Lengths)),
        (-3_001, Err(Misfit::Lengths)),
    ] {
        let mut album = files(10);
        let length = album.files[9].length_ms.unwrap();
        album.files[9].length_ms = length.checked_add_signed(off);
        assert_eq!(judged(&album, &release(10)), expected, "{off}");
    }
}

#[test]
fn unknown_length_on_either_side_does_not_fit() {
    for unknown in [None, Some(0)] {
        let mut candidate = release(4);
        candidate.tracks[2].length_ms = unknown;
        assert_eq!(judged(&files(4), &candidate), Err(Misfit::UnknownLength));
        // Also on a track that the files leave out.
        let mut hidden = release(4);
        hidden.tracks.insert(0, extra(9));
        hidden.tracks[0].hidden = true;
        assert_eq!(judged(&files(4), &hidden), Ok(()));
        hidden.tracks[0].length_ms = unknown;
        assert_eq!(judged(&files(4), &hidden), Err(Misfit::UnknownLength));
        let mut album = files(4);
        album.files[2].length_ms = unknown;
        assert_eq!(judged(&album, &release(4)), Err(Misfit::UnknownLength));
    }
}

#[test]
fn nine_titles_in_ten_match() {
    let mut album = files(10);
    album.files[3].title = "Something Else".to_owned();
    assert_eq!(judged(&album, &release(10)), Ok(()));
    album.files[4].title = String::new();
    assert_eq!(judged(&album, &release(10)), Err(Misfit::Titles));
    // A title that says nothing matches nothing, and still counts.
    let mut album = files(10);
    album.files[3].title = "Untitled".to_owned();
    album.files[4].title = String::new();
    assert_eq!(judged(&album, &release(10)), Err(Misfit::Titles));
    // Eight in nine are fewer.
    let mut album = files(9);
    album.files[3].title = "Something Else".to_owned();
    assert_eq!(judged(&album, &release(9)), Err(Misfit::Titles));
}

#[test]
fn placeholder_titles_match_nothing_on_either_side() {
    let titled = |ours: &str, theirs: &str| {
        let (mut album, mut candidate) = (files(4), release(4));
        let tracks = album.files.iter_mut().zip(&mut candidate.tracks);
        for (number, (file, track)) in (1..).zip(tracks) {
            let numbered = |title: &str| title.replace('#', &format!("{number}"));
            (file.title, track.title) = (numbered(ours), numbered(theirs));
        }
        judged(&album, &candidate)
    };
    for (ours, theirs) in [
        ("Untitled #", "Untitled"),
        ("Untitled", "Untitled"),
        ("Track 0#", "Track"),
        ("0# Track", "Track 1"),
        ("Track 0#", "Track #"),
        // A title that a placeholder is a part of is not that track's.
        ("Untitled Weather", "Untitled"),
        ("Untitled", "Untitled Weather"),
    ] {
        assert_eq!(
            titled(ours, theirs),
            Err(Misfit::Titles),
            "{ours} / {theirs}"
        );
    }
    // A number alone is a title.
    assert_eq!(titled("1987", "1987"), Ok(()));
}

#[test]
fn title_of_symbols_matches_only_itself() {
    let policy = policy("");
    let step = file_identifier(&policy);
    for (ours, theirs, same) in [
        ("!", "!", true),
        (" ... ", "…", true),
        ("!", "?", false),
        // Nearly alike, or a part of the other, is not enough.
        ("!!!!!", "!!!!!!", false),
        ("!", "Relay", false),
        ("", "", false),
        (" ", " ", false),
        ("", "!", false),
    ] {
        let found = same_title(&title_key(ours).0, &title_key(theirs).0, step.limits().fit);
        assert_eq!(found, same, "{ours} / {theirs}");
        let found = same_title(&title_key(theirs).0, &title_key(ours).0, step.limits().fit);
        assert_eq!(found, same, "{theirs} / {ours}");
    }
}

#[test]
fn album_named_by_symbols_fits_only_itself() {
    for (ours, theirs, expected) in [
        ("!", "!", Ok(())),
        ("... [FLAC]", "...", Ok(())),
        ("? (Deluxe)", "?", Ok(())),
        ("...!", "...!", Ok(())),
        ("...!", "!", Err(Misfit::Album)),
        ("!", "...!", Err(Misfit::Album)),
        ("... (Deluxe)", "...", Ok(())),
        ("... (Deluxe)", "!", Err(Misfit::Album)),
        ("!", "?", Err(Misfit::Album)),
        ("!", WEATHER, Err(Misfit::Album)),
        ("", "", Err(Misfit::Album)),
        (" ", " ", Err(Misfit::Album)),
    ] {
        let mut album = files(4);
        album.names = texts(&[ours]);
        let mut candidate = release(4);
        candidate.title = theirs.to_owned();
        assert_eq!(judged(&album, &candidate), expected, "{ours} / {theirs}");
    }
}

#[test]
fn copies_say_the_same_of_a_track() {
    let of = |title: &str, artist: &str, length_ms| File {
        title: title.to_owned(),
        artist: artist.to_owned(),
        length_ms,
        hidden: false,
        ..File::default()
    };
    let one = of("Low Sun", MOSS, Some(181_000));
    for (other, agree) in [
        (one.clone(), true),
        (of("low sun", "The Moss Arcade", Some(181_100)), true),
        (of("Low Sun", MOSS, Some(181_101)), false),
        (of("Low Sun", MOSS, None), false),
        (of("Low Sun (Live)", MOSS, Some(181_000)), false),
        (of("Low Sun", "Fern Depot", Some(181_000)), false),
        (of("", MOSS, Some(181_000)), false),
    ] {
        assert_eq!(
            are_copies(&[one.clone(), other.clone()]),
            agree,
            "{other:?}"
        );
        assert_eq!(are_copies(&[other, one.clone()]), agree);
    }
    // Each is near the next, and the ends are not.
    let lengths = [181_000, 181_080, 181_160];
    assert!(!are_copies(&lengths.map(|at| of(
        "Low Sun",
        MOSS,
        Some(at)
    ))));
}

#[test]
fn title_left_out_moves_the_rest_along() {
    // Every length is the same, so only the titles tell the tracks apart.
    let (mut album, mut candidate) = (files(10), release(10));
    for (file, track) in album.files.iter_mut().zip(&mut candidate.tracks) {
        (file.length_ms, track.length_ms) = (length(0), length(0));
    }
    let mut titles = texts(&TITLES);
    titles.rotate_right(1);
    titles[0] = "Something Else".to_owned();
    for (file, title) in album.files.iter_mut().zip(titles) {
        file.title = title;
    }
    assert_eq!(judged(&album, &candidate), Ok(()));
}

#[test]
fn titles_match_in_order() {
    let mut album = files(10);
    let title = album.files[0].title.clone();
    album.files[0].title = album.files[9].title.clone();
    album.files[9].title = title;
    assert_eq!(judged(&album, &release(10)), Err(Misfit::Titles));
}

#[test]
fn title_matches_by_likeness_or_as_a_part() {
    let policy = policy("");
    let step = file_identifier(&policy);
    // By what `plain` leaves of each.
    for (ours, theirs, same) in [
        ("The Élan & Fern (2)", "elan and fern", true),
        ("Quarry Road (Remastered)", "Quarry Road", true),
        // 8 letters of 10 are the same, and then 8 of 10 and 11.
        ("Moss Arcaxy", "Moss Arcade", true),
        ("Moss Arcaxyz", "Moss Arcade", false),
        // Five letters are enough to be a part, and four are not.
        ("Relay", "Relay at the Harbour", true),
        ("Vane", "Vane at the Harbour", false),
    ] {
        let found = same_title(&plain(ours), &plain(theirs), step.limits().fit);
        assert_eq!(found, same, "{ours} / {theirs}");
    }
}

#[test]
fn artist_is_alike_enough() {
    for (name, expected) in [
        ("The Moss Arcade", Ok(())),
        ("Moss Arcaxy", Ok(())),
        ("Moss Arcaxyz", Err(Misfit::Artist)),
        ("Various Artists", Err(Misfit::Artist)),
        ("", Err(Misfit::Artist)),
    ] {
        let mut candidate = release(4);
        candidate.artists = texts(&[name]);
        assert_eq!(judged(&files(4), &candidate), expected, "{name}");
    }
    // Any name of ours to any of theirs, and a track artist will do.
    let mut album = files(4);
    album.artists = texts(&["Unknown Artist"]);
    let mut candidate = release(4);
    candidate.artists = texts(&["Fern Depot", MOSS]);
    assert_eq!(judged(&album, &candidate), Ok(()));
}

#[test]
fn album_is_alike_enough() {
    for (name, expected) in [
        ("tin weather", Ok(())),
        ("Tin Weathxy", Ok(())),
        ("Tin Weathxyz", Err(Misfit::Album)),
        // Notes that taggers add, and one that editions do.
        ("Tin Weather [FLAC 24-bit, 96 kHz] (Disc 1)", Ok(())),
        ("Tin Weather (Deluxe)", Ok(())),
        // Without its note 8 letters of 10 are the same, which count for less.
        ("Tin Weathxy (Deluxe)", Err(Misfit::Album)),
        ("Unknown Album", Err(Misfit::Album)),
    ] {
        let mut album = files(4);
        album.names = texts(&[name]);
        assert_eq!(judged(&album, &release(4)), expected, "{name}");
    }
    // The files' name without its note is the release's with its own.
    let mut album = files(4);
    album.names = texts(&["Tin (Weather) (Deluxe)"]);
    let mut candidate = release(4);
    candidate.title = "Tin (Weather)".to_owned();
    assert_eq!(judged(&album, &candidate), Ok(()));
}

#[test]
fn track_artists_that_most_files_name_are_compared() {
    // Three others come first, and three names are compared.
    let mut album = files(10);
    album.artists.clear();
    for (file, artist) in album.files.iter_mut().zip(["Vane", "Copper", "Fern"]) {
        file.artist = artist.to_owned();
    }
    assert_eq!(judged(&album, &release(10)), Ok(()));
}

#[test]
fn both_names_are_needed() {
    let mut album = files(10);
    album.names.clear();
    assert_eq!(judged(&album, &release(10)), Err(Misfit::Album));
    let mut album = files(10);
    album.artists.clear();
    for file in &mut album.files {
        file.artist.clear();
    }
    assert_eq!(judged(&album, &release(10)), Err(Misfit::Artist));
}

#[test]
fn version_is_said_by_both_or_neither() {
    let live = "Tin Weather (Live)";
    let demos = "Tin Weather (Demos)";
    for (ours, theirs, expected) in [
        (live, WEATHER, Err(Misfit::Version)),
        (WEATHER, live, Err(Misfit::Version)),
        (live, "Tin Weather (In Concert)", Ok(())),
        (live, demos, Err(Misfit::Version)),
        ("Tin Weather (Alive)", WEATHER, Ok(())),
        // In a note that is not compared, with what a tagger added.
        ("Tin Weather (Live 2021)", WEATHER, Err(Misfit::Version)),
        ("Tin Weather [Acoustic 1999]", WEATHER, Err(Misfit::Version)),
        ("Tin Weather (Demo 320 kbps)", WEATHER, Err(Misfit::Version)),
        ("Tin Weather (Live 2021)", live, Ok(())),
        ("Tin Weather (Live 2021)", "Tin Weather (Live 2021)", Ok(())),
        (
            "Tin Weather (Live_at_Harbour)",
            WEATHER,
            Err(Misfit::Version),
        ),
        (WEATHER, "Tin_Weather_(Live)", Err(Misfit::Version)),
        ("Tin Weather (Live_at_Harbour)", live, Ok(())),
    ] {
        let mut album = files(4);
        album.names = texts(&[ours]);
        let mut candidate = release(4);
        candidate.title = theirs.to_owned();
        assert_eq!(judged(&album, &candidate), expected, "{ours} / {theirs}");
    }
}

#[test]
fn version_is_read_from_every_name_of_the_files() {
    let live = "Tin Weather (Live 2021)";
    for names in [
        &["Paper Tides", live][..],
        &[live, "Paper Tides"],
        &[WEATHER, live],
        // A name that is a note alone, and one past those that are compared.
        &["(Live 2021)", WEATHER],
        &[WEATHER, "Copper", "Vane", "Relay", "Static (Live)"],
    ] {
        let mut album = files(4);
        album.names = texts(names);
        let mut candidate = release(4);
        assert_eq!(
            judged(&album, &candidate),
            Err(Misfit::Version),
            "{names:?}"
        );
        candidate.version_notes = texts(&["Live"]);
        assert_eq!(judged(&album, &candidate), Ok(()), "{names:?}");
    }
    // Both kinds, each from one name.
    let mut album = files(4);
    album.names = texts(&["Tin Weather (Demo)", live]);
    let mut candidate = release(4);
    candidate.title = live.to_owned();
    assert_eq!(judged(&album, &candidate), Err(Misfit::Version));
    candidate.version_notes = texts(&["Demo"]);
    assert_eq!(judged(&album, &candidate), Ok(()));
}

#[test]
fn version_is_said_beside_the_title_too() {
    let live = "Tin Weather (Live)";
    for (ours, album_title, notes, expected) in [
        (WEATHER, None, &["Live"][..], Err(Misfit::Version)),
        (live, None, &["Live"], Ok(())),
        (WEATHER, None, &["the 1987 demo tape"], Err(Misfit::Version)),
        (live, None, &["Live", "Remix"], Err(Misfit::Version)),
        (WEATHER, Some(live), &[], Err(Misfit::Version)),
        (live, Some(live), &[], Ok(())),
        (WEATHER, None, &["Compilation", "red cover"], Ok(())),
    ] {
        let mut album = files(4);
        album.names = texts(&[ours]);
        let mut candidate = release(4);
        candidate.album_title = album_title.map(str::to_owned);
        candidate.version_notes = texts(notes);
        let judged = judged(&album, &candidate);
        assert_eq!(judged, expected, "{ours} / {album_title:?} {notes:?}");
    }
}

#[test]
fn album_goes_by_its_own_title_or_the_editions() {
    let mut candidate = release(4);
    candidate.title = "Harbour Box".to_owned();
    assert_eq!(judged(&files(4), &candidate), Err(Misfit::Album));
    candidate.album_title = Some(WEATHER.to_owned());
    assert_eq!(judged(&files(4), &candidate), Ok(()));
}

#[test]
fn files_are_all_of_a_release_and_never_a_part() {
    // Three tracks before the four that the files are, whatever they and the
    // release are called.
    let mut set = release(4);
    for place in 0..3 {
        set.tracks.insert(0, extra(7 + place));
    }
    for (name, title) in [
        (WEATHER, WEATHER),
        (MOSS, "Moss Arcade Box"),
        ("Tin Weather (Disc 2)", WEATHER),
    ] {
        let mut album = files(4);
        album.names = texts(&[name]);
        set.title = title.to_owned();
        assert_eq!(judged(&album, &set), Err(Misfit::TrackCount), "{name}");
    }
    // All of it fits.
    let mut album = files(4);
    for track in set.tracks[..3].iter().rev() {
        let file = File {
            title: track.title.clone(),
            artist: MOSS.to_owned(),
            length_ms: track.length_ms,
            hidden: false,
            ..File::default()
        };
        album.files.insert(0, file);
    }
    set.title = WEATHER.to_owned();
    assert_eq!(judged(&album, &set), Ok(()));
}

#[test]
fn various_artists_fit_files_of_many() {
    let mut candidate = release(9);
    candidate.artists = texts(&["Various"]);
    let of_artists = |count: usize| {
        let mut album = files(9);
        album.artists.clear();
        for (place, file) in album.files.iter_mut().enumerate() {
            file.artist = format!("Kestrel {}", place % count);
        }
        album
    };
    // More than two, and more than one for every three files.
    assert_eq!(judged(&of_artists(4), &candidate), Ok(()));
    assert_eq!(judged(&of_artists(3), &candidate), Err(Misfit::Artist));
    let mut few = of_artists(2);
    few.files.truncate(3);
    let mut short = candidate.clone();
    short.tracks.truncate(3);
    assert_eq!(judged(&few, &short), Err(Misfit::Artist));
    // Or an album artist who says so.
    let mut said = files(9);
    said.artists = texts(&["Various Artists"]);
    assert_eq!(judged(&said, &candidate), Ok(()));
    // Files of many are not by one artist.
    candidate.artists = texts(&[MOSS]);
    assert_eq!(judged(&of_artists(4), &candidate), Err(Misfit::Artist));
}

#[test]
fn hidden_track_is_compared_when_the_files_have_it() {
    let mut candidate = release(4);
    candidate.tracks[0].hidden = true;
    assert_eq!(judged(&files(4), &candidate), Ok(()));
    let mut without = files(4);
    without.files.remove(0);
    assert_eq!(judged(&without, &candidate), Ok(()));
    // All the hidden tracks or none.
    let mut two = candidate.clone();
    two.tracks[2].hidden = true;
    assert_eq!(judged(&files(4), &two), Ok(()));
    assert_eq!(judged(&without, &two), Err(Misfit::TrackCount));
    // A file that is not the hidden track is not let through as one.
    let mut other = files(4);
    other.files[0].length_ms = length(8);
    assert_eq!(judged(&other, &candidate), Err(Misfit::Lengths));
}

#[test]
fn limits_are_the_policys() {
    let mut longer = files(4);
    longer.files[0].length_ms = length(0).map(|length| length + 1_500);
    let strict = "fit.length_tolerance_ms = 1000";
    assert_eq!(judged(&longer, &release(4)), Ok(()));
    let found = judged_by(strict, &longer, &release(4));
    assert_eq!(found, Err(Misfit::Lengths));

    // The name that fits is the fourth.
    let mut many = files(4);
    many.names = texts(&["Copper", "Vane", "Relay", WEATHER]);
    assert_eq!(judged(&many, &release(4)), Err(Misfit::Album));
    assert_eq!(judged_by("fit.names = 4", &many, &release(4)), Ok(()));

    let mut near = files(4);
    near.names = texts(&["Tin Weathxyz"]);
    assert_eq!(judged(&near, &release(4)), Err(Misfit::Album));
    assert_eq!(judged_by("fit.album = 0.7", &near, &release(4)), Ok(()));
}

/// The release of `count` tracks under this identifier.
fn named(scheme: &str, value: &str, count: usize) -> Candidate {
    Candidate {
        edition: Some(identifier(scheme, value)),
        ..release(count)
    }
}

/// The one of `candidates` that four files are, with "tin" tried before
/// "fern".
fn found(candidates: &[Candidate]) -> Result<String, Unmatched> {
    let policy = policy("file_identifier.schemes = [\"tin\", \"fern\"]");
    let step = file_identifier(&policy);
    let id = identify(&files(4), candidates, step)?.1.id().unwrap();
    Ok(format!("{}:{}", id.scheme, id.value))
}

/// The releases of a tie, by their IDs.
fn tied<T: std::fmt::Debug>(found: Result<T, Unmatched>) -> Vec<String> {
    let Err(Unmatched::Tie(_, tied)) = found else {
        panic!("{found:?}");
    };
    tied.into_iter()
        .map(|of| of.id().unwrap().value.clone())
        .collect()
}

#[test]
fn tie_tells_only_so_many() {
    let many: Vec<_> = (10..30)
        .map(|id| named("tin", &id.to_string(), 4))
        .collect();
    assert_eq!(tied(found(&many)).len(), MOST_TIED);
}

/// The hidden tracks are no part of what a release is told by.
#[test]
fn summary_counts_the_numbered_tracks() {
    let mut candidate = release(4);
    candidate.tracks.insert(
        0,
        CandidateTrack {
            artists: Vec::new(),
            hidden: true,
            ..extra(9)
        },
    );
    candidate.album = Some(identifier("tin-album", "a"));
    candidate.year = Some(1987);
    let expected = Summary {
        edition: Some(identifier("tin", "1")),
        album: Some(identifier("tin-album", "a")),
        title: WEATHER.to_owned(),
        artist: MOSS.to_owned(),
        year: Some(1987),
        country: Some("JP".to_owned()),
        formats: texts(&["CD"; MOST_FORMATS]),
        link: None,
        track_count: 4,
    };
    candidate.country = Some("JP".to_owned());
    candidate.formats = texts(&["CD"; MOST_FORMATS + 2]);
    assert_eq!(candidate.summary(), expected);
}

#[test]
fn only_one_release_of_a_scheme_may_fit() {
    assert_eq!(found(&[]), Err(Misfit::NoCandidate.into()));
    let mut other_length = named("tin", "3", 4);
    other_length.tracks[0].length_ms = length(9);
    let none = [named("tin", "2", 5), other_length, named("tin", "4", 6)];
    assert_eq!(found(&none), Err(Misfit::Lengths.into()));
    let one = [named("tin", "2", 5), named("tin", "1", 4)];
    assert_eq!(found(&one), Ok("tin:1".to_owned()));
    let two = [named("tin", "1", 4), named("tin", "2", 4)];
    assert_eq!(tied(found(&two)), ["1", "2"]);
    // Two identifiers of one release, which the service has merged.
    let merged = [named("tin", "1", 4), named("tin", "1", 4)];
    assert_eq!(found(&merged), Ok("tin:1".to_owned()));
}

#[test]
fn first_scheme_with_a_fit_decides() {
    // Files that carry an identifier of each, and both are the album.
    let both = [named("fern", "9", 4), named("tin", "1", 4)];
    assert_eq!(found(&both), Ok("tin:1".to_owned()));
    // None of the first fits, or there is none.
    let later = [named("tin", "1", 5), named("fern", "9", 4)];
    assert_eq!(found(&later), Ok("fern:9".to_owned()));
    assert_eq!(found(&later[1..]), Ok("fern:9".to_owned()));
    // Several of the first fit, and the second does not settle which.
    let tie = [
        named("tin", "1", 4),
        named("tin", "2", 4),
        named("fern", "9", 4),
    ];
    assert_eq!(tied(found(&tie)), ["1", "2"]);
    // Several of the second alone.
    let late = [
        named("tin", "1", 5),
        named("fern", "8", 4),
        named("fern", "9", 4),
    ];
    assert_eq!(tied(found(&late)), ["8", "9"]);
    // A scheme that the policy does not have is not tried.
    assert_eq!(
        found(&[named("moss", "1", 4)]),
        Err(Misfit::NoCandidate.into())
    );
}

#[test]
fn identifiers_are_tried_by_scheme_and_then_by_files() {
    let claims = [
        vec![identifier("fern", "9"), identifier("tin", "1")],
        // One file that repeats itself counts once.
        vec![identifier("tin", "1"), identifier("tin", "1")],
        vec![identifier("tin", "2"), identifier("moss", "7")],
        vec![identifier("tin", "2")],
        vec![identifier("tin", "2"), identifier("tin", "3")],
    ];
    let first = |claims: &[Vec<Identifier>], schemes: &str, most: usize| {
        let changes = format!("schemes = {schemes}\nmax_identifiers = {most}");
        let policy = policy(&format!("[file_identifier]\n{changes}"));
        identifiers_to_try(claims, file_identifier(&policy), |of| of.value != "0")
    };
    let tried = |schemes, most| -> Vec<String> {
        let (tried, all) = first(&claims, schemes, most);
        assert_eq!(all, most >= 4);
        let tried = tried.into_iter();
        tried
            .map(|of| format!("{}:{}", of.scheme, of.value))
            .collect()
    };
    let both = r#"["tin", "fern"]"#;
    assert_eq!(tried(both, 3), ["tin:2", "tin:1", "tin:3"]);
    assert_eq!(tried(both, 9), ["tin:2", "tin:1", "tin:3", "fern:9"]);
    let turned = r#"["fern", "tin"]"#;
    assert_eq!(tried(turned, 9), ["fern:9", "tin:2", "tin:1", "tin:3"]);
    // Of two that as many files carry, the one met first goes first.
    let level = [vec![identifier("tin", "8")], vec![identifier("tin", "4")]];
    let expected = [identifier("tin", "8"), identifier("tin", "4")];
    assert_eq!(first(&level, both, 9), (expected.to_vec(), true));
    assert_eq!(first(&[], both, 9), (vec![], true));
    // One that cannot be looked up takes no other's place.
    let mut with_none = claims.to_vec();
    with_none
        .iter_mut()
        .for_each(|of| of.push(identifier("tin", "0")));
    assert_eq!(first(&with_none, both, 4), first(&claims, both, 4));
    assert!(first(&with_none, both, 4).1);
}

/// A release named for a disc, with the media that are the disc.
type Named = (Candidate, Option<Vec<usize>>);

/// "Tin Weather" of four tracks, by its identifier, album and year, on one
/// medium that is the disc.
fn on_disc((value, album, year): (&str, &str, Option<u16>)) -> Named {
    let candidate = Candidate {
        album: Some(identifier("tin-album", album)),
        year,
        media: vec![4],
        ..named("tin", value, 4)
    };
    (candidate, Some(vec![0]))
}

/// The album and the release that an album of four files is, on `discs`: the
/// files of each, and the releases named for it.
fn by_discs(discs: &[(&[usize], &[Named])]) -> Result<(String, String), Unmatched> {
    let policy = policy("");
    let step = policy.steps().find_map(|step| match step {
        Step::DiscId(step) => Some(step),
        _ => None,
    });
    let album = files(4);
    let mut search = DiscSearch::new(&album, step.unwrap());
    for (files, releases) in discs {
        search.add(files, releases.to_vec()).unwrap();
    }
    let (_, found) = search.found()?;
    Ok((found.album.unwrap().value, found.edition.unwrap().value))
}

/// The same, all four files being one disc.
fn by_disc(releases: &[Named]) -> Result<(String, String), Unmatched> {
    by_discs(&[(&[0, 1, 2, 3], releases)])
}

fn says(album: &str, edition: &str) -> Result<(String, String), Unmatched> {
    Ok((album.to_owned(), edition.to_owned()))
}

/// The files of each of these places of an album of ten.
fn parts(of: &[&[usize]]) -> Vec<Album> {
    let all = files(10);
    let part = |places: &&[usize]| Album {
        files: places.iter().map(|at| all.files[*at].clone()).collect(),
        ..all.clone()
    };
    of.iter().map(part).collect()
}

#[test]
fn sets_of_files_are_the_media_they_fit_together() {
    let policy = policy("");
    let on = |parts: &[Album], media: &[usize]| {
        let release = Candidate {
            media: media.to_vec(),
            ..release(10)
        };
        joint_media(parts, &release, policy.limits())
    };
    let (main, bonus): (&[usize], &[usize]) = (&[0, 1, 2, 3, 4, 5, 6], &[7, 8, 9]);
    assert_eq!(on(&parts(&[main, bonus]), &[7, 3]), Some(vec![0, 1]));
    assert_eq!(on(&parts(&[bonus, main]), &[7, 3]), Some(vec![1, 0]));
    // Two of three media, and a medium with nothing to hear.
    let three: [&[usize]; 2] = [&[0, 1, 2], &[7, 8, 9]];
    assert_eq!(on(&parts(&three), &[3, 4, 3]), Some(vec![0, 2]));
    assert_eq!(on(&parts(&[main, bonus]), &[7, 0, 3]), Some(vec![0, 2]));
    // A bonus disc with a title of its own is known by the first disc's.
    let mut named = parts(&[main, bonus]);
    named[1].names = texts(&["Copper Hours"]);
    assert_eq!(on(&named, &[7, 3]), Some(vec![0, 1]));

    // Divided otherwise, one disc twice, a disc with a track missing, a release of
    // one medium or of media that are not known, and a set alone.
    assert_eq!(on(&parts(&[main, bonus]), &[5, 5]), None);
    assert_eq!(on(&parts(&[main, main]), &[7, 3]), None);
    assert_eq!(on(&parts(&[main, &[7, 8]]), &[7, 3]), None);
    assert_eq!(on(&parts(&[main, bonus]), &[10]), None);
    assert_eq!(on(&parts(&[main, bonus]), &[]), None);
    assert_eq!(on(&parts(&[main]), &[7, 3]), None);
    // Other names altogether.
    let mut other = parts(&[main, bonus]);
    for part in &mut other {
        part.names = texts(&["Copper Hours"]);
    }
    assert_eq!(on(&other, &[7, 3]), None);
}

#[test]
fn release_that_does_not_fit_is_none_of_a_discs() {
    let one = on_disc(("5", "a", None));
    // The other has a bonus track, so it does not fit.
    let mut longer = on_disc(("4", "a", None));
    longer.0.tracks.push(extra(9));
    longer.0.media = vec![5];
    assert_eq!(by_disc(&[longer.clone(), one.clone()]), says("a", "5"));
    // One release named twice is one.
    assert_eq!(by_disc(&[one.clone(), one]), says("a", "5"));
    assert_eq!(by_disc(&[longer]), Err(Misfit::TrackCount.into()));
}

#[test]
fn pressings_of_one_album_are_that_album() {
    let mut pressings = [
        on_disc(("1", "a", None)),
        on_disc(("9", "a", Some(1987))),
        on_disc(("3", "a", Some(1987))),
        on_disc(("2", "a", Some(1991))),
    ];
    assert_eq!(by_disc(&pressings), says("a", "3"));
    pressings.reverse();
    assert_eq!(by_disc(&pressings), says("a", "3"));
    // With no year known, the lowest identifier.
    let undated = ["8", "7"].map(|id| on_disc((id, "a", None)));
    assert_eq!(by_disc(&undated), says("a", "7"));
}

#[test]
fn two_albums_on_a_disc_are_a_tie() {
    let mut tie = [("1", "a"), ("2", "a"), ("3", "b")].map(|(id, of)| on_disc((id, of, None)));
    assert_eq!(tied(by_disc(&tie)), ["1", "3"]);
    // One that does not fit is no part of it.
    tie[2].0.title = "Copper Hours".to_owned();
    assert_eq!(by_disc(&tie), says("a", "1"));
}

#[test]
fn names_that_disagree_do_not_fit_by_disc() {
    let mut other = on_disc(("1", "a", None));
    other.0.title = "Copper Hours".to_owned();
    assert_eq!(by_disc(&[other]), Err(Misfit::Album.into()));
    let mut other = on_disc(("1", "a", None));
    other.0.artists = texts(&["Fern Depot"]);
    assert_eq!(by_disc(&[other]), Err(Misfit::Artist.into()));
}

#[test]
fn edition_is_told_of_in_one_way() {
    let policy = policy("");
    let album = files(4);
    let one = on_disc(("1", "a", None));
    type Change = fn(&mut Candidate);
    let changes: [(Change, _); 8] = [
        (
            |of| of.album = Some(identifier("tin-album", "b")),
            Err(Unusable),
        ),
        (|of| of.title = WEATHER.to_uppercase(), Err(Unusable)),
        (|of| of.version_notes.push("Live".to_owned()), Err(Unusable)),
        (|of| of.tracks[3].length_ms = length(4), Err(Unusable)),
        (|of| of.media = vec![3, 1], Err(Unusable)),
        (|of| of.formats = texts(&["CD"]), Err(Unusable)),
        // What is only shown does not contradict it.
        (|of| of.country = Some("JP".to_owned()), Ok(())),
        (|of| of.link = Some(String::new()), Ok(())),
    ];
    for (change, expected) in changes {
        let mut other = one.clone();
        change(&mut other.0);
        for both in [[&one, &other], [&other, &one]] {
            let step = policy.steps().find_map(|step| match step {
                Step::DiscId(step) => Some(step),
                _ => None,
            });
            let mut search = DiscSearch::new(&album, step.unwrap());
            let [first, second] = both.map(|of| [of.clone()]);
            search.add(&[0, 1], first).unwrap();
            assert_eq!(search.add(&[2, 3], second), expected);
        }
    }
}

#[test]
fn unknown_disc_leaves_no_release() {
    let one = [on_disc(("1", "a", None))];
    assert_eq!(by_discs(&[]), Err(Misfit::NoCandidate.into()));
    assert_eq!(by_disc(&[]), Err(Misfit::NoCandidate.into()));
    let after: (&[usize], &[Named]) = (&[], &[]);
    assert_eq!(
        by_discs(&[(&[0, 1, 2, 3], &one), after]),
        Err(Misfit::Discs.into())
    );
}

#[test]
fn disc_is_the_medium_its_tracks_are_on() {
    let on = |media: &[usize], is_disc: &[usize]| {
        let mut named = on_disc(("1", "a", None));
        named.0.media = media.to_vec();
        [(named.0, Some(is_disc.to_vec()))]
    };
    let (first, second): (&[usize], &[usize]) = (&[0, 1], &[2, 3]);
    for (discs, expected) in [
        (
            vec![(first, on(&[2, 2], &[0])), (second, on(&[2, 2], &[1]))],
            says("a", "1"),
        ),
        // A medium without music may stand between them.
        (
            vec![
                (first, on(&[2, 0, 2], &[0])),
                (second, on(&[2, 0, 2], &[2])),
            ],
            says("a", "1"),
        ),
        // Two media are alike, and each disc is one of them.
        (
            vec![
                (first, on(&[2, 2], &[0, 1])),
                (second, on(&[2, 2], &[0, 1])),
            ],
            says("a", "1"),
        ),
        // Both are the first medium, or each is the other's.
        (
            vec![(first, on(&[2, 2], &[0])), (second, on(&[2, 2], &[0]))],
            Err(Misfit::Discs.into()),
        ),
        (
            vec![(first, on(&[2, 2], &[1])), (second, on(&[2, 2], &[0]))],
            Err(Misfit::Discs.into()),
        ),
        // The media divide the tracks in another way.
        (
            vec![(first, on(&[3, 1], &[0])), (second, on(&[3, 1], &[1]))],
            Err(Misfit::Discs.into()),
        ),
        // No medium is the disc, or one that is not there.
        (vec![(first, on(&[2, 2], &[]))], Err(Misfit::Discs.into())),
        (vec![(first, on(&[2, 2], &[2]))], Err(Misfit::Discs.into())),
        // The second disc is not known, so the release may be another set's.
        (vec![(first, on(&[2, 2], &[0]))], says("a", "1")),
    ] {
        let discs: Vec<_> = discs.iter().map(|(files, on)| (*files, &on[..])).collect();
        assert_eq!(by_discs(&discs), expected, "{discs:?}");
    }
}

#[test]
fn hidden_track_is_not_one_of_the_discs() {
    let mut hidden = on_disc(("1", "a", None));
    hidden.0.tracks[0].hidden = true;
    // With a file of the hidden track, which no rip log lists.
    let found = by_discs(&[(&[1, 2, 3], &[hidden.clone()])]);
    assert_eq!(found, says("a", "1"));
    // Without one, the first file is the first track.
    let mut more = hidden.0.tracks[3].clone();
    more.length_ms = length(4);
    hidden.0.tracks.push(more);
    hidden.0.media = vec![5];
    let mut without = files(5);
    without.files.remove(0);
    without.files[3].title = without.files[2].title.clone();
    let policy = policy("");
    for step in policy.steps() {
        let Step::DiscId(step) = step else { continue };
        let mut search = DiscSearch::new(&without, step);
        search.add(&[0, 1, 2, 3], [hidden.clone()]).unwrap();
        assert_eq!(search.found(), Ok((Fit::Exact, hidden.0.clone())));
    }
}

#[test]
fn files_tell_enough_or_none_is_asked_for() {
    let policy = policy("");
    for step in policy.steps() {
        let tells = |album: &Album| tells_enough(album, step.min_files());
        assert_eq!(tells(&files(3)), Ok(()));
        // The files need name a release by its ID only once.
        let short = match step {
            Step::FileIdentifier(_) => Ok(()),
            _ => Err(Misfit::TooFewFiles),
        };
        assert_eq!(
            tells(&files(2)),
            if matches!(step, Step::DiscId(_)) {
                Ok(())
            } else {
                short
            }
        );
        assert_eq!(tells(&files(1)), short);
        let mut album = files(3);
        album.files[1].length_ms = None;
        assert_eq!(tells(&album), Err(Misfit::UnknownLength));
    }
}

#[test]
fn album_without_an_identifier_is_no_album() {
    let policy = policy("");
    let album = files(4);
    let step = policy.steps().find_map(|step| match step {
        Step::DiscId(step) => Some(step),
        _ => None,
    });
    for (scheme, value) in [("tin-album", ""), ("tin-album", " "), ("", "a"), (" ", "a")] {
        let both = ["1", "2"].map(|id| {
            let (mut told, is_disc) = on_disc((id, "a", None));
            told.album = Some(identifier(scheme, value));
            (told, is_disc)
        });
        let mut search = DiscSearch::new(&album, step.unwrap());
        assert_eq!(search.add(&[0, 1, 2, 3], both), Err(Unusable));
    }
}

#[test]
fn misfits_have_names_of_their_own() {
    let names = [
        Misfit::NoEvidence,
        Misfit::NoCandidate,
        Misfit::TooFewFiles,
        Misfit::UnknownLength,
        Misfit::TrackCount,
        Misfit::Lengths,
        Misfit::Titles,
        Misfit::Artist,
        Misfit::Album,
        Misfit::Version,
        Misfit::Discs,
        Misfit::Refused,
    ]
    .map(Misfit::name);
    let distinct: BTreeSet<_> = names.iter().collect();
    assert_eq!(distinct.len(), names.len());
}

/// A service may know an album and no release of it.
#[test]
fn album_without_a_release_goes_by_its_own_identifier() {
    let alone = |value: &str| Candidate {
        edition: None,
        album: Some(identifier("tin", value)),
        ..release(4)
    };
    assert_eq!(found(&[alone("7")]), Ok("tin:7".to_owned()));
    assert_eq!(tied(found(&[alone("7"), alone("8")])), ["7", "8"]);
}

/// Each step has the policy's numbers for the names. Only a release that was
/// found by its lengths has to have them all exactly.
#[test]
fn steps_differ_by_the_id_alone() {
    let policy = policy("fit.album = 1.0\nfile_identifier.schemes = [\"tin\"]");
    let mut other_name = on_disc(("1", "a", None));
    other_name.0.title = "Tin Weathers".to_owned();
    assert_eq!(
        judged_by("", &files(4), &other_name.0),
        Ok(()),
        "by the limits as shipped"
    );
    let mut drifted = on_disc(("1", "a", None));
    drifted.0.tracks[0].length_ms = length(0).map(|length| length + 5_000);
    let album = files(4);
    let by = |step: Step<'_>, named: &Named| match step {
        Step::FileIdentifier(step) => {
            let release = std::slice::from_ref(&named.0);
            identify(&album, release, step).map(|(fit, _)| fit)
        }
        Step::DiscId(step) | Step::Toc { discs: step, .. } | Step::Search { discs: step, .. } => {
            let mut search = DiscSearch::new(&album, step);
            search.add(&[0, 1, 2, 3], [named.clone()]).unwrap();
            search.found().map(|(fit, _)| fit)
        }
    };
    let found: Vec<_> = policy
        .steps()
        .map(|step| (step.name(), by(step, &other_name), by(step, &drifted)))
        .collect();
    let misnamed = || Err(Misfit::Album.into());
    assert_eq!(
        found,
        [
            ("file_identifier", misnamed(), Ok(Fit::Near)),
            ("disc_id", misnamed(), Ok(Fit::Near)),
            ("toc", misnamed(), Err(Misfit::Lengths.into())),
            ("search", misnamed(), Err(Misfit::Lengths.into())),
        ]
    );
}

#[test]
fn artist_placeholders_exclude_symbols_and_title_defaults() {
    for name in [
        "★",
        "Track",
        "Untitled",
        "NA",
        "Unknown Album",
        "Unknown Title",
    ] {
        assert!(!is_placeholder_artist(name), "{name}");
    }
    for name in [
        "",
        "Unknown Artist",
        "Various Artists",
        "Traditional",
        "Anonymous",
        "No Artist",
    ] {
        assert!(is_placeholder_artist(name), "{name}");
    }
}
