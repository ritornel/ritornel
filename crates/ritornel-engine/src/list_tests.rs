//! Stateless lists over an invented library: membership, order, sections,
//! rows, search, locating, and filtering.

use ritornel_contract::{
    AlbumLocateTarget, AlbumRef, AlbumTile, AlbumsLocateParams, ArtistLocateTarget, ArtistRow,
    ArtistsLocateParams, FILTER_VERSION, Filter, Id, ListParams, Page, Predicate, Section, SongRow,
    SortKey, TrackLocateTarget, TracksLocateParams,
};
use ritornel_domain::normalize::fold;

use crate::WriteRequest;
use crate::invent::testing::{Library, library};
use crate::list::fold;

fn params(sort: Option<SortKey>) -> ListParams {
    ListParams {
        sort,
        limit: Some(crate::MAX_PAGE_ROWS),
        include_sections: Some(true),
        ..ListParams::default()
    }
}

fn artists_page(library: &Library, p: &ListParams) -> Page<ArtistRow> {
    library.store.list_artists(p).unwrap()
}

fn albums_page(library: &Library, p: &ListParams) -> Page<AlbumTile> {
    library.store.list_albums(p).unwrap()
}

fn tracks_page(library: &Library, p: &ListParams) -> Page<SongRow> {
    library.store.list_tracks(p).unwrap()
}

/// Whether the sections begin where the order changes letter, in order.
fn sections_are_letters(sections: &[Section], keys: &[String]) {
    let letters: Vec<String> = sections.iter().map(|s| s.label.clone()).collect();
    let mut expected: Vec<String> = Vec::new();
    for key in keys {
        let letter = fold::letter(key).to_string();
        if expected.last() != Some(&letter) {
            expected.push(letter);
        }
    }
    assert_eq!(letters, expected);
    // A to Z, then #.
    let mut sorted = letters.clone();
    sorted.sort_by_key(|letter| (letter == "#", letter.clone()));
    assert_eq!(letters, sorted);
}

#[test]
fn artists_are_those_with_a_record_filed_a_to_z_with_hash_last() {
    let library = library(120);
    let page = artists_page(&library, &params(None));
    let rows = page.items;
    let sections = page.sections.unwrap_or_default();
    // Every invented artist with a record, and Various Artists if there is
    // a compilation.
    assert!(rows.len() >= library.invented.artists, "{}", rows.len());
    assert!(rows.len() <= library.invented.artists + 1);
    let keys: Vec<String> = rows
        .iter()
        .map(|artist| {
            fold::sort_text(
                artist.name.as_deref().unwrap_or_default(),
                artist.sort_name.as_deref(),
            )
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort_by(|a, b| crate::list::by_name_for_tests(a, b));
    assert_eq!(keys, sorted);
    sections_are_letters(&sections, &keys);
    for artist in &rows {
        assert!(artist.album_count >= 1, "{artist:?}");
        assert!(artist.track_count >= artist.album_count, "{artist:?}");
    }
    // Most artists are drawn with a cover; one whose records have none is
    // drawn without.
    let with_art = rows
        .iter()
        .filter(|artist| artist.image_id.is_some())
        .count();
    assert!(
        with_art * 10 > rows.len() * 8,
        "{with_art} of {}",
        rows.len()
    );
}

#[test]
fn albums_are_one_tile_a_record_in_each_order_with_sections() {
    let library = library(150);
    for sort in [
        SortKey::Artist,
        SortKey::Title,
        SortKey::Year,
        SortKey::Added,
    ] {
        let page = albums_page(&library, &params(Some(sort)));
        let sections = page.sections.unwrap_or_default();
        assert_eq!(page.total as usize, library.invented.groups, "{sort:?}");
        assert!(!sections.is_empty(), "{sort:?}");
        // The sections start at 0 and go up.
        assert_eq!(sections.first().map(|s| s.index), Some(0));
        assert!(
            sections
                .windows(2)
                .all(|pair| pair[0].index < pair[1].index)
        );
    }
    let by_year = albums_page(&library, &params(Some(SortKey::Year)));
    let by_year_sections = by_year.sections.unwrap_or_default();
    let years: Vec<i64> = by_year
        .items
        .iter()
        .map(|album| album.year.unwrap())
        .collect();
    assert!(
        years.windows(2).all(|pair| pair[0] >= pair[1]),
        "newest first"
    );
    let labels: Vec<&str> = by_year_sections.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(labels.first().copied(), Some(years[0].to_string().as_str()));
    // A year typed finds where it starts; nothing typed finds nothing.
    let locate = |typed: &str| {
        library
            .store
            .locate_album(&AlbumsLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Year),
                as_of_ms: None,
                target: AlbumLocateTarget::Prefix {
                    text: typed.to_owned(),
                },
            })
            .unwrap()
            .index
    };
    assert_eq!(locate(&years[0].to_string()), Some(0));
    assert_eq!(locate("   "), None);

    // Some records have several versions, shown as one tile that counts
    // them, and some have no cover.
    let tiles = albums_page(&library, &params(None)).items;
    assert!(tiles.iter().any(|a| a.version_count > 1));
    assert!(tiles.iter().any(|a| a.image_id.is_none()));
    for album in &tiles {
        assert!(album.track_count >= 1);
        assert!(album.duration_ms > 0);
        assert!(album.quality.is_some());
        assert!(
            album
                .artist_credit
                .as_ref()
                .is_some_and(|c| !c.artist_ids.is_empty())
        );
    }
    // Added: the newest are this week.
    let added = albums_page(&library, &params(Some(SortKey::Added)));
    assert!(
        added
            .sections
            .unwrap_or_default()
            .iter()
            .any(|s| s.label.chars().all(|c| c.is_ascii_digit()))
    );
}

#[test]
fn a_query_a_list_does_not_take_is_refused() {
    let library = library(5);
    let refused = library.store.list_artists(&params(Some(SortKey::Year)));
    assert!(
        matches!(refused, Err(crate::list::ListError::Invalid(_))),
        "{refused:?}"
    );
    let later = ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION + 1,
            predicate: Predicate::ByArtist {
                artist_id: (crate::Id::from_bytes([1; 16])).into(),
            },
        }),
        ..ListParams::default()
    };
    let refused = library.store.list_albums(&later);
    assert!(
        matches!(refused, Err(crate::list::ListError::Unsupported(_))),
        "{refused:?}"
    );
}

#[test]
fn songs_hide_the_other_versions_of_what_a_collapsed_record_shows() {
    let library = library(150);
    let resolved = tracks_page(&library, &params(None));
    assert!((resolved.total as usize) < library.invented.tracks);
    let mut appearances = std::collections::HashSet::new();
    let mut recordings_by_album: std::collections::HashMap<String, usize> = Default::default();
    for song in &resolved.items {
        assert!(appearances.insert(song.track_id));
        assert!(!song.copies.is_empty());
        *recordings_by_album
            .entry(song.album_title.clone().unwrap_or_default())
            .or_default() += 1;
    }
    let by_album = tracks_page(&library, &params(Some(SortKey::Album)));
    assert_eq!(by_album.total, resolved.total);
}

#[test]
fn text_matches_ignoring_case_and_accents_and_short_text_matches_a_word_start() {
    let library = library(150);
    let all = tracks_page(&library, &params(None)).items;
    let first = &all[0];
    let title = first.title.clone().unwrap();
    let word = title
        .split(' ')
        .find(|word| word.chars().count() >= 3)
        .unwrap();
    let found = tracks_page(
        &library,
        &ListParams {
            text: Some(word.to_uppercase()),
            limit: Some(crate::MAX_PAGE_ROWS),
            ..ListParams::default()
        },
    )
    .items;
    assert!(found.iter().any(|s| s.track_id == first.track_id));
    let needle = fold::needle(word);
    for song in &found {
        let haystack = format!(
            "{} {} {}",
            song.title.as_deref().unwrap_or_default(),
            song.artist_credit.as_ref().map_or("", |c| c.text.as_str()),
            song.album_title.as_deref().unwrap_or_default()
        );
        assert!(fold::matches(&haystack, &needle), "{haystack} for {needle}");
    }

    // Two characters: a word that starts with them.
    let short = tracks_page(
        &library,
        &ListParams {
            text: Some(word.chars().take(2).collect::<String>().to_lowercase()),
            limit: Some(crate::MAX_PAGE_ROWS),
            ..ListParams::default()
        },
    )
    .items;
    assert!(short.iter().any(|s| s.track_id == first.track_id));

    // Albums by text, through the title or the artist.
    let albums = albums_page(&library, &params(None)).items;
    let album = &albums[0];
    let artist = album.artist_credit.clone().unwrap().text;
    let found = albums_page(
        &library,
        &ListParams {
            text: Some(artist.clone()),
            limit: Some(crate::MAX_PAGE_ROWS),
            ..ListParams::default()
        },
    )
    .items;
    assert!(found.iter().any(|a| a.album == album.album), "{artist}");
}

#[test]
fn accents_match_both_ways() {
    let library = library(5);
    library
        .store
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            },
            |write| {
                write.connection().execute(
                    "UPDATE search_text SET title = 'Sigur Rós Café' WHERE rowid = (SELECT min(rowid) FROM search_text)",
                    [],
                )?;
                write.connection().execute(
                    "UPDATE track SET display_title = 'Sigur Rós Café' WHERE id = (SELECT min(id)
                      FROM track)",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    for typed in ["ROS CAFE", "rós", "cafe", "Ca", "s"] {
        let rows = tracks_page(
            &library,
            &ListParams {
                text: Some(typed.to_owned()),
                limit: Some(crate::MAX_PAGE_ROWS),
                ..ListParams::default()
            },
        )
        .items;
        let titles: Vec<String> = rows
            .iter()
            .map(|song| song.title.clone().unwrap_or_default())
            .collect();
        assert!(
            titles.iter().any(|title| title == "Sigur Rós Café"),
            "{typed}: {titles:?}"
        );
    }
}

#[test]
fn a_filter_by_artist_gives_their_records_and_songs() {
    let library = library(150);
    let artist_rows = artists_page(&library, &params(None)).items;
    let busiest = artist_rows
        .iter()
        .max_by_key(|artist| artist.album_count)
        .unwrap();
    let filter = Some(Filter {
        version: FILTER_VERSION,
        predicate: Predicate::ByArtist {
            artist_id: busiest.artist_id,
        },
    });
    let albums = albums_page(
        &library,
        &ListParams {
            filter: filter.clone(),
            sort: Some(SortKey::Year),
            limit: Some(crate::MAX_PAGE_ROWS),
            ..ListParams::default()
        },
    )
    .items;
    assert_eq!(albums.len() as u64, busiest.album_count);
    for album in &albums {
        assert!(
            album
                .artist_credit
                .as_ref()
                .unwrap()
                .artist_ids
                .contains(&busiest.artist_id)
        );
    }
    // Their songs are the whole list's songs of theirs, in the same order,
    // with the same versions hidden, though only their records are read.
    for sort in [SortKey::Title, SortKey::Album] {
        let theirs: Vec<_> = tracks_page(
            &library,
            &ListParams {
                filter: filter.clone(),
                sort: Some(sort),
                limit: Some(crate::MAX_PAGE_ROWS),
                ..ListParams::default()
            },
        )
        .items
        .into_iter()
        .map(|s| s.track_id)
        .collect();
        assert!(!theirs.is_empty());
        let mut credited = Vec::new();
        let mut offset = 0;
        loop {
            let page = library
                .store
                .list_tracks(&ListParams {
                    sort: Some(sort),
                    offset,
                    limit: Some(crate::MAX_PAGE_ROWS),
                    ..ListParams::default()
                })
                .unwrap();
            let count = page.items.len() as u64;
            credited.extend(
                page.items
                    .into_iter()
                    .filter(|song| {
                        song.artist_credit
                            .as_ref()
                            .is_some_and(|credit| credit.artist_ids.contains(&busiest.artist_id))
                    })
                    .map(|s| s.track_id),
            );
            offset += count;
            if count == 0 || offset >= page.total {
                break;
            }
        }
        assert_eq!(theirs, credited);
    }
}

#[test]
fn a_row_found_by_id_or_by_the_start_of_its_name() {
    let library = library(150);
    let artists = artists_page(&library, &params(None));
    let tenth = &artists.items[10];
    let located = library
        .store
        .locate_artist(&ArtistsLocateParams {
            text: None,
            filter: None,
            sort: None,
            as_of_ms: None,
            target: ArtistLocateTarget::Artist {
                artist_id: tenth.artist_id,
            },
        })
        .unwrap();
    assert_eq!(located.index, Some(10));
    assert_eq!(
        library
            .store
            .locate_artist(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_ms: None,
                target: ArtistLocateTarget::Artist {
                    artist_id: crate::Id::from_bytes([0xee; 16]).into(),
                },
            })
            .unwrap()
            .index,
        None
    );

    let name = tenth.name.clone().unwrap();
    let typed: String = fold::sort_text(&name, tenth.sort_name.as_deref())
        .chars()
        .take(4)
        .collect();
    let found = library
        .store
        .locate_artist(&ArtistsLocateParams {
            text: None,
            filter: None,
            sort: None,
            as_of_ms: None,
            target: ArtistLocateTarget::Prefix {
                text: typed.clone(),
            },
        })
        .unwrap()
        .index
        .unwrap();
    assert!(found <= 10);
    let at = &artists.items[found as usize];
    assert!(
        fold::sort_text(at.name.as_deref().unwrap(), at.sort_name.as_deref()).starts_with(&typed),
        "{typed}"
    );
    // Past the last letter is the first name filed under #, if there is
    // one, and otherwise no row.
    let hash = artists
        .sections
        .unwrap_or_default()
        .iter()
        .find(|section| section.label == "#")
        .map(|section| section.index);
    assert_eq!(
        library
            .store
            .locate_artist(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_ms: None,
                target: ArtistLocateTarget::Prefix {
                    text: "zzzzzz".to_owned(),
                },
            })
            .unwrap()
            .index,
        hash
    );

    // Albums by their ref.
    let albums = albums_page(&library, &params(Some(SortKey::Title)));
    let fifth = &albums.items[5];
    let locate_album = |album| {
        library
            .store
            .locate_album(&AlbumsLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Title),
                as_of_ms: None,
                target: AlbumLocateTarget::Album { album },
            })
            .unwrap()
            .index
    };
    assert_eq!(locate_album(fifth.album), Some(5));
    // A group's ID named as a release's names no row.
    let AlbumRef::ReleaseGroup { id: group } = fifth.album else {
        panic!("a record shown as one tile is a release group");
    };
    assert_eq!(
        locate_album(AlbumRef::Release {
            id: ritornel_contract::ReleaseId::from(crate::Id::from(group)),
        }),
        None
    );
}

