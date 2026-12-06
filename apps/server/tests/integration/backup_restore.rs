//! End-to-end tests for durable-only online backups, Last.fm credential
//! omission/warnings, and atomic offline `ritornel-server restore`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    DevicesAddFolder, DevicesGet, DevicesSet, DevicesSync, HistoryRebuild, HistoryRecent, JobsGet,
    LibraryCreate, LibraryEditMetadata, LibraryScan, LibrarySetRating, ListOpen, PlaybackGet,
    PlaybackPlay, QueueEdit, ServerBackup, SourcesAdd, SourcesItems, SourcesList,
};
use ritornel_client::contract::{
    AddDeviceFolderParams, BackupParams, CONTRACT_VERSION, ClientKind, CommandId, DeviceActivity,
    DeviceParams, DeviceSyncParams, EditMetadataParams, Event, HelloParams, HistoryRebuildParams,
    HistoryRecentParams, JobGetParams, LibraryCreateParams, ListKind, ListOpenParams,
    MetadataField, MetadataTarget, NoParams, PlaySource, PlaybackGetParams, PlaybackPlayParams,
    PlaybackStatus, Query, QueueClearParams, QueueEditParams, RatingSetParams, RecordingId,
    ScanStartParams, SourceId, SourcesAddParams, SourcesItemsParams, SyncRuleId, TokenRole, Topic,
    TrackId,
};
use ritornel_engine::backup::sha256_file;
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_server::{Bounds, HeldDir, Listen, Output, PlaybackRun, Run, Server};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::support::{Scratch, album, bounded, key};

fn restore_cmd(backup: &Path, data_dir: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_ritornel-server"))
        .arg("restore")
        .arg(backup)
        .arg("--data-dir")
        .arg(data_dir)
        .env_remove("RITORNEL_DATA_DIR")
        .env_remove("SCROBL_API_KEY")
        .env_remove("SCROBL_API_SECRET")
        .output()
        .unwrap()
}

fn hello() -> HelloParams {
    HelloParams {
        presence: None,
        name: "backup-restore-test".to_owned(),
        kind: ClientKind::Cli,
        version: "1".to_owned(),
        contract_version: CONTRACT_VERSION,
        min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
    }
}

async fn connect_and_hello(server: &Server) -> Client {
    let (out, inc) = server.connect_in_memory(TokenRole::Owner);
    let client = Client::over_memory(out, inc);
    client.hello(&hello()).await.unwrap();
    client
}

fn assert_clean_sqlite_dir(dir: &Path) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .to_ascii_lowercase();
        assert!(
            !name.ends_with("-wal") && !name.ends_with("-shm") && !name.ends_with("-journal"),
            "unexpected sidecar in {dir:?}: {name}"
        );
    }
    for db_name in ["server.db", "library.db"] {
        let db = Connection::open(dir.join(db_name)).unwrap();
        let integrity: String = db
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok", "{db_name} integrity_check");
        let mut fk = db.prepare("PRAGMA foreign_key_check").unwrap();
        let fk_has_row = fk.query([]).unwrap().next().unwrap().is_some();
        assert!(!fk_has_row, "{db_name} foreign_key_check failed");
    }
}

async fn run_scan(client: &mut Client, source_id: SourceId) {
    client.subscribe(&[Topic::Jobs]).await.unwrap();
    let job = client
        .call::<LibraryScan>(&ScanStartParams {
            command_id: key().into(),
            source_id,
        })
        .await
        .unwrap()
        .job;
    loop {
        if let Event::Jobs(event) = client.next_event().await.unwrap().unwrap()
            && event.job.job_id == job.job_id
            && event.job.state.ended()
        {
            break;
        }
    }
    client.unsubscribe(&[Topic::Jobs]).await.unwrap();
}

async fn seed_real_library(
    client: &mut Client,
    folder: &Path,
    retag_for_superseded: bool,
) -> (TrackId, RecordingId) {
    client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    let source = client
        .call::<SourcesAdd>(&SourcesAddParams {
            command_id: key().into(),
            name: "music".to_owned(),
            path: folder.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap()
        .source;
    run_scan(client, source.source_id).await;
    if retag_for_superseded {
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/a.retagged.mp3");
        std::fs::copy(fixture, folder.join("Tin Weather/03.mp3")).unwrap();
        run_scan(client, source.source_id).await;
    }

    let songs = client
        .call::<SourcesItems>(&SourcesItemsParams {
            path: folder.join("Tin Weather").to_str().unwrap().to_owned(),
        })
        .await
        .unwrap()
        .tracks;
    assert_eq!(songs.len(), 3);
    (songs[0].track_id, songs[0].recording_id.unwrap())
}

#[test]
fn durable_online_backup_offline_restore_three_way_equivalence() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-3way-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let folder = album(&scratch);

        let held = HeldDir::take(data_dir.clone()).unwrap();
        let run = Run {
            backup_dir: Some(backup_place.clone()),
            playback: PlaybackRun {
                output: Some(Output::Null { speed: 500 }),
                ..PlaybackRun::default()
            },
            ..Run::default()
        };
        let server = Server::start_run(
            held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&server).await;
        let (track_id, recording_id) = seed_real_library(&mut client, &folder, false).await;
        client
            .call::<LibrarySetRating>(&RatingSetParams {
                command_id: key().into(),
                recording_id,
                rating: Some(80),
            })
            .await
            .unwrap();
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![track_id],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        loop {
            let recent = client
                .call::<HistoryRecent>(&HistoryRecentParams {
                    before: None,
                    limit: Some(10),
                })
                .await
                .unwrap();
            if !recent.plays.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        client
            .call::<QueueEdit>(&QueueEditParams::Clear(QueueClearParams {
                player_id: None,
                command_id: key().into(),
                expected_revision: None,
            }))
            .await
            .unwrap();
        loop {
            let pb = client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if pb.status == PlaybackStatus::Stopped {
                break;
            }
            tokio::task::yield_now().await;
        }
        let config_text = "log_level = \"info\"\n";
        std::fs::write(data_dir.join("config.toml"), config_text).unwrap();

        let backed_up = client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed_up.backup.path.as_deref().unwrap()).to_path_buf();
        let taken_at_ms = backed_up.backup.at;
        assert!(backup_path.is_dir());
        drop(client);
        server.stop().await.unwrap();

        let source_snap = scratch.0.join("source-snap");
        let expected_dir = scratch.0.join("expected-snap");
        for dst in [&source_snap, &expected_dir] {
            std::fs::create_dir(dst).unwrap();
            for file in ["server.db", "library.db"] {
                std::fs::copy(data_dir.join(file), dst.join(file)).unwrap();
            }
        }
        // `server.backup` records `backup.last` in `source` AFTER taking the backup snapshot.
        let src_srv = Connection::open(source_snap.join("server.db")).unwrap();
        let recorded: String = src_srv
            .query_row(
                "SELECT value_json FROM server_setting WHERE key = 'backup.last'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(recorded.contains(&taken_at_ms.to_string()), "{recorded}");
        src_srv
            .execute("DELETE FROM server_setting WHERE key = 'backup.last'", [])
            .unwrap();
        drop(src_srv);

        // Build `expected_dir` directly from `source` (not by calling restore): derived
        // projections keep source's own data, normalizing historical `rev` stamps to `backup_rev`.
        let exp_srv = Connection::open(expected_dir.join("server.db")).unwrap();
        exp_srv
            .execute("DELETE FROM server_setting WHERE key = 'backup.last'", [])
            .unwrap();
        drop(exp_srv);
        let exp_lib = Connection::open(expected_dir.join("library.db")).unwrap();
        let backup_rev: i64 = exp_lib
            .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        for table in [
            "artist",
            "artist_credit",
            "artist_credit_name",
            "recording",
            "release_group",
            "release",
            "track",
            "entity_successor",
            "source_item_facts",
            "heard_artist",
            "heard_album",
            "play_event",
            "play_event_observation",
            "play_event_artist",
            "play_event_album",
        ] {
            exp_lib
                .execute(&format!("UPDATE {table} SET rev = ?1"), [backup_rev])
                .unwrap();
        }
        drop(exp_lib);

        let restored_dir = scratch.0.join("restored-data");
        std::fs::create_dir(&restored_dir).unwrap();
        let output = restore_cmd(&backup_path, &restored_dir);
        assert!(
            output.status.success(),
            "restore failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(restored_dir.join("config.toml")).unwrap(),
            config_text
        );
        assert_clean_sqlite_dir(&restored_dir);

        // Full 3-way durable + scrobble-protection + derived + FTS5 parity via ritornel-diff.
        let report = ritornel_diff::restore(
            &source_snap,
            &backup_path,
            &restored_dir,
            Some(&expected_dir),
        )
        .unwrap();
        assert!(report.clean(), "3-way parity failed:\n{report}");

        // Restored directory starts cleanly and serves catalog + history.
        let restored_held = HeldDir::take(restored_dir.clone()).unwrap();
        let restored_server = Server::start_with(
            restored_held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
        )
        .await
        .unwrap();
        let r_client = connect_and_hello(&restored_server).await;
        let list = r_client
            .call::<ListOpen>(&ListOpenParams {
                kind: ListKind::Albums,
                query: Query::default(),
                window: None,
                replaces: None,
            })
            .await
            .unwrap();
        assert_eq!(list.total, 1);
        let history = r_client
            .call::<HistoryRecent>(&HistoryRecentParams {
                before: None,
                limit: Some(10),
            })
            .await
            .unwrap();
        assert!(!history.plays.is_empty());
        drop(r_client);
        restored_server.stop().await.unwrap();
    }));
}

