//! Views over an invented library: membership, order, sections, rows,
//! search, locating and rows that have gone.

use ritornel_contract::{
    AlbumRef, FILTER_VERSION, Filter, ListKind, Predicate, Query, Row, Sort, SortKey,
};
use ritornel_domain::normalize::fold;
use ritornel_playback::Catalog;

use crate::invent::testing::{Library, library};
use crate::list::fold;
use crate::{View, WriteRequest};

fn query(sort: SortKey) -> Query {
    Query {
        sort: Some(vec![Sort { key: sort }]),
        ..Query::default()
    }
}

fn open(library: &Library, kind: ListKind, query: &Query) -> View {
    library.store.list_open(kind, query).unwrap()
}

fn rows(library: &Library, resolved: &View) -> Vec<Row> {
    library
        .store
        .list_rows(resolved.kind, &resolved.ids)
        .unwrap()
}

fn titles(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|row| match row {
            Row::Artist(artist) => artist.name.clone().unwrap_or_default(),
            Row::Album(album) => album.title.clone().unwrap_or_default(),
            Row::Song(song) => song.title.clone().unwrap_or_default(),
            Row::Gone(_) => "<gone>".to_owned(),
        })
        .collect()
}

/// Whether the sections begin where the order changes letter, in order.
fn sections_are_letters(resolved: &View, keys: &[String]) {
    let letters: Vec<String> = resolved.sections.iter().map(|s| s.label.clone()).collect();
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
    let resolved = open(&library, ListKind::Artists, &Query::default());
    assert_eq!(resolved.sort, SortKey::Name);
    let rows = rows(&library, &resolved);
    // Every invented artist with a record, and Various Artists if there is
    // a compilation.
    assert!(rows.len() >= library.invented.artists, "{}", rows.len());
    assert!(rows.len() <= library.invented.artists + 1);
    let keys: Vec<String> = rows
        .iter()
        .map(|row| match row {
            Row::Artist(artist) => fold::sort_text(
                artist.name.as_deref().unwrap_or_default(),
                artist.sort_name.as_deref(),
            ),
            other => panic!("{other:?}"),
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort_by(|a, b| crate::list::by_name_for_tests(a, b));
    assert_eq!(keys, sorted);
    sections_are_letters(&resolved, &keys);
    for row in &rows {
        let Row::Artist(artist) = row else { panic!() };
        assert!(artist.album_count >= 1, "{artist:?}");
        assert!(artist.track_count >= artist.album_count, "{artist:?}");
    }
    // Most artists are drawn with a cover; one whose records have none is
    // drawn without.
    let with_art = rows
        .iter()
        .filter(|row| matches!(row, Row::Artist(artist) if artist.image_id.is_some()))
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
        let resolved = open(&library, ListKind::Albums, &query(sort));
        assert_eq!(resolved.ids.len(), library.invented.groups, "{sort:?}");
        assert!(!resolved.sections.is_empty(), "{sort:?}");
        // The sections start at 0 and go up.
        assert_eq!(resolved.sections.first().map(|s| s.index), Some(0));
        assert!(
            resolved
                .sections
                .windows(2)
                .all(|pair| pair[0].index < pair[1].index)
        );
    }
    let by_year = open(&library, ListKind::Albums, &query(SortKey::Year));
    let rows = rows(&library, &by_year);
    let years: Vec<i64> = rows
        .iter()
        .map(|row| match row {
            Row::Album(album) => album.year.unwrap(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert!(
        years.windows(2).all(|pair| pair[0] >= pair[1]),
        "newest first"
    );
    let labels: Vec<&str> = by_year.sections.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(labels.first().copied(), Some(years[0].to_string().as_str()));
    // A year typed finds where it starts; nothing typed finds nothing.
    let locate = |typed: &str| library.store.list_locate_prefix(&by_year, typed).unwrap();
    assert_eq!(locate(&years[0].to_string()), Some(0));
    assert_eq!(locate("   "), None);

    // Some records have several versions, shown as one tile that counts
    // them, and some have no cover.
    let by_artist = open(&library, ListKind::Albums, &Query::default());
    let tiles = library
        .store
        .list_rows(ListKind::Albums, &by_artist.ids)
        .unwrap();
    assert!(
        tiles
            .iter()
            .any(|row| matches!(row, Row::Album(a) if a.version_count > 1))
    );
    assert!(
        tiles
            .iter()
            .any(|row| matches!(row, Row::Album(a) if a.image_id.is_none()))
    );
    for row in &tiles {
        let Row::Album(album) = row else { panic!() };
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
    let added = open(&library, ListKind::Albums, &query(SortKey::Added));
    assert!(
        added
            .sections
            .iter()
            .any(|s| s.label.chars().all(|c| c.is_ascii_digit()))
    );
}

#[test]
fn a_query_a_list_does_not_take_is_refused() {
    let library = library(5);
    let refused = library
        .store
        .list_open(ListKind::Artists, &query(SortKey::Year));
    assert!(
        matches!(refused, Err(crate::list::ListError::Invalid(_))),
        "{refused:?}"
    );
    let two = Query {
        sort: Some(vec![
            Sort {
                key: SortKey::Title,
            },
            Sort { key: SortKey::Year },
        ]),
        ..Query::default()
    };
    let refused = library.store.list_open(ListKind::Albums, &two);
    assert!(
        matches!(refused, Err(crate::list::ListError::Invalid(_))),
        "{refused:?}"
    );
    let later = Query {
        filter: Some(Filter {
            version: FILTER_VERSION + 1,
            predicate: Predicate::ByArtist {
                artist_id: (crate::Id::from_bytes([1; 16])).into(),
            },
        }),
        ..Query::default()
    };
    let refused = library.store.list_open(ListKind::Albums, &later);
    assert!(
        matches!(refused, Err(crate::list::ListError::Unsupported(_))),
        "{refused:?}"
    );
}

#[test]
fn songs_hide_the_other_versions_of_what_a_collapsed_record_shows() {
    let library = library(150);
    let resolved = open(&library, ListKind::Songs, &Query::default());
    assert!(resolved.ids.len() < library.invented.tracks);
    let rows = rows(&library, &resolved);
    let mut appearances = std::collections::HashSet::new();
    let mut recordings_by_album: std::collections::HashMap<String, usize> = Default::default();
    for row in &rows {
        let Row::Song(song) = row else {
            panic!("{row:?}")
        };
        assert!(appearances.insert(song.track_id));
        assert!(!song.copies.is_empty());
        *recordings_by_album
            .entry(song.album_title.clone().unwrap_or_default())
            .or_default() += 1;
    }
    let by_album = open(&library, ListKind::Songs, &query(SortKey::Album));
    assert_eq!(by_album.ids.len(), resolved.ids.len());
}

#[test]
fn text_matches_ignoring_case_and_accents_and_short_text_matches_a_word_start() {
    let library = library(150);
    let all = open(&library, ListKind::Songs, &Query::default());
    let all_rows = rows(&library, &all);
    // A word some title has, typed in capitals.
    let Row::Song(first) = &all_rows[0] else {
        panic!()
    };
    let title = first.title.clone().unwrap();
    let word = title
        .split(' ')
        .find(|word| word.chars().count() >= 3)
        .unwrap();
    let text = Query {
        text: Some(word.to_uppercase()),
        ..Query::default()
    };
    let found = open(&library, ListKind::Songs, &text);
    assert!(found.ids.contains(&all.ids[0]));
    let found_rows = rows(&library, &found);
    let needle = fold::needle(word);
    for row in &found_rows {
        let Row::Song(song) = row else { panic!() };
        let haystack = format!(
            "{} {} {}",
            song.title.as_deref().unwrap_or_default(),
            song.artist_credit.as_ref().map_or("", |c| c.text.as_str()),
            song.album_title.as_deref().unwrap_or_default()
        );
        assert!(fold::matches(&haystack, &needle), "{haystack} for {needle}");
    }

    // Two characters: a word that starts with them.
    let short = Query {
        text: Some(word.chars().take(2).collect::<String>().to_lowercase()),
        ..Query::default()
    };
    let found = open(&library, ListKind::Songs, &short);
    assert!(found.ids.contains(&all.ids[0]));

    // Albums by text, through the title or the artist.
    let albums = open(&library, ListKind::Albums, &Query::default());
    let album_rows = rows(&library, &albums);
    let Row::Album(album) = &album_rows[0] else {
        panic!()
    };
    let artist = album.artist_credit.clone().unwrap().text;
    let by_artist_text = Query {
        text: Some(artist.clone()),
        ..Query::default()
    };
    let found = open(&library, ListKind::Albums, &by_artist_text);
    assert!(found.ids.contains(&albums.ids[0]), "{artist}");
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
        let found = open(
            &library,
            ListKind::Songs,
            &Query {
                text: Some(typed.to_owned()),
                ..Query::default()
            },
        );
        let rows = rows(&library, &found);
        assert!(
            titles(&rows).iter().any(|title| title == "Sigur Rós Café"),
            "{typed}: {:?}",
            titles(&rows)
        );
    }
}

#[test]
fn a_filter_by_artist_gives_their_records_and_songs() {
    let library = library(150);
    let artists = open(&library, ListKind::Artists, &Query::default());
    let artist_rows = rows(&library, &artists);
    let busiest = artist_rows
        .iter()
        .filter_map(|row| match row {
            Row::Artist(artist) => Some(artist),
            _ => None,
        })
        .max_by_key(|artist| artist.album_count)
        .unwrap();
    let filter = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::ByArtist {
                artist_id: busiest.artist_id,
            },
        }),
        ..query(SortKey::Year)
    };
    let albums = open(&library, ListKind::Albums, &filter);
    assert_eq!(albums.ids.len() as u64, busiest.album_count);
    for row in rows(&library, &albums) {
        let Row::Album(album) = row else { panic!() };
        assert!(
            album
                .artist_credit
                .unwrap()
                .artist_ids
                .contains(&busiest.artist_id)
        );
    }
    // Their songs are the whole list's songs of theirs, in the same order,
    // with the same versions hidden, though only their records are read.
    for sort in [SortKey::Title, SortKey::Album] {
        let theirs = open(
            &library,
            ListKind::Songs,
            &Query {
                sort: Some(vec![Sort { key: sort }]),
                ..filter.clone()
            },
        );
        assert!(!theirs.ids.is_empty());
        let all = open(&library, ListKind::Songs, &query(sort));
        let credited: Vec<i64> = all
            .ids
            .iter()
            .zip(rows(&library, &all))
            .filter(|(_, row)| match row {
                Row::Song(song) => song
                    .artist_credit
                    .as_ref()
                    .is_some_and(|credit| credit.artist_ids.contains(&busiest.artist_id)),
                _ => false,
            })
            .map(|(id, _)| *id)
            .collect();
        assert_eq!(theirs.ids, credited);
    }
}

#[test]
fn a_row_found_by_id_or_by_the_start_of_its_name() {
    let library = library(150);
    let artists = open(&library, ListKind::Artists, &Query::default());
    let artist_rows = rows(&library, &artists);
    let Row::Artist(tenth) = &artist_rows[10] else {
        panic!()
    };
    let key = library
        .store
        .list_key(ListKind::Artists, &tenth.artist_id.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(artists.ids.iter().position(|id| *id == key), Some(10));
    assert_eq!(
        library
            .store
            .list_key(ListKind::Artists, "nonsense")
            .unwrap(),
        None
    );

    let name = tenth.name.clone().unwrap();
    let typed: String = fold::sort_text(&name, tenth.sort_name.as_deref())
        .chars()
        .take(4)
        .collect();
    let found = library
        .store
        .list_locate_prefix(&artists, &typed)
        .unwrap()
        .unwrap();
    assert!(found <= 10);
    let Row::Artist(at) = &artist_rows[found as usize] else {
        panic!()
    };
    assert!(
        fold::sort_text(at.name.as_deref().unwrap(), at.sort_name.as_deref()).starts_with(&typed),
        "{typed}"
    );
    // Past the last letter is the first name filed under #, if there is
    // one, and otherwise no row.
    let hash = artists
        .sections
        .iter()
        .find(|section| section.label == "#")
        .map(|section| section.index);
    assert_eq!(
        library
            .store
            .list_locate_prefix(&artists, "zzzzzz")
            .unwrap(),
        hash
    );

    // Albums by their ref.
    let albums = open(&library, ListKind::Albums, &query(SortKey::Title));
    let album_rows = rows(&library, &albums);
    let Row::Album(fifth) = &album_rows[5] else {
        panic!()
    };
    let id = match fifth.album {
        AlbumRef::ReleaseGroup { id } => id.to_string(),
        AlbumRef::Release { id } => id.to_string(),
    };
    let key = library
        .store
        .list_key(ListKind::Albums, &id)
        .unwrap()
        .unwrap();
    assert_eq!(albums.ids.iter().position(|id| *id == key), Some(5));
    // A group's ID named as a release's names no row, and its bare UUID, as
    // an earlier client sends it, still names the group.
    let AlbumRef::ReleaseGroup { id: group } = fifth.album else {
        panic!("a record shown as one tile is a release group");
    };
    let as_release = ritornel_contract::ReleaseId::from(crate::Id::from(group)).to_string();
    let locate = |id: &str| library.store.list_key(ListKind::Albums, id).unwrap();
    assert_eq!(locate(&as_release), None);
    assert_eq!(locate(&crate::Id::from(group).to_string()), Some(key));
}

#[test]
fn a_row_that_has_gone_since_the_view_was_opened_is_gone_at_its_index() {
    let library = library(40);
    let albums = open(&library, ListKind::Albums, &Query::default());
    let artists = open(&library, ListKind::Artists, &Query::default());
    let songs = open(&library, ListKind::Songs, &Query::default());
    // Merge away the first record's releases, the first artist and the
    // first song, as a merge would.
    let (group, artist, song) = (albums.ids[0], artists.ids[0], songs.ids[0]);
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
                let other: i64 = connection.query_row(
                    "SELECT min(id) FROM release WHERE release_group_id <> ?1",
                    [group],
                    |row| row.get(0),
                )?;
                connection.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     SELECT id, 'release', ?1, ?3 FROM release WHERE release_group_id = ?2",
                    (other, group, write.rev()),
                )?;
                let other: i64 = connection.query_row(
                    "SELECT min(id) FROM artist WHERE id <> ?1",
                    [artist],
                    |row| row.get(0),
                )?;
                connection.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?2, 'artist', ?1, ?3)",
                    (other, artist, write.rev()),
                )?;
                let other: i64 = connection.query_row(
                    "SELECT min(id) FROM track WHERE id <> ?1",
                    [song],
                    |row| row.get(0),
                )?;
                connection.execute(
                    "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                     VALUES (?2, 'track', ?1, ?3)",
                    (other, song, write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    for (resolved, kind) in [
        (&albums, ListKind::Albums),
        (&artists, ListKind::Artists),
        (&songs, ListKind::Songs),
    ] {
        let rows = library.store.list_rows(kind, &resolved.ids[..3]).unwrap();
        assert!(matches!(rows[0], Row::Gone(_)), "{kind:?}: {:?}", rows[0]);
        assert!(!matches!(rows[1], Row::Gone(_)), "{kind:?}");
    }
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
                write.connection().execute(
                    "UPDATE release SET listed = 0, tile_key = NULL
                     WHERE id IN (SELECT entity_id FROM entity_successor)",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    // A view opened now does not have them.
    let again = open(&library, ListKind::Albums, &Query::default());
    assert_eq!(again.ids.len(), albums.ids.len() - 1);
    assert!(again.revision > albums.revision);
}

#[test]
fn a_view_of_many_rows_is_one_integer_a_row() {
    let library = library(60);
    let songs = open(&library, ListKind::Songs, &Query::default());
    let per_row = songs.bytes() as f64 / songs.ids.len() as f64;
    assert!(per_row < 12.0, "{per_row}");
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
    let list = |kind: ListKind, text: Option<&str>| {
        let query = Query {
            text: text.map(str::to_owned),
            ..Query::default()
        };
        let view = rig.library.list_open(kind, &query).unwrap();
        let rows = rig.library.list_rows(kind, &view.ids).unwrap();
        (view, rows)
    };

    // The artist with a record, and not the one with only a loose song.
    let (_, artists) = list(ListKind::Artists, None);
    let [Row::Artist(artist)] = &artists[..] else {
        panic!("{artists:?}");
    };
    assert_eq!(artist.name.as_deref(), Some("Moss Arcade"));
    assert_eq!((artist.album_count, artist.track_count), (1, 2));

    // The record, with its first year, its cover and both its files.
    let (albums_view, albums) = list(ListKind::Albums, None);
    let [Row::Album(album)] = &albums[..] else {
        panic!("{albums:?}");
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
    assert_eq!(albums_view.sections.len(), 1);

    // Every song, filed by title, and found by what was typed.
    let (songs_view, songs) = list(ListKind::Songs, None);
    assert_eq!(
        titles(&songs),
        ["Another Name Entirely", "Paper Kites", "Paper Kites"]
    );
    let letters: Vec<_> = songs_view
        .sections
        .iter()
        .map(|s| s.label.as_str())
        .collect();
    assert_eq!(letters, ["A", "P"]);
    assert_eq!(titles(&list(ListKind::Songs, Some("KITES")).1).len(), 2);
    assert_eq!(
        titles(&list(ListKind::Songs, Some("an")).1),
        ["Another Name Entirely"]
    );
}

#[test]
fn an_artists_records_show_no_plays_and_their_other_songs_do() {
    // The tape's rule (`View::shows_plays`): a change of plays alone tells
    // only the views whose rows show plays. An artist's discography is of
    // records, which show none; their songs on no record are songs, which
    // do. Neither filters or sorts on plays, so neither reorders for one.
    let library = library(40);
    let artists = open(&library, ListKind::Artists, &Query::default());
    let Some(Row::Artist(artist)) = rows(&library, &artists).into_iter().next() else {
        panic!("an artist")
    };
    let records = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist {
                artist_id: artist.artist_id,
            },
        }),
        ..query(SortKey::Discography)
    };
    let records = open(&library, ListKind::Albums, &records);
    assert!(!records.ids.is_empty());
    assert!(!records.shows_plays());
    let loose = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::All {
                of: vec![
                    Predicate::ByArtist {
                        artist_id: artist.artist_id,
                    },
                    Predicate::NoRecord,
                ],
            },
        }),
        ..Query::default()
    };
    assert!(open(&library, ListKind::Songs, &loose).shows_plays());
}

