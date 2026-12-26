//! End-to-end mixed-version contract tests pairing the real `ritornel-server`
//! and `ritornel-client` against deterministic synthetic peers in both
//! directions (below-floor / floor-compatible / newer-compatible hub ↔ real
//! satellite/client and real hub ↔ below-floor / newer-compatible
//! satellite/client).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use ritornel_contract::{BootId, CommandId, DeviceId, ImportRunId, ServerId};

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use ritornel_client::contract::methods::{
    CurationLookup, DevicesList, LastfmReportCall, LibraryCreate, LibraryStats, LinkInvite,
    LinkManage, LinkStatusCall, PlaybackGet, ServerStatus, SourcesAdd,
};
use ritornel_client::contract::{
    CONTRACT_VERSION, Capability, ClientKind, ContractRange, ErrorCode, Event, Id, InviteLink,
    LibraryCreateParams, LinkGranted, LinkInviteParams, LinkManageParams, MIN_CONTRACT_VERSION,
    NoParams, SecretUrl, ServerRole, Topic, capability, hex,
};
use ritornel_client::{Client, Credential, Error};
use ritornel_conformance_server::{
    PeerConfig, SyntheticPeer, below_floor_range, connect_peer_ws, floor_range, hello_params,
    newer_compatible_range, post_link_request, post_raw_link_body, probe_hub_descriptor,
};
use ritornel_server::{HeldDir, Listen, Server};
use ritornel_store::{OsEntropy, Signer, SystemClock};
use serde_json::{Value, json};
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(60);

fn run_async(future: impl Future<Output = ()>) {
    #[expect(
        clippy::disallowed_methods,
        reason = "integration test entry-point Tokio runtime"
    )]
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        tokio::time::timeout(WAIT, future)
            .await
            .expect("mixed-version test timed out");
    });
}

fn scratch_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("ritornel-mixed-")
        .tempdir()
        .unwrap()
}

fn test_id(seed: u8) -> Id {
    let mut bytes = [seed; 16];
    bytes[6] = 0x70;
    bytes[8] = 0x80;
    Id::from_bytes(bytes)
}

async fn start_real_server(dir: &Path) -> Server {
    Server::start(
        HeldDir::take(dir.to_owned()).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .await
    .unwrap()
}

async fn connect_local_owner(dir: &Path, server: &Server) -> Client {
    let token = std::fs::read_to_string(dir.join("credential")).unwrap();
    let client = Client::connect(server.endpoint(), &Credential::new(token))
        .await
        .unwrap();
    client
        .hello(&hello_params(
            "mixed-owner",
            ClientKind::Cli,
            ContractRange::CURRENT,
        ))
        .await
        .unwrap();
    client
}

async fn start_real_hub(dir: &Path) -> (Server, Client) {
    let hub = start_real_server(dir).await;
    let client = connect_local_owner(dir, &hub).await;
    client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: test_id(1).into(),
        })
        .await
        .unwrap();
    (hub, client)
}

async fn issue_real_invite(hub: &Server, hub_client: &Client) -> InviteLink {
    let raw = hub_client
        .call::<LinkInvite>(&LinkInviteParams {
            routes: vec![hub.endpoint().to_string()],
            ..Default::default()
        })
        .await
        .unwrap()
        .link
        .into_inner();
    InviteLink::parse(&raw).unwrap()
}

async fn wait_for_hub_cleared(sat_client: &mut Client) {
    loop {
        if sat_client
            .descriptor()
            .is_some_and(|d| d.hub_contract_version.is_none())
        {
            return;
        }
        let next = sat_client.next_event().await;
        assert!(
            next.is_some(),
            "client event stream closed before hub capabilities cleared"
        );
    }
}

fn assert_unknown_field_invalid(err: Error, field: &str) {
    let Error::Call(rpc) = err else {
        panic!("expected Invalid RPC error for `{field}`, got {err:?}");
    };
    assert_eq!(rpc.kind(), ErrorCode::Invalid, "{rpc:?}");
    assert!(
        rpc.message.contains("unknown field") && rpc.message.contains(field),
        "expected unknown-field message naming `{field}`, got: {}",
        rpc.message
    );
}