#[test]
fn merged_entities_leave_stateless_lists() {
    let library = library(40);
    let albums = albums_page(&library, &params(None));
    let artists = artists_page(&library, &params(None));
    let tracks = tracks_page(&library, &params(None));
    let first_group = albums.items[0].album.id();
    let first_artist = crate::Id::from(artists.items[0].artist_id);
    let first_track = crate::Id::from(tracks.items[0].track_id);
    library
        .store
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            },
            move |write| {
                let connection = write.connection();
                connection.execute_batch("PRAGMA defer_foreign_keys = ON")?;
                let group_id: i64 = connection.query_row(
                    "SELECT id FROM release_group WHERE public_id = ?1",
                    [first_group.as_bytes()],
                    |row| row.get(0),
                )?;
                let other_rel: i64 = connection.query_row(
                    "SELECT min(id) FROM release WHERE release_group_id <> ?1",
                    [group_id],
                    |row| row.get(0),
                )?;
                connection.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     SELECT id, 'release', ?1, ?3 FROM release WHERE release_group_id = ?2",
                    (other_rel, group_id, write.rev()),
                )?;
                let artist_id: i64 = connection.query_row(
                    "SELECT id FROM artist WHERE public_id = ?1",
                    [first_artist.as_bytes()],
                    |row| row.get(0),
                )?;
                let other_artist: i64 = connection.query_row(
                    "SELECT min(id) FROM artist WHERE id <> ?1",
                    [artist_id],
                    |row| row.get(0),
                )?;
                connection.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?2, 'artist', ?1, ?3)",
                    (other_artist, artist_id, write.rev()),
                )?;
                let track_id: i64 = connection.query_row(
                    "SELECT id FROM track WHERE public_id = ?1",
                    [first_track.as_bytes()],
                    |row| row.get(0),
                )?;
                let other_track: i64 = connection.query_row(
                    "SELECT min(id) FROM track WHERE id <> ?1",
                    [track_id],
                    |row| row.get(0),
                )?;
                connection.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?2, 'track', ?1, ?3)",
                    (other_track, track_id, write.rev()),
                )?;
                write.advance_catalog_and_projection();
                Ok(String::new())
            },
        )
        .unwrap();
    let again = albums_page(&library, &params(None));
    assert_eq!(again.total, albums.total - 1);
    assert!(again.catalog_revision > albums.catalog_revision);
    assert!(again.items.iter().all(|a| a.album != albums.items[0].album));
    let artists_again = artists_page(&library, &params(None));
    assert!(
        artists_again
            .items
            .iter()
            .all(|a| a.artist_id != artists.items[0].artist_id)
    );
    let tracks_again = tracks_page(&library, &params(None));
    assert!(
        tracks_again
            .items
            .iter()
            .all(|t| t.track_id != tracks.items[0].track_id)
    );
}

/// What the scanner writes is what the walls read: the fixtures scanned
/// into a library, then listed.
#[test]
fn a_scanned_root_is_listed_as_the_scan_made_it() {
    let mut rig = crate::scan_tests::Rig::new();
    // One song in two files of one record, and the same audio retagged as
    // a loose song by someone else.
    rig.put("Moss Arcade/Tin Weather/01.flac", "a.flac");
    rig.put("Moss Arcade/Tin Weather/02.mp3", "a.mp3");
    rig.put("Elsewhere/03.flac", "a.retagged.flac");
    rig.scan();
    let list_params = |text: Option<&str>| ListParams {
        text: text.map(str::to_owned),
        limit: Some(crate::MAX_PAGE_ROWS),
        include_sections: Some(true),
        ..ListParams::default()
    };

    // The artist with a record, and not the one with only a loose song.
    let artists = rig.library.list_artists(&list_params(None)).unwrap().items;
    let [artist] = &artists[..] else {
        panic!("{artists:?}");
    };
    assert_eq!(artist.name.as_deref(), Some("Moss Arcade"));
    assert_eq!((artist.album_count, artist.track_count), (1, 2));

    // The record, with its first year, its cover and both its files.
    let albums_page = rig.library.list_albums(&list_params(None)).unwrap();
    let [album] = &albums_page.items[..] else {
        panic!("{:?}", albums_page.items);
    };
    assert_eq!(album.title.as_deref(), Some("Tin Weather"));
    assert_eq!(
        album
            .artist_credit
            .as_ref()
            .map(|credit| credit.text.as_str()),
        Some("Moss Arcade")
    );
    assert_eq!((album.year, album.track_count), (Some(2004), 2));
    assert!(album.image_id.is_some());
    assert_eq!(artist.image_id, album.image_id);
    let quality = album.quality.as_ref().unwrap();
    assert_eq!(
        (quality.best.codec.as_str(), quality.varies),
        ("flac", true)
    );
    assert_eq!(albums_page.sections.unwrap_or_default().len(), 1);

    // Every song, filed by title, and found by what was typed.
    let songs_page = rig.library.list_tracks(&list_params(None)).unwrap();
    let song_titles = |songs: &[SongRow]| -> Vec<String> {
        songs
            .iter()
            .map(|s| s.title.clone().unwrap_or_default())
            .collect()
    };
    assert_eq!(
        song_titles(&songs_page.items),
        ["Another Name Entirely", "Paper Kites", "Paper Kites"]
    );
    let letters: Vec<_> = songs_page
        .sections
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|s| s.label.as_str())
        .collect();
    assert_eq!(letters, ["A", "P"]);
    assert_eq!(
        rig.library
            .list_tracks(&list_params(Some("KITES")))
            .unwrap()
            .items
            .len(),
        2
    );
    assert_eq!(
        song_titles(
            &rig.library
                .list_tracks(&list_params(Some("an")))
                .unwrap()
                .items
        ),
        ["Another Name Entirely"]
    );
}

/// A record whose files name no artist is on the Artists wall under
/// Unknown Artist, whose page lists it.
#[test]
fn a_record_whose_files_name_no_artist_is_unknown_artists() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("Moss Arcade/Tin Weather/02.flac", "a.flac");
    rig.put("Field Notes/01.flac", "b.no-artist.flac");
    rig.scan();
    let artists = rig.library.list_artists(&params(None)).unwrap().items;
    let artist_names: Vec<_> = artists
        .iter()
        .map(|a| a.name.clone().unwrap_or_default())
        .collect();
    assert_eq!(artist_names, ["Moss Arcade", "Unknown Artist"]);
    let unknown = &artists[1];
    assert_eq!((unknown.album_count, unknown.track_count), (1, 1));
    let albums = rig
        .library
        .list_albums(&ListParams {
            filter: Some(Filter {
                version: FILTER_VERSION,
                predicate: Predicate::WithArtist {
                    artist_id: unknown.artist_id,
                },
            }),
            sort: Some(SortKey::Discography),
            limit: Some(crate::MAX_PAGE_ROWS),
            ..ListParams::default()
        })
        .unwrap()
        .items;
    let album_titles: Vec<_> = albums
        .iter()
        .map(|a| a.title.clone().unwrap_or_default())
        .collect();
    assert_eq!(album_titles, ["Field Notes"]);
}

/// A library that catalog version 2 resolved showed such a record as
/// Various Artists'. The next scan of its unchanged files resolves it again,
/// keeps every row it had, and shows it as Unknown Artist's; the scan after
/// that changes nothing.
#[test]
fn a_record_shown_as_various_artists_before_keeps_its_rows_as_unknown_artists() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("Moss Arcade/Tin Weather/02.flac", "a.flac");
    rig.put("Field Notes/01.flac", "b.no-artist.flac");
    rig.scan();
    let rows = "SELECT r.id, r.release_group_id, ta.id, ta.recording_id
                FROM release r JOIN track ta ON ta.release_id = r.id
                WHERE r.display_title = 'Field Notes'";
    let before = rig.one(rows);
    let shown = "SELECT ac.display_text FROM release r
                 JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
                 WHERE r.display_title = 'Field Notes'";
    assert_eq!(rig.one(shown), "Unknown Artist");

    // As version 2 left it: the record credited to Various Artists, whose
    // artist the claims still name, and the library marked as resolved by
    // that version.
    let request = WriteRequest {
        method: "test.catalog",
        command: None,
        client: None,
    };
    rig.library
        .write(request, |write| {
            let connection = write.connection();
            let various: i64 = connection.query_row(
                "SELECT id FROM artist WHERE display_name = 'Various Artists'",
                [],
                |row| row.get(0),
            )?;
            connection.execute(
                "INSERT INTO artist_credit (display_text, rev) VALUES ('Various Artists', ?1)",
                [write.rev()],
            )?;
            let credit = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO artist_credit_name
                   (artist_credit_id, position, artist_id, credited_name, rev)
                 VALUES (?1, 0, ?2, 'Various Artists', ?3)",
                (credit, various, write.rev()),
            )?;
            connection.execute(
                "UPDATE release SET display_artist_credit_id = ?1
                 WHERE display_title = 'Field Notes'",
                [credit],
            )?;
            let versions: String = connection.query_row(
                "SELECT value_json FROM library_setting WHERE key = 'identity.versions'",
                [],
                |row| row.get(0),
            )?;
            let old = versions.replace(
                &format!("\"catalog\":{}", ritornel_domain::CATALOG_VERSION),
                "\"catalog\":2",
            );
            assert_ne!(old, versions);
            connection.execute(
                "UPDATE library_setting SET value_json = ?1 WHERE key = 'identity.versions'",
                [old],
            )?;
            Ok(String::new())
        })
        .unwrap();
    assert_eq!(rig.one(shown), "Various Artists");

    rig.scan();
    assert_eq!(rig.one(rows), before);
    assert_eq!(rig.one(shown), "Unknown Artist");
    let settled = rig.dump();
    rig.scan();
    assert_eq!(rig.dump(), settled);
}

/// When every file of a record is retagged to join another that the
/// library has, the record they left keeps its rows, for whatever named
/// them, and is on no wall, in no search and not in what the scrobble
/// matcher reads.
#[test]
fn a_record_whose_files_joined_another_is_on_no_wall() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("Moss Arcade/Tin Weather/05.flac", "b.flac");
    rig.put("Moss Arcade/Tin Weather/07.flac", "b.compilation.flac");
    rig.scan();
    let album_titles = |rows: &[AlbumTile]| -> Vec<String> {
        rows.iter()
            .map(|a| a.title.clone().unwrap_or_default())
            .collect()
    };
    let artist_names = |rows: &[ArtistRow]| -> Vec<String> {
        rows.iter()
            .map(|a| a.name.clone().unwrap_or_default())
            .collect()
    };
    let song_titles = |rows: &[SongRow]| -> Vec<String> {
        rows.iter()
            .map(|s| s.title.clone().unwrap_or_default())
            .collect()
    };
    let mut before = album_titles(&rig.library.list_albums(&params(None)).unwrap().items);
    before.sort();
    assert_eq!(before, ["Night Drives", "Tin Weather"]);
    let artists = artist_names(&rig.library.list_artists(&params(None)).unwrap().items);
    assert_eq!(artists, ["Moss Arcade", "Various Artists"]);

    // The compilation's only file is retagged as the artist's own record's
    // copy of the song, so the two releases are one.
    rig.put("Moss Arcade/Tin Weather/07.flac", "b.flac");
    rig.scan();
    // The release no file reaches, and its song (now linked via derived
    // entity_successor to the live album its file joined).
    let reached =
        "EXISTS (SELECT 1 FROM placement a JOIN source_item si ON si.id = a.source_item_id
                    WHERE a.track_id = ta.id AND si.item_kind = 'file'
                      AND si.retired_at_ms IS NULL)";
    let ghost = rig.one(&format!(
        "SELECT r.id, rg.public_id, ta.id FROM release r
         JOIN release_group rg ON rg.id = r.release_group_id
         JOIN track ta ON ta.release_id = r.id
         WHERE NOT {reached}"
    ));
    let [release, group, song] = ghost.split('|').collect::<Vec<_>>()[..] else {
        panic!("{ghost}")
    };
    let (release, song): (i64, i64) = (release.parse().unwrap(), song.parse().unwrap());

    let albums = rig.library.list_albums(&params(None)).unwrap().items;
    assert_eq!(album_titles(&albums), ["Tin Weather"]);
    let artists = rig.library.list_artists(&params(None)).unwrap().items;
    assert_eq!(artist_names(&artists), ["Moss Arcade"]);
    let artist = &artists[0];
    assert_eq!((artist.album_count, artist.track_count), (1, 1));
    // The artist's page: their records, and those they are on a song of.
    let theirs = rig
        .library
        .list_albums(&ListParams {
            filter: Some(Filter {
                version: FILTER_VERSION,
                predicate: Predicate::WithArtist {
                    artist_id: artist.artist_id,
                },
            }),
            sort: Some(SortKey::Discography),
            limit: Some(crate::MAX_PAGE_ROWS),
            ..ListParams::default()
        })
        .unwrap()
        .items;
    assert_eq!(album_titles(&theirs), ["Tin Weather"]);
    let songs = rig.library.list_tracks(&params(None)).unwrap().items;
    assert_eq!(song_titles(&songs), ["Paper Kites"]);
    for typed in ["night", "paper"] {
        let found = rig.library.search(typed, 10).unwrap();
        assert!(
            found
                .albums
                .iter()
                .all(|album| album.title.as_deref() == Some("Tin Weather")),
            "{typed}: {:?}",
            found.albums
        );
        assert!(found.songs.len() <= 1, "{typed}: {:?}", found.songs);
    }
    let group_bytes: Vec<u8> = (0..group.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&group[at..at + 2], 16).unwrap())
        .collect();
    let group_id = ritornel_contract::Id::from_bytes(group_bytes.try_into().unwrap());
    // Nor do portraits come for its artist.
    let pictured = rig
        .library
        .read(crate::artist_pictures::artist_names)
        .unwrap();
    assert_eq!(pictured, [Some("Moss Arcade".to_owned())]);

    // The superseded row is not in any list, while direct lookups by its
    // old ID follow the derived entity_successor to the live album it joined.
    let id = rig.one(&format!("SELECT public_id FROM track WHERE id = {song}"));
    let id: Vec<u8> = (0..id.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&id[at..at + 2], 16).unwrap())
        .collect();
    let id = ritornel_contract::Id::from_bytes(id.try_into().unwrap());
    assert!(
        songs
            .iter()
            .all(|s| s.track_id != ritornel_contract::TrackId::from(id))
    );
    assert_eq!(rig.library.unknown_appearance(&[id]).unwrap(), None);
    let public = rig.one(&format!(
        "SELECT public_id FROM release WHERE id = {release}"
    ));
    let public: Vec<u8> = (0..public.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&public[at..at + 2], 16).unwrap())
        .collect();
    let public = ritornel_contract::Id::from_bytes(public.try_into().unwrap());
    let tracks = rig.library.release_tracks(public).unwrap();
    assert_eq!(tracks.as_ref().map(Vec::len), Some(1), "{tracks:?}");
    let page = rig
        .library
        .album_page(ritornel_contract::AlbumRef::Release { id: public.into() })
        .unwrap();
    assert_eq!(
        page.as_ref().and_then(|p| p.tile.title.as_deref()),
        Some("Tin Weather")
    );
    let page = rig
        .library
        .album_page(ritornel_contract::AlbumRef::ReleaseGroup {
            id: group_id.into(),
        })
        .unwrap();
    assert_eq!(
        page.as_ref().and_then(|p| p.tile.title.as_deref()),
        Some("Tin Weather")
    );

    // A group set to show the release, beside one a file reaches, shows
    // and is found by the one a file reaches.
    rig.library
        .write(
            WriteRequest {
                method: "test.group",
                command: None,
                client: None,
            },
            move |write| {
                let connection = write.connection();
                connection.execute(
                    "UPDATE release SET release_group_id =
                       (SELECT release_group_id FROM release WHERE id <> ?1 AND display_title = 'Tin Weather')
                     WHERE id = ?1",
                    [release],
                )?;
                connection.execute(
                    "UPDATE release_group SET display_release_id = ?1
                     WHERE id = (SELECT release_group_id FROM release WHERE id = ?1)",
                    [release],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let rows = rig
        .library
        .list_albums(&params(Some(SortKey::Title)))
        .unwrap()
        .items;
    assert_eq!(album_titles(&rows), ["Tin Weather"]);
    assert_eq!(
        rig.library
            .locate_album(&AlbumsLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Title),
                as_of_ms: None,
                target: AlbumLocateTarget::Prefix {
                    text: "tin".to_owned(),
                },
            })
            .unwrap()
            .index,
        Some(0)
    );
    let tile = &rows[0];
    let page = rig.library.album_page(tile.album).unwrap().unwrap();
    assert!(page.versions.is_empty(), "{:#?}", page.versions);
    assert_eq!(page.tracks.len(), 1);

    // A file that is missing still reaches its record; one retired, when
    // another song took its path, does not.
    let set = |sql: &'static str| {
        rig.library
            .write(
                WriteRequest {
                    method: "test.items",
                    command: None,
                    client: None,
                },
                move |write| {
                    write.connection().execute(sql, [])?;
                    Ok(String::new())
                },
            )
            .unwrap();
    };
    set("UPDATE source_item SET missing_since_ms = 1 WHERE item_kind = 'file'");
    assert_eq!(
        album_titles(&rig.library.list_albums(&params(None)).unwrap().items),
        ["Tin Weather"]
    );
    set("UPDATE source_item SET retired_at_ms = 1 WHERE item_kind = 'file'");
    assert!(
        rig.library
            .list_albums(&params(None))
            .unwrap()
            .items
            .is_empty()
    );
    assert!(
        rig.library
            .list_tracks(&params(None))
            .unwrap()
            .items
            .is_empty()
    );
    set(
        "UPDATE source_item SET retired_at_ms = NULL, missing_since_ms = NULL
         WHERE item_kind = 'file'",
    );

    // The matcher reads only what a file reaches.
    let recordings = rig
        .library
        .read(ritornel_history::test_helpers::catalog_recordings)
        .unwrap();
    assert!(!recordings.is_empty());
    for recording in &recordings {
        assert!(!recording.appearances.is_empty(), "{recording:?}");
        for appearance in &recording.appearances {
            assert_ne!(appearance.appearance.raw(), song, "{recording:?}");
        }
    }
}

