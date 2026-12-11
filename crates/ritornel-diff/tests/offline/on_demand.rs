use super::{Restore, hashes, output};
use ritornel_contract::PermissionSet;
use rusqlite::Connection;
use serde_json::Value;
use std::{fs, process::Command};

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
            db.execute_batch(
                "DELETE FROM server_setting WHERE key='lastfm.scrobbling_place';
                UPDATE session SET revoked_at_ms=200",
            )
            .unwrap();
            db.execute(
                insert,
                (
                    serde_json::to_string(&PermissionSet::ALL.to_vec()).unwrap(),
                    200,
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

#[test]
fn first_backup_reports_allowed_rows_without_changing_inputs() {
    let r = fixture();
    let before = [hashes(&r.source), hashes(&r.restored)];
    let json: Value = serde_json::from_str(&run(&r, "json", true)).unwrap();
    assert_eq!(
        json["allowed"],
        serde_json::json!({
            "server.service_session": 1, "server.server_setting": 2, "server.session": 2,
            "library.history_delivery": 1, "library.library_setting": 2,
            "library.library_meta": 1, "library.library_revision": 1
        })
    );
    assert!(run(&r, "text", true).contains("server.session: 2 allowed row differences"));
    assert_eq!([hashes(&r.source), hashes(&r.restored)], before);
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
    assert!(run(&r, "text", false).contains("library.library_meta rows: failed"));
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
    let text = run(&r, "text", false);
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
        assert!(text.contains(&format!("{table} rows: failed")), "{text}");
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
        assert_eq!(checks["library.search_text rows"], true);
        assert_eq!(checks[format!("{side} search_text integrity-check")], false);
        assert_eq!(checks[format!("{other} search_text integrity-check")], true);
        assert_eq!([hashes(&r.source), hashes(&r.restored)], before);
        fs::write(path, intact).unwrap();
    }
}