fn assert_redacted_unknown_field_invalid(err: Error) {
    let Error::Call(rpc) = err else {
        panic!("expected Invalid RPC error, got {err:?}");
    };
    assert_eq!(rpc.kind(), ErrorCode::Invalid, "{rpc:?}");
    assert!(
        rpc.message
            .contains("a field is unknown or holds a value of another kind"),
        "expected redacted unknown-field message, got: {}",
        rpc.message
    );
}

#[test]
fn below_floor_hub_descriptor_probe_rejects_current_satellite_without_burning_invite() {
    run_async(async {
        let older_hub = SyntheticPeer::start(PeerConfig::below_floor_hub(11))
            .await
            .unwrap();
        let dir = scratch_dir();
        let sat = start_real_server(dir.path()).await;
        let sat_client = connect_local_owner(dir.path(), &sat).await;

        let err = sat_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: test_id(2).into(),
                link: SecretUrl::new(older_hub.invite_link().to_string()),
            })
            .await
            .unwrap_err();
        let Error::Call(rpc) = err else {
            panic!("expected RPC error, got {err:?}");
        };
        assert_eq!(rpc.kind(), ErrorCode::Unavailable);
        assert!(
            rpc.message.contains("update the hub, which is the older"),
            "{}",
            rpc.message
        );
        let status = sat_client.call::<ServerStatus>(&NoParams {}).await.unwrap();
        assert_eq!(status.role, ServerRole::Unassigned);

        let stats = older_hub.stats().await;
        assert!(stats.descriptor_hits >= 1);
        assert_eq!(stats.link_attempts, 0);
        assert_eq!(stats.link_grants, 0);
        assert!(stats.invite_available);

        drop(sat_client);
        sat.stop().await.unwrap();
        older_hub.stop().await;
    });
}

#[test]
fn legacy_hub_descriptor_without_min_rejects_current_satellite() {
    run_async(async {
        let mut cfg = PeerConfig::below_floor_hub(12);
        cfg.legacy_omits_min_version = true;
        let older_hub = SyntheticPeer::start(cfg).await.unwrap();
        let dir = scratch_dir();
        let sat = start_real_server(dir.path()).await;
        let sat_client = connect_local_owner(dir.path(), &sat).await;

        let err = sat_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: test_id(3).into(),
                link: SecretUrl::new(older_hub.invite_link().to_string()),
            })
            .await
            .unwrap_err();
        let Error::Call(rpc) = err else {
            panic!("expected RPC error, got {err:?}");
        };
        assert_eq!(rpc.kind(), ErrorCode::Unavailable);
        assert!(
            rpc.message.contains("update the hub, which is the older"),
            "{}",
            rpc.message
        );
        let stats = older_hub.stats().await;
        assert!(stats.descriptor_hits >= 1);
        assert_eq!(stats.link_attempts, 0);
        assert!(stats.invite_available);

        drop(sat_client);
        sat.stop().await.unwrap();
        older_hub.stop().await;
    });
}

