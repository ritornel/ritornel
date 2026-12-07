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

    /// What first start leaves behind on this fixture: current stamps, plays derived again,
    /// and the records and tracks of both files listed with their artists.
    fn start(&self) {
        change_evidence(
            &self.new,
            &format!(
                "UPDATE library_meta SET derived_schema_version={},
                    projected_catalog_revision=catalog_revision,history_rebuild_pending=0;
                UPDATE play_event SET grouper_version={},play_rule_version={};
                UPDATE artist SET listed=1 WHERE id IN (9,17);
                UPDATE release SET listed=1 WHERE id IN (12,20);
                UPDATE track SET listed=1 WHERE id IN (13,21);",
                ritornel_store::DERIVED_SCHEMA_VERSION,
                ritornel_domain::history::GROUPER_VERSION,
                ritornel_domain::history::PlayRule::CURRENT.version,
            ),
        );
    }

    fn after(&self, args: &[&str]) -> Output {
        self.run(&[&["--stage", "2"], args].concat())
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
    let json = output(hub.run(&["--format", "json"]), true);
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
fn credit_ids_may_be_reallocated() {
    let hub = Hub::new();
    hub.start();
    hub.change(
        "library.db",
        "PRAGMA foreign_keys=OFF;
        UPDATE artist_credit SET id=id+100;
        UPDATE artist_credit_name SET id=id+100,artist_credit_id=artist_credit_id+100;
        UPDATE recording SET display_artist_credit_id=display_artist_credit_id+100;
        UPDATE release SET display_artist_credit_id=display_artist_credit_id+100;
        UPDATE track SET display_artist_credit_id=display_artist_credit_id+100;",
    );
    output(hub.after(&[]), true);
    hub.change(
        "library.db",
        "UPDATE artist_credit_name SET join_phrase=' feat. ';",
    );
    assert!(output(hub.after(&[]), false).contains("display credits after first start: failed"));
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
fn refuses_libraries_not_at_v01_schema_13() {
    for schema in [12, 14] {
        let hub = Hub::at(schema);
        for stage in ["1", "2"] {
            let out = output(hub.run(&["--stage", stage]), false);
            assert!(out.contains(&format!("schema {schema}; only 13")), "{out}");
        }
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
    let hub = Hub::new();
    output(hub.run(&[]), true);
    let original = hub.dir.path().join("original.db");
    let library = hub.new.join("library.db");
    fs::copy(&library, &original).unwrap();
    for (rev, mutation) in [
        (1, "request_fingerprint=randomblob(32)"),
        (4, "result_json=NULL"),
        (4, "catalog_revision=0"),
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
        13,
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
        13,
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
        13,
        "UPDATE sync_object SET ended_at_ms=1794780010000,end_reason='replaced' WHERE id=1;
        INSERT INTO sync_object
            (id,target_id,epoch_id,appearance_id,source_item_id,source_revision_id,
             object_key,projection_key,size_bytes,sampled_hash,file_hash,written_at_ms,
             ended_at_ms,end_reason,rev)
        SELECT 2,target_id,epoch_id,2,2,2,'Glass Harbor/Harbor Fog/01 Salt Lantern.flac',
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
        SELECT 2,randomblob(16),run_id,target_id,1,'retag','metadata',2,2,2,2,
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
        UPDATE device SET ejected_at_ms=NULL;",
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

// Five v0.1 plays, one of each observation kind, on recording 1 and track 1.
const PLAYS: &str = "INSERT INTO play_event
       (id, public_id, listener_id, recording_id, appearance_id, source_item_id,
        event_at_utc_ms, time_anchor, clock_basis, zone_basis, calendar_basis,
        not_before_ms, not_after_ms, evidence_class, outcome, counts, count_basis,
        play_rule_version, grouper_version, excluded, rev)
     VALUES
       (1, randomblob(16), 1, 1, 1, 3, 1794776400000, 'start', 'source_utc',
        'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'source_verdict', 1, 5, 0, 3),
       (2, randomblob(16), 1, 1, 1, 1, 1794776500000, 'start', 'hub_age',
        'captured', 'zone', NULL, NULL, 'observed', 'listened', 1, 'play_rule', 1, 5, 0, 7),
       (3, randomblob(16), 1, 1, 1, 1, 1794780004000, 'end', 'device_wall',
        'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'device_position', 1, 5, 0, 8),
       (4, randomblob(16), 1, NULL, NULL, NULL, 1794779920000, 'end', 'source_utc',
        'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'play_rule', 1, 5, 0, 8),
       (5, randomblob(16), 1, 1, 1, 1, NULL, 'none', 'none', 'none', 'none',
        1794780002000, 1794780006000, 'observed', 'listened', 1, 'source_verdict', 1, 5, 0, 8);
     INSERT INTO play_event_observation (id, play_event_id, observation_id, role, rev)
     VALUES
       (1, 1, 1, 'primary', 3),
       (2, 2, 4, 'primary', 7),
       (3, 3, 900, 'primary', 8),
       (4, 4, 910, 'primary', 8),
       (5, 5, 920, 'primary', 8);";

#[test]
fn play_event_is_ours_matches_domain_by_primary_kind() {
    let hub = Hub::with_legacy(13, PLAYS);
    hub.start();
    output(hub.after(&[]), true);
    change_evidence(&hub.new, "UPDATE play_event SET is_ours=0 WHERE id=5");
    mismatches(
        &output(hub.after(&[]), false),
        "library.play_event is_ours after first start",
    );
    change_evidence(&hub.new, "UPDATE play_event SET is_ours=1 WHERE id=5");
    change_evidence(&hub.new, "UPDATE play_event SET is_ours=1 WHERE id=1");
    mismatches(
        &output(hub.after(&[]), false),
        "library.play_event is_ours after first start",
    );
}

#[test]
fn keeps_orphan_artists_in_parity_across_versions() {
    let hub = Hub::with_legacy(
        13,
        "INSERT INTO artist (id, public_id, redirect_to_id, canonical_id, display_name, rev)
        VALUES
          (101, X'aa000000000040008000000000000101', NULL, 101, 'Silent Drift', 2),
          (102, X'aa000000000040008000000000000102', NULL, 102, 'Paper Anchor', 2);
        INSERT INTO artist_credit (id, display_text, rev) VALUES (102, 'Paper Anchor', 2);
        INSERT INTO artist_credit_name
          (id, artist_credit_id, position, artist_id, credited_name, rev)
        VALUES (102, 102, 0, 102, 'Paper Anchor', 2);",
    );
    output(hub.run(&[]), true);
    hub.start();
    output(hub.after(&[]), true);
    change_evidence(
        &hub.new,
        "DELETE FROM artist_credit_name WHERE artist_credit_id = 102;
        DELETE FROM artist_credit WHERE id = 102;
        DELETE FROM artist WHERE id IN (809, 817);
        DELETE FROM entity WHERE id IN (809, 817);",
    );
    mismatches(&output(hub.run(&[]), false), "library.entity");
    assert!(output(hub.after(&[]), false).contains("entity kept after first start: failed"));
}

#[test]
fn preserves_normalizer_version_from_v01_setting() {
    let hub = Hub::with_legacy(
        13,
        r#"UPDATE library_setting SET value_json = '{"extractor":1,"resolver":2,"normalizer":2}'
           WHERE key = 'identity.versions';"#,
    );
    output(hub.run(&[]), true);
    change_evidence(&hub.new, "UPDATE library_meta SET normalizer_version = 3");
    mismatches(&output(hub.run(&[]), false), "library.library_meta");

    let no_setting = Hub::with_legacy(
        13,
        "DELETE FROM library_setting WHERE key = 'identity.versions';",
    );
    output(no_setting.run(&[]), true);
    change_evidence(
        &no_setting.new,
        "UPDATE library_meta SET normalizer_version = 1",
    );
    mismatches(&output(no_setting.run(&[]), false), "library.library_meta");
}

#[test]
fn flags_inconsistent_placement_release_links() {
    for (sql, check) in [
        (
            "UPDATE placement SET release_id = 20, release_group_id = 19 WHERE source_item_id = 3",
            "placement agrees with track.release_id",
        ),
        (
            "UPDATE placement SET release_group_id = 19 WHERE source_item_id = 3",
            "placement agrees with release.release_group_id",
        ),
    ] {
        let hub = Hub::new();
        hub.start();
        hub.change("library.db", sql);
        let out = output(hub.after(&[]), false);
        assert!(
            out.contains(&format!("{check} after first start: failed")),
            "{out}"
        );
    }
}

#[test]
fn stage_one_compares_catalog_references_by_uuid() {
    for (table, sql) in [
        (
            "library.placement",
            "UPDATE placement SET recording_id=18,track_id=21 WHERE source_item_id=1",
        ),
        (
            "library.device_object",
            "UPDATE device_object SET track_id=21",
        ),
    ] {
        let hub = Hub::new();
        change_evidence(&hub.new, sql);
        let out = output(hub.run(&[]), false);
        mismatches(&out, table);
        assert!(out.contains("library catalog foreign keys compared by UUID: ok"));
    }
}

#[test]
fn stage_two_accepts_simulated_first_start() {
    let hub = Hub::with_legacy(13, PLAYS);
    let before = output(hub.after(&[]), false);
    assert!(before.contains("library_meta derived schema current after first start: failed"));
    hub.start();
    let after = output(hub.after(&[]), true);
    assert!(after.contains("library.play_event kept after first start: ok"));
}

#[test]
fn stage_two_fails_named_checks() {
    for (sql, check) in [
        (
            "UPDATE play_event SET grouper_version=5 WHERE id=1",
            "play_event derived again",
        ),
        (
            "DELETE FROM play_event_observation WHERE play_event_id=2;
          DELETE FROM play_event WHERE id=2",
            "play_event kept",
        ),
        (
            "INSERT INTO entity VALUES(1000,'artist',randomblob(16),9)",
            "entity none minted",
        ),
        (
            "UPDATE artist_credit_name SET artist_id=17 WHERE artist_id=9",
            "display credits",
        ),
        (
            "UPDATE track SET display_track_number=2 WHERE id=13",
            "track structure",
        ),
        (
            "UPDATE release SET release_group_id=19 WHERE id=12",
            "release grouping",
        ),
        (
            "UPDATE placement SET method='user' WHERE source_item_id=1",
            "placement",
        ),
        (
            "DELETE FROM entity_successor",
            "entity_successor keeps v0.1 redirects",
        ),
        (
            "UPDATE library_meta SET history_rebuild_pending=1",
            "library_meta history rebuilt",
        ),
    ] {
        let hub = Hub::with_legacy(13, PLAYS);
        hub.start();
        change_evidence(&hub.new, &format!("PRAGMA foreign_keys=OFF; {sql}"));
        let out = output(hub.after(&[]), false);
        assert!(
            out.contains(&format!("{check} after first start: failed")),
            "{sql}\n{out}"
        );
    }
}

#[test]
fn stage_two_reports_display_drift() {
    let hub = Hub::new();
    hub.start();
    change_evidence(
        &hub.new,
        "UPDATE track SET display_title='Changed' WHERE id=13",
    );
    let out = output(hub.after(&[]), false);
    mismatches(&out, "library.track display after first start");
    assert!(out.contains("library.track structure after first start: ok"));
}

#[test]
fn stage_two_classifies_successors_of_empty_entities() {
    // An empty v0.1 release: no tracks, no placements and no plays.
    let hub = Hub::with_legacy(
        13,
        "INSERT INTO release (id, public_id, release_group_id, canonical_id, rev)
        VALUES (3, X'63636363636363636363636363636363', 2, 3, 2);",
    );
    hub.start();
    output(hub.after(&[]), true);
    change_evidence(
        &hub.new,
        "INSERT INTO entity_successor VALUES (28, 'release', 20, 9)",
    );
    let out = output(hub.after(&[]), false);
    assert!(out.contains("entity_successor added only for empty entities after first start: ok"));
    mismatches(
        &out,
        "library.entity_successor added for empty entities after first start",
    );
    change_evidence(&hub.new, "UPDATE release SET listed=1 WHERE id=28");
    let out = output(hub.after(&[]), false);
    assert!(
        out.contains("entity_successor added only for empty entities after first start: failed")
    );
    for live in [
        "INSERT INTO entity_successor VALUES (12, 'release', 20, 9)",
        "INSERT INTO entity_successor VALUES (10, 'recording', 18, 9)",
    ] {
        let hub = Hub::with_legacy(13, PLAYS);
        hub.start();
        change_evidence(&hub.new, live);
        let out = output(hub.after(&[]), false);
        assert!(
            out.contains(
                "entity_successor added only for empty entities after first start: failed"
            ),
            "{live}"
        );
    }
}

/// Two name-only artists, each with a name-only record.
const HEARD: &str = "INSERT INTO heard_artist
        (id, artist_id, name_key, name, library_artist_id, rev)
    VALUES (1, NULL, 'alpha', 'Alpha', NULL, 2), (2, NULL, 'beta', 'Beta', NULL, 2);
    INSERT INTO heard_album
        (id, release_group_id, heard_artist_id, name_key, name, library_group_id, rev)
    VALUES (1, NULL, 1, 'night', 'Night', NULL, 2), (2, NULL, 2, 'day', 'Day', NULL, 2);";

/// Two empty v0.1 releases, 28 and 36 in v0.2, and an empty record, 27.
const EMPTY: &str = "INSERT INTO release_group (id, public_id, rev)
    VALUES (3, X'53535353535353535353535353535353', 2);
    INSERT INTO release (id, public_id, release_group_id, canonical_id, rev)
    VALUES (3, X'63636363636363636363636363636363', 2, 3, 2),
        (4, X'64646464646464646464646464646464', 2, 4, 2);";

fn after_start_fails(hub: &Hub, sql: &str, check: &str) {
    change_evidence(&hub.new, &format!("PRAGMA foreign_keys=OFF; {sql}"));
    let out = output(hub.after(&[]), false);
    assert!(
        out.contains(&format!("{check} after first start: failed")),
        "{sql}\n{out}"
    );
}

mod stage_two {
    use super::*;

    fn started(legacy: &str) -> Hub {
        let hub = Hub::with_legacy(13, legacy);
        hub.start();
        output(hub.after(&[]), true);
        hub
    }

    #[test]
    fn entity_kept_needs_kind_row_with_same_uuid() {
        for sql in [
            "DELETE FROM artist WHERE id=17",
            "DELETE FROM release_group WHERE id=11",
            "UPDATE release_group SET public_uuid=randomblob(16) WHERE id=19",
            "UPDATE track SET public_uuid=randomblob(16) WHERE id=13",
        ] {
            after_start_fails(&started(""), sql, "entity kept");
        }
    }

    #[test]
    fn successor_on_entity_listed_by_v01_fails() {
        after_start_fails(
            &started(""),
            "UPDATE artist SET listed=0 WHERE id=17;
            INSERT INTO entity_successor VALUES (17,'artist',9,9)",
            "entity_successor added only for empty entities",
        );
    }

    #[test]
    fn successor_on_artist_credited_on_live_track_fails() {
        let hub = started(
            "INSERT INTO artist (id, public_id, redirect_to_id, canonical_id, display_name, rev)
            VALUES (103, X'aa000000000040008000000000000103', NULL, 103, 'Side Player', 2);
            INSERT INTO artist_credit (id, display_text, rev)
            VALUES (103, 'Moss Arcade feat. Side Player', 2);
            INSERT INTO artist_credit_name
                (id, artist_credit_id, position, artist_id, credited_name, join_phrase, rev)
            VALUES (103, 103, 0, 1, 'Moss Arcade', ' feat. ', 2),
                (104, 103, 1, 103, 'Side Player', '', 2);
            UPDATE track_appearance SET display_artist_credit_id=103 WHERE id=1;",
        );
        after_start_fails(
            &hub,
            "INSERT INTO entity_successor VALUES (825,'artist',9,9)",
            "entity_successor added only for empty entities",
        );
    }

    #[test]
    fn successor_on_artist_credited_on_albumless_recording_fails() {
        let hub = started(
            "INSERT INTO artist (id, public_id, redirect_to_id, canonical_id, display_name, rev)
            VALUES (105, X'aa000000000040008000000000000105', NULL, 105, 'Loose Take', 2);
            INSERT INTO artist_credit (id, display_text, rev) VALUES (105, 'Loose Take', 2);
            INSERT INTO artist_credit_name
                (id, artist_credit_id, position, artist_id, credited_name, join_phrase, rev)
            VALUES (105, 105, 0, 105, 'Loose Take', '', 2);
            INSERT INTO recording
                (id, public_id, redirect_to_id, canonical_id, display_title,
                display_artist_credit_id, rev)
            VALUES (105, X'aa000000000040008000000000000205', NULL, 105, 'Loose', 105, 2);
            INSERT INTO source_item (id, public_id, source_instance_id, item_kind, provider_key,
                current_revision_id, current_recording_id, size_bytes, mtime_ms,
                missing_since_ms, retired_at_ms, first_seen_at_ms, rev)
            VALUES (105, X'aa000000000040008000000000000305', 1, 'file', 'Loose Take/Loose.flac',
                NULL, 105, 1000, 1794776400000, NULL, NULL, 1794776400000, 2);
            INSERT INTO assignment (id, source_item_id, recording_id, appearance_id,
                decision_id, effective_from_ms, superseded_at_ms, superseded_by_id, rev)
            VALUES (105, 105, 105, NULL, 1, 1794776410000, NULL, NULL, 2);",
        );
        after_start_fails(
            &hub,
            "INSERT INTO entity_successor VALUES (841,'artist',9,9)",
            "entity_successor added only for empty entities",
        );
    }

    #[test]
    fn successor_on_record_only_heard_fails() {
        for heard in [
            "INSERT INTO heard_album
                (id, release_group_id, heard_artist_id, name_key, name, library_group_id, rev)
            VALUES (3, NULL, 1, 'empty', 'Empty', 3, 2)",
            "INSERT INTO heard_album
                (id, release_group_id, heard_artist_id, name_key, name, library_group_id, rev)
            VALUES (3, 3, NULL, NULL, NULL, NULL, 2)",
        ] {
            let hub = started(&format!("{EMPTY} {HEARD} {heard}"));
            after_start_fails(
                &hub,
                "INSERT INTO entity_successor VALUES (27,'release_group',11,9)",
                "entity_successor added only for empty entities",
            );
        }
    }

    #[test]
    fn successors_take_one_hop() {
        for sql in [
            "INSERT INTO entity_successor VALUES (28,'release',36,9),(36,'release',28,9)",
            "INSERT INTO entity_successor VALUES (28,'release',36,9),(36,'release',20,9)",
            "INSERT INTO entity_successor VALUES (9,'artist',17,9)",
        ] {
            after_start_fails(&started(EMPTY), sql, "entity_successor single hop");
        }
    }

    #[test]
    fn plays_need_one_primary_observation() {
        for sql in [
            "DELETE FROM play_event_observation",
            "UPDATE play_event_observation SET role='corroborating' WHERE id=1",
            "UPDATE play_event_observation SET play_event_id=1 WHERE id=2",
        ] {
            after_start_fails(
                &started(PLAYS),
                sql,
                "play_event has one primary observation",
            );
        }
    }

    #[test]
    fn regrouped_observations_are_drift() {
        let hub = started(PLAYS);
        change_evidence(
            &hub.new,
            "INSERT INTO play_event_observation VALUES (6,1,4,'corroborating',7,'echo')",
        );
        let out = output(hub.after(&[]), false);
        mismatches(&out, "library.play_event_observation after first start");
        assert!(out.contains("play_event has one primary observation after first start: ok"));
    }

    #[test]
    fn name_only_heard_identities_stay_distinct() {
        for (sql, table) in [
            (
                "UPDATE heard_artist SET name_key='gamma' WHERE id=1;
                UPDATE heard_artist SET name_key='alpha' WHERE id=2;
                UPDATE heard_artist SET name_key='beta' WHERE id=1;",
                "library.heard_artist",
            ),
            (
                "UPDATE heard_album SET heard_artist_id=2 WHERE id=1",
                "library.heard_album",
            ),
        ] {
            let hub = started(HEARD);
            change_evidence(&hub.new, sql);
            mismatches(
                &output(hub.after(&[]), false),
                &format!("{table} after first start"),
            );
        }
    }

    #[test]
    fn placement_compares_across_albums() {
        after_start_fails(
            &started(""),
            "UPDATE placement SET across_albums=1-across_albums WHERE source_item_id=1",
            "library.placement",
        );
    }

    #[test]
    fn server_scope_is_refused() {
        let hub = Hub::new();
        let out = Command::new(env!("CARGO_BIN_EXE_ritornel-diff"))
            .arg("server")
            .arg("--v1")
            .arg(hub.old.join("server.db"))
            .arg("--v2")
            .arg(hub.new.join("server.db"))
            .args(["--stage", "2"])
            .output()
            .unwrap();
        assert!(output(out, false).contains("stage 2 compares library.db only"));
    }
}

#[test]
fn stage_one_resolves_curation_ids_to_uuids() {
    // Swapped UUIDs keep `library.entity` a match, but the edits and exclusions now name the
    // other recording.
    let hub = Hub::new();
    output(hub.run(&[]), true);
    change_evidence(
        &hub.new,
        "UPDATE entity SET public_uuid=randomblob(16) WHERE id=10;
        UPDATE entity SET public_uuid=X'41414141414141414141414141414141' WHERE id=18;
        UPDATE entity SET public_uuid=X'42424242424242424242424242424242' WHERE id=10;",
    );
    let out = output(hub.run(&[]), false);
    mismatches(&out, "library.curation_decision");
    assert!(
        !out.lines()
            .any(|l| l.starts_with("library.entity:") && l.contains("mismatched")),
        "{out}"
    );
}

#[test]
fn stage_one_rejects_malformed_curation_ids() {
    for id in [
        "(SELECT hex(public_uuid) FROM entity WHERE id=json_extract(record,'$.recordingId'))",
        "999999",
    ] {
        let hub = Hub::new();
        output(hub.run(&[]), true);
        change_evidence(
            &hub.new,
            &format!(
                "UPDATE curation_decision SET record=json_set(record,'$.recordingId',{id})
                WHERE kind='exclude'"
            ),
        );
        mismatches(&output(hub.run(&[]), false), "library.curation_decision");
    }
}
