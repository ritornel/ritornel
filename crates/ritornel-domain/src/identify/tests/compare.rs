//! The files of an album beside the tracks of a release.

use super::*;

/// Three files numbered as their tags have them: the disc and the number.
fn at(places: &[(Option<u32>, Option<u32>)]) -> Album {
    let mut album = files(places.len());
    for (file, (disc, number)) in album.files.iter_mut().zip(places) {
        (file.disc, file.number) = (*disc, *number);
    }
    album
}

fn numbered(count: usize) -> Album {
    let numbers = (1..).take(count).map(|number| (None, Some(number)));
    at(&numbers.collect::<Vec<_>>())
}

fn strict(album: &Album, release: &Candidate) -> Compared {
    let policy = policy("");
    let compared = compare(album, release, policy.limits());
    let expected = fit(album, release, policy.limits()).err();
    assert_eq!(compared.misfit, expected);
    compared
}

/// By the limits of a release that an ID names.
fn named_by_id(album: &Album, release: &Candidate) -> Compared {
    let policy = policy("");
    compare(album, release, file_identifier(&policy).limits())
}

/// Where the files and the tracks of each row are, as `disc.number`.
fn sides(compared: &Compared) -> Vec<(String, String)> {
    let place = |of: Option<(usize, Place)>| {
        of.map_or_else(String::new, |(_, of)| format!("{}.{}", of.disc, of.number))
    };
    let rows = compared.rows.iter();
    rows.map(|row| (place(row.file), place(row.track)))
        .collect()
}

fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
    let texts = of.iter();
    texts
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

#[test]
fn release_that_fits_differs_in_nothing() {
    let compared = strict(&numbered(3), &release(3));
    assert_eq!(compared.misfit, None);
    let expected = pairs(&[("1.1", "1.1"), ("1.2", "1.2"), ("1.3", "1.3")]);
    assert_eq!(sides(&compared), expected);
    for row in &compared.rows {
        assert_eq!((row.length_delta_ms, row.length_differs), (Some(0), false));
        assert!(!row.title_differs);
    }
}

#[test]
fn length_says_which_side_is_longer_and_by_how_much() {
    let album = numbered(3);
    let mut longer = release(3);
    longer.tracks[0].length_ms = length(0).map(|length| length + 3_000);
    longer.tracks[1].length_ms = length(1).map(|length| length - 3_001);
    let compared = strict(&album, &longer);
    let lengths = |of: &Compared| -> Vec<_> {
        let rows = of.rows.iter();
        rows.map(|row| (row.length_delta_ms, row.length_differs))
            .collect()
    };
    let expected = [(Some(-3_000), false), (Some(3_001), true), (Some(0), false)];
    assert_eq!(lengths(&compared), expected);
    assert_eq!(compared.misfit, Some(Misfit::Lengths));
    // By an ID, more is allowed.
    let compared = named_by_id(&album, &longer);
    assert!(compared.rows.iter().all(|row| !row.length_differs));
    assert_eq!(compared.misfit, None);
}

#[test]
fn unknown_length_never_differs() {
    let (mut album, mut other) = (numbered(3), release(3));
    other.tracks[0].length_ms = None;
    other.tracks[1].length_ms = Some(0);
    for unknown in [None, Some(0)] {
        album.files[2].length_ms = unknown;
        let compared = strict(&album, &other);
        assert_eq!(compared.misfit, Some(Misfit::UnknownLength));
        for row in &compared.rows {
            assert_eq!((row.length_delta_ms, row.length_differs), (None, false));
        }
    }
}

#[test]
fn title_differs_by_the_rules_of_the_fit_test() {
    let differs = |ours: &str, theirs: &str| {
        let (mut album, mut other) = (numbered(3), release(3));
        ours.clone_into(&mut album.files[1].title);
        theirs.clone_into(&mut other.tracks[1].title);
        let rows = strict(&album, &other).rows;
        assert!(!rows[0].title_differs && !rows[2].title_differs);
        rows[1].title_differs
    };
    assert!(!differs("RELAY!", "Relay"));
    assert!(!differs("[untitled]", "Untitled"));
    assert!(!differs("", ""));
    assert!(differs("Relay", "Harbour Lights"));
    assert!(differs("Relay", ""));
    assert!(differs("Relay (Instrumental)", "Relay (A Cappella)"));
}

#[test]
fn file_too_many_has_no_track() {
    let compared = strict(&numbered(4), &release(3));
    assert_eq!(compared.misfit, Some(Misfit::TrackCount));
    let last = compared.rows.last().unwrap();
    assert_eq!(
        (last.file.map(|(file, _)| file), last.track),
        (Some(3), None)
    );
    assert!(!last.title_differs && !last.length_differs);
    assert_eq!(last.length_delta_ms, None);
}

