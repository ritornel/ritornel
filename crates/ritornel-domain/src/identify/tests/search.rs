//! What an album is searched for, and the order of what is found.

use super::*;

fn terms(album: &Album) -> (String, String) {
    let SearchTerms { artist, title } = SearchTerms::of(album, policy("").limits());
    (artist, title)
}

/// The terms of files with these names of their album and its artist.
fn terms_of(artist: &str, title: &str) -> (String, String) {
    terms(&Album {
        names: texts(&[title]),
        artists: texts(&[artist]),
        ..files(3)
    })
}

#[test]
fn title_is_without_what_taggers_and_editions_add() {
    for (title, expected) in [
        ("Tin Weather", "Tin Weather"),
        ("Tin Weather [FLAC] (Disc 2)", "Tin Weather"),
        ("Tin Weather (Deluxe Edition)", "Tin Weather"),
        ("(Untold)", "(Untold)"),
        ("...!", "...!"),
        ("Unknown Album", ""),
    ] {
        assert_eq!(terms_of(MOSS, title).1, expected, "{title}");
    }
}

#[test]
fn artist_is_the_albums_or_the_one_of_all_tracks() {
    assert_eq!(terms_of("Fern Depot", WEATHER).0, "Fern Depot");
    // Without an album artist, or with a placeholder for one.
    assert_eq!(terms_of("", WEATHER).0, MOSS);
    assert_eq!(terms_of("Unknown Artist", WEATHER).0, MOSS);
    let mut two = files(3);
    two.artists.clear();
    two.files[1].artist = "Fern Depot".to_owned();
    assert_eq!(terms(&two).0, "");
    assert_eq!(terms_of("VA", WEATHER).0, "Various Artists");
}

#[test]
fn artist_of_all_tracks_may_be_written_in_several_ways() {
    let by = |artists: [&str; 3]| terms(&credited_to(&[], &artists)).0;
    assert_eq!(
        by(["the fern depot", "The Fern Depot", "The Fern Depot"]),
        "The Fern Depot"
    );
    assert_eq!(
        by(["Fern  Depot", "FERN DEPOT", "fern depot "]),
        "Fern  Depot"
    );
    assert_eq!(by(["Fern Depot", "fern depot", "Moss Arcade"]), "");
    assert_eq!(by(["Fern Depot", "", "Fern Depot"]), "");
    let duo = "Moss Arcade feat. Fern Depot";
    assert_eq!(by([duo; 3]), duo);
}

fn credited_to(album_artists: &[&str], tracks: &[&str]) -> Album {
    let mut album = files(tracks.len());
    album.artists = texts(album_artists);
    for (file, artist) in album.files.iter_mut().zip(tracks) {
        file.artist = (*artist).to_owned();
    }
    album
}

const GUESTS: [&str; 3] = [
    "moss  ARCADE (Ft. Glass Vale)",
    "Moss Arcade [FEAT. Copper Quay]",
    "Moss Arcade featuring Fern Depot",
];

#[test]
fn album_artist_takes_priority_over_track_credits() {
    for tags in [
        &["Móss Arcade"][..],
        &["Unknown Artist", "Móss Arcade", "MOSS ARCADE!"],
    ] {
        let album = credited_to(tags, &GUESTS);
        assert_eq!(terms(&album).0, "Móss Arcade");
        let hits = [
            hit("mix", "Various Artists", WEATHER, 3),
            hit("album", MOSS, WEATHER, 3),
        ];
        assert_eq!(
            found(&album, &hits),
            [("album".to_owned(), true), ("mix".to_owned(), false)]
        );
    }
}