#[test]
fn a_scanned_song_is_found_with_either_spelling_of_a_folded_letter() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("Quæł Søl.wav", "a.wav");
    rig.scan();
    for typed in ["Quæł", "quael", "søl", "sol"] {
        let page = rig
            .library
            .list_tracks(&ListParams {
                text: Some(typed.into()),
                limit: Some(crate::MAX_PAGE_ROWS),
                ..ListParams::default()
            })
            .unwrap();
        assert_eq!(page.items.len(), 1, "{typed}");
        let songs = rig.library.search(typed, 10).unwrap().songs;
        assert_eq!(songs.len(), 1, "{typed}");
        assert_eq!(songs[0].song.title.as_deref(), Some("Quæł Søl"));
    }
}

#[test]
fn indexed_search_files_a_song_by_its_display_title() {
    let lib = library(5);
    lib.store
        .write(
            WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            },
            |write| {
                let db = write.connection();
                let mut statement = db.prepare(
                    "SELECT min(id) FROM track GROUP BY recording_id ORDER BY recording_id LIMIT 2",
                )?;
                let ids = statement
                    .query_map([], |row| row.get::<_, i64>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                for (key, title) in ids.into_iter().zip(["Å Harbor Frost", "The Harbor Dusk"]) {
                    db.execute(
                        "UPDATE track SET display_title = ?1 WHERE id = ?2",
                        (title, key),
                    )?;
                    db.execute(
                        "UPDATE search_text SET title = ?1 WHERE rowid = ?2",
                        (fold(title), key),
                    )?;
                }
                Ok(String::new())
            },
        )
        .unwrap();
    let songs = lib.store.search("harbor", 10).unwrap().songs;
    assert_eq!(
        songs
            .iter()
            .filter_map(|hit| hit.song.title.as_deref())
            .collect::<Vec<_>>(),
        ["Å Harbor Frost", "The Harbor Dusk"]
    );
}

#[test]
fn a_nul_in_typed_text_is_ignored_by_both_song_searches() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("Tin Field.wav", "a.wav");
    rig.scan();
    let typed = "Ti\0n";
    let page = rig
        .library
        .list_tracks(&ListParams {
            text: Some(typed.into()),
            limit: Some(crate::MAX_PAGE_ROWS),
            ..ListParams::default()
        })
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(rig.library.search(typed, 10).unwrap().songs.len(), 1);
}

#[test]
fn loose_songs_after_the_last_album_do_not_hide_it_from_type_to_find() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("A/1.flac", "a.flac");
    rig.put("Loose/Tin Field.wav", "a.wav");
    rig.scan();
    let tracks = rig
        .library
        .list_tracks(&params(Some(SortKey::Album)))
        .unwrap();
    assert_eq!(tracks.items.len(), 2);
    assert_eq!(
        rig.library
            .locate_track(&TracksLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Album),
                as_of_ms: None,
                target: TrackLocateTarget::Prefix {
                    text: "Moss".to_owned(),
                },
            })
            .unwrap()
            .index,
        Some(0)
    );
    assert_eq!(
        rig.library
            .locate_track(&TracksLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Album),
                as_of_ms: None,
                target: TrackLocateTarget::Prefix {
                    text: "Zinc".to_owned(),
                },
            })
            .unwrap()
            .index,
        None
    );
}

/// A library with plays, some of its songs rated, and the plays of each
/// song's recording.
fn played_and_rated() -> Library {
    let library = crate::invent::testing::library_drawing(40);
    let plan = crate::invent::PlaysPlan {
        plays: 2_000,
        seed: 5,
        now_ms: crate::invent::testing::NOW,
        years: 4,
        zone: "Europe/London".to_owned(),
    };
    crate::invent::invent_plays(&library.store, &plan, |_, _| {}).unwrap();
    for (at, song) in tracks_page(&library, &params(None))
        .items
        .into_iter()
        .enumerate()
        .take(30)
    {
        let request = WriteRequest {
            method: "library.setRating",
            command: None,
            client: None,
        };
        let stars = u32::try_from(at % 10).unwrap() * 10 + 10;
        library
            .store
            .history()
            .set_rating(request, song.recording_id.into(), Some(stars), |_, _| {
                String::new()
            })
            .unwrap();
    }
    library
}

fn narrowed(predicate: Predicate) -> ListParams {
    ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate,
        }),
        limit: Some(crate::MAX_PAGE_ROWS),
        ..ListParams::default()
    }
}

fn song_rows(library: &Library, params: &ListParams) -> Vec<SongRow> {
    tracks_page(library, params).items
}

fn album_rows(library: &Library, params: &ListParams) -> Vec<AlbumTile> {
    albums_page(library, params).items
}

#[test]
fn songs_are_narrowed_by_what_is_said_of_them_and_when_they_came_and_were_played() {
    let library = played_and_rated();
    let all = song_rows(&library, &params(None));
    let now = library.store.clock().now_ms();
    let day = 86_400_000;
    // The middle of when songs came, so that each half has some.
    let mut added: Vec<i64> = all.iter().filter_map(|song| song.added_at).collect();
    added.sort_unstable();
    let days = u32::try_from((now - added[added.len() / 2]) / day + 1).unwrap();
    type Holds<'a> = Box<dyn Fn(&ritornel_contract::SongRow) -> bool + 'a>;
    let cases: Vec<(Predicate, Holds<'_>)> = vec![
        (
            Predicate::RatedAtLeast { rating: 70 },
            Box::new(|song| song.rating.is_some_and(|stars| stars >= 70)),
        ),
        (
            Predicate::AddedWithin { days },
            Box::new(|song| {
                song.added_at
                    .is_some_and(|at| at >= now - i64::from(days) * day)
            }),
        ),
        (
            Predicate::PlayedWithin { days: 200 },
            Box::new(|song| song.last_played_at.is_some_and(|at| at >= now - 200 * day)),
        ),
    ];
    let mut matched = Vec::new();
    for (predicate, holds) in &cases {
        let found = song_rows(&library, &narrowed(predicate.clone()));
        let by_hand: Vec<_> = all.iter().filter(|song| holds(song)).cloned().collect();
        assert!(!found.is_empty(), "{predicate:?}");
        assert!(found.len() <= all.len());
        assert_eq!(found, by_hand, "{predicate:?}");
        matched.push(found);
    }
    // Every condition of an `all` holds.
    let of = cases
        .iter()
        .map(|(predicate, _)| predicate.clone())
        .collect();
    let both = song_rows(&library, &narrowed(Predicate::All { of }));
    let by_hand: Vec<_> = all
        .iter()
        .filter(|song| cases.iter().all(|(_, holds)| holds(song)))
        .cloned()
        .collect();
    assert_eq!(both, by_hand);

    // A record is in where any song of it is.
    for (at, predicate) in [
        (0, Predicate::RatedAtLeast { rating: 70 }),
        (2, Predicate::PlayedWithin { days: 200 }),
    ] {
        let on: std::collections::BTreeSet<_> = matched[at]
            .iter()
            .filter_map(|song| song.album_title.clone())
            .collect();
        let albums = album_rows(&library, &narrowed(predicate));
        let titles: std::collections::BTreeSet<_> = albums
            .iter()
            .filter_map(|album| album.title.clone())
            .collect();
        assert!(titles.is_superset(&on) && !titles.is_empty());
        assert!(titles.len() < library.invented.groups);
    }
}

#[test]
fn a_song_no_file_reaches_any_more_keeps_its_record_in_no_list() {
    use crate::invent::testing::tamper;
    let library = played_and_rated();
    let rated = narrowed(Predicate::RatedAtLeast { rating: 1 });
    let played = narrowed(Predicate::PlayedWithin { days: 200 });
    let on = |list: &ListParams, album: AlbumRef| -> Vec<crate::Id> {
        let of = vec![
            list.filter.clone().unwrap().predicate,
            Predicate::Albums {
                albums: vec![album],
            },
        ];
        song_rows(&library, &narrowed(Predicate::All { of }))
            .iter()
            .map(|song| song.track_id.into())
            .collect()
    };
    let versions = |album: AlbumRef| -> i64 {
        let group = album.id();
        library
            .store
            .read(move |db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM release r JOIN release_group rg ON rg.id = r.release_group_id
                     WHERE rg.public_id = ?1",
                    [group.as_bytes()],
                    |row| row.get(0),
                )?)
            })
            .unwrap()
    };
    // Its files are another song's now, or it is merged into another.
    let retired = "UPDATE source_item SET retired_at_ms = 1 WHERE id IN (
         SELECT asg.source_item_id FROM placement asg
         JOIN track ta ON ta.id = asg.track_id
         WHERE ta.public_id = ";
    let merged = "INSERT OR IGNORE INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT ta.id, 'track',
           (SELECT o.id FROM track o WHERE o.id <> ta.id
              AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = o.id)
            LIMIT 1), 1
         FROM track ta
         WHERE ta.id IN (SELECT id FROM track WHERE public_id = ";
    for (query, gone) in [
        (&rated, retired),
        (&played, retired),
        (&rated, merged),
        (&played, merged),
    ] {
        let before = album_rows(&library, query);
        // A record of one version that other songs keep in the library.
        let (album, songs) = before
            .iter()
            .filter(|tile| versions(tile.album) == 1)
            .map(|tile| (tile, on(query, tile.album)))
            .find(|(tile, songs)| (songs.len() as u64) < tile.track_count)
            .expect("a record only some songs of which are in the list");
        assert!(!songs.is_empty());
        for song in &songs {
            let id = song.to_string().replace('-', "");
            tamper(&library.store, &format!("{gone} X'{id}')"));
        }
        let after = album_rows(&library, query);
        assert_eq!(after.len(), before.len() - 1, "{gone}");
        assert!(after.iter().all(|tile| tile.album != album.album));
        let all = album_rows(&library, &params(None));
        assert!(all.iter().any(|tile| tile.album == album.album));
    }
}

#[test]
fn a_set_of_artists_records_or_songs_is_those_and_no_others() {
    let library = library(60);
    let songs = song_rows(&library, &params(None));
    let albums = album_rows(&library, &params(None));
    let chosen: Vec<_> = songs.iter().take(3).map(|song| song.track_id).collect();
    let mut found: Vec<_> = song_rows(
        &library,
        &narrowed(Predicate::Tracks {
            track_ids: chosen.clone(),
        }),
    )
    .iter()
    .map(|song| song.track_id)
    .collect();
    let mut wanted = chosen;
    found.sort();
    wanted.sort();
    assert_eq!(found, wanted);

    let two: Vec<_> = albums.iter().take(2).map(|album| album.album).collect();
    let set = narrowed(Predicate::Albums {
        albums: two.clone(),
    });
    let found: Vec<_> = album_rows(&library, &set)
        .iter()
        .map(|album| album.album)
        .collect();
    assert_eq!(found, two);
    let on = song_rows(&library, &set);
    assert!(!on.is_empty());
    assert!(on.iter().all(|song| {
        albums[..2]
            .iter()
            .any(|album| album.title == song.album_title)
    }));

    let artists: Vec<_> = albums[0].artist_credit.clone().unwrap().artist_ids;
    let set = narrowed(Predicate::Artists {
        artist_ids: artists.clone(),
    });
    for album in album_rows(&library, &set) {
        let credited = album.artist_credit.unwrap().artist_ids;
        assert!(credited.iter().any(|id| artists.contains(id)));
    }
    let one = narrowed(Predicate::ByArtist {
        artist_id: artists[0],
    });
    assert!(song_rows(&library, &set).len() >= song_rows(&library, &one).len());
    // No one is named, so nothing is.
    for none in [
        Predicate::Artists { artist_ids: vec![] },
        Predicate::Albums { albums: vec![] },
        Predicate::Tracks { track_ids: vec![] },
    ] {
        assert!(song_rows(&library, &narrowed(none)).is_empty());
    }
}

#[test]
fn records_of_a_kind_are_with_the_songs_on_them() {
    let library = library(60);
    let all = album_rows(&library, &params(None)).len();
    let kinds = [
        ritornel_contract::RecordType::Album,
        ritornel_contract::RecordType::Ep,
        ritornel_contract::RecordType::Single,
        ritornel_contract::RecordType::Broadcast,
        ritornel_contract::RecordType::Other,
    ];
    let (mut counted, mut seen) = (0, std::collections::HashSet::new());
    for kind in kinds {
        let filter = narrowed(Predicate::OfKind { kind });
        let albums = album_rows(&library, &filter);
        let songs = song_rows(&library, &filter);
        assert_eq!(albums.is_empty(), songs.is_empty(), "{kind:?}");
        // A record is of one kind, and so is each song on it.
        for song in &songs {
            assert!(song.release_id.is_some(), "{kind:?}");
            assert!(seen.insert(song.track_id), "{kind:?}");
        }
        for album in &albums {
            assert!(
                songs.iter().any(|song| song.album_title == album.title),
                "{kind:?} {album:?}"
            );
        }
        counted += albums.len();
    }
    assert!((1..=all).contains(&counted), "{counted} of {all}");
}

#[test]
fn the_most_played_come_first_and_every_order_by_plays_is_total() {
    let library = played_and_rated();
    let songs = song_rows(&library, &params(Some(SortKey::Plays)));
    assert!(songs[0].play_count > 0);
    assert!(
        songs
            .windows(2)
            .all(|pair| pair[0].play_count >= pair[1].play_count)
    );
    let songs_a = tracks_page(&library, &params(Some(SortKey::Plays)));
    let songs_b = tracks_page(&library, &params(Some(SortKey::Plays)));
    assert_eq!(songs_a.items, songs_b.items);
    assert!(songs_a.sections.as_deref().unwrap_or_default().is_empty());
    assert_eq!(
        library
            .store
            .locate_track(&TracksLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Plays),
                as_of_ms: None,
                target: TrackLocateTarget::Prefix {
                    text: "a".to_owned(),
                },
            })
            .unwrap()
            .index,
        None
    );
    let mut all_song_ids: Vec<_> = song_rows(&library, &params(None))
        .into_iter()
        .map(|s| s.track_id)
        .collect();
    let mut ordered_song_ids: Vec<_> = songs_a.items.iter().map(|s| s.track_id).collect();
    all_song_ids.sort();
    ordered_song_ids.sort();
    assert_eq!(all_song_ids, ordered_song_ids);

    let albums_a = albums_page(&library, &params(Some(SortKey::Plays)));
    let albums_b = albums_page(&library, &params(Some(SortKey::Plays)));
    assert_eq!(albums_a.items, albums_b.items);
    assert!(albums_a.sections.as_deref().unwrap_or_default().is_empty());
    assert_eq!(
        library
            .store
            .locate_album(&AlbumsLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Plays),
                as_of_ms: None,
                target: AlbumLocateTarget::Prefix {
                    text: "a".to_owned(),
                },
            })
            .unwrap()
            .index,
        None
    );
    let mut all_album_ids: Vec<_> = album_rows(&library, &params(None))
        .into_iter()
        .map(|a| a.album)
        .collect();
    let mut ordered_album_ids: Vec<_> = albums_a.items.iter().map(|a| a.album).collect();
    all_album_ids.sort_by_key(|a| a.id());
    ordered_album_ids.sort_by_key(|a| a.id());
    assert_eq!(all_album_ids, ordered_album_ids);
}

