//! All snapshots here are invented. The v0.1 rows are shared with the importer tests.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use ritornel_migrate::library_db::{import_hub, in_place};
use ritornel_migrate::server_db::V01_MIGRATIONS;
use ritornel_store::{SystemClock, migrate};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

macro_rules! fixture {
    ($file:literal) => {
        include_str!(concat!("../../ritornel-migrate/tests/fixtures/", $file))
    };
}

struct Hub {
    dir: TempDir,
    old: PathBuf,
    new: PathBuf,
}

impl Hub {
    fn new() -> Self {
        Self::at(13)
    }

    fn at(schema: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("v1 #%");
        let new = dir.path().join("v2");
        fs::create_dir(&old).unwrap();
        for file in ["library.db", "server.db"] {
            tempfile::NamedTempFile::new_in(&old)
                .unwrap()
                .persist(old.join(file))
                .unwrap();
        }
        let mut library = Connection::open(old.join("library.db")).unwrap();
        for (version, sql) in [
            (2, fixture!("library/0002.sql")),
            (9, fixture!("library/0009.sql")),
            (10, fixture!("library/0010.sql")),
            (11, fixture!("library/0011.sql")),
            (12, fixture!("library/0012.sql")),
        ] {
            in_place(&mut library, version).unwrap();
            library.execute_batch(sql).unwrap();
        }
        if schema >= 13 {
            in_place(&mut library, 13).unwrap();
            library
                .execute_batch("INSERT INTO device_counter_observed VALUES(1,42,8)")
                .unwrap();
        }
        in_place(&mut library, schema).unwrap();
        drop(library);
        let server = Connection::open(old.join("server.db")).unwrap();
        server.execute_batch(fixture!("v01_server.sql")).unwrap();
        for (version, (name, checksum)) in (1..).zip(V01_MIGRATIONS) {
            server
                .execute(
                    "INSERT INTO schema_migration VALUES (?1,?2,unhex(?3),0)",
                    params![version, name, checksum],
                )
                .unwrap();
        }
        server
            .execute(
                "INSERT INTO server_identity VALUES
            (1,?1,zeroblob(32),zeroblob(32),'Hub','hub',?2,42)",
                params![[1u8; 16], [2u8; 16]],
            )
            .unwrap();
        server
            .execute("INSERT INTO sync_eject VALUES (?1,5000)", [[0xa1u8; 16]])
            .unwrap();
        server
            .execute(
                "INSERT INTO sync_choice
            (target_pid,action_pid,sync_object_id,signature,choice,updated_at_ms)
            VALUES (?1,zeroblob(16),1,'conflict','skip',4000)",
                [[0xa1u8; 16]],
            )
            .unwrap();
        server
            .execute_batch(
                "INSERT INTO service_session VALUES
            (1,'lastfm',zeroblob(16),'listener','synthetic-original-secret',0,0,NULL,0);
            INSERT INTO session
                (id,public_id,subject_kind,label,kind,role,token_hash,created_at_ms)
                VALUES (3,zeroblob(16),'person','Local','full','owner',zeroblob(32),1);
            INSERT INTO server_setting VALUES (1,'local_credential_session_id','3');
            INSERT INTO transcode_size_hint VALUES (5,lower(hex(zeroblob(32))),123);
            INSERT INTO root VALUES (42,'Music','/synthetic/music',0);
            INSERT INTO sync_root VALUES (6,zeroblob(16),'/synthetic/player',1,2);",
            )
            .unwrap();
        drop(server);
        import_hub(&old, &new).unwrap();
        Self { dir, old, new }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_ritornel-diff"))
            .arg("hub")
            .arg("--v1")
            .arg(&self.old)
            .arg("--v2")
            .arg(&self.new)
            .args(args)
            .output()
            .unwrap()
    }

    fn change(&self, file: &str, sql: &str) {
        Connection::open(self.new.join(file))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }
}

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

#[test]
fn migrated_hub_preserves_offline_snapshots() {
    let hub = Hub::new();
    let before = (hashes(&hub.old), hashes(&hub.new));
    assert!(output(hub.run(&[]), true).contains("library.placement"));
    let json = output(hub.run(&["--format", "json", "--stage", "2"]), true);
    let report: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(report["ledger"]["server.sync_choice to library"], 1);
    let ledger = report["ledger"].as_object().unwrap();
    assert!(ledger.contains_key("library.artist_key.decision_id discarded"));
    assert!(ledger.contains_key("server.sync_plan discarded"));
    assert!(
        !ledger
            .keys()
            .any(|key| key.starts_with("server.sync_plan."))
    );
    assert_eq!((hashes(&hub.old), hashes(&hub.new)), before);
}

