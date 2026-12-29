//! How well a release fits: exactly, or by the looser test for one that an ID
//! names.

use super::*;

/// What both steps that go by an ID make of a release.
fn by_id_with(settings: &str, album: &Album, candidate: &Candidate) -> Result<Fit, Misfit> {
    let policy = policy(settings);
    let by = |name: &str| {
        let step = policy.steps().find(|step| step.name() == name).unwrap();
        fit(album, candidate, step.limits())
    };
    let found = by("file_identifier");
    assert_eq!(found, by("disc_id"));
    // Only what the strict test refuses is put to the other.
    let strict = by("toc");
    assert_eq!(strict, fit(album, candidate, policy.limits()));
    assert_eq!(strict.is_ok(), found == Ok(Fit::Exact), "{strict:?}");
    found
}

fn by_id(album: &Album, candidate: &Candidate) -> Result<Fit, Misfit> {
    by_id_with("", album, candidate)
}

/// Four files after a hidden one of this length.
fn with_pregap(length_ms: Option<u64>) -> Album {
    let mut album = files(4);
    let hidden = File {
        title: "Tin Overture".to_owned(),
        artist: MOSS.to_owned(),
        length_ms,
        hidden: true,
        ..File::default()
    };
    album.files.insert(0, hidden);
    album
}

fn hidden_track(title: &str, length_ms: Option<u64>) -> CandidateTrack {
    CandidateTrack {
        artists: Vec::new(),
        hidden: true,
        title: title.to_owned(),
        length_ms,
    }
}

#[test]
fn hidden_file_needs_no_track() {
    let album = with_pregap(length(9));
    assert_eq!(by_id(&album, &release(4)), Ok(Fit::Part));
    // Listed with it, as the file is or otherwise.
    for (title, length_ms, expected) in [
        ("Tin Overture", length(9), Fit::Exact),
        ("Tin Overture", length(0), Fit::Near),
        ("Tin Overture", None, Fit::Near),
        // One title in five is another, which is too many to leave it in.
        ("Silence", length(9), Fit::Near),
    ] {
        let mut listed = release(4);
        listed.tracks.insert(0, hidden_track(title, length_ms));
        assert_eq!(by_id(&album, &listed), Ok(expected), "{title}");
    }
}

#[test]
fn numbered_files_still_need_their_tracks() {
    let album = with_pregap(length(9));
    for count in [3, 5] {
        by_id(&album, &release(count)).unwrap_err();
    }
    let mut other = release(4);
    other.tracks[1].length_ms = length(9);
    assert_eq!(by_id(&album, &other), Err(Misfit::Lengths));
    // A file that is numbered is never left out.
    let mut numbered = album.clone();
    numbered.files[0].hidden = false;
    assert_eq!(by_id(&numbered, &release(4)), Err(Misfit::TrackCount));
    // The hidden file's own length is needed, as any file's.
    let unknown = with_pregap(None);
    assert_eq!(by_id(&unknown, &release(4)), Err(Misfit::UnknownLength));
    let mut alone = album;
    alone.files.truncate(1);
    assert_eq!(by_id(&alone, &release(4)), Err(Misfit::TrackCount));
}

/// Rip logs do not list the hidden track, so the disc's files begin after it.
#[test]
fn hidden_file_moves_no_file_of_the_disc() {
    let album = with_pregap(length(9));
    let policy = policy("");
    let mut listed = on_disc(("1", "a", None));
    listed.0.tracks.insert(0, hidden_track("", None));
    listed.0.media = vec![5];
    for (named, files, expected) in [
        (on_disc(("1", "a", None)), [1, 2, 3, 4], Ok(Fit::Part)),
        (listed.clone(), [1, 2, 3, 4], Ok(Fit::Near)),
        (
            on_disc(("1", "a", None)),
            [0, 1, 2, 3],
            Err(Misfit::Discs.into()),
        ),
        (listed, [0, 1, 2, 3], Err(Misfit::Discs.into())),
    ] {
        let mut search = DiscSearch::new(&album, disc_step(&policy));
        search.add(&files, [named]).unwrap();
        assert_eq!(search.found().map(|(fit, _)| fit), expected, "{files:?}");
    }
}

