//! End-to-end integration tests for online backups, concurrent writes, and
//! Last.fm credential omission.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    LibraryCreate, LibraryScan, LibrarySetRating, ServerBackup, SourcesAdd, SourcesItems,
};
use ritornel_client::contract::{
    BackupParams, CONTRACT_VERSION, ClientKind, Event, HelloParams, LibraryCreateParams,
    RatingSetParams, ScanStartParams, SourceId, SourcesAddParams, SourcesItemsParams, TokenRole,
    Topic,
};
use ritornel_engine::backup::sha256_file;
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_server::{Bounds, HeldDir, Listen, Run, Server};
use rusqlite::Connection;
use serde_json::Value;

use crate::support::{Scratch, album, bounded, key};

fn hello() -> HelloParams {
    HelloParams {
        presence: None,
        name: "backup-online-test".to_owned(),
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
        setup
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let source = setup
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "music".to_owned(),
                path: folder.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source;
        run_scan(&mut setup, source.source_id).await;
        let songs = setup
            .call::<SourcesItems>(&SourcesItemsParams {
                path: folder.join("Tin Weather").to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .tracks;
        let recording_id = songs[0].recording_id.unwrap();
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
        assert!(count.load(Ordering::Acquire) >= 1);
        let backed_up = loop {
            match backup_client
                .call::<ServerBackup>(&BackupParams {
                    command_id: key().into(),
                })
                .await
            {
                Ok(done) => break done,
                Err(ritornel_client::Error::Call(rpc))
                    if rpc.data.details.get("reason").and_then(Value::as_str)
                        == Some("library_settling") =>
                {
                    // sleep: between retries while background catalog projection settles;
                    // WAIT bounds the test.
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(other) => panic!("unexpected backup error: {other:?}"),
            }
        };
        done.store(true, Ordering::Release);
        writer.await.unwrap();
        assert!(count.load(Ordering::Acquire) >= 1);
        let backup_path = Path::new(backed_up.backup.path.as_deref().unwrap()).to_path_buf();
        drop(backup_client);
        server.stop().await.unwrap();

        assert!(!backup_path.join("lastfm.env").exists());
        let readme = std::fs::read_to_string(backup_path.join("README.txt")).unwrap();
        assert!(readme.contains("RITORNEL_LASTFM_API_KEY"));
        assert!(readme.contains("RITORNEL_LASTFM_API_SECRET"));
        assert!(readme.contains("lastfm.env"));

        let manifest: Value =
            serde_json::from_slice(&std::fs::read(backup_path.join("backup.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["includesDerivedTables"], true);
        assert_eq!(
            manifest["schemas"]["derivedSchema"],
            ritornel_engine::DERIVED_SCHEMA_VERSION
        );
        assert_eq!(
            manifest["schemas"]["normalizer"],
            ritornel_engine::NORMALIZER_VERSION
        );
        assert_eq!(
            manifest["schemas"]["producer"]["normalizer"],
            ritornel_engine::NORMALIZER_VERSION
        );
        for db_name in ["server.db", "library.db"] {
            assert_eq!(
                manifest["digests"][db_name].as_str().unwrap(),
                sha256_file(&backup_path.join(db_name)).unwrap()
            );
            let db = Connection::open(backup_path.join(db_name)).unwrap();
            let integrity: String = db
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(integrity, "ok", "{db_name} integrity_check");
            let mut fk = db.prepare("PRAGMA foreign_key_check").unwrap();
            let fk_has_row = fk.query([]).unwrap().next().unwrap().is_some();
            assert!(!fk_has_row, "{db_name} foreign_key_check failed");
            if db_name == "library.db" {
                let rating: Option<i64> = db
                    .query_row(
                        "SELECT value FROM listener_rating ORDER BY id DESC LIMIT 1",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert!(
                    matches!(rating, Some(60 | 80)),
                    "unexpected rating: {rating:?}"
                );
            }
        }
    }));
}
