use super::*;

fn reason(album: &Album, of: &Candidate) -> Option<&'static str> {
    of.difference(album, &[], &[], policy("").limits_by_numbers())
        .map(|(_, why)| why)
}

#[test]
fn one_name_can_differ_but_two_cannot() {
    let album = files(5);
    let mut of = release(5);
    of.title = "Static Fields".into();
    assert_eq!(reason(&album, &of), Some("album"));
    of.artists = texts(&["Fern Depot"]);
    assert_eq!(reason(&album, &of), None);
    of.title = WEATHER.into();
    assert_eq!(reason(&album, &of), Some("artist"));
    of.artists = texts(&[MOSS]);
    of.tracks[0].title = "Rime".into();
    assert_eq!(reason(&album, &of), Some("titles"));
    of.tracks[1].length_ms = None;
    assert_eq!(reason(&album, &of), None);
}

#[test]
fn length_limits_include_the_boundary() {
    let album = files(4);
    let mut of = release(4);
    of.tracks[3].length_ms = None;
    assert_eq!(reason(&album, &of), Some("unknown_length"));
    of.tracks[0].length_ms = Some(123_001);
    assert_eq!(reason(&album, &of), None);
    of.tracks[0].length_ms = Some(123_000);
    of.tracks[3].length_ms = Some(150_000);
    assert_eq!(reason(&album, &of), Some("lengths"));
    of.tracks[3].length_ms = Some(149_999);
    assert_eq!(reason(&album, &of), None);
    of.tracks[3].length_ms = Some(150_000);
    of.tracks[0].length_ms = Some(123_001);
    assert_eq!(reason(&album, &of), None);
}

#[test]
fn length_slack_requires_ninety_five_percent_of_titles() {
    let mut album = files(10);
    album.files.extend(files(10).files);
    let mut of = release(10);
    of.tracks.extend(release(10).tracks);
    of.tracks[4].length_ms = Some(210_000);
    of.tracks[1].title = "Embers".into();
    assert_eq!(reason(&album, &of), Some("lengths"));
    of.tracks[2].title = "East Night".into();
    assert_eq!(reason(&album, &of), None);
}

#[test]
fn only_group_classification_can_differ() {
    let mut of = release(4);
    of.version_notes = texts(&["Live"]);
    assert_eq!(reason(&files(4), &of), Some("album_type"));
    of.disambiguation = Some("Live".into());
    assert_eq!(reason(&files(4), &of), None);
    of.disambiguation = None;
    of.tracks[0].length_ms = None;
    assert_eq!(reason(&files(4), &of), None);
}

#[test]
fn guarded_names_and_lengths_stay_unmatched() {
    for changed_name in [false, true] {
        let mut of = release(5);
        if changed_name {
            of.title = "Other Shore".into()
        } else {
            of.tracks[2].length_ms = None
        }
        let mut album = files(5);
        of.tracks[0].title.push_str(" (Clean)");
        assert_eq!(reason(&album, &of), None);
        album.files[0].title.push_str(" (Explicit)");
        assert_eq!(reason(&album, &of), None);
        of.tracks[0].title = TITLES[0].into();
        album = files(5);
        album.artists = texts(&["Various Artists"]);
        of.artists = album.artists.clone();
        assert_eq!(reason(&album, &of), None);
        album = files(5);
        of.artists = texts(&[MOSS]);
        for (f, t) in album.files.iter_mut().zip(&mut of.tracks) {
            f.title = format!("Sonata {}", f.title);
            t.title.clone_from(&f.title);
        }
        assert_eq!(reason(&album, &of), None);
    }
}

#[test]
fn whole_media_and_count_slack_keep_version_checks() {
    let mut set = release(10);
    set.media = vec![2, 3, 5];
    let mut album = files(10);
    album.files.drain(0..2);
    assert_eq!(reason(&album, &set), Some("part_of_set"));
    set.version_notes = texts(&["Live"]);
    assert_eq!(reason(&album, &set), None);
    for count in 1..=4 {
        let mut of = release(5);
        of.tracks.splice(1..1, (0..count).map(extra));
        let expected = (count <= 3).then_some("track_count");
        assert_eq!(reason(&files(5), &of), expected);
        assert_eq!(reason(&files(5 + count), &release(5)), expected);
        of.tracks.last_mut().unwrap().title.push_str(" (Remix)");
        assert_eq!(reason(&files(5), &of), None);
    }
}

#[test]
fn short_releases_need_strict_agreement() {
    for n in 1..=2 {
        let mut of = release(n);
        assert_eq!(reason(&files(n), &of), Some("short_release"));
        of.tracks[0].length_ms = Some(123_001);
        assert_eq!(reason(&files(n), &of), None);
        of.tracks[0].length_ms = None;
        assert_eq!(reason(&files(n), &of), None);
    }
}

#[test]
fn largest_delta_keeps_the_files_sign() {
    let mut of = release(10);
    for (length, expected) in [(249_000, "Track 10 · +51 s"), (351_000, "Track 10 · -51 s")] {
        of.tracks[9].length_ms = Some(length);
        assert_eq!(of.distance(&files(10), policy("").limits()).delta, expected);
    }
}