#[test]
fn online_backup_succeeds_under_concurrent_writes_without_busy() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-conc-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let folder = album(&scratch);

        let held = HeldDir::take(data_dir.clone()).unwrap();
        let run = Run {
            backup_dir: Some(backup_place.clone()),
            ..Run::default()
        };
        let server = Server::start_run(
            held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let mut setup = connect_and_hello(&server).await;
        let (_, recording_id) = seed_real_library(&mut setup, &folder, false).await;
        drop(setup);

        let writer_client = connect_and_hello(&server).await;
        let backup_client = connect_and_hello(&server).await;
        let done = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicU32::new(0));
        let done_w = Arc::clone(&done);
        let count_w = Arc::clone(&count);
        let writer = tokio::spawn(async move {
            let mut n = 0u32;
            while !done_w.load(Ordering::Acquire) {
                let rating = if n.is_multiple_of(2) { 60 } else { 80 };
                writer_client
                    .call::<LibrarySetRating>(&RatingSetParams {
                        command_id: key().into(),
                        recording_id,
                        rating: Some(rating),
                    })
                    .await
                    .unwrap();
                n += 1;
                count_w.store(n, Ordering::Release);
                tokio::task::yield_now().await;
            }
        });
        while count.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
        let writes_before = count.load(Ordering::Acquire);
        let backed_up = backup_client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let writes_after = count.load(Ordering::Acquire);
        assert!(
            writes_after > writes_before,
            "writer did not overlap with online backup ({writes_before} -> {writes_after})"
        );
        done.store(true, Ordering::Release);
        writer.await.unwrap();
        let backup_path = Path::new(backed_up.backup.path.as_deref().unwrap()).to_path_buf();
        drop(backup_client);
        server.stop().await.unwrap();

        let restored_dir = scratch.0.join("restored-conc");
        let output = restore_cmd(&backup_path, &restored_dir);
        assert!(
            output.status.success(),
            "restore failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_clean_sqlite_dir(&restored_dir);
    }));
}

async fn create_minimal_backup(scratch: &Scratch) -> PathBuf {
    let data_dir = scratch.data_dir();
    let backup_place = scratch.0.join("backups-place");
    std::fs::create_dir(&backup_place).unwrap();
    let held = HeldDir::take(data_dir).unwrap();
    let server = Server::start_run(
        held,
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        Run {
            backup_dir: Some(backup_place),
            ..Run::default()
        },
    )
    .await
    .unwrap();
    let client = connect_and_hello(&server).await;
    client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    let backed_up = client
        .call::<ServerBackup>(&BackupParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    let backup_path = Path::new(backed_up.backup.path.as_deref().unwrap()).to_path_buf();
    drop(client);
    server.stop().await.unwrap();
    backup_path
}

#[test]
fn restore_refuses_nonempty_target_cleanly() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-restore-nonempty-");
        let backup_path = create_minimal_backup(&scratch).await;
        let nonempty = scratch.0.join("nonempty");
        std::fs::create_dir(&nonempty).unwrap();
        std::fs::write(nonempty.join("keep.txt"), "stay").unwrap();
        let out = restore_cmd(&backup_path, &nonempty);
        assert!(!out.status.success());
        assert_eq!(
            std::fs::read_to_string(nonempty.join("keep.txt")).unwrap(),
            "stay"
        );
        assert!(!nonempty.join("server.db").exists());
    }));
}

#[test]
fn restore_refuses_partial_backup_folder() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-restore-partial-");
        let backup_path = create_minimal_backup(&scratch).await;
        let partial_dir = scratch.0.join("ritornel-backup-2026-01-01-000000.partial");
        std::fs::rename(&backup_path, &partial_dir).unwrap();
        let partial_target = scratch.0.join("partial-target");
        let out = restore_cmd(&partial_dir, &partial_target);
        assert!(!out.status.success());
        assert!(!partial_target.exists());
    }));
}

#[test]
fn restore_refuses_corrupt_server_db_digest_or_payload() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-restore-corrupt-");
        let backup_path = create_minimal_backup(&scratch).await;

        let mut srv_bytes = std::fs::read(backup_path.join("server.db")).unwrap();
        srv_bytes[0] ^= 0xff;
        std::fs::write(backup_path.join("server.db"), srv_bytes).unwrap();
        let corrupt_target = scratch.0.join("corrupt-target");
        let out = restore_cmd(&backup_path, &corrupt_target);
        assert!(!out.status.success());
        assert!(!corrupt_target.exists());

        let mut manifest: Value =
            serde_json::from_slice(&std::fs::read(backup_path.join("backup.json")).unwrap())
                .unwrap();
        manifest["digests"]["server.db"] =
            json!(sha256_file(&backup_path.join("server.db")).unwrap());
        std::fs::write(
            backup_path.join("backup.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let post_stage_target = scratch.0.join("post-stage-target");
        let out = restore_cmd(&backup_path, &post_stage_target);
        assert!(!out.status.success());
        assert!(!post_stage_target.exists());
        for entry in std::fs::read_dir(&scratch.0).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !(name.starts_with(".ritornel-restore") && !name.ends_with(".lock")),
                "lingering stage: {name}"
            );
        }
    }));
}

#[cfg(feature = "lastfm")]
#[test]
fn missing_lastfm_credentials_warn_loudly() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-lfm-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();

        let held = HeldDir::take(data_dir.clone()).unwrap();
        let secret_key = "invented_api_key_999";
        let secret_val = "invented_api_secret_888";
        std::fs::write(
            data_dir.join("lastfm.env"),
            format!("SCROBL_API_KEY={secret_key}\nSCROBL_API_SECRET={secret_val}\n"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                data_dir.join("lastfm.env"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let server = Server::start_run(
            held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                backup_dir: Some(backup_place.clone()),
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let client = connect_and_hello(&server).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backed = client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client);
        server.stop().await.unwrap();

        // Inject an active Last.fm session into backup's server.db (simulating signed-in hub)
        // and confirm `restore` emits a loud warning when API credentials are absent.
        assert!(!backup_path.join("lastfm.env").exists());
        let b_srv = Connection::open(backup_path.join("server.db")).unwrap();
        b_srv
            .execute(
                "INSERT INTO service_session
                   (service, service_account_uuid, account_name, secret_session_key,
                    subscriber, signed_in_at_ms, scrobble_from_ms, sign_in_again)
                 VALUES ('lastfm', zeroblob(16), 'demo-listener', 'sk-demo', 0, 100, NULL, 0)",
                [],
            )
            .unwrap();
        drop(b_srv);
        // Update backup.json digest for modified server.db so digest check passes.
        let mut manifest: Value =
            serde_json::from_slice(&std::fs::read(backup_path.join("backup.json")).unwrap())
                .unwrap();
        manifest["digests"]["server.db"] =
            json!(ritornel_engine::backup::sha256_file(&backup_path.join("server.db")).unwrap());
        std::fs::write(
            backup_path.join("backup.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let restored_dir = scratch.0.join("restored-lfm");
        let output = restore_cmd(&backup_path, &restored_dir);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("warning:"),
            "expected loud warning: {stderr}"
        );
        assert!(stderr.contains("SCROBL_API_KEY"), "{stderr}");
        assert!(stderr.contains("SCROBL_API_SECRET"), "{stderr}");
        assert!(stderr.contains("lastfm.env"), "{stderr}");

        // Without credentials, starting on restored dir marks lastfm.status unconfigured.
        let r_held = HeldDir::take(restored_dir).unwrap();
        let r_srv = Server::start_with(
            r_held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
        )
        .await
        .unwrap();
        let r_client = connect_and_hello(&r_srv).await;
        let status = r_client.call_raw("lastfm.status", json!({})).await.unwrap();
        assert_eq!(status["available"], true);
        assert_eq!(status["configured"], false);
        assert_eq!(status["account"], "demo-listener");
        assert!(
            status["import"]["off"]
                .as_str()
                .unwrap()
                .contains("API key and secret")
        );
        drop(r_client);
        r_srv.stop().await.unwrap();
    }));
}