/// By its number, a file that is missing moves none of the others.
#[test]
fn track_without_a_file_is_in_its_place() {
    let mut album = numbered(5);
    album.files.remove(2);
    let compared = strict(&album, &release(5));
    let expected = [
        ("1.1", "1.1"),
        ("1.2", "1.2"),
        ("", "1.3"),
        ("1.4", "1.4"),
        ("1.5", "1.5"),
    ];
    assert_eq!(sides(&compared), pairs(&expected));
    assert!(compared.rows.iter().all(|row| !row.title_differs));
}

/// Numbers that go on from another disc's, or that every file has, say nothing.
#[test]
fn files_without_numbers_of_use_are_paired_in_order() {
    for numbers in [[11, 12, 13], [1, 1, 1]] {
        let album = at(&numbers.map(|number| (None, Some(number))));
        let rows = strict(&album, &release(4)).rows;
        let paired: Vec<_> = rows
            .iter()
            .map(|row| (row.file.map(|of| of.0), row.track.map(|of| of.0)))
            .collect();
        let expected = [
            (Some(0), Some(0)),
            (Some(1), Some(1)),
            (Some(2), Some(2)),
            (None, Some(3)),
        ];
        assert_eq!(paired, expected);
    }
}

/// An album of these many tracks, and a file from before the first that is tagged
/// as the first too, at this place among the others.
fn with_second_first(count: u32, place: usize) -> (Album, Candidate) {
    let titles: Vec<_> = (1..=count).map(|nth| format!("Reel {nth}")).collect();
    let (mut album, mut release) = (files(1), release(1));
    let (file, track) = (album.files.remove(0), release.tracks.remove(0));
    for (nth, title) in (1..).zip(titles) {
        let length_ms = length(nth as usize);
        album.files.push(File {
            title: title.clone(),
            number: Some(nth),
            length_ms,
            ..file.clone()
        });
        release.tracks.push(CandidateTrack {
            artists: Vec::new(),
            title,
            length_ms,
            ..track.clone()
        });
    }
    let mut overture = hidden("Tin Overture").0;
    (overture.hidden, overture.number) = (false, Some(1));
    album.files.insert(place, overture);
    (album, release)
}

/// Each track beside its file, and that one file alone.
fn only_one_is_alone(compared: &Compared, place: usize) {
    let alone: Vec<_> = compared
        .rows
        .iter()
        .filter(|of| of.track.is_none())
        .collect();
    assert_eq!(alone.len(), 1);
    assert_eq!(alone[0].file.map(|(file, _)| file), Some(place));
    for row in &compared.rows {
        assert!(!row.title_differs && !row.length_differs, "{row:?}");
        let is_paired = row.file.is_some() && row.track.is_some();
        assert_eq!(row.length_delta_ms, is_paired.then_some(0));
    }
}

#[test]
fn second_file_of_a_number_moves_no_other() {
    for place in [0, 1] {
        let (album, release) = with_second_first(14, place);
        let compared = strict(&album, &release);
        assert_eq!(compared.misfit, Some(Misfit::TrackCount));
        assert_eq!(compared.rows.len(), 15);
        only_one_is_alone(&compared, place);
    }
}

/// The last file is missing, so there are as many files as tracks.
#[test]
fn second_file_of_a_number_moves_none_of_as_many() {
    let (mut album, release) = with_second_first(14, 0);
    album.files.pop();
    let compared = strict(&album, &release);
    assert_eq!(compared.rows.len(), 15);
    let last = compared.rows.last().unwrap();
    assert_eq!((last.file, last.track.map(|of| of.0)), (None, Some(13)));
    only_one_is_alone(&compared, 0);
}

/// Without a title of use, the length says which of them it is.
#[test]
fn second_file_of_a_number_is_told_by_its_length() {
    let (mut album, release) = with_second_first(14, 0);
    for file in &mut album.files {
        file.title.clear();
    }
    let compared = strict(&album, &release);
    let paired = compared.rows.iter().filter(|of| of.track.is_some());
    assert_eq!(
        paired.filter(|of| of.length_delta_ms == Some(0)).count(),
        14
    );
    assert_eq!(compared.rows[0].track, None);
}