#[test]
fn a_figure_or_a_set_no_list_takes_is_refused() {
    let library = library(3);
    let id = crate::Id::from_bytes([1; 16]);
    for predicate in [
        Predicate::RatedAtLeast { rating: 0 },
        Predicate::RatedAtLeast { rating: 101 },
        Predicate::Tracks {
            track_ids: vec![id.into(); ritornel_contract::MAX_FILTER_IDS + 1],
        },
    ] {
        let refused = library.store.list_tracks(&narrowed(predicate.clone()));
        assert!(
            matches!(refused, Err(crate::list::ListError::Invalid(_))),
            "{predicate:?}"
        );
    }
    for predicate in [
        Predicate::AddedWithin { days: 0 },
        Predicate::PlayedWithin { days: 0 },
        Predicate::Tracks {
            track_ids: vec![id.into()],
        },
    ] {
        let refused = library.store.list_albums(&narrowed(predicate.clone()));
        assert!(
            matches!(refused, Err(crate::list::ListError::Invalid(_))),
            "{predicate:?}"
        );
    }
    let refused = library
        .store
        .list_artists(&narrowed(Predicate::AddedWithin { days: 1 }));
    assert!(
        matches!(refused, Err(crate::list::ListError::Invalid(_))),
        "{refused:?}"
    );
    // An age past the clock's start is every song there is.
    let ever = narrowed(Predicate::AddedWithin { days: u32::MAX });
    assert_eq!(
        song_rows(&library, &ever).len(),
        song_rows(&library, &params(None)).len()
    );
}

#[test]
fn searching_by_joined_words_returns_a_merged_recording_once() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("A/1.flac", "a.flac");
    rig.put("B/1.flac", "a.retagged.flac");
    rig.put("Loose/Other Song.wav", "a.wav");
    rig.scan();
    rig.library
        .write(
            crate::WriteRequest {
                method: "test.write",
                command: None,
                client: None,
            },
            |write| {
                write.connection().execute_batch(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
          SELECT id, 'recording', (SELECT min(id) FROM recording), 1 FROM recording
          WHERE id <> (SELECT min(id) FROM recording);
          UPDATE track SET display_title = 'Tin-Field';
          UPDATE search_text SET title = 'tin-field';",
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    for typed in ["ti", "field", "tinfield"] {
        assert_eq!(
            rig.library.search(typed, 10).unwrap().songs.len(),
            1,
            "{typed}"
        );
    }
}

#[test]
fn played_within_fails_closed_while_history_rebuild_pending() {
    let library = library(1);
    library
        .store
        .write(
            WriteRequest {
                method: "test.pending",
                command: None,
                client: None,
            },
            |write| {
                write
                    .connection()
                    .execute("UPDATE library_meta SET history_rebuild_pending = 1", [])?;
                Ok(String::new())
            },
        )
        .unwrap();
    let base = ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::PlayedWithin { days: 30 },
        }),
        ..ListParams::default()
    };
    let with_missing_artist = ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::All {
                of: vec![
                    Predicate::ByArtist {
                        artist_id: Id::from_bytes([0xee; 16]).into(),
                    },
                    Predicate::PlayedWithin { days: 30 },
                ],
            },
        }),
        ..ListParams::default()
    };
    for q in [&base, &with_missing_artist] {
        for err in [
            library.store.list_tracks(q).unwrap_err(),
            library.store.list_albums(q).unwrap_err(),
        ] {
            assert!(
                matches!(
                    err,
                    crate::list::ListError::Engine(crate::Error::HistoryRebuilding)
                ),
                "expected HistoryRebuilding, got {err:?}"
            );
        }
    }
}

#[test]
fn undoing_sole_play_of_unrated_recording_emits_zero_totals() {
    use crate::history_tests::import_store_tests::stream;

    let library = library(12);
    let song = tracks_page(&library, &params(None))
        .items
        .into_iter()
        .find(|s| s.release_id.is_some() && s.title.is_some() && s.artist_credit.is_some())
        .expect("album track with title and artist");
    let title = song.title.clone().unwrap();
    let artist = song.artist_credit.clone().unwrap().text;
    let album = song.album_title.clone();
    let release_id = song.release_id.unwrap();
    let group_id = albums_page(&library, &params(None))
        .items
        .into_iter()
        .find(|tile| {
            let page = library.store.album_page(tile.album).unwrap().unwrap();
            page.release_id == release_id
        })
        .expect("matching album tile")
        .album;

    let mut row = stream(1_700_000_000_000, 200_000, &title);
    row.artist = artist;
    row.album = album;
    let run = crate::Id::from_bytes([0x55; 16]);
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            run,
            vec![row],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let after_apply = library.store.totals_since(0).unwrap();
    let applied_rec = after_apply
        .recordings
        .iter()
        .find(|r| r.recording_id == song.recording_id)
        .expect("recording total after import");
    assert_eq!(applied_rec.play_count, 1);
    let applied_album = after_apply
        .albums
        .iter()
        .find(|a| a.album == group_id)
        .expect("album total after import");
    assert_eq!(applied_album.play_count, 1);

    let before_undo = after_apply.library_revision;
    library
        .store
        .history()
        .undo_streams(
            WriteRequest {
                method: crate::UNDO_METHOD,
                command: None,
                client: None,
            },
            run,
        )
        .unwrap();

    let after_undo = library.store.totals_since(before_undo).unwrap();
    assert!(after_undo.library_revision > before_undo);
    let zero_rec = after_undo
        .recordings
        .iter()
        .find(|r| r.recording_id == song.recording_id)
        .expect("explicit zero recording total at undo revision");
    assert_eq!(zero_rec.play_count, 0);
    assert_eq!(zero_rec.last_played_at_ms, None);
    assert_eq!(zero_rec.rating, None);
    assert!(!zero_rec.loved);
    assert_eq!(zero_rec.updated_at_revision, after_undo.library_revision);

    let zero_album = after_undo
        .albums
        .iter()
        .find(|a| a.album == group_id)
        .expect("explicit zero album total at undo revision");
    assert_eq!(zero_album.play_count, 0);
    assert_eq!(zero_album.updated_at_revision, after_undo.library_revision);
}

#[test]
fn merged_recording_emits_zero_tombstone_totals_for_merged_entity() {
    use crate::history_tests::import_store_tests::stream;

    let library = library(12);
    let songs: Vec<_> = tracks_page(&library, &params(None))
        .items
        .into_iter()
        .filter(|s| s.title.is_some() && s.artist_credit.is_some())
        .collect();
    let rec_a = songs[0].recording_id;
    let rec_b = songs
        .iter()
        .find(|s| s.recording_id != rec_a)
        .unwrap()
        .recording_id;
    let mut streams = Vec::new();
    for (idx, s) in [
        &songs[0],
        songs.iter().find(|s| s.recording_id == rec_b).unwrap(),
    ]
    .into_iter()
    .enumerate()
    {
        let mut r = stream(
            1_700_000_000_000 + idx as i64 * 1_000_000,
            200_000,
            s.title.as_deref().unwrap(),
        );
        r.artist = s.artist_credit.clone().unwrap().text;
        r.album = s.album_title.clone();
        streams.push(r);
    }
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            crate::Id::from_bytes([0x66; 16]),
            streams,
            "test 1.0".to_owned(),
        )
        .unwrap();

    let before_merge = library.store.totals_since(0).unwrap().library_revision;
    library
        .store
        .write(
            WriteRequest {
                method: "test.merge",
                command: None,
                client: None,
            },
            move |write| {
                write.connection().execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (
                       (SELECT id FROM recording WHERE public_id = ?1),
                       'recording',
                       (SELECT id FROM recording WHERE public_id = ?2),
                       ?3
                     )",
                    (
                        crate::Id::from(rec_a).as_bytes(),
                        crate::Id::from(rec_b).as_bytes(),
                        write.rev(),
                    ),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let delta = library.store.totals_since(before_merge).unwrap();
    let tombstone = delta
        .recordings
        .iter()
        .find(|r| r.recording_id == rec_a)
        .expect("merged recording emitted with zero totals");
    assert_eq!(tombstone.play_count, 0);
    assert_eq!(tombstone.last_played_at_ms, None);
    assert_eq!(tombstone.updated_at_revision, delta.library_revision);
    let successor = delta
        .recordings
        .iter()
        .find(|r| r.recording_id == rec_b)
        .expect("successor recording emitted with combined totals");
    assert_eq!(successor.play_count, 2);
    assert_eq!(successor.updated_at_revision, delta.library_revision);
}

#[test]
fn unmatched_scrobble_losing_placement_emits_zero_recording_and_album_totals() {
    use crate::history_tests::import_store_tests::{batch, record, rig};
    use ritornel_contract::AlbumRef;

    let rig = rig();
    rig.ingest(&batch(
        vec![record(1_700_000_000_000, "Moss Arcade", "Paper Kites", 0)],
        1_699_990_000_000,
        1_700_010_000_000,
    ));
    let song = rig
        .library
        .list_tracks(&params(None))
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .expect("Paper Kites track");
    let group_id: Id = rig
        .library
        .album_page(AlbumRef::Release {
            id: song.release_id.expect("Paper Kites release"),
        })
        .unwrap()
        .expect("Paper Kites album page")
        .release_group_id
        .into();
    let before = rig.library.totals_since(0).unwrap().library_revision;

    // Adding a conflicting recording makes the scrobble doubtful and unbinds it.
    rig.exec(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (990, 'recording', X'09900990099009900990099009900990', ?1);
         INSERT INTO recording
           (id, public_id, display_title, display_artist_credit_id, rev)
         SELECT 990, X'09900990099009900990099009900990', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE display_title = 'Paper Kites' AND id <> 990;
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (991, 'track', X'09910991099109910991099109910991', ?1);
         INSERT INTO track
           (id, public_id, recording_id, release_id, display_title,
            display_artist_credit_id, rev)
         SELECT 991, X'09910991099109910991099109910991', 990, release_id, display_title,
                display_artist_credit_id, ?1
         FROM track WHERE display_title = 'Paper Kites' AND id <> 991;
         INSERT INTO source_item
           (id, public_id, source_instance_id, provider_key, item_kind, current_recording_id,
            first_seen_at_ms, rev)
         SELECT 990, randomblob(16), source_instance_id, 'extra/paper-kites-2.flac', 'file', 990,
                1, ?1
         FROM source_item WHERE item_kind = 'file' LIMIT 1;
         INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
           VALUES (990, 990, 991, 'tags_duration', ?1);",
    );
    rig.library
        .history()
        .match_library_for(rig.account)
        .unwrap();

    let delta = rig.library.totals_since(before).unwrap();
    let rec_zero = delta
        .recordings
        .iter()
        .find(|r| r.recording_id == song.recording_id)
        .expect("explicit zero recording total when scrobble unbinds");
    assert_eq!(rec_zero.play_count, 0);
    assert_eq!(rec_zero.last_played_at_ms, None);
    let album_zero = delta
        .albums
        .iter()
        .find(|a| a.album.id() == group_id)
        .expect("explicit zero album total when scrobble unbinds");
    assert_eq!(album_zero.play_count, 0);
}

#[test]
fn expanding_and_collapsing_release_group_emits_zero_album_tombstones() {
    use crate::history_tests::import_store_tests::stream;
    use ritornel_contract::AlbumRef;

    let library = library(15);
    let song = tracks_page(&library, &params(None))
        .items
        .into_iter()
        .find(|s| s.title.is_some() && s.artist_credit.is_some() && s.release_id.is_some())
        .unwrap();
    let release_id = song.release_id.unwrap();
    let mut r = stream(1_700_000_000_000, 200_000, song.title.as_deref().unwrap());
    r.artist = song.artist_credit.clone().unwrap().text;
    r.album = song.album_title.clone();
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x67; 16]),
            vec![r],
            "test 1.0".to_owned(),
        )
        .unwrap();
    let page = library
        .store
        .album_page(AlbumRef::Release { id: release_id })
        .unwrap()
        .unwrap();
    let group_ref = AlbumRef::ReleaseGroup {
        id: page.release_group_id,
    };
    let release_ref = AlbumRef::Release { id: release_id };
    let before_expand = library.store.totals_since(0).unwrap().library_revision;

    // Expand the group.
    let decision_id = 901_i64;
    library
        .store
        .write(
            WriteRequest {
                method: "test.expand",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let group_key: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_id = ?1",
                    [Id::from(page.release_group_id).as_bytes()],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "UPDATE release_group SET presentation = 'expanded', rev = ?1 WHERE id = ?2",
                    (write.rev(), group_key),
                )?;
                write.invalidate_totals(
                    ritornel_store::TotalsInvalidationKind::ReleaseGroup,
                    group_key,
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (901, randomblob(16), 'group_presentation', 'actor', 'person', ?1, 1,
                             ?2)",
                    (
                        format!("{{\"releaseGroupId\":{group_key},\"presentation\":\"expanded\"}}"),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_and_projection();
                Ok(String::new())
            },
        )
        .unwrap();

    let expanded = library.store.totals_since(before_expand).unwrap();
    let group_tombstone = expanded
        .albums
        .iter()
        .find(|a| a.album == group_ref)
        .expect("collapsed group tile emitted with zero count on expand");
    assert_eq!(group_tombstone.play_count, 0);
    let release_total = expanded
        .albums
        .iter()
        .find(|a| a.album == release_ref)
        .expect("expanded release tile emitted with play count");
    assert_eq!(release_total.play_count, 1);

    // Withdraw the expansion (back to collapsed).
    let before_collapse = expanded.library_revision;
    library
        .store
        .write(
            WriteRequest {
                method: "test.collapse",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let group_key: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_id = ?1",
                    [Id::from(page.release_group_id).as_bytes()],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "UPDATE release_group SET presentation = NULL, rev = ?1 WHERE id = ?2",
                    (write.rev(), group_key),
                )?;
                write.invalidate_totals(
                    ritornel_store::TotalsInvalidationKind::ReleaseGroup,
                    group_key,
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                        decided_at_ms, rev)
                     VALUES (902, randomblob(16), 'withdraw', 'actor', 'person', '{}', ?1, 2, ?2)",
                    (decision_id, write.rev()),
                )?;
                write.advance_catalog_and_projection();
                Ok(String::new())
            },
        )
        .unwrap();

    let collapsed = library.store.totals_since(before_collapse).unwrap();
    let release_tombstone = collapsed
        .albums
        .iter()
        .find(|a| a.album == release_ref)
        .expect("expanded release tile emitted with zero count on collapse");
    assert_eq!(release_tombstone.play_count, 0);
    let group_total = collapsed
        .albums
        .iter()
        .find(|a| a.album == group_ref)
        .expect("collapsed group tile restored with play count");
    assert_eq!(group_total.play_count, 1);
}