#[test]
fn version_that_only_a_note_says_need_not_be_in_the_files() {
    let live = "Tin Weather (Live)";
    for (ours, theirs, album_title, notes, expected) in [
        (WEATHER, WEATHER, None, &["Live"][..], Ok(Fit::Near)),
        (WEATHER, WEATHER, None, &["Demo", "Remix"], Ok(Fit::Near)),
        (live, WEATHER, None, &["Live", "Remix"], Ok(Fit::Near)),
        (live, live, None, &["Live"], Ok(Fit::Exact)),
        // What a title says, on either side, is no note.
        (WEATHER, live, None, &["Live"], Err(Misfit::Version)),
        (WEATHER, WEATHER, Some(live), &[], Err(Misfit::Version)),
        (live, WEATHER, None, &[], Err(Misfit::Version)),
        (live, WEATHER, None, &["Demo"], Err(Misfit::Version)),
        (
            WEATHER,
            "Tin Weather (Acoustic)",
            None,
            &[],
            Err(Misfit::Version),
        ),
    ] {
        let mut album = files(4);
        album.names = texts(&[ours]);
        let mut candidate = release(4);
        candidate.title = theirs.to_owned();
        candidate.album_title = album_title.map(str::to_owned);
        candidate.version_notes = texts(notes);
        let found = by_id(&album, &candidate);
        assert_eq!(found, expected, "{ours} / {theirs} {notes:?}");
    }
}

/// A live record has the studio record's titles, and only lengths tell them
/// apart.
#[test]
fn version_note_counts_when_a_length_is_unknown() {
    let mut candidate = release(4);
    candidate.version_notes = texts(&["Live"]);
    for unknown in [None, Some(0)] {
        candidate.tracks[2].length_ms = unknown;
        assert_eq!(by_id(&files(4), &candidate), Err(Misfit::Version));
    }
    // Where the files say it too there is nothing to tell apart.
    let mut live = files(4);
    live.names = texts(&["Tin Weather (Live)"]);
    assert_eq!(by_id(&live, &candidate), Ok(Fit::Near));
}

/// Which release it is, is no classification of the album.
#[test]
fn version_that_a_release_says_of_itself_has_to_be_in_the_files() {
    let mut candidate = release(4);
    candidate.disambiguation = Some("acoustic re-recording".to_owned());
    assert_eq!(by_id(&files(4), &candidate), Err(Misfit::Version));
    candidate.version_notes = texts(&["Acoustic"]);
    assert_eq!(by_id(&files(4), &candidate), Err(Misfit::Version));
    let mut acoustic = files(4);
    acoustic.names = texts(&["Tin Weather (Acoustic)"]);
    assert_eq!(by_id(&acoustic, &candidate), Ok(Fit::Exact));
    // What names no version tells nothing.
    candidate.version_notes.clear();
    candidate.disambiguation = Some("red box".to_owned());
    assert_eq!(by_id(&files(4), &candidate), Ok(Fit::Exact));
}

#[test]
fn version_of_a_title_counts_whatever_is_excused() {
    for named in ["Tin Weather (Instrumental)", "Tin Weather (A Cappella)"] {
        let mut candidate = release(4);
        candidate.title = named.to_owned();
        assert_eq!(by_id(&files(4), &candidate), Err(Misfit::Version));
        candidate.tracks[1].length_ms = None;
        assert_eq!(by_id(&files(4), &candidate), Err(Misfit::Version));
        let mut album = files(4);
        album.names = texts(&[named]);
        assert_eq!(by_id(&album, &candidate), Ok(Fit::Near));
    }
}

/// A live record often ends with a longer last track, which is then what tells.
#[test]
fn version_note_counts_when_the_last_length_is_free() {
    let mut candidate = release(4);
    candidate.version_notes = texts(&["Live"]);
    let longer = longer(3, 300_000);
    assert_eq!(by_id(&longer, &candidate), Err(Misfit::Version));
    let mut live = longer;
    live.names = texts(&["Tin Weather (Live)"]);
    assert_eq!(by_id(&live, &candidate), Ok(Fit::Near));
}

/// The titles of a live take and of the song are alike, or one is part of the
/// other.
#[test]
fn version_of_a_track_is_another_title() {
    type Lengths = fn(&mut Candidate);
    let unknown: Lengths = |of| of.tracks.iter_mut().for_each(|of| of.length_ms = None);
    let last_free: Lengths = |of| of.tracks[3].length_ms = length(9);
    for version in ["Live", "Acoustic", "Demo", "Remix", "Instrumental"] {
        for lengths in [unknown, last_free] {
            let (mut plain, mut marked) = (release(4), release(4));
            let mut album = files(4);
            for (track, file) in marked.tracks.iter_mut().zip(&mut album.files) {
                track.title = format!("{} ({version})", track.title);
                file.title.clone_from(&track.title);
            }
            lengths(&mut plain);
            lengths(&mut marked);
            assert_eq!(by_id(&files(4), &marked), Err(Misfit::Titles), "{version}");
            assert_eq!(by_id(&album, &plain), Err(Misfit::Titles), "{version}");
            assert_eq!(by_id(&album, &marked), Ok(Fit::Near), "{version}");
            // The album may say it for all its tracks, on either side.
            let mut titled = files(4);
            titled.names = texts(&[&format!("Tin Weather ({version})")]);
            marked.version_notes = texts(&[version]);
            assert_eq!(by_id(&titled, &marked), Ok(Fit::Near), "{version}");
            album.names.clone_from(&titled.names);
            plain.version_notes = texts(&[version]);
            assert_eq!(by_id(&album, &plain), Ok(Fit::Near), "{version}");
        }
    }
    // Where every length agrees, a tagger only left it out.
    let mut marked = release(4);
    for track in &mut marked.tracks {
        track.title.push_str(" (Live)");
    }
    assert_eq!(by_id(&files(4), &marked), Ok(Fit::Exact));
    marked.version_notes = texts(&["Live"]);
    assert_eq!(by_id(&files(4), &marked), Ok(Fit::Near));
    // It is not enough that an ID excuses how far off they are.
    for track in &mut marked.tracks {
        track.length_ms = track.length_ms.map(|length| length + 3_001);
    }
    assert_eq!(by_id(&files(4), &marked), Err(Misfit::Titles));
}

