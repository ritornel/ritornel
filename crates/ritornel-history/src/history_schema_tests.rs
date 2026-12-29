//! The history tables as SQLite plans them.
//!
//! The plans SQLite makes for the nine lookups derivation and import make
//! for each observation, and for a rebuild's batch, over an invented
//! library populated well past what a table scan costs: none reads a
//! history table whole, none sorts in a temporary tree, and each uses the
//! index it was made for. Checked as SQLite plans without statistics and
//! again once `ANALYZE` has run.
//!
//! And the records of an artist, asked for once for each artist heard: that
//! they are those a plainer query gives, and that finding them takes no
//! longer in a larger library, whatever library the statistics are of.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use rusqlite::StatementStatus::VmStep;
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::types::Value;
use rusqlite::{Connection, ToSql, params};

use crate::history_store::{CONTINUATION, CORRECTIONS, LINE_NEIGHBOURS, PINNED, SCROBBLES_AT};
use crate::history_streams::{STREAM_CANDIDATES, STREAMS_NEAR};
use crate::import_store::IMPORTS_IN;
use crate::testing::FixedClock;

/// How many observations of each kind the library holds.
const EACH: i64 = 2_000;

/// The library, whose rows name a server, a listener and a source item it
/// does not hold, which no plan reads.
fn library() -> Connection {
    let mut connection = Connection::open_in_memory().unwrap();
    ritornel_store::migrate::run(
        &mut connection,
        ritornel_store::migrate::LIBRARY,
        &FixedClock::at(0),
    )
    .unwrap();
    connection
        .execute_batch(&format!(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO history_endpoint (id, public_uuid, kind, server_id, name, rev, player_uuid)
             VALUES (1, randomblob(16), 'player', 1, 'player', 1, randomblob(16)),
                    (2, randomblob(16), 'service', NULL, 'service', 1, NULL),
                    (3, randomblob(16), 'import', NULL, 'streams', 1, NULL),
                    (4, randomblob(16), 'device_log', NULL, 'one', 1, NULL),
                    (5, randomblob(16), 'device_log', NULL, 'two', 1, NULL),
                    (6, randomblob(16), 'manual', NULL, 'manual', 1, NULL);
             INSERT INTO device_read
               (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
                file_hash, file_bytes, read_at_ms, host_server_id, rev)
             VALUES (1, 'device_log', 4, randomblob(16), 0, 'playback.log', 1, zeroblob(32),
                     1, 0, 1, 1),
                    (2, 'device_log', 5, randomblob(16), 0, 'playback.log', 1, zeroblob(32),
                     1, 0, 1, 1);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {EACH})
             INSERT INTO history_observation
               (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_ms, received_at_ms, zone_basis, played_at_ms,
                continues_observation_uuid, device_read_id, ingested_at_revision, record_version,
                record, rev)
             SELECT randomblob(16), 1, CAST(printf('%016d', i) AS BLOB), 'capture', 1, 1, 0, 0,
                    'none', i * 60000,
                    iif(i % 10 = 0, CAST(printf('%016d', i - 1) AS BLOB), NULL),
                    NULL, 1, 1, '{{}}', 1 FROM n
             UNION ALL
             SELECT randomblob(16), 2, CAST(i AS BLOB), 'scrobble_import', 1, 1, 0, 0, 'none',
                    i * 60000, NULL, NULL, 1, 1, '{{}}', 1 FROM n
             UNION ALL
             SELECT randomblob(16), 3, CAST(i AS BLOB), 'stream_import', 1, 1, 0, 0, 'none',
                    i * 60000, NULL, NULL, 1, 1, '{{}}', 1 FROM n
             UNION ALL
             SELECT randomblob(16), 4 + i % 2, CAST(i AS BLOB), 'device_log', 1, 1, 0, 0, 'none',
                    i * 60000, NULL, 1 + i % 2, 1, 1, '{{}}', 1 FROM n
             UNION ALL
             SELECT randomblob(16), 6, CAST(i AS BLOB), 'adjustment', NULL, 1, 0, 0, 'none',
                    NULL, NULL, NULL, 1, 1, '{{}}', 1 FROM n;
             INSERT INTO history_adjustment (observation_id, verb, rev)
             SELECT id, iif(id % 2 = 0, 'join', 'exclude'), 1
             FROM history_observation WHERE kind = 'adjustment';
             INSERT INTO history_adjustment_target (adjustment_id, target_observation_id, rev)
             SELECT a.observation_id, a.observation_id - {EACH} * 4 + k.k, 1
             FROM history_adjustment a, (SELECT 0 AS k UNION ALL SELECT 1) k;"
        ))
        .unwrap();
    connection
}