/// A record whose files name no artist is on the Artists wall under
/// Unknown Artist, whose page lists it.
#[test]
fn a_record_whose_files_name_no_artist_is_unknown_artists() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("Moss Arcade/Tin Weather/02.flac", "a.flac");
    rig.put("Field Notes/01.flac", "b.no-artist.flac");
    rig.scan();
    let open = |kind: ListKind, query: &Query| {
        let view = rig.library.list_open(kind, query).unwrap();
        rig.library.list_rows(kind, &view.ids).unwrap()
    };
    let artists = open(ListKind::Artists, &Query::default());
    assert_eq!(titles(&artists), ["Moss Arcade", "Unknown Artist"]);
    let Row::Artist(unknown) = &artists[1] else {
        panic!("{artists:?}")
    };
    assert_eq!((unknown.album_count, unknown.track_count), (1, 1));
    let theirs = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist {
                artist_id: unknown.artist_id,
            },
        }),
        ..query(SortKey::Discography)
    };
    assert_eq!(titles(&open(ListKind::Albums, &theirs)), ["Field Notes"]);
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
    let open = |rig: &crate::scan_tests::Rig, kind: ListKind, query: &Query| {
        let view = rig.library.list_open(kind, query).unwrap();
        let rows = rig.library.list_rows(kind, &view.ids).unwrap();
        (view, rows)
    };
    let mut before = titles(&open(&rig, ListKind::Albums, &Query::default()).1);
    before.sort();
    assert_eq!(before, ["Night Drives", "Tin Weather"]);
    let artists = titles(&open(&rig, ListKind::Artists, &Query::default()).1);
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

    let (albums, rows) = open(&rig, ListKind::Albums, &Query::default());
    assert_eq!(titles(&rows), ["Tin Weather"]);
    assert!(!albums.ids.contains(&-release), "{:?}", albums.ids);
    let (_, artists) = open(&rig, ListKind::Artists, &Query::default());
    assert_eq!(titles(&artists), ["Moss Arcade"]);
    let Row::Artist(artist) = &artists[0] else {
        panic!("{artists:?}")
    };
    assert_eq!((artist.album_count, artist.track_count), (1, 1));
    // The artist's page: their records, and those they are on a song of.
    let theirs = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist {
                artist_id: artist.artist_id,
            },
        }),
        ..query(SortKey::Discography)
    };
    assert_eq!(
        titles(&open(&rig, ListKind::Albums, &theirs).1),
        ["Tin Weather"]
    );
    let (songs, rows) = open(&rig, ListKind::Songs, &Query::default());
    assert!(!songs.ids.contains(&song), "{:?}", songs.ids);
    assert_eq!(titles(&rows), ["Paper Kites"]);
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

    // The superseded row is not in any list view, while direct lookups by its
    // old ID follow the derived entity_successor to the live album it joined.
    assert_eq!(rig.library.song_ids(&[song]).unwrap(), [None]);
    let id = rig.one(&format!("SELECT public_uuid FROM track WHERE id = {song}"));
    let id: Vec<u8> = (0..id.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&id[at..at + 2], 16).unwrap())
        .collect();
    let id = ritornel_contract::Id::from_bytes(id.try_into().unwrap());
    assert_eq!(rig.library.unknown_appearance(&[id]).unwrap(), None);
    let public = rig.one(&format!(
        "SELECT public_uuid FROM release WHERE id = {release}"
    ));
    let public: Vec<u8> = (0..public.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&public[at..at + 2], 16).unwrap())
        .collect();
    let public = ritornel_contract::Id::from_bytes(public.try_into().unwrap());
    let tracks = ritornel_playback::release_tracks(rig.library.store(), public).unwrap();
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
    let (albums, rows) = open(&rig, ListKind::Albums, &query(SortKey::Title));
    assert_eq!(titles(&rows), ["Tin Weather"]);
    assert_eq!(
        rig.library.list_locate_prefix(&albums, "tin").unwrap(),
        Some(0)
    );
    let Row::Album(tile) = &rows[0] else {
        panic!("{rows:?}")
    };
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
        titles(&open(&rig, ListKind::Albums, &Query::default()).1),
        ["Tin Weather"]
    );
    set(
        "UPDATE source_item SET retired_at_ms = 1 WHERE item_kind = 'file';
         UPDATE release SET listed = 0, tile_key = NULL;
         UPDATE track SET listed = 0, filed_title = NULL;",
    );
    assert!(open(&rig, ListKind::Albums, &Query::default()).1.is_empty());
    assert!(open(&rig, ListKind::Songs, &Query::default()).1.is_empty());
    set(
        "UPDATE source_item SET retired_at_ms = NULL, missing_since_ms = NULL
         WHERE item_kind = 'file';
         UPDATE release SET listed = 1, tile_key = release_group_id;
         UPDATE track SET listed = 1, filed_title = lower(display_title);",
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
        let view = rig
            .library
            .list_open(
                ListKind::Songs,
                &Query {
                    text: Some(typed.into()),
                    ..Query::default()
                },
            )
            .unwrap();
        assert_eq!(view.ids.len(), 1, "{typed}");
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
    let view = rig
        .library
        .list_open(
            ListKind::Songs,
            &Query {
                text: Some(typed.into()),
                ..Query::default()
            },
        )
        .unwrap();
    assert_eq!(view.ids.len(), 1);
    assert_eq!(rig.library.search(typed, 10).unwrap().songs.len(), 1);
}

