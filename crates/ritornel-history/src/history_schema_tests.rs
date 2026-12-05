//! The history tables as SQLite plans them and as they are named.
//!
//! The plans SQLite makes for the eight lookups derivation and import make
//! for each observation, over an invented library populated well past what
//! a table scan costs: none reads a history table whole, none sorts in a
//! temporary tree, and each uses the index it was made for. Checked as
//! SQLite plans without statistics and again once `ANALYZE` has run.

use rusqlite::Connection;
use rusqlite::types::Value;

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
             INSERT INTO history_endpoint (id, public_id, kind, server_id, name, rev, player_pid)
             VALUES (1, randomblob(16), 'player', 1, 'player', 1, randomblob(16)),
                    (2, randomblob(16), 'service', NULL, 'service', 1, NULL),
                    (3, randomblob(16), 'import', NULL, 'streams', 1, NULL),
                    (4, randomblob(16), 'device_log', NULL, 'one', 1, NULL),
                    (5, randomblob(16), 'device_log', NULL, 'two', 1, NULL),
                    (6, randomblob(16), 'manual', NULL, 'manual', 1, NULL);
             INSERT INTO device_log_read
               (id, endpoint_id, log_name, generation, file_hash, file_bytes, read_at_ms,
                host_server_id, rev)
             VALUES (1, 4, 'playback.log', 1, zeroblob(32), 1, 0, 1, 1),
                    (2, 5, 'playback.log', 1, zeroblob(32), 1, 0, 1, 1);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {EACH})
             INSERT INTO history_observation
               (endpoint_id, source_key, kind, source_item_id, listener_id, captured_at_utc_ms,
                received_at_utc_ms, zone_basis, played_at_ms, continues_source_key,
                device_read_id, record_version, record, rev)
             SELECT 1, CAST(printf('%016d', i) AS BLOB), 'listen', 1, 1, 0, 0, 'none',
                    i * 60000,
                    iif(i % 10 = 0, CAST(printf('%016d', i - 1) AS BLOB), NULL),
                    NULL, 1, '{{}}', 1 FROM n
             UNION ALL
             SELECT 2, CAST(i AS BLOB), 'import', 1, 1, 0, 0, 'none', i * 60000, NULL, NULL,
                    1, '{{}}', 1 FROM n
             UNION ALL
             SELECT 3, CAST(i AS BLOB), 'stream_import', 1, 1, 0, 0, 'none', i * 60000, NULL,
                    NULL, 1, '{{}}', 1 FROM n
             UNION ALL
             SELECT 4 + i % 2, CAST(i AS BLOB), 'device_log', 1, 1, 0, 0, 'none', i * 60000,
                    NULL, 1 + i % 2, 1, '{{}}', 1 FROM n
             UNION ALL
             SELECT 6, CAST(i AS BLOB), 'correction', NULL, 1, 0, 0, 'none', NULL, NULL, NULL,
                    1, '{{}}', 1 FROM n;
             INSERT INTO history_adjustment (observation_id, verb, rev)
             SELECT id, iif(id % 2 = 0, 'join', 'exclude'), 1
             FROM history_observation WHERE kind = 'correction';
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
    // Each lookup, the index it must use, and what it may read whole: the
    // endpoints, of which there are a handful, and every correction, which
    // derivation reads by design.
    let shapes: [(&str, &str, &[&str]); 9] = [
        (
            CONTINUATION[0],
            "sqlite_autoindex_history_observation_1",
            &["ep"],
        ),
        (CONTINUATION[1], "observation_continuation", &[]),
        (SCROBBLES_AT, "observation_time", &[]),
        (IMPORTS_IN, "observation_time", &[]),
        (STREAMS_NEAR, "observation_time", &["e"]),
        (STREAM_CANDIDATES, "observation_time", &["e"]),
        (LINE_NEIGHBOURS, "observation_time", &["e"]),
        (CORRECTIONS, "adjustment_forward", &["c"]),
        (PINNED, "adjustment_reverse", &[]),
    ];
    let connection = library();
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