#[test]
fn reports_drift_by_key() {
    let hub = Hub::new();
    hub.change(
        "library.db",
        "DELETE FROM library_setting;
        UPDATE placement SET needs_review=1-needs_review;
        DROP TRIGGER entity_no_update; UPDATE entity SET public_uuid=randomblob(16);
        PRAGMA foreign_keys=OFF; UPDATE placement SET recording_id=-99;",
    );
    hub.change(
        "server.db",
        "UPDATE service_session SET secret_session_key='synthetic-new-secret';
        UPDATE root SET abs_path='/synthetic/moved';",
    );
    let out = output(hub.run(&["--format", "json"]), false);
    for secret in ["synthetic-new-secret", "synthetic-original-secret"] {
        assert!(!out.contains(secret));
    }
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["checks"]["v2 library foreign_key_check"], false);
    for table in [
        "library.library_setting",
        "library.placement",
        "library.entity",
        "server.service_session",
        "server.root",
    ] {
        let diff = report["comparisons"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["table"] == table)
            .unwrap();
        assert!(
            !diff["mismatched_keys"].as_array().unwrap().is_empty(),
            "{table}"
        );
    }
}

#[test]
fn rejects_wal_before_opening_database() {
    let hub = Hub::new();
    fs::write(hub.new.join("server.db-wal"), b"synthetic sidecar").unwrap();
    let before = hashes(&hub.new);
    assert!(output(hub.run(&[]), false).contains("server.db-wal absent: failed"));
    assert_eq!(hashes(&hub.new), before);
}

#[test]
fn rejects_unknown_stage_two_fix() {
    let hub = Hub::new();
    assert!(
        output(hub.run(&["--stage", "2", "--allow-fix", "unknown"]), false).contains("unknown")
    );
}