#[test]
fn unsupported_album_tags_keep_the_compilation_search_and_fit() {
    let policy = policy("");
    let tracks = ["Fern Depot", "Copper Quay", "Glass Vale"];
    let mut mix = release(3);
    mix.artist = "Various Artists".to_owned();
    mix.artists = vec![mix.artist.clone()];
    let mut drifted = mix.clone();
    drifted.tracks[0].length_ms = length(0).map(|ms| ms + 5_000);
    for tag in [
        "Soundtrack",
        "Original Soundtrack",
        "Various Artists - Soundtrack",
        "Harbour Records",
        "DJ Kestrel",
        // A tag from just one track also appears once in the album's evidence.
        "Fern Depot",
    ] {
        let album = credited_to(&[tag], &tracks);
        assert_eq!(terms(&album).0, "Various Artists", "{tag}");
        for step in policy.steps() {
            assert_eq!(
                fit(&album, &mix, step.limits()),
                Ok(Fit::Exact),
                "{tag} via {}",
                step.name()
            );
            if matches!(step, Step::FileIdentifier(_) | Step::DiscId(_)) {
                assert_eq!(
                    fit(&album, &drifted, step.limits()),
                    Ok(Fit::Near),
                    "{tag} via {}",
                    step.name()
                );
            }
        }
    }
}

#[test]
fn unrelated_tag_falls_back_to_the_shared_lead() {
    let album = credited_to(&["Fern Depot"], &GUESTS);
    assert_eq!(terms(&album).0, MOSS);
    assert_eq!(judged(&album, &release(3)), Ok(()));
    assert!(!found(&album, &[hit("mix", "Various Artists", WEATHER, 3)])[0].1);
}

#[test]
fn tagged_artist_must_lead_more_than_half_the_files() {
    let tracks = [
        "Fen & Glass Vale",
        "Fen feat. Copper Quay",
        "Fern Depot & Fen",
        "Fender Hill",
    ];
    let majority = credited_to(&["Fen"], &tracks[..3]);
    let half = credited_to(&["Fen"], &tracks);
    let mix = [hit("mix", "Various Artists", WEATHER, 3)];
    assert_eq!(terms(&majority).0, "Fen");
    assert!(!found(&majority, &mix)[0].1);
    assert_eq!(terms(&half).0, "Various Artists");
    assert!(found(&half, &mix)[0].1);
}

#[test]
fn joint_album_credit_can_lead_a_longer_list() {
    let duo = "Fen & Glass Vale";
    let tracks = [
        "Fen & Glass Vale & Fern Depot",
        "Fen & Glass Vale ft. Copper",
        "Moss Arcade",
    ];
    assert_eq!(terms(&credited_to(&[duo], &tracks)).0, duo);
}

#[test]
fn shared_lead_can_vary_in_accents() {
    let tracks = ["Élan Vale feat. A", "Elan Vale feat. B", "Élan Vale ft. C"];
    let album = credited_to(&[], &tracks);
    assert_eq!(terms(&album).0, "Élan Vale");
    assert!(found(&album, &[hit("album", "Elan Vale", WEATHER, 3)])[0].1);
}

#[test]
fn shared_artist_fits_without_guests() {
    for tags in [&[][..], &["Unknown Artist"]] {
        let album = credited_to(tags, &GUESTS);
        assert_eq!(terms(&album).0, MOSS);
        assert_eq!(judged(&album, &release(3)), Ok(()));
        let mut mix = release(3);
        mix.artists = texts(&["Various Artists"]);
        assert_eq!(judged(&album, &mix), Err(Misfit::Artist));
    }
}

#[test]
fn explicit_various_artists_wins_even_with_a_shared_credit() {
    for tags in [&["Various Artists"][..], &[MOSS, "v.a."]] {
        let album = credited_to(tags, &GUESTS);
        assert_eq!(terms(&album).0, "Various Artists");
        assert!(found(&album, &[hit("mix", "Various", WEATHER, 3)])[0].1);
    }
}

#[test]
fn conflicting_credits_keep_the_compilation_search() {
    let tracks = [
        "Fen feat. Glass Vale",
        "Fen ft. Copper Quay",
        "Fen Feat of Clay",
    ];
    for tags in [&[][..], &["Unknown Artist"], &["Fen", "Copper Quay"]] {
        let album = credited_to(tags, &tracks);
        assert_eq!(terms(&album).0, "Various Artists");
        assert!(found(&album, &[hit("mix", "Various Artists", WEATHER, 3)])[0].1);
    }
}