#[test]
fn superseded_facts_recover_on_restore() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-edge-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let folder = album(&scratch);

        let held = HeldDir::take(data_dir.clone()).unwrap();
        let run = Run {
            backup_dir: Some(backup_place.clone()),
            ..Run::default()
        };
        let server = Server::start_run(
            held,
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run.clone(),
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&server).await;
        seed_real_library(&mut client, &folder, true).await;
        let backed = client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client);
        server.stop().await.unwrap();

        // 1. All superseded source_item_facts restore cleanly,
        //    emptied dormant track is not guessed, and ritornel_diff parity holds.
        let source_snap = scratch.0.join("retagged-source-snap");
        let expected_dir = scratch.0.join("retagged-expected-snap");
        for dst in [&source_snap, &expected_dir] {
            std::fs::create_dir(dst).unwrap();
            for file in ["server.db", "library.db"] {
                std::fs::copy(data_dir.join(file), dst.join(file)).unwrap();
            }
            Connection::open(dst.join("server.db"))
                .unwrap()
                .execute("DELETE FROM server_setting WHERE key = 'backup.last'", [])
                .unwrap();
        }
        let exp_lib = Connection::open(expected_dir.join("library.db")).unwrap();
        let backup_rev: i64 = exp_lib
            .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        for table in [
            "artist",
            "artist_credit",
            "artist_credit_name",
            "recording",
            "release_group",
            "release",
            "track",
            "entity_successor",
            "source_item_facts",
            "heard_artist",
            "heard_album",
            "play_event",
            "play_event_observation",
            "play_event_artist",
            "play_event_album",
        ] {
            exp_lib
                .execute(&format!("UPDATE {table} SET rev = ?1"), [backup_rev])
                .unwrap();
        }
        drop(exp_lib);

        let restored = scratch.0.join("restored-retagged");
        let out = restore_cmd(&backup_path, &restored);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report =
            ritornel_diff::restore(&source_snap, &backup_path, &restored, Some(&expected_dir))
                .unwrap();
        assert!(report.clean(), "retagged 3-way parity failed:\n{report}");
        let r_lib = Connection::open(restored.join("library.db")).unwrap();
        let rev_count: i64 = r_lib
            .query_row("SELECT count(*) FROM source_item_revision", [], |r| {
                r.get(0)
            })
            .unwrap();
        let facts_count: i64 = r_lib
            .query_row("SELECT count(*) FROM source_item_facts", [], |r| r.get(0))
            .unwrap();
        assert!(rev_count > 3 && rev_count == facts_count);
        let tracks: i64 = r_lib
            .query_row("SELECT count(*) FROM track", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tracks, 4);
        let (dormant_tid, dormant_pub): (i64, Vec<u8>) = r_lib
            .query_row(
                "SELECT id, public_id FROM track
                 WHERE id NOT IN (SELECT track_id FROM placement WHERE track_id IS NOT NULL)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        drop(r_lib);

        // Move the original a.mp3 back to Tin Weather/03.mp3 on the restored library and rescan:
        // dormant appearance ID and public_id are recovered rather than allocating a new track row.
        let returned_audio =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/a.mp3");
        std::fs::copy(returned_audio, folder.join("Tin Weather/03.mp3")).unwrap();
        let ret_srv = Server::start_run(
            HeldDir::take(restored.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run.clone(),
        )
        .await
        .unwrap();
        let mut ret_client = connect_and_hello(&ret_srv).await;
        // Find the existing "music" source from the running server and scan the returned file.
        let src_id = ret_client
            .call::<SourcesList>(&NoParams {})
            .await
            .unwrap()
            .sources
            .into_iter()
            .find(|s| s.name == "music")
            .unwrap()
            .source_id;
        run_scan(&mut ret_client, src_id).await;
        drop(ret_client);
        ret_srv.stop().await.unwrap();
        let post_lib = Connection::open(restored.join("library.db")).unwrap();
        let (recovered_tid, recovered_pub): (i64, Vec<u8>) = post_lib
            .query_row(
                "SELECT t.id, t.public_id FROM track t
                 JOIN placement p ON p.track_id = t.id
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key LIKE '%03.mp3'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(recovered_tid, dormant_tid);
        assert_eq!(recovered_pub, dormant_pub);
    }));
}

#[test]
fn unassigned_released_library_restores() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-released-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let folder = album(&scratch);
        let run = Run {
            backup_dir: Some(backup_place),
            ..Run::default()
        };
        let srv = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run.clone(),
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&srv).await;
        seed_real_library(&mut client, &folder, false).await;
        drop(client);
        srv.stop().await.unwrap();

        Connection::open(data_dir.join("server.db"))
            .unwrap()
            .execute(
                "UPDATE server_identity SET role = 'unassigned', library_uuid = NULL WHERE id = 1",
                [],
            )
            .unwrap();
        Connection::open(data_dir.join("library.db"))
            .unwrap()
            .execute(
                "UPDATE library_meta SET hub_server_id = NULL WHERE id = 1",
                [],
            )
            .unwrap();
        let srv2 = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let client2 = connect_and_hello(&srv2).await;
        let backed_rel = client2
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let rel_path = Path::new(backed_rel.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client2);
        srv2.stop().await.unwrap();

        let rel_manifest: Value =
            serde_json::from_slice(&std::fs::read(rel_path.join("backup.json")).unwrap()).unwrap();
        assert_eq!(
            rel_manifest["schemas"]["library"],
            json!(ritornel_engine::LIBRARY_SCHEMA_VERSION)
        );
        assert!(rel_manifest["libraryId"].is_string());
        let rel_restored = scratch.0.join("restored-released");
        let out = restore_cmd(&rel_path, &rel_restored);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rel_db = Connection::open(rel_restored.join("library.db")).unwrap();
        let hub_id: Option<i64> = rel_db
            .query_row(
                "SELECT hub_server_id FROM library_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hub_id, None);
        drop(rel_db);
    }));
}