/// An instrumental and an a cappella are both as long as their song.
#[test]
fn versions_that_differ_are_two_tracks_of_one_length() {
    let long = "Lanterns Over The Harbour In The Last Hour Before Sunrise";
    let sides = |ours: &str, theirs: &str| {
        let (mut album, mut candidate) = (files(2), release(2));
        album.files[0].title = "Prologue".to_owned();
        candidate.tracks[0].title = "Prologue".to_owned();
        album.files[1].title = format!("{long}{ours}");
        candidate.tracks[1].title = format!("{long}{theirs}");
        album.files[1].length_ms = Some(140_000);
        candidate.tracks[1].length_ms = Some(140_000);
        (album, candidate)
    };
    for (ours, theirs, expected) in [
        (" (Instrumental)", " (A Cappella)", Err(Misfit::Titles)),
        (" (A Cappella)", " (Instrumental)", Err(Misfit::Titles)),
        // One side only leaves it out, or a part of it.
        (" (Instrumental)", "", Ok(())),
        ("", " (A Cappella)", Ok(())),
        (" (Live)", " (Live Acoustic)", Ok(())),
    ] {
        let (album, mut candidate) = sides(ours, theirs);
        let fits = |tier| expected.map(|()| tier);
        let found = by_id(&album, &candidate);
        assert_eq!(found, fits(Fit::Exact), "{ours} / {theirs}");
        candidate.tracks[0].length_ms = None;
        let found = by_id(&album, &candidate);
        assert_eq!(found, fits(Fit::Near), "{ours} / {theirs}");
    }
}

#[test]
fn same_placeholders_match_in_their_places() {
    for (ours, theirs, expected) in [
        ("[untitled]", "[untitled]", Ok(Fit::Near)),
        ("Untitled", "[Untitled]", Ok(Fit::Near)),
        ("Track 0#", "Track #", Ok(Fit::Near)),
        ("0# Track", "# Track", Ok(Fit::Near)),
        ("Untitled #", "Untitled", Err(Misfit::Titles)),
        ("Track 0", "Track", Err(Misfit::Titles)),
        ("Track 00", "Track 0", Ok(Fit::Near)),
        ("Track #", "Untitled #", Err(Misfit::Titles)),
        ("Track #", "Track 1#", Err(Misfit::Titles)),
        // No title at all is not even a placeholder.
        ("", "", Err(Misfit::Titles)),
        ("Track #", "", Err(Misfit::Titles)),
    ] {
        let (mut album, mut candidate) = (files(4), release(4));
        let tracks = album.files.iter_mut().zip(&mut candidate.tracks);
        for (number, (file, track)) in (1..).zip(tracks) {
            let numbered = |title: &str| title.replace('#', &format!("{number}"));
            (file.title, track.title) = (numbered(ours), numbered(theirs));
        }
        let found = by_id(&album, &candidate);
        assert_eq!(found, expected, "{ours} / {theirs}");
    }
}

/// Two unnamed tracks are not one for being next to each other.
#[test]
fn placeholder_in_another_place_matches_nothing() {
    let (mut album, mut candidate) = (files(4), release(4));
    for of in &mut album.files {
        of.length_ms = length(0);
    }
    for of in &mut candidate.tracks {
        of.length_ms = length(0);
    }
    album.files[1].title = "Untitled".to_owned();
    candidate.tracks[1].title = "Untitled".to_owned();
    assert_eq!(by_id(&album, &candidate), Ok(Fit::Near));
    candidate.tracks.swap(1, 2);
    assert_eq!(by_id(&album, &candidate), Err(Misfit::Titles));
}

#[test]
fn unknown_length_of_a_track_is_passed_over() {
    let mut candidate = release(4);
    candidate.tracks[2].length_ms = None;
    assert_eq!(by_id(&files(4), &candidate), Ok(Fit::Near));
    // The others count as ever.
    candidate.tracks[0].length_ms = length(9);
    assert_eq!(by_id(&files(4), &candidate), Err(Misfit::Lengths));
    for track in &mut candidate.tracks {
        track.length_ms = None;
    }
    assert_eq!(by_id(&files(4), &candidate), Ok(Fit::Near));
    // What tells them apart then is all else.
    candidate.tracks[0].title = "Copper Hours".to_owned();
    assert_eq!(by_id(&files(4), &candidate), Err(Misfit::Titles));
    assert_eq!(by_id(&files(3), &candidate), Err(Misfit::TrackCount));
    let mut album = files(4);
    album.files[2].length_ms = None;
    assert_eq!(by_id(&album, &release(4)), Err(Misfit::UnknownLength));
}