/// An edition of the album `album`, by its artist, title and number of tracks.
fn hit(album: &str, artist: &str, title: &str, track_count: usize) -> SearchHit {
    SearchHit {
        edition: identifier("tin", album),
        album: identifier("tin-album", album),
        title: title.to_owned(),
        album_title: None,
        artist: artist.to_owned(),
        artists: texts(&[artist]),
        year: None,
        kinds: Vec::new(),
        track_count: Some(track_count),
        media: 1,
    }
}

fn found(album: &Album, hits: &[SearchHit]) -> Vec<(String, bool)> {
    let found = albums_found(album, hits, policy("").limits()).into_iter();
    found.map(|of| (of.album.value, of.is_alike)).collect()
}

#[test]
fn likeliest_album_goes_first() {
    let hits = [
        hit("other artist", "Fern Depot", WEATHER, 4),
        hit("longer", MOSS, WEATHER, 9),
        hit("much alike", MOSS, "Tin Weathers", 4),
        hit("same", MOSS, WEATHER, 4),
    ];
    let expected = [
        ("same", true),
        ("much alike", true),
        ("longer", true),
        ("other artist", false),
    ];
    let expected = expected.map(|(album, is_alike)| (album.to_owned(), is_alike));
    assert_eq!(found(&files(4), &hits), expected);
}

#[test]
fn hidden_file_may_be_left_out_of_the_count() {
    let mut album = files(4);
    album.files[0].hidden = true;
    let hits = [hit("5", MOSS, WEATHER, 5), hit("3", MOSS, WEATHER, 3)];
    assert_eq!(found(&album, &hits)[0].0, "3");
}

#[test]
fn albums_alike_keep_the_order_of_the_service() {
    let hits = ["b", "a", "c"].map(|album| hit(album, MOSS, WEATHER, 4));
    let found = found(&files(4), &hits);
    let order: Vec<_> = found.iter().map(|(album, _)| album.as_str()).collect();
    assert_eq!(order, ["b", "a", "c"]);
}

#[test]
fn album_is_told_by_all_its_editions() {
    let mut hits = [12, 9, 12].map(|tracks| hit("a", MOSS, "Tin Weather (Deluxe)", tracks));
    for (hit, year) in hits.iter_mut().zip([Some(1991), None, Some(1987)]) {
        hit.year = year;
        hit.album_title = Some(WEATHER.to_owned());
        hit.kinds = texts(&["Album", "Live"]);
    }
    let found = albums_found(&files(4), &hits, policy("").limits());
    let [of] = &found[..] else {
        panic!("{found:?}");
    };
    assert_eq!(
        (&*of.title, &*of.artist, of.year),
        (WEATHER, MOSS, Some(1987))
    );
    assert_eq!((&of.track_counts[..], of.editions), (&[9, 12][..], 3));
    assert_eq!(of.kinds, ["Album", "Live"]);
}

#[test]
fn releases_found_by_no_disc_need_only_fit() {
    let (policy, album) = (policy(""), files(4));
    let step = policy.steps().find_map(|step| match step {
        Step::Search { discs, .. } => Some(discs),
        _ => None,
    });
    let of = |id, album| on_disc((id, album, None)).0;
    let mut longer = of("3", "c");
    longer.tracks.push(extra(9));
    longer.media = vec![5];
    let offered = |releases: Vec<Candidate>| {
        let mut search = DiscSearch::new(&album, step.unwrap());
        search.offer(releases)?;
        Ok(search
            .found()
            .map(|(fit, of)| (fit, of.edition.unwrap().value)))
    };
    let one = offered(vec![of("2", "a"), of("1", "a"), longer.clone()]);
    assert_eq!(one, Ok(Ok((Fit::Exact, "1".to_owned()))));
    assert_eq!(offered(vec![longer]), Ok(Err(Misfit::TrackCount.into())));
    assert_eq!(offered(vec![]), Ok(Err(Misfit::NoCandidate.into())));
    let two = offered(vec![of("1", "a"), of("2", "b")]).unwrap();
    assert!(matches!(two, Err(Unmatched::Tie(Fit::Exact, of)) if of.len() == 2));
    // Told of in two ways.
    let mut other = of("1", "a");
    other.title = "Copper Hours".to_owned();
    assert_eq!(offered(vec![of("1", "a"), other]), Err(Unusable));
}
