//! Integration tests for `ops.runtime`, `ops.logs`, and the hub/satellite
//! health fields on `server.status` and `link.status`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ritornel_client::contract::methods::{
    LibraryCreate, LibraryScan, LinkInvite, LinkManage, LinkStatusCall, ListOpen, OpsLogsCall,
    OpsRuntime, PlaybackGet, PlaybackPlay, ServerStatus, ServersList, SourcesAdd,
};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, ErrorCode, Event, HelloParams, LibraryCreateParams,
    LinkInviteParams, LinkManageParams, ListKind, ListOpenParams, LogLevel, NoParams,
    OpsLogsParams, OpsRuntimeParams, Permission, PermissionSet, PlaySource, PlaybackGetParams,
    PlaybackPlayParams, PlaybackStatus, Query, Row, ScanStartParams, ServerRole, SourcesAddParams,
    TokenRole, Topic, Window,
};
use ritornel_client::{Client, Credential};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_server::{Bounds, HeldDir, Listen, Output, PlaybackRun, Run, Server};

use super::launch::long_track;
use super::support::{Scratch, bounded, key, token_in};

async fn connect_owner(server: &Server, data_dir: &std::path::Path) -> Client {
    let mut endpoint = server.endpoint();
    if endpoint.ip().is_unspecified() {
        endpoint.set_ip(if endpoint.is_ipv6() {
            std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        } else {
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        });
    }
    let client = Client::connect(endpoint, &Credential::new(token_in(data_dir)))
        .await
        .unwrap();
    client
        .hello(&HelloParams {
            presence: None,
            name: "obs-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1.0.0".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
    client
}

async fn connect_role(server: &Server, role: TokenRole) -> Client {
    let (outgoing, incoming) = server.connect_in_memory(role);
    let client = Client::over_memory(outgoing, incoming);
    client
        .hello(&HelloParams {
            presence: None,
            name: "role-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1.0.0".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
    client
}

async fn connect_permissions(server: &Server, permissions: PermissionSet) -> Client {
    let (outgoing, incoming) = server.connect_in_memory_with(permissions);
    let client = Client::over_memory(outgoing, incoming);
    client
        .hello(&HelloParams {
            presence: None,
            name: "perm-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1.0.0".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
    client
}

/// Scans a track long enough to be playing still whenever a test looks.
async fn scan_track(scratch: &Scratch, hub: &mut Client) -> ritornel_client::contract::Id {
    let folder = scratch.0.join("music");
    long_track(&folder);
    let folder = folder.canonicalize().unwrap();
    let source = hub
        .call::<SourcesAdd>(&SourcesAddParams {
            command_id: key().into(),
            name: "music".to_owned(),
            path: folder.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap()
        .source;
    hub.subscribe(&[Topic::Jobs]).await.unwrap();
    let job = hub
        .call::<LibraryScan>(&ScanStartParams {
            command_id: key().into(),
            source_id: source.source_id,
        })
        .await
        .unwrap()
        .job;
    loop {
        if let Event::Jobs(event) = hub.next_event().await.unwrap().unwrap()
            && event.job.job_id == job.job_id
            && event.job.state.ended()
        {
            break;
        }
    }
    hub.unsubscribe(&[Topic::Jobs]).await.unwrap();
    let list = hub
        .call::<ListOpen>(&ListOpenParams {
            kind: ListKind::Songs,
            query: Query::default(),
            window: Some(Window {
                offset: 0,
                limit: 10,
            }),
            replaces: None,
        })
        .await
        .unwrap();
    let Row::Song(track) = &list.rows[0] else {
        panic!("expected song row");
    };
    track.track_id.into()
}

fn error_code(error: &ritornel_client::Error) -> Option<ErrorCode> {
    match error {
        ritornel_client::Error::Call(rpc) => Some(rpc.kind()),
        _ => None,
    }
}

#[tokio::test]
async fn inspect_runtime_reports_process_outbox_and_active_audio_output() {
    bounded(async {
        let scratch = Scratch::new("ritornel-obs-runtime-");
        let dir = scratch.data_dir();
        let server = Server::start_run(
            HeldDir::take(dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                name: Some("studio".to_owned()),
                playback: PlaybackRun {
                    output: Some(Output::Null { speed: 1 }),
                    ..PlaybackRun::default()
                },
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let mut client = connect_owner(&server, &dir).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let track = scan_track(&scratch, &mut client).await;

        // Before playing: output is closed, audio counters start at zero, link is None.
        let before = client
            .call::<OpsRuntime>(&OpsRuntimeParams::default())
            .await
            .unwrap();
        assert_eq!(before.server_id, server.server_id().into());
        assert_eq!(before.name, "studio");
        assert_eq!(before.role, ServerRole::Hub);
        assert_eq!(before.version, env!("RITORNEL_VERSION_DISPLAY"));
        assert_eq!(before.contract_version, CONTRACT_VERSION);
        assert!(before.link.is_none());
        let audio = before.audio.expect("player has audio diagnostics");
        assert!(audio.output.is_none());
        assert_eq!(audio.underruns.count, 0);
        assert_eq!(audio.underruns.last_seen_at_ms, None);

        // Start playback so the null output opens.
        client.subscribe(&[Topic::Playback]).await.unwrap();
        client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                command_id: key().into(),
                player_id: None,
                source: PlaySource::Tracks {
                    track_ids: vec![track.into()],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        loop {
            let state = client
                .call::<PlaybackGet>(&PlaybackGetParams { player_id: None })
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing {
                break;
            }
            let _ = client.next_event().await;
        }

        let after = client
            .call::<OpsRuntime>(&OpsRuntimeParams::default())
            .await
            .unwrap();
        let audio = after.audio.expect("audio section");
        assert!(audio.problem.is_none());
        let output = audio.output.expect("active output while playing");
        assert_eq!(output.name, "null");
        assert_eq!(output.sample_rate_hz, 48_000);
        assert_eq!(output.channels, 2);
        assert!(output.ring_capacity_frames > 0);

        server.stop().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn server_logs_filters_caps_handles_missing_and_enforces_permissions() {
    bounded(async {
        let scratch = Scratch::new("ritornel-obs-logs-");
        let dir = scratch.data_dir();
        let server = Server::start(
            HeldDir::take(dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .await
        .unwrap();
        let logs_dir = dir.join("logs");
        std::fs::write(
            logs_dir.join("server.2026-11-15.jsonl"),
            concat!(
                "{\"ts\":\"2026-11-15T10:00:00.000Z\",\"level\":\"debug\",\"boot_id\":\"b1\",\"target\":\"t\",\"message\":\"m1\"}\n",
                "{\"ts\":\"2026-11-15T10:00:01.000Z\",\"level\":\"info\",\"boot_id\":\"b1\",\"target\":\"t\",\"message\":\"m2\",\"step\":2}\n",
                "{\"ts\":\"2026-11-15T10:00:02.000Z\",\"level\":\"warn\",\"boot_id\":\"b1\",\"target\":\"t\",\"message\":\"m3\"}\n",
            ),
        )
        .unwrap();
        std::fs::write(
            logs_dir.join("server.2026-11-16.jsonl"),
            "{\"ts\":\"2026-11-16T10:00:00.000Z\",\"level\":\"error\",\"boot_id\":\"b1\",\"target\":\"t\",\"message\":\"m4\"}\n",
        )
        .unwrap();

        let owner = connect_owner(&server, &dir).await;
        let all = owner
            .call::<OpsLogsCall>(&OpsLogsParams::default())
            .await
            .unwrap();
        assert_eq!(all.server_id, server.server_id().into());
        assert!(!all.truncated);
        let msgs: Vec<&str> = all.entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["m1", "m2", "m3", "m4"]);
        assert_eq!(all.entries[1].fields.get("step"), Some(&serde_json::json!(2)));

        let warns = owner
            .call::<OpsLogsCall>(&OpsLogsParams {
                min_level: Some(LogLevel::Warn),
                ..Default::default()
            })
            .await
            .unwrap();
        let msgs: Vec<&str> = warns.entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["m3", "m4"]);

        let limited = owner
            .call::<OpsLogsCall>(&OpsLogsParams {
                limit: Some(2),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(limited.truncated);
        let msgs: Vec<&str> = limited.entries.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(msgs, ["m3", "m4"]);

        for bad_limit in [0, 501] {
            let err = owner
                .call::<OpsLogsCall>(&OpsLogsParams {
                    limit: Some(bad_limit),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert_eq!(error_code(&err), Some(ErrorCode::Invalid));
        }

        // Low-privilege roles cannot read server logs or runtime diagnostics.
        for role in [TokenRole::Guest, TokenRole::Player, TokenRole::Monitor] {
            let low = connect_role(&server, role).await;
            let err = low
                .call::<OpsLogsCall>(&OpsLogsParams::default())
                .await
                .unwrap_err();
            assert_eq!(error_code(&err), Some(ErrorCode::Forbidden), "{role:?}");
            let err = low
                .call::<OpsRuntime>(&OpsRuntimeParams::default())
                .await
                .unwrap_err();
            assert_eq!(error_code(&err), Some(ErrorCode::Forbidden), "{role:?}");
        }

        // A custom-scope token with StatusRead + ServerManage (without
        // FoldersManage) can read ops.runtime, but cannot read ops.logs
        // because log lines carry host filesystem paths.
        let no_folders = connect_permissions(
            &server,
            PermissionSet::from_slice(&[Permission::StatusRead, Permission::ServerManage]),
        )
        .await;
        no_folders
            .call::<OpsRuntime>(&OpsRuntimeParams::default())
            .await
            .unwrap();
        let err = no_folders
            .call::<OpsLogsCall>(&OpsLogsParams::default())
            .await
            .unwrap_err();
        assert_eq!(error_code(&err), Some(ErrorCode::Forbidden));

        // Missing logs directory returns an empty list gracefully.
        std::fs::remove_dir_all(&logs_dir).unwrap();
        let empty = owner
            .call::<OpsLogsCall>(&OpsLogsParams::default())
            .await
            .unwrap();
        assert!(empty.entries.is_empty());
        assert!(!empty.truncated);

        server.stop().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn server_status_stays_lean_while_inspect_runtime_reports_data_dir_storage() {
    bounded(async {
        let scratch = Scratch::new("ritornel-obs-status-");
        let dir = scratch.data_dir();
        let server = Server::start(
            HeldDir::take(dir.clone()).unwrap(),
            Listen::private_on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .await
        .unwrap();
        let client = connect_owner(&server, &dir).await;

        // Unassigned server: no advertisedRoutes, no libraryDbBytes.
        let unassigned = client.call::<ServerStatus>(&NoParams {}).await.unwrap();
        assert!(unassigned.advertised_routes.is_none());
        assert!(unassigned.free_disk.data_bytes.is_some_and(|b| b > 0));
        let rt_before = client
            .call::<OpsRuntime>(&OpsRuntimeParams::default())
            .await
            .unwrap();
        let storage = rt_before.storage;
        assert!(storage.available_bytes.is_some_and(|b| b > 0));
        assert!(
            storage
                .total_bytes
                .is_some_and(|t| t >= storage.available_bytes.unwrap())
        );
        assert!(storage.library_db_bytes.is_none());
        assert!(storage.server_db_bytes > 0);
        assert!(!storage.truncated);

        // Become a hub and seed known bytes in cache/, backups/, logs/.
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        std::fs::create_dir_all(dir.join("cache").join("audio")).unwrap();
        std::fs::create_dir_all(dir.join("backups")).unwrap();
        std::fs::write(
            dir.join("cache").join("audio").join("sample.flac"),
            vec![0u8; 4096],
        )
        .unwrap();
        std::fs::write(dir.join("backups").join("bak.bin"), vec![0u8; 2048]).unwrap();
        std::fs::write(
            dir.join("logs").join("server.2026-11-15.jsonl"),
            vec![b'x'; 1024],
        )
        .unwrap();

        let hub_status = client.call::<ServerStatus>(&NoParams {}).await.unwrap();
        assert!(
            hub_status
                .advertised_routes
                .as_ref()
                .is_some_and(|routes| !routes.is_empty()),
            "private hub advertises routes: {:?}",
            hub_status.advertised_routes
        );
        let rt_after = client
            .call::<OpsRuntime>(&OpsRuntimeParams::default())
            .await
            .unwrap();
        let storage = rt_after.storage;
        assert!(storage.library_db_bytes.is_some_and(|b| b > 0));
        assert!(storage.cache_bytes >= 4096);
        assert!(storage.local_backups_bytes >= 2048);
        assert!(storage.logs_bytes >= 1024);
        assert!(!storage.truncated);

        server.stop().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn hub_routes_runtime_and_logs_to_satellite_tracks_health_and_blocks_satellite_reading_hub_logs()
 {
    bounded(async {
        let scratch = Scratch::new("ritornel-obs-fleet-");
        let hub_dir: PathBuf = scratch.0.join("hub");
        let sat_dir: PathBuf = scratch.0.join("sat");

        let hub = Server::start_run(
            HeldDir::take(hub_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                name: Some("hub".to_owned()),
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let mut hub_client = connect_owner(&hub, &hub_dir).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams { command_id: key().into() })
            .await
            .unwrap();
        let track = scan_track(&scratch, &mut hub_client).await;

        let sat = Server::start_run(
            HeldDir::take(sat_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                name: Some("living-room".to_owned()),
                playback: PlaybackRun {
                    output: Some(Output::Null { speed: 1 }),
                    ..PlaybackRun::default()
                },
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let sat_id = sat.server_id();
        let sat_client = connect_owner(&sat, &sat_dir).await;

        // Invite satellite with default `player` role using the hub's loopback endpoint.
        let hub_addr = std::net::SocketAddr::from(([127, 0, 0, 1], hub.endpoint().port()));
        let invite = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub_addr.to_string()],
                role: Some(TokenRole::Player),
                permissions: None,
            })
            .await
            .unwrap();
        hub_client.subscribe(&[Topic::Players]).await.unwrap();
        sat_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: key().into(),
                link: invite.link,
            })
            .await
            .unwrap();

        // Wait for the satellite's presence connection to appear on the hub.
        loop {
            let status = hub_client
                .call::<LinkStatusCall>(&NoParams {})
                .await
                .unwrap();
            if status
                .satellites
                .iter()
                .any(|s| s.server_id == sat_id.into() && s.reachable)
            {
                break;
            }
            let _ = hub_client.next_event().await;
        }

        // Hub's link.status reports satellite reachability, lastSeenAtMs, and
        // version, while servers.list remains this server alone.
        let link_status = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        let sat_status = link_status
            .satellites
            .iter()
            .find(|s| s.server_id == sat_id.into())
            .expect("satellite in link.status");
        assert!(sat_status.reachable);
        assert!(sat_status.last_seen_at_ms.is_some());
        assert_eq!(
            sat_status.version.as_deref(),
            Some(env!("RITORNEL_VERSION_DISPLAY"))
        );

        let servers = hub_client.call::<ServersList>(&NoParams {}).await.unwrap().servers;
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].server_id, hub.server_id().into());
        assert!(servers[0].is_this_server);

        // Play a track on the satellite so it pulls a master from the hub into its cache.
        sat_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                command_id: key().into(),
                player_id: None,
                source: PlaySource::Tracks {
                    track_ids: vec![track.into()],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let mut sat_events = connect_owner(&sat, &sat_dir).await;
        sat_events.subscribe(&[Topic::Playback]).await.unwrap();
        loop {
            let state = sat_client
                .call::<PlaybackGet>(&PlaybackGetParams { player_id: None })
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing {
                break;
            }
            let _ = sat_events.next_event().await;
        }

        // Hub-routed `ops.runtime` returns the satellite's audio + link/master-pull metrics.
        // Its master is kept a little after it begins to play.
        let remote_rt = loop {
            let remote_rt = hub_client
                .call::<OpsRuntime>(&OpsRuntimeParams {
                    server_id: Some(sat_id.into()),
                })
                .await
                .unwrap();
            if remote_rt
                .link
                .as_ref()
                .is_some_and(|link| link.last_pull.is_some() && link.cached_entries >= 1)
            {
                break remote_rt;
            }
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(remote_rt.server_id, sat_id.into());
        assert_eq!(remote_rt.name, "living-room");
        assert_eq!(remote_rt.role, ServerRole::Satellite);
        assert!(remote_rt.audio.as_ref().and_then(|a| a.output.as_ref()).is_some());
        let link_rt = remote_rt.link.expect("satellite link metrics");
        assert!(link_rt.cache_misses >= 1);
        assert!(link_rt.cached_entries >= 1);
        assert!(link_rt.cached_bytes > 0);
        assert!(link_rt.last_pull.is_some());
        assert!(link_rt.worst_pull.is_some());
        assert!(link_rt.last_rtt_ms.is_some());

        // Hub-routed `ops.logs` reads structured log entries from the satellite.
        std::fs::write(
            sat_dir.join("logs").join("server.2026-11-16.jsonl"),
            "{\"ts\":\"2026-11-16T12:00:00.000Z\",\"level\":\"warn\",\"boot_id\":\"sat1\",\"target\":\"sat\",\"message\":\"satellite-marker\"}\n",
        )
        .unwrap();
        let remote_logs = hub_client
            .call::<OpsLogsCall>(&OpsLogsParams {
                server_id: Some(sat_id.into()),
                min_level: Some(LogLevel::Warn),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(remote_logs.server_id, sat_id.into());
        assert!(
            remote_logs
                .entries
                .iter()
                .any(|e| e.message == "satellite-marker"),
            "missing satellite log entry: {:?}",
            remote_logs.entries
        );

        // Custom-scope token without FoldersManage can inspect satellite
        // runtime through the hub, but is refused hub-routed ops.logs.
        let hub_no_folders = connect_permissions(
            &hub,
            PermissionSet::from_slice(&[Permission::StatusRead, Permission::ServerManage]),
        )
        .await;
        let scoped_rt = hub_no_folders
            .call::<OpsRuntime>(&OpsRuntimeParams {
                server_id: Some(sat_id.into()),
            })
            .await
            .unwrap();
        assert_eq!(scoped_rt.server_id, sat_id.into());
        let err = hub_no_folders
            .call::<OpsLogsCall>(&OpsLogsParams {
                server_id: Some(sat_id.into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(error_code(&err), Some(ErrorCode::Forbidden));
        drop(hub_no_folders);

        // Security: a player-role satellite's own link credential CANNOT read hub logs or runtime.
        let hub_link = {
            let store = ritornel_engine::ServerStore::open(
                &sat_dir.join("server.db"),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
            .unwrap();
            store.hub_link().unwrap().unwrap()
        };
        let stream = ritornel_server::test_support::dial_hub(hub_addr, hub_link.hub_public_key)
            .await
            .unwrap();
        let sat_link_client = Client::connect_over(
            stream,
            hub_addr,
            &Credential::new(hub_link.token.expose()),
        )
        .await
        .unwrap();
        sat_link_client
            .hello(&HelloParams {
                presence: None,
                name: "living-room".to_owned(),
                kind: ClientKind::Server,
                version: env!("RITORNEL_VERSION_DISPLAY").to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        let err = sat_link_client
            .call::<OpsLogsCall>(&OpsLogsParams::default())
            .await
            .unwrap_err();
        assert_eq!(error_code(&err), Some(ErrorCode::Forbidden));
        let err = sat_link_client
            .call::<OpsRuntime>(&OpsRuntimeParams::default())
            .await
            .unwrap_err();
        assert_eq!(error_code(&err), Some(ErrorCode::Forbidden));
        drop(sat_link_client);

        // Stop the satellite and verify hub marks it away while keeping lastSeenAtMs & version.
        drop(sat_events);
        drop(sat_client);
        sat.stop().await.unwrap();
        loop {
            let status = hub_client
                .call::<LinkStatusCall>(&NoParams {})
                .await
                .unwrap();
            if status
                .satellites
                .iter()
                .any(|s| s.server_id == sat_id.into() && !s.reachable)
            {
                break;
            }
            let _ = hub_client.next_event().await;
        }
        let away_status = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        let away = away_status
            .satellites
            .iter()
            .find(|s| s.server_id == sat_id.into())
            .unwrap();
        assert!(!away.reachable);
        assert!(away.last_seen_at_ms.is_some());
        assert_eq!(away.version.as_deref(), Some(env!("RITORNEL_VERSION_DISPLAY")));

        // Calling ops.runtime / ops.logs for an offline satellite returns Unavailable.
        let err = hub_client
            .call::<OpsRuntime>(&OpsRuntimeParams {
                server_id: Some(sat_id.into()),
            })
            .await
            .unwrap_err();
        assert_eq!(error_code(&err), Some(ErrorCode::Unavailable));
        let err = hub_client
            .call::<OpsLogsCall>(&OpsLogsParams {
                server_id: Some(sat_id.into()),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(error_code(&err), Some(ErrorCode::Unavailable));

        hub.stop().await.unwrap();
    })
    .await;
}
