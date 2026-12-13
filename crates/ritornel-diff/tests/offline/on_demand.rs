use super::{Restore, hashes, output};
use ritornel_contract::PermissionSet;
use ritornel_store::{Id, jobs::RECEIPT_LIFE_MS};
use rusqlite::Connection;
use serde_json::Value;
use std::{fs, process::Command};

const ISSUED: i64 = 200;

fn fixture() -> Restore {
    let r = Restore::new();
    for dir in [&r.source, &r.restored] {
        let db = Connection::open(dir.join("server.db")).unwrap();
        let insert = "INSERT INTO session (public_uuid,actor_kind,label,is_local_owner,role,
            permissions_json,secret_token_hash,created_at_ms)
            VALUES(randomblob(16),'person','local owner',1,'owner',?1,randomblob(32),?2)";
        // Both snapshots share the original credential.
        db.execute_batch(
            "INSERT INTO session (public_uuid,actor_kind,label,is_local_owner,role,
                secret_token_hash,created_at_ms)
             VALUES(zeroblob(16),'person','local owner',1,'owner',zeroblob(32),1)",
        )
        .unwrap();
        if dir == &r.source {
            db.execute_batch(
                r#"INSERT INTO server_setting(key,value_json) VALUES
                ('lastfm.scrobbling_place','{}'),
                ('backup.last','{"path":"backup-1","at_ms":100,"reason":"on_demand"}')"#,
            )
            .unwrap();
        } else {
            db.execute(
                "DELETE FROM server_setting WHERE key='lastfm.scrobbling_place'",
                [],
            )
            .unwrap();
            db.execute("UPDATE session SET revoked_at_ms=?1", [ISSUED])
                .unwrap();
            db.execute(
                insert,
                (
                    serde_json::to_string(&PermissionSet::ALL.to_vec()).unwrap(),
                    ISSUED,
                ),
            )
            .unwrap();
        }
        let db = Connection::open(dir.join("library.db")).unwrap();
        db.execute_batch(
            "INSERT INTO library_meta (
            id,library_uuid,hub_epoch,rev,derived_schema_version,normalizer_version,created_at_ms)
            VALUES(1,zeroblob(16),1,7,1,1,10);
            INSERT INTO search_text(title) VALUES('Kites')",
        )
        .unwrap();
        if dir == &r.restored {
            db.execute_batch(
                "UPDATE library_meta SET rev=8;
                INSERT INTO library_revision(rev,method,committed_at_ms)
                VALUES(8,'history.deliver',200);
                UPDATE library_setting SET rev=8,value_json=json_set(value_json,'$.sinceMs',200)
                WHERE key GLOB 'scrobbling.held_until_import.*'",
            )
            .unwrap();
        }
    }
    r
}

fn run(r: &Restore, format: &str, clean: bool) -> String {
    output(
        Command::new(env!("CARGO_BIN_EXE_ritornel-diff"))
            .arg("on-demand")
            .arg("--source")
            .arg(&r.source)
            .arg("--restored")
            .arg(&r.restored)
            .args(["--format", format])
            .output()
            .unwrap(),
        clean,
    )
}

fn comparison<'a>(report: &'a Value, table: &str) -> &'a Value {
    report["comparisons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["table"] == table)
        .unwrap()
}

#[test]
fn first_backup_reports_allowed_rows_without_changing_inputs() {
    let r = fixture();
    let before = [hashes(&r.source), hashes(&r.restored)];
    let json: Value = serde_json::from_str(&run(&r, "json", true)).unwrap();
    assert_eq!(
        json["allowed"],
        serde_json::json!({
            "server.service_session": 1, "server.server_setting": 2, "server.session": 2,
            "library.library_setting": 2,
            "library.library_meta": 1, "library.library_revision": 1
        })
    );
    assert!(run(&r, "text", true).contains("server.session: 2 allowed row differences"));
    assert_eq!([hashes(&r.source), hashes(&r.restored)], before);
}

fn receipt(db: &Connection, id: u8, method: &str, result: &str, created: i64) {
    db.execute(
        "INSERT INTO command_receipt
         (id,command_uuid,request_fingerprint,method,result_json,created_at_ms)
         VALUES(?1,?2,zeroblob(32),?3,?4,?5)",
        (id, [id; 16], method, result, created),
    )
    .unwrap();
}

