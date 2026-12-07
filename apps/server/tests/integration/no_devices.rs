//! A server built without portable sync can reopen a hub that used it.

use std::sync::Arc;

use ritornel_client::contract::{
    ErrorCode, JobGetParams, JobState, LibraryCreateParams, NoParams, SourcesAddParams,
    methods::{JobsGet, LibraryCreate, SourcesAdd, SourcesList},
};
use ritornel_engine::{Command, Fingerprint, NewJob, OsEntropy, ServerStore, SystemClock};
use ritornel_server::Bounds;
use rusqlite::Connection;

use super::support::{Running, Scratch, Via, bounded, key};

async fn stopped_hub() -> Scratch {
    let hub = Running::start("ritornel-no-devices-").await;
    let client = hub.greeted(Via::Memory).await;
    client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    hub.server.stop().await.unwrap();
    hub.scratch
}

#[tokio::test]
async fn a_registered_device_blocks_a_new_source_until_it_is_forgotten() {
    bounded(async {
        let scratch = stopped_hub().await;
        let library = scratch.data_dir().join("library.db");
        // This build can read targets registered by a full hub, but cannot create one.
        let db = Connection::open(&library).unwrap();
        db.execute_batch(
            "INSERT INTO device
             (public_uuid, kind, family, removable, name, setup, format_json, id3v1, layout,
              music_root, when_full, on_library_change, read_plays, scrobble_plays, created_at_ms, rev)
             VALUES (randomblob(16), 'folder', 'folder', 0, 'Car', 'ready', '{}', 0,
                     'artist_album', 'Music', 'ask', 'nothing', 0, 0, 1, 1)",
        )
        .unwrap();
        drop(db);
        let music = scratch.root();
        std::fs::create_dir(&music).unwrap();
        let path = music.to_str().unwrap();
        let command = key();
        let hub = Running::on_scratch(scratch, Bounds::default()).await;
        let client = hub.greeted(Via::Memory).await;
        let error = client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: command.into(),
                name: "music".to_owned(),
                path: path.to_owned(),
            })
            .await
            .unwrap_err();
        let ritornel_client::Error::Call(error) = error else {
            panic!("expected a sources.add refusal, got {error}");
        };
        assert_eq!(error.kind(), ErrorCode::Unsupported);
        assert_eq!(error.data.details["reason"], "not_built");
        assert!(
            client
                .call::<SourcesList>(&NoParams {})
                .await
                .unwrap()
                .sources
                .is_empty()
        );
        hub.server.stop().await.unwrap();

        Connection::open(&library)
            .unwrap()
            .execute("UPDATE device SET setup = 'forgotten', forgotten_at_ms = 2", [])
            .unwrap();
        let hub = Running::on_scratch(hub.scratch, Bounds::default()).await;
        let client = hub.greeted(Via::Memory).await;
        client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: command.into(),
                name: "music".to_owned(),
                path: path.to_owned(),
            })
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn startup_fails_a_portable_sync_job_left_by_a_previous_build() {
    bounded(async {
        let scratch = stopped_hub().await;
        let id = {
            let store = ServerStore::open(
                &scratch.data_dir().join("server.db"),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
            .unwrap();
            let target = key();
            let command = Command {
                id: key(),
                fingerprint: Fingerprint::of("devices.sync", b"{}"),
            };
            let job = NewJob {
                kind: "devices.sync",
                dedupe_key: target.to_string(),
                target,
                target_kind: "device",
                params_json: "{}".into(),
                session: None,
            };
            store
                .start_job(command, "devices.sync", job)
                .unwrap()
                .0
                .public_id
        };
        let hub = Running::on_scratch(scratch, Bounds::default()).await;
        let job = hub
            .greeted(Via::Memory)
            .await
            .call::<JobsGet>(&JobGetParams { job_id: id.into() })
            .await
            .unwrap()
            .job;
        assert_eq!((job.state, job.started_at_ms), (JobState::Failed, None));
        assert_eq!(
            job.error.as_deref(),
            Some("this server was built without portable sync")
        );
    })
    .await;
}