#[test]
fn totals_since_exclude_adjustment_emits_zero_and_matches_tracks_list() {
    use crate::history_tests::import_store_tests::stream;

    let library = library(15);
    let song = tracks_page(&library, &params(None))
        .items
        .into_iter()
        .find(|s| s.title.is_some() && s.artist_credit.is_some())
        .unwrap();
    let mut r = stream(1_700_000_000_000, 200_000, song.title.as_deref().unwrap());
    r.artist = song.artist_credit.clone().unwrap().text;
    r.album = song.album_title.clone();
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x68; 16]),
            vec![r],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let listed = tracks_page(&library, &params(None));
    let listed_song = listed
        .items
        .iter()
        .find(|s| s.recording_id == song.recording_id)
        .unwrap();
    let full = library.store.totals_since(0).unwrap();
    let full_rec = full
        .recordings
        .iter()
        .find(|r| r.recording_id == song.recording_id)
        .unwrap();
    assert_eq!(full_rec.play_count, listed_song.play_count);
    assert_eq!(full_rec.last_played_at_ms, listed_song.last_played_at);
    assert_eq!(full_rec.play_count, 1);

    let before_exclude = full.library_revision;
    library
        .store
        .write(
            WriteRequest {
                method: "history.exclude",
                command: None,
                client: None,
            },
            |write| {
                let obs_id: i64 = write.connection().query_row(
                    "SELECT id FROM history_observation WHERE kind = 'stream_import' LIMIT 1",
                    [],
                    |row| row.get(0),
                )?;
                ritornel_history::test_helpers::exclude(
                    write,
                    &[obs_id],
                    "skip",
                    Some("skip"),
                    ritornel_domain::history::PlayRule::CURRENT,
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let after_exclude = library.store.totals_since(before_exclude).unwrap();
    let zero_rec = after_exclude
        .recordings
        .iter()
        .find(|r| r.recording_id == song.recording_id)
        .expect("excluded recording emitted with zero count");
    assert_eq!(zero_rec.play_count, 0);
    assert_eq!(zero_rec.last_played_at_ms, None);
    let listed_after = tracks_page(&library, &params(None))
        .items
        .into_iter()
        .find(|s| s.recording_id == song.recording_id)
        .unwrap();
    assert_eq!(listed_after.play_count, zero_rec.play_count);
    assert_eq!(listed_after.last_played_at, zero_rec.last_played_at_ms);
}

#[test]
fn play_totals_uses_play_event_counted_index() {
    let library = library(5);
    let plan: String = library
        .store
        .read(|conn| {
            let mut stmt = conn.prepare(
                "EXPLAIN QUERY PLAN
                 SELECT coalesce(sr.successor_id, pe.recording_id) AS rec,
                        count(*),
                        max(pe.event_at_utc_ms)
                 FROM play_event pe
                 LEFT JOIN entity_successor sr ON sr.entity_id = pe.recording_id
                 WHERE pe.listener_id = ?1
                   AND pe.counts = 1
                   AND pe.excluded = 0
                   AND pe.recording_id IN (
                     SELECT value FROM json_each(?2)
                     UNION ALL
                     SELECT entity_id FROM entity_successor
                     WHERE successor_id IN (SELECT value FROM json_each(?2))
                   )
                 GROUP BY rec",
            )?;
            let mut rows = stmt.query(rusqlite::params![1_i64, "[1,2]"])?;
            let mut details = Vec::new();
            while let Some(row) = rows.next()? {
                let detail: String = row.get(3)?;
                details.push(detail);
            }
            Ok(details.join("\n"))
        })
        .unwrap();
    assert!(
        plan.contains("play_event_counted"),
        "expected play_event_counted index in query plan, got:\n{plan}"
    );
}

#[test]
fn sort_by_plays_counts_merged_recordings() {
    use crate::history_tests::import_store_tests::stream;

    let library = library(10);
    let songs = tracks_page(&library, &params(None)).items;
    let first = &songs[0];
    let second = songs
        .iter()
        .find(|s| s.recording_id != first.recording_id && s.title.is_some())
        .unwrap();
    let third = songs
        .iter()
        .find(|s| {
            s.recording_id != first.recording_id
                && s.recording_id != second.recording_id
                && s.title.is_some()
        })
        .unwrap();

    // Give `first` 1 play, `second` 1 play, and `third` 1 play before merging
    // `first` into `second` (canonical `second` now has 2 plays > `third`'s 1).
    let mut s1 = stream(1_700_000_000_000, 200_000, first.title.as_deref().unwrap());
    s1.artist = first.artist_credit.clone().unwrap().text;
    s1.album = first.album_title.clone();
    let mut s2 = stream(1_700_000_600_000, 200_000, second.title.as_deref().unwrap());
    s2.artist = second.artist_credit.clone().unwrap().text;
    s2.album = second.album_title.clone();
    let mut s3 = stream(1_700_001_200_000, 200_000, third.title.as_deref().unwrap());
    s3.artist = third.artist_credit.clone().unwrap().text;
    s3.album = third.album_title.clone();
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x69; 16]),
            vec![s1, s2, s3],
            "test 1.0".to_owned(),
        )
        .unwrap();

    // Merge `first.recording_id` into `second.recording_id` (leaving `play_event.recording_id`
    // pointing at `first.recording_id`).
    let first_id = Id::from(first.recording_id);
    let second_id = Id::from(second.recording_id);
    library
        .store
        .write(
            WriteRequest {
                method: "test.merge_recording",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let r1: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [first_id.as_bytes()],
                    |r| r.get(0),
                )?;
                let r2: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [second_id.as_bytes()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (r1, r2, write.rev()),
                )?;
                write.advance_catalog_and_projection();
                Ok(String::new())
            },
        )
        .unwrap();

    let by_plays = tracks_page(&library, &params(Some(SortKey::Plays)));
    assert_eq!(
        by_plays.items[0].recording_id, second.recording_id,
        "canonical merged recording with 2 plays must rank first"
    );
    assert_eq!(by_plays.items[0].play_count, 2);
}