#[test]
fn curated_merges_restore_with_three_way_parity() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-curated-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let tin_dir = album(&scratch);
        let extra_dir = scratch.0.join("extra-music");
        let night_dir = extra_dir.join("Night Drives");
        let plain_dir = extra_dir.join("Plain Album");
        std::fs::create_dir_all(&night_dir).unwrap();
        std::fs::create_dir_all(&plain_dir).unwrap();
        let audio = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        std::fs::copy(audio.join("b.compilation.flac"), night_dir.join("01.flac")).unwrap();
        std::fs::copy(audio.join("b.no-artist.flac"), plain_dir.join("01.flac")).unwrap();
        std::fs::copy(audio.join("a.retagged.mp3"), plain_dir.join("02.mp3")).unwrap();
        let device_dir = scratch.0.join("sync-device");
        std::fs::create_dir(&device_dir).unwrap();

        let run = Run {
            backup_dir: Some(backup_place),
            playback: PlaybackRun {
                output: Some(Output::Null { speed: 500 }),
                ..PlaybackRun::default()
            },
            ..Run::default()
        };
        let server = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run.clone(),
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&server).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let src_tin = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "tin".to_owned(),
                path: tin_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source;
        run_scan(&mut client, src_tin.source_id).await;
        let src_extra = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "extra".to_owned(),
                path: extra_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source;
        run_scan(&mut client, src_extra.source_id).await;

        let tin_songs = client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: tin_dir.join("Tin Weather").to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .tracks;
        let plain_songs = client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: plain_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .tracks;
        assert_eq!(plain_songs.len(), 2);

        // Record a real play on tin_dir/01.flac (a.flac, Moss Arcade / Tin Weather) so
        // history_adjustment to retired tin_dir/02.flac (b.flac, merged onto art_moss) keeps IDs 1.
        let play_target = client
            .call::<SourcesItems>(&SourcesItemsParams {
                path: tin_dir
                    .join("Tin Weather/01.flac")
                    .to_str()
                    .unwrap()
                    .to_owned(),
            })
            .await
            .unwrap()
            .tracks[0]
            .track_id;
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![play_target],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        loop {
            let recent = client
                .call::<HistoryRecent>(&HistoryRecentParams {
                    before: None,
                    limit: Some(10),
                })
                .await
                .unwrap();
            if !recent.plays.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        client
            .call::<QueueEdit>(&QueueEditParams::Clear(QueueClearParams {
                player_id: None,
                command_id: key().into(),
                expected_revision: None,
            }))
            .await
            .unwrap();
        loop {
            if client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap()
                .status
                == PlaybackStatus::Stopped
            {
                break;
            }
            tokio::task::yield_now().await;
        }

        // Sync tracks to a folder device so `device_object` and `sync_action` lock track IDs.
        let added_dev = client
            .call::<DevicesAddFolder>(&AddDeviceFolderParams {
                command_id: key().into(),
                path: device_dir.to_str().unwrap().to_owned(),
                name: "pocket".to_owned(),
                purpose: None,
            })
            .await
            .unwrap();
        let dev_id = added_dev.device.device_id;
        let wait_device = async |c: &Client, min_rev: u64| loop {
            let got = c
                .call::<DevicesGet>(&DeviceParams { device_id: dev_id })
                .await
                .unwrap();
            if got.device.activity == DeviceActivity::Idle
                && got.device.connection.attached
                && let Some(plan) = got.plan
                && plan.plan_revision >= min_rev
            {
                return plan.plan_revision;
            }
            tokio::task::yield_now().await;
        };
        let initial_rev = wait_device(&client, 0).await;
        let set_rules = serde_json::from_value(json!({
            "commandId": CommandId::from(key()),
            "deviceId": dev_id,
            "rules": [{
                "syncRuleId": SyncRuleId::from(key()),
                "role": "in_order",
                "list": "songs",
                "query": {},
                "unit": "tracks",
            }],
        }))
        .unwrap();
        client.call::<DevicesSet>(&set_rules).await.unwrap();
        let plan_rev = wait_device(&client, initial_rev + 1).await;
        let started = client
            .call::<DevicesSync>(&DeviceSyncParams {
                command_id: key().into(),
                device_id: dev_id,
                plan_revision: plan_rev,
                begin_again: true,
                accept_cut: false,
                skip_retags: false,
            })
            .await
            .unwrap();
        loop {
            let job = client
                .call::<JobsGet>(&JobGetParams {
                    job_id: started.job.job_id,
                })
                .await
                .unwrap()
                .job;
            if job.state.ended() {
                break;
            }
            tokio::task::yield_now().await;
        }

        // Overwrite tin_dir/02.flac (b.flac, 660Hz, Moss Arcade / Tin Weather) with a.retagged.ogg
        // (440Hz Vorbis, distinct audio & tags) after sync so b.flac's track is retired with
        // release_id = Tin Weather for history_adjustment without touching recording 2's artist;
        // overwrite 02.mp3 (Another Name Entirely) with a.flac.
        std::fs::copy(
            audio.join("a.retagged.ogg"),
            tin_dir.join("Tin Weather/02.flac"),
        )
        .unwrap();
        std::fs::copy(audio.join("a.flac"), plain_dir.join("02.mp3")).unwrap();
        run_scan(&mut client, src_tin.source_id).await;
        run_scan(&mut client, src_extra.source_id).await;
        drop(client);
        server.stop().await.unwrap();

        // Add artist merge (Various Artists -> Moss Arcade), release_group_choice on live
        // Night Drives -> Tin Weather's group, group_presentation, group_preferred_release,
        // and history_adjustment pointing to the retired track.
        let lib = Connection::open(data_dir.join("library.db")).unwrap();
        let rev: i64 = lib
            .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        let mut releases: Vec<(i64, i64, String)> = lib
            .prepare(
                "SELECT id, release_group_id, coalesce(display_title, '') FROM release ORDER BY id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        releases.sort_by_key(|r| r.0);
        let (r_tin, g_tin, _) = releases
            .iter()
            .find(|r| r.2 == "Tin Weather")
            .unwrap()
            .clone();
        let (r_night, _, _) = releases
            .iter()
            .find(|r| r.2 == "Night Drives")
            .unwrap()
            .clone();
        let (r_field, _, _) = releases
            .iter()
            .find(|r| r.2 == "Field Notes")
            .unwrap()
            .clone();
        let art_moss: i64 = lib
            .query_row(
                "SELECT id FROM artist WHERE display_name = 'Moss Arcade' ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let art_various: i64 = lib
            .query_row(
                "SELECT id FROM artist WHERE display_name = 'Various Artists' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let retired_track_id: i64 = lib
            .query_row(
                "SELECT d.track_id FROM device_object d
                 JOIN track t ON t.id = d.track_id
                 WHERE t.release_id IS NOT NULL
                   AND t.id NOT IN (SELECT track_id FROM placement WHERE track_id IS NOT NULL)
                 ORDER BY d.id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let retired_rec_id: i64 = lib
            .query_row(
                "SELECT recording_id FROM track WHERE id = ?1",
                [retired_track_id],
                |r| r.get(0),
            )
            .unwrap();
        let obs_id: i64 = lib
            .query_row("SELECT id FROM history_observation LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        lib.execute_batch(&format!(
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
             VALUES
               (randomblob(16), 'entity_merge', 'actor', 'person',
                '{{\"entityKind\":\"artist\",\"fromEntityId\":{art_various},\
                 \"toEntityId\":{art_moss}}}',
                1000, {rev}),
               (randomblob(16), 'entity_merge', 'actor', 'person',
                '{{\"entityKind\":\"release\",\"fromEntityId\":{r_night},\
                 \"toEntityId\":{r_tin}}}',
                1000, {rev}),
               (randomblob(16), 'release_group_choice', 'actor', 'person',
                '{{\"releaseGroupId\":{g_tin},\"releaseId\":{r_field}}}',
                1000, {rev}),
               (randomblob(16), 'group_presentation', 'actor', 'person',
                '{{\"releaseGroupId\":{g_tin},\"presentation\":\"expanded\"}}',
                1000, {rev}),
               (randomblob(16), 'group_preferred_release', 'actor', 'person',
                '{{\"releaseGroupId\":{g_tin},\"releaseId\":{r_tin}}}',
                1000, {rev});
             INSERT INTO history_observation
               (endpoint_id, external_key, kind, listener_id, captured_at_utc_ms,
                received_at_utc_ms, zone_basis, record_version, record, rev)
             VALUES
               ((SELECT id FROM history_endpoint WHERE kind = 'manual'), randomblob(16),
                'correction', 1, 1000, 1000, 'none', 1, '{{}}', {rev});
             INSERT INTO history_adjustment
               (observation_id, verb, recording_id, track_id, rev)
             VALUES
               (last_insert_rowid(), 'set_recording', {retired_rec_id}, {retired_track_id}, {rev});
             INSERT INTO history_adjustment_target
               (adjustment_id, target_observation_id, rev)
             VALUES (last_insert_rowid(), {obs_id}, {rev});
             UPDATE library_meta SET catalog_revision = catalog_revision + 1 WHERE id = 1;"
        ))
        .unwrap();
        drop(lib);

        // Restart so server settles artist merge + curated groups + edited metadata + plays.
        let srv2 = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let client2 = connect_and_hello(&srv2).await;
        client2
            .call::<LibraryEditMetadata>(&EditMetadataParams {
                command_id: key().into(),
                target: MetadataTarget::Recording {
                    recording_id: tin_songs[0].recording_id.unwrap(),
                },
                field: MetadataField::Title,
                value: Some("Curated Song Title".to_owned()),
            })
            .await
            .unwrap();
        client2
            .call::<HistoryRebuild>(&HistoryRebuildParams {
                command_id: key().into(),
                dry_run: false,
            })
            .await
            .unwrap();
        let backed = client2
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client2);
        srv2.stop().await.unwrap();

        let source_snap = scratch.0.join("curated-source-snap");
        let expected_dir = scratch.0.join("curated-expected-snap");
        for dst in [&source_snap, &expected_dir] {
            std::fs::create_dir(dst).unwrap();
            for file in ["server.db", "library.db"] {
                std::fs::copy(data_dir.join(file), dst.join(file)).unwrap();
            }
            Connection::open(dst.join("server.db"))
                .unwrap()
                .execute("DELETE FROM server_setting WHERE key = 'backup.last'", [])
                .unwrap();
        }
        let exp_lib = Connection::open(expected_dir.join("library.db")).unwrap();
        let backup_rev: i64 = exp_lib
            .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        for table in [
            "artist",
            "artist_credit",
            "artist_credit_name",
            "recording",
            "release_group",
            "release",
            "track",
            "entity_successor",
            "source_item_facts",
            "heard_artist",
            "heard_album",
            "play_event",
            "play_event_observation",
            "play_event_artist",
            "play_event_album",
        ] {
            exp_lib
                .execute(&format!("UPDATE {table} SET rev = ?1"), [backup_rev])
                .unwrap();
        }
        drop(exp_lib);

        let restored_dir = scratch.0.join("curated-restored");
        let out = restore_cmd(&backup_path, &restored_dir);
        assert!(
            out.status.success(),
            "curated restore failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report = ritornel_diff::restore(
            &source_snap,
            &backup_path,
            &restored_dir,
            Some(&expected_dir),
        )
        .unwrap();
        assert!(report.clean(), "curated 3-way parity failed:\n{report}");
    }));
}