/// What SQLite says it will do for `sql`.
fn plan(connection: &Connection, sql: &str) -> Vec<String> {
    let mut statement = connection
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap();
    let unbound = vec![Value::Null; statement.parameter_count()];
    statement
        .query_map(rusqlite::params_from_iter(unbound), |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn hot_history_lookups_use_their_indexes_reading_no_history_table_whole() {
    // Each lookup, how it must use its index, and what it may read whole:
    // the endpoints, of which there are a handful, and every correction,
    // which derivation reads by design. A lookup in a window of time bounds
    // its index on both sides, without statistics as with them: one that
    // led with the observations would read every one of a kind.
    let window =
        "observation_time (kind=? AND endpoint_id=? AND played_at_ms>? AND played_at_ms<?)";
    let shapes: [(&str, &str, &[&str]); 9] = [
        (
            CONTINUATION[0],
            "sqlite_autoindex_history_observation_2",
            &["ep"],
        ),
        (CONTINUATION[1], "observation_continuation", &[]),
        (
            SCROBBLES_AT,
            "observation_time (kind=? AND endpoint_id=? AND played_at_ms=?)",
            &[],
        ),
        (IMPORTS_IN, window, &[]),
        (STREAMS_NEAR, window, &["e"]),
        (STREAM_CANDIDATES, window, &["e"]),
        (LINE_NEIGHBOURS, window, &["e"]),
        (CORRECTIONS, "adjustment_forward", &["c"]),
        (PINNED, "adjustment_reverse", &[]),
    ];
    let connection = library();
    connection
        .execute_batch(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO entity (id, kind, public_uuid, rev)
             SELECT n, 'track', randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO entity (id, kind, public_uuid, rev)
             SELECT 10000 + n, 'recording', randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO entity (id, kind, public_uuid, rev)
             SELECT 20000 + n, 'release_group', randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO entity (id, kind, public_uuid, rev)
             SELECT 30000 + n, 'release', randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO recording (id, public_uuid, rev)
             SELECT 10000 + n, randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO release_group (id, public_uuid, rev)
             SELECT 20000 + n, randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO release (id, public_uuid, release_group_id, tile_key, rev)
             SELECT 30000 + n, randomblob(16), 20000 + n, 20000 + n, 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO track (id, public_uuid, recording_id, release_id, filed_title, rev)
             SELECT n, randomblob(16), 10000 + n, 30000 + n, 'song', 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             SELECT 10000 + n, 'recording', 10000 + (n % 1199) + 1, 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO play_event
               (id, public_uuid, listener_id, recording_id, event_at_ms, time_anchor, clock_basis,
                zone_basis, calendar_basis, evidence_class, outcome, counts, count_basis,
                play_rule_version, grouper_version, excluded, is_ours, rev)
             SELECT n, randomblob(16), 1, 10000 + n, 1000 + n, 'start', 'source_utc', 'none',
                    'none', 'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 0, 1
             FROM seq;",
        )
        .unwrap();
    for analyzed in [false, true] {
        if analyzed {
            connection.execute_batch("ANALYZE").unwrap();
        }
        for (sql, index, whole) in shapes {
            let steps = plan(&connection, sql);
            for step in &steps {
                assert!(!step.contains("TEMP B-TREE"), "{step}\n{sql}");
                if let Some(scanned) = step.strip_prefix("SCAN ") {
                    let table = scanned.split_whitespace().next().unwrap_or_default();
                    assert!(whole.contains(&table), "{step}\n{sql}");
                }
            }
            assert!(
                steps.iter().any(|step| step.contains(index)),
                "{index} unused, analyzed {analyzed}: {steps:?}\n{sql}"
            );
        }
        let tile_steps = plan(&connection, crate::totals::AFFECTED_TILES_SQL);
        assert!(
            tile_steps.iter().any(|s| s.contains("track_recording")),
            "track_recording unused (analyzed={analyzed}): {tile_steps:?}"
        );
        assert!(
            tile_steps
                .iter()
                .any(|s| s.contains("entity_successor_successor")),
            "entity_successor_successor unused (analyzed={analyzed}): {tile_steps:?}"
        );
        assert!(
            tile_steps.iter().all(|s| !s.contains("release_tile")),
            "affected tile lookup walked release_tile (analyzed={analyzed}): {tile_steps:?}"
        );
        let full_album_sql = crate::totals::album_plays_sql(false);
        let album_steps = plan(&connection, &full_album_sql);
        assert!(
            album_steps.iter().any(|s| s.contains("play_event_counted")),
            "play_event_counted unused (analyzed={analyzed}): {album_steps:?}"
        );
        assert!(
            album_steps
                .iter()
                .all(|s| !s.starts_with("SCAN play_event") && !s.starts_with("SCAN pe")),
            "full-rebuild album plays scanned play_event (analyzed={analyzed}): {album_steps:?}"
        );
    }
}

/// A batch of a rebuild finds the plays of its range of IDs by the index of
/// `public_uuid`, whichever of its ends are open, and reads them in its order.
#[test]
fn rebuild_batch_searches_play_ids_by_range() {
    let connection = library();
    let id = [0_u8; 16];
    for (after, upto) in [
        (None, None),
        (Some(&id[..]), None),
        (None, Some(&id[..])),
        (Some(&id[..]), Some(&id[..])),
    ] {
        let (clause, _) = crate::history_projector::range(after, upto);
        for sql in [
            format!("SELECT pe.id, pe.public_uuid FROM play_event pe {clause}"),
            format!("SELECT pe.id FROM play_event pe {clause} ORDER BY pe.public_uuid"),
        ] {
            let steps = plan(&connection, &sql);
            assert!(
                steps.iter().all(|step| !step.contains("TEMP B-TREE")),
                "{steps:?}"
            );
            let searched = match (after, upto) {
                (None, None) => "SCAN pe USING COVERING INDEX sqlite_autoindex_play_event_1",
                (Some(_), None) => "INDEX sqlite_autoindex_play_event_1 (public_uuid>?)",
                (None, Some(_)) => "INDEX sqlite_autoindex_play_event_1 (public_uuid<?)",
                (Some(_), Some(_)) => {
                    "INDEX sqlite_autoindex_play_event_1 (public_uuid>? AND public_uuid<?)"
                }
            };
            assert!(
                steps.iter().any(|step| step.contains(searched)),
                "{steps:?}\n{sql}"
            );
        }
    }
}

/// The records of an artist by the redirect of every credit of every release.
/// Nothing asks this any more, as it reads them all: it is kept only to
/// compare [`crate::history_heard::records_of`] with.
const RECORDS_BY_REDIRECT: &str = "SELECT DISTINCT r.release_group_id, r.display_title
    FROM release r
    JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
    LEFT JOIN entity_successor sca ON sca.entity_id = acn.artist_id
    WHERE coalesce(sca.successor_id, acn.artist_id) = ?1
      AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
      AND r.display_title IS NOT NULL
      AND (EXISTS (
             SELECT 1 FROM track y
             JOIN placement asg ON asg.track_id = y.id
             JOIN source_item si ON si.id = asg.source_item_id
             WHERE y.release_id = r.id
               AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = y.id)
               AND si.item_kind = 'file' AND si.retired_at_ms IS NULL)
           OR r.release_group_id IN (
             SELECT release_group_id FROM heard_album WHERE release_group_id IS NOT NULL))";

/// Fills `connection` with 40 artists and 120 releases drawn from `seed`:
/// names that several artists have who are kept apart, credits of one to
/// three artists, artists, releases and tracks merged into others, releases
/// with no credit or no title, files gone, items that are no files, and
/// records heard with and without files.
fn draw_records(connection: &Connection, seed: u64) {
    let mut state = seed;
    let mut below = |bound: u64| {
        // SplitMix64.
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        i64::try_from((z ^ (z >> 31)) % bound).unwrap()
    };
    let run = |sql: &str, values: &[&dyn ToSql]| {
        connection
            .prepare_cached(sql)
            .unwrap()
            .execute(values)
            .unwrap();
    };
    let merge = "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (?1, ?2, ?3, 1)";
    for artist in 1..=40 {
        let sql = "INSERT INTO artist (id, public_uuid, display_name, rev)
                   VALUES (?1, randomblob(16), 'Artist ' || (?1 % 9), 1)";
        run(sql, params![artist]);
        // As a resolve leaves them: into one that is merged into no other.
        if artist > 25 && below(3) > 0 {
            run(merge, params![artist, "artist", 1 + below(25)]);
        }
    }
    for credit in 1..=60 {
        for position in 0..=below(3) {
            let sql = "INSERT INTO artist_credit_name
                         (artist_credit_id, position, artist_id, credited_name, rev)
                       VALUES (?1, ?2, ?3, 'name', 1)";
            run(sql, params![credit, position, 1 + below(40)]);
        }
    }
    for release in 1001..=1120 {
        let title = (below(12) > 0).then(|| format!("Record {}", below(30)));
        let credit = (below(12) > 0).then(|| 1 + below(60));
        let sql = "INSERT INTO release (id, public_uuid, release_group_id, tile_key,
                                        display_title, display_artist_credit_id, rev)
                   VALUES (?1, randomblob(16), ?2, ?2, ?3, ?4, 1)";
        run(sql, params![release, 2001 + below(80), title, credit]);
        if release > 1100 && below(2) == 0 {
            run(merge, params![release, "release", 1001 + below(100)]);
        }
        for track in release * 10..release * 10 + below(3) {
            let sql = "INSERT INTO track (id, public_uuid, recording_id, release_id,
                                          filed_title, rev)
                       VALUES (?1, randomblob(16), ?1, ?2, 'song', 1)";
            run(sql, params![track, release]);
            if below(6) == 0 {
                run(merge, params![track, "track", track + 5]);
            }
            let kind = ["scrobble_subject", "file"][usize::from(below(6) > 0)];
            let retired = (below(3) == 0).then_some(1);
            let sql = "INSERT INTO source_item (id, public_uuid, source_id, item_kind,
                                                provider_key, first_seen_at_ms, retired_at_ms, rev)
                       VALUES (?1, randomblob(16), 1, ?2, ?1, 0, ?3, 1)";
            run(sql, params![track, kind, retired]);
            let sql = "INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                       VALUES (?1, ?1, ?1, 'new', 1)";
            run(sql, params![track]);
        }
    }
    for group in 2001..=2080 {
        if below(4) == 0 {
            let sql = "INSERT INTO heard_album (release_group_id, rev) VALUES (?1, 1)";
            run(sql, params![group]);
        }
    }
}