#[test]
fn sort_by_plays_refuses_while_history_rebuild_pending() {
    use crate::list::ListError;

    let library = library(4);
    library
        .store
        .write(
            WriteRequest {
                method: "test.rebuild_mark",
                command: None,
                client: None,
            },
            |write| {
                write.connection().execute(
                    "UPDATE library_meta SET history_rebuild_pending = 1 WHERE id = 1",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let refused = library.store.list_tracks(&params(Some(SortKey::Plays)));
    assert!(matches!(
        refused,
        Err(ListError::Engine(crate::Error::HistoryRebuilding))
    ));
}

#[test]
fn unbind_after_move_emits_zero_recording_and_album_totals() {
    use crate::history_tests::import_store_tests::{batch, record, rig};
    use ritornel_contract::{AlbumRef, ReleaseGroupId};

    let rig = rig();
    rig.ingest(&batch(
        vec![record(1_700_000_000_000, "Moss Arcade", "Paper Kites", 0)],
        1_699_990_000_000,
        1_700_010_000_000,
    ));

    // Retire the original recording's file and add a second recording B
    // ("Paper Kites") on a fresh release/group so `match_library_for` moves
    // the scrobble placement from A to B.
    let rec_b_pid = [0x98_u8; 16];
    let group_b_pid = [0x97_u8; 16];
    rig.exec(
        "UPDATE source_item SET retired_at_ms = 1 WHERE item_kind = 'file';
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (980, 'recording', X'98989898989898989898989898989898', ?1),
                  (981, 'track', X'09810981098109810981098109810981', ?1),
                  (982, 'release', X'09820982098209820982098209820982', ?1),
                  (983, 'release_group', X'97979797979797979797979797979797', ?1);
         INSERT INTO release_group (id, public_id, rev)
           VALUES (983, X'97979797979797979797979797979797', ?1);
         INSERT INTO release
           (id, public_id, release_group_id, display_title, display_artist_credit_id, rev)
         SELECT 982, X'09820982098209820982098209820982', 983, display_title,
                display_artist_credit_id, ?1
         FROM release
         WHERE id = (SELECT release_id FROM track WHERE display_title = 'Paper Kites' LIMIT 1);
         INSERT INTO recording
           (id, public_id, display_title, display_artist_credit_id, rev)
         SELECT 980, X'98989898989898989898989898989898', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE display_title = 'Paper Kites' LIMIT 1;
         INSERT INTO track
           (id, public_id, recording_id, release_id, display_title,
            display_artist_credit_id, rev)
         SELECT 981, X'09810981098109810981098109810981', 980, 982, display_title,
                display_artist_credit_id, ?1
         FROM track WHERE display_title = 'Paper Kites' LIMIT 1;
         INSERT INTO source_item
           (id, public_id, source_instance_id, provider_key, item_kind, current_recording_id,
            first_seen_at_ms, rev)
         SELECT 980, randomblob(16), source_instance_id, 'extra/paper-kites-b.flac', 'file', 980,
                1, ?1
         FROM source_item WHERE item_kind = 'file' LIMIT 1;
         INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
           VALUES (980, 980, 981, 'tags_duration', ?1);",
    );
    rig.library
        .history()
        .match_library_for(rig.account)
        .unwrap();

    let after_move = rig.library.totals_since(0).unwrap();
    let rec_b_id = ritornel_contract::RecordingId::from(Id::from_bytes(rec_b_pid));
    let moved_rec = after_move
        .recordings
        .iter()
        .find(|r| r.recording_id == rec_b_id)
        .expect("moved scrobble plays landed on recording B");
    assert_eq!(moved_rec.play_count, 1);

    // Now add a third conflicting recording C so `match_library_for` unbinds the
    // scrobble after it had moved to B.
    rig.exec(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (990, 'recording', X'09900990099009900990099009900990', ?1),
                  (991, 'track', X'09910991099109910991099109910991', ?1);
         INSERT INTO recording
           (id, public_id, display_title, display_artist_credit_id, rev)
         SELECT 990, X'09900990099009900990099009900990', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE id = 980;
         INSERT INTO track
           (id, public_id, recording_id, release_id, display_title,
            display_artist_credit_id, rev)
         SELECT 991, X'09910991099109910991099109910991', 990, 982, display_title,
                display_artist_credit_id, ?1
         FROM track WHERE id = 981;
         INSERT INTO source_item
           (id, public_id, source_instance_id, provider_key, item_kind, current_recording_id,
            first_seen_at_ms, rev)
         SELECT 990, randomblob(16), source_instance_id, 'extra/paper-kites-c.flac', 'file', 990,
                1, ?1
         FROM source_item WHERE item_kind = 'file' LIMIT 1;
         INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
           VALUES (990, 990, 991, 'tags_duration', ?1);",
    );
    rig.library
        .history()
        .match_library_for(rig.account)
        .unwrap();

    let delta = rig
        .library
        .totals_since(after_move.library_revision)
        .unwrap();
    let zero_b = delta
        .recordings
        .iter()
        .find(|r| r.recording_id == rec_b_id)
        .expect("explicit zero recording total when moved scrobble unbinds from B");
    assert_eq!(zero_b.play_count, 0);
    assert_eq!(zero_b.last_played_at_ms, None);
    let group_b_ref = AlbumRef::ReleaseGroup {
        id: ReleaseGroupId::from(Id::from_bytes(group_b_pid)),
    };
    let zero_album = delta
        .albums
        .iter()
        .find(|a| a.album == group_b_ref)
        .expect("explicit zero album total when moved scrobble unbinds from B");
    assert_eq!(zero_album.play_count, 0);
}

#[test]
fn separate_tx_release_group_collapse_emits_zero_release_tombstones() {
    use crate::history_tests::import_store_tests::stream;
    use crate::scan_tests::Rig;
    use ritornel_contract::AlbumRef;

    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.scan();
    let song = rig
        .library
        .list_tracks(&params(None))
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .expect("Paper Kites track");
    let release_id = song.release_id.expect("Paper Kites release");
    let mut r = stream(1_700_000_000_000, 200_000, "Paper Kites");
    r.artist = song.artist_credit.clone().unwrap().text;
    r.album = song.album_title.clone();
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x68; 16]),
            vec![r],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let page = rig
        .library
        .album_page(AlbumRef::Release { id: release_id })
        .unwrap()
        .expect("album page");
    let group_ref = AlbumRef::ReleaseGroup {
        id: page.release_group_id,
    };
    let release_ref = AlbumRef::Release { id: release_id };

    // Tx 1: record `group_presentation` decision (`expanded`); projection runs in Tx 2.
    let expand_decision_id = 911_i64;
    rig.library
        .write(
            WriteRequest {
                method: "test.decide_expand",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let group_key: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_id = ?1",
                    [Id::from(page.release_group_id).as_bytes()],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (?1, randomblob(16), 'group_presentation', 'actor', 'person', ?2, 1,
                             ?3)",
                    (
                        expand_decision_id,
                        format!("{{\"releaseGroupId\":{group_key},\"presentation\":\"expanded\"}}"),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.project_expand",
            command: None,
            client: None,
        })
        .unwrap();

    // Tx 3 (rev D): record `withdraw` decision (still expanded until projection runs).
    rig.library
        .write(
            WriteRequest {
                method: "test.decide_collapse",
                command: None,
                client: None,
            },
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                        decided_at_ms, rev)
                     VALUES (912, randomblob(16), 'withdraw', 'actor', 'person', '{}', ?1, 2, ?2)",
                    (expand_decision_id, write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    let decision_rev = rig.library.totals_since(0).unwrap().library_revision;

    // Tx 4 (rev D+1): catalog projection applies the collapse.
    rig.library
        .resolve(WriteRequest {
            method: "test.project_collapse",
            command: None,
            client: None,
        })
        .unwrap();

    let collapsed = rig.library.totals_since(decision_rev).unwrap();
    assert!(collapsed.library_revision > decision_rev);
    let release_tombstone = collapsed
        .albums
        .iter()
        .find(|a| a.album == release_ref)
        .expect("totalsSince(D) emits 0 tombstone for collapsed release tile");
    assert_eq!(release_tombstone.play_count, 0);
    let group_total = collapsed
        .albums
        .iter()
        .find(|a| a.album == group_ref)
        .expect("totalsSince(D) emits updated collapsed release_group tile");
    assert_eq!(group_total.play_count, 1);
}

#[test]
fn retiring_one_edition_updates_surviving_collapsed_group_totals() {
    use crate::history_tests::import_store_tests::stream;
    use crate::scan_tests::Rig;
    use ritornel_contract::{AlbumRef, ReleaseGroupId};

    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.scan();
    let base_song = rig
        .library
        .list_tracks(&params(None))
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .unwrap();
    let page = rig
        .library
        .album_page(AlbumRef::Release {
            id: base_song.release_id.unwrap(),
        })
        .unwrap()
        .unwrap();
    let group_pid = Id::from(page.release_group_id);

    // Add a second edition in the same collapsed group holding its own disjoint recording,
    // plus 2 plays on edition 1 and 3 plays on edition 2.
    rig.library
        .write(
            WriteRequest {
                method: "test.second_edition",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let (group_id, credit_id): (i64, i64) = conn.query_row(
                    "SELECT rg.id, r.display_artist_credit_id
                     FROM release_group rg
                     JOIN release r ON r.release_group_id = rg.id
                     WHERE rg.public_id = ?1 LIMIT 1",
                    [group_pid.as_bytes()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let rev = write.rev();
                conn.execute_batch(&format!(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                       VALUES (700, 'recording', X'07000700070007000700070007000700', {rev}),
                              (701, 'release', X'07010701070107010701070107010701', {rev}),
                              (702, 'track', X'07020702070207020702070207020702', {rev});
                     INSERT INTO recording
                       (id, public_id, display_title, display_artist_credit_id, rev)
                     VALUES (700, X'07000700070007000700070007000700', 'Edition 2 Track',
                             {credit_id}, {rev});
                     INSERT INTO release
                       (id, public_id, release_group_id, display_title, display_artist_credit_id,
                        rev)
                     VALUES (701, X'07010701070107010701070107010701', {group_id},
                             'Tin Weather Deluxe', {credit_id}, {rev});
                     INSERT INTO track
                       (id, public_id, recording_id, release_id, display_title,
                        display_artist_credit_id, rev)
                     VALUES (702, X'07020702070207020702070207020702', 700, 701,
                             'Edition 2 Track', {credit_id}, {rev});
                     INSERT INTO source_item
                       (id, public_id, source_instance_id, provider_key, item_kind,
                        current_recording_id, first_seen_at_ms, rev)
                     SELECT 700, randomblob(16), source_instance_id, 'extra/edition2.flac',
                            'file', 700, 1, {rev}
                     FROM source_item WHERE item_kind = 'file' LIMIT 1;
                     INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                       VALUES (700, 700, 702, 'tags_duration', {rev});"
                ))?;
                Ok(String::new())
            },
        )
        .unwrap();
    let artist_text = base_song.artist_credit.clone().unwrap().text;
    let mut streams = Vec::new();
    for i in 0..2 {
        let mut s = stream(1_700_000_000_000 + i * 600_000, 200_000, "Paper Kites");
        s.artist = artist_text.clone();
        s.album = base_song.album_title.clone();
        streams.push(s);
    }
    for i in 0..3 {
        let mut s = stream(1_700_002_000_000 + i * 600_000, 200_000, "Edition 2 Track");
        s.artist = artist_text.clone();
        s.album = Some("Tin Weather Deluxe".to_owned());
        streams.push(s);
    }
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x71; 16]),
            streams,
            "test 1.0".to_owned(),
        )
        .unwrap();

    let before_retire = rig.library.totals_since(0).unwrap().library_revision;
    let file_item_1: i64 = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM source_item WHERE item_kind = 'file' AND id <> 700 LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    rig.library
        .record(
            WriteRequest {
                method: "scan.step",
                command: None,
                client: None,
            },
            rig.main.row,
            vec![crate::scan_store::RecordOp::Displace(file_item_1)],
            String::new(),
        )
        .unwrap();

    let delta = rig.library.totals_since(before_retire).unwrap();
    let group_ref = AlbumRef::ReleaseGroup {
        id: ReleaseGroupId::from(group_pid),
    };
    let group_total = delta
        .albums
        .iter()
        .find(|a| a.album == group_ref)
        .expect("surviving collapsed group emitted with edition 2 count");
    assert_eq!(group_total.play_count, 3);
}

#[test]
fn batched_history_rebuild_invalidates_moved_recordings() {
    use crate::history_tests::import_store_tests::stream;

    let library = library(10);
    let songs: Vec<_> = tracks_page(&library, &params(None))
        .items
        .into_iter()
        .filter(|s| s.title.is_some() && s.artist_credit.is_some())
        .collect();
    let rec_a = songs[0].recording_id;
    let rec_b = songs
        .iter()
        .find(|s| s.recording_id != rec_a)
        .unwrap()
        .clone();
    let mut r = stream(
        1_700_000_000_000,
        200_000,
        songs[0].title.as_deref().unwrap(),
    );
    r.artist = songs[0].artist_credit.clone().unwrap().text;
    r.album = songs[0].album_title.clone();
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x72; 16]),
            vec![r],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let before_rebuild = library.store.totals_since(0).unwrap().library_revision;
    let rec_b_id = Id::from(rec_b.recording_id);
    let track_b_id = Id::from(rec_b.track_id);
    // Simulate placement moving to B (without rebinding plays yet), then run
    // batched `history.rebuild` so `commit_batch` drops A's play and creates B's.
    library
        .store
        .write(
            WriteRequest {
                method: "test.move_placement_only",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rec_b_row: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [rec_b_id.as_bytes()],
                    |r| r.get(0),
                )?;
                let track_b_row: i64 = conn.query_row(
                    "SELECT id FROM track WHERE public_id = ?1",
                    [track_b_id.as_bytes()],
                    |r| r.get(0),
                )?;
                // Update placement while keeping `placement.rev` old so only
                // `commit_batch`'s `play_event` drop invalidates A.
                conn.execute(
                    "UPDATE placement SET recording_id = ?1, track_id = ?2, by_user = 1
                     WHERE source_item_id IN (SELECT source_item_id FROM play_event)",
                    (rec_b_row, track_b_row),
                )?;
                conn.execute(
                    "UPDATE source_item SET current_recording_id = ?1
                     WHERE id IN (SELECT source_item_id FROM play_event)",
                    [rec_b_row],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    library
        .store
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |r| r.changed.to_string(),
        )
        .unwrap();

    let delta = library.store.totals_since(before_rebuild).unwrap();
    let zero_a = delta
        .recordings
        .iter()
        .find(|e| e.recording_id == rec_a)
        .expect("batched rebuild invalidates old recording A");
    assert_eq!(zero_a.play_count, 0);
    let updated_b = delta
        .recordings
        .iter()
        .find(|e| e.recording_id == rec_b.recording_id)
        .expect("batched rebuild updates new recording B");
    assert_eq!(updated_b.play_count, 1);
}

#[test]
fn resolver_release_group_move_and_merge_withdraw_invalidate_totals() {
    use crate::history_tests::import_store_tests::stream;
    use crate::scan_tests::Rig;
    use ritornel_contract::{AlbumRef, ReleaseGroupId};

    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};

    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.put("Elsewhere/01 Side Track.flac", "g1.flac");
    let mut tags = Tag::new(TagType::VorbisComments);
    tags.insert_text(ItemKey::TrackTitle, "Side Track".into());
    tags.insert_text(ItemKey::AlbumArtist, "Elsewhere Band".into());
    tags.insert_text(ItemKey::TrackArtist, "Elsewhere Band".into());
    tags.insert_text(ItemKey::AlbumTitle, "Side Album".into());
    tags.save_to_path(
        rig.root().join("Elsewhere/01 Side Track.flac"),
        Default::default(),
    )
    .unwrap();
    rig.scan();

    let tracks = rig.library.list_tracks(&params(None)).unwrap().items;
    let song_a = tracks
        .iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .unwrap();
    let song_b = tracks
        .iter()
        .find(|s| s.recording_id != song_a.recording_id)
        .unwrap();
    let mut sa = stream(1_700_000_000_000, 200_000, song_a.title.as_deref().unwrap());
    sa.artist = song_a.artist_credit.clone().unwrap().text;
    sa.album = song_a.album_title.clone();
    let mut sb = stream(1_700_000_600_000, 200_000, song_b.title.as_deref().unwrap());
    sb.artist = song_b.artist_credit.clone().unwrap().text;
    sb.album = song_b.album_title.clone();
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x73; 16]),
            vec![sa, sb],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let rel_a = song_a.release_id.unwrap();
    let rel_b = song_b.release_id.unwrap();
    let page_a = rig
        .library
        .album_page(AlbumRef::Release { id: rel_a })
        .unwrap()
        .unwrap();
    let page_b = rig
        .library
        .album_page(AlbumRef::Release { id: rel_b })
        .unwrap()
        .unwrap();
    let group_a = AlbumRef::ReleaseGroup {
        id: page_a.release_group_id,
    };
    let group_b = AlbumRef::ReleaseGroup {
        id: page_b.release_group_id,
    };
    assert_ne!(group_a, group_b);

    // 1. Move release B into group A via real `release_group_choice` + `resolve`.
    let before_move = rig.library.totals_since(0).unwrap().library_revision;
    let rel_b_pid = Id::from(rel_b);
    let grp_a_pid = Id::from(page_a.release_group_id);
    rig.library
        .write(
            WriteRequest {
                method: "test.decide_group_move",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rel_b_row: i64 = conn.query_row(
                    "SELECT id FROM release WHERE public_id = ?1",
                    [rel_b_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let grp_a_row: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_id = ?1",
                    [grp_a_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (920, randomblob(16), 'release_group_choice', 'actor', 'person', ?1, 1,
                             ?2)",
                    (
                        format!("{{\"releaseId\":{rel_b_row},\"releaseGroupId\":{grp_a_row}}}"),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.project_group_move",
            command: None,
            client: None,
        })
        .unwrap();
    let moved = rig.library.totals_since(before_move).unwrap();
    let old_b_tile = moved
        .albums
        .iter()
        .find(|a| a.album == group_b)
        .expect("old emptied group B emitted with 0");
    assert_eq!(old_b_tile.play_count, 0);
    let new_a_tile = moved
        .albums
        .iter()
        .find(|a| a.album == group_a)
        .expect("destination group A emitted with combined plays");
    assert_eq!(new_a_tile.play_count, 2);

    // 2. Merge recording A into recording B via real `entity_merge` + `resolve`,
    // then withdraw the merge and verify `totalsSince` restores both recordings.
    let rec_a_pid = Id::from(song_a.recording_id);
    let rec_b_pid = Id::from(song_b.recording_id);
    rig.library
        .write(
            WriteRequest {
                method: "test.decide_merge",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rec_a_row: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [rec_a_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let rec_b_row: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [rec_b_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (921, randomblob(16), 'entity_merge', 'actor', 'person', ?1, 2, ?2)",
                    (
                        format!(
                            "{{\"entityKind\":\"recording\",\"fromEntityId\":{rec_a_row},\
                             \"toEntityId\":{rec_b_row}}}"
                        ),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.project_merge",
            command: None,
            client: None,
        })
        .unwrap();
    let after_merge = rig.library.totals_since(0).unwrap();
    assert_eq!(
        after_merge
            .recordings
            .iter()
            .find(|r| r.recording_id == song_b.recording_id)
            .unwrap()
            .play_count,
        2
    );

    rig.library
        .write(
            WriteRequest {
                method: "test.withdraw_merge",
                command: None,
                client: None,
            },
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                        decided_at_ms, rev)
                     VALUES (922, randomblob(16), 'withdraw', 'actor', 'person', '{}', 921, 3, ?1)",
                    [write.rev()],
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.project_withdraw_merge",
            command: None,
            client: None,
        })
        .unwrap();

    let after_withdraw = rig
        .library
        .totals_since(after_merge.library_revision)
        .unwrap();
    assert_eq!(
        after_withdraw
            .recordings
            .iter()
            .find(|r| r.recording_id == song_a.recording_id)
            .expect("withdrawn merge source recording A restored")
            .play_count,
        1
    );
    assert_eq!(
        after_withdraw
            .recordings
            .iter()
            .find(|r| r.recording_id == song_b.recording_id)
            .expect("withdrawn merge target recording B updated")
            .play_count,
        1
    );
    let _ = ReleaseGroupId::from(page_a.release_group_id);
}

#[test]
fn mid_pagination_file_retire_advances_list_catalog_revision() {
    use crate::scan_tests::Rig;

    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};

    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.put("Elsewhere/01 Side Track.flac", "g1.flac");
    let mut tags = Tag::new(TagType::VorbisComments);
    tags.insert_text(ItemKey::TrackTitle, "Side Track".into());
    tags.insert_text(ItemKey::AlbumArtist, "Elsewhere Band".into());
    tags.insert_text(ItemKey::TrackArtist, "Elsewhere Band".into());
    tags.insert_text(ItemKey::AlbumTitle, "Side Album".into());
    tags.save_to_path(
        rig.root().join("Elsewhere/01 Side Track.flac"),
        Default::default(),
    )
    .unwrap();
    rig.scan();

    let page1 = rig
        .library
        .list_tracks(&ListParams {
            limit: Some(1),
            offset: 0,
            ..ListParams::default()
        })
        .unwrap();
    assert_eq!(page1.total, 2);

    let first_item: i64 = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT si.id FROM source_item si
                 JOIN placement p ON p.source_item_id = si.id
                 WHERE si.item_kind = 'file' ORDER BY si.id LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    // Retire one file via scan_store WITHOUT running resolver yet:
    // `projected_catalog_revision` stays behind, while page `catalog_revision`
    // must still advance so page 2 detects drift.
    let proj_before: i64 = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT projected_catalog_revision FROM library_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    rig.library
        .record(
            WriteRequest {
                method: "scan.step",
                command: None,
                client: None,
            },
            rig.main.row,
            vec![crate::scan_store::RecordOp::Displace(first_item)],
            String::new(),
        )
        .unwrap();
    let proj_after: i64 = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT projected_catalog_revision FROM library_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(proj_after, proj_before);

    let page2 = rig
        .library
        .list_tracks(&ListParams {
            limit: Some(1),
            offset: 1,
            ..ListParams::default()
        })
        .unwrap();
    assert!(
        page2.catalog_revision > page1.catalog_revision,
        "mid-pagination retire must advance catalogRevision ({} -> {})",
        page1.catalog_revision,
        page2.catalog_revision
    );
}

#[test]
fn totals_since_zero_matches_incremental_updated_at() {
    use crate::history_tests::import_store_tests::stream;
    use crate::scan_tests::Rig;
    use ritornel_contract::AlbumRef;

    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.scan();
    let song = rig.library.list_tracks(&params(None)).unwrap().items[0].clone();
    let release_id = song.release_id.unwrap();
    let mut r = stream(1_700_000_000_000, 200_000, song.title.as_deref().unwrap());
    r.artist = song.artist_credit.clone().unwrap().text;
    r.album = song.album_title.clone();
    let after_play = rig
        .library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x74; 16]),
            vec![r],
            "test 1.0".to_owned(),
        )
        .unwrap();
    let play_rev = rig.library.totals_since(0).unwrap().library_revision;
    let _ = after_play;

    let page = rig
        .library
        .album_page(AlbumRef::Release { id: release_id })
        .unwrap()
        .unwrap();
    rig.library
        .write(
            WriteRequest {
                method: "test.decide_expand",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let group_key: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_id = ?1",
                    [Id::from(page.release_group_id).as_bytes()],
                    |row| row.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (930, randomblob(16), 'group_presentation', 'actor', 'person', ?1, 1,
                             ?2)",
                    (
                        format!("{{\"releaseGroupId\":{group_key},\"presentation\":\"expanded\"}}"),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.project_expand",
            command: None,
            client: None,
        })
        .unwrap();

    let full = rig.library.totals_since(0).unwrap();
    let inc = rig.library.totals_since(play_rev).unwrap();
    let release_ref = AlbumRef::Release { id: release_id };
    let full_tile = full.albums.iter().find(|a| a.album == release_ref).unwrap();
    let inc_tile = inc.albums.iter().find(|a| a.album == release_ref).unwrap();
    assert_eq!(full_tile.updated_at_revision, inc_tile.updated_at_revision);
    assert!(full_tile.updated_at_revision > play_rev);
}

#[test]
fn totals_since_rejects_future_revision() {
    let library = library(2);
    let rev = library.store.totals_since(0).unwrap().library_revision;
    let err = library.store.totals_since(rev + 10);
    assert!(matches!(err, Err(crate::Error::Invalid(_))));
}

#[test]
fn incremental_totals_since_matches_full_snapshot_across_transitions() {
    use crate::history_tests::import_store_tests::{batch, record, rig, stream};
    use crate::scan_tests::Rig as ScanRig;
    use ritornel_contract::{AlbumRef, LinkTotalsSince, RecordingId};
    use std::collections::{BTreeMap, HashMap};

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecSnap {
        play_count: u64,
        last_played_at_ms: Option<i64>,
        rating: Option<u32>,
        loved: bool,
        updated_at_revision: u64,
    }

    fn apply_delta(
        recs: &mut BTreeMap<RecordingId, RecSnap>,
        albums: &mut HashMap<AlbumRef, (u64, u64)>,
        delta: LinkTotalsSince,
    ) {
        for r in delta.recordings {
            recs.insert(
                r.recording_id,
                RecSnap {
                    play_count: r.play_count,
                    last_played_at_ms: r.last_played_at_ms,
                    rating: r.rating,
                    loved: r.loved,
                    updated_at_revision: r.updated_at_revision,
                },
            );
        }
        for a in delta.albums {
            albums.insert(a.album, (a.play_count, a.updated_at_revision));
        }
    }

    fn assert_equiv(
        lib: &crate::LibraryStore,
        recs: &BTreeMap<RecordingId, RecSnap>,
        albums: &HashMap<AlbumRef, (u64, u64)>,
    ) {
        let full = lib.totals_since(0).unwrap();
        let mut full_recs = BTreeMap::new();
        let mut full_albums = HashMap::new();
        apply_delta(&mut full_recs, &mut full_albums, full);
        assert_eq!(recs, &full_recs);
        assert_eq!(albums, &full_albums);
    }

    // Leg A: import_store rig (streams, scrobbles, merge, batched rebuild, unbind-after-move).
    let rig = rig();
    let songs = rig.library.list_tracks(&params(None)).unwrap().items;
    let first = songs
        .iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .unwrap()
        .clone();
    let other = songs
        .iter()
        .find(|s| s.recording_id != first.recording_id && s.title.is_some())
        .unwrap()
        .clone();

    let mut recs = BTreeMap::new();
    let mut albums = HashMap::new();
    let mut cursor = 0_u64;
    let mut s1 = stream(1_700_000_000_000, 200_000, other.title.as_deref().unwrap());
    s1.artist = other.artist_credit.clone().unwrap().text;
    s1.album = other.album_title.clone();
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x75; 16]),
            vec![s1],
            "test 1.0".to_owned(),
        )
        .unwrap();
    let delta = rig.library.totals_since(cursor).unwrap();
    cursor = delta.library_revision;
    apply_delta(&mut recs, &mut albums, delta);
    assert_equiv(&rig.library, &recs, &albums);

    rig.ingest(&batch(
        vec![record(1_700_000_600_000, "Moss Arcade", "Paper Kites", 0)],
        1_699_990_000_000,
        1_700_010_000_000,
    ));
    let delta = rig.library.totals_since(cursor).unwrap();
    cursor = delta.library_revision;
    apply_delta(&mut recs, &mut albums, delta);
    assert_equiv(&rig.library, &recs, &albums);

    let first_pid = Id::from(first.recording_id);
    let other_pid = Id::from(other.recording_id);
    rig.library
        .write(
            WriteRequest {
                method: "test.matrix_merge",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let r1: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [first_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let r2: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [other_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?1, 'recording', ?2, ?3)",
                    (r1, r2, write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let delta = rig.library.totals_since(cursor).unwrap();
    cursor = delta.library_revision;
    apply_delta(&mut recs, &mut albums, delta);
    assert_equiv(&rig.library, &recs, &albums);

    rig.library
        .history()
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |r| r.changed.to_string(),
        )
        .unwrap();
    let delta = rig.library.totals_since(cursor).unwrap();
    cursor = delta.library_revision;
    apply_delta(&mut recs, &mut albums, delta);
    assert_equiv(&rig.library, &recs, &albums);

    rig.exec(
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (995, 'recording', X'09950995099509950995099509950995', ?1),
                  (996, 'track', X'09960996099609960996099609960996', ?1);
         INSERT INTO recording
           (id, public_id, display_title, display_artist_credit_id, rev)
         SELECT 995, X'09950995099509950995099509950995', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE display_title = 'Paper Kites' LIMIT 1;
         INSERT INTO track
           (id, public_id, recording_id, release_id, display_title,
            display_artist_credit_id, rev)
         SELECT 996, X'09960996099609960996099609960996', 995, release_id, display_title,
                display_artist_credit_id, ?1
         FROM track WHERE display_title = 'Paper Kites' LIMIT 1;
         INSERT INTO source_item
           (id, public_id, source_instance_id, provider_key, item_kind, current_recording_id,
            first_seen_at_ms, rev)
         SELECT 995, randomblob(16), source_instance_id, 'extra/pk-matrix.flac', 'file', 995,
                1, ?1
         FROM source_item WHERE item_kind = 'file' LIMIT 1;
         INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
           VALUES (995, 995, 996, 'tags_duration', ?1);",
    );
    rig.library
        .history()
        .match_library_for(rig.account)
        .unwrap();
    let delta = rig.library.totals_since(cursor).unwrap();
    let before_sole_undo = delta.library_revision;
    apply_delta(&mut recs, &mut albums, delta);
    assert_equiv(&rig.library, &recs, &albums);

    // Undo the sole play of an unrated third recording and verify zero
    // tombstones stay identical across incremental and `sinceRevision = 0`.
    let third = songs
        .iter()
        .find(|s| {
            s.recording_id != first.recording_id
                && s.recording_id != other.recording_id
                && s.title.is_some()
        })
        .unwrap()
        .clone();
    let third_run = Id::from_bytes([0x77; 16]);
    let mut s_third = stream(1_700_001_200_000, 200_000, third.title.as_deref().unwrap());
    s_third.artist = third.artist_credit.clone().unwrap().text;
    s_third.album = third.album_title.clone();
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            third_run,
            vec![s_third],
            "test 1.0".to_owned(),
        )
        .unwrap();
    let delta = rig.library.totals_since(before_sole_undo).unwrap();
    let cur_undo = delta.library_revision;
    apply_delta(&mut recs, &mut albums, delta);
    assert_equiv(&rig.library, &recs, &albums);

    rig.library
        .history()
        .undo_streams(
            WriteRequest {
                method: crate::UNDO_METHOD,
                command: None,
                client: None,
            },
            third_run,
        )
        .unwrap();
    let delta = rig.library.totals_since(cur_undo).unwrap();
    apply_delta(&mut recs, &mut albums, delta);
    assert_eq!(recs.get(&third.recording_id).unwrap().play_count, 0);
    assert_equiv(&rig.library, &recs, &albums);

    // Leg B: resolver rig (merge+withdraw, release-group move, edition retire).
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};

    let mut scan_rig = ScanRig::new();
    scan_rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    scan_rig.put("Elsewhere/01 Side Track.flac", "g1.flac");
    let mut tags = Tag::new(TagType::VorbisComments);
    tags.insert_text(ItemKey::TrackTitle, "Side Track".into());
    tags.insert_text(ItemKey::AlbumArtist, "Elsewhere Band".into());
    tags.insert_text(ItemKey::TrackArtist, "Elsewhere Band".into());
    tags.insert_text(ItemKey::AlbumTitle, "Side Album".into());
    tags.save_to_path(
        scan_rig.root().join("Elsewhere/01 Side Track.flac"),
        Default::default(),
    )
    .unwrap();
    scan_rig.scan();
    let scan_songs = scan_rig.library.list_tracks(&params(None)).unwrap().items;
    let song_a = scan_songs
        .iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .unwrap()
        .clone();
    let song_b = scan_songs
        .iter()
        .find(|s| s.recording_id != song_a.recording_id)
        .unwrap()
        .clone();
    let mut sa = stream(1_700_000_000_000, 200_000, song_a.title.as_deref().unwrap());
    sa.artist = song_a.artist_credit.clone().unwrap().text;
    sa.album = song_a.album_title.clone();
    let mut sb = stream(1_700_000_600_000, 200_000, song_b.title.as_deref().unwrap());
    sb.artist = song_b.artist_credit.clone().unwrap().text;
    sb.album = song_b.album_title.clone();
    scan_rig
        .library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x76; 16]),
            vec![sa, sb],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let mut recs_b = BTreeMap::new();
    let mut albums_b = HashMap::new();
    let d0 = scan_rig.library.totals_since(0).unwrap();
    let mut cur_b = d0.library_revision;
    apply_delta(&mut recs_b, &mut albums_b, d0);
    assert_equiv(&scan_rig.library, &recs_b, &albums_b);

    let rec_a_pid = Id::from(song_a.recording_id);
    let rec_b_pid = Id::from(song_b.recording_id);
    let rel_b_pid = Id::from(song_b.release_id.unwrap());
    let grp_a_pid = Id::from(
        scan_rig
            .library
            .album_page(AlbumRef::Release {
                id: song_a.release_id.unwrap(),
            })
            .unwrap()
            .unwrap()
            .release_group_id,
    );
    scan_rig
        .library
        .write(
            WriteRequest {
                method: "test.matrix_decisions",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rec_a_row: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [rec_a_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let rec_b_row: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_id = ?1",
                    [rec_b_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let rel_b_row: i64 = conn.query_row(
                    "SELECT id FROM release WHERE public_id = ?1",
                    [rel_b_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let grp_a_row: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_id = ?1",
                    [grp_a_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (940, randomblob(16), 'entity_merge', 'actor', 'person', ?1, 1, ?2)",
                    (
                        format!(
                            "{{\"entityKind\":\"recording\",\"fromEntityId\":{rec_a_row},\
                             \"toEntityId\":{rec_b_row}}}"
                        ),
                        write.rev(),
                    ),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (941, randomblob(16), 'release_group_choice', 'actor', 'person', ?1,
                             2, ?2)",
                    (
                        format!("{{\"releaseId\":{rel_b_row},\"releaseGroupId\":{grp_a_row}}}"),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    scan_rig
        .library
        .resolve(WriteRequest {
            method: "test.matrix_project_1",
            command: None,
            client: None,
        })
        .unwrap();
    let d1 = scan_rig.library.totals_since(cur_b).unwrap();
    cur_b = d1.library_revision;
    apply_delta(&mut recs_b, &mut albums_b, d1);
    assert_equiv(&scan_rig.library, &recs_b, &albums_b);

    // Withdraw merge and retire one edition.
    scan_rig
        .library
        .write(
            WriteRequest {
                method: "test.matrix_withdraw",
                command: None,
                client: None,
            },
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                        decided_at_ms, rev)
                     VALUES (942, randomblob(16), 'withdraw', 'actor', 'person', '{}', 940, 3, ?1)",
                    [write.rev()],
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    scan_rig
        .library
        .resolve(WriteRequest {
            method: "test.matrix_project_2",
            command: None,
            client: None,
        })
        .unwrap();
    let d2 = scan_rig.library.totals_since(cur_b).unwrap();
    cur_b = d2.library_revision;
    apply_delta(&mut recs_b, &mut albums_b, d2);
    assert_equiv(&scan_rig.library, &recs_b, &albums_b);

    let item_a: i64 = scan_rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM source_item WHERE item_kind = 'file' ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    scan_rig
        .library
        .record(
            WriteRequest {
                method: "scan.step",
                command: None,
                client: None,
            },
            scan_rig.main.row,
            vec![crate::scan_store::RecordOp::Displace(item_a)],
            String::new(),
        )
        .unwrap();
    let d3 = scan_rig.library.totals_since(cur_b).unwrap();
    apply_delta(&mut recs_b, &mut albums_b, d3);
    assert_equiv(&scan_rig.library, &recs_b, &albums_b);
}

#[test]
fn list_stamp_advances_when_retire_and_resolve_collide() {
    use crate::scan_tests::Rig as ScanRig;

    let mut rig = ScanRig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.scan();
    let item: i64 = rig
        .one("SELECT id FROM source_item WHERE item_kind = 'file'")
        .parse()
        .unwrap();

    // Write a replacement file onto disk and retire the placed file in one
    // scan write: `'reachability'` and `catalog_revision` both become that
    // commit's revision, while projection stays unrun.
    rig.put("Elsewhere/07 Night Drives.flac", "b.compilation.flac");
    let path = "Elsewhere/07 Night Drives.flac";
    let metadata = std::fs::metadata(rig.root().join(path)).unwrap();
    let payload = crate::media::read_file(
        &rig.root(),
        path,
        metadata.len(),
        crate::walk::mtime_ms(&metadata),
        Vec::new(),
    );
    rig.library
        .record(
            WriteRequest {
                method: "scan.step",
                command: None,
                client: None,
            },
            rig.main.row,
            vec![crate::scan_store::RecordOp::Retire { item, payload }],
            String::new(),
        )
        .unwrap();

    let after_retire = rig.library.list_tracks(&params(None)).unwrap();
    assert_eq!(after_retire.total, 0);

    // Resolving binds the replacement file in the next revision. Its list
    // stamp must advance past `after_retire.catalog_revision` instead of
    // colliding with the input `catalog_revision`.
    rig.library
        .resolve(WriteRequest {
            method: "catalog.resolve",
            command: None,
            client: None,
        })
        .unwrap();
    let after_resolve = rig.library.list_tracks(&params(None)).unwrap();
    assert_eq!(after_resolve.total, 1);
    assert!(
        after_resolve.catalog_revision > after_retire.catalog_revision,
        "after_resolve {} must exceed after_retire {}",
        after_resolve.catalog_revision,
        after_retire.catalog_revision
    );
}

#[test]
fn track_merge_invalidates_source_album_when_unplayed_track_remains() {
    use crate::history_tests::import_store_tests::stream;
    use crate::scan_tests::Rig as ScanRig;
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    use ritornel_contract::AlbumRef;

    let mut rig = ScanRig::new();
    // Source album has three tracks: two unplayed tracks anchor Source Album
    // while the played track moves onto Dest Album.
    rig.put("Source Band/Source Album/01 KeepA.flac", "a.flac");
    rig.put("Source Band/Source Album/02 KeepB.flac", "a.flac");
    rig.put(
        "Source Band/Source Album/03 Moved.flac",
        "b.compilation.flac",
    );
    for (rel_path, title, track_no) in [
        ("Source Band/Source Album/01 KeepA.flac", "KeepA", 1),
        ("Source Band/Source Album/02 KeepB.flac", "KeepB", 2),
        ("Source Band/Source Album/03 Moved.flac", "Moved", 3),
    ] {
        let mut tags = Tag::new(TagType::VorbisComments);
        tags.insert_text(ItemKey::AlbumArtist, "Source Band".into());
        tags.insert_text(ItemKey::TrackArtist, "Source Band".into());
        tags.insert_text(ItemKey::AlbumTitle, "Source Album".into());
        tags.insert_text(ItemKey::TrackTitle, title.into());
        tags.insert_text(ItemKey::TrackNumber, track_no.to_string());
        tags.save_to_path(rig.root().join(rel_path), Default::default())
            .unwrap();
    }
    rig.scan();

    let songs = rig.library.list_tracks(&params(None)).unwrap().items;
    let moved = songs
        .iter()
        .find(|s| s.title.as_deref() == Some("Moved"))
        .unwrap()
        .clone();
    let mut s = stream(1_700_000_000_000, 200_000, "Moved");
    s.artist = "Source Band".to_owned();
    s.album = Some("Source Album".to_owned());
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x7a; 16]),
            vec![s],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let source_group = rig
        .library
        .album_page(AlbumRef::Release {
            id: moved.release_id.unwrap(),
        })
        .unwrap()
        .unwrap()
        .release_group_id;
    let source_ref = AlbumRef::ReleaseGroup { id: source_group };
    let before = rig.library.totals_since(0).unwrap();
    assert_eq!(
        before
            .albums
            .iter()
            .find(|a| a.album == source_ref)
            .unwrap()
            .play_count,
        1
    );

    // Move Track 3 onto a new Dest Album while leaving unplayed Tracks 1 & 2 on
    // Source Album: resolver derives a `track` successor onto Dest Album
    // while Source Album stays live, so Source Album must emit `play_count: 0`.
    let moved_file = rig.root().join("Source Band/Source Album/03 Moved.flac");
    let mut retag = Tag::new(TagType::VorbisComments);
    retag.insert_text(ItemKey::AlbumArtist, "Source Band".into());
    retag.insert_text(ItemKey::TrackArtist, "Source Band".into());
    retag.insert_text(ItemKey::AlbumTitle, "Dest Album".into());
    retag.insert_text(ItemKey::TrackTitle, "Moved".into());
    retag.save_to_path(&moved_file, Default::default()).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&moved_file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!(rig.scan().changed, 1);

    let moved_track_pid = Id::from(moved.track_id);
    let successor_kind: String = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT es.kind
                 FROM entity_successor es
                 JOIN track t ON t.id = es.entity_id
                 WHERE t.public_id = ?1",
                [moved_track_pid.as_bytes()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(successor_kind, "track");

    let delta = rig.library.totals_since(before.library_revision).unwrap();
    let dropped_source = delta
        .albums
        .iter()
        .find(|a| a.album == source_ref)
        .expect("source album invalidated when played track moves away");
    assert_eq!(dropped_source.play_count, 0);

    let full = rig.library.totals_since(0).unwrap();
    assert!(
        full.albums
            .iter()
            .all(|a| a.album != source_ref || a.play_count == 0)
    );
}

#[test]
fn unplayed_recording_retire_keeps_totals_since_zero_and_incremental_consistent() {
    use crate::history_tests::import_store_tests::stream;
    use crate::scan_tests::Rig as ScanRig;
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    use ritornel_contract::AlbumRef;

    let mut rig = ScanRig::new();
    // Album A has played track R1 and unplayed/unrated R2.
    // Album B holds a second copy of R2 (identical title & artist, different album).
    rig.put("Band A/Album A/01 Played.flac", "a.flac");
    rig.put("Band A/Album A/02 Shared.flac", "b.compilation.flac");
    rig.put("Band A/Album B/01 Shared Copy.flac", "b.compilation.flac");
    for (rel_path, album, title) in [
        ("Band A/Album A/01 Played.flac", "Album A", "Played Track"),
        (
            "Band A/Album A/02 Shared.flac",
            "Album A",
            "Shared Unplayed",
        ),
        (
            "Band A/Album B/01 Shared Copy.flac",
            "Album B",
            "Shared Unplayed",
        ),
    ] {
        let mut tags = Tag::new(TagType::VorbisComments);
        tags.insert_text(ItemKey::AlbumArtist, "Band A".into());
        tags.insert_text(ItemKey::TrackArtist, "Band A".into());
        tags.insert_text(ItemKey::AlbumTitle, album.into());
        tags.insert_text(ItemKey::TrackTitle, title.into());
        tags.save_to_path(rig.root().join(rel_path), Default::default())
            .unwrap();
    }
    rig.scan();

    let mut s = stream(1_700_000_000_000, 200_000, "Played Track");
    s.artist = "Band A".to_owned();
    s.album = Some("Album A".to_owned());
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x7b; 16]),
            vec![s],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let song_a = rig
        .library
        .list_tracks(&params(None))
        .unwrap()
        .items
        .into_iter()
        .find(|t| t.title.as_deref() == Some("Played Track"))
        .unwrap();
    let album_a = AlbumRef::ReleaseGroup {
        id: rig
            .library
            .album_page(AlbumRef::Release {
                id: song_a.release_id.unwrap(),
            })
            .unwrap()
            .unwrap()
            .release_group_id,
    };

    let before = rig.library.totals_since(0).unwrap();
    let copy_b_item: i64 = rig
        .one("SELECT id FROM source_item WHERE provider_key = 'Band A/Album B/01 Shared Copy.flac'")
        .parse()
        .unwrap();
    rig.library
        .record(
            WriteRequest {
                method: "scan.step",
                command: None,
                client: None,
            },
            rig.main.row,
            vec![crate::scan_store::RecordOp::Displace(copy_b_item)],
            String::new(),
        )
        .unwrap();

    let inc = rig.library.totals_since(before.library_revision).unwrap();
    let full = rig.library.totals_since(0).unwrap();
    let full_a = full
        .albums
        .iter()
        .find(|a| a.album == album_a)
        .expect("Album A present in full snapshot");
    let inc_a = inc
        .albums
        .iter()
        .find(|a| a.album == album_a)
        .expect("Album A updated incrementally when shared unplayed recording retired");
    assert_eq!(inc_a.play_count, full_a.play_count);
    assert_eq!(inc_a.updated_at_revision, full_a.updated_at_revision);
}

#[test]
fn missing_and_returning_file_advance_list_catalog_revision() {
    use crate::scan_tests::Rig as ScanRig;
    use crate::testing::Scratch;
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};

    let mut rig = ScanRig::new();
    rig.put(
        "Moss Arcade/Tin Weather/01 Anchor.flac",
        "b.compilation.flac",
    );
    let mut anchor_tags = Tag::new(TagType::VorbisComments);
    anchor_tags.insert_text(ItemKey::TrackTitle, "Anchor Track".into());
    anchor_tags.insert_text(ItemKey::AlbumArtist, "Moss Arcade".into());
    anchor_tags.insert_text(ItemKey::TrackArtist, "Moss Arcade".into());
    anchor_tags.insert_text(ItemKey::AlbumTitle, "Tin Weather".into());
    anchor_tags
        .save_to_path(
            rig.root().join("Moss Arcade/Tin Weather/01 Anchor.flac"),
            Default::default(),
        )
        .unwrap();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.scan();

    let before = rig.library.list_tracks(&params(None)).unwrap();
    assert_eq!(before.items.len(), 2);
    let kites_id = before
        .items
        .iter()
        .find(|t| t.title.as_deref() == Some("Paper Kites"))
        .unwrap()
        .track_id;

    let file_path = rig
        .root()
        .join("Moss Arcade/Tin Weather/02 Paper Kites.flac");
    let kept_dir = Scratch::new();
    let kept_path = kept_dir.path().join("kept.flac");
    std::fs::rename(&file_path, &kept_path).unwrap();
    assert_eq!(rig.scan().missing, 1);

    let missing = rig.library.list_tracks(&params(None)).unwrap();
    let kites_missing = missing
        .items
        .iter()
        .find(|t| t.track_id == kites_id)
        .unwrap();
    assert_eq!(kites_missing.copies.len(), 0);
    assert!(missing.catalog_revision > before.catalog_revision);
    let reach_missing: i64 = rig
        .one("SELECT coalesce(max(rev), 0) FROM totals_invalidation WHERE kind = 'reachability'")
        .parse()
        .unwrap();
    assert!(reach_missing as u64 > before.catalog_revision);

    std::fs::rename(&kept_path, &file_path).unwrap();
    rig.scan();

    let returned = rig.library.list_tracks(&params(None)).unwrap();
    let kites_returned = returned
        .items
        .iter()
        .find(|t| t.track_id == kites_id)
        .unwrap();
    assert_eq!(kites_returned.copies.len(), 1);
    assert!(returned.catalog_revision > missing.catalog_revision);
    let reach_returned: i64 = rig
        .one("SELECT coalesce(max(rev), 0) FROM totals_invalidation WHERE kind = 'reachability'")
        .parse()
        .unwrap();
    assert!(reach_returned > reach_missing);
}

#[test]
fn relative_time_predicates_exclude_events_after_as_of_ms() {
    use crate::history_tests::import_store_tests::stream;
    use ritornel_contract::{FILTER_VERSION, Filter, Predicate};

    let library = library(15);
    let initial = tracks_page(&library, &params(None)).items;
    let at_boundary = initial
        .iter()
        .find(|s| s.release_id.is_some() && s.album_title.is_some())
        .unwrap()
        .clone();
    let after_as_of = initial
        .iter()
        .find(|s| {
            s.release_id.is_some()
                && s.release_id != at_boundary.release_id
                && s.album_title.is_some()
                && s.album_title != at_boundary.album_title
        })
        .unwrap()
        .clone();

    let as_of_ms = 1_700_000_000_000_i64;
    let future_ms = as_of_ms + 60_000;
    let at_rel = Id::from(at_boundary.release_id.unwrap());
    let after_rel = Id::from(after_as_of.release_id.unwrap());

    library
        .store
        .write(
            WriteRequest {
                method: "test.added_bounds",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "UPDATE track SET display_added_at_ms = ?1
                     WHERE release_id = (SELECT id FROM release WHERE public_id = ?2)",
                    (as_of_ms, at_rel.as_bytes()),
                )?;
                conn.execute(
                    "UPDATE track SET display_added_at_ms = ?1
                     WHERE release_id = (SELECT id FROM release WHERE public_id = ?2)",
                    (future_ms, after_rel.as_bytes()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let added_params = ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::AddedWithin { days: 7 },
        }),
        as_of_ms: Some(as_of_ms),
        ..params(None)
    };
    let track_ids: Vec<_> = tracks_page(&library, &added_params)
        .items
        .into_iter()
        .map(|s| s.track_id)
        .collect();
    assert!(track_ids.contains(&at_boundary.track_id));
    assert!(!track_ids.contains(&after_as_of.track_id));

    let album_titles: Vec<_> = library
        .store
        .list_albums(&added_params)
        .unwrap()
        .items
        .into_iter()
        .filter_map(|a| a.title)
        .collect();
    assert!(
        album_titles
            .iter()
            .any(|t| Some(t.as_str()) == at_boundary.album_title.as_deref())
    );
    assert!(
        !album_titles
            .iter()
            .any(|t| Some(t.as_str()) == after_as_of.album_title.as_deref())
    );

    let mut s_ok = stream(as_of_ms, 200_000, at_boundary.title.as_deref().unwrap());
    s_ok.artist = at_boundary.artist_credit.clone().unwrap().text;
    s_ok.album = at_boundary.album_title.clone();
    let mut s_future = stream(future_ms, 200_000, after_as_of.title.as_deref().unwrap());
    s_future.artist = after_as_of.artist_credit.clone().unwrap().text;
    s_future.album = after_as_of.album_title.clone();
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x82; 16]),
            vec![s_ok, s_future],
            "test 1.0".to_owned(),
        )
        .unwrap();

    let played_params = ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::PlayedWithin { days: 7 },
        }),
        as_of_ms: Some(as_of_ms),
        ..params(None)
    };
    let played_ids: Vec<_> = tracks_page(&library, &played_params)
        .items
        .into_iter()
        .map(|s| s.track_id)
        .collect();
    assert!(played_ids.contains(&at_boundary.track_id));
    assert!(!played_ids.contains(&after_as_of.track_id));
}