#[test]
fn interrupted_restore_recovers_on_retry() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-kill-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let folder = album(&scratch);

        let server = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                backup_dir: Some(backup_place),
                playback: PlaybackRun {
                    output: Some(Output::Null { speed: 500 }),
                    ..PlaybackRun::default()
                },
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&server).await;
        let (track_id, _) = seed_real_library(&mut client, &folder, false).await;
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![track_id],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        loop {
            let recent = client
                .call::<HistoryRecent>(&HistoryRecentParams {
                    before: None,
                    limit: Some(10),
                })
                .await
                .unwrap();
            if !recent.plays.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        client
            .call::<QueueEdit>(&QueueEditParams::Clear(QueueClearParams {
                player_id: None,
                command_id: key().into(),
                expected_revision: None,
            }))
            .await
            .unwrap();
        loop {
            if client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap()
                .status
                == PlaybackStatus::Stopped
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(client);
        server.stop().await.unwrap();

        // Clone the real listen observation so rebuild_history takes long enough to interrupt.
        let lib = Connection::open(data_dir.join("library.db")).unwrap();
        lib.execute_batch(
            "WITH RECURSIVE cnt(n) AS (
               SELECT 1 UNION ALL SELECT n + 1 FROM cnt WHERE n < 15000
             )
             INSERT INTO history_observation
               (endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_utc_ms, received_at_utc_ms, played_at_ms, zone_name,
                zone_basis, utc_offset_minutes, local_date, local_hour,
                record_version, record, rev)
             SELECT o.endpoint_id, randomblob(16), o.kind, o.source_item_id, o.listener_id,
                    o.captured_at_utc_ms + n, o.received_at_utc_ms + n, o.played_at_ms + n,
                    o.zone_name, o.zone_basis, o.utc_offset_minutes, o.local_date, o.local_hour,
                    o.record_version, o.record, o.rev
             FROM history_observation o
             CROSS JOIN cnt
             WHERE o.id = (SELECT min(id) FROM history_observation WHERE kind = 'listen');",
        )
        .unwrap();
        drop(lib);

        let srv2 = Server::start_run(
            HeldDir::take(data_dir).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                backup_dir: Some(scratch.0.join("backups-place")),
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let client2 = connect_and_hello(&srv2).await;
        let backed = client2
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client2);
        srv2.stop().await.unwrap();

        let target = scratch.0.join("killed-target");
        let mut child = Command::new(env!("CARGO_BIN_EXE_ritornel-server"))
            .arg("restore")
            .arg(&backup_path)
            .arg("--data-dir")
            .arg(&target)
            .env_remove("RITORNEL_DATA_DIR")
            .env_remove("SCROBL_API_KEY")
            .env_remove("SCROBL_API_SECRET")
            .spawn()
            .unwrap();
        let mut saw_stage = false;
        while child.try_wait().unwrap().is_none() {
            if std::fs::read_dir(&scratch.0).unwrap().any(|e| {
                e.unwrap()
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with(".ritornel-restore-") && n.ends_with(".partial"))
            }) {
                saw_stage = true;
                let _ = child.kill();
                break;
            }
            std::thread::yield_now();
        }
        let _ = child.wait();
        assert!(saw_stage, "child finished before mid-stage kill");
        assert!(!target.exists(), "killed restore must leave target absent");

        // Retry succeeds cleanly and sweeps abandoned staging/work dirs left by killed child.
        let retry = restore_cmd(&backup_path, &target);
        assert!(
            retry.status.success(),
            "retry restore failed: {}",
            String::from_utf8_lossy(&retry.stderr)
        );
        assert_clean_sqlite_dir(&target);
        for entry in std::fs::read_dir(&scratch.0).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !(name.starts_with(".ritornel-restore") && !name.ends_with(".lock")),
                "abandoned restore temp entry remained: {name}"
            );
        }
    }));
}

