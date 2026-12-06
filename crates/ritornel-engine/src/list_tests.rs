//! Stateless lists over an invented library: membership, order, sections,
//! rows, search, locating, and filtering.

use ritornel_contract::{
    AlbumLocateTarget, AlbumRef, AlbumTile, AlbumsLocateParams, ArtistLocateTarget, ArtistRow,
    ArtistsLocateParams, FILTER_VERSION, Filter, Id, ListKind, ListParams, Page, Predicate, Query,
    Section, SongRow, Sort, SortKey, TrackLocateTarget, TracksLocateParams,
};
use ritornel_domain::normalize::fold;
use ritornel_playback::Catalog as _;

use crate::WriteRequest;
use crate::invent::testing::{Library, library};
use crate::list::fold;

fn query(sort: SortKey) -> Query {
    Query {
        sort: Some(vec![Sort { key: sort }]),
        ..Query::default()
    }
}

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
                    "SELECT id FROM release_group WHERE public_uuid = ?1",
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
                    "SELECT id FROM artist WHERE public_uuid = ?1",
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
                    "SELECT id FROM track WHERE public_uuid = ?1",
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
    // Simulates catalog projection clearing derived index flags after the merge.
    library
        .store
        .write(
            WriteRequest {
                method: "test.project_gone",
                command: None,
                client: None,
            },
            move |write| {
                write.connection().execute_batch(
                    "UPDATE release SET listed = 0, tile_key = NULL
                     WHERE id IN (SELECT entity_id FROM entity_successor WHERE kind = 'release');
                     UPDATE artist SET listed = 0
                     WHERE id IN (SELECT entity_id FROM entity_successor WHERE kind = 'artist');
                     UPDATE track SET listed = 0, filed_title = NULL
                     WHERE id IN (SELECT entity_id FROM entity_successor WHERE kind = 'track');",
                )?;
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
        "SELECT r.id, rg.public_uuid, ta.id FROM release r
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
    let id = rig.one(&format!("SELECT public_uuid FROM track WHERE id = {song}"));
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
        "SELECT public_uuid FROM release WHERE id = {release}"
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
                    write.connection().execute_batch(sql)?;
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
    set(
        "UPDATE source_item SET retired_at_ms = 1 WHERE item_kind = 'file';
         UPDATE release SET listed = 0, tile_key = NULL;
         UPDATE track SET listed = 0, filed_title = NULL;",
    );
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
                     WHERE rg.public_uuid = ?1",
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
         WHERE ta.public_uuid = ";
    let merged = "INSERT OR IGNORE INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT ta.id, 'track',
           (SELECT o.id FROM track o WHERE o.id <> ta.id
              AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = o.id)
            LIMIT 1), 1
         FROM track ta
         WHERE ta.id IN (SELECT id FROM track WHERE public_uuid = ";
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
            tamper(
                &library.store,
                &format!(
                    "{gone} X'{id}');
                     UPDATE track SET listed = 0, filed_title = NULL
                     WHERE public_uuid = X'{id}';"
                ),
            );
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
          UPDATE track SET display_title = 'Tin-Field', filed_title = 'tin field';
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
fn populated_list_queries_use_minimal_indexes_and_stay_within_statement_budget() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let library = played_and_rated();
    let explain = |conn: &rusqlite::Connection, sql: &str, text_params: bool| -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let val = if text_params {
            rusqlite::types::Value::from("pine".to_owned())
        } else {
            rusqlite::types::Value::from(1_i64)
        };
        let params = vec![val; stmt.parameter_count()];
        stmt.query_map(rusqlite::params_from_iter(params), |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    for analyzed in [false, true] {
        if analyzed {
            library
                .store
                .write(
                    WriteRequest {
                        method: "test.analyze",
                        command: None,
                        client: None,
                    },
                    |write| {
                        write.connection().execute_batch("ANALYZE")?;
                        Ok(String::new())
                    },
                )
                .unwrap();
        }
        library
            .store
            .read(|conn| {
                for (index, sql) in ritornel_catalog::list::HOT_LIST_QUERIES {
                    for query in [sql.to_owned(), format!("{sql} LIMIT 100 OFFSET 200")] {
                        let steps = explain(conn, &query, false);
                        for step in &steps {
                            assert!(!step.contains("TEMP B-TREE"), "{index}: {step}");
                            assert!(!step.starts_with("SCAN "), "{index}: {step}");
                        }
                        assert!(
                            steps.iter().any(|step| step.contains(index)),
                            "analyzed={analyzed} missed {index}: {steps:?}"
                        );
                    }
                }
                for q in [
                    "q9",
                    "42",
                    "pine",
                    "tinfield",
                    "!!!",
                    "th",
                    "iv",
                    "abc",
                    "dont stop",
                    "the wall",
                    "the a.b.c.",
                    "thewall",
                    "thewall 2",
                    "another",
                    "AC/DC",
                ] {
                    let sqls = ritornel_catalog::list::song_search_sql_for(q);
                    if q == "another" {
                        assert_eq!(sqls.len(), 4, "unexpected prefix probes for {q}: {sqls:?}");
                    }
                    if q == "AC/DC" {
                        assert_eq!(sqls.len(), 2, "unexpected queries for {q}: {sqls:?}");
                    }
                    for sql in sqls {
                        if matches!(
                            q,
                            "pine"
                                | "tinfield"
                                | "abc"
                                | "dont stop"
                                | "the wall"
                                | "the a.b.c."
                                | "thewall"
                                | "thewall 2"
                                | "another"
                        ) {
                            assert!(
                                !sql.ends_with("FROM search_text"),
                                "{q}: unexpected full FTS fallback {sql}"
                            );
                        }
                        let steps = explain(conn, sql, true);
                        for step in &steps {
                            assert!(!step.contains("TEMP B-TREE"), "{q}: {step}");
                            assert!(
                                !step.starts_with("SCAN ") || step.contains("VIRTUAL TABLE INDEX"),
                                "{q}: unexpected scan {step}"
                            );
                            assert!(
                                !sql.contains("MATCH") || !step.ends_with("VIRTUAL TABLE INDEX 0:"),
                                "{q}: FTS full scan {step}"
                            );
                        }
                    }
                }
                Ok(())
            })
            .unwrap();
    }

    // Statement counter bound for short-query search & list reads on replica.
    let replica_path = library.scratch.path().join("budget-catalog.db");
    library.store.export_catalog_replica(&replica_path).unwrap();
    let mut conn = rusqlite::Connection::open(&replica_path).unwrap();
    conn.execute_batch("ANALYZE;").unwrap();
    conn.set_prepared_statement_cache_capacity(0);
    let stmts = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&stmts);
    let _ = conn.authorizer(Some(move |ctx: AuthContext<'_>| {
        if matches!(ctx.action, AuthAction::Select) {
            counter.fetch_add(1, Ordering::Relaxed);
        }
        Authorization::Allow
    }));
    let before = stmts.load(Ordering::Relaxed);
    let _ = ritornel_catalog::Catalog::search_connection(&conn, "a", 10).unwrap();
    let short_stmts = stmts.load(Ordering::Relaxed) - before;
    let mid = stmts.load(Ordering::Relaxed);
    let _ = ritornel_catalog::Catalog::search_connection(&conn, "pine", 10).unwrap();
    let long_stmts = stmts.load(Ordering::Relaxed) - mid;
    let before_acdc = stmts.load(Ordering::Relaxed);
    let _ = ritornel_catalog::Catalog::search_connection(&conn, "AC/DC", 10).unwrap();
    let acdc_stmts = stmts.load(Ordering::Relaxed) - before_acdc;
    assert!(
        short_stmts <= 55 && long_stmts <= 35 && acdc_stmts <= 25,
        "too many SELECTs: short={short_stmts}, long={long_stmts}, acdc={acdc_stmts}"
    );
    let pine_prefix = ritornel_catalog::list::song_search_sql_for("pine")[1];
    let pine_plan = explain(&conn, pine_prefix, true);
    assert!(
        pine_plan.iter().any(|s| s.contains("track_title")),
        "prefix missed track_title index: {pine_plan:?}"
    );
    assert!(
        pine_plan.iter().all(|s| !s.starts_with("SCAN ")),
        "prefix scanned table: {pine_plan:?}"
    );
    let mut prefix_stmt = conn.prepare(pine_prefix).unwrap();
    let mut prefix_rows = prefix_stmt.query(("p", "q")).unwrap();
    while prefix_rows.next().unwrap().is_some() {}
    drop(prefix_rows);
    let vm_steps = prefix_stmt.get_status(rusqlite::StatementStatus::VmStep);
    assert_eq!(
        prefix_stmt.get_status(rusqlite::StatementStatus::FullscanStep),
        0
    );
    assert!(vm_steps < 500, "prefix scan VM steps too high: {vm_steps}");
}