#[test]
fn unreadable_and_recovered_present_file_advance_list_catalog_revision() {
    use crate::scan_tests::Rig as ScanRig;
    use ritornel_domain::payload::ReadError;

    let mut rig = ScanRig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.scan();
    let item: i64 = rig
        .one("SELECT id FROM source_item WHERE item_kind = 'file'")
        .parse()
        .unwrap();

    let before = rig.library.list_tracks(&params(None)).unwrap();
    assert_eq!(before.items.len(), 1);
    assert_eq!(before.items[0].copies.len(), 1);

    let path = "Moss Arcade/Tin Weather/02 Paper Kites.flac";
    let metadata = std::fs::metadata(rig.root().join(path)).unwrap();
    let readable = crate::media::read_file(
        &rig.root(),
        path,
        metadata.len(),
        crate::walk::mtime_ms(&metadata),
        Vec::new(),
    );
    let mut unreadable = readable.clone();
    unreadable.audio = None;
    unreadable.error = Some(ReadError {
        kind: "io".to_owned(),
        message: "Device not configured (os error 6)".to_owned(),
    });

    rig.library
        .record(
            WriteRequest {
                method: "scan.unreadable",
                command: None,
                client: None,
            },
            rig.main.row,
            vec![crate::scan_store::RecordOp::Update {
                item,
                payload: unreadable,
            }],
            String::new(),
        )
        .unwrap();
    let lost = rig.library.list_tracks(&params(None)).unwrap();
    assert_eq!(lost.items[0].copies.len(), 0);
    assert!(lost.catalog_revision > before.catalog_revision);

    rig.library
        .record(
            WriteRequest {
                method: "scan.recovered",
                command: None,
                client: None,
            },
            rig.main.row,
            vec![crate::scan_store::RecordOp::Update {
                item,
                payload: readable,
            }],
            String::new(),
        )
        .unwrap();
    let recovered = rig.library.list_tracks(&params(None)).unwrap();
    assert_eq!(recovered.items[0].copies.len(), 1);
    assert!(recovered.catalog_revision > lost.catalog_revision);
}