#[test]
fn only_missing_receipts_count_as_pruned() {
    let r = fixture();
    let source = Connection::open(r.source.join("server.db")).unwrap();
    let restored = Connection::open(r.restored.join("server.db")).unwrap();
    let expiry = ISSUED - RECEIPT_LIFE_MS;
    receipt(&source, 1, "scan.start", "null", expiry - 1);
    // Still valid at owner rotation, but expired by the end of a slow library open.
    receipt(&source, 2, "scan.start", "null", expiry + 30_000);
    for db in [&source, &restored] {
        receipt(db, 3, "scan.start", "null", expiry - 1);
    }
    let report = ritornel_diff::on_demand(&r.source, &r.restored).unwrap();
    assert!(report.clean(), "{report}");
    assert_eq!(report.allowed()["server.command_receipt"], 2);

    restored
        .execute("UPDATE command_receipt SET result_json='1'", [])
        .unwrap();
    let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
    let diff = comparison(&json, "server.command_receipt");
    assert_eq!(diff["mismatched_keys"], serde_json::json!([[3]]));
    assert!(json["allowed"].get("server.command_receipt").is_none());
}

#[test]
fn missing_receipts_must_expire_within_startup() {
    let r = fixture();
    let source = Connection::open(r.source.join("server.db")).unwrap();
    let cutoff = ISSUED + 5 * 60_000 - RECEIPT_LIFE_MS;
    receipt(&source, 1, "scan.start", "null", ISSUED - 100);
    receipt(&source, 2, "scan.start", "null", cutoff);
    receipt(&source, 3, "scan.start", "null", cutoff - 1);
    let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
    let diff = comparison(&json, "server.command_receipt");
    assert_eq!(diff["mismatched_keys"], serde_json::json!([[1], [2]]));
}

#[test]
fn protected_receipts_cannot_expire() {
    let r = fixture();
    let source = Connection::open(r.source.join("server.db")).unwrap();
    let restored = Connection::open(r.restored.join("server.db")).unwrap();
    let expired = ISSUED - RECEIPT_LIFE_MS - 1;
    receipt(&source, 1, "link.renew", "null", expired);
    let uuid = |id| Id::from_bytes([id; 16]).to_string();
    for (id, key, value) in [
        (
            2,
            "handoff.load.player".to_owned(),
            serde_json::to_string(&uuid(2)).unwrap(),
        ),
        (3, format!("move.{}", uuid(3)), "null".to_owned()),
        (
            4,
            format!("handoff.take.player.{}", uuid(4)),
            "null".to_owned(),
        ),
    ] {
        receipt(&source, id, "link.handoff.load", "null", expired);
        for db in [&source, &restored] {
            db.execute(
                "INSERT INTO server_setting(id,key,value_json) VALUES(?1,?2,?3)",
                (10 + id, &key, &value),
            )
            .unwrap();
        }
    }
    for (id, state) in [
        (5, "queued"),
        (6, "running"),
        (7, "canceling"),
        (8, "succeeded"),
    ] {
        let job = id + 10;
        receipt(&source, id, "scan.start", &uuid(job), expired);
        for db in [&source, &restored] {
            db.execute(
                "INSERT INTO job(public_uuid,kind,params_json,state,created_at_ms)
                 VALUES(?1,'scan','{}',?2,?3)",
                ([job; 16], state, expired),
            )
            .unwrap();
        }
    }
    let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
    let diff = comparison(&json, "server.command_receipt");
    assert_eq!(
        diff["mismatched_keys"],
        serde_json::json!([[1], [2], [3], [4], [5], [6], [7]])
    );
}

#[test]
fn no_accounts_requires_an_unchanged_library() {
    let r = fixture();
    Connection::open(r.source.join("library.db"))
        .unwrap()
        .execute_batch("DELETE FROM service_account; DELETE FROM library_setting")
        .unwrap();
    fs::copy(r.source.join("library.db"), r.restored.join("library.db")).unwrap();
    let json: Value = serde_json::from_str(&run(&r, "json", true)).unwrap();
    assert_eq!(json["allowed"].as_object().unwrap().len(), 3);
    Connection::open(r.restored.join("library.db"))
        .unwrap()
        .execute_batch("UPDATE library_meta SET rev=rev+1")
        .unwrap();
    let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
    assert_eq!(
        comparison(&json, "library.library_meta")["mismatched_keys"],
        serde_json::json!([[1]])
    );
}

#[test]
fn missing_input_error_names_directory() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    let error = ritornel_diff::on_demand(&missing, dir.path()).unwrap_err();
    assert!(
        error.to_string().contains(&missing.display().to_string()),
        "{error}"
    );
}

