use rusqlite::{ffi, types::Value};

use super::*;
use crate::sql_row::{RowCursor, scalar};

const ALREADY: &str = "the account already has this play from another player";

fn library() -> Connection {
    let mut db = Connection::open_in_memory().unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    run(&mut db, &LIBRARY[..1], &FixedClock::at(10)).unwrap();
    db.execute_batch(
        "INSERT INTO server (id, public_uuid, name, created_at_ms, rev)
           VALUES (1, randomblob(16), 'Hub', 10, 1);
         INSERT INTO source (id, public_uuid, kind, name, server_id, created_at_ms, rev, role)
           VALUES (1, randomblob(16), 'master', 'Music', 1, 10, 1, 'root');
         INSERT INTO source_item
           (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
           VALUES (1, randomblob(16), 1, 'file', 'blue.flac', 10, 1);
         INSERT INTO listener (id, public_uuid, name, rev) VALUES (1, randomblob(16), 'Me', 1);
         INSERT INTO history_endpoint (id, public_uuid, kind, name, rev, server_id, player_uuid)
           VALUES (1, randomblob(16), 'player', 'Desk', 1, 1, randomblob(16));
         INSERT INTO history_endpoint (id, public_uuid, kind, name, rev) VALUES
           (2, randomblob(16), 'service', 'First account', 1),
           (3, randomblob(16), 'service', 'Second account', 1),
           (4, randomblob(16), 'manual', 'Corrections', 1);
         INSERT INTO library_revision (rev, committed_at_ms, method) VALUES (5, 100, 'test');",
    )
    .unwrap();
    db
}

fn capture(db: &Connection, id: i64, second: i64) {
    db.execute(
        "INSERT INTO history_observation
           (id, public_uuid, endpoint_id, external_key, kind, listener_id, captured_at_ms,
            received_at_ms, zone_basis, played_at_ms, ingested_at_revision, record_version,
            record, rev, source_item_id)
         VALUES (?1, randomblob(16), 1, randomblob(16), 'capture', 1, 10, 11, 'none',
                 ?2 * 1000, 1, 1, '{}', 1, 1)",
        (id, second),
    )
    .unwrap();
}

fn delivery(db: &Connection, id: i64, state: &str, second: i64) {
    capture(db, id, second);
    db.execute(
        "INSERT INTO history_delivery
           (id, observation_id, endpoint_id, state, sent_at_s, artist, title, detail,
            accepted_artist, accepted_title, attempts, created_at_ms, updated_at_ms, rev)
         VALUES (?1, ?1, 2, ?2, ?3, 'North Window', 'Blue Glass',
                 CASE WHEN ?2 = 'withdrawn' THEN ?4 END,
                 CASE WHEN ?2 = 'accepted' THEN 'South Window' END,
                 CASE WHEN ?2 = 'accepted' THEN 'Green Glass' END, 2, 101, 102, 5)",
        (id, state, second, ALREADY),
    )
    .unwrap();
}

fn import(db: &Connection, id: i64, at_ms: i64, revision: i64, artist: &str, title: &str) {
    let record = serde_json::json!({"playedAtMs": at_ms, "artist": artist, "title": title});
    db.execute(
        "INSERT INTO history_observation
           (id, public_uuid, endpoint_id, external_key, kind, listener_id, captured_at_ms,
            received_at_ms, zone_basis, played_at_ms, ingested_at_revision, record_version,
            record, rev)
         VALUES (?1, randomblob(16), 2, randomblob(16), 'scrobble_import', 1,
                 100 + ?3, 100 + ?3, 'none',
                 ?2, ?3, 1, ?4, ?3)",
        (id, at_ms, revision, record.to_string()),
    )
    .unwrap();
}

fn correction(db: &Connection, id: i64, verb: &str, target: i64) {
    let record = match verb {
        "exclude" => serde_json::json!({"type": verb, "reason": "shifted_read"}),
        "revoke" => serde_json::json!({
            "type": verb, "targetObservationId": format!("observation_{target:032x}")
        }),
        _ => panic!("unexpected verb"),
    };
    db.execute(
        "INSERT INTO history_observation
           (id, public_uuid, endpoint_id, external_key, kind, listener_id, captured_at_ms,
            received_at_ms, zone_basis, ingested_at_revision, record_version, record, rev)
         VALUES (?1, ?2, 4, ?2, 'adjustment', 1, 110, 110, 'none', 10, 1, ?3, 10)",
        (id, i128::from(id).to_be_bytes(), record.to_string()),
    )
    .unwrap();
    db.execute(
        "INSERT INTO history_adjustment (observation_id, verb, rev) VALUES (?1, ?2, 10)",
        (id, verb),
    )
    .unwrap();
    db.execute(
        "INSERT INTO history_adjustment_target (adjustment_id, target_observation_id, rev)
         VALUES (?1, ?2, 10)",
        (id, target),
    )
    .unwrap();
}

fn links(db: &Connection) -> Vec<Option<i64>> {
    db.prepare("SELECT scrobble_observation_id FROM history_delivery ORDER BY id")
        .unwrap()
        .query_map([], scalar)
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn old_rows(db: &Connection, table: &str) -> Vec<Vec<Value>> {
    let mut stmt = db
        .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
        .unwrap();
    let columns = stmt.column_count();
    let old = stmt
        .column_index("scrobble_observation_id")
        .unwrap_or(columns);
    stmt.query_map([], |row| {
        let mut cursor = RowCursor::new(row, columns)?;
        (0..old).map(|_| cursor.next_col()).collect()
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

#[test]
fn only_links_change_once() {
    let mut db = library();
    delivery(&db, 1, "withdrawn", 10);
    delivery(&db, 2, "withdrawn", 20);
    delivery(&db, 3, "sending", 30);
    delivery(&db, 4, "accepted", 40);
    delivery(&db, 5, "accepted", 50);
    // Even different titles leave a shared second unpaired during upgrade.
    delivery(&db, 6, "unknown", 40);
    delivery(&db, 7, "accepted", 70);
    delivery(&db, 8, "unknown", 80);
    db.execute(
        "UPDATE history_delivery SET title = 'Sea Fire' WHERE id = 6",
        [],
    )
    .unwrap();
    import(&db, 11, 9_000, 5, "North Window", "Blue Glass");
    import(&db, 12, 21_999, 4, "North Window", "Blue Glass");
    import(&db, 13, 30_000, 6, "NORTH WINDOW", "Blue Glass");
    import(&db, 14, 40_000, 6, "South Window", "Green Glass");
    import(&db, 15, 50_000, 6, "North Window", "Blue Glass");
    import(&db, 16, 40_000, 6, "North Window", "Sea Fire");
    // Later evidence cannot have caused the withdrawal, even at its exact second.
    import(&db, 17, 10_000, 6, "North Window", "Blue Glass");
    import(&db, 18, 70_000, 6, "South Window", "Green Glass");
    import(&db, 19, 80_000, 6, "North Window", "Blue Glass");
    let before = [
        "history_delivery",
        "history_observation",
        "library_revision",
    ]
    .map(|table| (table, old_rows(&db, table)));
    let expected = [
        Some(11),
        Some(12),
        Some(13),
        None,
        Some(15),
        None,
        Some(18),
        Some(19),
    ];
    for applied in [1, 0] {
        let result = run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
        assert_eq!(
            result,
            Migrated {
                applied,
                version: 2
            }
        );
        assert_eq!(links(&db), expected);
        assert_eq!(
            recorded(&db).unwrap()[1].checksum,
            PAIR_SCROBBLES.checksum()
        );
        for (table, rows) in &before {
            assert_eq!(&old_rows(&db, table), rows, "{table}");
        }
    }
}

#[test]
fn backfill_leaves_previously_excluded_and_contested_imports_unpaired() {
    let mut db = library();
    delivery(&db, 1, "unknown", 10);
    delivery(&db, 2, "withdrawn", 20);
    delivery(&db, 3, "accepted", 30);
    delivery(&db, 4, "sending", 40);
    for (id, ms, rev) in [
        (11, 10_000, 6),
        (12, 20_000, 4),
        (13, 30_000, 6),
        (14, 40_000, 6),
    ] {
        import(&db, id, ms, rev, "North Window", "Blue Glass");
        correction(&db, id + 10, "exclude", id);
    }
    // Neither removing a phantom nor revoking an exclusion makes a
    // contested or previously excluded import certain during upgrade.
    import(&db, 15, 10_000, 6, "North Window", "Blue Glass");
    correction(&db, 31, "revoke", 23);
    correction(&db, 32, "revoke", 24);
    correction(&db, 33, "revoke", 32);
    run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
    assert_eq!(links(&db), [None; 4]);
}

#[test]
fn stricter_name_check_cannot_create_a_unique_match() {
    let mut db = library();
    delivery(&db, 1, "unknown", 10);
    delivery(&db, 2, "unknown", 20);
    delivery(&db, 3, "unknown", 30);
    delivery(&db, 4, "unknown", 30);
    db.execute(
        "UPDATE history_delivery SET title='Blue Glass +' WHERE id=4",
        [],
    )
    .unwrap();
    import(&db, 11, 10_000, 6, "North Window", "Blue Glass +");
    import(&db, 12, 20_000, 6, "North Window", "Blue Glass +");
    import(&db, 13, 20_000, 6, "North Window", "Blue Glass");
    import(&db, 14, 30_000, 6, "North Window", "Blue Glass");
    run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
    assert_eq!(links(&db), [None; 4]);
}

#[test]
fn interrupted_restore_leaves_new_evidence_for_the_held_account() {
    for (endpoint, rev, first) in [(2, 7, None), (2, 8, Some(7)), (3, 7, None)] {
        let mut db = library();
        let account = crate::Id::from_bytes([0xab; 16]);
        db.execute(
            "INSERT INTO source(id,public_uuid,role,kind,name,created_at_ms,rev)
             VALUES (2,randomblob(16),'items','lastfm','Account',10,5)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO service_account VALUES (1,?1,'lastfm','Account',1,?2,2,10,5)",
            (account.as_bytes(), endpoint),
        )
        .unwrap();
        let mut hold = serde_json::json!({"takenAtMs": 100, "sinceMs": 200});
        if let Some(first) = first {
            hold["firstRevision"] = first.into();
        }
        db.execute(
            "INSERT INTO library_setting(key,value_json,rev) VALUES (?1,?2,?3)",
            (
                format!("scrobbling.held_until_import.{account}"),
                hold.to_string(),
                rev,
            ),
        )
        .unwrap();
        delivery(&db, 1, "unknown", 10);
        delivery(&db, 2, "pending", 10);
        delivery(&db, 3, "accepted", 20);
        // The incomplete read brought back a new match at 10 and
        // another track beside the pre-backup match at 20.
        import(&db, 11, 10_000, 8, "North Window", "Blue Glass");
        import(&db, 12, 20_000, 6, "South Window", "Green Glass");
        import(&db, 13, 20_000, 8, "South Window", "Red Glass");
        run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
        assert_eq!(
            links(&db),
            [
                (endpoint != 2).then_some(11),
                None,
                (endpoint == 2).then_some(12)
            ],
            "endpoint {endpoint}, revision {rev}"
        );
    }
}

#[test]
fn legacy_sends_require_evidence_newer_than_the_dispatch_bound() {
    let mut db = library();
    for (id, state) in [(1, "unknown"), (2, "accepted"), (3, "sending")] {
        delivery(&db, id, state, id * 10);
        import(&db, id + 10, id * 10_000, 4, "North Window", "Blue Glass");
        import(&db, id + 20, id * 10_000, 5, "North Window", "Blue Glass");
    }
    // A restore decision used an existing import. A later twin cannot have caused it.
    delivery(&db, 4, "accepted", 40);
    db.execute(
        "UPDATE history_delivery SET attempts = 0,
           detail = 'the service had it already when the library was restored' WHERE id = 4",
        [],
    )
    .unwrap();
    import(&db, 14, 40_000, 2, "South Window", "Green Glass");
    import(&db, 15, 40_000, 6, "South Window", "Green Glass");
    run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
    assert_eq!(links(&db), [None, None, None, Some(14)]);
}

#[test]
fn import_confirmed_acceptances_use_only_evidence_present_at_confirmation() {
    let mut db = library();
    for id in 1..=4 {
        delivery(&db, id, "accepted", id * 10);
        let detail = if id <= 2 {
            "an import brought it back from the service"
        } else {
            "the service had it already when the library was restored"
        };
        db.execute(
            "UPDATE history_delivery SET detail = ?1 WHERE id = ?2",
            (detail, id),
        )
        .unwrap();
        let at = id * 10_000;
        import(&db, 10 + id, at, 4, "South Window", "Green Glass");
        if id % 2 == 0 {
            import(&db, 20 + id, at, 3, "South Window", "Green Glass");
        }
        import(&db, 30 + id, at, 6, "South Window", "Green Glass");
    }
    run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
    assert_eq!(links(&db), [Some(11), None, Some(13), None]);
    let bounds: i64 = db
        .query_row(
            "SELECT count(send_revision) FROM history_delivery",
            [],
            scalar,
        )
        .unwrap();
    assert_eq!(bounds, 0);
}

#[test]
fn only_sends_that_can_still_claim_echoes_need_a_legacy_bound() {
    let mut db = library();
    for (id, state) in [
        (1, "pending"),
        (2, "pending"),
        (3, "withdrawn"),
        (4, "refused"),
        (5, "sending"),
        (6, "unknown"),
        (7, "accepted"),
        (8, "accepted"),
    ] {
        delivery(&db, id, state, 10);
    }
    db.execute_batch(
        "UPDATE history_delivery SET rev = id + 10;
         UPDATE history_delivery SET attempts = 0 WHERE id IN (1, 5, 6, 7, 8);
         UPDATE history_delivery SET
           detail = 'the service had it already when the library was restored' WHERE id = 8;",
    )
    .unwrap();
    let before = old_rows(&db, "history_delivery");
    run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
    let revisions = db
        .prepare("SELECT send_revision FROM history_delivery ORDER BY id")
        .unwrap()
        .query_map([], scalar::<Option<i64>>)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        revisions,
        [None, None, None, None, Some(15), Some(16), Some(17), None]
    );
    assert_eq!(old_rows(&db, "history_delivery"), before);
}

#[test]
fn ambiguous_pairs_stay_unclaimed_in_both_directions() {
    let mut db = library();
    // A withdrawal could claim either import, one of which could also be an echo.
    delivery(&db, 1, "withdrawn", 10);
    delivery(&db, 2, "sending", 11);
    import(&db, 11, 9_000, 4, "North Window", "Blue Glass");
    db.execute("UPDATE history_delivery SET rev = 3 WHERE id = 2", [])
        .unwrap();
    import(&db, 12, 11_000, 4, "North Window", "Blue Glass");
    // Each spelling of the accepted delivery has a distinct possible echo.
    delivery(&db, 3, "accepted", 30);
    import(&db, 13, 30_000, 6, "North Window", "Blue Glass");
    import(&db, 14, 30_000, 6, "South Window", "Green Glass");
    // One import could answer either delivery, even if derivation joined it to one.
    delivery(&db, 4, "unknown", 40);
    delivery(&db, 5, "accepted", 40);
    import(&db, 15, 40_000, 6, "North Window", "Blue Glass");
    // Excluding a listen does not exclude its import.
    delivery(&db, 6, "unknown", 50);
    import(&db, 16, 50_000, 6, "North Window", "Blue Glass");
    correction(&db, 21, "exclude", 6);
    db.execute_batch(
        "INSERT INTO play_event
           (id, public_uuid, listener_id, event_at_ms, time_anchor, clock_basis, zone_basis,
            calendar_basis, evidence_class, outcome, counts, count_basis, play_rule_version,
            grouper_version, is_ours, rev)
         VALUES (1, randomblob(16), 1, 40000, 'start', 'source_utc', 'none', 'none',
                 'observed', 'listened', 1, 'source_verdict', 1, 1, 1, 5),
                (2, randomblob(16), 1, 50000, 'start', 'source_utc', 'none', 'none',
                 'observed', 'listened', 1, 'source_verdict', 1, 1, 1, 10);
         UPDATE play_event SET excluded = 1 WHERE id = 2;
         INSERT INTO play_event_observation (play_event_id, observation_id, role, joined_by, rev)
         VALUES (1, 4, 'primary', NULL, 5), (1, 15, 'corroborating', 'echo', 5),
                (2, 6, 'primary', NULL, 10), (2, 16, 'corroborating', 'echo', 10);",
    )
    .unwrap();
    let before = old_rows(&db, "play_event_observation");
    run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
    assert_eq!(links(&db), [None, None, None, None, None, Some(16)]);
    assert_eq!(old_rows(&db, "play_event_observation"), before);
}

#[test]
fn unrelated_evidence_stays_unclaimed() {
    let mut db = library();
    delivery(&db, 1, "withdrawn", 10);
    delivery(&db, 2, "withdrawn", 20);
    delivery(&db, 3, "sending", 30);
    delivery(&db, 4, "pending", 40);
    delivery(&db, 5, "accepted", 50);
    delivery(&db, 6, "unknown", 60);
    db.execute_batch(
        "UPDATE history_delivery SET detail = 'superseded' WHERE id = 1;
         UPDATE history_delivery SET endpoint_id = 3 WHERE id = 6;",
    )
    .unwrap();
    for (id, ms) in [
        (11, 10_000),
        (12, 22_000),
        (13, 30_001),
        (14, 40_000),
        (16, 60_000),
    ] {
        import(&db, id, ms, 3, "North Window", "Blue Glass");
    }
    import(&db, 15, 50_000, 3, "North Window", "Green Glass");
    run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
    assert_eq!(links(&db), [None; 6]);
}

#[test]
fn link_requires_a_unique_scrobble_of_the_destination() {
    let mut db = library();
    capture(&db, 1, 10);
    delivery(&db, 2, "pending", 20);
    import(&db, 11, 10_000, 5, "North Window", "Blue Glass");
    run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap();
    let fk = "SELECT count(*) FROM pragma_foreign_key_list('history_delivery')
              WHERE [from] = 'scrobble_observation_id'
              AND [table] = 'history_observation' AND [to] = 'id'";
    assert_eq!(db.query_row(fk, [], scalar::<i64>).unwrap(), 1);
    let insert = "INSERT INTO history_delivery
                    (observation_id, endpoint_id, state, sent_at_s, artist, title, created_at_ms,
                     updated_at_ms, rev, scrobble_observation_id)
                  VALUES (1, ?1, 'withdrawn', 10, 'North Window', 'Blue Glass', 1, 2, 5, ?2)";
    for args in [(1, 1), (3, 11), (3, 99)] {
        let err = db.execute(insert, args).unwrap_err();
        assert_eq!(
            err.sqlite_extended_error_code(),
            Some(ffi::SQLITE_CONSTRAINT_TRIGGER)
        );
    }
    db.execute(insert, (2, 11)).unwrap();
    for change in [
        "endpoint_id = 3",
        "scrobble_observation_id = 1",
        "endpoint_id = 1, scrobble_observation_id = 1",
    ] {
        let err = db
            .execute(
                &format!("UPDATE history_delivery SET {change} WHERE observation_id = 1"),
                [],
            )
            .unwrap_err();
        assert_eq!(
            err.sqlite_extended_error_code(),
            Some(ffi::SQLITE_CONSTRAINT_TRIGGER)
        );
    }
    let err = db
        .execute(
            "UPDATE history_delivery SET scrobble_observation_id = 11 WHERE id = 2",
            [],
        )
        .unwrap_err();
    assert_eq!(
        err.sqlite_extended_error_code(),
        Some(ffi::SQLITE_CONSTRAINT_UNIQUE)
    );
    assert_eq!(links(&db), [None, Some(11)]);
}

#[test]
fn migration_functions_leave_the_connection_after_success_or_failure() {
    let db = library();
    for sql in ["SELECT 1", "SELECT missing_column"] {
        assert_eq!(pair_scrobbles(&db, sql).is_ok(), sql == "SELECT 1");
        for call in [
            "first_hold_revision('{}')",
            "scrobble_matches('{}','a','b')",
        ] {
            let result = db.prepare(&format!("SELECT {call}"));
            assert!(result.is_err(), "still registered: {call}");
        }
    }
}

#[test]
fn failed_ledger_write_rolls_back_schema_and_links() {
    let mut db = library();
    delivery(&db, 1, "unknown", 10);
    import(&db, 11, 10_000, 6, "North Window", "Blue Glass");
    let before = old_rows(&db, "history_delivery");
    db.execute_batch(
        "CREATE TRIGGER stop_after_pairing BEFORE INSERT ON schema_migration
         WHEN EXISTS (SELECT 1 FROM history_delivery WHERE scrobble_observation_id = 11)
         BEGIN SELECT RAISE(ABORT, 'paired before ledger'); END;",
    )
    .unwrap();
    let err = run(&mut db, &LIBRARY[..2], &FixedClock::at(20)).unwrap_err();
    assert!(matches!(err, Error::MigrationFailed { version: 2, .. }));
    assert!(err.to_string().contains("paired before ledger"), "{err}");
    assert!(
        db.query_row("PRAGMA foreign_keys", [], scalar::<bool>)
            .unwrap()
    );
    assert_eq!(verify(&db, &LIBRARY[..1]).unwrap().version, 1);
    assert!(
        db.prepare("SELECT scrobble_observation_id FROM history_delivery")
            .is_err()
    );
    assert_eq!(old_rows(&db, "history_delivery"), before);
    db.execute_batch("DROP TRIGGER stop_after_pairing").unwrap();
    run(&mut db, &LIBRARY[..2], &FixedClock::at(30)).unwrap();
    assert_eq!(links(&db), [Some(11)]);
}