#[test]
fn below_floor_hub_hello_rejected_by_current_client() {
    run_async(async {
        let below = below_floor_range();

        // 1. Even if a below-floor hub returns its descriptor, the client rejects
        // the non-overlapping contract range and keeps descriptor/can() false.
        let mut permissive_cfg = PeerConfig::below_floor_hub(13);
        permissive_cfg.enforce_hello_floor = false;
        let permissive_hub = SyntheticPeer::start(permissive_cfg).await.unwrap();
        let pub_desc = ritornel_client::descriptor(permissive_hub.endpoint())
            .await
            .unwrap();
        assert_eq!(pub_desc.contract_version, below.version);
        assert_eq!(pub_desc.min_contract_version, below.min);

        let client = Client::connect(
            permissive_hub.endpoint(),
            &permissive_hub.owner_credential(),
        )
        .await
        .unwrap();
        let err = client
            .hello(&hello_params(
                "current-client",
                ClientKind::Cli,
                ContractRange::CURRENT,
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                Error::ContractVersion { server, server_min }
                    if server == below.version && server_min == below.min
            ),
            "{err:?}"
        );
        assert!(client.descriptor().is_none());
        assert!(!client.can::<LibraryStats>());
        assert!(!client.can_feature(Capability::Link));
        drop(client);
        permissive_hub.stop().await;

        // 2. When the below-floor hub enforces its own floor on server.hello, it
        // returns ErrorCode::Unsupported carrying its range details.
        let strict_hub = SyntheticPeer::start(PeerConfig::below_floor_hub(14))
            .await
            .unwrap();
        let client = Client::connect(strict_hub.endpoint(), &strict_hub.owner_credential())
            .await
            .unwrap();
        let err = client
            .hello(&hello_params(
                "current-client",
                ClientKind::Cli,
                ContractRange::CURRENT,
            ))
            .await
            .unwrap_err();
        let Error::Call(rpc) = err else {
            panic!("expected Unsupported RPC error, got {err:?}");
        };
        assert_eq!(rpc.kind(), ErrorCode::Unsupported);
        assert_eq!(rpc.data.details["contractVersion"], below.version);
        assert_eq!(rpc.data.details["minContractVersion"], below.min);
        // A disjoint range takes precedence over an unknown client kind.
        let mut raw = serde_json::to_value(hello_params(
            "current-client",
            ClientKind::Cli,
            ContractRange::CURRENT,
        ))
        .unwrap();
        raw["kind"] = json!("future-client");
        let err = client.call_raw("server.hello", raw).await.unwrap_err();
        assert!(matches!(err, Error::Call(rpc) if rpc.kind() == ErrorCode::Unsupported));
        assert_eq!(strict_hub.stats().await.rejected_hellos, 2);
        drop(client);
        strict_hub.stop().await;
    });
}

#[test]
fn below_floor_satellite_link_rejected_by_current_hub_without_burning_invite() {
    run_async(async {
        let dir = scratch_dir();
        let (hub, hub_client) = start_real_hub(dir.path()).await;
        let invite = issue_real_invite(&hub, &hub_client).await;

        // Probe real hub's descriptor over pinned TLS and validate its v2 proof.
        let nonce = [0x42u8; 16];
        let desc = probe_hub_descriptor(hub.endpoint(), invite.hub.into(), invite.key, &nonce)
            .await
            .unwrap();
        assert_eq!(desc.contract_version, CONTRACT_VERSION);
        assert_eq!(desc.min_contract_version, MIN_CONTRACT_VERSION);

        let sat_id = test_id(21);
        let signer = Signer::from_seed([0x21; 32]);
        let below = below_floor_range();

        // 1. Validly signed below-floor POST /v1/link returns 409 without
        // burning the invite.
        let (status, body) =
            post_link_request(hub.endpoint(), &invite, sat_id, "older-sat", &signer, below)
                .await
                .unwrap();
        assert_eq!(status, 409, "{body}");
        assert!(
            body.contains("update this server, which is the older"),
            "{body}"
        );

        // 2. A legacy body omitting minContractVersion is read for its range
        // alone, and refused as below the floor without burning the invite.
        let legacy_body = json!({
            "secret": hex::encode(&invite.secret),
            "serverId": ServerId::from(sat_id),
            "name": "legacy-sat",
            "publicKey": hex::encode(&signer.public_key()),
            "proof": hex::encode(&[0x55u8; 64]),
            "contractVersion": below.version,
        });
        let (status, body) = post_raw_link_body(hub.endpoint(), invite.key, &legacy_body)
            .await
            .unwrap();
        assert_eq!(status, 409, "{body}");
        assert!(
            body.contains("update this server, which is the older"),
            "{body}"
        );

        // 3. The exact same invite still redeems cleanly for a compatible peer.
        let (status, body) = post_link_request(
            hub.endpoint(),
            &invite,
            sat_id,
            "compatible-sat",
            &signer,
            newer_compatible_range(),
        )
        .await
        .unwrap();
        assert_eq!(status, 200, "{body}");
        let granted: LinkGranted = serde_json::from_str(&body).unwrap();
        assert_eq!(granted.epoch, 1);

        drop(hub_client);
        hub.stop().await.unwrap();
    });
}

