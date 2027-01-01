//! Reads of a library that was tried with a few albums first and then grew: with the
//! statistics that a store gives each library, SQLite plans them as in one that has
//! always been large.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ritornel_contract::{FILTER_VERSION, Filter, ListKind, Predicate, Query, Sort, SortKey};
use ritornel_store::{LibraryStore, OsEntropy, ServerStore, SystemClock, WriteRequest, migrate};
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::{Connection, StatementStatus};

use super::open;
use crate::artist_ids::ArtistReader;

const ALBUMS: i64 = 2_000;

/// A row of `sqlite_stat1`.
type Statistic = (String, Option<String>, String);

/// Fills an empty library with albums of two songs, five by each artist, all matched to
/// a file and heard in May 2024: the later the album, the more often, up to four times.
fn fill(conn: &Connection, albums: i64) {
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys = OFF;
         CREATE TEMP TABLE album AS
           WITH RECURSIVE n(id) AS
             (SELECT 1 WHERE {albums} > 0 UNION ALL SELECT id + 1 FROM n WHERE id < {albums})
           SELECT id, printf('%05d', id) AS name, 1 + (id - 1) / 5 AS artist,
                  1 + id * 4 / ({albums} + 1) AS plays
           FROM n;
         CREATE TEMP TABLE song AS
           SELECT album.*, album.id * 2 + side.value AS song
           FROM album JOIN json_each('[0,1]') side;
         CREATE TEMP TABLE play AS
           SELECT song.*, song.song * 4 + nth.value AS play
           FROM song JOIN json_each('[0,1,2,3]') nth ON nth.value < song.plays;
         INSERT OR IGNORE INTO listener (id, public_uuid, name, rev)
         VALUES (1, randomblob(16), 'one', 1);
         INSERT INTO artist (id, public_uuid, display_name, filed_name, listed, rev)
         SELECT artist, randomblob(16), artist, artist, 1, 1 FROM album GROUP BY artist;
         INSERT INTO heard_artist (id, artist_id, rev) SELECT id, id, 1 FROM artist;
         INSERT INTO artist_credit (id, display_text, rev) SELECT id, id, 1 FROM artist;
         INSERT INTO artist_credit_name (artist_credit_id, position, artist_id, credited_name, rev)
         SELECT id, 0, id, id, 1 FROM artist;
         INSERT INTO release (id, public_uuid, release_group_id, tile_key, display_artist_credit_id,
                              filed_artist, filed_title, plain_title, listed, plays, rev)
         SELECT id, randomblob(16), id, id, artist, name, name, name, 1, plays * 2, 1 FROM album;
         INSERT INTO recording (id, public_uuid, rev) SELECT song, randomblob(16), 1 FROM song;
         INSERT INTO track (id, public_uuid, recording_id, release_id, filed_title, listed,
                            plays, rev)
         SELECT song, randomblob(16), song, id, name, 1, plays, 1 FROM song;
         INSERT INTO source_item (id, public_uuid, source_id, item_kind, provider_key,
                                  first_seen_at_ms, rev)
         SELECT song, randomblob(16), 1, 'file', song, 1, 1 FROM song;
         INSERT INTO placement (source_item_id, recording_id, track_id, release_id,
                                release_group_id, method, rev)
         SELECT song, song, song, id, id, 'new', 1 FROM song;
         INSERT INTO play_event (id, public_uuid, listener_id, recording_id, time_anchor,
                                 clock_basis, zone_basis, local_date_ymd, calendar_basis,
                                 evidence_class, outcome, counts, count_basis, play_rule_version,
                                 grouper_version, is_ours, rev)
         SELECT play, randomblob(16), 1, song, 'start', 'source_utc', 'none', 20240501, 'offset',
                'observed', 'listened', 1, 'source_verdict', 2, 7, 0, 1
         FROM play;
         INSERT INTO play_event_artist (heard_artist_id, play_event_id, listener_id, counted,
                                        local_date_ymd, rev)
         SELECT artist, play, 1, 1, 20240501, 1 FROM play;"
    ))
    .unwrap();
}

