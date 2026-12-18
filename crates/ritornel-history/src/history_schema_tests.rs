//! The history tables as SQLite plans them and as they are named.
//!
//! The plans SQLite makes for the nine lookups derivation and import make
//! for each observation, and for a rebuild's batch, over an invented
//! library populated well past what a table scan costs: none reads a
//! history table whole, none sorts in a temporary tree, and each uses the
//! index it was made for. Checked as SQLite plans without statistics and
//! again once `ANALYZE` has run.

use rusqlite::Connection;
use rusqlite::types::Value;

use crate::history_store::{
    CONTINUATION, CORRECTIONS, LINE_NEIGHBOURS, PINNED, PLAY_LISTEN_MEMBERS, SCROBBLES_AT,
};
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
        let member_steps = plan(&connection, PLAY_LISTEN_MEMBERS);
        assert!(
            member_steps.iter().all(|s| !s.contains("TEMP B-TREE")),
            "play_members temp sort (analyzed={analyzed}): {member_steps:?}"
        );
        assert!(
            member_steps.iter().any(|s| s.contains("play_members")),
            "play_members unused (analyzed={analyzed}): {member_steps:?}"
        );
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
        let successor_steps = plan(
            &connection,
            "SELECT entity_id FROM entity_successor
             WHERE successor_id IN (SELECT value FROM json_each(?1))",
        );
        assert!(
            successor_steps
                .iter()
                .any(|s| s.contains("entity_successor_successor")),
            "entity_successor_successor unused for ratings ({analyzed}): {successor_steps:?}"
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

/// Every name the history tables give a table, a column, an index or a
/// trigger is one thing's: none joins two with `_and_`, and none begins
/// with an article.
#[test]
fn history_names_name_one_thing_with_no_leading_article() {
    let connection = library();
    let names: Vec<String> = connection
        .prepare(
            "SELECT s.name FROM sqlite_schema s
             WHERE s.tbl_name IN ('history_observation', 'history_observation_raw',
                                  'history_adjustment', 'history_adjustment_target',
                                  'import_run_stream')
             UNION ALL
             SELECT c.name FROM sqlite_schema s, pragma_table_info(s.name) c
             WHERE s.type = 'table'
               AND s.name IN ('history_observation', 'history_observation_raw',
                              'history_adjustment', 'history_adjustment_target',
                              'import_run_stream')",
        )
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(names.len() > 40, "{names:?}");
    for name in names {
        assert!(!name.contains("_and_"), "{name}");
        for article in ["a_", "an_", "the_"] {
            assert!(!name.starts_with(article), "{name}");
        }
    }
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

#[test]
fn history_foundation_reads_use_indexes_without_temp_trees() {
    let connection = library();
    connection
        .execute_batch(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO heard_artist (id, name_key, name, rev)
             SELECT n, printf('artist-%d', n), printf('Artist %d', n), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO heard_album (id, heard_artist_id, name_key, name, rev)
             SELECT n, n, printf('album-%d', n), printf('Album %d', n), 1 FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO play_event
               (id, public_uuid, listener_id, recording_id, event_at_ms, local_date_ymd,
                local_hour, local_dow, time_anchor, clock_basis, zone_basis, calendar_basis,
                evidence_class, outcome, counts, count_basis, play_rule_version, grouper_version,
                excluded, is_ours, heard_album_id, rev)
             SELECT n, randomblob(16), 1, 10000 + n, 1_700_000_000_000 + n * 60000,
                    20240101 + (n % 28), n % 24, n % 7, 'start', 'source_utc', 'assumed', 'zone',
                    'observed', 'listened', 1, 'source_verdict', 2, 7, 0, 0, n, 1
             FROM seq;
             WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 1200)
             INSERT INTO play_event_artist
               (id, play_event_id, heard_artist_id, listener_id, counted, local_date_ymd,
                event_at_ms, rev)
             SELECT n, n, n, 1, 1, 20240101 + (n % 28), 1_700_000_000_000 + n * 60000, 1
             FROM seq;",
        )
        .unwrap();
    let checks: [(&str, &str, &str); 5] = [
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
            "STREAM_PLAYS_SQL",
            crate::history_stream::STREAM_PLAYS_SQL,
            "counted_date",
        ),
        (
            "STREAM_ARTISTS_SQL",
            crate::history_stream::STREAM_ARTISTS_SQL,
            "play_event_artist_listed",
        ),
        (
            "UNBOUND_CAPTURE_PLAYS_SQL",
            crate::history_heard::UNBOUND_CAPTURE_PLAYS_SQL,
            "play_event_counted",
        ),
    ];
    for analyzed in [false, true] {
        if analyzed {
            connection.execute_batch("ANALYZE").unwrap();
        }
        for (name, sql, expected_index) in checks {
            let steps = plan(&connection, sql);
            for step in &steps {
                assert!(
                    !step.contains("TEMP B-TREE"),
                    "{name} used TEMP B-TREE (analyzed={analyzed}): {steps:?}\n{sql}"
                );
                assert!(
                    !step.starts_with("SCAN "),
                    "{name} did full table SCAN (analyzed={analyzed}): {steps:?}\n{sql}"
                );
            }
            assert!(
                steps.iter().any(|step| step.contains(expected_index)),
                "{name} did not use {expected_index} (analyzed={analyzed}): {steps:?}\n{sql}"
            );
        }
    }
}