/// A join carrying a field the peer does not know is refused for its range
/// first, as a hub refuses it, and spends no invite either way.
#[test]
fn link_request_with_unknown_field_is_refused_for_its_range_first() {
    run_async(async {
        for (config, status, why) in [
            (
                PeerConfig::below_floor_hub(15),
                409,
                "update the hub, which is the older",
            ),
            (
                PeerConfig::newer_compatible_hub(33),
                400,
                "not a request to link",
            ),
        ] {
            let hub = SyntheticPeer::start(config).await.unwrap();
            let invite = hub.invite_link();
            let body = json!({
                "secret": hex::encode(&invite.secret),
                "serverId": ServerId::from(test_id(22)),
                "name": "future-sat",
                "publicKey": hex::encode(&[0x44u8; 32]),
                "proof": hex::encode(&[0x55u8; 64]),
                "contractVersion": CONTRACT_VERSION,
                "minContractVersion": MIN_CONTRACT_VERSION,
                "fromTheFuture": true,
            });
            let (answered, text) = post_raw_link_body(hub.endpoint(), invite.key, &body)
                .await
                .unwrap();
            assert_eq!(answered, status, "{text}");
            assert!(text.contains(why), "{text}");
            let stats = hub.stats().await;
            assert_eq!(stats.link_grants, 0);
            assert!(stats.invite_available);
            hub.stop().await;
        }
    });
}

#[test]
fn below_floor_client_hello_rejected_by_current_hub() {
    run_async(async {
        let dir = scratch_dir();
        let (hub, hub_client) = start_real_hub(dir.path()).await;
        let token = std::fs::read_to_string(dir.path().join("credential")).unwrap();
        let below = below_floor_range();

        // Below-floor hello carrying explicit (min-1, min-1).
        let client = Client::connect(hub.endpoint(), &Credential::new(&token))
            .await
            .unwrap();
        let err = client
            .hello(&hello_params("older-client", ClientKind::Cli, below))
            .await
            .unwrap_err();
        let Error::Call(rpc) = err else {
            panic!("expected Unsupported RPC error, got {err:?}");
        };
        assert_eq!(rpc.kind(), ErrorCode::Unsupported);
        assert_eq!(rpc.data.details["contractVersion"], CONTRACT_VERSION);
        assert_eq!(rpc.data.details["minContractVersion"], MIN_CONTRACT_VERSION);
        drop(client);

        // Legacy pre-v14 hello omitting minContractVersion.
        let raw = Client::connect(hub.endpoint(), &Credential::new(&token))
            .await
            .unwrap();
        let err = raw
            .call_raw(
                "server.hello",
                json!({
                    "name": "legacy-client",
                    "kind": "cli",
                    "version": "0.1.0",
                    "contractVersion": below.version,
                }),
            )
            .await
            .unwrap_err();
        let Error::Call(rpc) = err else {
            panic!("expected Unsupported RPC error, got {err:?}");
        };
        assert_eq!(rpc.kind(), ErrorCode::Unsupported);
        assert_eq!(rpc.data.details["contractVersion"], CONTRACT_VERSION);
        drop(raw);

        drop(hub_client);
        hub.stop().await.unwrap();
    });
}

