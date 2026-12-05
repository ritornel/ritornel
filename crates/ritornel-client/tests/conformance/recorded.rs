//! Deterministic replay of wire-frame fixtures recorded from the real
//! `ritornel-server` (verified against live server output in
//! `apps/server/tests/integration/conformance_record.rs`).
//!
//! Each fixture is plain JSON (`fixtures/*.json`) so the same recorded wire
//! transcripts can be replayed across client implementations without linking
//! the server crate.

use ritornel_client::contract::methods::{JobsList, PlaybackGet, PlaybackPause, PlayersListCall};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, ErrorCode, Event, Frame, HelloParams, Id, MIN_CONTRACT_VERSION,
    NoParams, PlaybackCommandParams, PlaybackGetParams, ReceiptStatus, Repeat, RequestId,
    ServerRole, Topic,
};
use ritornel_client::{Client, Error};
use serde::Deserialize;
use serde_json::Value;

use crate::held::Held;
use crate::server::{Server, connect, next_event, within};

const FIXTURE_OUT_OF_ORDER: &str = include_str!("fixtures/out_of_order_responses.json");
const FIXTURE_SERVER_AND_PLAYBACK: &str = include_str!("fixtures/server_and_playback_events.json");
const FIXTURE_RECONNECT_REFRESH: &str = include_str!("fixtures/reconnect_refresh.json");
const FIXTURE_HELD_AND_LOST: &str = include_str!("fixtures/held_and_lost_connection.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Direction {
    C2s,
    S2c,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CloseMode {
    Clean,
    Drop,
}

#[derive(Debug, Deserialize)]
struct RecordedStep {
    dir: Direction,
    frame: Value,
}

#[derive(Debug, Deserialize)]
struct RecordedSession {
    steps: Vec<RecordedStep>,
    close: CloseMode,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedFixture {
    schema_version: u32,
    contract_version: u32,
    name: String,
    description: String,
    sessions: Vec<RecordedSession>,
}

fn load_fixture(raw: &str) -> RecordedFixture {
    let fixture: RecordedFixture = serde_json::from_str(raw).expect("valid conformance fixture");
    assert_eq!(fixture.schema_version, 1, "{}", fixture.name);
    assert_eq!(
        fixture.contract_version, CONTRACT_VERSION,
        "{}",
        fixture.name
    );
    assert!(!fixture.name.is_empty());
    assert!(!fixture.description.is_empty());
    assert!(!fixture.sessions.is_empty(), "{}", fixture.name);
    for session in &fixture.sessions {
        assert!(!session.steps.is_empty(), "{}", fixture.name);
        for step in &session.steps {
            let encoded = serde_json::to_string(&step.frame).unwrap();
            let decoded = Frame::decode(&encoded).unwrap_or_else(|err| {
                panic!(
                    "fixture {} has invalid JSON-RPC frame ({err:?}): {encoded}",
                    fixture.name
                )
            });
            match step.dir {
                Direction::C2s => assert!(
                    matches!(decoded, Frame::Request(_)),
                    "c2s step in {} must be a request: {encoded}",
                    fixture.name
                ),
                Direction::S2c => assert!(
                    matches!(decoded, Frame::Response(_) | Frame::Notification(_)),
                    "s2c step in {} must be a response or notification: {encoded}",
                    fixture.name
                ),
            }
        }
    }
    fixture
}

/// Replays one recorded session over an in-memory WebSocket pair, checking that
/// every client-to-server request matches the recorded `id`, `method`, and
/// `params`, delivering every recorded server-to-client frame verbatim, and
/// ending the connection with the recorded `CloseMode`.
async fn drive_recorded_session(mut server: Server, session: &RecordedSession) {
    for step in &session.steps {
        match step.dir {
            Direction::C2s => {
                let method = step.frame["method"]
                    .as_str()
                    .expect("recorded c2s frame has method");
                let expected_id = step.frame["id"]
                    .as_i64()
                    .expect("recorded c2s frame has numeric id");
                let expected_params = step.frame["params"].clone();
                let asked = server.asked(method).await;
                assert_eq!(asked.id, RequestId::Number(expected_id), "{method}");
                assert_eq!(asked.params, expected_params, "{method}");
            }
            Direction::S2c => {
                let raw = serde_json::to_string(&step.frame).unwrap();
                server.say(&raw).await;
            }
        }
    }
    match session.close {
        CloseMode::Clean => server.close().await,
        CloseMode::Drop => drop(server),
    }
}

fn hello_params() -> HelloParams {
    HelloParams {
        presence: None,
        name: "conformance-client".to_owned(),
        kind: ClientKind::Cli,
        version: "0.1.0".to_owned(),
        contract_version: CONTRACT_VERSION,
        min_contract_version: MIN_CONTRACT_VERSION,
    }
}

fn fixture_id(seq: u64) -> Id {
    format!("00000000-0000-7000-8000-{seq:012x}")
        .parse()
        .expect("valid fixture id")
}

async fn drain_to_end(client: &mut Client) -> Vec<Event> {
    let mut events = Vec::new();
    while let Some(item) = within("event stream end", client.next_event()).await {
        events.push(item.expect("no event stream error"));
    }
    events
}

#[test]
fn all_recorded_conformance_fixtures_parse_and_validate() {
    for (raw, expected_name) in [
        (FIXTURE_OUT_OF_ORDER, "out_of_order_responses"),
        (FIXTURE_SERVER_AND_PLAYBACK, "server_and_playback_events"),
        (FIXTURE_RECONNECT_REFRESH, "reconnect_refresh"),
        (FIXTURE_HELD_AND_LOST, "held_and_lost_connection"),
    ] {
        let fixture = load_fixture(raw);
        assert_eq!(fixture.name, expected_name);
    }
}

#[tokio::test(start_paused = true)]
async fn recorded_out_of_order_responses_match_their_callers() {
    let fixture = load_fixture(FIXTURE_OUT_OF_ORDER);
    assert_eq!(fixture.sessions.len(), 1);
    let session = &fixture.sessions[0];

    // Confirm the fixture actually delivers reply 4 before reply 3.
    let s2c_reply_ids: Vec<i64> = session
        .steps
        .iter()
        .filter(|s| s.dir == Direction::S2c)
        .filter_map(|s| s.frame.get("id").and_then(Value::as_i64))
        .collect();
    assert_eq!(s2c_reply_ids, vec![1, 2, 4, 3, 5]);

    let (mut client, server) = connect().await;
    let ((), ()) = within("out-of-order replay", async {
        tokio::join!(
            async {
                let desc = client.hello(&hello_params()).await.unwrap();
                assert_eq!(desc.server.role, ServerRole::Hub);
                assert_eq!(desc.server.name, "Conformance Hub");

                let sub = client.subscribe(&[Topic::Playback]).await.unwrap();
                assert_eq!(sub.topics, vec![Topic::Playback]);

                let (players, jobs) = tokio::join!(
                    client.call::<PlayersListCall>(&NoParams {}),
                    client.call::<JobsList>(&NoParams {}),
                );
                let players = players.unwrap();
                assert_eq!(players.players.len(), 1);
                assert_eq!(
                    players.players[0].player_id,
                    Id::from(desc.server.server_id).into()
                );
                assert!(jobs.unwrap().jobs.is_empty());

                let state = client
                    .call::<PlaybackGet>(&PlaybackGetParams::default())
                    .await
                    .unwrap();
                assert_eq!(state.revision, 0);
                assert_eq!(drain_to_end(&mut client).await, []);
            },
            drive_recorded_session(server, session),
        )
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn recorded_server_and_playback_events_update_descriptor_and_held_state() {
    let fixture = load_fixture(FIXTURE_SERVER_AND_PLAYBACK);
    assert_eq!(fixture.sessions.len(), 1);
    let session = &fixture.sessions[0];

    let (mut client, server) = connect().await;
    let ((), ()) = within("coalesced events replay", async {
        tokio::join!(
            async {
                let desc = client.hello(&hello_params()).await.unwrap();
                assert_eq!(desc.server.role, ServerRole::Unassigned);
                assert_eq!(desc.server.name, "Conformance Hub");

                let sub = client
                    .subscribe(&[
                        Topic::Servers,
                        Topic::Playback,
                        Topic::Library,
                        Topic::Queue,
                    ])
                    .await
                    .unwrap();
                assert!(sub.server.is_some());

                let mut held = Held::default();
                let ev1 = next_event(&mut client).await;
                assert!(matches!(
                    &ev1,
                    Event::Servers(s) if s.server.is_this_server && s.server.role == ServerRole::Hub
                ));
                held.take(ev1);
                assert_eq!(
                    client.descriptor().unwrap().server.role,
                    ServerRole::Hub,
                    "Client descriptor tracks live Event::Servers role changes"
                );

                let ev_lib = next_event(&mut client).await;
                assert!(matches!(
                    &ev_lib,
                    Event::Library(lib) if lib.library_revision == 2 && lib.changed.len() == 4
                ));

                let ev2 = next_event(&mut client).await;
                assert!(matches!(
                    &ev2,
                    Event::Servers(s) if s.server.name == "Conformance Hub Renamed"
                ));
                held.take(ev2);
                assert_eq!(
                    client.descriptor().unwrap().server.name,
                    "Conformance Hub Renamed"
                );

                let ev_queue = next_event(&mut client).await;
                assert!(matches!(ev_queue, Event::Queue(q) if q.queue_revision == 1));
                let ev3 = next_event(&mut client).await;
                held.take(ev3);
                let ev4 = next_event(&mut client).await;
                held.take(ev4);

                let state = client
                    .call::<PlaybackGet>(&PlaybackGetParams::default())
                    .await
                    .unwrap();
                assert_eq!(
                    held.playback.as_ref().map(|p| p.revision),
                    Some(state.revision)
                );
                assert!(state.muted);
                assert!(state.shuffle);
                assert_eq!(state.repeat, Repeat::All);
                assert!((state.volume - 0.25).abs() < 1e-6);
                assert_eq!(drain_to_end(&mut client).await, []);
            },
            drive_recorded_session(server, session),
        )
    })
    .await;
}

/// Replays real recorded server `PlaybackEvent` (rev 4) and `PlaybackGet`
/// (rev 3) wire shapes when intermediate revisions were coalesced/skipped and
/// the newer event arrives ahead of the older snapshot reply.
#[tokio::test(start_paused = true)]
async fn recorded_coalesced_revision_jump_outranks_stale_snapshot() {
    let fixture = load_fixture(FIXTURE_RECONNECT_REFRESH);
    let session = &fixture.sessions[1];
    let stale_snapshot = session
        .steps
        .iter()
        .find(|s| s.dir == Direction::S2c && s.frame.get("id").and_then(Value::as_i64) == Some(3))
        .expect("recorded playback.get rev 3 reply")
        .frame["result"]
        .clone();
    let newer_event_frame = session
        .steps
        .iter()
        .find(|s| {
            s.dir == Direction::S2c
                && s.frame.get("method").and_then(Value::as_str) == Some("event")
                && s.frame["params"]["topic"].as_str() == Some("playback")
        })
        .expect("recorded playback event rev 4")
        .frame
        .clone();

    let (mut client, mut server) = connect().await;
    let ask = PlaybackGetParams::default();
    let (reply, ()) = within("coalesced jump replay", async {
        tokio::join!(client.call::<PlaybackGet>(&ask), async {
            let asked = server.asked("playback.get").await;
            let raw_event = serde_json::to_string(&newer_event_frame).unwrap();
            server.say(&raw_event).await;
            server.answer(&asked, stale_snapshot).await;
            server.close().await;
        })
    })
    .await;
    let snapshot = reply.unwrap();
    assert_eq!(snapshot.revision, 3);

    let mut held = Held::default();
    for event in drain_to_end(&mut client).await {
        held.take(event);
    }
    // Applying the stale rev 3 reply after the coalesced rev 4 event must keep rev 4.
    held.take_playback(snapshot);
    let shown = held.playback.as_ref().unwrap();
    assert_eq!(shown.revision, 4);
    assert!(!shown.muted);
}

#[tokio::test(start_paused = true)]
async fn recorded_reconnect_refresh_replaces_stale_state_across_sessions() {
    let fixture = load_fixture(FIXTURE_RECONNECT_REFRESH);
    assert_eq!(fixture.sessions.len(), 2);

    // Session 1: observes initial rev 1 and event rev 2, then disconnects.
    let (mut client1, server1) = connect().await;
    let ((), ()) = within("reconnect session 1", async {
        tokio::join!(
            async {
                client1.hello(&hello_params()).await.unwrap();
                client1
                    .subscribe(&[Topic::Servers, Topic::Playback])
                    .await
                    .unwrap();
                let mut held = Held::default();
                held.take_playback(
                    client1
                        .call::<PlaybackGet>(&PlaybackGetParams::default())
                        .await
                        .unwrap(),
                );
                assert_eq!(held.playback.as_ref().unwrap().revision, 0);
                held.take(next_event(&mut client1).await);
                assert_eq!(held.playback.as_ref().unwrap().revision, 1);
                assert_eq!(held.playback.as_ref().unwrap().repeat, Repeat::One);
                assert_eq!(drain_to_end(&mut client1).await, []);
            },
            drive_recorded_session(server1, &fixture.sessions[0]),
        )
    })
    .await;

    // Session 2: reconnects after missed revisions 2..3, refreshes via snapshot,
    // and advances monotonically on live event rev 4.
    let (mut client2, server2) = connect().await;
    let ((), ()) = within("reconnect session 2", async {
        tokio::join!(
            async {
                client2.hello(&hello_params()).await.unwrap();
                client2
                    .subscribe(&[Topic::Servers, Topic::Playback])
                    .await
                    .unwrap();
                let mut held = Held::default();
                let refreshed = client2
                    .call::<PlaybackGet>(&PlaybackGetParams::default())
                    .await
                    .unwrap();
                assert_eq!(refreshed.revision, 3);
                assert!(refreshed.muted);
                assert!(refreshed.shuffle);
                assert_eq!(refreshed.repeat, Repeat::All);
                held.take_playback(refreshed);

                held.take(next_event(&mut client2).await);
                let final_state = held.playback.as_ref().unwrap();
                assert_eq!(final_state.revision, 4);
                assert!(!final_state.muted);
                assert_eq!(drain_to_end(&mut client2).await, []);
            },
            drive_recorded_session(server2, &fixture.sessions[1]),
        )
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn recorded_held_and_lost_connection_and_targeted_player_subscription() {
    let fixture = load_fixture(FIXTURE_HELD_AND_LOST);
    assert_eq!(fixture.sessions.len(), 2);
    assert_eq!(fixture.sessions[0].close, CloseMode::Drop);
    assert_eq!(fixture.sessions[1].close, CloseMode::Clean);

    // Session 1: targeted subscribe_player / unsubscribe_player, server Invalid
    // refusal for non-per-player topic, then two held RPCs aborted by abrupt drop.
    let (mut client1, server1) = connect().await;
    let ((), ()) = within("held-and-lost session 1", async {
        tokio::join!(
            async {
                let desc = client1.hello(&hello_params()).await.unwrap();
                let server_id = desc.server.server_id;

                let sub = client1
                    .subscribe_player(Id::from(server_id), &[Topic::Playback, Topic::Queue])
                    .await
                    .unwrap();
                assert_eq!(sub.player_id, Some(Id::from(server_id).into()));
                assert_eq!(sub.topics, vec![Topic::Playback, Topic::Queue]);

                let unsub = client1
                    .unsubscribe_player(Id::from(server_id), &[Topic::Queue])
                    .await
                    .unwrap();
                assert_eq!(unsub.player_id, Some(Id::from(server_id).into()));
                assert_eq!(unsub.topics, vec![Topic::Playback]);

                let bad = client1
                    .subscribe_player(Id::from(server_id), &[Topic::Servers])
                    .await
                    .unwrap_err();
                assert!(matches!(bad, Error::Call(rpc) if rpc.data.code == ErrorCode::Invalid));

                let (jobs, players) = tokio::join!(
                    client1.call::<JobsList>(&NoParams {}),
                    client1.call::<PlayersListCall>(&NoParams {}),
                );
                assert!(matches!(jobs, Err(Error::Transport(_))), "{jobs:?}");
                assert!(matches!(players, Err(Error::Transport(_))), "{players:?}");

                let after = client1.call::<JobsList>(&NoParams {}).await;
                assert!(matches!(after, Err(Error::Transport(_))), "{after:?}");
                assert_eq!(drain_to_end(&mut client1).await, []);
            },
            drive_recorded_session(server1, &fixture.sessions[0]),
        )
    })
    .await;

    // Session 2: reconnect and replay idempotent command receipt.
    let (mut client2, server2) = connect().await;
    let idempotency_key = fixture_id(2);
    let ((), ()) = within("held-and-lost session 2", async {
        tokio::join!(
            async {
                client2.hello(&hello_params()).await.unwrap();
                let pause = PlaybackCommandParams {
                    player_id: None,
                    command_id: idempotency_key.into(),
                };
                let first = client2.call::<PlaybackPause>(&pause).await.unwrap();
                let retry = client2.call::<PlaybackPause>(&pause).await.unwrap();
                assert_eq!(first, retry);
                assert_eq!(first.receipt.command_id, idempotency_key.into());
                assert_eq!(first.receipt.status, ReceiptStatus::Done);
                assert_eq!(drain_to_end(&mut client2).await, []);
            },
            drive_recorded_session(server2, &fixture.sessions[1]),
        )
    })
    .await;
}