/// Four files, of which this one is so much longer than its track.
fn longer(place: usize, by_ms: u64) -> Album {
    let mut album = files(4);
    album.files[place].length_ms = length(place).map(|of| of + by_ms);
    album
}

#[test]
fn lengths_may_drift_further() {
    for (by_ms, expected) in [
        (3_000, Ok(Fit::Exact)),
        (3_001, Ok(Fit::Near)),
        (8_000, Ok(Fit::Near)),
        (8_001, Err(Misfit::Lengths)),
    ] {
        assert_eq!(by_id(&longer(1, by_ms), &release(4)), expected, "{by_ms}");
    }
    let stricter = "fit.named.length_tolerance_ms = 5000";
    let found = by_id_with(stricter, &longer(1, 5_001), &release(4));
    assert_eq!(found, Err(Misfit::Lengths));
    // It never asks for more than the strict test does.
    let wide = "fit.length_tolerance_ms = 20000";
    let mut noted = release(4);
    noted.version_notes = texts(&["Live"]);
    let found = by_id_with(wide, &longer(1, 20_000), &noted);
    assert_eq!(found, Ok(Fit::Near));
}

#[test]
fn last_track_may_be_of_any_length() {
    let (minutes, four) = (600_000, release(4));
    assert_eq!(by_id(&longer(3, minutes), &four), Ok(Fit::Near));
    assert_eq!(by_id(&longer(2, minutes), &four), Err(Misfit::Lengths));
    let all = "fit.named.free_last_length_from = 5";
    let found = by_id_with(all, &longer(3, minutes), &four);
    assert_eq!(found, Err(Misfit::Lengths));
    // One or two tracks tell too little without it.
    for count in 1..=3 {
        let mut album = longer(count - 1, minutes);
        album.files.truncate(count);
        let expected = match count {
            3 => Ok(Fit::Near),
            _ => Err(Misfit::Lengths),
        };
        assert_eq!(by_id(&album, &release(count)), expected, "{count}");
    }
}

/// The names and the count are no looser for an ID.
#[test]
fn id_excuses_no_other_name() {
    type Change = fn(&mut Candidate);
    let changes: [(Change, Misfit); 4] = [
        (|of| of.title = "Copper Hours".to_owned(), Misfit::Album),
        (|of| of.artists = texts(&["Fern Depot"]), Misfit::Artist),
        (
            |of| of.tracks[0].title = "Copper Hours".to_owned(),
            Misfit::Titles,
        ),
        (|of| of.tracks.push(extra(9)), Misfit::TrackCount),
    ];
    for (change, expected) in changes {
        let mut candidate = release(4);
        change(&mut candidate);
        assert_eq!(by_id(&files(4), &candidate), Err(expected));
    }
}

/// The release of four tracks under this identifier, one of them further off
/// than fits exactly.
fn drifted(scheme: &str, value: &str) -> Candidate {
    let mut near = named(scheme, value, 4);
    near.tracks[1].length_ms = length(1).map(|length| length + 5_000);
    near
}

#[test]
fn only_the_best_fit_of_a_step_counts() {
    let near = |value| drifted("tin", value);
    let both = [near("1"), named("tin", "2", 4)];
    assert_eq!(found(&both), Ok("tin:2".to_owned()));
    assert_eq!(found(&both[..1]), Ok("tin:1".to_owned()));
    // Those that fit alike are a tie, whatever fits less well.
    let two = [near("1"), named("tin", "2", 4), named("tin", "3", 4)];
    assert_eq!(tied(found(&two)), ["2", "3"]);
    assert_eq!(tied(found(&[near("1"), near("2")])), ["1", "2"]);
    // Also where a later scheme names it.
    let later = [near("1"), named("fern", "9", 4)];
    assert_eq!(found(&later), Ok("fern:9".to_owned()));
    assert_eq!(
        found(&[near("1"), drifted("fern", "9")]),
        Ok("tin:1".to_owned())
    );
}