#[test]
fn loose_songs_after_the_last_album_do_not_hide_it_from_type_to_find() {
    let mut rig = crate::scan_tests::Rig::new();
    rig.put("A/1.flac", "a.flac");
    rig.put("Loose/Tin Field.wav", "a.wav");
    rig.scan();
    let mut view = rig
        .library
        .list_open(ListKind::Songs, &query(SortKey::Album))
        .unwrap();
    assert_eq!(view.ids.len(), 2);
    assert_eq!(
        rig.library.list_locate_prefix(&view, "Moss").unwrap(),
        Some(0)
    );
    assert_eq!(rig.library.list_locate_prefix(&view, "Zinc").unwrap(), None);
    // A view also retains the ID of a row that has since been deleted.
    view.ids.insert(1, i64::MAX);
    assert_eq!(
        rig.library.list_locate_prefix(&view, "Moss").unwrap(),
        Some(0)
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
    let songs = open(&library, ListKind::Songs, &Query::default());
    for (at, row) in rows(&library, &songs).into_iter().enumerate().take(30) {
        let Row::Song(song) = row else { panic!() };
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

fn narrowed(predicate: Predicate) -> Query {
    Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate,
        }),
        ..Query::default()
    }
}

fn song_rows(library: &Library, query: &Query) -> Vec<ritornel_contract::SongRow> {
    rows(library, &open(library, ListKind::Songs, query))
        .into_iter()
        .map(|row| match row {
            Row::Song(song) => song,
            other => panic!("{other:?}"),
        })
        .collect()
}