/// What a query of `connection` for each artist not merged into another
/// gives, sorted.
fn records_by_artist(
    connection: &Connection,
    records: impl Fn(i64) -> Vec<(String, i64)>,
) -> Vec<(i64, Vec<(String, i64)>)> {
    let sql = "SELECT id FROM artist WHERE id NOT IN (SELECT entity_id FROM entity_successor)";
    let mut statement = connection.prepare(sql).unwrap();
    let artists = statement.query_map([], |row| row.get(0)).unwrap();
    artists
        .map(|artist| {
            let artist = artist.unwrap();
            let mut found = records(artist);
            found.sort();
            found.dedup();
            (artist, found)
        })
        .collect()
}

#[test]
fn records_of_an_artist_are_those_their_credits_redirect_to() {
    let mut found = 0;
    for seed in 0..50 {
        let connection = library();
        draw_records(&connection, seed);
        for undone in [false, true] {
            if undone {
                // As splits and later joins leave them: some artists stand
                // on their own again, and others are led to another.
                let change = "DELETE FROM entity_successor
                              WHERE kind = 'artist' AND entity_id % 3 = 0;
                              UPDATE entity_successor SET successor_id = 1 + entity_id % 25
                              WHERE kind = 'artist' AND entity_id % 3 = 1;";
                connection.execute_batch(change).unwrap();
            }
            let by_redirect = records_by_artist(&connection, |artist| {
                let mut statement = connection.prepare_cached(RECORDS_BY_REDIRECT).unwrap();
                let rows = statement.query_map([artist], |row| {
                    let title: String = row.get(1)?;
                    Ok((ritornel_domain::normalize::album_key(&title), row.get(0)?))
                });
                rows.unwrap().collect::<Result<_, _>>().unwrap()
            });
            let by_credits = records_by_artist(&connection, |artist| {
                crate::history_heard::records_of(&connection, artist).unwrap()
            });
            assert_eq!(by_credits, by_redirect, "seed {seed}, undone {undone}");
            found += by_redirect.iter().map(|(_, of)| of.len()).sum::<usize>();
        }
    }
    assert!(found > 4_000, "too few records drawn to compare: {found}");
}

/// Gives artist 1 `count` releases under one credit, and as many credits with
/// a guest that no release is under, as the songs of a record have.
fn draw_shared_credit(connection: &Connection, count: i64) {
    connection
        .execute_batch(&format!(
            "CREATE TEMP TABLE seq AS WITH RECURSIVE seq(n) AS (
               SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < {count}) SELECT n FROM seq;
             INSERT INTO artist (id, public_uuid, rev) VALUES (1, randomblob(16), 1);
             INSERT INTO artist (id, public_uuid, rev) SELECT 10000 + n, randomblob(16), 1 FROM seq;
             INSERT INTO artist_credit_name
               (artist_credit_id, position, artist_id, credited_name, rev)
             SELECT 10000, 0, 1, 'name', 1
             UNION ALL SELECT 10000 + n, 0, 1, 'name', 1 FROM seq
             UNION ALL SELECT 10000 + n, 1, 10000 + n, 'guest', 1 FROM seq;
             INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             VALUES (10001, 'artist', 10002, 1);
             INSERT INTO release
               (id, public_uuid, release_group_id, tile_key, display_title,
                display_artist_credit_id, rev)
             SELECT 30000 + n, randomblob(16), 40000 + n, 40000 + n, 'Record ' || n, 10000, 1
             FROM seq;
             INSERT INTO heard_album (release_group_id, rev) SELECT 40000 + n, 1 FROM seq;
             INSERT INTO track (id, public_uuid, recording_id, release_id, filed_title, rev)
             SELECT 50000 + n, randomblob(16), 50000 + n, 30000 + n, 'song', 1 FROM seq;
             INSERT INTO source_item
               (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
             SELECT 50000 + n, randomblob(16), 1, 'file', n, 0, 1 FROM seq;
             INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
             SELECT 50000 + n, 50000 + n, 50000 + n, 'new', 1 FROM seq;
             DROP TABLE temp.seq;"
        ))
        .unwrap();
}

/// Adds 2,000 artists that have a release each that was heard, half of them
/// merged into another.
const OTHERS: &str = "
    CREATE TEMP TABLE seq AS WITH RECURSIVE seq(n) AS (
      SELECT 5001 UNION ALL SELECT n + 1 FROM seq WHERE n < 7000) SELECT n FROM seq;
    INSERT INTO artist (id, public_uuid, rev) SELECT n, randomblob(16), 1 FROM seq;
    INSERT INTO artist_credit_name (artist_credit_id, position, artist_id, credited_name, rev)
    SELECT n, 0, n, 'name', 1 FROM seq;
    INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
    SELECT n, 'artist', n + 1, 1 FROM seq WHERE n % 2 = 1;
    INSERT INTO release
      (id, public_uuid, release_group_id, tile_key, display_title, display_artist_credit_id, rev)
    SELECT 20000 + n, randomblob(16), 20000 + n, 20000 + n, 'Record', n, 1 FROM seq;
    INSERT INTO heard_album (release_group_id, rev) SELECT 20000 + n, 1 FROM seq;
    DROP TABLE temp.seq;";