/// What `ANALYZE` finds in a library of so many albums.
fn statistics_of(albums: i64) -> Vec<Statistic> {
    let mut conn = Connection::open_in_memory().unwrap();
    migrate::run(&mut conn, migrate::LIBRARY, &SystemClock).unwrap();
    fill(&conn, albums);
    conn.execute_batch("ANALYZE").unwrap();
    conn.prepare("SELECT tbl, idx, stat FROM sqlite_stat1")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The steps that SQLite takes for each of the reads, and what they gave.
fn read(library: &Path) -> Vec<(String, u32, Vec<i64>)> {
    let mut conn = Connection::open(library).unwrap();
    let steps = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&steps);
    let profile = move |event: TraceEvent<'_>| {
        if let TraceEvent::Profile(statement, _) = event {
            let taken = statement.get_status(StatementStatus::VmStep);
            counted.fetch_add(taken.cast_unsigned(), Ordering::Relaxed);
        }
    };
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(profile))
        .unwrap();
    let mut found = Vec::new();
    let mut take = |name: String, read: &dyn Fn(&Connection) -> Vec<i64>| {
        // A statement that is kept counts on from the time before.
        conn.flush_prepared_statement_cache();
        steps.store(0, Ordering::Relaxed);
        let ids = read(&conn);
        found.push((name, steps.load(Ordering::Relaxed), ids));
    };
    let during = |month| Predicate::PlayedDuring {
        year: 2024,
        month,
        at_least: Some(2),
    };
    let filters = [
        None,
        Some(during(None)),
        Some(during(Some(5))),
        Some(Predicate::Plays {
            at_least: Some(2),
            at_most: None,
        }),
    ];
    for kind in [ListKind::Artists, ListKind::Albums, ListKind::Tracks] {
        for predicate in &filters {
            let query = Query {
                sort: Some(vec![Sort {
                    key: SortKey::Plays,
                }]),
                filter: predicate.clone().map(|predicate| Filter {
                    version: FILTER_VERSION,
                    predicate,
                }),
                ..Query::default()
            };
            let plan = open::Plan::of(kind.clone(), &query).unwrap();
            take(format!("{kind:?} by plays, {predicate:?}"), &|conn| {
                let window = Some((0, 100));
                open::resolve(conn, &plan, 0, window, false).unwrap().ids
            });
        }
    }
    take("the artists that albums name".to_owned(), &|conn| {
        let reader = ArtistReader {
            is_mbid: |_| false,
            is_placeholder: |_| false,
            read: |_| Vec::new(),
            read_discogs: |_| None,
        };
        reader.all(conn).unwrap().into_keys().collect()
    });
    take("the files of a release".to_owned(), &|conn| {
        crate::curation_store::files_of(conn, ALBUMS / 2).unwrap()
    });
    found
}

/// A first scan can follow a trial with a single album and a restart by minutes, and
/// the statistics that a server took of that album made it work for hours without
/// looking anything up.
#[test]
fn library_that_was_tried_small_first_reads_as_one_that_was_always_large() {
    let scratch = tempfile::tempdir().unwrap();
    let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
    let server_path = scratch.path().join("server.db");
    let server = ServerStore::open(&server_path, clock.clone(), entropy.clone()).unwrap();
    let (identity, _) = server.ensure_identity("desk").unwrap();
    let path = scratch.path().join("library.db");
    let request = WriteRequest {
        method: "library.create",
        command: None,
        client: None,
    };
    let receipt = |_: &_| String::new();
    let (store, _) = LibraryStore::create(
        &path,
        &identity,
        request,
        receipt,
        clock.clone(),
        entropy.clone(),
    )
    .unwrap();
    store.close().unwrap();
    let raw = |sql: &str| Connection::open(&path).unwrap().execute_batch(sql).unwrap();
    let start = || {
        let store = LibraryStore::open(&path, identity.server_id, clock.clone(), entropy.clone());
        store.unwrap().close().unwrap();
    };
    fill(&Connection::open(&path).unwrap(), ALBUMS);
    raw("ANALYZE");
    let healthy = read(&path);

    let slower = |now: &[(String, u32, Vec<i64>)]| -> Vec<String> {
        let both = now.iter().zip(&healthy);
        both.filter_map(|((name, taken, ids), (_, due, same))| {
            assert_eq!(ids, same, "{name}");
            let is_slower = *taken > due * 3 + 5_000;
            is_slower.then(|| format!("{name}: {taken} steps for {due}"))
        })
        .collect()
    };
    for albums in [0, 1, 2, 10] {
        raw("DELETE FROM sqlite_stat1; DELETE FROM sqlite_stat4");
        let conn = Connection::open(&path).unwrap();
        for of in statistics_of(albums) {
            conn.execute("INSERT INTO sqlite_stat1 VALUES (?1, ?2, ?3)", of)
                .unwrap();
        }
        drop(conn);
        let before = slower(&read(&path));
        assert!(
            !before.is_empty(),
            "statistics of {albums} albums do no harm: nothing is tested"
        );
        start();
        let after = slower(&read(&path));
        assert!(after.is_empty(), "tried with {albums} albums: {after:#?}");
    }
}
