#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::error::Error;

use ritornel_store::SystemClock;
use ritornel_store::migrate::{self, LIBRARY, Migrated};
use ritornel_store::rusqlite::{self, Connection, ffi, types::Value};
use ritornel_store::sql_row::{RowCursor, scalar};

fn query_rows(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Vec<Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let cols = stmt.column_count();
    stmt.query_map([], |row| {
        let mut cursor = RowCursor::new(row, cols)?;
        (0..cols).map(|_| cursor.next_col()).collect()
    })?
    .collect()
}

fn assert_sqlite_err(err: rusqlite::Error, expected_code: i32, needle: &str) {
    assert!(
        matches!(&err, rusqlite::Error::SqliteFailure(code, Some(msg))
            if code.extended_code == expected_code && msg.contains(needle)),
        "expected sqlite code {expected_code} containing {needle:?}, got {err}"
    );
}

#[test]
fn delivery_pairing_migration_backfills_conservatively_and_enforces_constraints()
-> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("library.db");
    let mut conn = Connection::open(&path)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "recursive_triggers", true)?;

    // Build a schema-v1 library database.
    let v1 = LIBRARY.first().expect("0001_initial");
    assert_eq!(
        migrate::run(&mut conn, &[*v1], &SystemClock)?,
        Migrated {
            applied: 1,
            version: 1,
        }
    );

    // Seed endpoints, captures, scrobble_imports, play events, and legacy
    // history_delivery rows covering every v1 state, detail, and ambiguity.
    conn.execute_batch(
        r#"
        INSERT INTO server (id, public_uuid, name, created_at_ms, rev)
        VALUES (1, randomblob(16), 'Hub', 1000, 1);
        INSERT INTO source (id, role, public_uuid, server_id, name, kind, created_at_ms, rev)
        VALUES (1, 'root', randomblob(16), 1, 'Root', 'master', 1000, 1);
        INSERT INTO source_item
          (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
        VALUES (1, randomblob(16), 1, 'file', 'track.flac', 1000, 1);
        INSERT INTO listener (id, public_uuid, name, rev)
        VALUES (1, randomblob(16), 'Listener', 1);
        INSERT INTO history_endpoint
          (id, public_uuid, kind, server_id, name, player_uuid, rev)
        VALUES
          (1, randomblob(16), 'player', 1, 'Player', randomblob(16), 1),
          (2, randomblob(16), 'service', NULL, 'Account One', NULL, 1),
          (3, randomblob(16), 'service', NULL, 'Account Two', NULL, 1),
          (4, randomblob(16), 'manual', NULL, 'Manual', NULL, 1);

        -- 21 capture observations (ids 1..=21) on endpoint 1.
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 21)
        INSERT INTO history_observation (
          id, public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
          captured_at_ms, received_at_ms, zone_basis, played_at_ms, ingested_at_revision,
          record_version, record, rev
        )
        SELECT i, randomblob(16), 1, CAST(printf('%016d', i) AS BLOB), 'capture', 1, 1,
               i * 10000, i * 10000, 'none', i * 10000, 1, 1, '{}', 1
        FROM n;

        -- Imported scrobbles on endpoint 2 (and one on endpoint 3):
        -- 101: exact match for delivery 6 (echo_imported, sent_at_s = 60)
        -- 102: exact match for delivery 7 (restored, sent_at_s = 70)
        -- 103, 104: two duplicate-second imports at 80s (ambiguous for delivery 8)
        -- 105: +1s match for delivery 9 (already_scrobbled, sent_at_s = 90 -> 91s)
        -- 106: single import at 100s competed for by deliveries 10 & 11 (ambiguous)
        -- 107: import at 110s joined to an is_ours=1 play (competing with delivery 12)
        -- 108: import on endpoint 3 at 60s (must not interfere with endpoint 2!)
        INSERT INTO history_observation (
          id, public_uuid, endpoint_id, external_key, kind, listener_id,
          captured_at_ms, received_at_ms, zone_basis, played_at_ms, ingested_at_revision,
          record_version, record, rev
        ) VALUES
          (101, randomblob(16), 2, X'0101', 'scrobble_import', 1, 60000, 60001, 'none',
           60000, 1, 1, '{}', 1),
          (102, randomblob(16), 2, X'0102', 'scrobble_import', 1, 70000, 70001, 'none',
           70000, 1, 1, '{}', 1),
          (103, randomblob(16), 2, X'0103', 'scrobble_import', 1, 80000, 80001, 'none',
           80000, 1, 1, '{}', 1),
          (104, randomblob(16), 2, X'0104', 'scrobble_import', 1, 80000, 80002, 'none',
           80000, 1, 1, '{}', 1),
          (105, randomblob(16), 2, X'0105', 'scrobble_import', 1, 91000, 91001, 'none',
           91000, 1, 1, '{}', 1),
          (106, randomblob(16), 2, X'0106', 'scrobble_import', 1, 100000, 100001, 'none',
           100000, 1, 1, '{}', 1),
          (107, randomblob(16), 2, X'0107', 'scrobble_import', 1, 110000, 110001, 'none',
           110000, 1, 1, '{}', 1),
          (108, randomblob(16), 3, X'0108', 'scrobble_import', 1, 60000, 60001, 'none',
           60000, 1, 1, '{}', 1),
          (109, randomblob(16), 2, X'0109', 'scrobble_import', 1, 210000, 210001, 'none',
           210000, 1, 1, '{}', 1);

        -- Exclude obs 109 via an unrevoked history_adjustment (must not backfill).
        INSERT INTO history_observation (
          id, public_uuid, endpoint_id, external_key, kind, listener_id,
          captured_at_ms, received_at_ms, zone_basis, played_at_ms, ingested_at_revision,
          record_version, record, rev
        ) VALUES (
          200, randomblob(16), 4, randomblob(16), 'adjustment', 1, 210002, 210002, 'none',
          NULL, 1, 1, '{}', 1
        );
        INSERT INTO history_adjustment (observation_id, verb, rev) VALUES (200, 'exclude', 1);
        INSERT INTO history_adjustment_target (id, adjustment_id, target_observation_id, rev)
        VALUES (1, 200, 109, 1);

        -- Mark obs 107 as corroborating an is_ours = 1 play.
        INSERT INTO play_event (
          id, public_uuid, listener_id, event_at_ms, time_anchor, clock_basis,
          zone_basis, calendar_basis, evidence_class, outcome, counts, count_basis,
          play_rule_version, grouper_version, is_ours, rev
        ) VALUES (
          1, randomblob(16), 1, 110000, 'start', 'hub_age',
          'none', 'none', 'observed', 'listened', 1, 'play_rule', 2, 7, 1, 1
        );
        INSERT INTO play_event_observation (id, play_event_id, observation_id, role, rev)
        VALUES (1, 1, 12, 'primary', 1), (2, 1, 107, 'corroborating', 1);

        -- Legacy history_delivery rows (ids 1..=20 on endpoint 2, id 21 on endpoint 3).
        INSERT INTO history_delivery (
          id, observation_id, endpoint_id, state, sent_at_s, artist, title,
          accepted_artist, accepted_title, ignored_code, detail, attempts,
          next_attempt_at_ms, created_at_ms, updated_at_ms, rev, sent_by_server_id
        ) VALUES
          (1,  1,  2, 'pending',   10, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               NULL, 0, NULL, 1000, 1000, 1, NULL),
          (2,  2,  2, 'pending',   20, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'offline', 1, 5000, 1000, 1001, 1, 1),
          (3,  3,  2, 'sending',   30, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               NULL, 1, NULL, 1000, 1001, 1, 1),
          (4,  4,  2, 'sending',   40, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'an import found that the service does not have it', 2, NULL, 1000, 1002, 1, 1),
          (5,  5,  2, 'accepted',  50, 'Moss Arcade', 'Paper Kites', 'Moss Arcade', 'Paper Kites',
               NULL, NULL, 1, NULL, 1000, 1002, 1, 1),
          (6,  6,  2, 'accepted',  60, 'Moss Arcade', 'Paper Kites', 'Moss Arcade', 'Paper Kites',
               NULL, 'an import brought it back from the service', 1, NULL, 1000, 1002, 1, 1),
          (7,  7,  2, 'accepted',  70, 'Moss Arcade', 'Paper Kites', 'Moss Arcade', 'Paper Kites',
               NULL, 'the service had it already when the library was restored', 0, NULL,
               1000, 1002, 1, NULL),
          (8,  8,  2, 'accepted',  80, 'Moss Arcade', 'Paper Kites', 'Moss Arcade', 'Paper Kites',
               NULL, 'an import brought it back from the service', 1, NULL, 1000, 1002, 1, 1),
          (9,  9,  2, 'withdrawn', 90, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'the account already has this play from another player', 0, NULL,
               1000, 1002, 1, NULL),
          (10, 10, 2, 'withdrawn', 100, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'the account already has this play from another player', 0, NULL,
               1000, 1002, 1, NULL),
          (11, 11, 2, 'withdrawn', 100, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'the account already has this play from another player', 0, NULL,
               1000, 1002, 1, NULL),
          (12, 12, 2, 'withdrawn', 110, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'the account already has this play from another player', 0, NULL,
               1000, 1002, 1, NULL),
          (13, 13, 2, 'withdrawn', 130, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'its play is no longer derived from this listen', 0, NULL, 1000, 1002, 1, NULL),
          (14, 14, 2, 'withdrawn', 140, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'its play is excluded', 0, NULL, 1000, 1002, 1, NULL),
          (15, 15, 2, 'unknown',   150, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'an import found that the service does not have it', 1, NULL, 1000, 1002, 1, 1),
          (16, 16, 2, 'unknown',   160, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'the server stopped while it was being sent', 1, NULL, 1000, 1002, 1, 1),
          (17, 17, 2, 'unknown',   170, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'the library was restored before it was sent again', 1, NULL, 1000, 1002, 1, 1),
          (18, 18, 2, 'unknown',   180, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'it was not sent again: its play is excluded', 1, NULL, 1000, 1002, 1, 1),
          (19, 19, 2, 'unknown',   190, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'network timeout', 1, NULL, 1000, 1002, 1, 1),
          (20, 20, 2, 'refused',   200, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'Invalid API key', 1, NULL, 1000, 1002, 1, 1),
          (21, 1,  3, 'ignored',   60, 'Moss Arcade', 'Paper Kites', NULL, NULL, 1,
               'Artist was ignored', 1, NULL, 1000, 1002, 1, 1),
          (22, 21, 2, 'withdrawn', 210, 'Moss Arcade', 'Paper Kites', NULL, NULL, NULL,
               'the account already has this play from another player', 0, NULL,
               1000, 1002, 1, NULL);
        "#,
    )?;

    let legacy_cols = "SELECT id, observation_id, endpoint_id, state, sent_at_s, artist, title,
                              album, album_artist, track_number, duration_ms, accepted_artist,
                              accepted_title, ignored_code, detail, attempts, next_attempt_at_ms,
                              created_at_ms, updated_at_ms, rev, sent_by_server_id
                       FROM history_delivery ORDER BY id";
    let before = query_rows(&conn, legacy_cols)?;
    assert_eq!(before.len(), 22);

    // Run v1 -> v2 migration.
    assert_eq!(
        migrate::run(&mut conn, &LIBRARY[..2], &SystemClock)?,
        Migrated {
            applied: 1,
            version: 2,
        }
    );
    // Re-running is a no-op.
    assert_eq!(
        migrate::run(&mut conn, &LIBRARY[..2], &SystemClock)?,
        Migrated {
            applied: 0,
            version: 2,
        }
    );
    assert!(conn.query_row("PRAGMA foreign_keys", [], scalar::<bool>)?);
    assert!(query_rows(&conn, "PRAGMA foreign_key_check")?.is_empty());
    assert_eq!(
        query_rows(&conn, "PRAGMA integrity_check")?,
        [[Value::from("ok".to_owned())]]
    );

    // Zero legacy columns changed, zero states changed, zero new sends created.
    assert_eq!(query_rows(&conn, legacy_cols)?, before);

    // Verify exact reason_code, scrobble_observation_id, and send_revision backfill.
    let migrated_cols = query_rows(
        &conn,
        "SELECT id, reason_code, scrobble_observation_id, send_revision
         FROM history_delivery ORDER BY id",
    )?;
    let expected: [(i64, Option<&str>, Option<i64>); 22] = [
        (1, None, None),
        (2, None, None),
        (3, None, None),
        (4, Some("send_again"), None),
        (5, Some("service_accepted"), None),
        (6, Some("echo_imported"), Some(101)),
        (7, Some("restored"), Some(102)),
        (8, Some("echo_imported"), None), // ambiguous duplicate second
        (9, Some("already_scrobbled"), Some(105)),
        (10, Some("already_scrobbled"), None), // competed for by 10 & 11
        (11, Some("already_scrobbled"), None), // competed for by 10 & 11
        (12, Some("already_scrobbled"), None), // obs 107 is on is_ours=1 play
        (13, Some("superseded"), None),
        (14, Some("ineligible"), None),
        (15, Some("send_again"), None),
        (16, Some("abandoned"), None),
        (17, Some("restored_unmarked"), None),
        (18, Some("resend_blocked"), None),
        (19, Some("unanswered"), None),
        (20, None, None),
        (21, None, None),
        (22, Some("already_scrobbled"), None), // obs 109 is excluded
    ];
    for (row, (id, code, scrobble)) in migrated_cols.iter().zip(expected) {
        let want = vec![
            Value::Integer(id),
            code.map_or(Value::Null, |c| Value::Text(c.to_owned())),
            scrobble.map_or(Value::Null, Value::Integer),
            Value::Null,
        ];
        assert_eq!(row, &want, "row id={id}");
    }

    // Triggers reject pairing to a non-scrobble_import observation or wrong endpoint.
    let wrong_kind = conn
        .execute(
            "UPDATE history_delivery SET scrobble_observation_id = 1 WHERE id = 8",
            [],
        )
        .unwrap_err();
    assert_sqlite_err(
        wrong_kind,
        ffi::SQLITE_CONSTRAINT_TRIGGER,
        "scrobble_import",
    );

    let wrong_endpoint = conn
        .execute(
            "UPDATE history_delivery SET scrobble_observation_id = 108 WHERE id = 8",
            [],
        )
        .unwrap_err();
    assert_sqlite_err(
        wrong_endpoint,
        ffi::SQLITE_CONSTRAINT_TRIGGER,
        "same endpoint",
    );

    let move_endpoint = conn
        .execute(
            "UPDATE history_delivery SET endpoint_id = 3 WHERE id = 6",
            [],
        )
        .unwrap_err();
    assert_sqlite_err(
        move_endpoint,
        ffi::SQLITE_CONSTRAINT_TRIGGER,
        "same endpoint",
    );

    let insert_wrong_kind = conn
        .execute(
            "INSERT INTO history_delivery (
               observation_id, endpoint_id, state, sent_at_s, artist, title,
               reason_code, scrobble_observation_id, created_at_ms, updated_at_ms, rev
             ) VALUES (2, 3, 'withdrawn', 60, 'Moss Arcade', 'Paper Kites',
                       'already_scrobbled', 1, 1000, 1000, 2)",
            [],
        )
        .unwrap_err();
    assert_sqlite_err(
        insert_wrong_kind,
        ffi::SQLITE_CONSTRAINT_TRIGGER,
        "scrobble_import",
    );

    // Unique partial index prevents reusing a paired scrobble_observation_id.
    let duplicate_pair = conn
        .execute(
            "UPDATE history_delivery SET scrobble_observation_id = 101 WHERE id = 8",
            [],
        )
        .unwrap_err();
    assert_eq!(
        duplicate_pair.sqlite_extended_error_code(),
        Some(ffi::SQLITE_CONSTRAINT_UNIQUE)
    );

    // CHECK constraints reject mismatched (state, reason_code), non-positive
    // send_revision, and pairing on ineligible/pending or NULL-reason withdrawn rows.
    for bad_sql in [
        "UPDATE history_delivery SET reason_code = 'bogus' WHERE id = 1",
        "UPDATE history_delivery SET reason_code = 'already_scrobbled' WHERE id = 1",
        "UPDATE history_delivery SET scrobble_observation_id = 103 WHERE id = 1",
        "UPDATE history_delivery SET scrobble_observation_id = 103 WHERE id = 14",
        "UPDATE history_delivery SET reason_code = NULL, scrobble_observation_id = 103 \
         WHERE id = 14",
        "INSERT INTO history_delivery (
           observation_id, endpoint_id, state, sent_at_s, artist, title,
           reason_code, scrobble_observation_id, created_at_ms, updated_at_ms, rev
         ) VALUES (2, 2, 'withdrawn', 60, 'Moss Arcade', 'Paper Kites',
                   NULL, 103, 1000, 1000, 2)",
        "UPDATE history_delivery SET send_revision = 0 WHERE id = 3",
    ] {
        let err = conn.execute(bad_sql, []).unwrap_err();
        assert_eq!(
            err.sqlite_extended_error_code(),
            Some(ffi::SQLITE_CONSTRAINT_CHECK),
            "{bad_sql}: {err}"
        );
    }

    Ok(())
}