/// The last of [`OTHERS`], whom the one before is merged into.
const LAST_ARTIST: i64 = 7000;

/// Adds 8,000 scrobbled tracks, and a file for each release of [`OTHERS`].
const SUBJECTS_THEN_FILES: &str = "
    WITH RECURSIVE seq(n) AS (SELECT 100001 UNION ALL SELECT n + 1 FROM seq WHERE n < 108000)
    INSERT INTO source_item
      (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
    SELECT n, randomblob(16), 2, 'scrobble_subject', n, 0, 1 FROM seq;
    INSERT INTO track (id, public_uuid, recording_id, release_id, filed_title, rev)
    SELECT 40000 + id, randomblob(16), 40000 + id, id, 'song', 1
    FROM release WHERE id BETWEEN 25001 AND 27000;
    INSERT INTO source_item
      (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
    SELECT id, randomblob(16), 1, 'file', 'of ' || id, 0, 1
    FROM track WHERE id BETWEEN 65001 AND 67000;
    INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
    SELECT id, id, id, 'new', 1 FROM track WHERE id BETWEEN 65001 AND 67000;";

/// What the store runs as it opens a library.
const OPTIMIZE: &str = "PRAGMA optimize = 0x10012";

/// How many records `artist` has, and the steps SQLite takes to find them.
fn records_with_steps(connection: &mut Connection, artist: i64) -> (usize, i32) {
    // A statement that is kept counts on from the time before.
    connection.flush_prepared_statement_cache();
    let steps = Arc::new(AtomicI32::new(0));
    let counted = Arc::clone(&steps);
    let profile = move |event: TraceEvent<'_>| {
        if let TraceEvent::Profile(statement, _) = event {
            counted.store(statement.get_status(VmStep), Ordering::Relaxed);
        }
    };
    connection
        .trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(profile))
        .unwrap();
    let records = crate::history_heard::records_of(connection, artist).unwrap();
    connection
        .trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
        .unwrap();
    (records.len(), steps.load(Ordering::Relaxed))
}

