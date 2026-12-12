//! All snapshots here are invented.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ritornel_store::{Id, SystemClock, migrate};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn output(result: Output, success: bool) -> String {
    let out = String::from_utf8(result.stdout).unwrap();
    let err = String::from_utf8(result.stderr).unwrap();
    assert_eq!(result.status.success(), success, "{out}\n{err}");
    format!("{out}{err}")
}

fn hashes(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let file = e.unwrap().path();
            (
                file.clone(),
                Sha256::digest(fs::read(file).unwrap()).to_vec(),
            )
        })
        .collect()
}

struct Restore {
    _root: TempDir,
    source: PathBuf,
    backup: PathBuf,
    restored: PathBuf,
}

impl Restore {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let [source, backup, restored] =
            ["source", "backup", "restored"].map(|s| root.path().join(s));
        for dir in [&source, &backup, &restored] {
            fs::create_dir(dir).unwrap();
        }
        for (file, migrations) in [
            ("library.db", migrate::LIBRARY),
            ("server.db", migrate::SERVER),
        ] {
            let path = source.join(file);
            tempfile::NamedTempFile::new_in(&source)
                .unwrap()
                .persist(&path)
                .unwrap();
            let mut db = Connection::open(&path).unwrap();
            migrate::run(&mut db, migrations, &SystemClock).unwrap();
            if file == "server.db" {
                db.execute_batch(
                    "INSERT INTO server_setting VALUES (1,'test','1');
                    INSERT INTO service_session VALUES
                    (1,'lastfm',zeroblob(16),'listener','synthetic-key',0,10,20,0)",
                )
                .unwrap();
            } else {
                db.execute_batch(
                    r#"INSERT INTO library_revision
                    (rev,method,committed_at_ms,command_uuid,request_fingerprint)
                    VALUES(7,'test',10,zeroblob(16),zeroblob(32));
                    INSERT INTO listener(id,public_uuid,name,rev,zones_rev)
                    VALUES(1,zeroblob(16),'Listener',7,0);
                    INSERT INTO history_endpoint(id,public_uuid,kind,name,rev)
                    VALUES(2,zeroblob(16),'service','Last.fm',7);
                    INSERT INTO source(id,public_uuid,role,kind,name,created_at_ms,rev)
                    VALUES(3,zeroblob(16),'items','lastfm','Account',10,7);
                    INSERT INTO history_observation (id,public_uuid,endpoint_id,external_key,kind,
                        listener_id,captured_at_ms,received_at_ms,zone_basis,played_at_ms,
                        ingested_at_revision,record_version,record,rev)
                    VALUES(4,zeroblob(16),2,zeroblob(16),'scrobble_import',1,10,11,'none',10,7,1,
                           '{"playedAtMs":10,"artist":"Artist","title":"Title"}',7);
                    INSERT INTO history_delivery (id,observation_id,endpoint_id,state,
                        sent_at_s,artist,title,detail,next_attempt_at_ms,created_at_ms,
                        updated_at_ms,rev)
                    VALUES(5,4,2,'unknown',1,'Artist','Title',
                        'an import found that the service does not have it',20,10,10,6);
                    INSERT INTO service_account VALUES
                    (1,zeroblob(16),'lastfm','Account',1,2,3,10,7);
                    INSERT INTO library_setting VALUES(4,'scrobbling.restored.old','{}',6);"#,
                )
                .unwrap();
                db.execute(
                    "INSERT INTO library_setting
                    VALUES(5,?1,'{\"takenAtMs\":80,\"sinceMs\":90}',6)",
                    [format!(
                        "scrobbling.held_until_import.{}",
                        Id::from_bytes([0; 16])
                    )],
                )
                .unwrap();
            }
            drop(db);
            fs::copy(&path, backup.join(file)).unwrap();
            let copy = Connection::open(backup.join(file)).unwrap();
            if file == "library.db" {
                ritornel_history::hold_sending(&copy, 100).unwrap();
            } else {
                ritornel_store::service_session::unbind_copy(&copy).unwrap();
            }
            drop(copy);
            fs::copy(backup.join(file), restored.join(file)).unwrap();
        }
        fs::write(backup.join("backup.json"), br#"{"takenAtMs":100}"#).unwrap();
        for dir in [&source, &restored] {
            Connection::open(dir.join("library.db"))
                .unwrap()
                .execute_batch("INSERT INTO artist_credit VALUES(7,'Invented',1)")
                .unwrap();
        }
        Self {
            _root: root,
            source,
            backup,
            restored,
        }
    }
    fn check(&self, expected: Option<&Path>) -> Output {
        self.run(expected, &[])
    }
    fn run(&self, expected: Option<&Path>, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ritornel-diff"));
        cmd.args(args);
        cmd.arg("restore")
            .arg("--source")
            .arg(&self.source)
            .arg("--backup")
            .arg(&self.backup)
            .arg("--restored")
            .arg(&self.restored);
        if let Some(expected) = expected {
            cmd.arg("--expected").arg(expected);
        }
        cmd.output().unwrap()
    }
}