fn album_rows(library: &Library, query: &Query) -> Vec<ritornel_contract::AlbumTile> {
    rows(library, &open(library, ListKind::Albums, query))
        .into_iter()
        .map(|row| match row {
            Row::Album(album) => album,
            other => panic!("{other:?}"),
        })
        .collect()
}

#[test]
fn songs_are_narrowed_by_what_is_said_of_them_and_when_they_came_and_were_played() {
    let library = played_and_rated();
    let all = song_rows(&library, &Query::default());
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
    let on = |query: &Query, album: AlbumRef| -> Vec<crate::Id> {
        let of = vec![
            query.filter.clone().unwrap().predicate,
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
                     UPDATE track SET listed = 0, filed_title = NULL WHERE public_uuid = X'{id}';"
                ),
            );
        }
        let after = album_rows(&library, query);
        assert_eq!(after.len(), before.len() - 1, "{gone}");
        assert!(after.iter().all(|tile| tile.album != album.album));
        let all = album_rows(&library, &Query::default());
        assert!(all.iter().any(|tile| tile.album == album.album));
    }
}

#[test]
fn a_set_of_artists_records_or_songs_is_those_and_no_others() {
    let library = library(60);
    let songs = song_rows(&library, &Query::default());
    let albums = album_rows(&library, &Query::default());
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
    let all = album_rows(&library, &Query::default()).len();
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
    let songs = song_rows(&library, &query(SortKey::Plays));
    assert!(songs[0].play_count > 0);
    assert!(
        songs
            .windows(2)
            .all(|pair| pair[0].play_count >= pair[1].play_count)
    );
    for kind in [ListKind::Songs, ListKind::Albums] {
        let view = open(&library, kind, &query(SortKey::Plays));
        assert_eq!(
            view.ids,
            open(&library, kind, &query(SortKey::Plays)).ids,
            "{kind:?}"
        );
        assert!(view.by_plays && !view.by_ratings && view.sections.is_empty());
        assert_eq!(library.store.list_locate_prefix(&view, "a").unwrap(), None);
        let mut all = open(&library, kind, &Query::default()).ids;
        let mut ordered = view.ids;
        all.sort_unstable();
        ordered.sort_unstable();
        assert_eq!(all, ordered, "{kind:?}");
    }
    let rated = open(
        &library,
        ListKind::Songs,
        &narrowed(Predicate::RatedAtLeast { rating: 1 }),
    );
    assert!(rated.by_ratings && !rated.by_plays);
}