#[test]
fn ranks_are_by_fit_then_nearness_then_year_then_id() {
    let of = |value: &str, year| Candidate {
        year,
        ..named("tin", value, 4)
    };
    let expected = [
        (Ok(Fit::Exact), of("9", None)),
        (Ok(Fit::Near), of("8", Some(1987))),
        (Ok(Fit::Near), of("5", Some(1991))),
        (Ok(Fit::Near), of("6", Some(1991))),
        (Ok(Fit::Near), of("4", None)),
        (Ok(Fit::Part), of("1", Some(1950))),
        (Err(Misfit::Version), of("7", None)),
        (Err(Misfit::Lengths), of("3", Some(1950))),
        (Err(Misfit::TrackCount), of("2", Some(1950))),
    ];
    let mut all = expected.clone();
    all.reverse();
    all.sort_by(|(a, one), (b, other)| rank(*a, one).cmp(&rank(*b, other)));
    assert_eq!(all, expected);
}

#[test]
fn tie_lists_the_earliest_first() {
    let of = |value, year| Candidate {
        year: Some(year),
        ..named("tin", value, 4)
    };
    let all = [of("1", 1991), of("2", 1987)];
    assert_eq!(tied(found(&all)), ["2", "1"]);
}

fn disc_step(policy: &Policy) -> Discs<'_> {
    let found = policy.steps().find_map(|step| match step {
        Step::DiscId(step) => Some(step),
        _ => None,
    });
    found.unwrap()
}

/// "Tin Weather" with these numbers of tracks on its media, of which those from
/// the place `ours` are the four files and the rest are none. These media are
/// the disc.
fn set((value, album): (&str, &str), media: &[usize], ours: usize, is_disc: &[usize]) -> Named {
    let (mut told, _) = on_disc((value, album, None));
    let own = std::mem::take(&mut told.tracks);
    let others = |count: usize| (0..count).map(|place| extra(20 + place));
    let after = media.iter().sum::<usize>() - ours - own.len();
    told.tracks = others(ours).chain(own).chain(others(after)).collect();
    told.media = media.to_vec();
    (told, Some(is_disc.to_vec()))
}

/// How well what these discs find fits four files, and the release.
fn part_by(discs: &[(&[usize], &[Named])]) -> Result<(Fit, Candidate), Unmatched> {
    let (policy, album) = (policy(""), files(4));
    let mut search = DiscSearch::new(&album, disc_step(&policy));
    for (files, releases) in discs {
        search.add(files, releases.to_vec()).unwrap();
    }
    let found = search.found();
    // What is stored fits the same files again, which are asked nothing else.
    if let Ok((_, release)) = &found {
        fit(&album, release, disc_step(&policy).limits()).unwrap();
    }
    found
}

const ALL: &[usize] = &[0, 1, 2, 3];

#[test]
fn one_medium_of_a_set_is_a_part_of_it() {
    for (media, ours, disc) in [(&[4, 3][..], 0, 0), (&[3, 4], 3, 1), (&[2, 0, 4, 1], 2, 2)] {
        let named = set(("1", "a"), media, ours, &[disc]);
        let (fit, found) = part_by(&[(ALL, &[named])]).unwrap();
        assert_eq!(fit, Fit::Part, "{media:?}");
        // Without the other media.
        assert_eq!(found.tracks, release(4).tracks, "{media:?}");
        // Which has all its tracks still, whatever is compared again.
        let all = media.iter().sum::<usize>();
        assert_eq!(found.summary().track_count, all, "{media:?}");
    }
}

#[test]
fn medium_that_is_not_the_files_is_no_part() {
    // The ID names a medium of the right size, but its tracks are different.
    let other = set(("1", "a"), &[4, 4], 0, &[1]);
    assert_eq!(part_by(&[(ALL, &[other])]), Err(Misfit::Lengths.into()));
    for is_disc in [&[][..], &[7]] {
        let named = set(("1", "a"), &[4, 4], 0, is_disc);
        let found = part_by(&[(ALL, &[named])]);
        assert_eq!(found, Err(Misfit::TrackCount.into()), "{is_disc:?}");
    }
    let mut other = set(("1", "a"), &[4, 3], 0, &[0]);
    other.0.title = "Copper Hours".to_owned();
    let found = part_by(&[(ALL, &[other])]);
    assert_eq!(found, Err(Misfit::Album.into()));
    let mut renamed = set(("1", "a"), &[4, 3], 0, &[0]);
    renamed.0.tracks[1].title = "Signal Lantern".to_owned();
    assert_eq!(part_by(&[(ALL, &[renamed])]), Err(Misfit::Titles.into()));
    // A table of contents names no medium.
    let (told, _) = set(("1", "a"), &[4, 3], 0, &[0]);
    let found = part_by(&[(ALL, &[(told, None)])]);
    assert_eq!(found, Err(Misfit::TrackCount.into()));
}

#[test]
fn missing_disc_keeps_track_count_when_any_named_medium_fits() {
    for media in [[0, 1], [1, 0]] {
        let named = |places: &[usize]| set(("1", "a"), &[2, 2, 3], 0, places);
        // One ID can name both media, or two layouts can name one each.
        let together = [named(&media)];
        let apart = media.map(|place| named(&[place]));
        for releases in [&together[..], &apart[..]] {
            let found = part_by(&[(&[0, 1], releases), (&[2, 3], &[])]);
            assert_eq!(found, Err(Misfit::TrackCount.into()), "{media:?}");
        }
    }
}

