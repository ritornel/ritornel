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
        assert_eq!(
            of.distance(&files(10), &[], &[], policy("").limits(), None)
                .delta,
            expected
        );
    }
}

#[test]
fn count_slack_preserves_disc_boundaries() {
    let mut album = files(4);
    for (file, disc) in album.files.iter_mut().zip([1, 1, 2, 2]) {
        file.disc = Some(disc);
    }
    let mut of = release(5);
    of.media = vec![5];
    assert_eq!(reason(&album, &of), None);
    of.media = vec![1, 4];
    assert_eq!(reason(&album, &of), None);
    of.media = vec![2, 3];
    assert_eq!(reason(&album, &of), Some("track_count"));
    of.tracks.insert(1, extra(8));
    of.media = vec![3, 3];
    assert_eq!(reason(&album, &of), Some("track_count"));
}

fn compilation(n: usize, m: usize) -> (Album, Candidate) {
    let mut album = files(n);
    let mut of = release(m);
    album.artists = texts(&["Various Artists"]);
    of.artists.clone_from(&album.artists);
    for track in &mut of.tracks {
        track.artists = texts(&["Fern Depot"]);
    }
    (album, of)
}

fn classical(n: usize, m: usize) -> (Album, Candidate) {
    let mut album = files(n);
    let mut of = release(m);
    for (file, track) in album.files.iter_mut().zip(&mut of.tracks) {
        file.title = format!("Sonata {}", file.title);
        track.title.clone_from(&file.title);
    }
    of.composers = texts(&[MOSS]);
    of.artists.push("Copper Orchestra".into());
    (album, of)
}

#[test]
fn set_requires_compilation_credits() {
    let (album, mut of) = compilation(4, 8);
    of.media = vec![4, 4];
    assert_eq!(reason(&album, &of), None);
}

#[test]
fn count_slack_requires_compilation_credits() {
    let (album, mut of) = compilation(4, 5);
    assert_eq!(reason(&album, &of), None);
    for track in &mut of.tracks[..4] {
        track.artists = texts(&[MOSS]);
    }
    assert_eq!(reason(&album, &of), Some("track_count"));
}

#[test]
fn set_requires_performer() {
    let (album, mut of) = classical(4, 8);
    of.media = vec![4, 4];
    assert_eq!(reason(&album, &of), None);
    let artists = texts(&["Copper Orchestra"]);
    assert_eq!(
        of.difference(&album, &artists, &[], policy("").limits()),
        Some((Difference::Uneven, "part_of_set"))
    );
}

#[test]
fn count_slack_requires_performer() {
    let (album, of) = classical(4, 5);
    assert_eq!(reason(&album, &of), None);
    let artists = texts(&["Copper Orchestra"]);
    assert_eq!(
        of.difference(&album, &artists, &[], policy("").limits()),
        Some((Difference::Uneven, "track_count"))
    );
}

fn check_short(album: Album, mut of: Candidate, reason_code: &str, delta: &str) {
    of.media = vec![2];
    assert_eq!(reason(&album, &of), None);
    let why = of.distance(&album, &[], &[], policy("").limits_by_numbers(), None);
    assert_eq!(
        (why.misfit.name(), why.delta.as_str()),
        (reason_code, delta)
    );
}

#[test]
fn short_version_rejection_names_the_version() {
    let mut of = release(2);
    of.tracks[0].title.push_str(" (Clean)");
    check_short(files(2), of, "version", "Version differs");
}

#[test]
fn short_compilation_rejection_names_the_credits() {
    let (album, of) = compilation(2, 2);
    check_short(album, of, "va_tracks", "Track artists differ");
}

#[test]
fn short_classical_rejection_names_the_performer() {
    let (album, of) = classical(2, 2);
    check_short(album, of, "performer", "Performer differs");
}

#[test]
fn unpaired_hidden_track_reports_unknown_length() {
    let mut of = release(2);
    of.tracks.insert(
        0,
        CandidateTrack {
            hidden: true,
            length_ms: None,
            ..extra(0)
        },
    );
    of.media = vec![3];
    let why = of.distance(&files(2), &[], &[], policy("").limits(), None);
    assert_eq!(why.misfit, Misfit::UnknownLength);
    assert_eq!(why.delta, "Track length unknown");
}

#[test]
fn unknown_length_names_the_disc() {
    let mut of = release(4);
    of.media = vec![2, 2];
    of.tracks[2].length_ms = None;
    let why = of.distance(&files(4), &[], &[], policy("").limits(), None);
    assert_eq!(why.delta, "Disc 2 · Track 1 · Length unknown");
}

#[test]
fn count_slack_respects_the_configured_tolerance() {
    let mut of = release(5);
    of.tracks[0].length_ms = Some(121_001);
    let strict = policy("fit.length_tolerance_ms = 1000");
    assert_eq!(of.difference(&files(4), &[], &[], strict.limits()), None);
    assert_eq!(reason(&files(4), &of), Some("track_count"));
}