#[test]
fn dormant_device_track_preserves_recording_on_restore() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-dormant-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let music_dir = scratch.0.join("music");
        std::fs::create_dir(&music_dir).unwrap();
        let audio = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        std::fs::copy(audio.join("a.flac"), music_dir.join("a.flac")).unwrap();
        std::fs::copy(audio.join("b.no-artist.flac"), music_dir.join("b.flac")).unwrap();
        let device_dir = scratch.0.join("sync-device");
        std::fs::create_dir(&device_dir).unwrap();

        let run = Run {
            backup_dir: Some(backup_place),
            ..Run::default()
        };
        let server = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run.clone(),
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&server).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let src = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "music".to_owned(),
                path: music_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source;
        run_scan(&mut client, src.source_id).await;

        let dev_id = client
            .call::<DevicesAddFolder>(&AddDeviceFolderParams {
                command_id: key().into(),
                path: device_dir.to_str().unwrap().to_owned(),
                name: "pocket".to_owned(),
                purpose: None,
            })
            .await
            .unwrap()
            .device
            .device_id;
        let wait_device = async |c: &Client, min_rev: u64| loop {
            let got = c
                .call::<DevicesGet>(&DeviceParams { device_id: dev_id })
                .await
                .unwrap();
            if got.device.activity == DeviceActivity::Idle
                && got.device.connection.attached
                && let Some(plan) = got.plan
                && plan.plan_revision >= min_rev
            {
                return plan.plan_revision;
            }
            tokio::task::yield_now().await;
        };
        let init_rev = wait_device(&client, 0).await;
        let set_rules = serde_json::from_value(json!({
            "commandId": CommandId::from(key()),
            "deviceId": dev_id,
            "rules": [{
                "syncRuleId": SyncRuleId::from(key()),
                "role": "in_order",
                "list": "songs",
                "query": {},
                "unit": "tracks",
            }],
        }))
        .unwrap();
        client.call::<DevicesSet>(&set_rules).await.unwrap();
        let plan_rev = wait_device(&client, init_rev + 1).await;
        let started = client
            .call::<DevicesSync>(&DeviceSyncParams {
                command_id: key().into(),
                device_id: dev_id,
                plan_revision: plan_rev,
                begin_again: true,
                accept_cut: false,
                skip_retags: false,
            })
            .await
            .unwrap();
        loop {
            let job = client
                .call::<JobsGet>(&JobGetParams {
                    job_id: started.job.job_id,
                })
                .await
                .unwrap()
                .job;
            if job.state.ended() {
                break;
            }
            tokio::task::yield_now().await;
        }

        // Overwrite a.flac with b.no-artist.flac (distinct Salt Road / 660Hz audio) so scan
        // retires a.flac's track while device_object/sync_action retain its track ID.
        std::fs::copy(audio.join("b.no-artist.flac"), music_dir.join("a.flac")).unwrap();
        run_scan(&mut client, src.source_id).await;
        drop(client);
        server.stop().await.unwrap();

        let lib = Connection::open(data_dir.join("library.db")).unwrap();
        let rev: i64 = lib
            .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        let (track_a, rec_a): (i64, i64) = lib
            .query_row(
                "SELECT t.id, t.recording_id
                 FROM device_object d
                 JOIN track t ON t.id = d.track_id
                 JOIN entity_origin_memory m ON m.entity_id = t.id
                 JOIN source_item si ON si.id = m.source_item_id
                 WHERE si.provider_key LIKE '%a.flac'
                 LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let rec_b: i64 = lib
            .query_row(
                "SELECT t.recording_id FROM track t
                 JOIN placement p ON p.track_id = t.id
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key LIKE '%b.flac' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(rec_a, rec_b, "test requires distinct recordings A and B");
        // Merge a.flac's original recording A into b.flac's recording B AFTER a.flac retired.
        lib.execute_batch(&format!(
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
             VALUES
               (randomblob(16), 'entity_merge', 'actor', 'person',
                '{{\"entityKind\":\"recording\",\"fromEntityId\":{rec_a},\
                 \"toEntityId\":{rec_b}}}',
                1000, {rev});
             UPDATE library_meta SET catalog_revision = catalog_revision + 1 WHERE id = 1;"
        ))
        .unwrap();
        drop(lib);

        let srv2 = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run.clone(),
        )
        .await
        .unwrap();
        let client2 = connect_and_hello(&srv2).await;
        // Let the attached device finish its startup plan preview before snapshotting `server.db`.
        wait_device(&client2, plan_rev).await;
        let backed = client2
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client2);
        srv2.stop().await.unwrap();

        let source_snap = scratch.0.join("dormant-source-snap");
        let expected_dir = scratch.0.join("dormant-expected-snap");
        for dst in [&source_snap, &expected_dir] {
            std::fs::create_dir(dst).unwrap();
            for file in ["server.db", "library.db"] {
                std::fs::copy(data_dir.join(file), dst.join(file)).unwrap();
            }
            Connection::open(dst.join("server.db"))
                .unwrap()
                .execute("DELETE FROM server_setting WHERE key = 'backup.last'", [])
                .unwrap();
        }
        let exp_lib = Connection::open(expected_dir.join("library.db")).unwrap();
        let backup_rev: i64 = exp_lib
            .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        for table in [
            "artist",
            "artist_credit",
            "artist_credit_name",
            "recording",
            "release_group",
            "release",
            "track",
            "entity_successor",
            "source_item_facts",
        ] {
            exp_lib
                .execute(&format!("UPDATE {table} SET rev = ?1"), [backup_rev])
                .unwrap();
        }
        drop(exp_lib);

        let restored = scratch.0.join("dormant-restored");
        let out = restore_cmd(&backup_path, &restored);
        assert!(
            out.status.success(),
            "dormant restore failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report =
            ritornel_diff::restore(&source_snap, &backup_path, &restored, Some(&expected_dir))
                .unwrap();
        assert!(report.clean(), "dormant 3-way parity failed:\n{report}");

        let restored_lib = Connection::open(restored.join("library.db")).unwrap();
        let restored_rec_a: i64 = restored_lib
            .query_row(
                "SELECT recording_id FROM track WHERE id = ?1",
                [track_a],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            restored_rec_a, rec_a,
            "device-only dormant track must preserve original recording {rec_a}, not {rec_b}"
        );
        drop(restored_lib);

        // Move a.flac back to its original path on the restored server and rescan:
        // the dormant track appearance ID is recovered rather than allocating a new row.
        std::fs::copy(audio.join("a.flac"), music_dir.join("a.flac")).unwrap();
        let ret_srv = Server::start_run(
            HeldDir::take(restored.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let mut ret_client = connect_and_hello(&ret_srv).await;
        let ret_src = ret_client
            .call::<SourcesList>(&NoParams {})
            .await
            .unwrap()
            .sources
            .into_iter()
            .find(|s| s.name == "music")
            .unwrap()
            .source_id;
        run_scan(&mut ret_client, ret_src).await;
        drop(ret_client);
        ret_srv.stop().await.unwrap();
        let post_lib = Connection::open(restored.join("library.db")).unwrap();
        let recovered_track_a: i64 = post_lib
            .query_row(
                "SELECT p.track_id FROM placement p
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.provider_key LIKE '%a.flac'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            recovered_track_a, track_a,
            "moving a.flac back must recover dormant track {track_a}"
        );
    }));
}

fn strip_mp3_tags(mp3: &[u8]) -> Vec<u8> {
    let mut start = 0usize;
    if mp3.len() >= 10 && &mp3[..3] == b"ID3" {
        let sz = ((u32::from(mp3[6] & 0x7f)) << 21)
            | ((u32::from(mp3[7] & 0x7f)) << 14)
            | ((u32::from(mp3[8] & 0x7f)) << 7)
            | u32::from(mp3[9] & 0x7f);
        start = 10 + sz as usize;
    }
    let mut end = mp3.len();
    if end >= start + 128 && &mp3[end - 128..end - 125] == b"TAG" {
        end -= 128;
    }
    mp3[start..end].to_vec()
}

fn mp3_with_tags(
    base_mp3: &[u8],
    title: &str,
    artist: &str,
    album: &str,
    album_artist: &str,
) -> Vec<u8> {
    let mut body_start = 0usize;
    if base_mp3.len() >= 10 && &base_mp3[..3] == b"ID3" {
        let sz = ((u32::from(base_mp3[6] & 0x7f)) << 21)
            | ((u32::from(base_mp3[7] & 0x7f)) << 14)
            | ((u32::from(base_mp3[8] & 0x7f)) << 7)
            | u32::from(base_mp3[9] & 0x7f);
        body_start = 10 + sz as usize;
    }
    let mut body_end = base_mp3.len();
    if body_end >= body_start + 128 && &base_mp3[body_end - 128..body_end - 125] == b"TAG" {
        body_end -= 128;
    }
    let mut frames = Vec::new();
    for (tag, val) in [
        (b"TIT2", title),
        (b"TPE1", artist),
        (b"TALB", album),
        (b"TPE2", album_artist),
    ] {
        let payload_len = 1 + val.len();
        frames.extend_from_slice(tag);
        frames.extend_from_slice(&(payload_len as u32).to_be_bytes());
        frames.extend_from_slice(&[0u8, 0u8, 3u8]); // flags=0, encoding=UTF-8
        frames.extend_from_slice(val.as_bytes());
    }
    let fsz = frames.len() as u32;
    let synch = [
        ((fsz >> 21) & 0x7f) as u8,
        ((fsz >> 14) & 0x7f) as u8,
        ((fsz >> 7) & 0x7f) as u8,
        (fsz & 0x7f) as u8,
    ];
    let mut out = Vec::with_capacity(10 + frames.len() + (body_end - body_start));
    out.extend_from_slice(b"ID3\x03\x00\x00");
    out.extend_from_slice(&synch);
    out.extend_from_slice(&frames);
    out.extend_from_slice(&base_mp3[body_start..body_end]);
    out
}