#[test]
fn discs_of_a_part_hold_every_file_in_order() {
    let (first, second): (&[usize], &[usize]) = (&[0, 1], &[2, 3]);
    let on = |media: &[usize], ours, disc| [set(("1", "a"), media, ours, &[disc])];
    let (one, two) = (on(&[2, 2, 3], 0, 0), on(&[2, 2, 3], 0, 1));
    let (fit, found) = part_by(&[(first, &one), (second, &two)]).unwrap();
    assert_eq!((fit, found.tracks), (Fit::Part, release(4).tracks));
    // With a medium between them that is none of the files'.
    let mut apart = [on(&[2, 3, 2], 0, 0), on(&[2, 3, 2], 0, 2)];
    for [(told, _)] in &mut apart {
        let own = release(4).tracks;
        let others = (0..3).map(|place| extra(20 + place));
        let tracks = own[..2].iter().cloned().chain(others);
        told.tracks = tracks.chain(own[2..].iter().cloned()).collect();
    }
    let (fit, _) = part_by(&[(first, &apart[0]), (second, &apart[1])]).unwrap();
    assert_eq!(fit, Fit::Part);
    let misfit = Err(Misfit::TrackCount.into());
    // Two files are on no known disc.
    assert_eq!(part_by(&[(first, &one)]), misfit);
    // Nor is the second disc known.
    assert_eq!(part_by(&[(first, &one), (second, &[])]), misfit);
    // If its ID names the first medium again, the lengths disagree.
    let repeated = part_by(&[(first, &one), (second, &one)]);
    assert_eq!(repeated, Err(Misfit::Lengths.into()));
}

/// Six files that only their numbers tell apart, of two discs that take turns.
/// Each fits a medium alone, and all fit the release, but not where they are.
#[test]
fn discs_that_take_turns_are_no_part() {
    let numbered = |place: usize| {
        (
            format!("Movement {}", place + 1),
            180_000 + 1_000 * place as u64,
        )
    };
    let mut album = files(6);
    for (place, file) in album.files.iter_mut().enumerate() {
        let (title, length_ms) = numbered(place);
        (file.title, file.length_ms) = (title, Some(length_ms));
    }
    let (first, second) = ([0, 3, 5], [1, 2, 4]);
    for bonus in [0, 2] {
        let (mut told, _) = on_disc(("1", "a", None));
        let tracks = first.iter().chain(&second).map(|place| {
            let (title, length_ms) = numbered(*place);
            CandidateTrack {
                artists: Vec::new(),
                hidden: false,
                title,
                length_ms: Some(length_ms),
            }
        });
        told.tracks = tracks.chain((0..bonus).map(extra)).collect();
        told.media = if bonus == 0 {
            vec![3, 3]
        } else {
            vec![3, 3, bonus]
        };
        let policy = policy("");
        let mut search = DiscSearch::new(&album, disc_step(&policy));
        for (medium, files) in [first, second].iter().enumerate() {
            search
                .add(files, [(told.clone(), Some(vec![medium]))])
                .unwrap();
        }
        search.found().unwrap_err();
    }
}

/// One ID may be of several media, and which it is shows with the others.
#[test]
fn disc_may_be_another_medium_of_its_id() {
    let mut told = on_disc(("1", "a", None)).0;
    let own = release(6).tracks;
    // The first medium ends with silence, which only the last track may.
    let mut longer = own[..3].to_vec();
    longer[2].length_ms = length(9);
    told.tracks = [&longer, &own[..3], &own[3..]].concat();
    told.media = vec![3, 3, 3];
    let (policy, album) = (policy(""), files(6));
    let mut search = DiscSearch::new(&album, disc_step(&policy));
    search
        .add(&[0, 1, 2], [(told.clone(), Some(vec![0, 1]))])
        .unwrap();
    search.add(&[3, 4, 5], [(told, Some(vec![2]))]).unwrap();
    let (fit, found) = search.found().unwrap();
    assert_eq!((fit, found.tracks), (Fit::Part, own));
}

/// Whoever adds the releases, as lengths alone never say which medium it is.
#[test]
fn contents_find_no_part() {
    let (policy, album) = (policy(""), files(4));
    let found = policy.steps().find_map(|step| match step {
        Step::Toc { discs, .. } => Some(discs),
        _ => None,
    });
    let mut search = DiscSearch::new(&album, found.unwrap());
    search
        .add(ALL, [set(("1", "a"), &[4, 3], 0, &[0])])
        .unwrap();
    assert_eq!(search.found(), Err(Misfit::TrackCount.into()));
    assert!(!search.is_open());
}