#[test]
fn restore_accepts_protected_backup() {
    output(Restore::new().check(None), true);
}

#[test]
fn restore_accepts_durable_only_backup() {
    let r = Restore::new();
    Connection::open(r.backup.join("library.db"))
        .unwrap()
        .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE track;")
        .unwrap();
    output(r.check(None), true);
}

#[test]
fn restore_rejects_a_hold_reset_to_the_last_startup_revision() {
    let r = Restore::new();
    // The source first held at 5 and opened at 6. Both copies instead
    // use 6, which would be correct only for a legacy source hold.
    Connection::open(r.source.join("library.db"))
        .unwrap()
        .execute_batch(
            "UPDATE library_setting SET value_json=json_set(value_json,'$.firstRevision',5)
             WHERE key GLOB 'scrobbling.held_until_import.*'",
        )
        .unwrap();
    let out = output(r.check(None), false);
    assert!(out.contains("source/backup library.library_setting:"));
}

#[test]
fn restore_requires_per_account_hold() {
    let r = Restore::new();
    Connection::open(r.backup.join("library.db"))
        .unwrap()
        .execute(
            "DELETE FROM library_setting WHERE key GLOB 'scrobbling.held_until_import.*'",
            [],
        )
        .unwrap();
    let out = output(r.check(None), false);
    assert!(
        out.lines()
            .any(|l| l.starts_with("source/backup library.library_setting:")
                && l.contains("mismatched keys"))
    );
}

#[test]
fn restore_requires_unbound_session() {
    let r = Restore::new();
    Connection::open(r.backup.join("server.db"))
        .unwrap()
        .execute("UPDATE service_session SET scrobble_from_ms=20", [])
        .unwrap();
    assert!(
        output(r.check(None), false)
            .lines()
            .any(|l| l.starts_with("source/backup server.service_session:")
                && l.contains("mismatched keys"))
    );
}

#[test]
fn restore_checks_unrelated_durable_values() {
    let r = Restore::new();
    Connection::open(r.backup.join("server.db"))
        .unwrap()
        .execute(
            "UPDATE server_setting SET value_json='2' WHERE key='test'",
            [],
        )
        .unwrap();
    let out = output(r.check(None), false);
    for leg in ["source/backup", "backup/restored"] {
        assert!(
            out.lines()
                .any(|l| l.starts_with(&format!("{leg} server.server_setting:"))
                    && l.contains("mismatched keys"))
        );
    }
}

#[test]
fn restore_uses_expected_projection_snapshot() {
    let r = Restore::new();
    let expected = r._root.path().join("post-protection");
    fs::create_dir(&expected).unwrap();
    for file in ["server.db", "library.db"] {
        fs::copy(r.source.join(file), expected.join(file)).unwrap();
    }
    for dir in [&expected, &r.restored] {
        Connection::open(dir.join("library.db"))
            .unwrap()
            .execute("UPDATE artist_credit SET display_text='Changed'", [])
            .unwrap();
    }
    let out = output(r.check(None), false);
    assert!(out.lines().any(
        |l| l.starts_with("expected/restored library.artist_credit:")
            && l.contains("mismatched keys")
    ));
    output(r.check(Some(&expected)), true);
}