async fn assert_satellite_pairs_with_synthetic_hub(
    hub: SyntheticPeer,
    expected_hub_range: ContractRange,
    seed: u8,
) {
    // One forwarded capability, so that clearing the hub has one to drop.
    hub.set_capabilities(vec![
        capability::LINK.to_owned(),
        capability::PLAYERS.to_owned(),
        capability::CURATION_LOOKUP.to_owned(),
    ])
    .await;
    let dir = scratch_dir();
    let sat = start_real_server(dir.path()).await;
    let mut sat_client = connect_local_owner(dir.path(), &sat).await;
    sat_client.subscribe(&[Topic::Servers]).await.unwrap();

    let joined = sat_client
        .call::<LinkManage>(&LinkManageParams::Join {
            command_id: test_id(seed).into(),
            link: SecretUrl::new(hub.invite_link().to_string()),
        })
        .await
        .unwrap()
        .link_status;
    assert_eq!(joined.role, ServerRole::Satellite);
    assert_eq!(
        joined.hub.as_ref().unwrap().server_id,
        hub.server_id().into()
    );

    // Forwarded call exercises hub reply decoding and ensures the satellite's
    // uplink has cached HubInfo.
    let stats = sat_client.call::<LibraryStats>(&NoParams {}).await.unwrap();
    assert_eq!(stats.artists, 1);
    assert_eq!(stats.recordings, 2);

    let desc = sat_client
        .hello(&hello_params(
            "sat-client",
            ClientKind::Cli,
            ContractRange::CURRENT,
        ))
        .await
        .unwrap();
    assert_eq!(desc.server.role, ServerRole::Satellite);
    assert_eq!(desc.hub_contract_version, Some(expected_hub_range.version));
    assert_eq!(
        desc.server.lists,
        ritornel_client::contract::ListSupport::for_version(expected_hub_range.version)
    );
    assert_eq!(
        desc.server.lists.iter().any(|list| list
            .predicates
            .contains(&ritornel_client::contract::PredicateName::PlayedDuring)),
        expected_hub_range.version >= 19
    );
    assert_eq!(desc.hub_min_contract_version, Some(expected_hub_range.min));

    // Supported forwarded calls and features, and the satellite's own, stay
    // enabled; capabilities omitted by the hub degrade cleanly to false.
    assert!(sat_client.can::<LibraryStats>());
    assert!(sat_client.can::<LinkManage>());
    assert!(sat_client.can_feature(Capability::Players));
    assert!(sat_client.can_feature(Capability::CurationLookup));
    assert!(sat_client.can::<CurationLookup>());
    assert!(!sat_client.can::<LastfmReportCall>());
    assert!(!sat_client.can_feature(Capability::Lastfm));
    assert!(!sat_client.can::<DevicesList>());
    assert!(!sat_client.can_feature(Capability::Devices));
    assert!(!sat_client.can::<SourcesAdd>());

    let hub_stats = hub.stats().await;
    assert_eq!(hub_stats.link_grants, 1);
    assert!(!hub_stats.invite_available);

    // Stop the hub and trigger a forwarded call so the satellite drops its
    // hub snapshot immediately and notifies subscribed clients.
    hub.stop().await;
    let _ = sat_client.call::<LibraryStats>(&NoParams {}).await;
    wait_for_hub_cleared(&mut sat_client).await;
    assert!(!sat_client.can::<LibraryStats>());
    assert!(!sat_client.can_feature(Capability::CurationLookup));
    assert!(!sat_client.can::<CurationLookup>());
    assert!(sat_client.can::<LinkManage>());
    assert!(sat_client.can_feature(Capability::Players));

    drop(sat_client);
    sat.stop().await.unwrap();
}

#[test]
fn current_satellite_joins_floor_compatible_hub_with_capability_degradation() {
    run_async(async {
        let floor_hub = SyntheticPeer::start(PeerConfig::floor_compatible_hub(30))
            .await
            .unwrap();
        assert_satellite_pairs_with_synthetic_hub(floor_hub, floor_range(), 30).await;
    });
}

#[test]
fn current_satellite_joins_newer_hub_with_additive_wire_tolerance() {
    run_async(async {
        let newer_hub = SyntheticPeer::start(PeerConfig::newer_compatible_hub(31))
            .await
            .unwrap();
        assert_satellite_pairs_with_synthetic_hub(newer_hub, newer_compatible_range(), 31).await;
    });
}