/// The disc that is not known yet may be the rest of the files.
#[test]
fn search_is_open_while_the_discs_are_media() {
    let (policy, album) = (policy(""), files(4));
    let on = |disc| [set(("1", "a"), &[2, 2, 3], 0, &[disc])];
    let mut search = DiscSearch::new(&album, disc_step(&policy));
    assert!(!search.is_open());
    search.add(&[0, 1], on(0)).unwrap();
    assert_eq!(search.found(), Err(Misfit::TrackCount.into()));
    assert!(search.is_open());
    search.add(&[2, 3], on(2)).unwrap();
    assert!(!search.is_open());
    // Nor is it when no medium is left for another disc.
    let mut last = [set(("1", "a"), &[3, 2, 0], 0, &[1])];
    last[0].0.tracks.splice(3.., release(2).tracks);
    let mut search = DiscSearch::new(&album, disc_step(&policy));
    search.add(&[0, 1], last).unwrap();
    assert!(!search.is_open());
}

#[test]
fn whole_release_goes_before_a_part_of_another() {
    let part = set(("1", "a"), &[4, 3], 0, &[0]);
    let mut near = on_disc(("2", "b", None));
    near.0.tracks[1].length_ms = length(1).map(|length| length + 5_000);
    let exact = on_disc(("3", "c", None));
    let best = |releases: &[Named]| {
        let (fit, found) = part_by(&[(ALL, releases)]).unwrap();
        (fit, found.edition.unwrap().value)
    };
    let all = [part, near, exact];
    assert_eq!(best(&all), (Fit::Exact, "3".to_owned()));
    assert_eq!(best(&all[..2]), (Fit::Near, "2".to_owned()));
    assert_eq!(best(&all[..1]), (Fit::Part, "1".to_owned()));
    // Parts of two albums are a tie as any others are.
    let two = [all[0].clone(), set(("4", "d"), &[1, 4], 1, &[1])];
    assert_eq!(tied(part_by(&[(ALL, &two)])), ["1", "4"]);
}

#[test]
fn text_guards_check_each_position_even_above_the_title_threshold() {
    let policy = policy("");
    let mut album = files(10);
    let safe = |album: &Album, of: &Candidate| {
        of.text_conflict(album, &[], &[], policy.limits()).is_none()
    };
    for marker in ["-JP ver.-", "(Clean)", "(Re-recorded)", "(Live)", "(Remix)"] {
        let mut of = release(10);
        of.tracks[2].title.push_str(marker);
        assert_eq!(fit(&album, &of, policy.limits()), Ok(Fit::Exact));
        assert!(!safe(&album, &of), "{marker}");
        album.files[2].title.clone_from(&of.tracks[2].title);
        assert!(safe(&album, &of), "{marker}");
        album.files[2].title = "Harbour (Instrumental)".to_owned();
        assert!(!safe(&album, &of));
        assert!(!of.relaxed_names(&album, policy.limits()));
        album.files[2].title = "Harbour".to_owned();
    }
}

#[test]
fn various_artists_need_nine_of_ten_matching_credits() {
    let mut album = files(10);
    album.artists = texts(&["Various Artists"]);
    let mut of = release(10);
    of.artists.clone_from(&album.artists);
    for (i, (file, track)) in album.files.iter_mut().zip(&mut of.tracks).enumerate() {
        file.artist = format!("Lantern Choir {i}");
        track.artists = vec![file.artist.clone()];
    }
    let policy = policy("");
    of.tracks[0].artists.clear();
    assert!(
        of.text_conflict(&album, &[], &[], policy.limits())
            .is_none()
    );
    of.tracks[1].artists = texts(&["Vane"]);
    assert!(
        of.text_conflict(&album, &[], &[], policy.limits())
            .is_some()
    );
}

#[test]
fn classical_guard_keeps_players_who_also_have_track_credits() {
    let mut album = files(4);
    let mut of = release(4);
    let policy = policy("");
    let safe = |a: &Album, c: &Candidate, people: &[String]| {
        c.text_conflict(a, people, &[], policy.limits()).is_none()
    };
    album.files[0].title = "Op. 14: I. Allegro".to_owned();
    assert!(safe(&album, &of, &[]));
    album.files[1].title = "II. Andante".to_owned();
    of.artist = format!("{MOSS} & Ida Lute & Harbour Strings");
    of.artists = texts(&[MOSS, "Ida Lute", "Harbour Strings"]);
    for track in &mut of.tracks {
        track.artists.clone_from(&of.artists);
    }
    assert!(!safe(&album, &of, &[]));
    assert!(safe(&album, &of, &texts(&["Ida Lute"])));
    assert!(!safe(&album, &of, &texts(&["Other Player"])));
    for field in 0..3 {
        let mut named = album.clone();
        match field {
            0 => named.artists.push("Harbour Strings".to_owned()),
            1 => named.files[1].artist = "Ida Lute".to_owned(),
            _ => named.names.push("Tin Weather (Harbour Strings)".to_owned()),
        }
        assert!(safe(&named, &of, &[]));
    }
    // A second composer is not a soloist just because the first is named too.
    of.composers = texts(&[MOSS, "Ida Lute"]);
    album.files[0].artist = "Ida Lute".to_owned();
    assert!(!safe(&album, &of, &[]));
    album.artists = texts(&["Harbour Strings"]);
    assert!(safe(&album, &of, &[]));
}