#[test]
fn sidecars_refuse_either_snapshot() {
    let r = fixture();
    for (dir, file) in [(&r.source, "server.db"), (&r.restored, "library.db")] {
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = dir.join(format!("{file}{suffix}"));
            fs::write(&sidecar, b"invented").unwrap();
            let before = hashes(dir);
            assert!(run(&r, "text", false).contains(&format!("{file}{suffix} absent: failed")));
            assert_eq!(hashes(dir), before);
            fs::remove_file(sidecar).unwrap();
        }
    }
}

#[test]
fn unknown_tables_fail_on_either_side() {
    let r = fixture();
    for (dir, file) in [(&r.source, "server.db"), (&r.restored, "library.db")] {
        Connection::open(dir.join(file))
            .unwrap()
            .execute_batch("CREATE TABLE search_text_unclassified(n INTEGER)")
            .unwrap();
    }
    let text = run(&r, "text", false);
    for db in ["source server", "restored library"] {
        assert!(text.contains(&format!(
            "{db} table search_text_unclassified schema: failed"
        )));
    }
}

#[test]
fn unexpected_rows_fail_including_changes_within_allowance_tables() {
    let r = fixture();
    Connection::open(r.restored.join("library.db"))
        .unwrap()
        .execute_batch(
            "UPDATE artist_credit SET display_text='Edited';
         UPDATE search_text SET rowid=22;
         UPDATE history_delivery SET title='Other';
         UPDATE library_setting SET value_json=json_set(value_json,'$.takenAtMs',99);
         UPDATE library_meta SET hub_epoch=5;
         INSERT INTO library_revision(rev,method,committed_at_ms) VALUES(9,'history.deliver',200)",
        )
        .unwrap();
    Connection::open(r.restored.join("server.db"))
        .unwrap()
        .execute_batch(
            "UPDATE server_setting SET value_json='2' WHERE key='test';
         UPDATE service_session SET subscriber=1;
         UPDATE session SET label='Other' WHERE revoked_at_ms IS NULL;
         INSERT INTO root(kind,name,root_uuid,abs_path,created_at_ms,updated_at_ms)
         VALUES('library','Music',NULL,'music',1,1)",
        )
        .unwrap();
    let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
    for table in [
        "library.artist_credit",
        "library.search_text",
        "library.history_delivery",
        "library.library_setting",
        "library.library_meta",
        "library.library_revision",
        "server.server_setting",
        "server.service_session",
        "server.session",
        "server.root",
    ] {
        let diff = comparison(&json, table);
        assert_ne!(
            diff["expected"]["digest"], diff["actual"]["digest"],
            "{table}"
        );
        assert!(
            !diff["mismatched_keys"].as_array().unwrap().is_empty(),
            "{table}"
        );
    }
}

#[test]
fn stale_index_fails_even_with_identical_stored_text() {
    let r = fixture();
    for (side, dir, other) in [
        ("source", &r.source, "restored"),
        ("restored", &r.restored, "source"),
    ] {
        let path = dir.join("library.db");
        let intact = fs::read(&path).unwrap();
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "UPDATE search_text SET title='Stones'; UPDATE search_text_content SET c0='Kites'",
            )
            .unwrap();
        let before = [hashes(&r.source), hashes(&r.restored)];
        let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
        let checks = &json["checks"];
        let search = comparison(&json, "library.search_text");
        assert_eq!(search["expected"], search["actual"]);
        assert_eq!(checks[format!("{side} search_text integrity-check")], false);
        assert_eq!(checks[format!("{other} search_text integrity-check")], true);
        assert_eq!([hashes(&r.source), hashes(&r.restored)], before);
        fs::write(path, intact).unwrap();
    }
}