#[test]
fn backup_requires_only_durable_fk_parents() {
    let r = Restore::new();
    for dir in [&r.source, &r.backup, &r.restored] {
        let db = Connection::open(dir.join("library.db")).unwrap();
        db.execute_batch("INSERT INTO entity VALUES(10,'recording',zeroblob(16),7)")
            .unwrap();
        if dir == &r.backup {
            db.execute_batch("PRAGMA foreign_keys=OFF; DROP TABLE recording")
                .unwrap();
        } else {
            db.execute_batch("INSERT INTO recording(id,public_uuid,rev) VALUES(10,zeroblob(16),7)")
                .unwrap();
        }
        db.execute_batch(
            "INSERT INTO listener_rating
            (listener_id,recording_id,kind,actor_kind,rated_at_ms,rev)
            VALUES(1,10,'love','person',100,7)",
        )
        .unwrap();
    }
    output(r.check(None), true);
    Connection::open(r.backup.join("library.db"))
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
        INSERT INTO listener_rating(listener_id,recording_id,kind,actor_kind,rated_at_ms,rev)
        VALUES(99,10,'love','person',100,7)",
        )
        .unwrap();
    assert!(output(r.check(None), false).contains("backup library foreign_key_check: failed"));
}

// Simulate drift in immutable rows without changing the schema under verification.
fn change_evidence(dir: &Path, sql: &str) {
    let db = Connection::open(dir.join("library.db")).unwrap();
    db.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
        false,
    )
    .unwrap();
    ritornel_store::cold::register(&db).unwrap();
    db.execute_batch(sql).unwrap();
}

fn mismatches(out: &str, table: &str) {
    assert!(
        out.lines()
            .any(|line| line.starts_with(&format!("{table}:")) && line.contains("mismatched keys")),
        "{table}"
    );
}

#[test]
fn restore_checks_pruned_receipt_identity() {
    let r = Restore::new();
    change_evidence(
        &r.backup,
        "UPDATE library_revision SET request_fingerprint=NULL",
    );
    let out = output(r.check(None), false);
    for leg in ["source/backup", "backup/restored"] {
        mismatches(&out, &format!("{leg} library.library_revision"));
    }
}

#[test]
fn restore_detects_a_lost_scrobble_pairing_on_both_legs() {
    let r = Restore::new();
    for dir in [&r.source, &r.backup, &r.restored] {
        Connection::open(dir.join("library.db"))
            .unwrap()
            .execute_batch(
                r#"INSERT INTO history_observation
                     (id,public_uuid,endpoint_id,external_key,kind,listener_id,captured_at_ms,
                      received_at_ms,zone_basis,played_at_ms,ingested_at_revision,
                      record_version,record,rev)
                   VALUES(8,unhex('01010101010101010101010101010101'),2,x'01',
                          'scrobble_import',1,1000,1000,'none',1000,7,1,
                          '{"playedAtMs":1000,"artist":"Artist","title":"Title"}',7);
                   UPDATE history_delivery SET scrobble_observation_id = 8 WHERE id = 5;"#,
            )
            .unwrap();
    }
    output(r.check(None), true);
    change_evidence(
        &r.backup,
        "UPDATE history_delivery SET scrobble_observation_id = NULL",
    );
    let out = output(r.check(None), false);
    for leg in ["source/backup", "backup/restored"] {
        mismatches(&out, &format!("{leg} library.history_delivery"));
    }
}

#[test]
fn restore_detects_changed_raw_reply_on_both_legs() {
    let r = Restore::new();
    for dir in [&r.source, &r.backup, &r.restored] {
        change_evidence(
            dir,
            "INSERT INTO history_observation_raw VALUES(4,zstd_compress('{}'),7)",
        );
    }
    output(r.check(None), true);
    change_evidence(
        &r.backup,
        "UPDATE history_observation_raw SET raw_zstd=zstd_compress('{ }')",
    );
    let out = output(r.check(None), false);
    for leg in ["source/backup", "backup/restored"] {
        mismatches(&out, &format!("{leg} library.history_observation_raw"));
    }
}

#[test]
fn restore_rejects_wal_before_opening_database() {
    let r = Restore::new();
    fs::write(r.restored.join("server.db-wal"), b"synthetic sidecar").unwrap();
    let before = hashes(&r.restored);
    let out = output(r.check(None), false);
    assert!(out.contains("restored server.db-wal absent: failed"));
    assert!(out.contains("restored directory free of sidecars: failed"));
    assert_eq!(hashes(&r.restored), before);
}