/// Finding what every name heard is asks for the records of each artist, so
/// one that read through what others have would do so for each. Statistics
/// may be of the library before it grew.
#[test]
fn records_of_an_artist_take_no_longer_in_a_library_that_has_grown() {
    type Draw = (&'static str, fn(&Connection));
    let draws: [Draw; 3] = [
        ("drawn", |connection| draw_records(connection, 1)),
        ("one release", |connection| {
            draw_shared_credit(connection, 1)
        }),
        ("one credit", |connection| {
            draw_shared_credit(connection, 10)
        }),
    ];
    for (name, draw) in draws {
        for optimized in [false, true] {
            let mut connection = library();
            draw(&connection);
            if optimized {
                connection.execute_batch(OPTIMIZE).unwrap();
            }
            let (found, before) = records_with_steps(&mut connection, 1);
            assert!(found > 0 && before > 0);
            connection.execute_batch(OTHERS).unwrap();
            let grown = records_with_steps(&mut connection, 1);
            assert_eq!(grown.0, found);
            assert!(
                grown.1 < before * 2,
                "{name}, optimized {optimized}: {before} steps, then {}",
                grown.1
            );
        }
    }
}

/// With statistics of a library of one file, while scrobbles and a scan bring
/// the rest: the artist who comes last is found without those before.
#[test]
fn records_of_the_last_artist_are_found_past_no_others() {
    let mut connection = library();
    draw_shared_credit(&connection, 1);
    connection.execute_batch(OPTIMIZE).unwrap();
    connection.execute_batch(OTHERS).unwrap();
    connection.execute_batch(SUBJECTS_THEN_FILES).unwrap();
    let (found, steps) = records_with_steps(&mut connection, LAST_ARTIST);
    assert_eq!(found, 2);
    // Most are for whether a file reaches each, which reads the items.
    assert!(steps < 40_000, "{steps} steps");
}

/// With many releases under one credit, statistics make the index of credits
/// look worthless, and a scan for each of the artist's other credits cheap.
#[test]
fn records_of_an_artist_with_many_collaborations_are_each_found_once() {
    let mut connection = library();
    draw_shared_credit(&connection, 1_000);
    connection.execute_batch(OPTIMIZE).unwrap();
    let (found, steps) = records_with_steps(&mut connection, 1);
    assert_eq!(found, 1_000);
    assert!(steps < 200_000, "{steps} steps");
}

#[test]
fn run_holds_streams_alone() {
    let connection = library();
    let insert = "INSERT INTO import_run_stream (run_id, observation_id, rev)
                  SELECT 1, id, 1 FROM history_observation WHERE kind = ?1 LIMIT 1";
    let refused = connection.execute(insert, ["capture"]).unwrap_err();
    assert!(refused.to_string().contains("holds streams"), "{refused}");
    connection.execute(insert, ["stream_import"]).unwrap();
}

#[test]
fn recent_plays_branches_use_play_event_recent() {
    let connection = library();
    connection
        .execute_batch(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO play_event
               (id, public_uuid, listener_id, recording_id, event_at_ms, time_anchor, clock_basis,
                zone_basis, calendar_basis, evidence_class, outcome, counts, count_basis,
                play_rule_version, grouper_version, excluded, is_ours, rev)
             SELECT n, randomblob(16), 1, 10000 + n,
                    CASE WHEN n <= 1000 THEN 1000 + n ELSE NULL END,
                    'start', 'source_utc', 'none', 'none', 'observed', 'listened', 1,
                    'source_verdict', 1, 6, 0, 0, 1
             FROM seq;",
        )
        .unwrap();
    for analyzed in [false, true] {
        if analyzed {
            connection.execute_batch("ANALYZE").unwrap();
        }
        for filter in [
            crate::history_store::RECENT_FIRST,
            crate::history_store::RECENT_AFTER_DATED,
            crate::history_store::RECENT_UNDATED_FIRST,
            crate::history_store::RECENT_AFTER_UNDATED,
        ] {
            let sql = format!("SELECT pe.id FROM play_event pe {filter}");
            let steps = plan(&connection, &sql);
            assert!(
                steps.iter().all(|s| !s.contains("TEMP B-TREE")),
                "recent_plays temp sort (analyzed={analyzed}): {steps:?}\n{sql}"
            );
            assert!(
                steps.iter().any(|s| s.contains("play_event_recent")),
                "play_event_recent unused (analyzed={analyzed}): {steps:?}\n{sql}"
            );
        }
    }
}

#[cfg(feature = "portable-sync")]
#[test]
fn device_log_plays_uses_history_delivery_unique_index() {
    let connection = library();
    connection
        .execute_batch(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO history_delivery
               (observation_id, endpoint_id, state, sent_at_s, artist, title,
                accepted_artist, accepted_title, created_at_ms, updated_at_ms, rev)
             SELECT n, 2, 'accepted', 1000 + n, 'Artist', 'Song', 'Artist', 'Song',
                    1000, 1000, 1 FROM seq;",
        )
        .unwrap();
    let delivery_sql = format!("SELECT o.id, del.id {}", crate::device_log::PLAYS);
    for analyzed in [false, true] {
        if analyzed {
            connection.execute_batch("ANALYZE").unwrap();
        }
        let delivery_steps = plan(&connection, &delivery_sql);
        assert!(
            delivery_steps
                .iter()
                .any(|s| s.contains("sqlite_autoindex_history_delivery_1")),
            "history_delivery unique index unused (analyzed={analyzed}): {delivery_steps:?}"
        );
    }
}

/// Every History read query uses its covering or partial index with zero
/// full table scans and zero temporary B-trees, both before and after `ANALYZE`.
#[test]
fn history_foundation_reads_use_indexes_without_temp_trees() {
    let connection = library();
    connection
        .execute_batch(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1500)
             INSERT INTO entity (id, kind, public_uuid, rev)
             SELECT n, 'track', randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1500)
             INSERT INTO entity (id, kind, public_uuid, rev)
             SELECT 10000 + n, 'recording', randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1500)
             INSERT INTO recording (id, public_uuid, rev)
             SELECT 10000 + n, randomblob(16), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1500)
             INSERT INTO track (id, public_uuid, recording_id, release_id, filed_title, rev)
             SELECT n, randomblob(16), 10000 + n, 30000 + (n % 200) + 1, 'song', 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200)
             INSERT INTO image (id, public_uuid, content_hash, mime_type, size_bytes, rev)
             SELECT n, randomblob(16), randomblob(32), 'image/jpeg', 100, 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200)
             INSERT INTO release
               (id, public_uuid, release_group_id, tile_key, listed, display_image_id, rev)
             SELECT 30000 + n, randomblob(16), 20000 + n, 20000 + n, 1, n, 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200)
             INSERT INTO artist_image
               (id, artist_id, kind, image_id, folder_id, path, matched_by, rev)
             SELECT n, n, 'portrait', n, 1, 'p' || n || '.jpg', 'name', 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200)
             INSERT INTO artist_tile_shelf
               (artist_id, shelf, year, filed_title, tile_key, rev)
             SELECT n, 0, 2020, 'album', 20000 + n, 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200)
             INSERT INTO heard_artist (id, name_key, name, rev)
             SELECT n, 'artist ' || n, 'Artist ' || n, 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200)
             INSERT INTO heard_album (id, heard_artist_id, name_key, name, rev)
             SELECT n, 1 + (n % 200), 'album ' || n, 'Album ' || n, 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1500)
             INSERT INTO play_event
               (id, public_uuid, listener_id, recording_id, track_id, heard_album_id,
                event_at_ms, local_date_ymd, local_hour, local_dow, time_anchor, clock_basis,
                zone_basis, calendar_basis, evidence_class, outcome, counts, count_basis,
                play_rule_version, grouper_version, excluded, is_ours, rev)
             SELECT n, randomblob(16), 1, 10000 + n, n, 1 + (n % 200),
                    CASE WHEN n <= 1400 THEN 1_700_000_000_000 + n * 60000 ELSE NULL END,
                    CASE WHEN n <= 1400 THEN 20240101 + (n % 28) ELSE NULL END,
                    n % 24, n % 7, 'start', 'source_utc', 'assumed', 'zone', 'observed',
                    'listened', CASE WHEN n % 20 = 0 THEN 0 ELSE 1 END, 'source_verdict',
                    2, 7, 0, 0, 1
             FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1500)
             INSERT INTO play_event_artist
               (heard_artist_id, play_event_id, listener_id, counted, local_date_ymd,
                event_at_ms, rev)
             SELECT 1 + (n % 200), n, 1, CASE WHEN n % 20 = 0 THEN 0 ELSE 1 END,
                    CASE WHEN n <= 1400 THEN 20240101 + (n % 28) ELSE NULL END,
                    CASE WHEN n <= 1400 THEN 1_700_000_000_000 + n * 60000 ELSE NULL END,
                    1
             FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1500)
             INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
             SELECT n, 10000 + n, n, 'new', 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1500)
             INSERT INTO play_event_observation (play_event_id, observation_id, role, rev)
             SELECT n, n, 'primary', 1 FROM seq;",
        )
        .unwrap();
    let queries: &[(&str, &str, &str)] = &[
        (
            "ARTIST_TALLIES_ALL",
            crate::history_heard::ARTIST_TALLIES_ALL,
            "play_event_artist_listed",
        ),
        (
            "ALBUM_TALLIES_ALL",
            crate::history_heard::ALBUM_TALLIES_ALL,
            "play_event_album_listed",
        ),
        (
            "DATED_PLAYS_RANGE",
            crate::history_heard::DATED_PLAYS_RANGE,
            "counted_date",
        ),
        (
            "DATED_ARTISTS_RANGE",
            crate::history_heard::DATED_ARTISTS_RANGE,
            "counted_date",
        ),
        (
            "COUNTED_PLAYS_ALL",
            crate::history_heard::COUNTED_PLAYS_ALL,
            "play_event_counted",
        ),
        (
            "SONGS_BOUND_ALL",
            crate::history_heard::SONGS_BOUND_ALL,
            "play_event_counted",
        ),
        (
            "SONGS_BOUND_ALL_HOUR",
            crate::history_heard::SONGS_BOUND_ALL_HOUR,
            "play_event_counted",
        ),
        (
            "SONGS_UNBOUND_ALL",
            crate::history_heard::SONGS_UNBOUND_ALL,
            "play_event_counted",
        ),
        (
            "SONGS_UNBOUND_ALL_HOUR",
            crate::history_heard::SONGS_UNBOUND_ALL_HOUR,
            "play_event_counted",
        ),
        (
            "SCROBBLE_SUBJECTS_SQL",
            crate::history_heard::SCROBBLE_SUBJECTS_SQL,
            "source_item_live_key",
        ),
        (
            "SONGS_OBS_BY_PLAY",
            crate::history_heard::SONGS_OBS_BY_PLAY,
            "play_members",
        ),
        (
            "SONGS_DATED_ALL",
            crate::history_heard::SONGS_DATED_ALL,
            "counted_date",
        ),
        (
            "SONGS_ARTIST_ALL",
            crate::history_heard::SONGS_ARTIST_ALL,
            "play_event_artist_listed",
        ),
        (
            "SONGS_ARTIST_DATED",
            crate::history_heard::SONGS_ARTIST_DATED,
            "play_event_artist_listed",
        ),
        (
            "SONGS_ALBUM_ALL",
            crate::history_heard::SONGS_ALBUM_ALL,
            "play_event_album_listed",
        ),
        (
            "SONGS_ALBUM_DATED",
            crate::history_heard::SONGS_ALBUM_DATED,
            "play_event_album_listed",
        ),
        (
            "ARTIST_SCOPED_PLAYS_ALL",
            crate::history_heard::ARTIST_SCOPED_PLAYS_ALL,
            "play_event_artist_listed",
        ),
        (
            "ARTIST_SCOPED_PLAYS_DATED",
            crate::history_heard::ARTIST_SCOPED_PLAYS_DATED,
            "play_event_artist_listed",
        ),
        (
            "ALBUM_SCOPED_PLAYS_ALL",
            crate::history_heard::ALBUM_SCOPED_PLAYS_ALL,
            "play_event_album_listed",
        ),
        (
            "ALBUM_SCOPED_PLAYS_DATED",
            crate::history_heard::ALBUM_SCOPED_PLAYS_DATED,
            "play_event_album_listed",
        ),
        (
            "RECORDING_SCOPED_PLAYS",
            crate::history_heard::RECORDING_SCOPED_PLAYS,
            "play_event_counted",
        ),
        (
            "UNCOUNTED_UNBOUND_BY_ARTIST",
            crate::history_heard::UNCOUNTED_UNBOUND_BY_ARTIST,
            "play_event_artist_listed",
        ),
        (
            "PLAY_ARTISTS_LOOKUP",
            crate::history_heard::PLAY_ARTISTS_LOOKUP,
            "sqlite_autoindex_play_event_artist_1",
        ),
        (
            "ARTIST_PORTRAITS_BY_IDS",
            crate::history_heard::ARTIST_PORTRAITS_BY_IDS,
            "sqlite_autoindex_artist_image_1",
        ),
        (
            "ARTIST_FALLBACK_COVERS_BY_IDS",
            crate::history_heard::ARTIST_FALLBACK_COVERS_BY_IDS,
            "discography",
        ),
        (
            "RECORDING_FALLBACK_COVERS_BY_IDS",
            crate::history_heard::RECORDING_FALLBACK_COVERS_BY_IDS,
            "track_recording",
        ),
        (
            "PLAY_LISTEN_MEMBERS_BATCH",
            crate::history_store::PLAY_LISTEN_MEMBERS_BATCH,
            "play_members",
        ),
        (
            "PLAY_PRIMARY_ARTISTS_BATCH",
            crate::history_store::PLAY_PRIMARY_ARTISTS_BATCH,
            "sqlite_autoindex_play_event_artist_1",
        ),
        (
            "STREAM_PLAYS_WITH_ARTISTS_SQL",
            crate::history_stream::STREAM_PLAYS_WITH_ARTISTS_SQL,
            "play_event_counted",
        ),
        (
            "SONGS_BOUND_PAGE_DETAIL",
            crate::history_heard::SONGS_BOUND_PAGE_DETAIL,
            "play_event_counted",
        ),
        (
            "SONGS_UNBOUND_ARTIST_DETAIL",
            crate::history_heard::SONGS_UNBOUND_ARTIST_DETAIL,
            "play_event_artist_listed",
        ),
        (
            "SCROBBLE_SUBJECTS_BY_IDS",
            crate::history_heard::SCROBBLE_SUBJECTS_BY_IDS,
            "INTEGER PRIMARY KEY",
        ),
        (
            "SPAN_ALL_PLAYS_SQL",
            crate::history_span::SPAN_ALL_PLAYS_SQL,
            "play_event_counted",
        ),
        (
            "SPAN_ALL_PLAYS_HOUR_SQL",
            crate::history_span::SPAN_ALL_PLAYS_HOUR_SQL,
            "play_event_counted",
        ),
        (
            "SPAN_ALL_PLAYS_ARTISTS_HOUR_SQL",
            crate::history_span::SPAN_ALL_PLAYS_ARTISTS_HOUR_SQL,
            "play_event_counted",
        ),
        (
            "UNBOUND_CAPTURE_PLAYS_SQL",
            crate::history_heard::UNBOUND_CAPTURE_PLAYS_SQL,
            "play_event_counted",
        ),
        (
            "PLAY_BY_UUID",
            crate::history_plays::PLAY_BY_UUID,
            "sqlite_autoindex_play_event_1",
        ),
        (
            "PLAYS_DATED_DESC",
            crate::history_plays::PLAYS_DATED_DESC,
            "play_event_recent",
        ),
        (
            "PLAYS_DATED_BEFORE",
            crate::history_plays::PLAYS_DATED_BEFORE,
            "play_event_recent",
        ),
        (
            "PLAYS_DATED_ASC",
            crate::history_plays::PLAYS_DATED_ASC,
            "play_event_recent",
        ),
        (
            "PLAYS_DATED_AFTER",
            crate::history_plays::PLAYS_DATED_AFTER,
            "play_event_recent",
        ),
        (
            "PLAYS_UNDATED_DESC",
            crate::history_plays::PLAYS_UNDATED_DESC,
            "play_event_recent",
        ),
        (
            "PLAYS_UNDATED_BEFORE",
            crate::history_plays::PLAYS_UNDATED_BEFORE,
            "play_event_recent",
        ),
        (
            "PLAYS_UNDATED_ASC",
            crate::history_plays::PLAYS_UNDATED_ASC,
            "play_event_recent",
        ),
        (
            "PLAYS_UNDATED_AFTER",
            crate::history_plays::PLAYS_UNDATED_AFTER,
            "play_event_recent",
        ),
        (
            "PLAY_SESSION_ROW",
            crate::history_plays::PLAY_SESSION_ROW,
            "INTEGER PRIMARY KEY",
        ),
        (
            "PLAY_SESSION_FALLBACK_DURATION",
            crate::history_plays::PLAY_SESSION_FALLBACK_DURATION,
            "play_members",
        ),
        (
            "PLAYS_PREV_SESSION_BATCH",
            crate::history_plays::PLAYS_PREV_SESSION_BATCH,
            "play_event_recent",
        ),
        (
            "PLAYS_NEXT_SESSION_BATCH",
            crate::history_plays::PLAYS_NEXT_SESSION_BATCH,
            "play_event_recent",
        ),
        (
            "PLAY_PRIMARY_ARTIST_KEYS_BATCH",
            crate::history_plays::PLAY_PRIMARY_ARTIST_KEYS_BATCH,
            "sqlite_autoindex_play_event_artist_1",
        ),
        (
            "PLAY_CANONICAL_RECORDINGS_BATCH",
            crate::history_plays::PLAY_CANONICAL_RECORDINGS_BATCH,
            "INTEGER PRIMARY KEY",
        ),
        (
            "FIRST_ARTIST_MIN_AT_BATCH",
            crate::history_plays::FIRST_ARTIST_MIN_AT_BATCH,
            "play_event_artist_listed",
        ),
        (
            "RECORDING_PREDECESSORS_BATCH",
            crate::history_plays::RECORDING_PREDECESSORS_BATCH,
            "entity_successor_successor",
        ),
        (
            "FIRST_RECORDING_MIN_AT_BATCH",
            crate::history_plays::FIRST_RECORDING_MIN_AT_BATCH,
            "play_event_counted",
        ),
        (
            "SOURCE_ITEM_KIND_KEY",
            crate::history_plays::SOURCE_ITEM_KIND_KEY,
            "INTEGER PRIMARY KEY",
        ),
        (
            "FIRST_ARTIST_DATED_PLAY",
            crate::history_plays::FIRST_ARTIST_DATED_PLAY,
            "play_event_artist_listed",
        ),
        (
            "FIRST_ARTIST_UNDATED_PLAY",
            crate::history_plays::FIRST_ARTIST_UNDATED_PLAY,
            "play_event_artist_listed",
        ),
        (
            "FIRST_RECORDING_TIMED_PLAY",
            crate::history_plays::FIRST_RECORDING_TIMED_PLAY,
            "play_event_counted",
        ),
        (
            "FIRST_RECORDING_UNDATED_PLAY",
            crate::history_plays::FIRST_RECORDING_UNDATED_PLAY,
            "play_event_counted",
        ),
        (
            "FIRST_UNBOUND_SONG_DATED",
            crate::history_plays::FIRST_UNBOUND_SONG_DATED,
            "play_event_artist_listed",
        ),
        (
            "FIRST_UNBOUND_SONG_UNDATED",
            crate::history_plays::FIRST_UNBOUND_SONG_UNDATED,
            "play_event_artist_listed",
        ),
        (
            "SUBJECT_ARTIST_PLAYS",
            crate::history_plays::SUBJECT_ARTIST_PLAYS,
            "play_event_artist_heard",
        ),
        (
            "SUBJECT_UNBOUND_SONG_PLAYS",
            crate::history_plays::SUBJECT_UNBOUND_SONG_PLAYS,
            "play_event_artist_heard",
        ),
        (
            "SUBJECT_ALBUM_PLAYS",
            crate::history_plays::SUBJECT_ALBUM_PLAYS,
            "play_event_heard_album",
        ),
        (
            "SUBJECT_RECORDING_COUNTED",
            crate::history_plays::SUBJECT_RECORDING_COUNTED,
            "play_event_counted",
        ),
        (
            "SUBJECT_RECORDING_UNCOUNTED_PLACEMENT",
            crate::history_plays::SUBJECT_RECORDING_UNCOUNTED_PLACEMENT,
            "placement_recording",
        ),
        (
            "SUBJECT_RECORDING_UNCOUNTED_ARTIST",
            crate::history_plays::SUBJECT_RECORDING_UNCOUNTED_ARTIST,
            "play_event_artist_heard",
        ),
        (
            "PLAY_ARTISTS_IN_BATCH",
            crate::history_plays::PLAY_ARTISTS_IN_BATCH,
            "sqlite_autoindex_play_event_artist_1",
        ),
        (
            "PLAY_SUBJECT_COLS_BATCH",
            crate::history_plays::PLAY_SUBJECT_COLS_BATCH,
            "INTEGER PRIMARY KEY",
        ),
        (
            "ARTIST_PREDECESSORS_BATCH",
            crate::history_heard::ARTIST_PREDECESSORS_BATCH,
            "entity_successor_successor",
        ),
        (
            "ARTIST_NAMES_BY_IDS_BATCH",
            crate::history_heard::ARTIST_NAMES_BY_IDS_BATCH,
            "INTEGER PRIMARY KEY",
        ),
        (
            "HEARD_ARTISTS_BY_IDS_BATCH",
            crate::history_heard::HEARD_ARTISTS_BY_IDS_BATCH,
            "sqlite_autoindex_heard_artist_1",
        ),
        (
            "HEARD_ARTISTS_BY_KEYS_BATCH",
            crate::history_heard::HEARD_ARTISTS_BY_KEYS_BATCH,
            "heard_artist_name",
        ),
        (
            "HEARD_ARTIST_BY_NAME_KEY",
            crate::history_heard::HEARD_ARTIST_BY_NAME_KEY,
            "heard_artist_name",
        ),
        (
            "HEARD_LIBRARY_ARTISTS",
            crate::history_heard::HEARD_LIBRARY_ARTISTS,
            "sqlite_autoindex_heard_artist_1",
        ),
        (
            "HEARD_ARTIST_KEY_BY_ID",
            crate::history_heard::HEARD_ARTIST_KEY_BY_ID,
            "INTEGER PRIMARY KEY",
        ),
        (
            "RECORDING_PREDECESSORS",
            crate::history_heard::RECORDING_PREDECESSORS,
            "entity_successor_successor",
        ),
        (
            "ALBUM_PAGE_ART_AND_ARTIST",
            crate::history_heard::ALBUM_PAGE_ART_AND_ARTIST,
            "INTEGER PRIMARY KEY",
        ),
        (
            "ALBUM_ARTIST_HAS_PLAY",
            crate::history_heard::ALBUM_ARTIST_HAS_PLAY,
            "play_event_album_listed",
        ),
        (
            "ARTIST_LIFETIME_BY_IDS",
            crate::history_heard::ARTIST_LIFETIME_BY_IDS,
            "play_event_artist_listed",
        ),
        (
            "ARTIST_SERIES_BY_IDS",
            crate::history_heard::ARTIST_SERIES_BY_IDS,
            "play_event_artist_listed",
        ),
        (
            "ALBUM_LIFETIME_BY_IDS",
            crate::history_heard::ALBUM_LIFETIME_BY_IDS,
            "play_event_album_listed",
        ),
        (
            "ALBUM_SERIES_BY_IDS",
            crate::history_heard::ALBUM_SERIES_BY_IDS,
            "play_event_album_listed",
        ),
        (
            "NEIGHBOR_ANCHORS_BOUND",
            crate::history_neighbors::NEIGHBOR_ANCHORS_BOUND,
            "play_event_counted",
        ),
        (
            "NEIGHBOR_ANCHORS_UNBOUND",
            crate::history_neighbors::NEIGHBOR_ANCHORS_UNBOUND,
            "play_event_artist_listed",
        ),
        (
            "NEIGHBOR_NEXT_PLAY",
            crate::history_neighbors::NEIGHBOR_NEXT_PLAY,
            "play_event_recent",
        ),
        (
            "PLAYS_DATED_WHEN_DESC",
            crate::history_plays::PLAYS_DATED_WHEN_DESC,
            "play_event_recent",
        ),
        (
            "PLAYS_DATED_WHEN_ASC",
            crate::history_plays::PLAYS_DATED_WHEN_ASC,
            "play_event_recent",
        ),
        (
            "NEIGHBOR_PREV_PLAY",
            crate::history_neighbors::NEIGHBOR_PREV_PLAY,
            "play_event_recent",
        ),
        (
            "HEARD_ALBUMS_BY_GROUPS",
            crate::history_heard::HEARD_ALBUMS_BY_GROUPS,
            "sqlite_autoindex_heard_album_1",
        ),
        (
            "HEARD_ALBUM_BY_ARTIST_AND_KEY",
            crate::history_heard::HEARD_ALBUM_BY_ARTIST_AND_KEY,
            "heard_album_name",
        ),
        (
            "HEARD_ALBUM_BY_KEYS",
            crate::history_heard::HEARD_ALBUM_BY_KEYS,
            "heard_album_name",
        ),
        (
            "LIVE_RECORDINGS_BY_IDS",
            crate::history_heard::LIVE_RECORDINGS_BY_IDS,
            "INTEGER PRIMARY KEY",
        ),
        (
            "SONGS_BOUND_ALL_WHEN",
            crate::history_heard::SONGS_BOUND_ALL_WHEN,
            "play_event_counted",
        ),
        (
            "SONGS_UNBOUND_ALL_WHEN",
            crate::history_heard::SONGS_UNBOUND_ALL_WHEN,
            "play_event_counted",
        ),
        (
            "UNDATED_ARTIST_BOUNDS",
            crate::history_heard::UNDATED_ARTIST_BOUNDS,
            "play_event_recent",
        ),
        (
            "UNDATED_ALBUM_BOUNDS",
            crate::history_heard::UNDATED_ALBUM_BOUNDS,
            "play_event_recent",
        ),
        (
            "UNDATED_SONG_BOUNDS",
            crate::history_heard::UNDATED_SONG_BOUNDS,
            "play_event_recent",
        ),
        (
            "RECORDING_FALLBACK_ALBUM_BY_ID",
            crate::history_heard::RECORDING_FALLBACK_ALBUM_BY_ID,
            "track_recording",
        ),
        (
            "HEARD_ARTIST_BY_ID",
            crate::history_heard::HEARD_ARTIST_BY_ID,
            "INTEGER PRIMARY KEY",
        ),
        (
            "SEARCH_ARTIST_DATED_BY_IDS",
            crate::history_search::SEARCH_ARTIST_DATED_BY_IDS,
            "play_event_artist_listed",
        ),
        (
            "SEARCH_MERGED_CREDITS_SQL",
            crate::history_search::SEARCH_MERGED_CREDITS_SQL,
            "artist_credit_name_artist",
        ),
        (
            "SEARCH_GROUP_CREDITS_SQL",
            crate::history_search::SEARCH_GROUP_CREDITS_SQL,
            "INTEGER PRIMARY KEY",
        ),
        (
            "SEARCH_RECORDING_CREDITS_SQL",
            crate::history_search::SEARCH_RECORDING_CREDITS_SQL,
            "INTEGER PRIMARY KEY",
        ),
        (
            "SPAN_DATED_PLAYS_WITH_ARTISTS_SQL",
            crate::history_span::SPAN_DATED_PLAYS_WITH_ARTISTS_SQL,
            "counted_date",
        ),
        (
            "SPAN_ALL_PLAYS_WITH_ARTISTS_SQL",
            crate::history_span::SPAN_ALL_PLAYS_WITH_ARTISTS_SQL,
            "play_event_counted",
        ),
        (
            "ARTIST_FIRST_DATED_PLAY_SQL",
            crate::history_span::ARTIST_FIRST_DATED_PLAY_SQL,
            "play_event_artist_listed",
        ),
        (
            "SPAN_PREV_DATE_ALL",
            crate::history_span::SPAN_PREV_DATE_ALL,
            "counted_date",
        ),
        (
            "SPAN_NEXT_DATE_ALL",
            crate::history_span::SPAN_NEXT_DATE_ALL,
            "counted_date",
        ),
        (
            "SPAN_PREV_DATE_ARTIST",
            crate::history_span::SPAN_PREV_DATE_ARTIST,
            "play_event_artist_listed",
        ),
        (
            "SPAN_NEXT_DATE_ARTIST",
            crate::history_span::SPAN_NEXT_DATE_ARTIST,
            "play_event_artist_listed",
        ),
        (
            "SPAN_PREV_DATE_ALBUM",
            crate::history_span::SPAN_PREV_DATE_ALBUM,
            "play_event_album_listed",
        ),
        (
            "SPAN_NEXT_DATE_ALBUM",
            crate::history_span::SPAN_NEXT_DATE_ALBUM,
            "play_event_album_listed",
        ),
        (
            "SPAN_PREV_DATE_UNBOUND_SONG",
            crate::history_span::SPAN_PREV_DATE_UNBOUND_SONG,
            "play_event_artist_listed",
        ),
        (
            "SPAN_NEXT_DATE_UNBOUND_SONG",
            crate::history_span::SPAN_NEXT_DATE_UNBOUND_SONG,
            "play_event_artist_listed",
        ),
    ];

    // Deliberate full scans of catalog candidate tables (no new index): verify
    // they scan only the intended table and never allocate a `TEMP B-TREE`.
    let deliberate_search_scans: &[(&str, &str, &str)] = &[(
        "LIVE_RECORDINGS_ALL",
        crate::history_heard::LIVE_RECORDINGS_ALL,
        "SCAN recording",
    )];

    for analyzed in [false, true] {
        if analyzed {
            connection.execute_batch("ANALYZE").unwrap();
        }
        for &(name, sql, expected_index) in queries {
            let steps = plan(&connection, sql);
            for step in &steps {
                assert!(
                    !step.contains("TEMP B-TREE"),
                    "{name} used TEMP B-TREE (analyzed={analyzed}): {steps:?}\n{sql}"
                );
                assert!(
                    !step.starts_with("SCAN ")
                        || (sql.contains("json_each(") && step.starts_with("SCAN json_each ")),
                    "{name} performed full table SCAN (analyzed={analyzed}): {steps:?}\n{sql}"
                );
            }
            assert!(
                steps.iter().any(|s| s.contains(expected_index)),
                "{name} did not use {expected_index} (analyzed={analyzed}): {steps:?}\n{sql}"
            );
        }
        for &(name, sql, allowed_scan) in deliberate_search_scans {
            let steps = plan(&connection, sql);
            for step in &steps {
                assert!(
                    !step.contains("TEMP B-TREE"),
                    "{name} used TEMP B-TREE (analyzed={analyzed}): {steps:?}\n{sql}"
                );
                assert!(
                    !step.starts_with("SCAN ") || step.starts_with(allowed_scan),
                    "{name} performed unexpected SCAN (analyzed={analyzed}): {steps:?}\n{sql}"
                );
            }
            assert!(
                steps.iter().any(|s| s.starts_with(allowed_scan)),
                "{name} did not scan expected candidate table {allowed_scan} \
                 (analyzed={analyzed}): {steps:?}\n{sql}"
            );
        }
    }
}