#[test]
fn a_figure_or_a_set_no_list_takes_is_refused() {
    let library = library(3);
    let id = crate::Id::from_bytes([1; 16]);
    for (kind, predicate) in [
        (ListKind::Songs, Predicate::RatedAtLeast { rating: 0 }),
        (ListKind::Songs, Predicate::RatedAtLeast { rating: 101 }),
        (ListKind::Albums, Predicate::AddedWithin { days: 0 }),
        (ListKind::Albums, Predicate::PlayedWithin { days: 0 }),
        (
            ListKind::Songs,
            Predicate::Tracks {
                track_ids: vec![id.into(); ritornel_contract::MAX_FILTER_IDS + 1],
            },
        ),
        (
            ListKind::Albums,
            Predicate::Tracks {
                track_ids: vec![id.into()],
            },
        ),
        (ListKind::Artists, Predicate::AddedWithin { days: 1 }),
    ] {
        let refused = library.store.list_open(kind, &narrowed(predicate.clone()));
        assert!(
            matches!(refused, Err(crate::list::ListError::Invalid(_))),
            "{predicate:?}"
        );
    }
    // An age past the clock's start is every song there is.
    let ever = narrowed(Predicate::AddedWithin { days: u32::MAX });
    assert_eq!(
        song_rows(&library, &ever).len(),
        song_rows(&library, &Query::default()).len()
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
    let query = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::PlayedWithin { days: 30 },
        }),
        ..Query::default()
    };
    let with_missing_artist = Query {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::All {
                of: vec![
                    Predicate::ByArtist {
                        artist_id: crate::Id::from_bytes([0xee; 16]).into(),
                    },
                    Predicate::PlayedWithin { days: 30 },
                ],
            },
        }),
        ..Query::default()
    };
    for kind in [ListKind::Songs, ListKind::Albums] {
        for q in [&query, &with_missing_artist] {
            let err = library.store.list_open(kind, q).unwrap_err();
            assert!(
                matches!(
                    err,
                    crate::list::ListError::Engine(crate::Error::HistoryRebuilding)
                ),
                "expected HistoryRebuilding for {kind:?}, got {err:?}"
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
                    let steps = explain(conn, sql, false);
                    for step in &steps {
                        assert!(!step.contains("TEMP B-TREE"), "{index}: {step}");
                        assert!(!step.starts_with("SCAN "), "{index}: {step}");
                    }
                    assert!(
                        steps.iter().any(|step| step.contains(index)),
                        "analyzed={analyzed} missed {index}: {steps:?}"
                    );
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
    let rated_query = narrowed(Predicate::RatedAtLeast { rating: 70 });

    let hub_songs = open(&library, ListKind::Songs, &rated_query);
    let rep_songs: Vec<i64> =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Songs, &rated_query, None, 0)
            .unwrap()
            .into_iter()
            .map(|tracks| tracks[0].0)
            .collect();
    assert!(!hub_songs.ids.is_empty());
    assert_eq!(hub_songs.ids, rep_songs);

    let hub_albums = open(&library, ListKind::Albums, &rated_query);
    let rep_albums =
        ritornel_catalog::list::row_tracks(&replica, ListKind::Albums, &rated_query, None, 0)
            .unwrap();
    let rep_album_ids: Vec<i64> = rep_albums
        .iter()
        .map(|tracks| {
            let rel_id = tracks
                .first()
                .and_then(|(_, rel)| *rel)
                .expect("album tile missing release_id");
            replica
                .query_row(
                    "SELECT tile_key FROM release WHERE id = ?1",
                    [rel_id],
                    |r| r.get(0),
                )
                .unwrap()
        })
        .collect();
    assert!(!hub_albums.ids.is_empty());
    assert_eq!(hub_albums.ids, rep_album_ids);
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

    let filtered = Query {
        text: Some("edition".to_owned()),
        sort: Some(vec![Sort {
            key: SortKey::Discography,
        }]),
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist {
                artist_id: guest_pid.into(),
            },
        }),
    };
    let view = open(&library, ListKind::Albums, &filtered);
    let rows = album_rows(&library, &filtered);
    let ids: Vec<_> = rows.iter().map(|r| r.album).collect();
    assert_eq!(ids, vec![AlbumRef::Release { id: ed1_pid.into() }]);
    assert_eq!(
        view.sections[0].shelf,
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

    let query = Query {
        sort: Some(vec![Sort {
            key: SortKey::Discography,
        }]),
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist {
                artist_id: guest_pid.into(),
            },
        }),
        ..Query::default()
    };
    let before = open(&library, ListKind::Albums, &query);
    assert!(!before.ids.is_empty());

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

    let after = open(&library, ListKind::Albums, &query);
    assert!(
        after.ids.len() < before.ids.len(),
        "{before:?} -> {after:?}"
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

    let hub_all = open(&library, ListKind::Songs, &all_q);
    let hub_artist = open(&library, ListKind::Songs, &artist_q);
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
        hub_all.ids, rep_all_ids,
        "hub vs replica unfiltered mismatch"
    );
    assert_eq!(
        hub_artist.ids, rep_artist_ids,
        "hub vs replica artist mismatch"
    );
    let subset_from_unfiltered: Vec<i64> = hub_all
        .ids
        .iter()
        .copied()
        .filter(|id| hub_artist.ids.contains(id))
        .collect();
    assert_eq!(
        subset_from_unfiltered, hub_artist.ids,
        "unfiltered indexed vs artist-filtered Songs order mismatch"
    );
    let ordered_titles = titles(&rows(&library, &hub_artist));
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

    let hub_all = open(&library, ListKind::Songs, &all_q);
    let hub_loose = open(&library, ListKind::Songs, &no_record_q);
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

    assert_eq!(hub_all.ids, rep_all_ids);
    assert_eq!(hub_loose.ids, rep_loose_ids);
    assert_eq!(titles(&rows(&library, &hub_loose)), vec!["Alpha", "Zulu"]);
    assert_eq!(
        &hub_all.ids[hub_all.ids.len() - 2..],
        hub_loose.ids.as_slice()
    );
}
