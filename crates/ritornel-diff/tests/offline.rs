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
        in_place(&mut library, 13).unwrap();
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

#[test]
fn restore_checks_both_durable_legs_and_rebuilt_rows() {
    let root = tempfile::tempdir().unwrap();
    let [source, backup, restored] = ["source", "backup", "restored"].map(|s| root.path().join(s));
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
            db.execute_batch("INSERT INTO server_setting VALUES (1,'test','1');")
                .unwrap();
        }
        drop(db);
        for dir in [&backup, &restored] {
            fs::copy(&path, dir.join(file)).unwrap();
        }
    }
    for dir in [&source, &restored] {
        Connection::open(dir.join("library.db"))
            .unwrap()
            .execute_batch("INSERT INTO artist_credit VALUES(7,'Invented',1)")
            .unwrap();
    }
    let check = || {
        Command::new(env!("CARGO_BIN_EXE_ritornel-diff"))
            .arg("restore")
            .arg("--source")
            .arg(&source)
            .arg("--backup")
            .arg(&backup)
            .arg("--restored")
            .arg(&restored)
            .output()
            .unwrap()
    };
    output(check(), true);
    Connection::open(backup.join("server.db"))
        .unwrap()
        .execute_batch("UPDATE server_setting SET value_json='2'")
        .unwrap();
    Connection::open(restored.join("library.db"))
        .unwrap()
        .execute_batch("UPDATE artist_credit SET display_text='Changed'")
        .unwrap();
    let out = output(check(), false);
    for label in [
        "source/backup server.server_setting",
        "backup/restored server.server_setting",
        "expected/restored library.artist_credit",
    ] {
        assert!(
            out.lines()
                .any(|s| s.starts_with(label) && s.contains("mismatched keys"))
        );
    }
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
    fs::set_permissions(hub.new.join("server.db"), fs::Permissions::from_mode(0o644)).unwrap();
    assert!(output(hub.run(&[]), false).contains("v2 server.db mode 0600: failed"));
}