async fn sync_all_tracks_to_folder(client: &mut Client, device_dir: &Path) -> u64 {
    let added = client
        .call::<DevicesAddFolder>(&AddDeviceFolderParams {
            command_id: key().into(),
            path: device_dir.to_str().unwrap().to_owned(),
            name: "pocket".to_owned(),
            purpose: None,
        })
        .await
        .unwrap();
    let dev_id = added.device.device_id;
    let wait_device = async |c: &Client, min_rev: u64| loop {
        let got = c
            .call::<DevicesGet>(&DeviceParams { device_id: dev_id })
            .await
            .unwrap();
        if got.device.activity == DeviceActivity::Idle
            && got.device.connection.attached
            && let Some(plan) = got.plan
            && plan.plan_revision >= min_rev
        {
            return plan.plan_revision;
        }
        tokio::task::yield_now().await;
    };
    let initial = wait_device(client, 0).await;
    let set_rules = serde_json::from_value(json!({
        "commandId": CommandId::from(key()),
        "deviceId": dev_id,
        "rules": [{
            "syncRuleId": SyncRuleId::from(key()),
            "role": "in_order",
            "list": "songs",
            "query": {},
            "unit": "tracks",
        }],
    }))
    .unwrap();
    client.call::<DevicesSet>(&set_rules).await.unwrap();
    let plan_rev = wait_device(client, initial + 1).await;
    let started = client
        .call::<DevicesSync>(&DeviceSyncParams {
            command_id: key().into(),
            device_id: dev_id,
            plan_revision: plan_rev,
            begin_again: true,
            accept_cut: false,
            skip_retags: false,
        })
        .await
        .unwrap();
    loop {
        let job = client
            .call::<JobsGet>(&JobGetParams {
                job_id: started.job.job_id,
            })
            .await
            .unwrap()
            .job;
        if job.state.ended() {
            break;
        }
        tokio::task::yield_now().await;
    }
    plan_rev
}

fn prepare_parity_dirs(data_dir: &Path, source_snap: &Path, expected_dir: &Path) {
    for dst in [source_snap, expected_dir] {
        std::fs::create_dir(dst).unwrap();
        for file in ["server.db", "library.db"] {
            std::fs::copy(data_dir.join(file), dst.join(file)).unwrap();
        }
        Connection::open(dst.join("server.db"))
            .unwrap()
            .execute("DELETE FROM server_setting WHERE key = 'backup.last'", [])
            .unwrap();
    }
    let exp_lib = Connection::open(expected_dir.join("library.db")).unwrap();
    let backup_rev: i64 = exp_lib
        .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    for table in [
        "artist",
        "artist_credit",
        "artist_credit_name",
        "recording",
        "release_group",
        "release",
        "track",
        "entity_successor",
        "source_item_facts",
    ] {
        exp_lib
            .execute(&format!("UPDATE {table} SET rev = ?1"), [backup_rev])
            .unwrap();
    }
}

#[test]
fn deluxe_dormant_release_reconstructs_with_correct_group_not_lowest_id() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-scena-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let audio = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let mp3_a = std::fs::read(audio.join("a.mp3")).unwrap();
        let mp3_g1 = std::fs::read(audio.join("g1.mp3")).unwrap();
        let mp3_g2 = std::fs::read(audio.join("g2.mp3")).unwrap();

        let other_dir = scratch.0.join("other");
        let tin_dir = scratch.0.join("tin");
        let deluxe_dir = scratch.0.join("deluxe");
        std::fs::create_dir_all(&other_dir).unwrap();
        std::fs::create_dir_all(&tin_dir).unwrap();
        std::fs::create_dir_all(&deluxe_dir).unwrap();
        std::fs::write(
            other_dir.join("01.mp3"),
            mp3_with_tags(
                &mp3_g1,
                "Unrelated Track",
                "Other Artist",
                "First Album",
                "Other Artist",
            ),
        )
        .unwrap();
        std::fs::write(
            tin_dir.join("01.mp3"),
            mp3_with_tags(
                &mp3_a,
                "Paper Kites",
                "Moss Arcade",
                "Tin Weather",
                "Moss Arcade",
            ),
        )
        .unwrap();
        std::fs::write(
            deluxe_dir.join("01.mp3"),
            mp3_with_tags(
                &mp3_g2,
                "Deluxe Bonus",
                "Moss Arcade",
                "Tin Weather",
                "Moss Arcade",
            ),
        )
        .unwrap();

        let run = Run {
            backup_dir: Some(backup_place),
            ..Run::default()
        };
        let srv = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run.clone(),
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&srv).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let src_other = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "other".to_owned(),
                path: other_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source
            .source_id;
        run_scan(&mut client, src_other).await;
        let src_tin = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "tin".to_owned(),
                path: tin_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source
            .source_id;
        run_scan(&mut client, src_tin).await;
        let src_deluxe = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "deluxe".to_owned(),
                path: deluxe_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source
            .source_id;
        run_scan(&mut client, src_deluxe).await;
        drop(client);
        srv.stop().await.unwrap();

        // Record a metadata edit on deluxe R2 so it remains in durable state when its files leave.
        let lib = Connection::open(data_dir.join("library.db")).unwrap();
        let lowest_rg: i64 = lib
            .query_row("SELECT min(id) FROM release_group", [], |r| r.get(0))
            .unwrap();
        let r2_id: i64 = lib
            .query_row(
                "SELECT t.release_id FROM track t WHERE t.display_title = 'Deluxe Bonus'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let r1_rg: i64 = lib
            .query_row(
                "SELECT r.release_group_id FROM release r
                 JOIN track t ON t.release_id = r.id
                 WHERE t.display_title = 'Paper Kites'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(
            r1_rg, lowest_rg,
            "G must differ from unrelated lowest group"
        );
        let rev: i64 = lib
            .query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        // Ensure R2 is in G and retains durable owner evidence even after its tracks vanish.
        lib.execute_batch(&format!(
            "INSERT INTO curation_decision
               (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
             VALUES
               (randomblob(16), 'release_group_choice', 'actor', 'person',
                '{{\"releaseGroupId\":{r1_rg},\"releaseId\":{r2_id}}}', 1000, {rev}),
               (randomblob(16), 'metadata_edit', 'actor', 'person',
                '{{\"entityKind\":\"release\",\"entityId\":{r2_id},\
                 \"field\":\"date\",\"value\":\"2024\"}}', 1000, {rev});
             UPDATE library_meta SET catalog_revision = catalog_revision + 1 WHERE id = 1;"
        ))
        .unwrap();
        drop(lib);

        // Overwrite deluxe/01.mp3 with unrelated audio so R2 becomes dormant while G stays live.
        std::fs::copy(audio.join("b.no-artist.flac"), deluxe_dir.join("01.mp3")).unwrap();
        let srv2 = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let mut client2 = connect_and_hello(&srv2).await;
        run_scan(&mut client2, src_deluxe).await;
        let backed = client2
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client2);
        srv2.stop().await.unwrap();

        let source_snap = scratch.0.join("scena-source");
        let expected_dir = scratch.0.join("scena-expected");
        prepare_parity_dirs(&data_dir, &source_snap, &expected_dir);
        let restored = scratch.0.join("scena-restored");
        let out = restore_cmd(&backup_path, &restored);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report =
            ritornel_diff::restore(&source_snap, &backup_path, &restored, Some(&expected_dir))
                .unwrap();
        assert!(
            report.clean(),
            "deluxe dormant release 3-way parity failed:\n{report}"
        );
        let r_lib = Connection::open(restored.join("library.db")).unwrap();
        let restored_r2_rg: i64 = r_lib
            .query_row(
                "SELECT release_group_id FROM release WHERE id = ?1",
                [r2_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            restored_r2_rg, r1_rg,
            "R2 must reconstruct under G, not {lowest_rg}"
        );
    }));
}

