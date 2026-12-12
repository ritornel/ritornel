#![allow(clippy::expect_used)]

use std::error::Error;

use ritornel_store::SystemClock;
use ritornel_store::migrate::{self, LIBRARY, Migrated, Migration};
use ritornel_store::rusqlite::{self, Connection, ffi, types::Value};
use ritornel_store::sql_row::{RowCursor, scalar};

const INITIAL: Migration = *LIBRARY.first().expect("initial library migration");
const REBUILD: Migration = Migration {
    version: 2,
    name: "0002_rebuild_history_observation",
    execute: None,
    sql: include_str!("fixtures/rebuild_history_observation.sql"),
};

const INSERT_OBSERVATION: &str = "INSERT INTO history_observation (
    public_uuid, endpoint_id, external_key, kind, listener_id, captured_at_ms, received_at_ms,
    zone_basis, ingested_at_revision, record_version, record, rev, device_read_id, device_object_id
) VALUES (randomblob(16), coalesce((SELECT endpoint_id FROM device_read WHERE id = ?2), 4),
          randomblob(16), ?1, 1, 21000, 21001, 'none', 5, 1, '{}', 5, ?2, ?3)";

fn rows(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Vec<Value>>> {
    let mut stmt = conn.prepare(sql)?;
    let columns = stmt.column_count();
    stmt.query_map([], |row| {
        let mut cursor = RowCursor::new(row, columns)?;
        (0..columns).map(|_| cursor.next_col()).collect()
    })?
    .collect()
}

fn assert_trigger(error: rusqlite::Error, message: &str) {
    assert!(
        matches!(&error, rusqlite::Error::SqliteFailure(code, Some(reason))
            if code.extended_code == ffi::SQLITE_CONSTRAINT_TRIGGER && reason.contains(message)),
        "expected trigger failure containing {message:?}, got {error}"
    );
}

#[test]
fn rebuild_preserves_library_observations() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("library.db");
    let mut conn = Connection::open(&path)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    migrate::run(&mut conn, &[INITIAL], &SystemClock)?;
    conn.execute_batch(include_str!("fixtures/history_before_rebuild.sql"))?;

    let inbound = "SELECT DISTINCT s.name FROM sqlite_master AS s,
                   pragma_foreign_key_list(s.name) AS f
                   WHERE s.type = 'table' AND f.[table] = 'history_observation'
                   ORDER BY s.name";
    let children = conn
        .prepare(inbound)?
        .query_map([], scalar::<String>)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut contents = Vec::new();
    for table in std::iter::once("history_observation").chain(children.iter().map(String::as_str)) {
        let select = format!("SELECT * FROM {table} ORDER BY rowid");
        let before = rows(&conn, &select)?;
        assert!(!before.is_empty(), "missing fixture for {table}");
        contents.push((select, before));
    }
    // This includes the inbound FK declarations, implicit UNIQUE indexes, partial indexes,
    // and trigger bodies. Only the rebuilt table's own definition may differ.
    let objects = "SELECT type, name, tbl_name, sql FROM sqlite_master
                   WHERE name <> 'history_observation' ORDER BY type, name";
    let definitions = rows(&conn, objects)?;
    let new_kind = ("test_import", None::<i64>, None::<i64>);
    assert_eq!(
        conn.execute(INSERT_OBSERVATION, new_kind)
            .expect_err("v1 rejects test_import")
            .sqlite_extended_error_code(),
        Some(ffi::SQLITE_CONSTRAINT_CHECK)
    );
    assert!(!conn.query_row("PRAGMA legacy_alter_table", [], scalar::<bool>)?);
    assert_eq!(
        migrate::run(&mut conn, &[INITIAL, REBUILD], &SystemClock)?,
        Migrated {
            applied: 1,
            version: 2
        }
    );
    assert!(conn.query_row("PRAGMA foreign_keys", [], scalar::<bool>)?);
    drop(conn);

    let conn = Connection::open(path)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    assert_eq!(migrate::verify(&conn, &[INITIAL, REBUILD])?.version, 2);
    assert!(rows(&conn, "PRAGMA foreign_key_check")?.is_empty());
    assert_eq!(
        rows(&conn, "PRAGMA integrity_check")?,
        [[Value::from("ok".to_owned())]]
    );
    for (select, before) in contents {
        assert_eq!(rows(&conn, &select)?, before, "{select}");
    }
    assert_eq!(rows(&conn, objects)?, definitions);
    assert_eq!(conn.execute(INSERT_OBSERVATION, new_kind)?, 1);

    for (sql, message) in [
        (
            "UPDATE history_observation SET rev = 6 WHERE id = 21",
            "record an adjustment instead",
        ),
        (
            "DELETE FROM history_observation WHERE id = 21",
            "history_observation is immutable",
        ),
        (
            "INSERT INTO history_adjustment (observation_id, verb, rev) VALUES (21, 'exclude', 6)",
            "history_adjustment holds the detail of an adjustment",
        ),
        (
            "INSERT INTO import_run_stream (run_id, observation_id, rev) VALUES (16, 34, 6)",
            "import_run_stream holds streams",
        ),
        (
            "UPDATE device SET endpoint_id = 5 WHERE id = 17",
            "a device endpoint cannot change",
        ),
        (
            "DELETE FROM device WHERE id = 17",
            "a device endpoint cannot change",
        ),
    ] {
        assert_trigger(conn.execute(sql, []).expect_err(sql), message);
    }
    for (kind, read_id, object_id, message) in [
        ("device_log", 18, None, "a matching device_read"),
        (
            "device_counter",
            18,
            Some(99),
            "a counter play is of its device_object",
        ),
        (
            "device_log",
            19,
            Some(99),
            "a device_log play with a device_object",
        ),
    ] {
        assert_trigger(
            conn.execute(INSERT_OBSERVATION, (kind, read_id, object_id))
                .expect_err(kind),
            message,
        );
    }
    Ok(())
}
