//! Stateless lists over an invented library: membership, order, sections,
//! rows, search, locating, and filtering.

use ritornel_contract::{
    AlbumLocateTarget, AlbumRef, AlbumTile, AlbumsLocateParams, ArtistLocateTarget, ArtistRow,
    ArtistsLocateParams, FILTER_VERSION, Filter, Id, ListKind, ListParams, Page, Predicate, Query,
    Section, Sort, SortKey, TrackLocateTarget, TrackRow, TracksLocateParams,
};
use ritornel_domain::normalize::fold;
use ritornel_playback::Catalog as _;
use ritornel_store::{InvalidationSet, WriteScope};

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
    library.store.list_albums(p, false).unwrap()
}

fn tracks_page(library: &Library, p: &ListParams) -> Page<TrackRow> {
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
    sorted.sort_by_key(|key| (fold::letter(key) == '#', key.clone()));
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
        let page = albums_page(&library, &params(Some(sort.clone())));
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
            .locate_album(
                &AlbumsLocateParams {
                    text: None,
                    filter: None,
                    sort: Some(SortKey::Year),
                    as_of_at_ms: None,
                    target: AlbumLocateTarget::Prefix {
                        text: typed.to_owned(),
                    },
                },
                false,
            )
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
fn unknown_list_or_order_is_refused() {
    let library = library(5);
    let invalid = |refused| matches!(refused, Err(crate::list::ListError::Invalid(_)));
    let tempo = Query {
        sort: Some(vec![Sort {
            key: SortKey::parse("tempo"),
        }]),
        ..Query::default()
    };
    let store = &library.store;
    assert!(invalid(store.validate_query(ListKind::Albums, &tempo)));
    let playlists = ListKind::parse("playlists");
    assert!(invalid(store.validate_query(playlists, &Query::default())));
    let by_tempo = params(Some(SortKey::parse("tempo")));
    assert!(invalid(store.list_albums(&by_tempo, false).map(drop)));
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
    let refused = library.store.list_albums(&later, false);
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
                sort: Some(sort.clone()),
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
                    sort: Some(sort.clone()),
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
            as_of_at_ms: None,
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
                as_of_at_ms: None,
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
            as_of_at_ms: None,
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
                as_of_at_ms: None,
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
            .locate_album(
                &AlbumsLocateParams {
                    text: None,
                    filter: None,
                    sort: Some(SortKey::Title),
                    as_of_at_ms: None,
                    target: AlbumLocateTarget::Album { album },
                },
                false,
            )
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
    let albums_page = rig.library.list_albums(&list_params(None), false).unwrap();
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
    let song_titles = |songs: &[TrackRow]| -> Vec<String> {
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
        .list_albums(
            &ListParams {
                filter: Some(Filter {
                    version: FILTER_VERSION,
                    predicate: Predicate::WithArtist {
                        artist_id: unknown.artist_id,
                    },
                }),
                sort: Some(SortKey::Discography),
                limit: Some(crate::MAX_PAGE_ROWS),
                ..ListParams::default()
            },
            false,
        )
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
    let scoped = request.scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
    rig.library
        .write(scoped, |write| {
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
    let song_titles = |rows: &[TrackRow]| -> Vec<String> {
        rows.iter()
            .map(|s| s.title.clone().unwrap_or_default())
            .collect()
    };
    let mut before = album_titles(&rig.library.list_albums(&params(None), false).unwrap().items);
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

    let albums = rig.library.list_albums(&params(None), false).unwrap().items;
    assert_eq!(album_titles(&albums), ["Tin Weather"]);
    let artists = rig.library.list_artists(&params(None)).unwrap().items;
    assert_eq!(artist_names(&artists), ["Moss Arcade"]);
    let artist = &artists[0];
    assert_eq!((artist.album_count, artist.track_count), (1, 1));
    // The artist's page: their records, and those they are on a song of.
    let theirs = rig
        .library
        .list_albums(
            &ListParams {
                filter: Some(Filter {
                    version: FILTER_VERSION,
                    predicate: Predicate::WithArtist {
                        artist_id: artist.artist_id,
                    },
                }),
                sort: Some(SortKey::Discography),
                limit: Some(crate::MAX_PAGE_ROWS),
                ..ListParams::default()
            },
            false,
        )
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
        assert!(found.tracks.len() <= 1, "{typed}: {:?}", found.tracks);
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
        .list_albums(&params(Some(SortKey::Title)), false)
        .unwrap()
        .items;
    assert_eq!(album_titles(&rows), ["Tin Weather"]);
    assert_eq!(
        rig.library
            .locate_album(
                &AlbumsLocateParams {
                    text: None,
                    filter: None,
                    sort: Some(SortKey::Title),
                    as_of_at_ms: None,
                    target: AlbumLocateTarget::Prefix {
                        text: "tin".to_owned(),
                    },
                },
                false
            )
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
                }
                .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
                move |write| {
                    write.connection().execute_batch(sql)?;
                    Ok(String::new())
                },
            )
            .unwrap();
    };
    set("UPDATE source_item SET missing_since_ms = 1 WHERE item_kind = 'file'");
    assert_eq!(
        album_titles(&rig.library.list_albums(&params(None), false).unwrap().items),
        ["Tin Weather"]
    );
    set(
        "UPDATE source_item SET retired_at_ms = 1 WHERE item_kind = 'file';
         UPDATE release SET listed = 0, tile_key = NULL;
         UPDATE track SET listed = 0, filed_title = NULL;",
    );
    assert!(
        rig.library
            .list_albums(&params(None), false)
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
        let songs = rig.library.search(typed, 10).unwrap().tracks;
        assert_eq!(songs.len(), 1, "{typed}");
        assert_eq!(songs[0].track.title.as_deref(), Some("Quæł Søl"));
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
    let songs = lib.store.search("harbor", 10).unwrap().tracks;
    assert_eq!(
        songs
            .iter()
            .filter_map(|hit| hit.track.title.as_deref())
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
    assert_eq!(rig.library.search(typed, 10).unwrap().tracks.len(), 1);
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
    let locate = |library: &crate::LibraryStore, text: &str| {
        library
            .locate_track(&TracksLocateParams {
                text: None,
                filter: None,
                sort: Some(SortKey::Album),
                as_of_at_ms: None,
                target: TrackLocateTarget::Prefix { text: text.into() },
            })
            .unwrap()
            .index
    };
    assert_eq!(locate(&rig.library, "Moss"), Some(0));
    assert_eq!(locate(&rig.library, "Zinc"), None);

    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    rig.put("Numbers/01 Nine.flac", "b.flac");
    let mut tag = Tag::new(TagType::VorbisComments);
    tag.insert_text(ItemKey::TrackTitle, "Nine".into());
    tag.insert_text(ItemKey::AlbumTitle, "Nine Songs".into());
    tag.insert_text(ItemKey::AlbumArtist, "99 Names".into());
    tag.insert_text(ItemKey::TrackArtist, "99 Names".into());
    tag.save_to_path(rig.root().join("Numbers/01 Nine.flac"), Default::default())
        .unwrap();
    rig.scan();
    let page = rig
        .library
        .list_tracks(&params(Some(SortKey::Album)))
        .unwrap();
    let index = locate(&rig.library, "zzzz").unwrap();
    let song = &page.items[index as usize];
    assert_eq!(song.title.as_deref(), Some("Nine"));
    assert!(song.release_id.is_some());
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
        zone_name: "Europe/London".to_owned(),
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

fn song_rows(library: &Library, params: &ListParams) -> Vec<TrackRow> {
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
    let mut added: Vec<i64> = all.iter().filter_map(|song| song.added_at_ms).collect();
    added.sort_unstable();
    let days = u32::try_from((now - added[added.len() / 2]) / day + 1).unwrap();
    type Holds<'a> = Box<dyn Fn(&ritornel_contract::TrackRow) -> bool + 'a>;
    let cases: Vec<(Predicate, Holds<'_>)> = vec![
        (
            Predicate::RatedAtLeast { rating: 70 },
            Box::new(|song| song.rating.is_some_and(|stars| stars >= 70)),
        ),
        (
            Predicate::AddedWithin { days },
            Box::new(|song| {
                song.added_at_ms
                    .is_some_and(|at| at >= now - i64::from(days) * day)
            }),
        ),
        (
            Predicate::PlayedWithin { days: 200 },
            Box::new(|song| {
                song.last_played_at_ms
                    .is_some_and(|at| at >= now - 200 * day)
            }),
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
fn locate_track_respects_rating_filter() {
    let library = played_and_rated();
    let p = narrowed(Predicate::RatedAtLeast { rating: 90 });
    let first = song_rows(&library, &p)[0].track_id;
    let excluded = song_rows(&library, &params(None))
        .into_iter()
        .find(|song| song.rating.unwrap_or_default() < 90)
        .unwrap()
        .track_id;
    for (track_id, expected) in [(first, Some(0)), (excluded, None)] {
        let located = library
            .store
            .locate_track(&TracksLocateParams {
                text: None,
                filter: p.filter.clone(),
                sort: p.sort.clone(),
                as_of_at_ms: None,
                target: TrackLocateTarget::Track { track_id },
            })
            .unwrap();
        assert_eq!(located.index, expected);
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
                as_of_at_ms: None,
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
            .locate_album(
                &AlbumsLocateParams {
                    text: None,
                    filter: None,
                    sort: Some(SortKey::Plays),
                    as_of_at_ms: None,
                    target: AlbumLocateTarget::Prefix {
                        text: "a".to_owned(),
                    },
                },
                false
            )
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
fn lifetime_play_bounds_partition_both_lists() {
    let lib = played_and_rated();
    let never = narrowed(Predicate::Plays {
        at_least: None,
        at_most: Some(0),
    });
    let played = narrowed(Predicate::Plays {
        at_least: Some(1),
        at_most: None,
    });
    for (all, zero, some) in [
        (
            artists_page(&lib, &params(None)).total,
            artists_page(&lib, &never).total,
            artists_page(&lib, &played).total,
        ),
        (
            tracks_page(&lib, &params(None)).total,
            tracks_page(&lib, &never).total,
            tracks_page(&lib, &played).total,
        ),
        (
            albums_page(&lib, &params(None)).total,
            albums_page(&lib, &never).total,
            albums_page(&lib, &played).total,
        ),
    ] {
        assert_eq!(all, zero + some);
        assert!(some > 0);
    }
    assert!(
        album_rows(&lib, &never)
            .iter()
            .all(|a| a.play_count == Some(0))
    );
    assert!(song_rows(&lib, &never).iter().all(|s| s.play_count == 0));
    for a in album_rows(&lib, &played) {
        assert!(a.play_count.unwrap() > 0);
    }
}
#[test]
fn release_ranges_match_the_album_year() {
    let lib = library(45);
    let releases = narrowed(Predicate::Released {
        from_year: 1990,
        through_year: 1999,
    });
    let in_range = |year: Option<i64>| year.is_some_and(|y| (1990..=1999).contains(&y));
    assert_eq!(
        album_rows(&lib, &releases),
        album_rows(&lib, &params(None))
            .into_iter()
            .filter(|a| in_range(a.year))
            .collect::<Vec<_>>()
    );
}

#[test]
fn artist_play_counts_follow_the_artist_page() {
    let lib = played_and_rated();
    let listener = lib.store.history().default_listener().unwrap().unwrap();
    let today = crate::Today {
        year: 2026,
        month: 12,
        date: 20261231,
        now_ms: 1_798_718_400_000,
    };
    let order = params(Some(SortKey::Plays));
    let ranked = artists_page(&lib, &order);
    assert!(ranked.items.iter().any(|a| a.play_count.unwrap() > 0));
    assert!(
        ranked
            .items
            .windows(2)
            .all(|p| p[0].play_count >= p[1].play_count)
    );
    for artist in &ranked.items {
        let history = lib
            .store
            .artist_history(listener, artist.artist_id.into(), today)
            .unwrap();
        assert_eq!(artist.play_count, Some(history.map_or(0, |h| h.plays)));
    }
    let filtered = ListParams {
        sort: Some(SortKey::Plays),
        ..narrowed(Predicate::All {
            of: vec![
                Predicate::Plays {
                    at_least: Some(2),
                    at_most: None,
                },
                Predicate::PlayedDuring {
                    year: 2025,
                    month: None,
                    at_least: None,
                },
            ],
        })
    };
    let year = artists_page(&lib, &filtered);
    assert!(year.items.len() > 1);
    assert!(
        year.items
            .windows(2)
            .all(|p| p[0].play_count >= p[1].play_count)
    );
    let second = &year.items[1];
    let page = artists_page(
        &lib,
        &ListParams {
            limit: Some(1),
            offset: 1,
            ..filtered.clone()
        },
    );
    assert_eq!(page.items, std::slice::from_ref(second));
    let found = lib
        .store
        .locate_artist(&ArtistsLocateParams {
            text: None,
            filter: filtered.filter.clone(),
            sort: filtered.sort.clone(),
            as_of_at_ms: None,
            target: ArtistLocateTarget::Artist {
                artist_id: second.artist_id,
            },
        })
        .unwrap();
    assert_eq!(found.index, Some(1));
    assert_eq!(found.total, year.total);
    let by_name = artists_page(
        &lib,
        &ListParams {
            sort: None,
            include_sections: Some(true),
            ..filtered
        },
    );
    assert!(by_name.items.contains(second));
    assert!(by_name.sections.is_some_and(|s| !s.is_empty()));
}

#[test]
fn local_period_counts_determine_positions() {
    let lib = played_and_rated();
    let period = |month, at_least| ListParams {
        sort: Some(SortKey::Plays),
        ..narrowed(Predicate::PlayedDuring {
            year: 2025,
            month,
            at_least,
        })
    };
    let year = period(None, None);
    let albums = album_rows(&lib, &year);
    let tracks = song_rows(&lib, &year);
    assert!(albums.len() > 1 && tracks.len() > 1);
    assert!(
        albums
            .windows(2)
            .all(|p| p[0].play_count >= p[1].play_count)
    );
    assert!(
        tracks
            .windows(2)
            .all(|p| p[0].play_count >= p[1].play_count)
    );
    let mut months = std::collections::HashMap::new();
    for month in 1..=12 {
        for album in album_rows(&lib, &period(Some(month), None)) {
            *months.entry(album.album.id()).or_insert(0u64) += album.play_count.unwrap();
        }
    }
    for album in &albums {
        assert_eq!(months.get(&album.album.id()).copied(), album.play_count);
    }
    let (queued, start) = lib
        .store
        .resolve_playback_query(
            ritornel_contract::QueryCollection::Tracks,
            year.sort.clone(),
            year.filter.as_ref(),
            None,
            Some(tracks[1].track_id),
        )
        .unwrap();
    assert_eq!(start, Some(1));
    assert_eq!(
        queued,
        tracks
            .iter()
            .map(|s| Id::from(s.track_id))
            .collect::<Vec<_>>()
    );
    let mut by_title = year.clone();
    by_title.sort = Some(SortKey::Title);
    for album in album_rows(&lib, &by_title) {
        assert_eq!(album.play_count, months.get(&album.album.id()).copied());
    }
    let mut only_counts = year.clone();
    only_counts.limit = Some(0);
    let count = albums_page(&lib, &only_counts);
    assert_eq!(count.total, albums.len() as u64);
    assert!(count.items.is_empty());
    let first = year.filter.clone().unwrap().predicate;
    let duplicate = narrowed(Predicate::All {
        of: vec![first.clone(), first],
    });
    assert!(lib.store.list_tracks(&duplicate).is_err());
    let twice = period(None, Some(2));
    assert_eq!(
        song_rows(&lib, &twice),
        tracks
            .iter()
            .filter(|t| t.play_count >= 2)
            .cloned()
            .collect::<Vec<_>>()
    );
    let page = ListParams {
        offset: 1,
        limit: Some(1),
        ..year.clone()
    };
    assert_eq!(album_rows(&lib, &page), [albums[1].clone()]);
    let found = lib
        .store
        .locate_album(
            &AlbumsLocateParams {
                text: None,
                filter: year.filter.clone(),
                sort: year.sort.clone(),
                as_of_at_ms: None,
                target: AlbumLocateTarget::Album {
                    album: albums[1].album,
                },
            },
            false,
        )
        .unwrap();
    assert_eq!(found.index, Some(1));
    assert_eq!(found.total, albums.len() as u64);
    let song = &tracks[0];
    let recording = Id::from(song.recording_id);
    let count: i64 = lib
        .store
        .read(move |db| {
            Ok(db.query_row(
                "SELECT count(*) FROM play_event p JOIN recording r ON p.recording_id=r.id
         WHERE r.public_uuid=?1 AND p.counts=1 AND p.excluded=0
         AND p.local_date_ymd BETWEEN 20250101 AND 20251231",
                [recording.as_bytes()],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(song.play_count, count as u64);
    let lifetime = song_rows(&lib, &params(None));
    assert!(
        lifetime
            .iter()
            .find(|t| t.track_id == song.track_id)
            .unwrap()
            .play_count
            >= song.play_count
    );
}

#[test]
fn a_figure_or_a_set_no_list_takes_is_refused() {
    let library = library(3);
    let id = crate::Id::from_bytes([1; 16]);
    for predicate in [
        Predicate::PlayedDuring {
            year: 2024,
            month: Some(13),
            at_least: None,
        },
        Predicate::PlayedDuring {
            year: 0,
            month: None,
            at_least: None,
        },
        Predicate::PlayedDuring {
            year: 2024,
            month: None,
            at_least: Some(0),
        },
        Predicate::Released {
            from_year: 2001,
            through_year: 1999,
        },
        Predicate::Plays {
            at_least: Some(9),
            at_most: Some(2),
        },
        Predicate::Plays {
            at_least: None,
            at_most: None,
        },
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
        let refused = library
            .store
            .list_albums(&narrowed(predicate.clone()), false);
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
            rig.library.search(typed, 10).unwrap().tracks.len(),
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
    let never = narrowed(Predicate::Plays {
        at_least: None,
        at_most: Some(0),
    });
    let year = narrowed(Predicate::PlayedDuring {
        year: 2018,
        month: None,
        at_least: None,
    });
    for q in [&never, &year, &params(Some(SortKey::Plays))] {
        assert!(matches!(
            library.store.list_artists(q),
            Err(crate::list::ListError::Engine(
                crate::Error::HistoryRebuilding
            ))
        ));
    }
    for q in [&base, &with_missing_artist, &never, &year] {
        for err in [
            library.store.list_tracks(q).unwrap_err(),
            library.store.list_albums(q, false).unwrap_err(),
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
                    }
                    .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
                for (index, sql) in ritornel_catalog::list::hot_list_queries() {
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
    // A SELECT within a statement counts too, as the one in each read of covers that tells
    // whether a release's own art is small.
    assert!(
        short_stmts <= 56 && long_stmts <= 35 && acdc_stmts <= 25,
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
        // so `AlbumTile::quality` and `TrackRow::copies` are hub-only; everything else
        // (IDs, ordering, tiering, counts, plays, ratings, loved) must match identically.
        for album in &mut hub.albums {
            album.quality = None;
        }
        for found in &mut hub.tracks {
            found.track.copies.clear();
        }
        assert_eq!(
            hub, rep,
            "hub vs catalog.db replica mismatch for {query_text:?}"
        );
        assert!(
            !hub.artists.is_empty() || !hub.albums.is_empty() || !hub.tracks.is_empty(),
            "expected matches for {query_text:?}"
        );
    }
    let has_song = |q: &str, wanted: &str| {
        let h = library.store.search(q, 100).unwrap();
        let r = ritornel_catalog::Catalog::search_connection(&replica, q, 100).unwrap();
        assert!(
            h.tracks
                .iter()
                .any(|s| s.track.title.as_deref() == Some(wanted)),
            "hub {q:?} missing {wanted:?}: {:?}",
            h.tracks
        );
        assert!(
            r.tracks
                .iter()
                .any(|s| s.track.title.as_deref() == Some(wanted)),
            "replica {q:?} missing {wanted:?}: {:?}",
            r.tracks
        );
    };
    has_song("u2", "Live at U2");
    has_song("u2", "U.2");
    assert_eq!(
        library.store.search("u2", 1).unwrap().tracks[0]
            .track
            .title
            .as_deref(),
        Some("U.2")
    );
    assert_eq!(
        ritornel_catalog::Catalog::search_connection(&replica, "u2", 1)
            .unwrap()
            .tracks[0]
            .track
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
    assert!(!qo_res.tracks.is_empty());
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

/// Its artists, albums and songs have the covers that the hub shows, also the
/// downloaded ones.
#[test]
fn catalog_replica_shows_the_covers_of_the_hub() {
    let library = crate::invent::testing::library_drawing(4);
    let first = |sql: &str| -> String {
        let name = library
            .store
            .read(|db| Ok(db.query_row(sql, [], |row| row.get(0))?));
        name.unwrap()
    };
    let names = [
        "SELECT display_title FROM release ORDER BY id",
        "SELECT display_title FROM track ORDER BY id",
        "SELECT ac.display_text FROM release r
         JOIN artist_credit ac ON ac.id = r.display_artist_credit_id ORDER BY r.id",
    ];
    let names = names.map(first);
    // A picture of no file shows for all of them.
    crate::invent::testing::tamper(
        &library.store,
        "INSERT INTO image (public_uuid, content_hash, mime_type, size_bytes, rev)
         VALUES (zeroblob(16), zeroblob(32), 'image/png', 1, 1);
         DELETE FROM artist_image;
         INSERT INTO artwork_display
           (subject_kind, subject_key, entity_id, override_own, image_id, source, reference,
            edition_unsure, shown_at_ms, rev)
         SELECT 'album_cover', r.id, r.id, 1, p.id, 'tin', 'front', 0, 1, 1
         FROM release r JOIN image p ON p.content_hash = zeroblob(32)",
    );
    let path = library.scratch.path().join("covers-catalog.db");
    library.store.export_catalog_replica(&path).unwrap();
    let read_only = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
    let replica = rusqlite::Connection::open_with_flags(&path, read_only).unwrap();
    let downloaded = Some(Id::from_bytes([0; 16]).into());
    let found = names
        .map(|name| ritornel_catalog::Catalog::search_connection(&replica, &name, 10).unwrap());
    assert_eq!(found[0].albums[0].image_id, downloaded);
    assert_eq!(found[1].tracks[0].image_id, downloaded);
    assert_eq!(found[2].artists[0].image_id, downloaded);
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
                ritornel_catalog::list::row_tracks(conn, ListKind::Tracks, &rated_query, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|tracks| tracks[0].0)
        .collect();
    let rep_songs: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Tracks, &rated_query, None, 0)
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
                       (id, public_uuid, source_id, item_kind, provider_key,
                        first_seen_at_ms, current_recording_id, rev)
                     SELECT ?1, ?2, source_id, 'file', 'unplayed/01.flac',
                            1000, ?3, ?4
                     FROM source_item WHERE id = ?5",
                    (si_unplayed, si_pid.as_bytes(), rec2, rev, si2),
                )?;
                conn.execute(
                    "INSERT INTO source_item_revision
                       (source_item_id, revision_number, observed_at_ms, payload_hash,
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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

/// Shelves a newer server filed records on are ones this side does not know:
/// each is a section of its own with no shelf, newest first, before the
/// records the artist appears on, and the artist's own.
#[test]
fn discography_unknown_shelves_are_own_sections_before_appears_on() {
    use crate::invent::testing::tamper;
    use crate::scan_tests::Rig;
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};
    use ritornel_contract::{Section, Shelf};

    let mut rig = Rig::new();
    let records = [
        ("Early", "Main Act"),
        ("Late", "Main Act"),
        ("Newest", "Main Act"),
        ("Oldest", "Main Act"),
        ("Guested", "Other Act"),
    ];
    for (n, (title, album_artist)) in records.into_iter().enumerate() {
        let path = format!("{title}/01.flac");
        rig.put(&path, if n % 2 == 0 { "a.flac" } else { "b.flac" });
        let mut tags = Tag::new(TagType::VorbisComments);
        for (key, value) in [
            (ItemKey::TrackTitle, title),
            (ItemKey::AlbumTitle, title),
            (ItemKey::TrackArtist, "Main Act"),
            (ItemKey::AlbumArtist, album_artist),
        ] {
            tags.insert_text(key, value.into());
        }
        tags.save_to_path(rig.root().join(&path), Default::default())
            .unwrap();
    }
    rig.scan();
    tamper(
        &rig.library,
        "UPDATE artist_tile_shelf SET
           shelf = CASE WHEN filed_title LIKE 'early%' OR filed_title LIKE 'late%' THEN 5
                        WHEN filed_title LIKE 'newest%' OR filed_title LIKE 'oldest%' THEN 6
                        ELSE shelf END,
           year = CASE WHEN filed_title LIKE 'early%' THEN 2001
                       WHEN filed_title LIKE 'late%' THEN 2020
                       WHEN filed_title LIKE 'newest%' THEN 2026
                       WHEN filed_title LIKE 'oldest%' THEN 1999
                       ELSE year END",
    );
    let artist = rig
        .library
        .list_artists(&params(None))
        .unwrap()
        .items
        .into_iter()
        .find(|artist| artist.name.as_deref() == Some("Main Act"))
        .unwrap();
    assert_eq!(artist.album_count, 4);
    let of_artist = |predicate: Predicate, sort: SortKey| {
        let page = rig
            .library
            .list_albums(
                &ListParams {
                    filter: Some(Filter {
                        version: FILTER_VERSION,
                        predicate,
                    }),
                    ..params(Some(sort))
                },
                false,
            )
            .unwrap();
        let titles: Vec<String> = page
            .items
            .iter()
            .map(|album| album.title.clone().unwrap_or_default())
            .collect();
        (titles, page.sections.unwrap_or_default())
    };
    let other = |index| Section {
        label: "Other records".to_owned(),
        index,
        shelf: None,
    };

    let with = Predicate::WithArtist {
        artist_id: artist.artist_id,
    };
    let (titles, sections) = of_artist(with, SortKey::Discography);
    assert_eq!(titles, ["Late", "Early", "Newest", "Oldest", "Guested"]);
    let appears = Section {
        label: "Appears on".to_owned(),
        index: 4,
        shelf: Some(Shelf::AppearsOn),
    };
    assert_eq!(sections, [other(0), other(2), appears]);

    let by = || Predicate::ByArtist {
        artist_id: artist.artist_id,
    };
    let (titles, sections) = of_artist(by(), SortKey::Discography);
    assert_eq!(titles, ["Late", "Early", "Newest", "Oldest"]);
    assert_eq!(sections, [other(0), other(2)]);
    let (titles, _) = of_artist(by(), SortKey::Title);
    assert_eq!(titles, ["Early", "Late", "Newest", "Oldest"]);
}

#[test]
fn filtered_discography_guest_does_not_leak_sibling_edition() {
    use crate::scan_tests::Rig;
    use lofty::prelude::{ItemKey, TagExt};
    use lofty::tag::{Tag, TagType};

    let mut rig = Rig::new();
    for (path, fixture, artist, edition, release) in [
        (
            "A/01.flac",
            "a.flac",
            "Guest Star",
            "Edition A",
            "22222222-2222-4222-8222-222222222201",
        ),
        (
            "B/01.flac",
            "b.flac",
            "Main Act",
            "Edition B",
            "22222222-2222-4222-8222-222222222202",
        ),
    ] {
        rig.put(path, fixture);
        let mut tags = Tag::new(TagType::VorbisComments);
        for (key, value) in [
            (ItemKey::TrackTitle, edition),
            (ItemKey::AlbumTitle, edition),
            (ItemKey::TrackArtist, artist),
            (ItemKey::AlbumArtist, "Main Act"),
            (ItemKey::MusicBrainzReleaseId, release),
            (
                ItemKey::MusicBrainzReleaseGroupId,
                "11111111-1111-4111-8111-111111111111",
            ),
        ] {
            tags.insert_text(key, value.into());
        }
        tags.save_to_path(rig.root().join(path), Default::default())
            .unwrap();
    }
    rig.scan();
    let group: i64 = rig
        .one("SELECT DISTINCT release_group_id FROM release")
        .parse()
        .unwrap();
    let request = || WriteRequest {
        method: "test.expand",
        command: None,
        client: None,
    };
    let scoped = request().scoped(WriteScope::CurationOnly, InvalidationSet::NONE);
    rig.library
        .write(scoped, move |write| {
            write.connection().execute(
                "INSERT INTO curation_decision
                (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
             VALUES (?1, 'group_presentation', 'actor', 'person', ?2, 2000, ?3)",
                (
                    Id::from_bytes([0x77; 16]).as_bytes(),
                    serde_json::json!({
                        "releaseGroupId": group, "presentation": "expanded"
                    })
                    .to_string(),
                    write.rev(),
                ),
            )?;
            write.advance_catalog_revision();
            Ok(String::new())
        })
        .unwrap();
    rig.library.resolve(request()).unwrap();
    let editions = rig.library.list_albums(&params(None), false).unwrap().items;
    assert_eq!(editions.len(), 2);
    let guest = rig
        .library
        .list_tracks(&params(None))
        .unwrap()
        .items
        .into_iter()
        .find(|song| song.title.as_deref() == Some("Edition A"))
        .unwrap();
    let guest_id = guest.artist_credit.unwrap().artist_ids[0];

    let filtered = ListParams {
        text: Some("edition".to_owned()),
        sort: Some(SortKey::Discography),
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist {
                artist_id: guest_id,
            },
        }),
        include_sections: Some(true),
        ..params(None)
    };
    let page = rig.library.list_albums(&filtered, false).unwrap();
    let ids: Vec<_> = page.items.iter().map(|r| r.album).collect();
    assert_eq!(
        ids,
        [AlbumRef::Release {
            id: guest.release_id.unwrap()
        }]
    );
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
                 WHERE s.shelf = ?1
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
                [ritornel_catalog::list::discography::APPEARS_ON],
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
            }
            .scoped(
                WriteScope::ItemsOnly,
                InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA,
            ),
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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
                           (id, public_uuid, source_id, item_kind, provider_key,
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
                           (id, source_item_id, revision_number, payload_hash, payload_zstd,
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
            }
            .scoped(
                WriteScope::ItemsOnly,
                InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA,
            ),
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
            }
            .scoped(
                WriteScope::ItemsOnly,
                InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA,
            ),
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
            }
            .scoped(
                WriteScope::ItemsOnly,
                InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA,
            ),
            move |write| {
                let conn = write.connection();
                let rev = write.rev();
                let payload = build_seed_payload(path_owned, spec, [21; 32]);
                let json = serde_json::to_string(&payload).unwrap();
                let hash = *blake3::hash(json.as_bytes()).as_bytes();
                let rev_id = 965_000 + rev_no;
                conn.execute(
                    "INSERT INTO source_item_revision
                       (id, source_item_id, revision_number, payload_hash, payload_zstd,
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
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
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

    let reissue = narrowed(Predicate::Released {
        from_year: 2020,
        through_year: 2020,
    });
    let tracks = song_rows(&library, &reissue);
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].title.as_deref(), Some("Reissue 2020"));
    assert_eq!(album_rows(&library, &reissue)[0].year, Some(2020));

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
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Tracks, &all_q, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let hub_artist_ids: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Tracks, &artist_q, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let rep_all_ids: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Tracks, &all_q, None, 0)
            .unwrap()
            .into_iter()
            .map(|v| v[0].0)
            .collect();
    let rep_artist_ids: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Tracks, &artist_q, None, 0)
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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

    let track_album_sql = ritornel_catalog::list::hot_list_queries()
        .into_iter()
        .find_map(|(name, sql)| (name == "track_album").then_some(sql))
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
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Tracks, &all_q, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let hub_loose_ids: Vec<i64> = library
        .store
        .read_snapshot(|conn| {
            Ok(
                ritornel_catalog::list::row_tracks(conn, ListKind::Tracks, &no_record_q, None, 0)
                    .unwrap(),
            )
        })
        .unwrap()
        .into_iter()
        .map(|v| v[0].0)
        .collect();
    let rep_all_ids: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Tracks, &all_q, None, 0)
            .unwrap()
            .into_iter()
            .map(|v| v[0].0)
            .collect();
    let rep_loose_ids: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Tracks, &no_record_q, None, 0)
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

/// A recording's totals row, read straight from `listener_recording_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordingTotal {
    recording_id: ritornel_contract::RecordingId,
    play_count: u64,
    last_played_at_ms: Option<i64>,
    rating: Option<u32>,
    loved_sources: u32,
    updated_at_revision: u64,
}

/// An album tile's totals row, read straight from `album_play_totals`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AlbumTotal {
    album: AlbumRef,
    play_count: u64,
    updated_at_revision: u64,
}

/// Every totals row a hub write stamped above `since`, with the library
/// revision they were read at. Each hub write path that changes a total
/// must raise its row's `updated_at_revision` to that write's revision.
struct Bumped {
    library_revision: u64,
    recordings: Vec<RecordingTotal>,
    albums: Vec<AlbumTotal>,
}

fn bumped(store: &ritornel_store::LibraryStore, since: u64) -> Bumped {
    let since = i64::try_from(since).unwrap();
    let unsigned = |value: i64| u64::try_from(value).unwrap();
    store
        .read_snapshot(|connection| {
            let library_revision =
                connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
                    row.get::<_, i64>(0)
                })?;
            let mut statement = connection.prepare(
                "SELECT r.public_uuid, s.plays, s.last_played_at_ms, s.rating, s.loved_sources,
                        s.updated_at_revision
                   FROM listener_recording_state s JOIN recording r ON r.id = s.recording_id
                  WHERE s.updated_at_revision > ?1
                  ORDER BY s.updated_at_revision, s.listener_id, s.recording_id",
            )?;
            let recordings = statement
                .query_map([since], |row| {
                    Ok(RecordingTotal {
                        recording_id: Id::from_bytes(row.get(0)?).into(),
                        play_count: unsigned(row.get(1)?),
                        last_played_at_ms: row.get(2)?,
                        rating: row.get(3)?,
                        loved_sources: row.get(4)?,
                        updated_at_revision: unsigned(row.get(5)?),
                    })
                })?
                .collect::<Result<_, _>>()?;
            let mut statement = connection.prepare(
                "SELECT rg.public_uuid, rel.public_uuid, a.plays, a.updated_at_revision
                   FROM album_play_totals a
                   LEFT JOIN release_group rg ON a.tile_key > 0 AND rg.id = a.tile_key
                   LEFT JOIN release rel ON a.tile_key < 0 AND rel.id = -a.tile_key
                  WHERE a.updated_at_revision > ?1
                  ORDER BY a.updated_at_revision, a.listener_id, a.tile_key",
            )?;
            let albums = statement
                .query_map([since], |row| {
                    let group: Option<[u8; 16]> = row.get(0)?;
                    let release: Option<[u8; 16]> = row.get(1)?;
                    let album = match (group, release) {
                        (Some(group), _) => AlbumRef::ReleaseGroup {
                            id: Id::from_bytes(group).into(),
                        },
                        (None, release) => AlbumRef::Release {
                            id: Id::from_bytes(release.unwrap()).into(),
                        },
                    };
                    Ok(AlbumTotal {
                        album,
                        play_count: unsigned(row.get(2)?),
                        updated_at_revision: unsigned(row.get(3)?),
                    })
                })?
                .collect::<Result<_, _>>()?;
            Ok(Bumped {
                library_revision: unsigned(library_revision),
                recordings,
                albums,
            })
        })
        .unwrap()
}

#[test]
fn streams_tell_plays_alone() {
    use crate::history_tests::import_store_tests::stream;
    use ritornel_contract::LibraryChange::Stats;

    let library = library(12);
    let song = tracks_page(&library, &params(None))
        .items
        .into_iter()
        .find(|s| s.release_id.is_some() && s.title.is_some() && s.artist_credit.is_some())
        .expect("album track with title and artist");
    let mut row = stream(1_700_000_000_000, 200_000, song.title.as_deref().unwrap());
    row.artist = song.artist_credit.unwrap().text;
    row.album = song.album_title;
    let request = |method| WriteRequest {
        method,
        command: None,
        client: None,
    };
    let history = library.store.history();
    let told = crate::testing::told(&library.store);
    let apply = |run: u8| {
        let run = crate::Id::from_bytes([run; 16]);
        let (rows, reader) = (vec![row.clone()], "test 1.0".to_owned());
        history
            .apply_streams(request(crate::APPLY_METHOD), run, rows, reader)
            .unwrap();
        told.since()
    };
    let undo = |run: u8| {
        let run = crate::Id::from_bytes([run; 16]);
        history
            .undo_streams(request(crate::UNDO_METHOD), run)
            .unwrap();
        told.since()
    };
    assert_eq!(apply(0x55), [(crate::APPLY_METHOD, vec![Stats])]);
    // A run whose streams are all in force already changes nothing shown.
    assert_eq!(apply(0x56), [(crate::APPLY_METHOD, vec![])]);
    assert_eq!(undo(0x55), [(crate::UNDO_METHOD, vec![])]);
    assert_eq!(undo(0x56), [(crate::UNDO_METHOD, vec![Stats])]);
}

#[test]
fn updated_at_revision_rises_on_undo() {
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

    let after_apply = bumped(&library.store, 0);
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

    let after_undo = bumped(&library.store, before_undo);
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
fn updated_at_revision_rises_on_merge() {
    let (rig, song_a, song_b, _group_a, _group_b) = resolver_two_track_rig();
    let rec_a = song_a.recording_id;
    let rec_b = song_b.recording_id;
    let rec_a_pid = Id::from(rec_a);
    let rec_b_pid = Id::from(rec_b);

    let before_merge = bumped(&rig.library, 0).library_revision;
    rig.library
        .write(
            WriteRequest {
                method: "test.merge",
                command: None,
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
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

    let delta = bumped(&rig.library, before_merge);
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
fn updated_at_revision_rises_on_expand_and_collapse() {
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
    let before_expand = bumped(&rig.library, 0).library_revision;

    // Expand the group via real curation decision + resolve.
    let decision_id = 901_i64;
    let grp_pid = Id::from(page.release_group_id);
    rig.library
        .write(
            WriteRequest {
                method: "test.expand",
                command: None,
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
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

    let expanded = bumped(&rig.library, before_expand);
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
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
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

    let collapsed = bumped(&rig.library, before_collapse);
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
fn updated_at_revision_rises_on_exclude_adjustment() {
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
    let full = bumped(&library.store, 0);
    let full_rec = full
        .recordings
        .iter()
        .find(|r| r.recording_id == song.recording_id)
        .unwrap();
    assert_eq!(full_rec.play_count, listed_song.play_count);
    assert_eq!(full_rec.last_played_at_ms, listed_song.last_played_at_ms);
    assert_eq!(full_rec.play_count, 1);

    let before_exclude = full.library_revision;
    library
        .store
        .write(
            WriteRequest {
                method: "history.exclude",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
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

    let after_exclude = bumped(&library.store, before_exclude);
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
    assert_eq!(listed_after.last_played_at_ms, zero_rec.last_played_at_ms);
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
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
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
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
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

fn resolver_two_track_rig() -> (
    crate::scan_tests::Rig,
    TrackRow,
    TrackRow,
    AlbumRef,
    AlbumRef,
) {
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
fn updated_at_revision_rises_on_resolver_move() {
    let (rig, _song_a, song_b, group_a, group_b) = resolver_two_track_rig();
    let before_move = bumped(&rig.library, 0).library_revision;
    let rel_b_pid = Id::from(song_b.release_id.unwrap());
    let grp_a_pid = group_a.id();
    rig.library
        .write(
            WriteRequest {
                method: "test.decide_group_move",
                command: None,
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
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
    let moved = bumped(&rig.library, before_move);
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
    let mut songs = tracks_page(&library, &params(None)).items;
    songs.retain(|song| song.album_title.is_some() && song.added_at_ms.is_some());
    songs.sort_by_key(|song| song.added_at_ms);
    let at_boundary = &songs[0];
    let as_of_ms = at_boundary.added_at_ms.unwrap();
    let after_as_of = songs
        .iter()
        .find(|song| {
            song.album_title != at_boundary.album_title && song.added_at_ms.unwrap() > as_of_ms
        })
        .unwrap();
    let future_ms = after_as_of.added_at_ms.unwrap();

    let added_params = ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::AddedWithin { days: 7 },
        }),
        as_of_at_ms: Some(as_of_ms),
        ..params(None)
    };
    let track_ids: Vec<_> = library
        .store
        .list_tracks(&added_params)
        .unwrap()
        .items
        .into_iter()
        .map(|s| s.track_id)
        .collect();
    assert!(track_ids.contains(&at_boundary.track_id));
    assert!(!track_ids.contains(&after_as_of.track_id));

    let album_titles: Vec<_> = library
        .store
        .list_albums(&added_params, false)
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
        as_of_at_ms: Some(as_of_ms),
        ..params(None)
    };
    let played_ids: Vec<_> = library
        .store
        .list_tracks(&played_params)
        .unwrap()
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
fn hidden_duplicate_stays_out_of_filtered_track_lists() {
    let library = library(40);
    let (edition, hidden, recording) = library
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT r.public_uuid, t.public_uuid, rec.public_uuid FROM track t
                 JOIN recording rec ON rec.id = t.recording_id
                 JOIN release r ON r.id = t.release_id
                 WHERE t.listed = 0 AND t.filed_title IS NOT NULL LIMIT 1",
                [],
                |row| {
                    Ok((
                        Id::from_bytes(row.get(0)?),
                        Id::from_bytes(row.get(1)?),
                        Id::from_bytes(row.get(2)?),
                    ))
                },
            )?)
        })
        .unwrap();
    let p = narrowed(Predicate::Albums {
        albums: vec![AlbumRef::Release { id: edition.into() }],
    });
    let page = tracks_page(&library, &p);
    assert!(
        page.items
            .iter()
            .all(|song| song.recording_id != recording.into())
    );
    let located = library
        .store
        .locate_track(&TracksLocateParams {
            text: None,
            filter: p.filter,
            sort: p.sort,
            as_of_at_ms: None,
            target: TrackLocateTarget::Track {
                track_id: hidden.into(),
            },
        })
        .unwrap();
    assert_eq!((located.index, located.total), (None, page.total));
}

#[test]
fn named_duplicate_resolves_to_the_listed_edition() {
    let library = library(40);
    let (hidden, shown, title) = library
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT a.public_uuid, b.public_uuid, a.display_title FROM track a
                 JOIN track b ON b.recording_id = a.recording_id AND b.id > a.id
                 JOIN release ra ON ra.id = a.release_id
                 JOIN release rb ON rb.id = b.release_id
                                AND rb.release_group_id = ra.release_group_id
                 WHERE a.listed = 1 AND b.listed = 0 LIMIT 1",
                [],
                |row| {
                    Ok((
                        Id::from_bytes(row.get(0)?),
                        Id::from_bytes(row.get(1)?),
                        row.get::<_, String>(2)?,
                    ))
                },
            )?)
        })
        .unwrap();
    // The later edition is now the one shown. Key order alone would pick the hidden copy.
    library
        .store
        .write(
            WriteRequest {
                method: "test.display",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "UPDATE track SET listed = (public_uuid = ?2) WHERE public_uuid IN (?1, ?2)",
                    (hidden.as_bytes(), shown.as_bytes()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let p = narrowed(Predicate::Tracks {
        track_ids: vec![hidden.into()],
    });
    let page = tracks_page(&library, &p);
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].track_id, shown.into());
    let (ids, start) = library
        .store
        .resolve_playback_query(
            ritornel_contract::QueryCollection::Tracks,
            p.sort,
            p.filter.as_ref(),
            None,
            Some(shown.into()),
        )
        .unwrap();
    assert_eq!((ids, start), (vec![shown], Some(0)));
    let results = library.store.search(&title, 100).unwrap();
    let found = results
        .tracks
        .iter()
        .find(|hit| hit.track.recording_id == page.items[0].recording_id)
        .unwrap();
    assert_eq!(found.track.track_id, shown.into());
}

#[test]
fn expanded_group_lookup_uses_its_displayed_or_oldest_listed_release() {
    let library = library(40);
    let (key, group, first, last) = library
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT g.id, g.public_uuid, min(r.id), max(r.id)
                 FROM release_group g JOIN release r ON r.release_group_id = g.id
                 GROUP BY g.id HAVING count(*) > 1 LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        Id::from_bytes(row.get(1)?),
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )?)
        })
        .unwrap();
    let album = AlbumRef::ReleaseGroup { id: group.into() };
    crate::invent::testing::tamper(
        &library.store,
        &format!(
            "UPDATE release_group SET presentation = 'expanded', display_release_id = {first}
         WHERE id = {key};
         UPDATE release SET listed = 1, tile_key = -id, sort_year = CASE WHEN id = {last}
           THEN 1990 END, display_title = printf('Edition %d', id) WHERE release_group_id = {key};"
        ),
    );
    let assert_edition = |expected| {
        let tile = library
            .store
            .read(|db| {
                Ok(ritornel_catalog::list::album_tiles(db, &[key])?
                    .pop()
                    .unwrap()
                    .unwrap())
            })
            .unwrap();
        let page = library.store.album_page(album).unwrap().unwrap();
        assert_eq!(tile.album, album);
        assert_eq!(tile.title, Some(format!("Edition {expected}")));
        assert_eq!(page.tile, tile);
        assert!(!page.tracks.is_empty());
        assert!(
            page.tracks
                .iter()
                .all(|row| row.release_id == Some(page.release_id))
        );
    };
    assert_edition(first);
    crate::invent::testing::tamper(
        &library.store,
        &format!("UPDATE release_group SET display_release_id = NULL WHERE id = {key}"),
    );
    assert_edition(last);
}

#[test]
fn renamed_artist_matches_album_and_track_text_search() {
    let library = library(6);
    let (artist_id, artist_pid, old_name): (i64, Id, String) = library
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT id, public_uuid, display_name
                 FROM artist WHERE listed = 1 ORDER BY id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, Id::from_bytes(row.get(1)?), row.get(2)?)),
            )?)
        })
        .unwrap();

    let album_hits = |query: &str| {
        let mut p = params(None);
        p.text = Some(query.to_owned());
        albums_page(&library, &p).total
    };
    let track_hits = |query: &str| {
        let mut p = params(None);
        p.text = Some(query.to_owned());
        tracks_page(&library, &p).total
    };

    let expected_albums = album_hits(&old_name);
    let expected_tracks = track_hits(&old_name);
    assert!(expected_albums > 0 && expected_tracks > 0);

    // Rename the artist via metadata_edit; historical credits stay as tagged.
    let new_name = "Üxbridge ZyxRenamed";
    for query in [new_name, "uxbridge zyxrenamed", "ZYXRENAMED", "ux", "zy"] {
        assert_eq!(album_hits(query), 0, "pre-rename albums query {query:?}");
        assert_eq!(track_hits(query), 0, "pre-rename tracks query {query:?}");
    }
    assert!(
        library
            .store
            .set_metadata_edit(
                WriteRequest {
                    method: "library.editMetadata",
                    command: None,
                    client: None,
                },
                ritornel_domain::library::Kind::Artist,
                artist_pid,
                "name",
                new_name,
            )
            .unwrap()
            .projected
    );

    let (stored_display, credited_text, credited_name): (String, String, String) = library
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT a.display_name, ac.display_text, acn.credited_name
                 FROM artist a
                 JOIN artist_credit_name acn ON acn.artist_id = a.id
                 JOIN artist_credit ac ON ac.id = acn.artist_credit_id
                 WHERE a.id = ?1 LIMIT 1",
                [artist_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(stored_display, new_name);
    assert_eq!(credited_text, old_name);
    assert_eq!(credited_name, old_name);

    // Both the renamed display_name (long & short, with case/accent folding)
    // and the historical tagged credit find the artist's albums and tracks.
    for query in [new_name, "uxbridge zyxrenamed", "ZYXRENAMED", "ux", "zy"] {
        assert_eq!(album_hits(query), expected_albums, "albums query {query:?}");
        assert_eq!(track_hits(query), expected_tracks, "tracks query {query:?}");
    }
    assert_eq!(album_hits(&old_name), expected_albums);
    assert_eq!(track_hits(&old_name), expected_tracks);

    // Boundary-crossing text between historical credit and new display_name
    // must not match.
    let last_word = old_name.split_whitespace().last().unwrap();
    let cross_boundary = format!("{last_word} uxbridge");
    assert_eq!(track_hits(&cross_boundary), 0);
    assert_eq!(album_hits(&cross_boundary), 0);

    // Withdrawing the distinctive rename immediately stops matching it.
    assert!(
        library
            .store
            .withdraw_metadata_edit(
                WriteRequest {
                    method: "library.editMetadata",
                    command: None,
                    client: None,
                },
                ritornel_domain::library::Kind::Artist,
                artist_pid,
                "name",
            )
            .unwrap()
            .unwrap()
            .projected
    );
    assert_eq!(album_hits("zyxrenamed"), 0);
    assert_eq!(track_hits("zyxrenamed"), 0);
    assert_eq!(album_hits(&old_name), expected_albums);
    assert_eq!(track_hits(&old_name), expected_tracks);

    // Case-only rename folds to the same text as the credit and does not
    // duplicate it in search_text.artist.
    let upper_name = old_name.to_uppercase();
    assert!(
        library
            .store
            .set_metadata_edit(
                WriteRequest {
                    method: "library.editMetadata",
                    command: None,
                    client: None,
                },
                ritornel_domain::library::Kind::Artist,
                artist_pid,
                "name",
                &upper_name,
            )
            .unwrap()
            .projected
    );
    let indexed_artist: String = library
        .store
        .read(|db| {
            Ok(db.query_row(
                "SELECT st.artist
                 FROM search_text st
                 JOIN track t ON t.id = st.rowid
                 JOIN artist_credit_name acn ON acn.artist_credit_id = t.display_artist_credit_id
                 WHERE acn.artist_id = ?1 LIMIT 1",
                [artist_id],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert!(!indexed_artist.contains('\n'), "{indexed_artist:?}");
    assert_eq!(album_hits(&upper_name), expected_albums);
    assert_eq!(track_hits(&upper_name), expected_tracks);
}

#[test]
fn renamed_multi_artist_and_merged_artist_match_album_and_track_text_search() {
    let mut rig = crate::scan_tests::Rig::new();
    let joint = crate::credit_tests::mp3(
        4,
        &[
            ("TIT2", "Lantern Drift"),
            ("TALB", "Harbour Sessions"),
            ("TPE1", "Orla Finch; Harbour Strings"),
            ("TPE2", "Orla Finch; Harbour Strings"),
            ("TXXX", "ARTISTS\0Orla Finch\0Harbour Strings"),
            ("TXXX", "ALBUMARTISTS\0Orla Finch\0Harbour Strings"),
        ],
    );
    let solo = crate::credit_tests::mp3(
        4,
        &[
            ("TIT2", "Pine Echo"),
            ("TALB", "North Woods"),
            ("TPE1", "Cedar Lane"),
            ("TPE2", "Cedar Lane"),
        ],
    );
    let joint_path = rig.root().join("Joint/01.mp3");
    let solo_path = rig.root().join("Solo/01.mp3");
    std::fs::create_dir_all(joint_path.parent().unwrap()).unwrap();
    std::fs::create_dir_all(solo_path.parent().unwrap()).unwrap();
    std::fs::write(&joint_path, joint).unwrap();
    std::fs::write(&solo_path, solo).unwrap();
    rig.stamp(&joint_path);
    rig.stamp(&solo_path);
    rig.scan();

    let album_hits = |query: &str| {
        let mut p = params(None);
        p.text = Some(query.to_owned());
        rig.library.list_albums(&p, false).unwrap().total
    };
    let track_hits = |query: &str| {
        let mut p = params(None);
        p.text = Some(query.to_owned());
        rig.library.list_tracks(&p).unwrap().total
    };
    let artist_row = |name: &str| -> (i64, Id) {
        rig.library
            .read(|db| {
                Ok(db.query_row(
                    "SELECT id, public_uuid FROM artist WHERE display_name = ?1",
                    [name],
                    |row| Ok((row.get(0)?, Id::from_bytes(row.get(1)?))),
                )?)
            })
            .unwrap()
    };

    let (_, orla_pid) = artist_row("Orla Finch");
    let (harbour_id, harbour_pid) = artist_row("Harbour Strings");
    let (cedar_id, _) = artist_row("Cedar Lane");

    // Before any rename, unrenamed multi-artist credits stay single-line in search_text.
    assert_eq!(
        rig.one("SELECT artist FROM search_text WHERE title = 'lantern drift'"),
        "orla finch; harbour strings"
    );

    // Rename one artist in a multi-artist credit: album stays deduplicated at 1.
    assert!(
        rig.library
            .set_metadata_edit(
                WriteRequest {
                    method: "library.editMetadata",
                    command: None,
                    client: None,
                },
                ritornel_domain::library::Kind::Artist,
                orla_pid,
                "name",
                "Éclair ZyxRenamed",
            )
            .unwrap()
            .projected
    );
    for query in [
        "Éclair ZyxRenamed",
        "eclair",
        "zy",
        "Orla Finch",
        "Harbour Strings",
    ] {
        assert_eq!(album_hits(query), 1, "joint album query {query:?}");
        assert_eq!(track_hits(query), 1, "joint track query {query:?}");
    }
    assert_eq!(
        rig.one("SELECT artist FROM search_text WHERE title = 'lantern drift'"),
        "orla finch; harbour strings\neclair zyxrenamed"
    );
    assert_eq!(
        rig.one("SELECT display_text FROM artist_credit WHERE display_text LIKE 'Orla%'"),
        "Orla Finch; Harbour Strings"
    );

    // Merge Cedar Lane into Harbour Strings and rename Harbour Strings: both
    // albums and tracks match the surviving canonical display_name.
    rig.library
        .write(
            WriteRequest {
                method: "test.merge_artist",
                command: None,
                client: None,
            }
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO curation_decision
                       (id, public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms,
                        rev)
                     VALUES (920, randomblob(16), 'entity_merge', 'actor', 'person', ?1, 2, ?2)",
                    (
                        format!(
                            "{{\"entityKind\":\"artist\",\"fromEntityId\":{cedar_id},\
                             \"toEntityId\":{harbour_id}}}"
                        ),
                        write.rev(),
                    ),
                )?;
                write.advance_catalog_revision();
                Ok(String::new())
            },
        )
        .unwrap();
    assert!(
        rig.library
            .set_metadata_edit(
                WriteRequest {
                    method: "library.editMetadata",
                    command: None,
                    client: None,
                },
                ritornel_domain::library::Kind::Artist,
                harbour_pid,
                "name",
                "Vespera Qwerty",
            )
            .unwrap()
            .projected
    );
    for query in ["Vespera Qwerty", "vespera", "ve"] {
        assert_eq!(album_hits(query), 2, "merged album query {query:?}");
        assert_eq!(track_hits(query), 2, "merged track query {query:?}");
    }
    assert_eq!(album_hits("Cedar Lane"), 1);
    assert_eq!(track_hits("Cedar Lane"), 1);
}

#[test]
fn catalog_version_catch_up_reindexes_renamed_artist_search_text() {
    let mut rig = crate::scan_tests::Rig::new();
    let solo = crate::credit_tests::mp3(
        4,
        &[
            ("TIT2", "Pine Echo"),
            ("TALB", "North Woods"),
            ("TPE1", "Cedar Lane"),
            ("TPE2", "Cedar Lane"),
        ],
    );
    let solo_path = rig.root().join("Solo/01.mp3");
    std::fs::create_dir_all(solo_path.parent().unwrap()).unwrap();
    std::fs::write(&solo_path, solo).unwrap();
    rig.stamp(&solo_path);
    rig.scan();

    let cedar_pid: Id = rig
        .library
        .read(|db| {
            Ok(db.query_row(
                "SELECT public_uuid FROM artist WHERE display_name = 'Cedar Lane'",
                [],
                |row| Ok(Id::from_bytes(row.get(0)?)),
            )?)
        })
        .unwrap();
    assert!(
        rig.library
            .set_metadata_edit(
                WriteRequest {
                    method: "library.editMetadata",
                    command: None,
                    client: None,
                },
                ritornel_domain::library::Kind::Artist,
                cedar_pid,
                "name",
                "Vespera Qwerty",
            )
            .unwrap()
            .projected
    );

    let track_hits = |query: &str| {
        let mut p = params(None);
        p.text = Some(query.to_owned());
        rig.library.list_tracks(&p).unwrap().total
    };

    // Simulate a pre-upgrade library (CATALOG_VERSION - 1) whose search_text
    // lacked the renamed artist name: startup catch-up re-indexes it.
    let stale_version = ritornel_domain::CATALOG_VERSION - 1;
    let current_versions =
        rig.one("SELECT value_json FROM library_setting WHERE key = 'identity.versions'");
    let old_versions = current_versions.replace(
        &format!("\"catalog\":{}", ritornel_domain::CATALOG_VERSION),
        &format!("\"catalog\":{stale_version}"),
    );
    assert_ne!(old_versions, current_versions);
    crate::invent::testing::tamper(
        &rig.library,
        &format!(
            "UPDATE library_setting SET value_json = '{old_versions}'
               WHERE key = 'identity.versions';
             DELETE FROM search_text;
             INSERT INTO search_text (rowid, title, artist, album)
               SELECT t.id, lower(t.display_title), lower(ac.display_text), lower(r.display_title)
               FROM track t
               JOIN artist_credit ac ON ac.id = t.display_artist_credit_id
               JOIN release r ON r.id = t.release_id;"
        ),
    );
    assert_eq!(track_hits("Vespera Qwerty"), 0);
    rig.library.catch_up_catalog().unwrap();
    assert_eq!(track_hits("Vespera Qwerty"), 1);
}