#[cfg(unix)]
#[test]
fn restore_reports_readable_restored_mode() {
    use std::os::unix::fs::PermissionsExt;
    let r = Restore::new();
    let readable = fs::Permissions::from_mode(0o644);
    fs::set_permissions(r.source.join("server.db"), readable.clone()).unwrap();
    output(r.check(None), true);
    fs::set_permissions(r.restored.join("server.db"), readable).unwrap();
    assert!(output(r.check(None), false).contains("restored server.db mode 0600: failed"));
}

#[test]
fn restore_names_missing_schema_objects() {
    let r = Restore::new();
    Connection::open(r.restored.join("library.db"))
        .unwrap()
        .execute_batch("DROP TRIGGER entity_no_update; DROP INDEX artist_image_image")
        .unwrap();
    let out = output(r.check(None), false);
    assert!(out.contains("restored library trigger entity_no_update schema: failed"));
    assert!(out.contains("restored library index artist_image_image schema: failed"));
}

#[test]
fn restore_ignores_planner_statistics() {
    let r = Restore::new();
    for dir in [&r.source, &r.backup, &r.restored] {
        for file in ["server.db", "library.db"] {
            Connection::open(dir.join(file))
                .unwrap()
                .execute_batch("ANALYZE")
                .unwrap();
        }
    }
    output(r.check(None), true);
}

#[test]
fn restore_allows_reallocated_credit_ids() {
    let r = Restore::new();
    for dir in [&r.source, &r.backup, &r.restored] {
        Connection::open(dir.join("library.db"))
            .unwrap()
            .execute_batch(
                "INSERT INTO entity VALUES(11,'artist',zeroblob(16),7),
                (12,'recording',x'00000000000000000000000000000012',7),
                (13,'release_group',x'00000000000000000000000000000013',7),
                (14,'release',x'00000000000000000000000000000014',7),
                (15,'track',x'00000000000000000000000000000015',7)",
            )
            .unwrap();
    }
    for dir in [&r.source, &r.restored] {
        Connection::open(dir.join("library.db"))
            .unwrap()
            .execute_batch(
                "INSERT INTO artist(id,public_uuid,rev) VALUES(11,zeroblob(16),7);
                INSERT INTO artist_credit_name VALUES(1,7,0,11,'Invented','',1);
                INSERT INTO recording(id,public_uuid,display_artist_credit_id,rev)
                VALUES(12,x'00000000000000000000000000000012',7,7);
                INSERT INTO release_group(id,public_uuid,rev)
                VALUES(13,x'00000000000000000000000000000013',7);
                INSERT INTO release(id,public_uuid,release_group_id,display_artist_credit_id,rev)
                VALUES(14,x'00000000000000000000000000000014',13,7,7);
                INSERT INTO track
                (id,public_uuid,recording_id,release_id,display_artist_credit_id,rev)
                VALUES(15,x'00000000000000000000000000000015',12,14,7,7);",
            )
            .unwrap();
    }
    let restored = Connection::open(r.restored.join("library.db")).unwrap();
    restored
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
            UPDATE artist_credit SET id=id+100;
            UPDATE artist_credit_name SET id=id+100,artist_credit_id=artist_credit_id+100;
            UPDATE recording SET display_artist_credit_id=display_artist_credit_id+100;
            UPDATE release SET display_artist_credit_id=display_artist_credit_id+100;
            UPDATE track SET display_artist_credit_id=display_artist_credit_id+100;",
        )
        .unwrap();
    output(r.check(None), true);
    restored
        .execute_batch("UPDATE artist_credit_name SET join_phrase=' feat. '")
        .unwrap();
    mismatches(
        &output(r.check(None), false),
        "expected/restored library.artist_credit_name",
    );
}

#[test]
fn restore_flags_inconsistent_placement_release_links() {
    let r = Restore::new();
    Connection::open(r.restored.join("library.db"))
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys=OFF;
            INSERT INTO placement
                (source_item_id,recording_id,track_id,release_id,release_group_id,method,rev)
            VALUES (1,1,1,2,3,'new',7),(2,1,1,4,3,'new',7),
                   (3,1,5,6,8,'new',7),(4,1,7,6,9,'new',7);
            INSERT INTO track(id,public_uuid,recording_id,release_id,rev)
            VALUES (5,x'00000000000000000000000000000005',1,99,7);",
        )
        .unwrap();
    let out = output(r.check(None), false);
    for check in [
        "placements sharing track_id agree on release_id",
        "placements sharing release_id agree on release_group_id",
        "placements with track_id agree with track.release_id",
    ] {
        assert!(
            out.contains(&format!("restored library {check}: failed")),
            "{check}"
        );
    }
}