/// A hub of contract 21 refuses a call that names `lookups`, whatever else it
/// names. Its other events reach the satellite's client all the same.
#[test]
fn satellite_asks_an_older_hub_only_for_topics_it_knows() {
    run_async(async {
        let hub = SyntheticPeer::start(PeerConfig {
            contract_range: ContractRange::new(21, MIN_CONTRACT_VERSION),
            ..PeerConfig::floor_compatible_hub(33)
        })
        .await
        .unwrap();
        let dir = scratch_dir();
        let sat = start_real_server(dir.path()).await;
        let mut sat_client = connect_local_owner(dir.path(), &sat).await;
        sat_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: test_id(33).into(),
                link: SecretUrl::new(hub.invite_link().to_string()),
            })
            .await
            .unwrap();
        let topics = [
            Topic::Library,
            Topic::Jobs,
            Topic::Players,
            Topic::Devices,
            Topic::Lookups,
        ];
        let held = sat_client.subscribe(&topics).await.unwrap().topics;
        assert!(held.contains(&Topic::Lookups));

        let library = json!({"topic": "library", "libraryRevision": 7, "catalogRevision": 7,
            "changed": ["stats"]});
        hub.push_raw_notification("event", library.clone());
        while !matches!(next_event(&mut sat_client).await, Event::Library(_)) {}

        // Without the others, there is nothing to tell the hub.
        sat_client.unsubscribe(&[Topic::Lookups]).await.unwrap();
        sat_client
            .unsubscribe(&[Topic::Library, Topic::Lookups])
            .await
            .unwrap();
        // No longer followed, so the next that arrives is of another topic.
        hub.push_raw_notification("event", library);
        hub.push_raw_notification("event", json!({"topic": "players"}));
        loop {
            match next_event(&mut sat_client).await {
                Event::Players => break,
                event => assert!(!matches!(event, Event::Library(_)), "{event:?}"),
            }
        }
        drop(sat_client);
        sat.stop().await.unwrap();
        hub.stop().await;
    });
}

/// A hub of contract 22 refuses `discs` (`since: 23`) while accepting `lookups`
/// (`since: 22`); a hub of contract 23 relays `Event::Discs` through a satellite
/// and the satellite refuses `discs.setProfile` as `HubOnly`.
#[test]
fn satellite_gates_discs_topic_at_contract_23_and_refuses_set_profile_locally() {
    run_async(async {
        let older_hub = SyntheticPeer::start(PeerConfig {
            contract_range: ContractRange::new(22, MIN_CONTRACT_VERSION),
            ..PeerConfig::floor_compatible_hub(34)
        })
        .await
        .unwrap();
        let dir = scratch_dir();
        let sat = start_real_server(dir.path()).await;
        let mut sat_client = connect_local_owner(dir.path(), &sat).await;
        sat_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: test_id(34).into(),
                link: SecretUrl::new(older_hub.invite_link().to_string()),
            })
            .await
            .unwrap();
        let held = sat_client
            .subscribe(&[Topic::Library, Topic::Lookups, Topic::Discs])
            .await
            .unwrap()
            .topics;
        assert!(held.contains(&Topic::Discs));
        assert!(held.contains(&Topic::Lookups));
        older_hub.push_raw_notification("event", json!({"topic": "lookups"}));
        while !matches!(next_event(&mut sat_client).await, Event::Lookups) {}

        // HubOnly::DiscProfiles is refused locally on the satellite without forwarding.
        let refused = sat_client
            .call_raw(
                "discs.setProfile",
                json!({
                    "commandId": CommandId::from(test_id(35)),
                    "driveKey": "drive-0000000000000000",
                    "reset": true,
                }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(refused, Error::Call(ref e) if e.kind() == ErrorCode::Unsupported),
            "{refused:?}"
        );
        drop(sat_client);
        sat.stop().await.unwrap();
        older_hub.stop().await;

        // Current contract 23 hub relays Event::Discs through a satellite.
        let v23_hub = SyntheticPeer::start(PeerConfig {
            contract_range: ContractRange::CURRENT,
            ..PeerConfig::floor_compatible_hub(36)
        })
        .await
        .unwrap();
        let dir2 = scratch_dir();
        let sat2 = start_real_server(dir2.path()).await;
        let mut sat2_client = connect_local_owner(dir2.path(), &sat2).await;
        sat2_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: test_id(36).into(),
                link: SecretUrl::new(v23_hub.invite_link().to_string()),
            })
            .await
            .unwrap();
        sat2_client.subscribe(&[Topic::Discs]).await.unwrap();
        let boot_id = BootId::from(test_id(37));
        v23_hub.push_raw_notification(
            "event",
            json!({"topic": "discs", "bootId": boot_id, "revision": 5}),
        );
        loop {
            if let Event::Discs(ev) = next_event(&mut sat2_client).await {
                assert_eq!(ev.boot_id, boot_id);
                assert_eq!(ev.revision, 5);
                break;
            }
        }
        drop(sat2_client);
        sat2.stop().await.unwrap();
        v23_hub.stop().await;
    });
}