fn last_backup_id(r: &Restore) -> i64 {
    Connection::open(r.source.join("server.db"))
        .unwrap()
        .query_row(
            "SELECT id FROM server_setting WHERE key='backup.last'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn earlier_backup_and_failure_survive_a_repeated_backup() {
    let r = fixture();
    let id = last_backup_id(&r);
    let db = Connection::open(r.restored.join("server.db")).unwrap();
    db.execute(
        "INSERT INTO server_setting(id,key,value_json) VALUES(?1,'backup.last',?2)",
        (id, r#"{"at_ms":80,"path":"earlier","reason":"on_demand"}"#),
    )
    .unwrap();
    db.execute(
        "INSERT INTO server_setting(key,value_json) VALUES('backup.failed',?1)",
        [r#"{"at_ms":90,"message":"disk full"}"#],
    )
    .unwrap();
    drop(db);
    let json: Value = serde_json::from_str(&run(&r, "json", true)).unwrap();
    assert_eq!(json["allowed"]["server.server_setting"], 3);
}

#[test]
fn backup_records_reject_future_times_and_empty_failures() {
    for (key, raw, message) in [
        (
            "backup.last",
            r#"{"at_ms":101,"path":"later","reason":"on_demand"}"#,
            "expected an earlier backup.last",
        ),
        (
            "backup.failed",
            r#"{"at_ms":101,"message":"disk full"}"#,
            "invalid previous backup.failed",
        ),
        (
            "backup.failed",
            r#"{"at_ms":80,"message":""}"#,
            "invalid previous backup.failed",
        ),
    ] {
        let r = fixture();
        Connection::open(r.restored.join("server.db"))
            .unwrap()
            .execute(
                "INSERT INTO server_setting(key,value_json) VALUES(?1,?2)",
                (key, raw),
            )
            .unwrap();
        let text = run(&r, "text", false);
        assert!(text.contains(message), "{text}");
    }
}

#[test]
fn unexpected_backup_record_fields_fail_row_comparison() {
    for (key, raw) in [
        (
            "backup.last",
            r#"{"at_ms":80,"path":"earlier","reason":"on_demand","extra":1}"#,
        ),
        (
            "backup.failed",
            r#"{"at_ms":90,"message":"disk full","extra":1}"#,
        ),
    ] {
        let r = fixture();
        let id = last_backup_id(&r);
        Connection::open(r.restored.join("server.db"))
            .unwrap()
            .execute(
                "INSERT INTO server_setting(id,key,value_json) VALUES(?1,?2,?3)",
                (id, key, raw),
            )
            .unwrap();
        let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
        let diff = comparison(&json, "server.server_setting");
        assert_eq!(diff["mismatched_keys"], serde_json::json!([[id]]), "{key}");
    }
}

// Change a fixture's schema without rebuilding its stored rows or index entries.
fn replace_schema_sql(db: &Connection, name: &str, from: &str, to: &str) {
    db.execute_batch("PRAGMA writable_schema=ON").unwrap();
    assert_eq!(
        db.execute(
            "UPDATE sqlite_schema SET sql=replace(sql,?2,?3) WHERE name=?1 AND instr(sql,?2)>0",
            (name, from, to),
        )
        .unwrap(),
        1
    );
    db.execute_batch("PRAGMA writable_schema=RESET").unwrap();
}

#[test]
fn invalid_rows_fail_integrity_checks_on_both_sides() {
    let r = fixture();
    for dir in [&r.source, &r.restored] {
        let db = Connection::open(dir.join("server.db")).unwrap();
        let index = "transcode_entry_hint_lru";
        // Leave a valid cache hint missing from its secondary index.
        replace_schema_sql(&db, index, "present = 0", "present = 1");
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO job_item(job_id,item_ref,state) VALUES(99,'missing job','failed');
             INSERT INTO transcode_entry(cache_key,present,size_bytes,last_used_at_ms)
             VALUES(hex(zeroblob(32)),0,1,1)",
        )
        .unwrap();
        replace_schema_sql(&db, index, "present = 1", "present = 0");
    }
    let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
    for side in ["source", "restored"] {
        for check in ["foreign_key_check", "integrity_check"] {
            assert_eq!(
                json["checks"][format!("{side} server {check}")],
                false,
                "{side} {check} {json}"
            );
        }
    }
}

#[test]
fn different_stored_generated_values_fail_row_comparison() {
    let r = fixture();
    for dir in [&r.source, &r.restored] {
        let db = Connection::open(dir.join("library.db")).unwrap();
        // Materialize a stale value on the restored side, then put its shipped schema back.
        let table = "listener_recording_state";
        if dir == &r.restored {
            replace_schema_sql(&db, table, "loved_sources > 0", "loved_sources > 1");
        }
        db.execute_batch(
            "INSERT INTO entity VALUES(10,'recording',zeroblob(16),7);
             INSERT INTO recording(id,public_uuid,rev) VALUES(10,zeroblob(16),7);
             INSERT INTO listener_recording_state
                 (listener_id,recording_id,loved_sources,updated_at_revision,rev)
             VALUES(1,10,1,7,7)",
        )
        .unwrap();
        if dir == &r.restored {
            replace_schema_sql(&db, table, "loved_sources > 1", "loved_sources > 0");
        }
    }
    let json: Value = serde_json::from_str(&run(&r, "json", false)).unwrap();
    let diff = comparison(&json, "library.listener_recording_state");
    assert_eq!(diff["mismatched_keys"], serde_json::json!([[1, 10]]));
}