#[test]
fn restore_flags_pending_key_on_mtp_device() {
    let r = Restore::new();
    for dir in [&r.source, &r.backup, &r.restored] {
        Connection::open(dir.join("library.db"))
            .unwrap()
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
                INSERT INTO device_identity(id,device_id,transport,volume_serial,volume_bytes,
                    first_seen_at_ms,last_seen_at_ms,rev)
                VALUES(1,1,'mass_storage','VOLUME',1,10,10,7);
                INSERT INTO sync_action(id,public_uuid,run_id,device_id,ordinal,kind,reason,
                    object_key,bytes,state,detail_json,rev)
                VALUES(1,zeroblob(16),1,1,0,'add','new',
                    'pending:bcbcbcbc-bcbc-bcbc-bcbc-bcbcbcbcbcbc',0,'planned','{}',7);",
            )
            .unwrap();
    }
    change_evidence(
        &r.restored,
        "UPDATE device_identity SET transport='mtp',volume_serial=NULL,volume_bytes=NULL,
        mtp_serial='player',usb_vendor_id=1,usb_product_id=2",
    );
    let out = output(r.check(None), false);
    // A path device may keep a literal pending key; an MTP device may not.
    assert!(out.contains("source library MTP keys assigned or NULL: ok"));
    assert!(out.contains("restored library MTP keys assigned or NULL: failed"));
}

#[test]
fn restore_compares_claim_multiset() {
    let r = Restore::new();
    for dir in [&r.source, &r.backup, &r.restored] {
        Connection::open(dir.join("library.db"))
            .unwrap()
            .execute_batch(
                "INSERT INTO source_item(id,public_uuid,source_id,item_kind,
                    provider_key,first_seen_at_ms,rev)
                VALUES(20,x'00000000000000000000000000000020',3,'file','a.flac',10,7);
                INSERT INTO source_item_revision(id,source_item_id,revision_number,payload_hash,
                    payload_zstd,observed_at_ms,rev)
                VALUES(21,20,1,x'01',x'00',10,7);",
            )
            .unwrap();
    }
    for dir in [&r.source, &r.restored] {
        Connection::open(dir.join("library.db"))
            .unwrap()
            .execute_batch(
                r#"INSERT INTO source_item_facts(revision_id,extractor_version,claims_json,
                    has_mbid,has_original_date_year,rev)
                VALUES(21,1,'[{"kind":"title","value":"A"},"b",2,2]',0,0,7);"#,
            )
            .unwrap();
    }
    change_evidence(
        &r.restored,
        r#"UPDATE source_item_facts SET claims_json='[2,"b",2,{"kind":"title","value":"A"}]'"#,
    );
    output(r.check(None), true);
    change_evidence(
        &r.restored,
        r#"UPDATE source_item_facts SET claims_json='[2,"b",{"kind":"title","value":"A"}]'"#,
    );
    mismatches(
        &output(r.check(None), false),
        "expected/restored library.source_item_facts",
    );
}

#[test]
fn restore_json_report_omits_session_keys() {
    let r = Restore::new();
    Connection::open(r.backup.join("server.db"))
        .unwrap()
        .execute(
            "UPDATE service_session SET secret_session_key='synthetic-changed-key'",
            [],
        )
        .unwrap();
    let result = r.run(None, &["--format", "json"]);
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let out = output(result, false);
    for key in ["synthetic-key", "synthetic-changed-key"] {
        assert!(!out.contains(key), "{key}");
    }
    for leg in ["source/backup", "backup/restored"] {
        let table = format!("{leg} server.service_session");
        let comparison = report["comparisons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["table"] == table.as_str())
            .unwrap();
        assert_eq!(
            comparison["mismatched_keys"],
            serde_json::json!([[1]]),
            "{table}"
        );
    }
}

#[path = "offline/on_demand.rs"]
mod on_demand;