#[test]
fn hub_and_catalog_replica_answer_short_and_folded_searches_identically() {
    let library = played_and_rated();
    library
        .store
        .write(
            WriteRequest {
                method: "test.short_search_seed",
                command: None,
                client: None,
            },
            |write| {
                let conn = write.connection();
                let rev = write.rev();
                let mut next_entity = 900_000_i64;
                let mut alloc = |kind: &str| -> rusqlite::Result<(i64, crate::Id)> {
                    next_entity += 1;
                    let id = next_entity;
                    let mut raw = [0_u8; 16];
                    raw[..8].copy_from_slice(&id.to_be_bytes());
                    let pid = crate::Id::from_bytes(raw);
                    conn.execute(
                        "INSERT INTO entity (id, kind, public_uuid, rev) VALUES (?1, ?2, ?3, ?4)",
                        (id, kind, pid.as_bytes(), rev),
                    )?;
                    Ok((id, pid))
                };
                for (acid, (artist_name, album_title, song_title)) in (910_000_i64..).zip([
                    ("Q9", "Quiet Nine", "Zero"),
                    ("AB/CD", "Back in Chalk", "Bell"),
                    ("!!!", "Louden Up Now", "Pardon My Freedom"),
                    ("Maren", "42", "Clear"),
                    ("Brak Vardo", "IX", "Cold Stone"),
                    ("Pine", "Pine", "Pine"),
                    ("Pinegrove", "Cardinal", "Old Friends"),
                    ("The Pines", "Dark So Gold", "Cry Cry America"),
                    ("Orin", "Live Album", "Live at U2"),
                    ("Tarin", "Movement Four", "Symphony IV"),
                    ("Dorian", "Opening", "The Boy"),
                    ("Trio K", "Alphabet", "A.B.C."),
                    ("Rival Band", "Night Run", "Don't Stop"),
                    ("Mora", "Brick", "The Wall"),
                    ("Mora Two", "Brick 2", "The Wall 2"),
                    ("Lumen", "Primer", "The A.B.C."),
                    ("Kestrel", "Fork", "Another Way"),
                    ("Sora", "Future", "U2topia"),
                    ("Haze", "Spark", "U2"),
                    ("Bono Co", "Mini", "U.2"),
                    ("Bolt", "Voltage", "AC/DC"),
                    ("Volt", "Arena", "Live at AC/DC"),
                    ("Spark", "Homage", "Tribute To AC/DC"),
                    ("Current", "Dots", "A.C.D.C."),
                    ("Field", "Pasture", "An Ox"),
                    ("Cave", "Sound", "An Echo"),
                    ("Cave Two", "Sound 2", "An Echo 2"),
                    ("Sun", "Morning", "A Day"),
                    ("Sun Two", "Morning 2", "A Day 2"),
                    ("Book", "Chapter", "A Story"),
                    ("Glacier", "Snow", "An Ice Age"),
                    ("Vex", "Static", "!!! Hello"),
                ]) {
                    let (aid, apid) = alloc("artist")?;
                    let match_name = ritornel_domain::normalize::normalize(artist_name);
                    let filed_name = fold::filed_text(artist_name, None);
                    conn.execute(
                        "INSERT INTO artist
                           (id, public_uuid, display_name, match_name, filed_name, listed, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                        (
                            aid,
                            apid.as_bytes(),
                            artist_name,
                            match_name,
                            &filed_name,
                            rev,
                        ),
                    )?;
                    conn.execute(
                        "INSERT INTO artist_credit (id, display_text, rev) VALUES (?1, ?2, ?3)",
                        (acid, artist_name, rev),
                    )?;
                    conn.execute(
                        "INSERT INTO artist_credit_name
                           (artist_credit_id, position, artist_id, credited_name, rev)
                         VALUES (?1, 0, ?2, ?3, ?4)",
                        (acid, aid, artist_name, rev),
                    )?;
                    let (rgid, rgpid) = alloc("release_group")?;
                    conn.execute(
                        "INSERT INTO release_group (id, public_uuid, rev) VALUES (?1, ?2, ?3)",
                        (rgid, rgpid.as_bytes(), rev),
                    )?;
                    let (relid, relpid) = alloc("release")?;
                    let filed_album = fold::filed_text(album_title, None);
                    let plain_album = fold::sort_text(album_title, None);
                    conn.execute(
                        "INSERT INTO release
                           (id, public_uuid, release_group_id, display_title,
                            display_artist_credit_id, tile_key, listed, filed_artist,
                            filed_title, plain_title, plays, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?3, 1, ?6, ?7, ?8, 0, ?9)",
                        (
                            relid,
                            relpid.as_bytes(),
                            rgid,
                            album_title,
                            acid,
                            &filed_name,
                            &filed_album,
                            &plain_album,
                            rev,
                        ),
                    )?;
                    let (recid, recpid) = alloc("recording")?;
                    conn.execute(
                        "INSERT INTO recording
                           (id, public_uuid, display_title, display_artist_credit_id, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        (recid, recpid.as_bytes(), song_title, acid, rev),
                    )?;
                    let (tid, tpid) = alloc("track")?;
                    let filed_song = fold::filed_text(song_title, None);
                    conn.execute(
                        "INSERT INTO track
                           (id, public_uuid, recording_id, release_id, display_title,
                            display_artist_credit_id, listed, filed_title, filed_album_artist,
                            album_title, plays, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, 0, ?10)",
                        (
                            tid,
                            tpid.as_bytes(),
                            recid,
                            relid,
                            song_title,
                            acid,
                            &filed_song,
                            &filed_name,
                            &plain_album,
                            rev,
                        ),
                    )?;
                    conn.execute(
                        "INSERT INTO search_text (rowid, artist, album, title)
                         VALUES (?1, ?2, ?3, ?4)",
                        (
                            tid,
                            ritornel_domain::normalize::fold(artist_name),
                            ritornel_domain::normalize::fold(album_title),
                            ritornel_domain::normalize::fold(song_title),
                        ),
                    )?;
                    let seed_plays = match song_title {
                        "U2" => Some(1_i64),
                        "U.2" => Some(9_i64),
                        _ => None,
                    };
                    if let Some(p) = seed_plays {
                        conn.execute(
                            "INSERT INTO listener_recording_state
                               (listener_id, recording_id, plays, loved_sources,
                                updated_at_revision, rev)
                             VALUES (1, ?1, ?2, 0, ?3, ?3)",
                            (recid, p, rev),
                        )?;
                        conn.execute("UPDATE track SET plays = ?2 WHERE id = ?1", (tid, p))?;
                    }
                }
                // Unlisted alternate edition track sharing a shown recording must still match.
                let (alt_rel, alt_rel_pid) = alloc("release")?;
                let (shared_rec, shared_rec_pid) = alloc("recording")?;
                let (shown_rg, shown_rg_pid) = alloc("release_group")?;
                let (shown_rel, shown_rel_pid) = alloc("release")?;
                let (shown_tid, shown_tpid) = alloc("track")?;
                let (alt_tid, alt_tpid) = alloc("track")?;
                conn.execute(
                    "INSERT INTO release_group (id, public_uuid, rev) VALUES (?1, ?2, ?3)",
                    (shown_rg, shown_rg_pid.as_bytes(), rev),
                )?;
                conn.execute(
                    "INSERT INTO release
                       (id, public_uuid, release_group_id, display_title, tile_key, listed,
                        filed_artist, filed_title, plain_title, plays, rev)
                     VALUES (?1, ?2, ?3, 'Shown Edition', ?3, 1, 'dorian', 'shown edition',
                             'shown edition', 0, ?4),
                            (?5, ?6, ?3, 'Deluxe Edition', ?3, 0, 'dorian', 'deluxe edition',
                             'deluxe edition', 0, ?4)",
                    (
                        shown_rel,
                        shown_rel_pid.as_bytes(),
                        shown_rg,
                        rev,
                        alt_rel,
                        alt_rel_pid.as_bytes(),
                    ),
                )?;
                conn.execute(
                    "INSERT INTO recording (id, public_uuid, display_title, rev)
                     VALUES (?1, ?2, 'Opening Theme', ?3)",
                    (shared_rec, shared_rec_pid.as_bytes(), rev),
                )?;
                conn.execute(
                    "INSERT INTO track
                       (id, public_uuid, recording_id, release_id, display_title, listed,
                        filed_title, plays, rev)
                     VALUES (?1, ?2, ?3, ?4, 'Opening Theme', 1, 'opening theme', 0, ?5),
                            (?6, ?7, ?3, ?8, 'Z.Q.X.', 0, 'zqx', 0, ?5)",
                    (
                        shown_tid,
                        shown_tpid.as_bytes(),
                        shared_rec,
                        shown_rel,
                        rev,
                        alt_tid,
                        alt_tpid.as_bytes(),
                        alt_rel,
                    ),
                )?;
                conn.execute(
                    "INSERT INTO search_text (rowid, artist, album, title)
                     VALUES (?1, 'dorian', 'shown edition', 'opening theme'),
                            (?2, 'dorian', 'deluxe edition', 'z q x')",
                    (shown_tid, alt_tid),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let replica_path = library.scratch.path().join("search-parity-catalog.db");
    library.store.export_catalog_replica(&replica_path).unwrap();
    let replica = rusqlite::Connection::open_with_flags(
        &replica_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();

    for query_text in [
        "Q9",
        "IX",
        "42",
        "abcd",
        "!!!",
        "Pine",
        "u2",
        "IV",
        "th",
        "abc",
        "dont stop",
        "the wall",
        "the a.b.c.",
        "thewall",
        "thewall 2",
        "another",
        "AC/DC",
        "an ox",
        "anecho",
        "anecho 2",
        "aday",
        "aday 2",
        "astory",
        "a nice",
        "zqx",
    ] {
        let mut hub = library.store.search(query_text, 10).unwrap();
        let rep = ritornel_catalog::Catalog::search_connection(&replica, query_text, 10).unwrap();
        // A satellite `catalog.db` replica intentionally omits `placement`/`source_item`,
        // so `AlbumTile::quality` and `SongRow::copies` are hub-only; everything else
        // (IDs, ordering, tiering, counts, plays, ratings, loved) must match identically.
        for album in &mut hub.albums {
            album.quality = None;
        }
        for found in &mut hub.songs {
            found.song.copies.clear();
        }
        assert_eq!(
            hub, rep,
            "hub vs catalog.db replica mismatch for {query_text:?}"
        );
        assert!(
            !hub.artists.is_empty() || !hub.albums.is_empty() || !hub.songs.is_empty(),
            "expected matches for {query_text:?}"
        );
    }
    let has_song = |q: &str, wanted: &str| {
        let h = library.store.search(q, 100).unwrap();
        let r = ritornel_catalog::Catalog::search_connection(&replica, q, 100).unwrap();
        assert!(
            h.songs
                .iter()
                .any(|s| s.song.title.as_deref() == Some(wanted)),
            "hub {q:?} missing {wanted:?}: {:?}",
            h.songs
        );
        assert!(
            r.songs
                .iter()
                .any(|s| s.song.title.as_deref() == Some(wanted)),
            "replica {q:?} missing {wanted:?}: {:?}",
            r.songs
        );
    };
    has_song("u2", "Live at U2");
    has_song("u2", "U.2");
    assert_eq!(
        library.store.search("u2", 1).unwrap().songs[0]
            .song
            .title
            .as_deref(),
        Some("U.2")
    );
    assert_eq!(
        ritornel_catalog::Catalog::search_connection(&replica, "u2", 1)
            .unwrap()
            .songs[0]
            .song
            .title
            .as_deref(),
        Some("U.2")
    );
    has_song("IV", "Symphony IV");
    has_song("th", "The Boy");
    has_song("abc", "A.B.C.");
    has_song("zqx", "Z.Q.X.");
    has_song("dont stop", "Don't Stop");
    has_song("the wall", "The Wall");
    has_song("thewall", "The Wall");
    has_song("thewall 2", "The Wall 2");
    has_song("the a.b.c.", "The A.B.C.");
    has_song("AC/DC", "AC/DC");
    has_song("AC/DC", "A.C.D.C.");
    has_song("AC/DC", "Live at AC/DC");
    has_song("AC/DC", "Tribute To AC/DC");
    has_song("an ox", "An Ox");
    has_song("anecho", "An Echo");
    has_song("anecho 2", "An Echo 2");
    has_song("aday", "A Day");
    has_song("aday 2", "A Day 2");
    has_song("astory", "A Story");
    has_song("a nice", "An Ice Age");
    has_song("another", "Another Way");
    let mut query_only = rusqlite::Connection::open(&replica_path).unwrap();
    query_only.execute_batch("PRAGMA query_only = ON;").unwrap();
    query_only.set_transaction_behavior(rusqlite::TransactionBehavior::Immediate);
    assert!(query_only.unchecked_transaction().is_err());
    let qo_res = ritornel_catalog::Catalog::search_connection(&query_only, "AC/DC", 10).unwrap();
    assert!(!qo_res.songs.is_empty());
    has_song("!!!", "!!! Hello");
    let abcd = ritornel_catalog::Catalog::search_connection(&replica, "abcd", 10).unwrap();
    assert_eq!(abcd.artists[0].name.as_deref(), Some("AB/CD"));
    let pine = ritornel_catalog::Catalog::search_connection(&replica, "Pine", 10).unwrap();
    let pine_names: Vec<_> = pine
        .artists
        .iter()
        .filter_map(|a| a.name.as_deref())
        .collect();
    assert_eq!(pine_names, ["Pine", "Pinegrove", "The Pines"]);
}

#[test]
fn hub_and_catalog_replica_answer_rated_at_least_identically() {
    let library = played_and_rated();
    let replica_path = library.scratch.path().join("rated-parity-catalog.db");
    library.store.export_catalog_replica(&replica_path).unwrap();
    let replica = rusqlite::Connection::open_with_flags(
        &replica_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let rated_query = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::RatedAtLeast { rating: 70 },
        }),
        ..Query::default()
    };

    let hub_songs: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Songs, &rated_query, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|tracks| tracks[0].0)
        .collect();
    let rep_songs: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Songs, &rated_query, None, 0)
            .unwrap()
            .into_iter()
            .map(|tracks| tracks[0].0)
            .collect();
    assert!(!hub_songs.is_empty());
    assert_eq!(hub_songs, rep_songs);

    let hub_albums: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Albums, &rated_query, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .filter_map(|tracks| tracks.first().and_then(|(_, rel)| *rel))
        .collect();
    let rep_albums: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Albums, &rated_query, None, 0)
            .unwrap()
            .into_iter()
            .filter_map(|tracks| tracks.first().and_then(|(_, rel)| *rel))
            .collect();
    assert!(!hub_albums.is_empty());
    assert_eq!(hub_albums, rep_albums);
}

#[test]
fn incremental_totals_match_full_history_rebuild_across_writes_and_curation() {
    let library = played_and_rated();
    let (rg1, rec1, si2) = library
        .store
        .read(|conn| {
            let rg1: i64 = conn.query_row(
                "SELECT r.release_group_id FROM release r
                 JOIN release_group rg ON rg.id = r.release_group_id
                 JOIN album_play_totals apt ON apt.tile_key = rg.id AND apt.plays > 0
                 WHERE rg.presentation IS NULL LIMIT 1",
                [],
                |row| row.get(0),
            )?;
            let (rec1, si2): (i64, i64) = conn.query_row(
                "SELECT p.recording_id, p.source_item_id FROM placement p
                 JOIN track t ON t.id = p.track_id
                 JOIN release r ON r.id = t.release_id
                 JOIN listener_recording_state lrs ON lrs.recording_id = p.recording_id
                   AND lrs.plays > 0
                 WHERE r.release_group_id <> ?1 LIMIT 1",
                [rg1],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok((rg1, rec1, si2))
        })
        .unwrap();

    // Update rating incrementally (verifying `history_input_revision` advances),
    // retire 1 of 2 tracks on a surviving release while keeping `placement`
    // (real scanner retirement path), and expand a collapsed group that has
    // both a played edition and an unplayed sibling edition.
    let unplayed_edition = library
        .store
        .write(
            WriteRequest {
                method: "test.unplayedEdition",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rev = write.rev();
                let (rel_src, rel_plays): (i64, i64) = conn.query_row(
                    "SELECT id, plays FROM release WHERE release_group_id = ?1 LIMIT 1",
                    [rg1],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let (ed2, ed2_pid) = (980_001_i64, crate::Id::new_v7(1000, [0x71; 10]));
                let (rec2, rec2_pid) = (980_002_i64, crate::Id::new_v7(1000, [0x72; 10]));
                let (tk2, tk2_pid) = (980_003_i64, crate::Id::new_v7(1000, [0x73; 10]));
                let (si_unplayed, si_pid) = (980_004_i64, crate::Id::new_v7(1000, [0x74; 10]));
                for (id, kind, pid) in [
                    (ed2, "release", ed2_pid),
                    (rec2, "recording", rec2_pid),
                    (tk2, "track", tk2_pid),
                ] {
                    conn.execute(
                        "INSERT INTO entity (id, kind, public_uuid, rev)
                         VALUES (?1, ?2, ?3, ?4)",
                        (id, kind, pid.as_bytes(), rev),
                    )?;
                }
                conn.execute(
                    "INSERT INTO release
                       (id, public_uuid, release_group_id, display_title,
                        display_artist_credit_id, tile_key, listed, filed_artist,
                        filed_title, plain_title, plays, rev)
                     SELECT ?1, ?2, release_group_id, 'Unplayed Sibling',
                            display_artist_credit_id, ?3, 0, filed_artist,
                            'unplayed sibling', 'unplayed sibling', ?4, ?5
                     FROM release WHERE id = ?6",
                    (ed2, ed2_pid.as_bytes(), rg1, rel_plays, rev, rel_src),
                )?;
                conn.execute(
                    "INSERT INTO recording (id, public_uuid, display_title, rev)
                     VALUES (?1, ?2, 'Silent Bonus', ?3)",
                    (rec2, rec2_pid.as_bytes(), rev),
                )?;
                conn.execute(
                    "INSERT INTO track
                       (id, public_uuid, recording_id, release_id, display_title,
                        listed, filed_title, plays, rev)
                     VALUES (?1, ?2, ?3, ?4, 'Silent Bonus', 1, 'silent bonus', 0, ?5)",
                    (tk2, tk2_pid.as_bytes(), rec2, ed2, rev),
                )?;
                conn.execute(
                    "INSERT INTO source_item
                       (id, public_uuid, source_instance_id, item_kind, provider_key,
                        first_seen_at_ms, current_recording_id, rev)
                     SELECT ?1, ?2, source_instance_id, 'file', 'unplayed/01.flac',
                            1000, ?3, ?4
                     FROM source_item WHERE id = ?5",
                    (si_unplayed, si_pid.as_bytes(), rec2, rev, si2),
                )?;
                conn.execute(
                    "INSERT INTO source_item_revision
                       (source_item_id, revision_no, observed_at_ms, payload_hash,
                        payload_zstd, rev)
                     SELECT ?1, 1, 1000, zeroblob(32), payload_zstd, ?2
                     FROM source_item_revision WHERE source_item_id = ?3 LIMIT 1",
                    (si_unplayed, rev, si2),
                )?;
                conn.execute(
                    "INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                     VALUES (?1, ?2, ?3, 'new', ?4)",
                    (si_unplayed, rec2, tk2, rev),
                )?;
                conn.execute(
                    "INSERT INTO entity_origin_memory (entity_id, source_item_id, rev)
                     VALUES (?1, ?2, ?3), (?4, ?2, ?3), (?5, ?2, ?3)",
                    (ed2, si_unplayed, rev, rec2, tk2),
                )?;
                write.advance_catalog_revision();
                Ok(ed2.to_string())
            },
        )
        .unwrap()
        .result_json
        .parse::<i64>()
        .unwrap();

    let rec1_pid: ritornel_contract::Id = library
        .store
        .read(|c| {
            let bytes: [u8; 16] = c
                .query_row(
                    "SELECT public_uuid FROM recording WHERE id = ?1",
                    [rec1],
                    |r| r.get::<_, Vec<u8>>(0),
                )?
                .try_into()
                .unwrap();
            Ok(crate::Id::from_bytes(bytes))
        })
        .unwrap();
    let rated = library
        .store
        .history()
        .set_rating(
            WriteRequest {
                method: "library.setRating",
                command: None,
                client: None,
            },
            rec1_pid,
            Some(90),
            |_, _| String::new(),
        )
        .unwrap();
    let history_input_rev: i64 = library
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT history_input_revision FROM library_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(history_input_rev, rated.revision);
    library
        .store
        .write(
            WriteRequest {
                method: "test.curationAndRetire",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rev = write.rev();
                let pid = crate::Id::new_v7(1000, [0x42; 10]);
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (?1, 'group_presentation', 'actor', 'person', ?2, 1000, ?3)",
                    (
                        pid.as_bytes(),
                        serde_json::json!({
                            "releaseGroupId": rg1,
                            "presentation": "expanded"
                        })
                        .to_string(),
                        rev,
                    ),
                )?;
                // Retire track keeping `placement` intact (real scanner behavior).
                conn.execute(
                    "UPDATE source_item SET retired_at_ms = 2000, rev = ?1 WHERE id = ?2",
                    (rev, si2),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    library
        .store
        .resolve(WriteRequest {
            method: "test.resolve",
            command: None,
            client: None,
        })
        .unwrap();

    type RecRow = (i64, i64, i64, Option<i64>, i64);
    #[derive(Debug, PartialEq)]
    struct TotalsDump {
        tracks: Vec<(i64, i64)>,
        releases: Vec<(i64, i64)>,
        recs: Vec<RecRow>,
        albums: Vec<(i64, i64, i64)>,
    }
    let snapshot = || -> TotalsDump {
        library
            .store
            .read(|c| {
                let tracks = c
                    .prepare("SELECT id, plays FROM track ORDER BY id")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                let releases = c
                    .prepare("SELECT id, plays FROM release ORDER BY id")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                let recs = c
                    .prepare(
                        "SELECT listener_id, recording_id, plays, rating, loved
                         FROM listener_recording_state ORDER BY listener_id, recording_id",
                    )?
                    .query_map([], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let albums = c
                    .prepare(
                        "SELECT listener_id, tile_key, plays FROM album_play_totals
                         ORDER BY listener_id, tile_key",
                    )?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(TotalsDump {
                    tracks,
                    releases,
                    recs,
                    albums,
                })
            })
            .unwrap()
    };

    let before_rebuild = snapshot();
    assert!(
        before_rebuild
            .releases
            .iter()
            .any(|&(id, plays)| id == unplayed_edition && plays == 0),
        "unplayed expanded sibling edition must reset to 0 plays"
    );
    assert!(
        before_rebuild
            .albums
            .iter()
            .any(|&(_, tk, plays)| tk < 0 && plays > 0)
    );
    assert!(
        before_rebuild
            .albums
            .iter()
            .any(|&(_, tk, plays)| tk == rg1 && plays == 0)
    );
    assert!(
        !before_rebuild
            .albums
            .iter()
            .any(|&(_, tk, plays)| tk == rg1 && plays > 0)
    );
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
            |_| String::new(),
        )
        .unwrap();
    let after_rebuild = snapshot();
    assert_eq!(before_rebuild, after_rebuild);
}

#[test]
fn filtered_discography_guest_does_not_leak_sibling_edition() {
    let library = library(1);
    let id_for = |raw: i64| -> crate::Id {
        let mut bytes = [0_u8; 16];
        bytes[..8].copy_from_slice(&raw.to_be_bytes());
        crate::Id::from_bytes(bytes)
    };
    let guest_pid = id_for(950_002);
    let ed1_pid = id_for(950_004);
    library
        .store
        .write(
            WriteRequest {
                method: "test.expandedGuestEdition",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rev = write.rev();
                let mut next = 950_000_i64;
                let mut alloc = |kind: &str| -> rusqlite::Result<(i64, crate::Id)> {
                    next += 1;
                    let mut raw = [0_u8; 16];
                    raw[..8].copy_from_slice(&next.to_be_bytes());
                    let pid = crate::Id::from_bytes(raw);
                    conn.execute(
                        "INSERT INTO entity (id, kind, public_uuid, rev) VALUES (?1, ?2, ?3, ?4)",
                        (next, kind, pid.as_bytes(), rev),
                    )?;
                    Ok((next, pid))
                };
                let (main_id, main_pid) = alloc("artist")?;
                let (guest_id, _) = alloc("artist")?;
                for (aid, pid, name) in [
                    (main_id, main_pid, "Main Act"),
                    (guest_id, guest_pid, "Guest Star"),
                ] {
                    conn.execute(
                        "INSERT INTO artist
                           (id, public_uuid, display_name, match_name, filed_name, listed, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                        (
                            aid,
                            pid.as_bytes(),
                            name,
                            ritornel_domain::normalize::normalize(name),
                            fold::filed_text(name, None),
                            rev,
                        ),
                    )?;
                }
                conn.execute(
                    "INSERT INTO artist_credit (id, display_text, rev)
                     VALUES (960001, 'Main Act', ?1)",
                    [rev],
                )?;
                conn.execute(
                    "INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, rev)
                     VALUES (960001, 0, ?1, 'Main Act', ?2)",
                    (main_id, rev),
                )?;
                conn.execute(
                    "INSERT INTO artist_credit (id, display_text, rev)
                     VALUES (960002, 'Main Act feat. Guest Star', ?1)",
                    [rev],
                )?;
                conn.execute(
                    "INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, rev)
                     VALUES (960002, 0, ?1, 'Main Act', ?3),
                            (960002, 1, ?2, 'Guest Star', ?3)",
                    (main_id, guest_id, rev),
                )?;
                let (rg_id, rg_pid) = alloc("release_group")?;
                conn.execute(
                    "INSERT INTO release_group (id, public_uuid, presentation, rev)
                     VALUES (?1, ?2, 'expanded', ?3)",
                    (rg_id, rg_pid.as_bytes(), rev),
                )?;
                let (ed1, _) = alloc("release")?;
                let (ed2, ed2_pid) = alloc("release")?;
                for (rel_id, rel_pid, title) in
                    [(ed1, ed1_pid, "Edition A"), (ed2, ed2_pid, "Edition B")]
                {
                    let filed = fold::filed_text(title, None);
                    conn.execute(
                        "INSERT INTO release
                           (id, public_uuid, release_group_id, display_title,
                            display_artist_credit_id, tile_key, listed, filed_artist,
                            filed_title, plain_title, plays, rev)
                         VALUES (?1, ?2, ?3, ?4, 960001, ?5, 1, 'main act', ?6, ?6, 0, ?7)",
                        (
                            rel_id,
                            rel_pid.as_bytes(),
                            rg_id,
                            title,
                            -rel_id,
                            &filed,
                            rev,
                        ),
                    )?;
                    conn.execute(
                        "INSERT INTO artist_tile_shelf
                           (artist_id, tile_key, shelf, year, filed_title, rev)
                         VALUES (?1, ?2, 0, NULL, ?3, ?4)",
                        (main_id, -rel_id, &filed, rev),
                    )?;
                }
                conn.execute(
                    "INSERT INTO artist_tile_shelf
                       (artist_id, tile_key, shelf, year, filed_title, rev)
                     VALUES (?1, ?2, 3, NULL, 'edition a', ?3)",
                    (guest_id, -ed1, rev),
                )?;
                let (rec1, rec1_pid) = alloc("recording")?;
                let (rec2, rec2_pid) = alloc("recording")?;
                for (rec_id, rec_pid, rel_id, acid, title) in [
                    (rec1, rec1_pid, ed1, 960002_i64, "Song One"),
                    (rec2, rec2_pid, ed2, 960001_i64, "Song Two"),
                ] {
                    conn.execute(
                        "INSERT INTO recording
                           (id, public_uuid, display_title, display_artist_credit_id, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        (rec_id, rec_pid.as_bytes(), title, acid, rev),
                    )?;
                    let (tid, tpid) = alloc("track")?;
                    conn.execute(
                        "INSERT INTO track
                           (id, public_uuid, recording_id, release_id, display_title,
                            display_artist_credit_id, listed, filed_title, filed_album_artist,
                            album_title, plays, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, 'main act', 'x', 0, ?8)",
                        (
                            tid,
                            tpid.as_bytes(),
                            rec_id,
                            rel_id,
                            title,
                            acid,
                            fold::filed_text(title, None),
                            rev,
                        ),
                    )?;
                }
                Ok(String::new())
            },
        )
        .unwrap();

    let filtered = ListParams {
        text: Some("edition".to_owned()),
        sort: Some(SortKey::Discography),
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist {
                artist_id: guest_pid.into(),
            },
        }),
        include_sections: Some(true),
        ..params(None)
    };
    let page = albums_page(&library, &filtered);
    let ids: Vec<_> = page.items.iter().map(|r| r.album).collect();
    assert_eq!(ids, vec![AlbumRef::Release { id: ed1_pid.into() }]);
    assert_eq!(
        page.sections.unwrap()[0].shelf,
        Some(ritornel_contract::Shelf::AppearsOn)
    );
}

#[test]
fn removing_last_guest_track_drops_release_from_unfiltered_discography() {
    let library = library(0);
    crate::invent::seed_showcase(
        &library.store,
        &library.servers,
        &library.scratch.path().join("root"),
        crate::invent::testing::NOW,
    )
    .unwrap();
    let (guest_id, guest_pid, si_guest, surviving_rel) = library
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT s.artist_id, a.public_uuid, p.source_item_id, t.release_id
                 FROM artist_tile_shelf s
                 JOIN artist a ON a.id = s.artist_id
                 JOIN release r ON r.tile_key = s.tile_key
                 JOIN track t ON t.release_id = r.id AND t.filed_title IS NOT NULL
                 JOIN recording rec ON rec.id = t.recording_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id =
                      coalesce(t.display_artist_credit_id, rec.display_artist_credit_id)
                  AND acn.artist_id = s.artist_id
                 JOIN placement p ON p.track_id = t.id
                 WHERE s.shelf = 4
                   AND EXISTS (
                     SELECT 1 FROM track t2
                     WHERE t2.release_id = t.release_id AND t2.id <> t.id
                       AND t2.filed_title IS NOT NULL
                   )
                   AND NOT EXISTS (
                     SELECT 1 FROM track t3
                     JOIN recording rec3 ON rec3.id = t3.recording_id
                     JOIN artist_credit_name acn3
                       ON acn3.artist_credit_id =
                          coalesce(t3.display_artist_credit_id, rec3.display_artist_credit_id)
                     JOIN release r3 ON r3.id = t3.release_id
                     WHERE t3.id <> t.id AND t3.filed_title IS NOT NULL
                       AND r3.tile_key = s.tile_key AND acn3.artist_id = s.artist_id
                   )
                 LIMIT 1",
                [],
                |r| {
                    let bytes: [u8; 16] = r.get::<_, Vec<u8>>(1)?.try_into().unwrap();
                    Ok((
                        r.get::<_, i64>(0)?,
                        crate::Id::from_bytes(bytes),
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            )?)
        })
        .unwrap();

    let lp = ListParams {
        sort: Some(SortKey::Discography),
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist {
                artist_id: guest_pid.into(),
            },
        }),
        ..params(None)
    };
    let before = album_rows(&library, &lp);
    assert!(!before.is_empty());

    library
        .store
        .write(
            WriteRequest {
                method: "test.retireGuest",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                conn.execute(
                    "UPDATE source_item SET retired_at_ms = 2000, rev = ?1 WHERE id = ?2",
                    (write.rev(), si_guest),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    library
        .store
        .resolve(WriteRequest {
            method: "test.resolve",
            command: None,
            client: None,
        })
        .unwrap();

    let after = album_rows(&library, &lp);
    assert!(
        after.len() < before.len(),
        "{} -> {}",
        before.len(),
        after.len()
    );
    let shelf_left: i64 = library
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM artist_tile_shelf s
                 JOIN release r ON r.tile_key = s.tile_key
                 WHERE s.artist_id = ?1 AND r.id = ?2",
                (guest_id, surviving_rel),
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(shelf_left, 0);
}

#[derive(Clone, Copy)]
struct SeedTrackSpec<'a> {
    artist: &'a str,
    album_artist: &'a str,
    album: &'a str,
    title: &'a str,
    date: &'a str,
    orig_date: &'a str,
    mb_rel: &'a str,
    rg_mb: Option<&'a str>,
    seed: u8,
    ts: i64,
}

fn build_seed_payload(
    path: String,
    spec: SeedTrackSpec<'_>,
    audio_hash: [u8; 32],
) -> ritornel_domain::payload::Payload {
    use ritornel_domain::payload::{Audio, PAYLOAD_VERSION, Payload, Tag};

    let tag = |k: &str, v: &str| Tag {
        key: k.to_owned(),
        block: Some("vorbis".to_owned()),
        sub: None,
        values: vec![v.to_owned()],
        binary_len: None,
    };
    let mut tags = vec![
        tag("TITLE", spec.title),
        tag("ARTIST", spec.artist),
        tag("ALBUMARTIST", spec.album_artist),
        tag("ALBUM", spec.album),
        tag("DATE", spec.date),
        tag("ORIGINALDATE", spec.orig_date),
        tag("TRACKNUMBER", "1"),
        tag("MUSICBRAINZ_ALBUMID", spec.mb_rel),
    ];
    if let Some(rg) = spec.rg_mb {
        tags.push(tag("MUSICBRAINZ_RELEASEGROUPID", rg));
    }
    Payload {
        v: PAYLOAD_VERSION,
        path,
        size: 1024,
        mtime_ms: spec.ts,
        container: Some("flac".to_owned()),
        audio: Some(Audio {
            hash_scheme: 1,
            hash: blake3::Hash::from_bytes(audio_hash).to_hex().to_string(),
            codec: "flac".to_owned(),
            sample_rate: Some(44100),
            channels: Some(2),
            bits: Some(16),
            duration_ms: 180_000,
            packets: 1,
            payload_bytes: 1024,
            flac_md5: None,
            opus_output_gain_q8: None,
        }),
        tags,
        pictures: Vec::new(),
        folder_images: Vec::new(),
        error: None,
    }
}

fn seed_track_items(
    library: &Library,
    method: &'static str,
    base_id: i64,
    specs: &[SeedTrackSpec<'_>],
) {
    struct OwnedSeedTrack {
        artist: String,
        album_artist: String,
        album: String,
        title: String,
        date: String,
        orig_date: String,
        mb_rel: String,
        rg_mb: Option<String>,
        seed: u8,
        ts: i64,
    }
    let owned: Vec<OwnedSeedTrack> = specs
        .iter()
        .map(|s| OwnedSeedTrack {
            artist: s.artist.to_owned(),
            album_artist: s.album_artist.to_owned(),
            album: s.album.to_owned(),
            title: s.title.to_owned(),
            date: s.date.to_owned(),
            orig_date: s.orig_date.to_owned(),
            mb_rel: s.mb_rel.to_owned(),
            rg_mb: s.rg_mb.map(str::to_owned),
            seed: s.seed,
            ts: s.ts,
        })
        .collect();
    library
        .store
        .write(
            WriteRequest {
                method,
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rev = write.rev();
                let src_instance: i64 = conn.query_row(
                    "SELECT min(id) FROM source WHERE kind <> 'cache'",
                    [],
                    |r| r.get(0),
                )?;
                let mut next = base_id;
                for item in &owned {
                    next += 1;
                    let asset_id = next;
                    let asset_pid = crate::Id::new_v7(1010, [item.seed; 10]);
                    let audio_hash = [item.seed; 32];
                    conn.execute(
                        "INSERT INTO audio_asset
                           (id, public_uuid, hash_scheme, audio_hash, codec, sample_rate_hz,
                            channel_layout, bit_depth, bitrate_kbps, lossless, duration_ms, rev)
                         VALUES (?1, ?2, 1, ?3, 'flac', 44100, 'stereo', 16, 900, 1, 180000, ?4)",
                        (asset_id, asset_pid.as_bytes(), audio_hash.as_slice(), rev),
                    )?;
                    next += 1;
                    let si_id = next;
                    let si_pid = crate::Id::new_v7(1011, [item.seed; 10]);
                    let path = format!(
                        "{}/{}/{:02} {}.flac",
                        item.artist, item.album, item.seed, item.title
                    );
                    conn.execute(
                        "INSERT INTO source_item
                           (id, public_uuid, source_instance_id, item_kind, provider_key,
                            size_bytes, mtime_ms, first_seen_at_ms, rev)
                         VALUES (?1, ?2, ?3, 'file', ?4, 1024, ?5, ?5, ?6)",
                        (si_id, si_pid.as_bytes(), src_instance, &path, item.ts, rev),
                    )?;
                    let spec = SeedTrackSpec {
                        artist: &item.artist,
                        album_artist: &item.album_artist,
                        album: &item.album,
                        title: &item.title,
                        date: &item.date,
                        orig_date: &item.orig_date,
                        mb_rel: &item.mb_rel,
                        rg_mb: item.rg_mb.as_deref(),
                        seed: item.seed,
                        ts: item.ts,
                    };
                    let payload = build_seed_payload(path, spec, audio_hash);
                    let payload_json = serde_json::to_string(&payload).unwrap();
                    let payload_hash = *blake3::hash(payload_json.as_bytes()).as_bytes();
                    next += 1;
                    let rev_id = next;
                    conn.execute(
                        "INSERT INTO source_item_revision
                           (id, source_item_id, revision_no, payload_hash, payload_zstd,
                            audio_asset_id, observed_at_ms, rev, container)
                         VALUES (?1, ?2, 1, ?3, zstd_compress(?4), ?5, ?6, ?7, 'flac')",
                        (
                            rev_id,
                            si_id,
                            payload_hash.as_slice(),
                            &payload_json,
                            asset_id,
                            item.ts,
                            rev,
                        ),
                    )?;
                    conn.execute(
                        "UPDATE source_item SET current_revision_id = ?1 WHERE id = ?2",
                        (rev_id, si_id),
                    )?;
                    let claims = ritornel_domain::extract(&payload);
                    let facts = crate::resolver_task::facts_upsert(rev_id, &claims).unwrap();
                    conn.execute(
                        "INSERT INTO source_item_facts
                           (revision_id, extractor_version, claims_json, has_mbid,
                            has_original_date_year, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        (
                            facts.revision_id,
                            ritornel_domain::EXTRACTOR_VERSION,
                            facts.claims_json,
                            i64::from(facts.has_mbid),
                            i64::from(facts.has_original_date_year),
                            rev,
                        ),
                    )?;
                }
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
}

#[derive(Default)]
struct WriteCounts {
    track: usize,
    release: usize,
    artist: usize,
    shelf: usize,
}

fn trace_write_counts(library: &Library, f: impl FnOnce()) -> WriteCounts {
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let track = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(AtomicUsize::new(0));
    let artist = Arc::new(AtomicUsize::new(0));
    let shelf = Arc::new(AtomicUsize::new(0));
    let (ut, ur, ua, us) = (
        Arc::clone(&track),
        Arc::clone(&release),
        Arc::clone(&artist),
        Arc::clone(&shelf),
    );
    library
        .store
        .run_on_writer_for_test(move |conn| {
            conn.trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |ev: TraceEvent<'_>| {
                    if let TraceEvent::Stmt(_, sql) = ev {
                        let sql = sql.trim_start();
                        if sql.starts_with("UPDATE track") {
                            ut.fetch_add(1, Ordering::Relaxed);
                        } else if sql.starts_with("UPDATE release ")
                            || sql.starts_with("UPDATE release\n")
                        {
                            ur.fetch_add(1, Ordering::Relaxed);
                        } else if sql.starts_with("UPDATE artist ")
                            || sql.starts_with("UPDATE artist\n")
                        {
                            ua.fetch_add(1, Ordering::Relaxed);
                        } else if sql.contains("artist_tile_shelf") && !sql.starts_with("SELECT ") {
                            us.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }),
            )?;
            Ok(())
        })
        .unwrap();
    f();
    library
        .store
        .run_on_writer_for_test(|conn| {
            conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)?;
            Ok(())
        })
        .unwrap();
    WriteCounts {
        track: track.load(Ordering::Relaxed),
        release: release.load(Ordering::Relaxed),
        artist: artist.load(Ordering::Relaxed),
        shelf: shelf.load(Ordering::Relaxed),
    }
}

#[test]
fn incremental_track_rename_updates_only_affected_list_columns() {
    let library = library(30);
    // Seed a 4-edition collapsed group plus a separate clean album for the same artist.
    let four_rg = "33333333-3333-4333-8333-333333333301";
    seed_track_items(
        &library,
        "test.seedFourEditionGroup",
        970_000,
        &[
            SeedTrackSpec {
                artist: "Multi Release Artist",
                album_artist: "Multi Release Artist",
                album: "Multi Group",
                title: "First Ed Track",
                date: "1990",
                orig_date: "1990",
                mb_rel: "44444444-4444-4444-8444-444444444401",
                rg_mb: Some(four_rg),
                seed: 10,
                ts: 1000,
            },
            SeedTrackSpec {
                artist: "Multi Release Artist",
                album_artist: "Multi Release Artist",
                album: "Multi Group",
                title: "Second Ed Track",
                date: "1995",
                orig_date: "1990",
                mb_rel: "44444444-4444-4444-8444-444444444402",
                rg_mb: Some(four_rg),
                seed: 11,
                ts: 2000,
            },
            SeedTrackSpec {
                artist: "Multi Release Artist",
                album_artist: "Multi Release Artist",
                album: "Multi Group",
                title: "Third Ed Track",
                date: "2000",
                orig_date: "1990",
                mb_rel: "44444444-4444-4444-8444-444444444403",
                rg_mb: Some(four_rg),
                seed: 12,
                ts: 3000,
            },
            SeedTrackSpec {
                artist: "Multi Release Artist",
                album_artist: "Multi Release Artist",
                album: "Multi Group",
                title: "Fourth Ed Track",
                date: "2005",
                orig_date: "1990",
                mb_rel: "44444444-4444-4444-8444-444444444404",
                rg_mb: Some(four_rg),
                seed: 13,
                ts: 4000,
            },
            SeedTrackSpec {
                artist: "Multi Release Artist",
                album_artist: "Multi Release Artist",
                album: "Clean Second Album",
                title: "Clean Track",
                date: "2001",
                orig_date: "2001",
                mb_rel: "44444444-4444-4444-8444-444444444405",
                rg_mb: None,
                seed: 14,
                ts: 5000,
            },
        ],
    );
    library
        .store
        .resolve(WriteRequest {
            method: "test.warmupResolve",
            command: None,
            client: None,
        })
        .unwrap();

    let (album_count, track_count, track_id, track_pid): (i64, i64, i64, crate::Id) = library
        .store
        .read(|conn| {
            let albums: i64 =
                conn.query_row("SELECT count(*) FROM release WHERE listed = 1", [], |r| {
                    r.get(0)
                })?;
            let tracks: i64 = conn.query_row(
                "SELECT count(*) FROM track WHERE filed_title IS NOT NULL",
                [],
                |r| r.get(0),
            )?;
            let (tid, pid_bytes): (i64, Vec<u8>) = conn.query_row(
                "SELECT id, public_uuid FROM track WHERE display_title = 'First Ed Track'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let bytes: [u8; 16] = pid_bytes.try_into().unwrap();
            Ok((albums, tracks, tid, crate::Id::from_bytes(bytes)))
        })
        .unwrap();
    assert!(
        album_count >= 20,
        "expected >= 20 albums, got {album_count}"
    );
    assert!(
        track_count >= 20,
        "expected >= 20 tracks, got {track_count}"
    );

    let counts = trace_write_counts(&library, || {
        library
            .store
            .set_metadata_edit(
                WriteRequest {
                    method: "curation.editMetadata",
                    command: None,
                    client: None,
                },
                ritornel_domain::library::Kind::TrackAppearance,
                track_pid,
                "title",
                "Incremental Renamed Song",
            )
            .unwrap();
    });
    assert!(
        counts.track <= 3 && counts.release == 0 && counts.artist == 0 && counts.shelf == 0,
        "4-edition rename over-updated: track={}, release={}, artist={}, shelf={}",
        counts.track,
        counts.release,
        counts.artist,
        counts.shelf
    );
    let (filed_title, album_title, album_year): (String, Option<String>, Option<i64>) = library
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT filed_title, album_title, album_year FROM track WHERE id = ?1",
                [track_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(filed_title, "incremental renamed song");
    assert_eq!(album_title.as_deref(), Some("multi group"));
    assert_eq!(album_year, Some(1990));

    // Verify multi-release artist.listed & collapsed group shown_id/added_at_ms consistency.
    let (group_id, shown_rel, other_rel, artist_id, other_album_rel): (i64, i64, i64, i64, i64) =
        library
            .store
            .read(|conn| {
                let aid: i64 = conn.query_row(
                    "SELECT id FROM artist WHERE display_name = 'Multi Release Artist'",
                    [],
                    |r| r.get(0),
                )?;
                let (gid, sr): (i64, i64) = conn.query_row(
                    "SELECT release_group_id, id FROM release
                     WHERE display_title = 'Multi Group' AND listed = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let or: i64 = conn.query_row(
                    "SELECT id FROM release
                     WHERE release_group_id = ?1 AND id <> ?2
                     ORDER BY display_year, id LIMIT 1",
                    (gid, sr),
                    |r| r.get(0),
                )?;
                let other_album: i64 = conn.query_row(
                    "SELECT id FROM release WHERE display_title = 'Clean Second Album'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((gid, sr, or, aid, other_album))
            })
            .unwrap();

    library
        .store
        .write(
            WriteRequest {
                method: "test.retireShownEdition",
                command: None,
                client: None,
            },
            move |write| {
                write.connection().execute(
                    "UPDATE source_item SET retired_at_ms = 5000, rev = ?1
                     WHERE id IN (
                       SELECT p.source_item_id FROM placement p
                       JOIN track t ON t.id = p.track_id WHERE t.release_id = ?2
                     )",
                    (write.rev(), shown_rel),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    library
        .store
        .resolve(WriteRequest {
            method: "test.resolveAfterDepart",
            command: None,
            client: None,
        })
        .unwrap();

    let (old_listed, new_listed, new_added, expected_added, artist_listed): (
        i64,
        i64,
        Option<i64>,
        Option<i64>,
        i64,
    ) = library
        .store
        .read(|conn| {
            let old_l: i64 = conn.query_row(
                "SELECT listed FROM release WHERE id = ?1",
                [shown_rel],
                |r| r.get(0),
            )?;
            let (new_l, new_a): (i64, Option<i64>) = conn.query_row(
                "SELECT listed, added_at_ms FROM release WHERE id = ?1",
                [other_rel],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let exp_a: Option<i64> = conn.query_row(
                "SELECT min(display_added_at_ms) FROM track
                 WHERE release_id = ?1 AND filed_title IS NOT NULL",
                [other_rel],
                |r| r.get(0),
            )?;
            let art_l: i64 = conn.query_row(
                "SELECT listed FROM artist WHERE id = ?1",
                [artist_id],
                |r| r.get(0),
            )?;
            Ok((old_l, new_l, new_a, exp_a, art_l))
        })
        .unwrap();
    assert_eq!(old_listed, 0);
    assert_eq!(new_listed, 1);
    assert_eq!(new_added, expected_added);
    assert_eq!(artist_listed, 1);

    // Retire every remaining release credited to artist_id -> artist.listed must flip to 0.
    library
        .store
        .write(
            WriteRequest {
                method: "test.retireAllArtistReleases",
                command: None,
                client: None,
            },
            move |write| {
                write.connection().execute(
                    "UPDATE source_item SET retired_at_ms = 6000, rev = ?1
                     WHERE id IN (
                       SELECT p.source_item_id FROM placement p
                       JOIN track t ON t.id = p.track_id
                       JOIN release r ON r.id = t.release_id
                       JOIN artist_credit_name acn
                         ON acn.artist_credit_id = r.display_artist_credit_id
                       WHERE acn.artist_id = ?2
                         AND (r.id = ?3 OR r.id = ?4 OR r.release_group_id = ?5)
                     )",
                    (write.rev(), artist_id, other_rel, other_album_rel, group_id),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    library
        .store
        .resolve(WriteRequest {
            method: "test.resolveAllDeparted",
            command: None,
            client: None,
        })
        .unwrap();

    let final_artist_listed: i64 = library
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT listed FROM artist WHERE id = ?1",
                [artist_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(final_artist_listed, 0);
}

const GUEST_BASE_SPEC: SeedTrackSpec<'static> = SeedTrackSpec {
    artist: "Returning Guest",
    album_artist: "Headliner Act",
    album: "Headliner LP",
    title: "Feature Song",
    date: "2005",
    orig_date: "2005",
    mb_rel: "55555555-5555-4555-8555-555555555501",
    rg_mb: None,
    seed: 21,
    ts: 1000,
};

fn seed_guest_track(library: &Library) -> (i64, crate::Id, i64, i64, String) {
    seed_track_items(
        library,
        "test.seedReturningGuest",
        960_000,
        &[GUEST_BASE_SPEC],
    );
    library
        .store
        .resolve(WriteRequest {
            method: "test.resolveInitialGuest",
            command: None,
            client: None,
        })
        .unwrap();
    library
        .store
        .read(|conn| {
            let gid: i64 = conn.query_row(
                "SELECT id FROM artist WHERE display_name = 'Returning Guest'",
                [],
                |r| r.get(0),
            )?;
            let (pid_bytes, sid, aid, path): (Vec<u8>, i64, i64, String) = conn.query_row(
                "SELECT t.public_uuid, si.id, sr.audio_asset_id, si.provider_key
                 FROM track t
                 JOIN placement pl ON pl.track_id = t.id
                 JOIN source_item si ON si.id = pl.source_item_id
                 JOIN source_item_revision sr ON sr.id = si.current_revision_id
                 WHERE t.display_title = 'Feature Song'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            let bytes: [u8; 16] = pid_bytes.try_into().unwrap();
            Ok((gid, crate::Id::from_bytes(bytes), sid, aid, path))
        })
        .unwrap()
}

fn retag_guest_track(
    library: &Library,
    si_id: i64,
    asset_id: i64,
    path: &str,
    rev_no: i64,
    artist: &'static str,
) {
    let path_owned = path.to_owned();
    let spec = SeedTrackSpec {
        artist,
        ts: 1000 + rev_no,
        ..GUEST_BASE_SPEC
    };
    library
        .store
        .write(
            WriteRequest {
                method: "test.retagGuestTrack",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let rev = write.rev();
                let payload = build_seed_payload(path_owned, spec, [21; 32]);
                let json = serde_json::to_string(&payload).unwrap();
                let hash = *blake3::hash(json.as_bytes()).as_bytes();
                let rev_id = 965_000 + rev_no;
                conn.execute(
                    "INSERT INTO source_item_revision
                       (id, source_item_id, revision_no, payload_hash, payload_zstd,
                        audio_asset_id, observed_at_ms, rev, container)
                     VALUES (?1, ?2, ?3, ?4, zstd_compress(?5), ?6, 2000, ?7, 'flac')",
                    (rev_id, si_id, rev_no, hash.as_slice(), &json, asset_id, rev),
                )?;
                conn.execute(
                    "UPDATE source_item SET current_revision_id = ?1, rev = ?2 WHERE id = ?3",
                    (rev_id, rev, si_id),
                )?;
                let claims = ritornel_domain::extract(&payload);
                let facts = crate::resolver_task::facts_upsert(rev_id, &claims).unwrap();
                conn.execute(
                    "INSERT INTO source_item_facts
                       (revision_id, extractor_version, claims_json, has_mbid,
                        has_original_date_year, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    (
                        facts.revision_id,
                        ritornel_domain::EXTRACTOR_VERSION,
                        facts.claims_json,
                        i64::from(facts.has_mbid),
                        i64::from(facts.has_original_date_year),
                        rev,
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    library
        .store
        .resolve(WriteRequest {
            method: "test.resolveGuestChange",
            command: None,
            client: None,
        })
        .unwrap();
}

#[test]
fn already_departed_artist_does_not_repeat_updates() {
    let library = library(3);
    let (guest_id, track_pid, si_id, asset_id, path) = seed_guest_track(&library);
    retag_guest_track(&library, si_id, asset_id, &path, 2, "Headliner Act");
    let cleared_filed: Option<String> = library
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT filed_name FROM artist WHERE id = ?1",
                [guest_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(cleared_filed, None);

    let counts = trace_write_counts(&library, || {
        library
            .store
            .set_metadata_edit(
                WriteRequest {
                    method: "curation.editMetadata",
                    command: None,
                    client: None,
                },
                ritornel_domain::library::Kind::TrackAppearance,
                track_pid,
                "title",
                "Feature Song (Edited)",
            )
            .unwrap();
    });
    assert_eq!(counts.artist, 0, "already-departed artist triggered UPDATE");
    assert_eq!(counts.release, 0);
    assert_eq!(counts.shelf, 0);
    assert!(counts.track <= 3);
}

#[test]
fn returning_guest_artist_restores_filed_name() {
    let library = library(3);
    let (guest_id, _track_pid, si_id, asset_id, path) = seed_guest_track(&library);
    retag_guest_track(&library, si_id, asset_id, &path, 2, "Headliner Act");
    retag_guest_track(&library, si_id, asset_id, &path, 3, "Returning Guest");

    let after_restore: (i64, Option<String>) = library
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT listed, filed_name FROM artist WHERE id = ?1",
                [guest_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(after_restore, (0, Some("returning guest".to_owned())));

    library
        .store
        .rebuild_display(WriteRequest {
            method: "test.rebuildDisplay",
            command: None,
            client: None,
        })
        .unwrap();
    let after_rebuild: (i64, Option<String>) = library
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT listed, filed_name FROM artist WHERE id = ?1",
                [guest_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(after_restore, after_rebuild);
}

#[test]
fn songs_sort_year_respects_expanded_edition_on_hub_and_replica() {
    let library = library(1);
    let mb_rg = "11111111-1111-4111-8111-111111111111";
    seed_track_items(
        &library,
        "test.seedExpandedSongsSort",
        980_000,
        &[
            SeedTrackSpec {
                artist: "Expanded Year Artist",
                album_artist: "Expanded Year Artist",
                album: "Expanded Year Album",
                title: "Alpha 1990",
                date: "1990",
                orig_date: "1990",
                mb_rel: "22222222-2222-4222-8222-222222222201",
                rg_mb: Some(mb_rg),
                seed: 1,
                ts: 1000,
            },
            SeedTrackSpec {
                artist: "Expanded Year Artist",
                album_artist: "Expanded Year Artist",
                album: "Expanded Year Album",
                title: "Reissue 2020",
                date: "2020",
                orig_date: "1990",
                mb_rel: "22222222-2222-4222-8222-222222222202",
                rg_mb: Some(mb_rg),
                seed: 2,
                ts: 1000,
            },
            SeedTrackSpec {
                artist: "Expanded Year Artist",
                album_artist: "Expanded Year Artist",
                album: "Middle Era Album",
                title: "Middle 2000",
                date: "2000",
                orig_date: "2000",
                mb_rel: "22222222-2222-4222-8222-222222222203",
                rg_mb: None,
                seed: 3,
                ts: 1000,
            },
        ],
    );
    library
        .store
        .resolve(WriteRequest {
            method: "test.resolveBeforeExpand",
            command: None,
            client: None,
        })
        .unwrap();

    let (artist_pid, rg_id): (crate::Id, i64) = library
        .store
        .read(|conn| {
            let pid_bytes: [u8; 16] = conn
                .query_row(
                    "SELECT public_uuid FROM artist WHERE display_name = 'Expanded Year Artist'",
                    [],
                    |r| r.get::<_, Vec<u8>>(0),
                )?
                .try_into()
                .unwrap();
            let rg: i64 = conn.query_row(
                "SELECT release_group_id FROM release
                 WHERE display_title = 'Expanded Year Album' LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            Ok((crate::Id::from_bytes(pid_bytes), rg))
        })
        .unwrap();

    library
        .store
        .write(
            WriteRequest {
                method: "test.expandGroup",
                command: None,
                client: None,
            },
            move |write| {
                let dec_pid = crate::Id::new_v7(2000, [0x77; 10]);
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'group_presentation', 'actor', 'person', ?2, 2000, ?3)",
                    (
                        dec_pid.as_bytes(),
                        serde_json::json!({
                            "releaseGroupId": rg_id,
                            "presentation": "expanded"
                        })
                        .to_string(),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    library
        .store
        .resolve(WriteRequest {
            method: "test.resolveExpanded",
            command: None,
            client: None,
        })
        .unwrap();

    let replica_path = library.scratch.path().join("expanded-songs-sort.db");
    library.store.export_catalog_replica(&replica_path).unwrap();
    let replica = rusqlite::Connection::open_with_flags(
        &replica_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();

    let all_q = query(SortKey::Album);
    let artist_q = Query {
        sort: Some(vec![Sort {
            key: SortKey::Album,
        }]),
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::ByArtist {
                artist_id: artist_pid.into(),
            },
        }),
        ..Query::default()
    };

    let hub_all_ids: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(ritornel_catalog::list::row_tracks(conn, ListKind::Songs, &all_q, None, 0).unwrap())
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let hub_artist_ids: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Songs, &artist_q, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let rep_all_ids: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Songs, &all_q, None, 0)
            .unwrap()
            .into_iter()
            .map(|v| v[0].0)
            .collect();
    let rep_artist_ids: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Songs, &artist_q, None, 0)
            .unwrap()
            .into_iter()
            .map(|v| v[0].0)
            .collect();

    assert_eq!(
        hub_all_ids, rep_all_ids,
        "hub vs replica unfiltered mismatch"
    );
    assert_eq!(
        hub_artist_ids, rep_artist_ids,
        "hub vs replica artist mismatch"
    );
    let subset_from_unfiltered: Vec<i64> = hub_all_ids
        .iter()
        .copied()
        .filter(|id| hub_artist_ids.contains(id))
        .collect();
    assert_eq!(
        subset_from_unfiltered, hub_artist_ids,
        "unfiltered indexed vs artist-filtered Songs order mismatch"
    );
    let artist_lp = ListParams {
        sort: Some(SortKey::Album),
        filter: artist_q.filter.clone(),
        ..params(None)
    };
    let ordered_titles: Vec<String> = song_rows(&library, &artist_lp)
        .into_iter()
        .filter_map(|r| r.title)
        .collect();
    assert_eq!(
        ordered_titles,
        vec!["Alpha 1990", "Middle 2000", "Reissue 2020"]
    );
}

#[test]
fn no_record_loose_tracks_sort_by_title_on_hub_and_replica() {
    let library = library(2);
    library
        .store
        .write(
            WriteRequest {
                method: "test.seedLooseTracks",
                command: None,
                client: None,
            },
            |write| {
                let conn = write.connection();
                let rev = write.rev();
                let ac_id: i64 =
                    conn.query_row("SELECT min(id) FROM artist_credit", [], |r| r.get(0))?;
                for (offset, (title, filed, track_no)) in
                    [(0_i64, ("Zulu", "zulu", 1_i64)), (2, ("Alpha", "alpha", 2))]
                {
                    let rec_id = 995_000 + offset;
                    let trk_id = 995_001 + offset;
                    let rec_pid = crate::Id::new_v7(3000, [offset as u8; 10]);
                    let trk_pid = crate::Id::new_v7(3001, [offset as u8; 10]);
                    conn.execute(
                        "INSERT INTO entity (id, kind, public_uuid, rev)
                         VALUES (?1, 'recording', ?2, ?5), (?3, 'track', ?4, ?5)",
                        (rec_id, rec_pid.as_bytes(), trk_id, trk_pid.as_bytes(), rev),
                    )?;
                    conn.execute(
                        "INSERT INTO recording
                           (id, public_uuid, display_title, display_artist_credit_id, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        (rec_id, rec_pid.as_bytes(), title, ac_id, rev),
                    )?;
                    conn.execute(
                        "INSERT INTO track
                           (id, public_uuid, recording_id, release_id, display_title,
                            display_artist_credit_id, display_disc_number, display_track_number,
                            listed, filed_title, plays, rev)
                         VALUES (?1, ?2, ?3, NULL, ?4, ?5, 1, ?6, 1, ?7, 0, ?8)",
                        (
                            trk_id,
                            trk_pid.as_bytes(),
                            rec_id,
                            title,
                            ac_id,
                            track_no,
                            filed,
                            rev,
                        ),
                    )?;
                    conn.execute(
                        "INSERT INTO search_text (rowid, artist, album, title)
                         VALUES (?1, 'loose', '', ?2)",
                        (trk_id, filed),
                    )?;
                }
                conn.execute_batch("ANALYZE")?;
                Ok(String::new())
            },
        )
        .unwrap();

    let replica_path = library.scratch.path().join("loose-album-sort.db");
    library.store.export_catalog_replica(&replica_path).unwrap();
    let replica = rusqlite::Connection::open_with_flags(
        &replica_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();

    let track_album_sql = ritornel_catalog::list::HOT_LIST_QUERIES
        .iter()
        .find_map(|(name, sql)| (*name == "track_album").then_some(*sql))
        .unwrap();
    let assert_uses_track_album = |conn: &rusqlite::Connection| {
        let steps: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {track_album_sql}"))
            .unwrap()
            .query_map([], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            steps.iter().all(|s| !s.contains("TEMP B-TREE")),
            "{steps:?}"
        );
        assert!(steps.iter().any(|s| s.contains("track_album")), "{steps:?}");
    };
    assert_uses_track_album(&replica);
    library
        .store
        .read(|conn| {
            assert_uses_track_album(conn);
            Ok(())
        })
        .unwrap();

    let all_q = query(SortKey::Album);
    let no_record_q = Query {
        sort: Some(vec![Sort {
            key: SortKey::Album,
        }]),
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::NoRecord,
        }),
        ..Query::default()
    };

    let hub_all_ids: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(ritornel_catalog::list::row_tracks(conn, ListKind::Songs, &all_q, None, 0).unwrap())
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let hub_loose_ids: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Songs, &no_record_q, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let rep_all_ids: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Songs, &all_q, None, 0)
            .unwrap()
            .into_iter()
            .map(|v| v[0].0)
            .collect();
    let rep_loose_ids: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Songs, &no_record_q, None, 0)
            .unwrap()
            .into_iter()
            .map(|v| v[0].0)
            .collect();

    assert_eq!(hub_all_ids, rep_all_ids);
    assert_eq!(hub_loose_ids, rep_loose_ids);
    let loose_titles: Vec<String> = song_rows(
        &library,
        &ListParams {
            sort: Some(SortKey::Album),
            filter: no_record_q.filter.clone(),
            ..params(None)
        },
    )
    .into_iter()
    .filter_map(|r| r.title)
    .collect();
    assert_eq!(loose_titles, vec!["Alpha", "Zulu"]);
    assert_eq!(
        &hub_all_ids[hub_all_ids.len() - 2..],
        hub_loose_ids.as_slice()
    );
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
    assert_eq!(zero_rec.loved_sources, 0);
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
    let (rig, song_a, song_b, _group_a, _group_b) = resolver_two_track_rig();
    let rec_a = song_a.recording_id;
    let rec_b = song_b.recording_id;
    let rec_a_pid = Id::from(rec_a);
    let rec_b_pid = Id::from(rec_b);

    let before_merge = rig.library.totals_since(0).unwrap().library_revision;
    rig.library
        .write(
            WriteRequest {
                method: "test.merge",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let r1: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [rec_a_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let r2: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [rec_b_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (910, randomblob(16), 'entity_merge', 'actor', 'person', ?1, 2, ?2)",
                    (
                        format!(
                            "{{\"entityKind\":\"recording\",\"fromEntityId\":{r1},\
                             \"toEntityId\":{r2}}}"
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

    let delta = rig.library.totals_since(before_merge).unwrap();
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
           (id, public_uuid, display_title, display_artist_credit_id, rev)
         SELECT 990, X'09900990099009900990099009900990', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE display_title = 'Paper Kites' AND id <> 990;
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (991, 'track', X'09910991099109910991099109910991', ?1);
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title,
            display_artist_credit_id, rev)
         SELECT 991, X'09910991099109910991099109910991', 990, release_id, display_title,
                display_artist_credit_id, ?1
         FROM track WHERE display_title = 'Paper Kites' AND id <> 991;
         INSERT INTO source_item
           (id, public_uuid, source_instance_id, provider_key, item_kind, current_recording_id,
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
    rig.library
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
    let page = rig
        .library
        .album_page(AlbumRef::Release { id: release_id })
        .unwrap()
        .unwrap();
    let group_ref = AlbumRef::ReleaseGroup {
        id: page.release_group_id,
    };
    let release_ref = AlbumRef::Release { id: release_id };
    let before_expand = rig.library.totals_since(0).unwrap().library_revision;

    // Expand the group via real curation decision + resolve.
    let decision_id = 901_i64;
    let grp_pid = Id::from(page.release_group_id);
    rig.library
        .write(
            WriteRequest {
                method: "test.expand",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let group_key: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_uuid = ?1",
                    [grp_pid.as_bytes()],
                    |row| row.get(0),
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
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.resolve_expand",
            command: None,
            client: None,
        })
        .unwrap();

    let expanded = rig.library.totals_since(before_expand).unwrap();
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
    rig.library
        .write(
            WriteRequest {
                method: "test.collapse",
                command: None,
                client: None,
            },
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                        decided_at_ms, rev)
                     VALUES (902, randomblob(16), 'withdraw', 'actor', 'person', '{}', ?1, 2, ?2)",
                    (decision_id, write.rev()),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    rig.library
        .resolve(WriteRequest {
            method: "test.resolve_collapse",
            command: None,
            client: None,
        })
        .unwrap();

    let collapsed = rig.library.totals_since(before_collapse).unwrap();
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
fn totals_since_exclude_adjustment_emits_zero_totals() {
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
fn totals_since_uses_revision_indexes() {
    let library = library(5);
    let (rec_plan, alb_plan): (String, String) = library
        .store
        .read(|conn| {
            let explain = |sql: &str| -> rusqlite::Result<String> {
                let mut stmt = conn.prepare(sql)?;
                let mut rows = stmt.query([0_i64, 0, 0, 10, 100])?;
                let mut details = Vec::new();
                while let Some(row) = rows.next()? {
                    details.push(row.get::<_, String>(3)?);
                }
                Ok(details.join("\n"))
            };
            let [rec_sql, alb_sql] = ritornel_store::totals_since_sql();
            Ok((
                explain(&format!("EXPLAIN QUERY PLAN {rec_sql}"))?,
                explain(&format!("EXPLAIN QUERY PLAN {alb_sql}"))?,
            ))
        })
        .unwrap();
    assert!(
        rec_plan.contains("listener_recording_state_rev"),
        "expected listener_recording_state_rev index:\n{rec_plan}"
    );
    assert!(
        !rec_plan.contains("TEMP B-TREE"),
        "unexpected sort temp b-tree:\n{rec_plan}"
    );
    assert!(
        alb_plan.contains("album_play_totals_rev"),
        "expected album_play_totals_rev index:\n{alb_plan}"
    );
    assert!(
        !alb_plan.contains("TEMP B-TREE"),
        "unexpected sort temp b-tree:\n{alb_plan}"
    );
}

#[test]
fn sort_by_plays_counts_merged_recordings() {
    use crate::history_tests::import_store_tests::stream;
    use crate::scan_tests::Rig;
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};

    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.put("Elsewhere/01 Side Track.flac", "g1.flac");
    let mut tags2 = Tag::new(TagType::VorbisComments);
    tags2.insert_text(ItemKey::TrackTitle, "Side Track".into());
    tags2.insert_text(ItemKey::AlbumArtist, "Elsewhere Band".into());
    tags2.insert_text(ItemKey::TrackArtist, "Elsewhere Band".into());
    tags2.insert_text(ItemKey::AlbumTitle, "Side Album".into());
    tags2
        .save_to_path(
            rig.root().join("Elsewhere/01 Side Track.flac"),
            Default::default(),
        )
        .unwrap();
    rig.put("Third/01 Third Track.flac", "b.compilation.flac");
    let mut tags3 = Tag::new(TagType::VorbisComments);
    tags3.insert_text(ItemKey::TrackTitle, "Third Track".into());
    tags3.insert_text(ItemKey::AlbumArtist, "Third Band".into());
    tags3.insert_text(ItemKey::TrackArtist, "Third Band".into());
    tags3.insert_text(ItemKey::AlbumTitle, "Third Album".into());
    tags3
        .save_to_path(
            rig.root().join("Third/01 Third Track.flac"),
            Default::default(),
        )
        .unwrap();
    rig.scan();

    let songs = rig.library.list_tracks(&params(None)).unwrap().items;
    let first = songs
        .iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .unwrap();
    let second = songs
        .iter()
        .find(|s| s.title.as_deref() == Some("Side Track"))
        .unwrap();
    let third = songs
        .iter()
        .find(|s| s.title.as_deref() == Some("Third Track"))
        .unwrap();

    // Give each track 1 play before merging `first` into `second`
    // (canonical `second` now has 2 plays > `third`'s 1).
    let mut s1 = stream(1_700_000_000_000, 200_000, first.title.as_deref().unwrap());
    s1.artist = first.artist_credit.clone().unwrap().text;
    s1.album = first.album_title.clone();
    let mut s2 = stream(1_700_000_600_000, 200_000, second.title.as_deref().unwrap());
    s2.artist = second.artist_credit.clone().unwrap().text;
    s2.album = second.album_title.clone();
    let mut s3 = stream(1_700_001_200_000, 200_000, third.title.as_deref().unwrap());
    s3.artist = third.artist_credit.clone().unwrap().text;
    s3.album = third.album_title.clone();
    rig.library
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

    let first_id = Id::from(first.recording_id);
    let second_id = Id::from(second.recording_id);
    rig.library
        .write(
            WriteRequest {
                method: "test.merge_recording",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let r1: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [first_id.as_bytes()],
                    |r| r.get(0),
                )?;
                let r2: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [second_id.as_bytes()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (911, randomblob(16), 'entity_merge', 'actor', 'person', ?1, 2, ?2)",
                    (
                        format!(
                            "{{\"entityKind\":\"recording\",\"fromEntityId\":{r1},\
                             \"toEntityId\":{r2}}}"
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

    let by_plays = rig
        .library
        .list_tracks(&params(Some(SortKey::Plays)))
        .unwrap();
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
         INSERT INTO release_group (id, public_uuid, rev)
           VALUES (983, X'97979797979797979797979797979797', ?1);
         INSERT INTO release
           (id, public_uuid, release_group_id, display_title, display_artist_credit_id,
            tile_key, listed, rev)
         SELECT 982, X'09820982098209820982098209820982', 983, display_title,
                display_artist_credit_id, 983, 1, ?1
         FROM release
         WHERE id = (SELECT release_id FROM track WHERE display_title = 'Paper Kites' LIMIT 1);
         INSERT INTO recording
           (id, public_uuid, display_title, display_artist_credit_id, rev)
         SELECT 980, X'98989898989898989898989898989898', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE display_title = 'Paper Kites' LIMIT 1;
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title,
            display_artist_credit_id, filed_title, listed, rev)
         SELECT 981, X'09810981098109810981098109810981', 980, 982, display_title,
                display_artist_credit_id, filed_title, 1, ?1
         FROM track WHERE display_title = 'Paper Kites' LIMIT 1;
         INSERT INTO source_item
           (id, public_uuid, source_instance_id, provider_key, item_kind, current_recording_id,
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
           (id, public_uuid, display_title, display_artist_credit_id, rev)
         SELECT 990, X'09900990099009900990099009900990', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE id = 980;
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title,
            display_artist_credit_id, filed_title, listed, rev)
         SELECT 991, X'09910991099109910991099109910991', 990, 982, display_title,
                display_artist_credit_id, filed_title, 1, ?1
         FROM track WHERE id = 981;
         INSERT INTO source_item
           (id, public_uuid, source_instance_id, provider_key, item_kind, current_recording_id,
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
                    "SELECT id FROM release_group WHERE public_uuid = ?1",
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
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    use ritornel_contract::{AlbumRef, ReleaseGroupId};

    let mut rig = Rig::new();
    rig.put("Moss Arcade/Tin Weather/02 Paper Kites.flac", "a.flac");
    rig.put(
        "Moss Arcade/Tin Weather Deluxe/01 Edition 2 Track.flac",
        "g1.flac",
    );
    let mut tags = Tag::new(TagType::VorbisComments);
    tags.insert_text(ItemKey::TrackTitle, "Edition 2 Track".into());
    tags.insert_text(ItemKey::AlbumArtist, "Moss Arcade".into());
    tags.insert_text(ItemKey::TrackArtist, "Moss Arcade".into());
    tags.insert_text(ItemKey::AlbumTitle, "Tin Weather Deluxe".into());
    tags.save_to_path(
        rig.root()
            .join("Moss Arcade/Tin Weather Deluxe/01 Edition 2 Track.flac"),
        Default::default(),
    )
    .unwrap();
    rig.scan();

    let tracks = rig.library.list_tracks(&params(None)).unwrap().items;
    let base_song = tracks
        .iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .unwrap()
        .clone();
    let edition2_song = tracks
        .iter()
        .find(|s| s.title.as_deref() == Some("Edition 2 Track"))
        .unwrap()
        .clone();
    let page = rig
        .library
        .album_page(AlbumRef::Release {
            id: base_song.release_id.unwrap(),
        })
        .unwrap()
        .unwrap();
    let group_pid = Id::from(page.release_group_id);
    let rel2_pid = Id::from(edition2_song.release_id.unwrap());

    // Place edition 2 into edition 1's release group (collapsed by default).
    rig.library
        .write(
            WriteRequest {
                method: "test.collapse_edition2",
                command: None,
                client: None,
            },
            move |write| {
                let conn = write.connection();
                let group_id: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_uuid = ?1",
                    [group_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let rel2_id: i64 = conn.query_row(
                    "SELECT id FROM release WHERE public_uuid = ?1",
                    [rel2_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (700, randomblob(16), 'release_group_choice', 'actor', 'person', ?1, 1,
                             ?2)",
                    (
                        format!("{{\"releaseId\":{rel2_id},\"releaseGroupId\":{group_id}}}"),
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
            method: "test.project_collapse",
            command: None,
            client: None,
        })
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
                "SELECT si.id FROM source_item si
                 JOIN placement p ON p.source_item_id = si.id
                 JOIN track t ON t.id = p.track_id
                 WHERE si.item_kind = 'file' AND t.display_title = 'Paper Kites' LIMIT 1",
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
    rig.library
        .resolve(WriteRequest {
            method: "test.project_retire",
            command: None,
            client: None,
        })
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
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [rec_b_id.as_bytes()],
                    |r| r.get(0),
                )?;
                let track_b_row: i64 = conn.query_row(
                    "SELECT id FROM track WHERE public_uuid = ?1",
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

fn resolver_two_track_rig() -> (crate::scan_tests::Rig, SongRow, SongRow, AlbumRef, AlbumRef) {
    use crate::history_tests::import_store_tests::stream;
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

    let tracks = rig.library.list_tracks(&params(None)).unwrap().items;
    let song_a = tracks
        .iter()
        .find(|s| s.title.as_deref() == Some("Paper Kites"))
        .unwrap()
        .clone();
    let song_b = tracks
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
    (rig, song_a, song_b, group_a, group_b)
}

#[test]
fn resolver_release_group_move_invalidates_totals() {
    let (rig, _song_a, song_b, group_a, group_b) = resolver_two_track_rig();
    let before_move = rig.library.totals_since(0).unwrap().library_revision;
    let rel_b_pid = Id::from(song_b.release_id.unwrap());
    let grp_a_pid = group_a.id();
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
                    "SELECT id FROM release WHERE public_uuid = ?1",
                    [rel_b_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let grp_a_row: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_uuid = ?1",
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
}

#[test]
fn resolver_merge_withdraw_invalidates_totals() {
    let (rig, song_a, song_b, _group_a, _group_b) = resolver_two_track_rig();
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
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [rec_a_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let rec_b_row: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_uuid = ?1",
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
    // Retire one file via scan_store and project: `projected_catalog_revision`
    // advances so page 2 detects drift against page 1.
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
    rig.library
        .resolve(WriteRequest {
            method: "test.project_retire",
            command: None,
            client: None,
        })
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
    assert!(proj_after > proj_before);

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
                    "SELECT id FROM release_group WHERE public_uuid = ?1",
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
                    loved: r.loved_sources > 0,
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
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [first_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let r2: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_uuid = ?1",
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
           (id, public_uuid, display_title, display_artist_credit_id, rev)
         SELECT 995, X'09950995099509950995099509950995', display_title,
                display_artist_credit_id, ?1
         FROM recording WHERE display_title = 'Paper Kites' LIMIT 1;
         INSERT INTO track
           (id, public_uuid, recording_id, release_id, display_title,
            display_artist_credit_id, rev)
         SELECT 996, X'09960996099609960996099609960996', 995, release_id, display_title,
                display_artist_credit_id, ?1
         FROM track WHERE display_title = 'Paper Kites' LIMIT 1;
         INSERT INTO source_item
           (id, public_uuid, source_instance_id, provider_key, item_kind, current_recording_id,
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
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [rec_a_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let rec_b_row: i64 = conn.query_row(
                    "SELECT id FROM recording WHERE public_uuid = ?1",
                    [rec_b_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let rel_b_row: i64 = conn.query_row(
                    "SELECT id FROM release WHERE public_uuid = ?1",
                    [rel_b_pid.as_bytes()],
                    |r| r.get(0),
                )?;
                let grp_a_row: i64 = conn.query_row(
                    "SELECT id FROM release_group WHERE public_uuid = ?1",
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
    assert_eq!(after_retire.items[0].copies.len(), 0);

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
                 WHERE t.public_uuid = ?1",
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
    rig.library
        .resolve(WriteRequest {
            method: "test.project_retire",
            command: None,
            client: None,
        })
        .unwrap();

    let inc = rig.library.totals_since(before.library_revision).unwrap();
    let full = rig.library.totals_since(0).unwrap();
    let before_a = before
        .albums
        .iter()
        .find(|a| a.album == album_a)
        .expect("Album A present before retire");
    let full_a = full
        .albums
        .iter()
        .find(|a| a.album == album_a)
        .expect("Album A present in full snapshot");
    assert_eq!(full_a, before_a);
    assert!(
        inc.albums.iter().all(|a| a.album != album_a),
        "retiring unplayed copy on Album B must keep Album A unchanged and consistent"
    );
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
                     WHERE release_id = (SELECT id FROM release WHERE public_uuid = ?2)",
                    (as_of_ms, at_rel.as_bytes()),
                )?;
                conn.execute(
                    "UPDATE track SET display_added_at_ms = ?1
                     WHERE release_id = (SELECT id FROM release WHERE public_uuid = ?2)",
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
    rig.library
        .resolve(WriteRequest {
            method: "test.project_unreadable",
            command: None,
            client: None,
        })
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
    rig.library
        .resolve(WriteRequest {
            method: "test.project_recovered",
            command: None,
            client: None,
        })
        .unwrap();
    let recovered = rig.library.list_tracks(&params(None)).unwrap();
    assert_eq!(recovered.items[0].copies.len(), 1);
    assert!(recovered.catalog_revision > lost.catalog_revision);
}

fn seeded_totals_library_for_cursor() -> Library {
    use crate::history_tests::import_store_tests::stream;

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
    library
}

#[test]
fn totals_since_cursor_pagination_traverses_chunks() {
    use ritornel_contract::LinkTotalsSinceParams;

    let library = seeded_totals_library_for_cursor();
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
}

#[test]
fn totals_since_cursor_rejects_mismatched_since_revision() {
    use ritornel_contract::LinkTotalsSinceParams;

    let library = seeded_totals_library_for_cursor();
    let p1 = library
        .store
        .totals_since_page(&LinkTotalsSinceParams {
            since_revision: 0,
            cursor: None,
            limit: Some(2),
        })
        .unwrap();
    let p1_cursor = p1.next_cursor.unwrap();
    let since_err = library
        .store
        .totals_since_page(&LinkTotalsSinceParams {
            since_revision: 1,
            cursor: Some(p1_cursor),
            limit: Some(2),
        })
        .unwrap_err();
    assert!(matches!(since_err, crate::Error::Invalid(_)));
}

#[test]
fn totals_since_cursor_keeps_first_page_revision_across_hub_writes() {
    use ritornel_contract::LinkTotalsSinceParams;

    let library = seeded_totals_library_for_cursor();
    let p1 = library
        .store
        .totals_since_page(&LinkTotalsSinceParams {
            since_revision: 0,
            cursor: None,
            limit: Some(2),
        })
        .unwrap();
    let r1 = p1.library_revision;
    let p1_cursor = p1.next_cursor.unwrap();
    let bumped = library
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
    assert!(u64::try_from(bumped.revision).unwrap() > r1);
    let p2 = library
        .store
        .totals_since_page(&LinkTotalsSinceParams {
            since_revision: 0,
            cursor: Some(p1_cursor),
            limit: Some(2),
        })
        .unwrap();
    assert_eq!(p2.library_revision, r1);
    assert!(p2.recordings.iter().all(|r| r.updated_at_revision <= r1));
    assert!(p2.albums.iter().all(|a| a.updated_at_revision <= r1));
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
                "SELECT t.public_uuid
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

#[test]
fn totals_since_syncs_satellite_catalog_replica_via_sync_replica_totals() {
    use crate::history_tests::import_store_tests::stream;
    use ritornel_contract::LinkTotalsSinceParams;

    let library = library(6);
    let replica_path = library.scratch.path().join("totals-sync-catalog.db");
    library.store.export_catalog_replica(&replica_path).unwrap();
    let mut replica = rusqlite::Connection::open(&replica_path).unwrap();
    let baseline = library.store.totals_since(0).unwrap();

    let songs = tracks_page(&library, &params(None)).items;
    let first = &songs[0];
    let second = songs
        .iter()
        .find(|s| s.recording_id != first.recording_id && s.title.is_some())
        .unwrap();
    let mut s1 = stream(1_700_000_000_000, 200_000, first.title.as_deref().unwrap());
    s1.artist = first.artist_credit.clone().unwrap().text;
    s1.album = first.album_title.clone();
    let mut s2 = stream(1_700_000_600_000, 200_000, second.title.as_deref().unwrap());
    s2.artist = second.artist_credit.clone().unwrap().text;
    s2.album = second.album_title.clone();
    library
        .store
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x91; 16]),
            vec![s1, s2],
            "test 1.0".to_owned(),
        )
        .unwrap();
    library
        .store
        .history()
        .set_rating(
            WriteRequest {
                method: "library.setRating",
                command: None,
                client: None,
            },
            first.recording_id.into(),
            Some(95),
            |_, _| "{}".to_owned(),
        )
        .unwrap();

    let mut pages = Vec::new();
    let mut cursor = None;
    loop {
        let page = library
            .store
            .totals_since_page(&LinkTotalsSinceParams {
                since_revision: baseline.library_revision,
                cursor,
                limit: Some(1),
            })
            .unwrap();
        cursor = page.next_cursor.clone();
        pages.push(page);
        if cursor.is_none() {
            break;
        }
    }
    let mut rec_deltas = Vec::new();
    let mut alb_deltas = Vec::new();
    let uuid_id = |table: &str, id: Id| -> i64 {
        let sql = format!("SELECT id FROM {table} WHERE public_uuid = ?1");
        replica
            .query_row(&sql, [id.as_bytes()], |row| row.get(0))
            .unwrap()
    };
    for page in &pages {
        for r in &page.recordings {
            rec_deltas.push(ritornel_store::ReplicaRecordingState {
                listener_id: uuid_id("listener", r.listener_id.into()),
                recording_id: uuid_id("recording", r.recording_id.into()),
                plays: i64::try_from(r.play_count).unwrap(),
                last_played_at_ms: r.last_played_at_ms,
                last_played_date_ymd: r.last_played_date_ymd.map(i64::from),
                rating: r.rating.map(i64::from),
                loved_sources: i64::from(r.loved_sources),
                updated_at_revision: i64::try_from(r.updated_at_revision).unwrap(),
                rev: i64::try_from(r.rev).unwrap(),
            });
        }
        for a in &page.albums {
            let listener_id = uuid_id("listener", a.listener_id.into());
            let tile_key = match a.album {
                AlbumRef::ReleaseGroup { id } => uuid_id("release_group", id.into()),
                AlbumRef::Release { id } => -uuid_id("release", id.into()),
            };
            alb_deltas.push(ritornel_store::ReplicaAlbumTotal {
                listener_id,
                tile_key,
                plays: i64::try_from(a.play_count).unwrap(),
                last_played_at_ms: a.last_played_at_ms,
                last_played_date_ymd: a.last_played_date_ymd.map(i64::from),
                updated_at_revision: i64::try_from(a.updated_at_revision).unwrap(),
                rev: i64::try_from(a.rev).unwrap(),
            });
        }
    }
    let through = i64::try_from(pages.last().unwrap().library_revision).unwrap();
    ritornel_store::sync_replica_totals(&mut replica, through, &rec_deltas, &alb_deltas).unwrap();

    let rated_q = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::RatedAtLeast { rating: 90 },
        }),
        ..Query::default()
    };
    let hub_rated: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Songs, &rated_q, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let rep_rated: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Songs, &rated_q, None, 0)
            .unwrap()
            .into_iter()
            .map(|v| v[0].0)
            .collect();
    assert_eq!(hub_rated, rep_rated);
    assert!(!rep_rated.is_empty());

    let hub_by_plays: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(ritornel_catalog::list::row_tracks(
                conn,
                ListKind::Songs,
                &query(SortKey::Plays),
                None,
                0,
            )
            .unwrap())
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let rep_by_plays: Vec<i64> = ritornel_catalog::list::row_tracks(
        &replica,
        ListKind::Songs,
        &query(SortKey::Plays),
        None,
        0,
    )
    .unwrap()
    .into_iter()
    .map(|v| v[0].0)
    .collect();
    assert_eq!(hub_by_plays, rep_by_plays);
}

#[test]
fn locate_matches_full_list_across_all_orders_and_edge_cases() {
    use crate::history_tests::import_store_tests::stream;
    use crate::scan_tests::Rig;
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};

    let mut rig = Rig::new();
    // Create records with ties (year, plays, title, artist), a loose track, and a # artist.
    let specs = [
        (
            "Alpha/First/01 Dawn.flac",
            "a.flac",
            "Dawn",
            "Alpha",
            "First Record",
            "2020",
            "1",
            "1",
        ),
        (
            "Alpha/Second/01 Noon.flac",
            "b.flac",
            "Noon",
            "Alpha",
            "Second Record",
            "2020",
            "1",
            "2",
        ),
        (
            "Alpha/Second/02 Dusk.flac",
            "b.flac",
            "Dusk",
            "Alpha",
            "Second Record",
            "2020",
            "2",
            "1",
        ),
        (
            "Beta/Record/01 Echo.flac",
            "b.flac",
            "Echo",
            "The Beta",
            "Beta Album",
            "2018",
            "1",
            "1",
        ),
        (
            "Num/Rec/01 Nine.flac",
            "b.flac",
            "Nine",
            "99 Names",
            "99 Album",
            "",
            "1",
            "1",
        ),
    ];
    for (rel_path, fixture, title, artist, album, year, disc, track) in specs {
        rig.put(rel_path, fixture);
        let mut tag = Tag::new(TagType::VorbisComments);
        tag.insert_text(ItemKey::TrackTitle, title.into());
        tag.insert_text(ItemKey::TrackArtist, artist.into());
        tag.insert_text(ItemKey::AlbumArtist, artist.into());
        tag.insert_text(ItemKey::AlbumTitle, album.into());
        if !year.is_empty() {
            tag.insert_text(ItemKey::Year, year.into());
        }
        tag.insert_text(ItemKey::DiscNumber, disc.into());
        tag.insert_text(ItemKey::TrackNumber, track.into());
        tag.save_to_path(rig.root().join(rel_path), Default::default())
            .unwrap();
    }
    rig.put("Loose/01 Drift.flac", "b.flac");
    let mut loose_tag = Tag::new(TagType::VorbisComments);
    loose_tag.insert_text(ItemKey::TrackTitle, "Drift".into());
    loose_tag.insert_text(ItemKey::TrackArtist, "Alpha".into());
    loose_tag
        .save_to_path(rig.root().join("Loose/01 Drift.flac"), Default::default())
        .unwrap();
    rig.scan();

    // Give two tracks tied plays (1 each) and rate one >= 90.
    let all_songs = rig.library.list_tracks(&params(None)).unwrap().items;
    let dawn = all_songs
        .iter()
        .find(|s| s.title.as_deref() == Some("Dawn"))
        .unwrap();
    let noon = all_songs
        .iter()
        .find(|s| s.title.as_deref() == Some("Noon"))
        .unwrap();
    let mut s1 = stream(1_700_000_000_000, 200_000, "Dawn");
    s1.artist = "Alpha".into();
    s1.album = Some("First Record".into());
    let mut s2 = stream(1_700_000_600_000, 200_000, "Noon");
    s2.artist = "Alpha".into();
    s2.album = Some("Second Record".into());
    rig.library
        .history()
        .apply_streams(
            WriteRequest {
                method: crate::APPLY_METHOD,
                command: None,
                client: None,
            },
            Id::from_bytes([0x55; 16]),
            vec![s1, s2],
            "test 1.0".to_owned(),
        )
        .unwrap();
    rig.library
        .history()
        .set_rating(
            WriteRequest {
                method: "library.setRating",
                command: None,
                client: None,
            },
            dawn.recording_id.into(),
            Some(95),
            |_, _| "{}".to_owned(),
        )
        .unwrap();

    let missing = Id::from_bytes([0xee; 16]);

    // 1. Artists (unfiltered & text-filtered, ID + missing + prefix + # + punctuation)
    let artists = rig.library.list_artists(&params(None)).unwrap();
    for (idx, a) in artists.items.iter().enumerate() {
        let loc = rig
            .library
            .locate_artist(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_ms: None,
                target: ArtistLocateTarget::Artist {
                    artist_id: a.artist_id,
                },
            })
            .unwrap();
        assert_eq!((loc.index, loc.total), (Some(idx as u64), artists.total));
    }
    assert_eq!(
        rig.library
            .locate_artist(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_ms: None,
                target: ArtistLocateTarget::Artist {
                    artist_id: missing.into()
                },
            })
            .unwrap()
            .index,
        None
    );
    assert_eq!(
        rig.library
            .locate_artist(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_ms: None,
                target: ArtistLocateTarget::Prefix {
                    text: "the b".into()
                },
            })
            .unwrap()
            .index,
        artists
            .items
            .iter()
            .position(|a| a.name.as_deref() == Some("The Beta"))
            .map(|i| i as u64),
        "artists: {:?}",
        artists.items.iter().map(|a| &a.name).collect::<Vec<_>>()
    );
    assert_eq!(
        rig.library
            .locate_artist(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_ms: None,
                target: ArtistLocateTarget::Prefix {
                    text: "zzzz".into()
                },
            })
            .unwrap()
            .index,
        artists
            .items
            .iter()
            .position(|a| a.name.as_deref() == Some("99 Names"))
            .map(|i| i as u64),
        "artists: {:?}",
        artists.items.iter().map(|a| &a.name).collect::<Vec<_>>()
    );
    assert_eq!(
        rig.library
            .locate_artist(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_ms: None,
                target: ArtistLocateTarget::Prefix { text: "!!!".into() },
            })
            .unwrap()
            .index,
        artists
            .items
            .iter()
            .position(|a| a.name.as_deref() == Some("99 Names"))
            .map(|i| i as u64)
    );
    assert_eq!(
        rig.library
            .locate_artist(&ArtistsLocateParams {
                text: None,
                filter: None,
                sort: None,
                as_of_ms: None,
                target: ArtistLocateTarget::Prefix { text: "   ".into() },
            })
            .unwrap()
            .index,
        None
    );

    // 2. Albums across all 5 whole-library sorts + Discography (ByArtist & WithArtist)
    for sort in [
        SortKey::Artist,
        SortKey::Title,
        SortKey::Year,
        SortKey::Added,
        SortKey::Plays,
    ] {
        let page = rig.library.list_albums(&params(Some(sort))).unwrap();
        for (idx, a) in page.items.iter().enumerate() {
            let loc = rig
                .library
                .locate_album(&AlbumsLocateParams {
                    text: None,
                    filter: None,
                    sort: Some(sort),
                    as_of_ms: None,
                    target: AlbumLocateTarget::Album { album: a.album },
                })
                .unwrap();
            assert_eq!(
                (loc.index, loc.total),
                (Some(idx as u64), page.total),
                "{sort:?}"
            );
        }
        let wrong_kind = match page.items[0].album {
            AlbumRef::ReleaseGroup { id } => AlbumRef::Release {
                id: Id::from(id).into(),
            },
            AlbumRef::Release { id } => AlbumRef::ReleaseGroup {
                id: Id::from(id).into(),
            },
        };
        assert_eq!(
            rig.library
                .locate_album(&AlbumsLocateParams {
                    text: None,
                    filter: None,
                    sort: Some(sort),
                    as_of_ms: None,
                    target: AlbumLocateTarget::Album { album: wrong_kind },
                })
                .unwrap()
                .index,
            None
        );
    }
    // Year prefix locate parity ("20", "No year", non-year text)
    let by_year = rig
        .library
        .list_albums(&params(Some(SortKey::Year)))
        .unwrap();
    for typed in ["20", "201", "No year", "   ", "abc", "9999"] {
        let expected = if typed.trim().is_empty() {
            None
        } else {
            by_year
                .sections
                .as_ref()
                .unwrap()
                .iter()
                .find(|s| s.label.starts_with(typed.trim()))
                .map(|s| s.index)
        };
        let got = rig
            .library
            .locate_album(&AlbumsLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Year),
                as_of_ms: None,
                target: AlbumLocateTarget::Prefix { text: typed.into() },
            })
            .unwrap()
            .index;
        assert_eq!(got, expected, "year prefix {typed:?}");
    }
    // Discography (ByArtist & WithArtist)
    let alpha_id = artists
        .items
        .iter()
        .find(|a| a.name.as_deref() == Some("Alpha"))
        .unwrap()
        .artist_id;
    for pred in [
        Predicate::ByArtist {
            artist_id: alpha_id,
        },
        Predicate::WithArtist {
            artist_id: alpha_id,
        },
    ] {
        let filter = Some(Filter {
            version: FILTER_VERSION,
            predicate: pred,
        });
        let disco = rig
            .library
            .list_albums(&ListParams {
                filter: filter.clone(),
                sort: Some(SortKey::Discography),
                limit: Some(crate::MAX_PAGE_ROWS),
                ..ListParams::default()
            })
            .unwrap();
        for (idx, a) in disco.items.iter().enumerate() {
            let loc = rig
                .library
                .locate_album(&AlbumsLocateParams {
                    text: None,
                    filter: filter.clone(),
                    sort: Some(SortKey::Discography),
                    as_of_ms: None,
                    target: AlbumLocateTarget::Album { album: a.album },
                })
                .unwrap();
            assert_eq!((loc.index, loc.total), (Some(idx as u64), disco.total));
        }
    }

    // 3. Songs across Title, Album (released + loose tracks + null disc/track), Plays + Filtered
    for sort in [SortKey::Title, SortKey::Album, SortKey::Plays] {
        let page = rig.library.list_tracks(&params(Some(sort))).unwrap();
        assert!(
            page.items.iter().any(|s| s.release_id.is_none()),
            "loose track present"
        );
        for (idx, s) in page.items.iter().enumerate() {
            let loc = rig
                .library
                .locate_track(&TracksLocateParams {
                    text: None,
                    filter: None,
                    sort: Some(sort),
                    as_of_ms: None,
                    target: TrackLocateTarget::Track {
                        track_id: s.track_id,
                    },
                })
                .unwrap();
            assert_eq!(
                (loc.index, loc.total),
                (Some(idx as u64), page.total),
                "{sort:?}"
            );
        }
    }
    // Filtered Songs locate: rated >= 90 includes Dawn, excludes Noon.
    let rated = Some(Filter {
        version: FILTER_VERSION,
        predicate: Predicate::RatedAtLeast { rating: 90 },
    });
    let rated_songs = rig
        .library
        .list_tracks(&ListParams {
            filter: rated.clone(),
            sort: Some(SortKey::Title),
            limit: Some(crate::MAX_PAGE_ROWS),
            ..ListParams::default()
        })
        .unwrap();
    assert_eq!(rated_songs.total, 1);
    assert_eq!(
        rig.library
            .locate_track(&TracksLocateParams {
                text: None,
                filter: rated.clone(),
                sort: Some(SortKey::Title),
                as_of_ms: None,
                target: TrackLocateTarget::Track {
                    track_id: dawn.track_id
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
                filter: rated,
                sort: Some(SortKey::Title),
                as_of_ms: None,
                target: TrackLocateTarget::Track {
                    track_id: noon.track_id
                },
            })
            .unwrap()
            .index,
        None
    );
    // Prefix locate on Songs/Album only matches released tracks (never loose tracks past Z).
    let by_album = rig
        .library
        .list_tracks(&params(Some(SortKey::Album)))
        .unwrap();
    assert_eq!(
        rig.library
            .locate_track(&TracksLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Album),
                as_of_ms: None,
                target: TrackLocateTarget::Prefix {
                    text: "zzzz".into()
                },
            })
            .unwrap()
            .index,
        by_album
            .items
            .iter()
            .position(|s| s.release_id.is_some()
                && s.artist_credit
                    .as_ref()
                    .is_some_and(|c| c.text == "99 Names"))
            .map(|i| i as u64)
    );
}
