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
        Self::with_legacy(schema, "")
    }

    fn with_legacy(schema: usize, sql: &str) -> Self {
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
        library
            .execute_batch(include_str!("fixtures/folded.sql"))
            .unwrap();
        if schema >= 13 {
            in_place(&mut library, 13).unwrap();
            library.execute_batch(fixture!("library/0013.sql")).unwrap();
            library
                .execute_batch(
                    "INSERT INTO device_counter_observed VALUES(1,42,8);
                    INSERT INTO import_run SELECT 2,randomblob(16),endpoint_id,applied_by_server_id,
                        session_pid,reader,records_hash,1,0,created_at_ms,rev FROM import_run;
                    INSERT INTO import_run_stream VALUES(2,910,8);",
                )
                .unwrap();
        }
        in_place(&mut library, schema).unwrap();
        library.execute_batch(sql).unwrap();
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
        UPDATE track SET display_artist_credit_id=display_artist_credit_id+100;",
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
fn restore_accepts_durable_only_backup() {
    let r = Restore::new();
    Connection::open(r.backup.join("library.db"))
        .unwrap()
        .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE track;")
        .unwrap();
    output(r.check(None), true);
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
        "DELETE FROM device_unmanaged;
        UPDATE device_object SET last_observed_at_ms=coalesce(last_observed_at_ms,0)+1;",
    );
    let out = output(hub.run(&[]), false);
    for table in ["library.device_unmanaged:", "library.device_object:"] {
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
        "DROP TRIGGER entity_no_update; DROP INDEX artist_image_image",
    );
    let out = output(hub.run(&[]), false);
    assert!(out.contains("trigger entity_no_update schema: failed"));
    assert!(out.contains("index artist_image_image schema: failed"));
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
fn receipt_fold_preserves_replay_and_permanent_identity() {
    let hub = Hub::with_legacy(
        16,
        "UPDATE library_command SET catalog_revision=0 WHERE rev=4",
    );
    output(hub.run(&[]), true);
    let original = hub.dir.path().join("original.db");
    let library = hub.new.join("library.db");
    fs::copy(&library, &original).unwrap();
    for (rev, mutation) in [
        (1, "request_fingerprint=randomblob(32)"),
        (4, "result_json=NULL"),
        (4, "catalog_revision=rev"),
        (4, "actor_kind='agent'"),
        (4, "actor_session_uuid=NULL"),
        (4, "committed_at_ms=0"),
        (5, "command_uuid=NULL"),
    ] {
        change_evidence(
            &hub.new,
            &format!("UPDATE library_revision SET {mutation} WHERE rev={rev}"),
        );
        mismatches(&output(hub.run(&[]), false), "library.library_revision");
        fs::copy(&original, &library).unwrap();
    }
    change_evidence(
        &hub.old,
        "UPDATE library_command SET method='wrong' WHERE rev=4",
    );
    assert!(output(hub.run(&[]), false).contains("command receipts agree with revisions: failed"));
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
fn replacement_points_to_the_previous_lifetime() {
    let hub = Hub::with_legacy(
        16,
        "UPDATE sync_object SET ended_at_ms=1794780010000,end_reason='replaced' WHERE id=1;
        INSERT INTO sync_object
            (id,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
             object_key,projection_key,size_bytes,sampled_hash,file_hash,written_at_ms,rev)
        SELECT 2,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
               'assigned',projection_key,size_bytes,sampled_hash,file_hash,ended_at_ms,rev
        FROM sync_object WHERE id=1;
        UPDATE sync_action SET kind='replace',object_id=1,object_key='assigned',
            issued_at_ms=1794780010000,expect_old_bytes=1000,expect_old_sampled=zeroblob(32);",
    );
    output(hub.run(&[]), true);
    change_evidence(
        &hub.new,
        "UPDATE device_object SET replaces_object_id=NULL WHERE id=2",
    );
    mismatches(&output(hub.run(&[]), false), "library.device_object");
}

#[test]
fn pruned_retag_points_to_the_previous_lifetime() {
    let hub = Hub::with_legacy(
        16,
        "UPDATE sync_object SET ended_at_ms=1794780010000,end_reason='replaced' WHERE id=1;
        INSERT INTO sync_object
            (id,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
             object_key,projection_key,size_bytes,sampled_hash,file_hash,written_at_ms,rev)
        SELECT 2,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
               object_key,projection_key,size_bytes,sampled_hash,file_hash,ended_at_ms,rev
        FROM sync_object WHERE id=1;",
    );
    output(hub.run(&[]), true);
    change_evidence(
        &hub.new,
        "UPDATE device_object SET replaces_object_id=NULL WHERE id=2",
    );
    mismatches(&output(hub.run(&[]), false), "library.device_object");
}

#[test]
fn dual_same_ms_retag_preserves_pruned_and_journal_lineage() {
    let hub = Hub::with_legacy(
        16,
        "UPDATE sync_object SET ended_at_ms=1794780010000,end_reason='replaced' WHERE id=1;
        INSERT INTO sync_object
            (id,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
             object_key,projection_key,size_bytes,sampled_hash,file_hash,written_at_ms,
             ended_at_ms,end_reason,rev)
        SELECT 2,target_id,epoch_id,21,2,2,'Glass Harbor/Harbor Fog/01 Salt Lantern.flac',
               projection_key,size_bytes,sampled_hash,file_hash,written_at_ms,
               1794780010000,'replaced',rev
        FROM sync_object WHERE id=1;
        INSERT INTO sync_object
            (id,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
             object_key,projection_key,size_bytes,sampled_hash,file_hash,written_at_ms,rev)
        SELECT 3,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
               object_key,projection_key,size_bytes,sampled_hash,file_hash,1794780010000,rev
        FROM sync_object WHERE id=1;
        INSERT INTO sync_object
            (id,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
             object_key,projection_key,size_bytes,sampled_hash,file_hash,written_at_ms,rev)
        SELECT 4,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
               object_key,projection_key,size_bytes,sampled_hash,file_hash,1794780010000,rev
        FROM sync_object WHERE id=2;
        INSERT INTO sync_action
            (id,public_id,run_id,target_id,ordinal,kind,reason,appearance_id,source_item_id,
             source_revision_id,object_id,object_key,projection_key,bytes,expect_old_bytes,
             expect_old_sampled,expect_new_bytes,expect_new_sampled,expect_new_hash,state,
             detail_json,issued_at_ms,ended_at_ms,rev)
        SELECT 2,randomblob(16),run_id,target_id,1,'retag','metadata',21,2,2,2,
               'Glass Harbor/Harbor Fog/01 Salt Lantern.flac',projection_key,bytes,1000,
               zeroblob(32),expect_new_bytes,expect_new_sampled,expect_new_hash,'done',
               '{}',1794780010000,1794780010000,rev
        FROM sync_action WHERE id=1;",
    );
    output(hub.run(&[]), true);
    for id in [3, 4] {
        let original = hub.dir.path().join(format!("orig-{id}.db"));
        let library = hub.new.join("library.db");
        fs::copy(&library, &original).unwrap();
        change_evidence(
            &hub.new,
            &format!("UPDATE device_object SET replaces_object_id=NULL WHERE id={id}"),
        );
        mismatches(&output(hub.run(&[]), false), "library.device_object");
        fs::copy(&original, &library).unwrap();
    }
}

// Known v0.1 journal ID for run [a4;16] and plan action [bc;16].
const PENDING: &str = "UPDATE sync_action SET kind='add',state='issued',ended_at_ms=NULL,
    public_id=x'd229d33f0a7bc6a74d7c9c87524e4274',
    object_key='pending:bcbcbcbc-bcbc-bcbc-bcbc-bcbcbcbcbcbc' WHERE id=1";
const MTP: &str = "UPDATE sync_target_identity SET transport='mtp',
    volume_serial=NULL,volume_bytes=NULL,mtp_serial='player',usb_vid=1,usb_pid=2;";

#[test]
fn mtp_upload_clears_only_the_authenticated_key() {
    let hub = Hub::with_legacy(13, &format!("{MTP}{PENDING}"));
    output(hub.run(&[]), true);
    change_evidence(&hub.new, &PENDING.replace("public_id", "public_uuid"));
    let out = output(hub.run(&[]), false);
    mismatches(&out, "library.sync_action");
    assert!(out.contains("v2 library MTP keys assigned or NULL: failed"));

    change_evidence(&hub.new, "UPDATE sync_action SET object_key=NULL");
    let replace = "UPDATE sync_action SET kind='replace',object_id=1,
        expect_old_bytes=1000,expect_old_sampled=zeroblob(32)";
    for dir in [&hub.old, &hub.new] {
        change_evidence(dir, replace);
    }
    output(hub.run(&[]), true);
    for mutation in [
        "state='done'",
        "kind='remove',expect_old_bytes=0,expect_old_sampled=zeroblob(32)",
        "object_key='pending:bad'",
        "object_key='pending:00000000-0000-0000-0000-000000000000'",
    ] {
        change_evidence(
            &hub.old,
            &format!("{PENDING}; UPDATE sync_action SET {mutation}"),
        );
        assert!(
            output(hub.run(&[]), false)
                .contains("MTP placeholders identify unfinished uploads: failed")
        );
    }
}

#[test]
fn path_device_keeps_literal_pending_key() {
    let hub = Hub::with_legacy(13, PENDING);
    output(hub.run(&[]), true);
    change_evidence(&hub.new, "UPDATE sync_action SET object_key=NULL");
    mismatches(&output(hub.run(&[]), false), "library.sync_action");
}

#[test]
fn renamed_storage_values_survive_import() {
    let hub = Hub::new();
    change_evidence(
        &hub.new,
        "UPDATE library_meta SET normalizer_version=2;
        UPDATE image SET dominant_color=1;
        UPDATE revision_image SET file_name='moved.png';
        UPDATE sync_run SET job_uuid=zeroblob(16);
        UPDATE history_observation SET external_key=randomblob(16) WHERE id=4;
        UPDATE device_epoch SET root_uuid=zeroblob(16);
        UPDATE device SET ejected_at_ms=NULL;
        UPDATE track SET display_title='changed';",
    );
    let out = output(hub.run(&[]), false);
    for table in [
        "library_meta",
        "image",
        "revision_image",
        "sync_run",
        "history_observation",
        "device_epoch",
        "device",
        "track",
    ] {
        mismatches(&out, &format!("library.{table}"));
    }
}

#[test]
fn cold_evidence_compares_decompressed_bytes() {
    let hub = Hub::new();
    // A single raw zstd block containing {}, with the optional frame content size omitted.
    change_evidence(
        &hub.new,
        "UPDATE history_observation_raw SET raw_zstd=x'28b52ffd00001100007b7d'",
    );
    output(hub.run(&[]), true);
    change_evidence(
        &hub.new,
        "UPDATE history_observation_raw SET raw_zstd=zstd_compress('{ }');
        UPDATE source_item_revision SET payload_zstd=zstd_compress(
            json(CAST(zstd_decompress(payload_zstd) AS TEXT))) WHERE id=99;
        UPDATE sidecar SET content_zstd=zstd_compress(x'fffe') WHERE id=71;
        UPDATE lookup_response SET body_zstd=zstd_compress('{}');",
    );
    let out = output(hub.run(&[]), false);
    for table in [
        "history_observation_raw",
        "source_item_revision",
        "sidecar",
        "lookup_response",
    ] {
        mismatches(&out, &format!("library.{table}"));
    }
    change_evidence(
        &hub.new,
        "UPDATE sidecar SET content_zstd=x'00' WHERE id=71",
    );
    assert!(output(hub.run(&[]), false).contains("unable to compare library.sidecar"));
}

#[test]
fn folded_sources_preserve_references_and_revision_facts() {
    let hub = Hub::new();
    change_evidence(
        &hub.new,
        "UPDATE artist_image SET folder_id=(SELECT id FROM source WHERE name='First');
        UPDATE source SET id=105 WHERE role='pictures' AND name='Second';
        UPDATE source_item_revision SET scan_error_message=NULL WHERE id=99;
        UPDATE sidecar SET current=0 WHERE id=71;
        UPDATE source_item_facts SET gain_read=0 WHERE revision_id=99;",
    );
    let out = output(hub.run(&[]), false);
    for table in [
        "source",
        "artist_image",
        "source_item_revision",
        "sidecar",
        "source_item_facts",
    ] {
        mismatches(&out, &format!("library.{table}"));
    }
}

#[test]
fn listen_payload_must_agree_with_typed_detail() {
    let hub = Hub::new();
    change_evidence(
        &hub.old,
        "UPDATE observation_listen SET seek_count=1 WHERE observation_id=4",
    );
    assert!(output(hub.run(&[]), false).contains("listen detail agrees with payload: failed"));
}

#[test]
fn device_log_rejects_null_line_on_both_sides() {
    let hub = Hub::new();
    for (dir, column) in [(&hub.old, "payload_json"), (&hub.new, "record")] {
        change_evidence(
            dir,
            &format!(
                "UPDATE history_observation SET {column}=json_set({column},'$.line',NULL)
                 WHERE id=900"
            ),
        );
    }
    assert!(output(hub.run(&[]), false).contains("unable to compare library.history_observation:"));
}

#[test]
fn device_log_checks_object_source_item() {
    let hub = Hub::new();
    for sql in [
        "UPDATE history_observation SET source_item_id=NULL WHERE id=900",
        "UPDATE history_observation SET source_item_id=2 WHERE id=900",
    ] {
        let hub = Hub::new();
        change_evidence(&hub.old, sql);
        assert!(
            output(hub.run(&[]), false)
                .contains("device_log observations agree with their device object: failed"),
            "{sql}"
        );
    }
    drop(hub);
}

#[test]
fn stream_payload_must_agree_with_typed_fields() {
    let hub = Hub::new();
    for change in [
        "UPDATE history_observation SET payload_json=json_set(payload_json,'$.artist','Other')",
        "UPDATE history_observation SET payload_json=json_set(payload_json,'$.offline',0)",
    ] {
        change_evidence(&hub.old, &format!("{change} WHERE id=910"));
        assert!(output(hub.run(&[]), false).contains("stream detail agrees with payload: failed"));
        change_evidence(
            &hub.old,
            "UPDATE history_observation SET payload_json=
            json_remove(json_set(payload_json,'$.artist','Moss Arcade'),'$.offline') WHERE id=910",
        );
    }
}

#[test]
fn stream_records_exclude_untyped_keys() {
    let hub = Hub::new();
    for key in [
        "ip_addr",
        "conn_country",
        "username",
        "user_agent",
        "userAgent",
        "unknown",
    ] {
        change_evidence(
            &hub.new,
            &format!(
                "UPDATE history_observation SET record=
            json_set(record,'$.{key}','fixture') WHERE id=910"
            ),
        );
        mismatches(&output(hub.run(&[]), false), "library.history_observation");
        change_evidence(
            &hub.new,
            &format!(
                "UPDATE history_observation SET record=
            json_remove(record,'$.{key}') WHERE id=910"
            ),
        );
    }
}

#[test]
fn history_records_preserve_lookup_columns_and_adjustments() {
    let hub = Hub::new();
    change_evidence(
        &hub.new,
        "UPDATE history_observation SET record=json_set(record,'$.readId',999) WHERE id=920;
        UPDATE history_observation SET played_at_ms=played_at_ms+1 WHERE id=4;
        UPDATE history_observation SET record=json_set(record,'$.reasonEnd','changed') WHERE id=910;
        UPDATE history_adjustment SET track_id=NULL WHERE observation_id=611;
        UPDATE history_adjustment_target SET target_observation_id=1;
        UPDATE import_run_stream SET platform='ios' WHERE run_id=2;",
    );
    let out = output(hub.run(&["--format", "json"]), false);
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    let changes = report["comparisons"].as_array().unwrap();
    for (table, keys) in [
        (
            "history_observation",
            serde_json::json!([[4], [910], [920]]),
        ),
        ("history_adjustment", serde_json::json!([[611]])),
        ("history_adjustment_target", serde_json::json!([[1]])),
        ("import_run_stream", serde_json::json!([[2, 910]])),
    ] {
        let diff = changes
            .iter()
            .find(|d| d["table"] == format!("library.{table}"))
            .unwrap();
        assert_eq!(diff["mismatched_keys"], keys);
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
fn play_event_is_ours_matches_domain_by_primary_kind() {
    let hub = Hub::with_legacy(
        13,
        "INSERT INTO play_event
           (id, public_id, listener_id, recording_id, appearance_id, source_item_id,
            event_at_utc_ms, time_anchor, clock_basis, zone_basis, calendar_basis,
            not_before_ms, not_after_ms, evidence_class, outcome, counts, count_basis,
            play_rule_version, grouper_version, excluded, rev)
         VALUES
           (1, randomblob(16), 1, 1, 1, 3, 1794776400000, 'start', 'source_utc',
            'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 3),
           (2, randomblob(16), 1, 1, 1, 1, 1794776500000, 'start', 'hub_age',
            'captured', 'zone', NULL, NULL, 'observed', 'listened', 1, 'play_rule', 1, 6, 0, 7),
           (3, randomblob(16), 1, 1, 1, 1, 1794780004000, 'end', 'device_wall',
            'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'device_position', 1, 6, 0, 8),
           (4, randomblob(16), 1, NULL, NULL, NULL, 1794779920000, 'end', 'source_utc',
            'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'play_rule', 1, 6, 0, 8),
           (5, randomblob(16), 1, 1, 1, 1, NULL, 'none', 'none', 'none', 'none',
            1794780002000, 1794780006000, 'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 8);
         INSERT INTO play_event_observation (id, play_event_id, observation_id, role, rev)
         VALUES
           (1, 1, 1, 'primary', 3),
           (2, 2, 4, 'primary', 7),
           (3, 3, 900, 'primary', 8),
           (4, 4, 910, 'primary', 8),
           (5, 5, 920, 'primary', 8);",
    );
    output(hub.run(&[]), true);
    change_evidence(&hub.new, "UPDATE play_event SET is_ours=0 WHERE id=5");
    mismatches(&output(hub.run(&[]), false), "library.play_event");
    change_evidence(&hub.new, "UPDATE play_event SET is_ours=1 WHERE id=5");
    change_evidence(&hub.new, "UPDATE play_event SET is_ours=1 WHERE id=1");
    mismatches(&output(hub.run(&[]), false), "library.play_event");
}

#[test]
fn prunes_orphan_artists_credits_in_parity_across_versions() {
    let sql14 = "INSERT INTO artist
        (id, public_id, redirect_to_id, canonical_id, display_name, rev)
      VALUES
        (101, X'aa000000000040008000000000000101', NULL, 101, 'Silent Drift', 2),
        (102, X'aa000000000040008000000000000102', NULL, 102, 'Paper Anchor', 2);
      INSERT INTO artist_credit (id, display_text, rev) VALUES (102, 'Paper Anchor', 2);
      INSERT INTO artist_credit_name
        (id, artist_credit_id, position, artist_id, credited_name, rev)
      VALUES (102, 102, 0, 102, 'Paper Anchor', 2);";
    let sql15 = "INSERT INTO entity (id, kind, public_uuid, rev) VALUES
        (809, 'artist', X'aa000000000040008000000000000101', 2),
        (817, 'artist', X'aa000000000040008000000000000102', 2);
      INSERT INTO artist (id, public_id, display_name, rev) VALUES
        (809, X'aa000000000040008000000000000101', 'Silent Drift', 2),
        (817, X'aa000000000040008000000000000102', 'Paper Anchor', 2);
      INSERT INTO artist_credit (id, display_text, rev) VALUES (102, 'Paper Anchor', 2);
      INSERT INTO artist_credit_name
        (id, artist_credit_id, position, artist_id, credited_name, rev)
      VALUES (102, 102, 0, 817, 'Paper Anchor', 2);";
    for (schema, sql, e_bare, e_cred) in [
        (14, sql14, 809, 817),
        (15, sql15, 809, 817),
        (16, sql15, 809, 817),
    ] {
        let hub = Hub::with_legacy(schema, sql);
        let json = output(hub.run(&["--format", "json"]), true);
        let report: serde_json::Value = serde_json::from_str(&json).unwrap();
        let ledger = report["ledger"].as_object().unwrap();
        assert_eq!(ledger["library.entity pruned"], 2, "schema {schema}");
        assert_eq!(ledger["library.artist pruned"], 2, "schema {schema}");
        assert_eq!(ledger["library.artist_credit pruned"], 1, "schema {schema}");
        assert_eq!(
            ledger["library.artist_credit_name pruned"], 1,
            "schema {schema}"
        );

        // Re-inserting pruned rows in target must fail parity (no blanket ignore).
        change_evidence(
            &hub.new,
            &format!(
                "INSERT INTO entity VALUES
                   ({e_bare}, 'artist', X'aa000000000040008000000000000101', 2);
                 INSERT INTO artist (id, public_uuid, display_name, rev) VALUES
                   ({e_bare}, X'aa000000000040008000000000000101', 'Silent Drift', 2);
                 INSERT INTO entity VALUES
                   ({e_cred}, 'artist', X'aa000000000040008000000000000102', 2);
                 INSERT INTO artist (id, public_uuid, display_name, rev) VALUES
                   ({e_cred}, X'aa000000000040008000000000000102', 'Paper Anchor', 2);
                 INSERT INTO artist_credit VALUES (102, 'Paper Anchor', 2);
                 INSERT INTO artist_credit_name
                   VALUES (102, 102, 0, {e_cred}, 'Paper Anchor', '', 2);"
            ),
        );
        let failed = output(hub.run(&[]), false);
        for table in [
            "library.entity",
            "library.artist",
            "library.artist_credit",
            "library.artist_credit_name",
        ] {
            mismatches(&failed, table);
        }
    }
}

#[test]
fn preserves_referenced_artists_in_parity_for_every_condition() {
    let payload = concat!(
        "{\"v\":1,\"listener\":\"a1a1a1a1-a1a1-a1a1-a1a1-a1a1a1a1a1a1\",",
        "\"appearance\":\"71717171-7171-7171-7171-717171717171\",",
        "\"asset\":\"81818181-8181-8181-8181-818181818181\",\"copyKind\":\"master\",",
        "\"sourceItem\":\"91919191-9191-9191-9191-919191919191\",\"sourceRevision\":1,",
        "\"seekCount\":0,\"pauseCount\":0,\"contextKind\":\"artist\",",
        "\"contextRef\":\"aa000000-0000-4000-8000-000000000114\",\"shuffle\":false,",
        "\"listenId\":\"f0f0f0f0-f0f0-f0f0-f0f0-f0f0f0f0f050\",",
        "\"playedOnServer\":\"01010101-0101-0101-0101-010101010101\",",
        "\"startedAtMs\":1794776500000,\"startedMonoMs\":1000000,",
        "\"boot\":\"babababa-baba-baba-baba-babababababa\",\"startReason\":\"user_pick\",",
        "\"startPositionMs\":0,\"trackDurationMs\":200000,\"msPlayed\":100000,",
        "\"heardRanges\":[[0,100000]],\"maxPositionMs\":100000,\"endPositionMs\":100000,",
        "\"endReason\":\"stopped\",\"endedAtMs\":1794776600000,\"endedMonoMs\":1100000}"
    );
    let conflict_album = "{\"v\":1,\"contextKind\":\"album\",\
        \"contextRef\":\"aa000000-0000-4000-8000-000000000198\"}";
    let conflict_artist = "{\"v\":1,\"contextKind\":\"artist\",\
        \"contextRef\":\"aa000000-0000-4000-8000-000000000119\"}";
    let listen_album = concat!(
        "{\"v\":1,\"listener\":\"a1a1a1a1-a1a1-a1a1-a1a1-a1a1a1a1a1a1\",",
        "\"appearance\":\"71717171-7171-7171-7171-717171717171\",",
        "\"asset\":\"81818181-8181-8181-8181-818181818181\",\"copyKind\":\"master\",",
        "\"sourceItem\":\"91919191-9191-9191-9191-919191919191\",\"sourceRevision\":1,",
        "\"seekCount\":0,\"pauseCount\":0,\"contextKind\":\"album\",",
        "\"contextRef\":\"aa000000-0000-4000-8000-000000000119\",\"shuffle\":false,",
        "\"listenId\":\"f0f0f0f0-f0f0-f0f0-f0f0-f0f0f0f0f051\",",
        "\"playedOnServer\":\"01010101-0101-0101-0101-010101010101\",",
        "\"startedAtMs\":1794776500000,\"startedMonoMs\":1000000,",
        "\"boot\":\"babababa-baba-baba-baba-babababababa\",\"startReason\":\"user_pick\",",
        "\"startPositionMs\":0,\"trackDurationMs\":200000,\"msPlayed\":100000,",
        "\"heardRanges\":[[0,100000]],\"maxPositionMs\":100000,\"endPositionMs\":100000,",
        "\"endReason\":\"stopped\",\"endedAtMs\":1794776600000,\"endedMonoMs\":1100000}"
    );
    let rule_direct = concat!(
        "{\"list\":\"songs\",\"query\":{\"filter\":{\"version\":1,\"where\":",
        "{\"is\":\"by_artist\",\"artistId\":\"AA000000-0000-4000-8000-000000000115\"}}}}"
    );
    let rule_escaped = concat!(
        "{\"list\":\"songs\",\"query\":{\"text\":\"aa000000-0000-4000-8000-000000000199\",",
        "\"filter\":{\"version\":1,\"where\":{\"is\":\"all\",\"of\":[",
        "{\"is\":\"by_artist\",",
        "\"\\u0061rtistId\":\"\\u0061a000000-0000-4000-8000-000000000116\"},",
        "{\"is\":\"artists\",",
        "\"artistIds\":[\"art_aa000000000040008000000000000117\"]},",
        "{\"is\":\"with_artist\",",
        "\"artistId\":\"artist_aa000000000040008000000000000118\"},",
        "{\"is\":\"rated_at_least\",\"rating\":80,",
        "\"artistId\":\"aa000000-0000-4000-8000-000000000198\"}]}}}}"
    );
    let sql14 = format!(
        "INSERT INTO artist
           (id, public_id, redirect_to_id, canonical_id, display_name, rev)
         VALUES
           (101, X'aa000000000040008000000000000101', NULL, 101, 'Keep Picture', 2),
           (102, X'aa000000000040008000000000000102', NULL, 102, 'Keep Key', 2),
           (103, X'aa000000000040008000000000000103', NULL, 103, 'Keep Heard Direct', 2),
           (104, X'aa000000000040008000000000000104', NULL, 104, 'Keep Heard Lib', 2),
           (105, X'aa000000000040008000000000000105', NULL, 105, 'Keep Multi A', 2),
           (106, X'aa000000000040008000000000000106', NULL, 106, 'Keep Multi B', 2),
           (107, X'aa000000000040008000000000000107', NULL, 107, 'Keep Rec Credit', 2),
           (108, X'aa000000000040008000000000000108', NULL, 108, 'Keep Rel Credit', 2),
           (109, X'aa000000000040008000000000000109', NULL, 109, 'Keep Track Credit', 2),
           (110, X'aa000000000040008000000000000110', 111, 111, 'Keep Redirect From', 2),
           (111, X'aa000000000040008000000000000111', NULL, 111, 'Keep Redirect To', 2),
           (112, X'aa000000000040008000000000000112', NULL, 112, 'Keep Active Edit', 2),
           (113, X'aa000000000040008000000000000113', NULL, 113, 'Keep Withdrawn', 2),
           (114, X'aa000000000040008000000000000114', NULL, 114, 'Keep Listen Ctx', 2),
           (115, X'aa000000000040008000000000000115', NULL, 115, 'Keep Sync Rule', 2),
           (116, X'aa000000000040008000000000000116', NULL, 116, 'Keep Escaped', 2),
           (117, X'aa000000000040008000000000000117', NULL, 117, 'Keep Art Prefix', 2),
           (118, X'aa000000000040008000000000000118', NULL, 118, 'Keep Artist Pfx', 2),
           (119, X'aa000000000040008000000000000119', NULL, 119, 'Keep Conflict', 2),
           (198, X'aa000000000040008000000000000198', NULL, 198, 'Prune Wrong Pred', 2),
           (199, X'aa000000000040008000000000000199', NULL, 199, 'Prune Text Only', 2);
         INSERT INTO artist_credit (id, display_text, rev) VALUES
           (101, 'Keep Picture', 2),
           (105, 'Keep Multi A & Keep Multi B', 2),
           (107, 'Keep Rec Credit', 2),
           (108, 'Keep Rel Credit', 2),
           (109, 'Keep Track Credit', 2);
         INSERT INTO artist_credit_name
           (id, artist_credit_id, position, artist_id, credited_name, rev)
         VALUES
           (101, 101, 0, 101, 'Keep Picture', 2),
           (105, 105, 0, 105, 'Keep Multi A', 2),
           (106, 105, 1, 106, 'Keep Multi B', 2),
           (107, 107, 0, 107, 'Keep Rec Credit', 2),
           (108, 108, 0, 108, 'Keep Rel Credit', 2),
           (109, 109, 0, 109, 'Keep Track Credit', 2);
         INSERT INTO artist_picture
           (artist_id, kind, picture_id, folder_id, path, matched_by, rev)
         VALUES (101, 'portrait', 19, 1, '101/portrait.png', 'name', 2);
         INSERT INTO artist_key (key_kind, key_value, artist_id, normalizer_version, rev)
         VALUES ('name', 'keep key', 102, 1, 2);
         INSERT INTO heard_artist (id, artist_id, name_key, name, library_artist_id, rev) VALUES
           (103, 103, NULL, NULL, NULL, 2),
           (104, NULL, 'keep heard lib', 'Keep Heard Lib', 104, 2);
         INSERT INTO recording
           (id, public_id, redirect_to_id, canonical_id, display_title,
            display_artist_credit_id, rev)
         VALUES (50, X'ee000000000040008000000000000050', NULL, 50, 'Rec Ref', 107, 2);
         INSERT INTO release
           (id, public_id, release_group_id, redirect_to_id, canonical_id, display_title,
            display_artist_credit_id, rev)
         VALUES (50, X'ee000000000040008000000000000051', 1, NULL, 50, 'Rel Ref', 108, 2);
         INSERT INTO track_appearance
           (id, public_id, recording_id, release_id, redirect_to_id, canonical_id,
            display_title, display_artist_credit_id, rev)
         VALUES (50, X'ee000000000040008000000000000052', 50, 50, NULL, 50, 'Trk', 109, 2);
         INSERT INTO metadata_edit
           (id, entity_kind, entity_id, field, value, ordinal, actor_kind, edited_at_ms,
            withdrawn_at_ms, rev)
         VALUES
           (50, 'artist', 112, 'display_name', 'Edited', 0, 'person', 100, NULL, 2),
           (51, 'artist', 113, 'display_name', 'Withdrawn', 0, 'person', 100, 200, 2);
         INSERT INTO history_observation
           (id, endpoint_id, source_key, kind, source_item_id, listener_id, captured_at_utc_ms,
            received_at_utc_ms, zone_basis, payload_json, rev)
         VALUES
           (950, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f050', 'listen', 1, 1,
            1794776600000, 1794776601000, 'none', '{payload}', 7),
           (951, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f051', 'listen', 1, 1,
            1794776600000, 1794776601000, 'none', '{listen_album}', 7);
         INSERT INTO observation_listen
           (observation_id, played_on_server_id, source_revision_no, queued_appearance_id,
            audio_asset_id, copy_kind, started_at_utc_ms, ended_at_utc_ms, started_mono_ms,
            ended_mono_ms, boot_id, start_reason, start_position_ms, end_position_ms,
            max_position_ms, track_duration_ms, ms_played, heard_ranges_json,
            heard_ranges_approximate, seek_count, pause_count, end_reason,
            context_kind, context_ref, shuffle, rev)
         VALUES
           (950, 1, 1, 1, 1, 'master', 1794776500000, 1794776600000, 1000000, 1100000,
            X'babababababababababababababababa', 'user_pick', 0, 100000, 100000, 200000, 100000,
            '[[0,100000]]', 0, 0, 0, 'stopped', 'artist',
            X'aa000000000040008000000000000114', 0, 7),
           (951, 1, 1, 1, 1, 'master', 1794776500000, 1794776600000, 1000000, 1100000,
            X'babababababababababababababababa', 'user_pick', 0, 100000, 100000, 200000, 100000,
            '[[0,100000]]', 0, 0, 0, 'stopped', 'album',
            X'aa000000000040008000000000000119', 0, 7);
         INSERT INTO history_ingest_conflict
           (id, endpoint_id, source_key, existing_observation_id, payload_json,
            received_at_utc_ms, rev)
         VALUES
           (1, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f051', 951, '{conflict_album}',
            1794776602000, 7),
           (2, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f051', 951, '{conflict_artist}',
            1794776603000, 7);
         INSERT INTO sync_rule
           (id, public_id, target_id, role, position, query_json, unit, rev)
         VALUES
           (50, X'bb000000000040008000000000000050', 1, 'always', 1,
            '{rule_direct}', 'tracks', 8),
           (51, X'bb000000000040008000000000000051', 1, 'always', 2,
            '{rule_escaped}', 'tracks', 8);"
    );
    let hub14 = Hub::with_legacy(14, &sql14);
    let out14 = output(hub14.run(&["--format", "json"]), true);
    let r14: serde_json::Value = serde_json::from_str(&out14).unwrap();
    assert_eq!(r14["ledger"]["library.artist pruned"], 2);
    assert_eq!(r14["ledger"]["library.artist_credit pruned"], 0);

    let hub16 = Hub::with_legacy(
        16,
        "INSERT INTO entity (id, kind, public_uuid, rev) VALUES
           (961, 'artist', X'aa000000000040008000000000000120', 2),
           (969, 'artist', X'aa000000000040008000000000000121', 2),
           (977, 'artist', X'aa000000000040008000000000000122', 2),
           (985, 'artist', X'aa000000000040008000000000000123', 2),
           (993, 'artist', X'aa000000000040008000000000000124', 2),
           (1001, 'artist', X'aa000000000040008000000000000125', 2),
           (1009, 'artist', X'aa000000000040008000000000000126', 2),
           (1017, 'artist', X'aa000000000040008000000000000127', 2),
           (1025, 'artist', X'aa000000000040008000000000000128', 2);
         INSERT INTO artist (id, public_id, display_name, rev) VALUES
           (961, X'aa000000000040008000000000000120', 'Keep Origin Mem', 2),
           (969, X'aa000000000040008000000000000121', 'Keep Emptied Mem', 2),
           (977, X'aa000000000040008000000000000122', 'Keep Succ From', 2),
           (985, X'aa000000000040008000000000000123', 'Keep Succ To', 2),
           (993, X'aa000000000040008000000000000124', 'Keep Active Merge From', 2),
           (1001, X'aa000000000040008000000000000125', 'Keep Active Merge To', 2),
           (1009, X'aa000000000040008000000000000126', 'Keep Withdrawn Merge From', 2),
           (1017, X'aa000000000040008000000000000127', 'Keep Withdrawn Merge To', 2),
           (1025, X'aa000000000040008000000000000128', 'Keep Post15 Conflict', 2);
         INSERT INTO history_ingest_conflict
           (id, endpoint_id, source_key, existing_observation_id, payload_json,
            received_at_utc_ms, rev)
         VALUES
           (1, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f050', 900,
            '{\"v\":1,\"contextKind\":\"artist\",
              \"contextRef\":\"aa000000-0000-4000-8000-000000000128\"}',
            1794776603000, 7);
         INSERT INTO entity_origin_memory (entity_id, source_item_id, rev)
         VALUES (961, 1, 2);
         INSERT INTO entity_emptied_memory (entity_id, source_item_id, rev)
         VALUES (969, 1, 2);
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         VALUES (977, 'artist', 985, 2);
         INSERT INTO curation_decision
           (id, public_uuid, kind, decision_origin, actor_kind, record,
            withdraws_id, decided_at_ms, rev)
         VALUES
           (900, X'dd000000000040008000000000000900', 'entity_merge', 'actor', 'person',
            '{\"entityKind\":\"artist\",\"fromEntityId\":993,\"toEntityId\":1001}',
            NULL, 100, 2),
           (901, X'dd000000000040008000000000000901', 'entity_merge', 'actor', 'person',
            '{\"entityKind\":\"artist\",\"fromEntityId\":1009,\"toEntityId\":1017}',
            NULL, 100, 2),
           (902, X'dd000000000040008000000000000902', 'withdraw', 'actor', 'person',
            '{}', 901, 200, 2);",
    );
    let out16 = output(hub16.run(&["--format", "json"]), true);
    let r16: serde_json::Value = serde_json::from_str(&out16).unwrap();
    assert_eq!(r16["ledger"]["library.artist pruned"], 0);
    assert_eq!(r16["ledger"]["library.artist_credit pruned"], 0);
}

#[test]
fn preserves_server_playback_context_artists_in_parity() {
    let hub = Hub::with_legacy(
        16,
        "INSERT INTO entity (id, kind, public_uuid, rev) VALUES
           (961, 'artist', X'aa000000000040008000000000000130', 2),
           (969, 'artist', X'aa000000000040008000000000000131', 2),
           (977, 'artist', X'aa000000000040008000000000000132', 2);
         INSERT INTO artist (id, public_id, display_name, rev) VALUES
           (961, X'aa000000000040008000000000000130', 'Keep Queue Ctx', 2),
           (969, X'aa000000000040008000000000000131', 'Keep Staging Ctx', 2),
           (977, X'aa000000000040008000000000000132', 'Prune Album Ctx', 2);",
    );
    Connection::open(hub.old.join("server.db"))
        .unwrap()
        .execute_batch(
            "INSERT INTO queue_entry
               (id, player_pid, public_id, appearance_pid, position,
                context_kind, context_ref, added_at_ms)
             VALUES
               (1, X'01010101010101010101010101010101', X'11111111111140008000000000000001',
                X'22222222222240008000000000000001', 0, 'artist',
                X'aa000000000040008000000000000130', 1000),
               (2, X'01010101010101010101010101010101', X'11111111111140008000000000000002',
                X'22222222222240008000000000000002', 1, 'album',
                X'aa000000000040008000000000000132', 1001);
             INSERT INTO listen_staging
               (id, listen_id, listener_pid, played_on_server_pid, player_pid,
                appearance_pid, asset_pid, copy_kind, source_item_pid, source_revision_no,
                started_at_utc_ms, started_mono_ms, boot_id, start_reason,
                start_position_ms, track_duration_ms, context_kind, context_ref,
                shuffle, checkpoint_position_ms, checkpoint_at_ms)
             VALUES
               (1, X'33333333333340008000000000000001', X'44444444444440008000000000000001',
                X'01010101010101010101010101010101', X'01010101010101010101010101010101',
                X'55555555555540008000000000000001', X'66666666666640008000000000000001',
                'master', X'77777777777740008000000000000001', 1, 1000, 100,
                X'88888888888840008000000000000001', 'user_pick', 0, 200000, 'artist',
                X'aa000000000040008000000000000131', 0, 500, 1500);",
        )
        .unwrap();
    fs::remove_dir_all(&hub.new).unwrap();
    import_hub(&hub.old, &hub.new).unwrap();

    let json = output(hub.run(&["--format", "json"]), true);
    let report: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(report["ledger"]["library.artist pruned"], 1);
    hub.change("library.db", "DELETE FROM artist WHERE id = 961");
    mismatches(&output(hub.run(&[]), false), "library.artist");
}

#[test]
fn preserves_normalizer_version_from_v01_setting() {
    let hub = Hub::with_legacy(
        16,
        r#"UPDATE library_setting SET value_json = '{"extractor":1,"resolver":2,"normalizer":3}'
           WHERE key = 'identity.versions';"#,
    );
    output(hub.run(&[]), true);
    change_evidence(&hub.new, "UPDATE library_meta SET normalizer_version = 1");
    mismatches(&output(hub.run(&[]), false), "library.library_meta");

    let no_setting = Hub::with_legacy(
        16,
        "DELETE FROM library_setting WHERE key = 'identity.versions';",
    );
    output(no_setting.run(&[]), true);
}

#[test]
fn flags_inconsistent_placement_release_links() {
    let hub = Hub::new();
    hub.change(
        "library.db",
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (990, 'release_group', randomblob(16), 9),
                  (991, 'release', randomblob(16), 9);
         UPDATE placement SET release_id = 991, release_group_id = 990
           WHERE source_item_id = 3;",
    );
    let out = output(hub.run(&["--format", "json"]), false);
    let report: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        report["checks"]["v2 library placements sharing track_id agree on release_id"],
        false
    );
    assert_eq!(
        report["checks"]["v2 library placements with track_id agree with track.release_id"],
        false
    );

    let hub2 = Hub::new();
    hub2.change(
        "library.db",
        "INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (990, 'release_group', randomblob(16), 9);
         UPDATE placement SET release_group_id = 990 WHERE source_item_id = 3;",
    );
    let out2 = output(hub2.run(&["--format", "json"]), false);
    let report2: serde_json::Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(
        report2["checks"]["v2 library placements sharing release_id agree on release_group_id"],
        false
    );
}