async fn next_event(client: &mut Client) -> Event {
    let event = client.next_event().await.expect("the stream is open");
    event.expect("no decode error")
}

#[test]
fn client_tolerates_unknown_events_and_degrades_capabilities_live() {
    run_async(async {
        let hub = SyntheticPeer::start(PeerConfig::newer_compatible_hub(32))
            .await
            .unwrap();
        let mut client = Client::connect(hub.endpoint(), &hub.owner_credential())
            .await
            .unwrap();
        let desc = client
            .hello(&hello_params(
                "direct-client",
                ClientKind::Cli,
                ContractRange::CURRENT,
            ))
            .await
            .unwrap();
        assert_eq!(desc.server.contract_version, CONTRACT_VERSION + 1);
        assert!(client.can_feature(Capability::Players));
        assert!(!client.can_feature(Capability::Devices));

        client.subscribe(&[Topic::Servers]).await.unwrap();

        // Push an unknown future topic before a live Servers capability change;
        // the client must ignore the unknown topic and apply the Servers update.
        hub.push_raw_notification(
            "event",
            json!({
                "topic": "future_topic_v15",
                "revision": 99,
                "payload": { "extra": true },
            }),
        );
        hub.set_capabilities(vec![
            capability::DEVICES.to_owned(),
            capability::LINK.to_owned(),
        ])
        .await;

        let event = client
            .next_event()
            .await
            .expect("stream open")
            .expect("no decode error");
        assert!(matches!(event, Event::Servers(_)), "{event:?}");
        assert!(client.can_feature(Capability::Devices));
        assert!(!client.can_feature(Capability::Players));

        drop(client);
        hub.stop().await;
    });
}

#[test]
fn newer_satellite_links_older_real_hub_with_capability_degradation() {
    run_async(async {
        let dir = scratch_dir();
        let (hub, hub_client) = start_real_hub(dir.path()).await;
        let invite = issue_real_invite(&hub, &hub_client).await;
        let sat_id = test_id(41);
        let signer = Signer::from_seed([0x41; 32]);
        let newer = newer_compatible_range();

        let (status, body) =
            post_link_request(hub.endpoint(), &invite, sat_id, "newer-sat", &signer, newer)
                .await
                .unwrap();
        assert_eq!(status, 200, "{body}");
        let granted: LinkGranted = serde_json::from_str(&body).unwrap();

        let link_client = connect_peer_ws(
            hub.endpoint(),
            invite.key,
            &Credential::new(granted.token.expose()),
        )
        .await
        .unwrap();
        let desc = link_client
            .hello(&hello_params("newer-sat", ClientKind::Server, newer))
            .await
            .unwrap();
        assert_eq!(desc.server.server_id, hub.server_id().into());
        assert_eq!(desc.server.contract_version, CONTRACT_VERSION);
        assert_eq!(desc.server.min_contract_version, MIN_CONTRACT_VERSION);

        // Real hub started with default headless Run has no local audio output.
        assert!(!link_client.can::<PlaybackGet>());
        assert!(!link_client.can_feature(Capability::Playback));
        assert!(link_client.can::<LibraryStats>());

        // library.create sets revision 1; redeeming POST /v1/link registers the
        // satellite in library.db and advances library_revision to 2.
        let stats = link_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(stats.library_revision, 2);
        let link_status = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert!(
            link_status
                .satellites
                .iter()
                .any(|s| s.server_id == sat_id.into())
        );

        drop(link_client);
        drop(hub_client);
        hub.stop().await.unwrap();
    });
}

fn with_extra_field(mut base: Value, key: &str, value: Value) -> Value {
    base.as_object_mut().unwrap().insert(key.to_owned(), value);
    base
}