/// The second of two files numbered 1 is like no track. By their order it is
/// beside one, by their numbers alone, and as many agree either way.
#[test]
fn files_of_one_number_are_in_order_where_as_many_agree() {
    let mut album = at(&[1, 1, 3].map(|number| (None, Some(number))));
    album.files[1].title = "Tin Overture".to_owned();
    album.files[1].length_ms = length(2).map(|length| length + 20_000);
    let rows = strict(&album, &release(3)).rows;
    let paired = rows.iter().map(|row| {
        let place = |of: Option<(usize, Place)>| of.map(|of| of.0);
        (place(row.file), place(row.track), row.title_differs)
    });
    let expected = [0, 1, 2].map(|of| (Some(of), Some(of), of == 1));
    assert_eq!(paired.collect::<Vec<_>>(), expected);
}

/// Two copies of the first track are as like it as each other.
#[test]
fn first_of_the_files_alike_has_the_track_of_their_number() {
    let (mut album, release) = with_second_first(14, 0);
    album.files[0] = album.files[1].clone();
    only_one_is_alone(&strict(&album, &release), 1);
}

#[test]
fn tracks_are_on_the_disc_of_their_medium() {
    let mut set = release(5);
    let album = at(&[
        (Some(1), Some(1)),
        (Some(1), Some(2)),
        (Some(2), Some(1)),
        (Some(2), Some(2)),
    ]);
    // Without the media, all of them are on the first.
    let flat = strict(&numbered(5), &set);
    assert_eq!(sides(&flat).last().unwrap().1, "1.5");
    // The first disc has a track that no file holds.
    set.media = vec![3, 2];
    let compared = strict(&album, &set);
    let expected = [
        ("1.1", "1.1"),
        ("1.2", "1.2"),
        ("", "1.3"),
        ("2.1", "2.1"),
        ("2.2", "2.2"),
    ];
    assert_eq!(sides(&compared), pairs(&expected));
}

/// A part of a set keeps the place of its medium.
#[test]
fn medium_that_is_not_the_files_leaves_its_place() {
    let mut set = release(5);
    set.media = vec![2, 3];
    let part = set.part(&[1]);
    assert_eq!((part.media.clone(), part.tracks.len()), (vec![0, 3], 3));
    let mut album = files(5);
    album.files.drain(..2);
    let compared = named_by_id(&album, &part);
    let tracks: Vec<_> = sides(&compared)
        .into_iter()
        .map(|(_, track)| track)
        .collect();
    assert_eq!(tracks, ["2.1", "2.2", "2.3"]);
}

#[test]
fn media_that_do_not_add_up_are_not_gone_by() {
    let mut odd = release(3);
    odd.media = vec![1, 1];
    let compared = strict(&numbered(3), &odd);
    assert_eq!(sides(&compared)[2].1, "1.3");
}

fn hidden(title: &str) -> (File, CandidateTrack) {
    let length_ms = Some(33_000);
    let title = title.to_owned();
    let track = CandidateTrack {
        artists: Vec::new(),
        hidden: true,
        title: title.clone(),
        length_ms,
    };
    let file = File {
        title,
        artist: MOSS.to_owned(),
        length_ms,
        hidden: true,
        ..File::default()
    };
    (file, track)
}

#[test]
fn hidden_file_is_beside_the_hidden_track_or_alone() {
    let (file, track) = hidden("Tin Overture");
    let mut album = numbered(3);
    album.files.insert(0, file);
    let bare = release(3);
    let mut listed = bare.clone();
    listed.tracks.insert(0, track);
    for (of, first) in [(&listed, ("1.0", "1.0")), (&bare, ("1.0", ""))] {
        let expected = [first, ("1.1", "1.1"), ("1.2", "1.2"), ("1.3", "1.3")];
        for compared in [strict(&album, of), named_by_id(&album, of)] {
            assert_eq!(sides(&compared), pairs(&expected));
        }
        // An ID excuses the one that is not listed.
        assert_eq!(named_by_id(&album, of).misfit, None);
    }
    // The files need not have it.
    let compared = strict(&numbered(3), &listed);
    assert_eq!(compared.misfit, None);
    assert_eq!(sides(&compared)[0], (String::new(), "1.0".to_owned()));
}

/// As many tracks as files, but the files begin before the first of them.
#[test]
fn hidden_file_moves_no_other() {
    let track = |of: usize| release(4).tracks[of].clone();
    let (file, overture) = hidden("Tin Overture");
    let mut album = numbered(2);
    album.files.insert(0, file);
    let mut other = release(2);
    other.tracks.push(track(3));
    for compared in [strict(&album, &other), named_by_id(&album, &other)] {
        let expected = [("1.0", ""), ("1.1", "1.1"), ("1.2", "1.2"), ("", "1.3")];
        assert_eq!(sides(&compared), pairs(&expected));
        for row in &compared.rows {
            assert!(!row.title_differs && !row.length_differs);
        }
        assert!(compared.misfit.is_some());
    }
    // The release has the hidden track, and the files another at the end.
    let mut listed = release(2);
    listed.tracks.insert(0, overture);
    let compared = strict(&numbered(3), &listed);
    let expected = [("", "1.0"), ("1.1", "1.1"), ("1.2", "1.2"), ("1.3", "")];
    assert_eq!(sides(&compared), pairs(&expected));
}