#[test]
fn credit_ids_may_be_reallocated() {
    let hub = Hub::new();
    hub.change(
        "library.db",
        "PRAGMA foreign_keys=OFF;
        UPDATE artist_credit SET id=id+100;
        UPDATE artist_credit_name SET id=id+100,artist_credit_id=artist_credit_id+100;
        UPDATE recording SET display_artist_credit_id=display_artist_credit_id+100;
        UPDATE release SET display_artist_credit_id=display_artist_credit_id+100;
        UPDATE track_appearance SET display_artist_credit_id=display_artist_credit_id+100;",
    );
    output(hub.run(&[]), true);
    hub.change(
        "library.db",
        "UPDATE artist_credit_name SET join_phrase=' feat. ';",
    );
    assert!(output(hub.run(&[]), false).contains("mismatched keys"));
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
                    r#"INSERT INTO library_revision(rev,method,committed_at_ms)
                    VALUES(7,'test',10);
                    INSERT INTO listener VALUES(1,zeroblob(16),'Listener',7,0);
                    INSERT INTO history_endpoint(id,public_id,kind,name,rev)
                    VALUES(2,zeroblob(16),'service','Last.fm',7);
                    INSERT INTO source_instance VALUES(3,zeroblob(16),'lastfm','Account',NULL,10,7);
                    INSERT INTO history_observation (id,endpoint_id,source_key,kind,listener_id,
                        captured_at_utc_ms,received_at_utc_ms,zone_basis,payload_json,rev)
                    VALUES(4,2,zeroblob(16),'import',1,10,11,'none','{}',7);
                    INSERT INTO history_delivery (id,observation_id,endpoint_id,state,
                        sent_timestamp_s,artist,title,detail,next_attempt_at_ms,created_at_ms,
                        updated_at_ms,rev)
                    VALUES(5,4,2,'unknown',1,'Artist','Title',
                        'an import found that the service does not have it',20,10,10,6);
                    INSERT INTO service_account VALUES
                    (1,zeroblob(16),'lastfm','Account',1,2,3,10,7);
                    INSERT INTO library_setting VALUES(4,'scrobbling.restored.old','{}',6);
                    INSERT INTO library_setting VALUES
                    (5,'scrobbling.held_until_import','{"takenAtMs":80,"sinceMs":90}',6);"#,
                )
                .unwrap();
            }
            drop(db);
            fs::copy(&path, backup.join(file)).unwrap();
            let copy = Connection::open(backup.join(file)).unwrap();
            if file == "library.db" {
                ritornel_history::delivery_store::hold_sending(&copy, 100).unwrap();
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
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ritornel-diff"));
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
fn single_file_commands_verify_standalone_imports() {
    let hub = Hub::new();
    let library = hub.dir.path().join("standalone.db");
    ritornel_migrate::library_db::import(&hub.old.join("library.db"), &library).unwrap();
    for (name, target) in [("library", library), ("server", hub.new.join("server.db"))] {
        let source = hub.old.join(format!("{name}.db"));
        Connection::open(&source)
            .unwrap()
            .execute_batch("PRAGMA journal_mode=WAL")
            .unwrap();
        let before = hashes(&hub.old);
        let result = Command::new(env!("CARGO_BIN_EXE_ritornel-diff"))
            .arg(name)
            .arg("--v1")
            .arg(&source)
            .arg("--v2")
            .arg(target)
            .output()
            .unwrap();
        output(result, true);
        assert_eq!(hashes(&hub.old), before);
    }
}

#[cfg(unix)]
#[test]
fn reports_readable_target_mode() {
    use std::os::unix::fs::PermissionsExt;
    let hub = Hub::new();
    fs::set_permissions(hub.old.join("server.db"), fs::Permissions::from_mode(0o644)).unwrap();
    output(hub.run(&[]), true);
    fs::set_permissions(hub.new.join("server.db"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(output(hub.run(&[]), false).contains("v2 server.db mode 0600: failed"));
    let standalone = Command::new(env!("CARGO_BIN_EXE_ritornel-diff"))
        .args(["server", "--v1"])
        .arg(hub.old.join("server.db"))
        .arg("--v2")
        .arg(hub.new.join("server.db"))
        .output()
        .unwrap();
    assert!(output(standalone, false).contains("v2 server.db mode 0600: failed"));
}

#[test]
fn compares_each_accepted_legacy_layout() {
    for schema in [12, 14, 15, 16] {
        output(Hub::at(schema).run(&[]), true);
    }
}

#[test]
fn raw_sync_rows_survive_import() {
    let hub = Hub::new();
    // A verifier that reruns 0016 on its own copy would lose this row on both sides.
    Connection::open(hub.old.join("library.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER lose_sync AFTER UPDATE OF projected_catalog_revision ON library_meta
         BEGIN DELETE FROM sync_unmanaged; END;",
        )
        .unwrap();
    hub.change(
        "library.db",
        "DELETE FROM sync_unmanaged;
        UPDATE sync_object SET last_observed_at_ms=coalesce(last_observed_at_ms,0)+1;",
    );
    let out = output(hub.run(&[]), false);
    for table in ["library.sync_unmanaged:", "library.sync_object:"] {
        assert!(
            out.lines()
                .any(|l| l.starts_with(table) && l.contains("mismatched keys"))
        );
    }
}

#[test]
fn unaccounted_source_fields_fail_even_on_empty_tables() {
    let hub = Hub::new();
    for (db, sql) in [
        ("library.db", "ALTER TABLE proposal ADD COLUMN lost TEXT"),
        ("server.db", "CREATE TABLE omitted(extra BLOB)"),
    ] {
        Connection::open(hub.old.join(db))
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }
    let out = output(hub.run(&[]), false);
    assert!(out.contains("library.proposal.lost unaccounted"));
    assert!(out.contains("server.omitted.extra unaccounted"));
}

#[test]
fn missing_schema_objects_are_named() {
    let hub = Hub::new();
    hub.change(
        "library.db",
        "DROP TRIGGER entity_no_update; DROP INDEX artist_picture_picture",
    );
    let out = output(hub.run(&[]), false);
    assert!(out.contains("trigger entity_no_update schema: failed"));
    assert!(out.contains("index artist_picture_picture schema: failed"));
}

#[test]
fn planner_statistics_pass_parity() {
    let hub = Hub::new();
    for dir in [&hub.old, &hub.new] {
        for file in ["server.db", "library.db"] {
            Connection::open(dir.join(file))
                .unwrap()
                .execute_batch("ANALYZE")
                .unwrap();
        }
    }
    output(hub.run(&[]), true);
}

#[test]
fn item_facts_compare_the_claim_multiset() {
    let hub = Hub::new();
    let db = Connection::open(hub.new.join("library.db")).unwrap();
    let claims = || {
        db.query_row(
            "SELECT claims_json FROM source_item_facts WHERE revision_id=1",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    let before = claims();
    db.execute_batch(
        "UPDATE source_item_facts SET claims_json=(
        SELECT json_group_array(json(value) ORDER BY key DESC) FROM json_each(claims_json)
    ) WHERE revision_id=1",
    )
    .unwrap();
    assert_ne!(claims(), before);
    output(hub.run(&[]), true);
    db.execute_batch(
        "UPDATE source_item_facts SET claims_json=json_remove(claims_json,'$[0]')
        WHERE revision_id=1",
    )
    .unwrap();
    let out = output(hub.run(&[]), false);
    assert!(
        out.lines()
            .any(|l| l.starts_with("library.source_item_facts:") && l.contains("mismatched keys"))
    );
}

#[test]
fn active_jobs_refuse_server_parity() {
    let hub = Hub::new();
    for (dir, uuid) in [(&hub.old, "public_id"), (&hub.new, "public_uuid")] {
        Connection::open(dir.join("server.db"))
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO job({uuid}, kind,params_json,created_at_ms)
            VALUES(zeroblob(16),'scan','{{}}',0)"
            ))
            .unwrap();
    }
    assert!(output(hub.run(&[]), false).contains("server.job terminal: failed"));
}

#[test]
fn unfinished_eject_refuses_server_parity() {
    let hub = Hub::new();
    Connection::open(hub.old.join("server.db"))
        .unwrap()
        .execute_batch("INSERT INTO sync_eject_open VALUES(zeroblob(16),zeroblob(16))")
        .unwrap();
    assert!(output(hub.run(&[]), false).contains("server.sync_eject_open empty: failed"));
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
            db.execute_batch("INSERT INTO recording(id,public_id,rev) VALUES(10,zeroblob(16),7)")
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