#[test]
fn strict_deny_unknown_fields_enforced_against_real_hub() {
    run_async(async {
        let dir = scratch_dir();
        let (hub, client) = start_real_hub(dir.path()).await;

        // 1. link.manage: valid control returns NotFound (never Invalid); adding
        // an unknown field fails Invalid naming that field.
        let manage_valid = json!({
            "type": "unlink",
            "commandId": CommandId::from(test_id(51)),
            "serverId": ServerId::from(test_id(59)),
        });
        let manage_control = client
            .call_raw("link.manage", manage_valid.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(manage_control, Error::Call(ref e) if e.kind() == ErrorCode::NotFound),
            "{manage_control:?}"
        );
        let manage_bad = client
            .call_raw(
                "link.manage",
                with_extra_field(manage_valid, "futureField", json!(true)),
            )
            .await
            .unwrap_err();
        assert_unknown_field_invalid(manage_bad, "futureField");

        // 2. devices.set: valid control returns NotFound (never Invalid); adding
        // an unknown field fails Invalid naming that field.
        let devices_valid = json!({
            "commandId": CommandId::from(test_id(52)),
            "deviceId": DeviceId::from(test_id(53)),
            "name": "Player",
        });
        let devices_control = client
            .call_raw("devices.set", devices_valid.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(devices_control, Error::Call(ref e) if e.kind() == ErrorCode::NotFound),
            "{devices_control:?}"
        );
        let devices_bad = client
            .call_raw(
                "devices.set",
                with_extra_field(devices_valid, "futureSyncFlag", json!(true)),
            )
            .await
            .unwrap_err();
        assert_unknown_field_invalid(devices_bad, "futureSyncFlag");

        // 3. imports.stage: valid control succeeds Ok; adding an unknown field on
        // either the request or a nested SpotifyStream fails Invalid naming it.
        let stream_valid = json!({
            "endedAtMs": 1_764_000_000_000i64,
            "playedMs": 180_000i64,
            "trackUri": "spotify:track:test123",
            "title": "Track",
            "artist": "Artist",
        });
        let imports_valid = json!({
            "commandId": CommandId::from(test_id(54)),
            "importRunId": ImportRunId::from(test_id(55)),
            "piece": 0,
            "pieces": 1,
            "reader": "ritornelctl 0.2.0",
            "streams": [stream_valid.clone()],
        });
        client
            .call_raw("imports.stage", imports_valid.clone())
            .await
            .unwrap();
        let imports_bad = client
            .call_raw(
                "imports.stage",
                with_extra_field(imports_valid, "futureImportField", json!("nope")),
            )
            .await
            .unwrap_err();
        assert_redacted_unknown_field_invalid(imports_bad);
        let stream_bad = client
            .call_raw(
                "imports.stage",
                json!({
                    "commandId": CommandId::from(test_id(56)),
                    "importRunId": ImportRunId::from(test_id(57)),
                    "piece": 0,
                    "pieces": 1,
                    "reader": "ritornelctl 0.2.0",
                    "streams": [with_extra_field(stream_valid, "futureStreamFlag", json!(1))],
                }),
            )
            .await
            .unwrap_err();
        assert_redacted_unknown_field_invalid(stream_bad);

        // 4. Contract 23 discs.* and ripping settings reject unknown fields.
        let set_profile_bad = client
            .call_raw(
                "discs.setProfile",
                json!({
                    "commandId": CommandId::from(test_id(58)),
                    "driveKey": "drive-0000000000000000",
                    "reset": true,
                    "futureProfileFlag": true,
                }),
            )
            .await
            .unwrap_err();
        assert_unknown_field_invalid(set_profile_bad, "futureProfileFlag");

        let ripping_settings_bad = client
            .call_raw(
                "server.setSettings",
                json!({
                    "commandId": CommandId::from(test_id(59)),
                    "ripping": {
                        "autoLookup": false,
                        "futureRippingFlag": 1,
                    },
                }),
            )
            .await
            .unwrap_err();
        assert_unknown_field_invalid(ripping_settings_bad, "futureRippingFlag");

        // 5. Unknown future RPC method returns Unsupported.
        let unknown_method = client
            .call_raw("catalog.futureV15Method", json!({}))
            .await
            .unwrap_err();
        assert!(
            matches!(unknown_method, Error::Call(ref e) if e.kind() == ErrorCode::Unsupported),
            "{unknown_method:?}"
        );

        drop(client);
        hub.stop().await.unwrap();
    });
}