#[test]
fn length_waiver_needs_two_votes_including_a_package_credit() {
    let policy = policy("");
    let mut a = files(4);
    let mut c = release(4);
    c.title = "Other Light".to_owned();
    assert!(c.relaxed_names(&a, policy.limits()));
    a.artists.clear();
    assert!(!c.relaxed_names(&a, policy.limits()));
    a.artists = texts(&["Various Artists"]);
    c.artists.clone_from(&a.artists);
    assert!(!c.relaxed_names(&a, policy.limits()));
    c.title = WEATHER.to_owned();
    assert!(c.relaxed_names(&a, policy.limits()));
    c.artists = texts(&["Other Choir"]);
    c.tracks[0].title = "Another Track".to_owned();
    assert!(!c.relaxed_names(&a, policy.limits()));
}

#[test]
fn composer_spellings_never_supply_the_missing_performer() {
    let policy = policy("");
    for (credit, tag) in [
        ("Ludo van Bergholt", "Bergholt, Ludo van"),
        ("Orla Finch", "Finch"),
        ("Finch", "Orla Finch"),
        ("Ida Lute", "I. Lute"),
        ("I. Lute", "Ida Lute"),
    ] {
        let mut album = files(4);
        let mut of = release(4);
        let writers = texts(&[tag]);
        album.artists = texts(&[credit]);
        of.artists = texts(&[credit, "Harbour Strings"]);
        of.artist = of.artists.join(" & ");
        for (file, track) in album.files.iter_mut().zip(&mut of.tracks) {
            file.title = format!("Op. 12: {}", file.title);
            file.artist = credit.to_owned();
            track.title.clone_from(&file.title);
            track.artists.clone_from(&of.artists);
        }
        let safe = |album: &Album| {
            of.text_conflict(album, &[], &writers, policy.limits())
                .is_none()
        };
        assert!(!safe(&album), "{credit}, {tag}");
        album.artists.push("Harbour Strings".to_owned());
        assert!(safe(&album), "{credit}, {tag}");
    }
}

#[test]
fn ensemble_can_share_a_composer_surname() {
    let policy = policy("");
    let mut album = files(4);
    let mut of = release(4);
    album.files[0].title = "I. Allegro".to_owned();
    album.files[1].title = "II. Largo".to_owned();
    of.artists = texts(&["Lute", "Lute Harbour Orchestra"]);
    of.artist = of.artists.join(" & ");
    let writers = texts(&["Lute"]);
    album.artists = writers.clone();
    assert!(
        of.text_conflict(&album, &[], &writers, policy.limits())
            .is_some()
    );
    album.artists.push("Lute Harbour Orchestra".to_owned());
    assert!(
        of.text_conflict(&album, &[], &writers, policy.limits())
            .is_none()
    );
}

#[test]
fn second_composer_on_one_track_is_not_a_performer() {
    let policy = policy("");
    let mut album = files(4);
    let mut of = release(4);
    album.files[0].title = "I. Allegro".to_owned();
    album.files[1].title = "II. Largo".to_owned();
    album.files[3].artist = "Orla Finch".to_owned();
    of.tracks[3].artists = texts(&["Orla Finch"]);
    assert!(
        of.text_conflict(&album, &[], &texts(&[MOSS]), policy.limits())
            .is_some()
    );
    // A shared first name alone does not make a credited player the writer.
    of.artists.push("Orla Gale".to_owned());
    album.artists.push("Orla Gale".to_owned());
    assert!(
        of.text_conflict(&album, &[], &texts(&[MOSS, "Orla Finch"]), policy.limits())
            .is_none()
    );
}

#[test]
fn various_credits_follow_paired_hidden_tracks() {
    let policy = policy("");
    let mut album = files(4);
    album.artists = texts(&["Various Artists"]);
    let mut of = release(4);
    of.artists.clone_from(&album.artists);
    for (track, file) in of.tracks.iter_mut().zip(&album.files) {
        track.artists = vec![file.artist.clone()];
    }
    of.tracks[0].hidden = true;
    album.files[0].hidden = true;
    assert!(
        of.text_conflict(&album, &[], &[], policy.limits())
            .is_none()
    );
    of.tracks[0].artists.clear();
    assert!(
        of.text_conflict(&album, &[], &[], policy.limits())
            .is_some()
    );
    album.files.remove(0);
    assert!(
        of.text_conflict(&album, &[], &[], policy.limits())
            .is_none()
    );
}