#[test]
fn ambiguous_album_title_across_artists_does_not_cross_attach_dormant_track() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-scenb-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let audio = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let mp3_a = std::fs::read(audio.join("a.mp3")).unwrap();
        let mp3_g1 = std::fs::read(audio.join("g1.mp3")).unwrap();
        let mp3_g2 = std::fs::read(audio.join("g2.mp3")).unwrap();

        let dir_a = scratch.0.join("artist-a");
        let dir_b = scratch.0.join("artist-b");
        let device_dir = scratch.0.join("device");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&device_dir).unwrap();
        std::fs::write(
            dir_a.join("01.mp3"),
            mp3_with_tags(&mp3_a, "Song One", "Artist A", "Greatest Hits", "Artist A"),
        )
        .unwrap();
        std::fs::write(
            dir_b.join("01.mp3"),
            mp3_with_tags(
                &mp3_g1,
                "Keep Track",
                "Artist B",
                "Greatest Hits",
                "Artist B",
            ),
        )
        .unwrap();
        std::fs::write(
            dir_b.join("02.mp3"),
            mp3_with_tags(
                &mp3_g2,
                "Bonus Track",
                "Artist B",
                "Greatest Hits",
                "Artist B",
            ),
        )
        .unwrap();

        let run = Run {
            backup_dir: Some(backup_place),
            ..Run::default()
        };
        let srv = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run.clone(),
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&srv).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let src_a = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "artist_a".to_owned(),
                path: dir_a.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source
            .source_id;
        run_scan(&mut client, src_a).await;
        let src_b = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "artist_b".to_owned(),
                path: dir_b.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source
            .source_id;
        run_scan(&mut client, src_b).await;
        sync_all_tracks_to_folder(&mut client, &device_dir).await;

        // Overwrite Artist B's Bonus Track so its track goes dormant while both live
        // releases remain.
        std::fs::copy(audio.join("b.no-artist.flac"), dir_b.join("02.mp3")).unwrap();
        run_scan(&mut client, src_b).await;
        let backed = client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client);
        srv.stop().await.unwrap();

        let source_snap = scratch.0.join("scenb-source");
        let expected_dir = scratch.0.join("scenb-expected");
        prepare_parity_dirs(&data_dir, &source_snap, &expected_dir);
        let restored = scratch.0.join("scenb-restored");
        let out = restore_cmd(&backup_path, &restored);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report =
            ritornel_diff::restore(&source_snap, &backup_path, &restored, Some(&expected_dir))
                .unwrap();
        assert!(
            report.clean(),
            "ambiguous album title 3-way parity failed:\n{report}"
        );
        let r_lib = Connection::open(restored.join("library.db")).unwrap();
        let rel_a: i64 = r_lib
            .query_row(
                "SELECT release_id FROM track WHERE display_title = 'Song One'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let rel_b: i64 = r_lib
            .query_row(
                "SELECT release_id FROM track WHERE display_title = 'Keep Track'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let bonus_rel: i64 = r_lib
            .query_row(
                "SELECT release_id FROM track WHERE display_title = 'Bonus Track'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(rel_a, rel_b);
        assert_eq!(
            bonus_rel, rel_b,
            "Bonus Track must attach to Artist B's Greatest Hits, not A's"
        );
    }));
}

#[test]
fn untagged_dormant_track_preserves_filename_inferred_title() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-untagged-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let audio = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let music_dir = scratch.0.join("music");
        let device_dir = scratch.0.join("device");
        std::fs::create_dir_all(&music_dir).unwrap();
        std::fs::create_dir_all(&device_dir).unwrap();
        let mp3_a = std::fs::read(audio.join("a.mp3")).unwrap();
        let mp3_g1 = std::fs::read(audio.join("g1.mp3")).unwrap();
        std::fs::write(
            music_dir.join("Midnight Echoes.mp3"),
            strip_mp3_tags(&mp3_a),
        )
        .unwrap();

        let run = Run {
            backup_dir: Some(backup_place),
            ..Run::default()
        };
        let srv = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&srv).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let src = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "music".to_owned(),
                path: music_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source
            .source_id;
        run_scan(&mut client, src).await;
        sync_all_tracks_to_folder(&mut client, &device_dir).await;

        std::fs::write(
            music_dir.join("Midnight Echoes.mp3"),
            mp3_with_tags(
                &mp3_g1,
                "Replacement",
                "Other Artist",
                "Other Album",
                "Other Artist",
            ),
        )
        .unwrap();
        run_scan(&mut client, src).await;
        let backed = client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client);
        srv.stop().await.unwrap();

        let source_snap = scratch.0.join("untagged-source");
        let expected_dir = scratch.0.join("untagged-expected");
        prepare_parity_dirs(&data_dir, &source_snap, &expected_dir);
        let restored = scratch.0.join("untagged-restored");
        let out = restore_cmd(&backup_path, &restored);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report =
            ritornel_diff::restore(&source_snap, &backup_path, &restored, Some(&expected_dir))
                .unwrap();
        assert!(
            report.clean(),
            "untagged dormant 3-way parity failed:\n{report}"
        );
        let r_lib = Connection::open(restored.join("library.db")).unwrap();
        let (rec_title, track_title): (Option<String>, Option<String>) = r_lib
            .query_row(
                "SELECT r.display_title, t.display_title FROM track t
                 JOIN recording r ON r.id = t.recording_id
                 JOIN placement p ON p.track_id = t.id
                 JOIN source_item si ON si.id = p.source_item_id
                 WHERE si.retired_at_ms IS NOT NULL",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(rec_title.as_deref(), Some("Midnight Echoes"));
        assert_eq!(track_title.as_deref(), Some("Midnight Echoes"));
    }));
}

#[test]
fn dormant_disc_from_album_title_restore_parity() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(bounded(async {
        let scratch = Scratch::new("ritornel-backup-disc-");
        let data_dir = scratch.data_dir();
        let backup_place = scratch.0.join("backups-place");
        std::fs::create_dir(&backup_place).unwrap();
        let audio = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let music_dir = scratch.0.join("music");
        let device_dir = scratch.0.join("device");
        std::fs::create_dir_all(&music_dir).unwrap();
        std::fs::create_dir_all(&device_dir).unwrap();
        let mp3_a = std::fs::read(audio.join("a.mp3")).unwrap();
        let mp3_g1 = std::fs::read(audio.join("g1.mp3")).unwrap();
        let mp3_g2 = std::fs::read(audio.join("g2.mp3")).unwrap();
        std::fs::write(
            music_dir.join("01.mp3"),
            mp3_with_tags(
                &mp3_a,
                "Part One",
                "Moss Arcade",
                "Long Field (Disc 1)",
                "Moss Arcade",
            ),
        )
        .unwrap();
        std::fs::write(
            music_dir.join("02.mp3"),
            mp3_with_tags(
                &mp3_g1,
                "Part Two",
                "Moss Arcade",
                "Long Field (Disc 2)",
                "Moss Arcade",
            ),
        )
        .unwrap();

        let run = Run {
            backup_dir: Some(backup_place),
            ..Run::default()
        };
        let srv = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let mut client = connect_and_hello(&srv).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let src = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "music".to_owned(),
                path: music_dir.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source
            .source_id;
        run_scan(&mut client, src).await;
        sync_all_tracks_to_folder(&mut client, &device_dir).await;

        std::fs::write(
            music_dir.join("02.mp3"),
            mp3_with_tags(
                &mp3_g2,
                "Replaced",
                "Other Artist",
                "Other Album",
                "Other Artist",
            ),
        )
        .unwrap();
        run_scan(&mut client, src).await;
        let backed = client
            .call::<ServerBackup>(&BackupParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let backup_path = Path::new(backed.backup.path.as_deref().unwrap()).to_path_buf();
        drop(client);
        srv.stop().await.unwrap();

        let source_snap = scratch.0.join("disc-source");
        let expected_dir = scratch.0.join("disc-expected");
        prepare_parity_dirs(&data_dir, &source_snap, &expected_dir);
        let restored = scratch.0.join("disc-restored");
        let out = restore_cmd(&backup_path, &restored);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report =
            ritornel_diff::restore(&source_snap, &backup_path, &restored, Some(&expected_dir))
                .unwrap();
        assert!(
            report.clean(),
            "disc_from_album_title parity failed:\n{report}"
        );
        let r_lib = Connection::open(restored.join("library.db")).unwrap();
        let disc: Option<i64> = r_lib
            .query_row(
                "SELECT display_disc_number FROM track WHERE display_title = 'Part Two'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(disc, Some(2));
    }));
}