#[test]
fn hidden_file_is_beside_no_track_of_another_disc() {
    let (mut file, track) = hidden("Tin Overture");
    file.disc = Some(2);
    let mut album = at(&[(Some(1), Some(1)), (Some(2), Some(1))]);
    album.files.insert(1, file);
    let mut set = release(2);
    set.tracks.insert(0, track);
    set.media = vec![2, 1];
    set.title = "Copper Hours".to_owned();
    let expected = [("", "1.0"), ("1.1", "1.1"), ("2.0", ""), ("2.1", "2.1")];
    assert_eq!(sides(&strict(&album, &set)), pairs(&expected));
}

/// Whatever is compared, each file and each track is in one row.
#[test]
fn nothing_is_left_out_or_twice() {
    for count in 0..5 {
        for other in 0..5_usize {
            for media in [vec![], vec![other], vec![1, other.saturating_sub(1)]] {
                let mut release = release(other);
                release.media = media;
                for album in [numbered(count), at(&vec![(Some(2), Some(1)); count])] {
                    let rows = compare(&album, &release, policy("").limits()).rows;
                    let files = rows.iter().filter_map(|row| row.file);
                    let files: Vec<_> = files.map(|(file, _)| file).collect();
                    assert_eq!(files, (0..count).collect::<Vec<_>>());
                    let tracks = rows.iter().filter_map(|row| row.track);
                    let mut tracks: Vec<_> = tracks.map(|(track, _)| track).collect();
                    tracks.sort_unstable();
                    assert_eq!(tracks, (0..other).collect::<Vec<_>>());
                }
            }
        }
    }
}

#[test]
fn pressings_with_one_track_list_are_told() {
    let one = release(3);
    let mut twin = one.clone();
    twin.edition = Some(identifier("tin", "2"));
    twin.country = Some("JP".to_owned());
    twin.tracks[0].title = "LOW SUN".to_owned();
    twin.tracks[1].length_ms = length(1).map(|length| length + 400);
    assert_eq!(one.track_list(), twin.track_list());
    type Change = fn(&mut Candidate);
    let changes: [Change; 4] = [
        |of| of.tracks[1].length_ms = None,
        |of| of.tracks[1].length_ms = length(4),
        |of| of.media = vec![2, 1],
        |of| of.tracks[2].hidden = true,
    ];
    for change in changes {
        let mut other = one.clone();
        change(&mut other);
        assert_ne!(one.track_list(), other.track_list());
    }
}

#[test]
fn discs_are_those_that_the_files_say() {
    let mut set = release(4);
    set.media = vec![2, 0, 2];
    let on = |discs: [u32; 4]| at(&discs.map(|disc| (Some(disc), None)));
    assert!(set.has_discs_of(&on([1, 1, 2, 2])));
    assert!(!set.has_discs_of(&on([1, 1, 1, 1])));
    assert!(!set.has_discs_of(&on([1, 2, 2, 2])));
    // Without a number on each file, or without media, nothing is told.
    assert!(set.has_discs_of(&numbered(4)));
    set.media.clear();
    assert!(set.has_discs_of(&on([1, 1, 1, 1])));
}

/// Files that leave a hidden track out are still told by how many are on each.
#[test]
fn hidden_track_left_out_moves_no_disc() {
    let mut set = release(4);
    set.tracks.insert(0, hidden("Tin Overture").1);
    set.media = vec![3, 2];
    let on = |discs: &[u32]| {
        let places = discs.iter().map(|disc| (Some(*disc), None));
        at(&places.collect::<Vec<_>>())
    };
    assert!(set.has_discs_of(&on(&[1, 1, 2, 2])));
    assert!(!set.has_discs_of(&on(&[1, 2, 2, 2])));
    assert!(set.has_discs_of(&on(&[1, 1, 1, 2, 2])));
    let limits = policy("");
    let split = on(&[1, 2, 2, 2]);
    assert_eq!(fit(&split, &set, limits.limits()), Ok(Fit::Exact));
    let limits = limits.limits_by_numbers();
    assert_eq!(fit(&split, &set, limits), Err(Misfit::Discs));
    assert_eq!(compare(&split, &set, limits).misfit, Some(Misfit::Discs));
    assert_eq!(fit(&on(&[1, 1, 2, 2]), &set, limits), Ok(Fit::Exact));
}