#[test]
fn totals_since_cursor_pagination_handles_chunks_and_revision_drift() {
    use crate::history_tests::import_store_tests::stream;
    use ritornel_contract::LinkTotalsSinceParams;

    let library = library(6);
    let songs = tracks_page(&library, &params(None)).items;
    assert!(songs.len() >= 4);

    let mut streams = Vec::new();
    for (idx, song) in songs.iter().take(4).enumerate() {
        let mut s = stream(
            1_700_000_000_000 + (idx as i64) * 600_000,
            200_000,
            song.title.as_deref().unwrap(),
        );
        s.artist = song.artist_credit.clone().unwrap().text;
        s.album = song.album_title.clone();
        streams.push(s);
    }
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x83; 16]),
            streams,
            "test 1.0".to_owned(),
        )
        .unwrap();

    let expected = library.store.totals_since(0).unwrap();
    assert!(expected.next_cursor.is_none());
    assert!(expected.recordings.len() >= 4);
    assert!(!expected.albums.is_empty());

    let mut collected_recs = Vec::new();
    let mut collected_albums = Vec::new();
    let mut cursor = None;
    let mut pages = 0_usize;
    loop {
        let page = library
            .store
            .totals_since_page(&LinkTotalsSinceParams {
                since_revision: 0,
                cursor,
                limit: Some(1),
            })
            .unwrap();
        pages += 1;
        assert_eq!(page.library_revision, expected.library_revision);
        assert!(page.recordings.len() + page.albums.len() <= 1);
        collected_recs.extend(page.recordings);
        collected_albums.extend(page.albums);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(pages, expected.recordings.len() + expected.albums.len());
    assert_eq!(collected_recs, expected.recordings);
    assert_eq!(collected_albums, expected.albums);

    // Changing sinceRevision while reusing a cursor fails closed.
    let p1 = library
        .store
        .totals_since_page(&LinkTotalsSinceParams {
            since_revision: 0,
            cursor: None,
            limit: Some(2),
        })
        .unwrap();
    let p1_cursor = p1.next_cursor.clone().unwrap();
    let since_err = library
        .store
        .totals_since_page(&LinkTotalsSinceParams {
            since_revision: 1,
            cursor: Some(p1_cursor.clone()),
            limit: Some(2),
        })
        .unwrap_err();
    assert!(matches!(since_err, crate::Error::Invalid(_)));

    // Concurrent write between pages invalidates the cursor cleanly.
    library
        .store
        .write(
            WriteRequest {
                method: "test.bump_rev",
                command: None,
                client: None,
            },
            |write| {
                write.changes_nothing_shown();
                Ok(String::new())
            },
        )
        .unwrap();
    let err = library
        .store
        .totals_since_page(&LinkTotalsSinceParams {
            since_revision: 0,
            cursor: Some(p1_cursor),
            limit: Some(2),
        })
        .unwrap_err();
    assert!(matches!(err, crate::Error::Invalid(_)));
}

#[test]
fn format_replacement_advances_catalog_revision() {
    use crate::scan_tests::Rig as ScanRig;

    let mut rig = ScanRig::new();
    rig.put("Tin Weather/02.flac", "b.flac");
    rig.put("Tin Weather/elsewhere.flac", "a.retagged.flac");
    rig.scan();

    let track_pid_bytes: Vec<u8> = rig
        .library
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT t.public_id
                 FROM source_item si
                 JOIN placement a ON a.source_item_id = si.id
                 JOIN track t ON t.id = a.track_id
                 WHERE si.provider_key = 'Tin Weather/02.flac'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let track_id: ritornel_contract::TrackId =
        Id::from_bytes(track_pid_bytes.try_into().unwrap()).into();

    let before = rig.library.list_tracks(&params(None)).unwrap();
    let target = before
        .items
        .iter()
        .find(|t| t.track_id == track_id)
        .unwrap();
    assert_eq!(target.copies.len(), 1);
    assert_eq!(target.copies[0].format.codec, "flac");

    // Replace audio with AAC under the same tags so the placement persists.
    rig.put("Tin Weather/02.flac", "a.m4a");
    let summary = rig.scan();
    assert_eq!((summary.changed, summary.retired, summary.new), (1, 0, 0));

    let after = rig.library.list_tracks(&params(None)).unwrap();
    assert!(
        after.catalog_revision > before.catalog_revision,
        "catalogRevision {} must advance past {}",
        after.catalog_revision,
        before.catalog_revision
    );
    let updated = after.items.iter().find(|t| t.track_id == track_id).unwrap();
    assert_eq!(updated.copies[0].format.codec, "aac");
}
