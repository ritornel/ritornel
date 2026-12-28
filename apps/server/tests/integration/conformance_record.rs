//! Records real `ritornel-server` WebSocket wire frames into deterministic
//! conformance fixtures under `crates/ritornel-client/tests/conformance/fixtures/`
//! and verifies on every test run that live server output matches the committed
//! fixtures (use `RITORNEL_BLESS=1` with `--all-features` to regenerate).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use ritornel_client::contract::methods::{
    JobsList, LibraryCreate, PlaybackGet, PlaybackPause, PlaybackSet, PlayersListCall,
};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, ErrorCode, Event, HelloParams, Id, LibraryCreateParams,
    MIN_CONTRACT_VERSION, NoParams, PlaybackCommandParams, PlaybackGetParams, PlaybackSetParams,
    Repeat, TokenRole, Topic,
};
use ritornel_client::{Client, Credential, Error};
use ritornel_engine::{Clock, OsEntropy};
use ritornel_server::{Bounds, HeldDir, Listen, Output, PlaybackRun, Run, Server};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::{HeaderName, HeaderValue};

use super::support::{Scratch, bounded, token_in};

const FIXTURE_SCHEMA_VERSION: u32 = 1;
const FIXED_CLOCK_MS: i64 = 1_764_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Direction {
    C2s,
    S2c,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CloseMode {
    Clean,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RecordedStep {
    dir: Direction,
    frame: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RecordedSession {
    steps: Vec<RecordedStep>,
    close: CloseMode,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedFixture {
    schema_version: u32,
    contract_version: u32,
    name: String,
    description: String,
    sessions: Vec<RecordedSession>,
}

/// Fixed clock for deterministic server startup and timestamps.
#[derive(Debug)]
struct FixedClock(i64);

impl Clock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

/// Behavior of a transparent WebSocket recording proxy for one session.
#[derive(Clone, Copy)]
enum ProxyMode {
    /// Forward every text frame immediately in arrival order.
    PassThrough,
    /// Hold the responses to requests `(first_id, second_id)` until both arrive
    /// from the real server, then deliver `second_id` before `first_id`.
    ReversePair(i64, i64),
    /// Record requests `(first_id, second_id)` without forwarding or replying,
    /// then drop the client WebSocket abruptly.
    DropAfterRequests(i64, i64),
}

struct RecordingServer {
    server: Server,
    scratch: Scratch,
}

impl RecordingServer {
    async fn start(prefix: &str) -> Self {
        let scratch = Scratch::new(prefix);
        let run = Run {
            name: Some("Conformance Hub".to_owned()),
            computer_name: Some("Conformance Hub".to_owned()),
            external_players: None,
            keep_awake: false,
            playback: PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                media_session: false,
                ..PlaybackRun::default()
            },
            ..Run::default()
        };
        let server = Server::start_run(
            HeldDir::take(scratch.data_dir()).unwrap(),
            Listen::on_port(0),
            Arc::new(FixedClock(FIXED_CLOCK_MS)),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        Self { server, scratch }
    }

    fn credential(&self) -> Credential {
        Credential::new(token_in(&self.scratch.data_dir()))
    }

    fn token(&self) -> String {
        token_in(&self.scratch.data_dir())
    }

    fn endpoint(&self) -> SocketAddr {
        self.server.endpoint()
    }

    /// A separate helper client connected directly in-memory so mutations
    /// initiated outside the recorded session do not race with its RPC replies.
    async fn actor(&self) -> Client {
        let (tx, rx) = self.server.connect_in_memory(TokenRole::Owner);
        let client = Client::over_memory(tx, rx);
        client
            .hello(&hello_params("conformance-actor"))
            .await
            .unwrap();
        client
    }
}

fn hello_params(name: &str) -> HelloParams {
    HelloParams {
        presence: None,
        name: name.to_owned(),
        kind: ClientKind::Cli,
        version: "0.1.0".to_owned(),
        contract_version: CONTRACT_VERSION,
        min_contract_version: MIN_CONTRACT_VERSION,
    }
}

fn idempotency_id(seed: u8) -> Id {
    let mut bytes = [0u8; 16];
    bytes[6] = 0x70;
    bytes[8] = 0x80;
    bytes[15] = seed;
    Id::from_bytes(bytes)
}

fn frame_id(frame: &Value) -> Option<i64> {
    frame.get("id").and_then(Value::as_i64)
}

/// Runs one client session against a real `ritornel-server` through a
/// transparent WebSocket recording proxy and returns the recorded wire steps.
async fn record_session<F, Fut>(
    server: &RecordingServer,
    mode: ProxyMode,
    drive: F,
) -> RecordedSession
where
    F: FnOnce(Client) -> Fut,
    Fut: Future<Output = ()>,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let upstream = server.endpoint();
    let token = server.token();

    let proxy = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut client_ws = tokio_tungstenite::accept_async(tcp).await.unwrap();

        let mut req = format!("ws://{upstream}/v1/ws")
            .into_client_request()
            .unwrap();
        req.headers_mut().insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        let (mut server_ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

        let mut steps = Vec::new();
        let mut close = CloseMode::Clean;
        let mut held_replies: HashMap<i64, (String, Value)> = HashMap::new();
        let mut held_drop_requests = (false, false);

        loop {
            tokio::select! {
                incoming = client_ws.next() => {
                    match incoming {
                        Some(Ok(Message::Text(text))) => {
                            let text_str = text.to_string();
                            let frame: Value = serde_json::from_str(&text_str).unwrap();
                            steps.push(RecordedStep {
                                dir: Direction::C2s,
                                frame: frame.clone(),
                            });
                            if let ProxyMode::DropAfterRequests(first, second) = mode {
                                if frame_id(&frame) == Some(first) {
                                    held_drop_requests.0 = true;
                                    continue;
                                }
                                if frame_id(&frame) == Some(second) {
                                    held_drop_requests.1 = true;
                                    if held_drop_requests == (true, true) {
                                        close = CloseMode::Drop;
                                        drop(client_ws);
                                        let _ = server_ws.close(None).await;
                                        break;
                                    }
                                    continue;
                                }
                            }
                            server_ws.send(Message::Text(text)).await.unwrap();
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = server_ws.send(Message::Ping(payload)).await;
                        }
                        Some(Ok(Message::Pong(payload))) => {
                            let _ = server_ws.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(frame))) => {
                            let _ = server_ws.send(Message::Close(frame)).await;
                            break;
                        }
                        None | Some(Err(_)) => break,
                        Some(Ok(_)) => {}
                    }
                }
                outgoing = server_ws.next() => {
                    match outgoing {
                        Some(Ok(Message::Text(text))) => {
                            let text_str = text.to_string();
                            let frame: Value = serde_json::from_str(&text_str).unwrap();
                            if let ProxyMode::ReversePair(first, second) = mode
                                && let Some(id) = frame_id(&frame)
                                && (id == first || id == second)
                            {
                                held_replies.insert(id, (text_str, frame));
                                if held_replies.contains_key(&first)
                                    && held_replies.contains_key(&second)
                                {
                                    let (second_raw, second_val) =
                                        held_replies.remove(&second).unwrap();
                                    let (first_raw, first_val) =
                                        held_replies.remove(&first).unwrap();
                                    steps.push(RecordedStep {
                                        dir: Direction::S2c,
                                        frame: second_val,
                                    });
                                    client_ws.send(Message::text(second_raw)).await.unwrap();
                                    steps.push(RecordedStep {
                                        dir: Direction::S2c,
                                        frame: first_val,
                                    });
                                    client_ws.send(Message::text(first_raw)).await.unwrap();
                                }
                                continue;
                            }
                            steps.push(RecordedStep {
                                dir: Direction::S2c,
                                frame,
                            });
                            if client_ws.send(Message::Text(text)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            let _ = client_ws.send(Message::Ping(payload)).await;
                        }
                        Some(Ok(Message::Pong(payload))) => {
                            let _ = client_ws.send(Message::Pong(payload)).await;
                        }
                        Some(Ok(Message::Close(frame))) => {
                            let _ = client_ws.send(Message::Close(frame)).await;
                            break;
                        }
                        None | Some(Err(_)) => break,
                        Some(Ok(_)) => {}
                    }
                }
            }
        }
        RecordedSession { steps, close }
    });

    let client = Client::connect(proxy_addr, &server.credential())
        .await
        .unwrap();
    drive(client).await;
    proxy.await.unwrap()
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if *b != b'-' {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

/// A prefixed ID, `<prefix>_<32 hex digits>`, split into its prefix and digits.
fn prefixed(text: &str) -> Option<(&str, &str)> {
    let (prefix, hex) = text.rsplit_once('_')?;
    let digits = hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (digits && !prefix.is_empty()).then_some((prefix, hex))
}

/// Deterministically normalizes run-specific UUIDs and machine-dependent fields
/// across every frame in a recorded fixture while preserving wire structure and
/// cross-frame UUID equality.
struct Normalizer {
    uuids: HashMap<String, String>,
    next_uuid: u64,
}

impl Normalizer {
    fn new() -> Self {
        Self {
            uuids: HashMap::new(),
            next_uuid: 0,
        }
    }

    fn map_uuid(&mut self, original: &str) -> String {
        if let Some(mapped) = self.uuids.get(original) {
            return mapped.clone();
        }
        self.next_uuid += 1;
        let mapped = format!("00000000-0000-7000-8000-{:012x}", self.next_uuid);
        self.uuids.insert(original.to_owned(), mapped.clone());
        mapped
    }

    fn normalize_value(&mut self, value: &mut Value, parent_key: Option<&str>) {
        match value {
            Value::String(text) => {
                if parent_key == Some("publicKey") {
                    *text = "0".repeat(64);
                } else if is_uuid(text) {
                    *text = self.map_uuid(text);
                } else if let Some((prefix, hex)) = prefixed(text) {
                    // The same entity maps alike, bare or prefixed.
                    let (a, b, c, d, e) = (
                        &hex[..8],
                        &hex[8..12],
                        &hex[12..16],
                        &hex[16..20],
                        &hex[20..],
                    );
                    let mapped = self.map_uuid(&format!("{a}-{b}-{c}-{d}-{e}"));
                    *text = format!("{prefix}_{}", mapped.replace('-', ""));
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.normalize_value(item, None);
                }
            }
            Value::Object(map) => {
                let keys: Vec<String> = map.keys().cloned().collect();
                for key in keys {
                    if let Some(entry) = map.get_mut(&key) {
                        self.normalize_value(entry, Some(&key));
                    }
                }
            }
            _ => {}
        }
    }

    fn normalize_fixture(&mut self, fixture: &mut RecordedFixture) {
        for session in &mut fixture.sessions {
            for step in &mut session.steps {
                self.normalize_value(&mut step.frame, None);
            }
        }
    }
}

/// Removes optional server capabilities compiled out of the current build from
/// expected fixtures so parity tests pass under `--all-features`, headless hub,
/// and `--no-default-features` alike.
fn project_capabilities_for_build(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                project_capabilities_for_build(item);
            }
        }
        Value::Object(map) => {
            if let Some(Value::Array(caps)) = map.get_mut("capabilities") {
                let optional = [
                    ("lastfm", cfg!(feature = "lastfm")),
                    ("devices", cfg!(feature = "portable-sync")),
                    ("discs", cfg!(feature = "discs")),
                    ("curation.lookup", cfg!(feature = "musicbrainz")),
                ];
                caps.retain(|cap| {
                    optional
                        .iter()
                        .find(|(name, _)| cap.as_str() == Some(*name))
                        .is_none_or(|(_, enabled)| *enabled)
                });
            }
            for entry in map.values_mut() {
                project_capabilities_for_build(entry);
            }
        }
        _ => {}
    }
}

fn fixture_path(name: &str) -> PathBuf {
    let package =
        std::env::var_os("CARGO_MANIFEST_DIR").expect("run snapshots with Cargo or nextest");
    PathBuf::from(package)
        .join("../../crates/ritornel-client/tests/conformance/fixtures")
        .join(format!("{name}.json"))
}

fn check_or_bless(mut recorded: RecordedFixture) {
    let mut normalizer = Normalizer::new();
    normalizer.normalize_fixture(&mut recorded);

    let path = fixture_path(&recorded.name);
    if std::env::var_os("RITORNEL_BLESS").is_some() {
        #[cfg(all(
            feature = "portable-sync",
            feature = "musicbrainz",
            feature = "lastfm",
            feature = "discs"
        ))]
        {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let json = format!("{}\n", serde_json::to_string_pretty(&recorded).unwrap());
            std::fs::write(&path, json).unwrap();
            return;
        }
        #[cfg(not(all(
            feature = "portable-sync",
            feature = "musicbrainz",
            feature = "lastfm",
            feature = "discs"
        )))]
        panic!(
            "RITORNEL_BLESS=1 requires portable-sync, musicbrainz, lastfm and discs features \
             (default or --all-features)"
        );
    }

    let committed_text = std::fs::read_to_string(&path).unwrap_or_else(|err| {
        panic!(
            "missing recorded conformance fixture {} ({err}); run with RITORNEL_BLESS=1",
            path.display()
        )
    });
    let mut expected: RecordedFixture = serde_json::from_str(&committed_text).unwrap();
    for session in &mut expected.sessions {
        for step in &mut session.steps {
            project_capabilities_for_build(&mut step.frame);
        }
    }
    assert_eq!(
        recorded,
        expected,
        "live ritornel-server wire output drifted from {} (run with RITORNEL_BLESS=1 to update)",
        path.display()
    );
}

async fn next_event(client: &mut Client) -> Event {
    client
        .next_event()
        .await
        .expect("event stream ended early")
        .expect("unexpected event stream error")
}

async fn record_out_of_order_responses() -> RecordedFixture {
    let srv = RecordingServer::start("ritornel-conf-ooo-").await;
    let actor = srv.actor().await;
    actor
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: idempotency_id(1).into(),
        })
        .await
        .unwrap();

    // Request 1 = server.hello, 2 = events.subscribe, 3 = players.list, 4 = jobs.list.
    let session = record_session(&srv, ProxyMode::ReversePair(3, 4), |client| async move {
        client
            .hello(&hello_params("conformance-client"))
            .await
            .unwrap();
        client.subscribe(&[Topic::Playback]).await.unwrap();
        let (players, jobs) = tokio::join!(
            client.call::<PlayersListCall>(&NoParams {}),
            client.call::<JobsList>(&NoParams {}),
        );
        assert_eq!(players.unwrap().players.len(), 1);
        assert!(jobs.unwrap().jobs.is_empty());
        let state = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(state.revision, 0);
    })
    .await;

    drop(actor);
    srv.server.stop().await.unwrap();
    RecordedFixture {
        schema_version: FIXTURE_SCHEMA_VERSION,
        contract_version: CONTRACT_VERSION,
        name: "out_of_order_responses".to_owned(),
        description: concat!(
            "Real ritornel-server responses delivered out of request order ",
            "for concurrent players.list and jobs.list calls.",
        )
        .to_owned(),
        sessions: vec![session],
    }
}

async fn record_server_and_playback_events() -> RecordedFixture {
    let srv = RecordingServer::start("ritornel-conf-events-").await;
    let actor = srv.actor().await;
    let server = &srv.server;

    let session = record_session(&srv, ProxyMode::PassThrough, |mut client| async move {
        client
            .hello(&hello_params("conformance-client"))
            .await
            .unwrap();
        client
            .subscribe(&[
                Topic::Servers,
                Topic::Playback,
                Topic::Library,
                Topic::Queue,
            ])
            .await
            .unwrap();

        actor
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: idempotency_id(1).into(),
            })
            .await
            .unwrap();
        let ev = next_event(&mut client).await;
        assert!(
            matches!(ev, Event::Servers(_)),
            "unexpected event after library.create: {ev:?}"
        );

        server.rename("Conformance Hub Renamed").unwrap();
        let ev = next_event(&mut client).await;
        assert!(
            matches!(ev, Event::Servers(ref s) if s.server.name == "Conformance Hub Renamed"),
            "unexpected servers event after rename: {ev:?}"
        );

        actor
            .call::<PlaybackSet>(&PlaybackSetParams {
                player_id: None,
                command_id: idempotency_id(2).into(),
                volume: Some(0.5),
                muted: None,
                shuffle: Some(true),
                repeat: Some(Repeat::All),
            })
            .await
            .unwrap();
        let ev = next_event(&mut client).await;
        assert!(
            matches!(ev, Event::Queue(q) if q.queue_revision == 1),
            "unexpected queue event after shuffle toggle: {ev:?}"
        );
        let ev = next_event(&mut client).await;
        assert!(
            matches!(ev, Event::Playback(ref p) if p.state.revision == 1),
            "unexpected playback event 1: {ev:?}"
        );

        actor
            .call::<PlaybackSet>(&PlaybackSetParams {
                player_id: None,
                command_id: idempotency_id(3).into(),
                volume: Some(0.25),
                muted: Some(true),
                shuffle: None,
                repeat: None,
            })
            .await
            .unwrap();
        let ev = next_event(&mut client).await;
        assert!(
            matches!(ev, Event::Playback(ref p) if p.state.revision == 2),
            "unexpected playback event 2: {ev:?}"
        );

        let state = client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert!(state.muted);
        assert_eq!(state.repeat, Repeat::All);
        assert!(state.shuffle);
    })
    .await;

    srv.server.stop().await.unwrap();
    RecordedFixture {
        schema_version: FIXTURE_SCHEMA_VERSION,
        contract_version: CONTRACT_VERSION,
        name: "server_and_playback_events".to_owned(),
        description: concat!(
            "Real ritornel-server Servers, Queue, and Playback event ",
            "stream updating descriptor state and monotonic playback revisions.",
        )
        .to_owned(),
        sessions: vec![session],
    }
}

async fn record_reconnect_refresh() -> RecordedFixture {
    let srv = RecordingServer::start("ritornel-conf-reconn-").await;
    let actor = srv.actor().await;
    actor
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: idempotency_id(1).into(),
        })
        .await
        .unwrap();

    let first = record_session(&srv, ProxyMode::PassThrough, |mut client| {
        let actor = &actor;
        async move {
            client
                .hello(&hello_params("conformance-client"))
                .await
                .unwrap();
            client
                .subscribe(&[Topic::Servers, Topic::Playback])
                .await
                .unwrap();
            let initial = client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            assert_eq!(initial.revision, 0);

            actor
                .call::<PlaybackSet>(&PlaybackSetParams {
                    player_id: None,
                    command_id: idempotency_id(2).into(),
                    volume: Some(0.75),
                    muted: None,
                    shuffle: None,
                    repeat: Some(Repeat::One),
                })
                .await
                .unwrap();
            let ev = next_event(&mut client).await;
            assert!(
                matches!(ev, Event::Playback(ref p) if p.state.revision == 1),
                "unexpected event: {ev:?}"
            );
        }
    })
    .await;

    // Mutations while the client is disconnected (revisions 2 and 3).
    actor
        .call::<PlaybackSet>(&PlaybackSetParams {
            player_id: None,
            command_id: idempotency_id(3).into(),
            volume: Some(0.4),
            muted: None,
            shuffle: Some(true),
            repeat: Some(Repeat::All),
        })
        .await
        .unwrap();
    actor
        .call::<PlaybackSet>(&PlaybackSetParams {
            player_id: None,
            command_id: idempotency_id(4).into(),
            volume: None,
            muted: Some(true),
            shuffle: None,
            repeat: None,
        })
        .await
        .unwrap();

    let second = record_session(&srv, ProxyMode::PassThrough, |mut client| {
        let actor = &actor;
        async move {
            client
                .hello(&hello_params("conformance-client"))
                .await
                .unwrap();
            client
                .subscribe(&[Topic::Servers, Topic::Playback])
                .await
                .unwrap();
            let refreshed = client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            assert_eq!(refreshed.revision, 3);
            assert!(refreshed.muted);
            assert!(refreshed.shuffle);
            assert_eq!(refreshed.repeat, Repeat::All);

            actor
                .call::<PlaybackSet>(&PlaybackSetParams {
                    player_id: None,
                    command_id: idempotency_id(5).into(),
                    volume: None,
                    muted: Some(false),
                    shuffle: None,
                    repeat: None,
                })
                .await
                .unwrap();
            let ev = next_event(&mut client).await;
            assert!(
                matches!(ev, Event::Playback(ref p) if p.state.revision == 4 && !p.state.muted),
                "unexpected event: {ev:?}"
            );
        }
    })
    .await;

    drop(actor);
    srv.server.stop().await.unwrap();
    RecordedFixture {
        schema_version: FIXTURE_SCHEMA_VERSION,
        contract_version: CONTRACT_VERSION,
        name: "reconnect_refresh".to_owned(),
        description: concat!(
            "Two real ritornel-server sessions proving missed mutations during ",
            "disconnect are recovered via snapshot refresh on reconnect.",
        )
        .to_owned(),
        sessions: vec![first, second],
    }
}

async fn record_held_and_lost_connection() -> RecordedFixture {
    let srv = RecordingServer::start("ritornel-conf-lost-").await;

    // Request 1 = server.hello, 2 = subscribe_player(playback, queue),
    // 3 = unsubscribe_player(queue), 4 = subscribe_player(servers -> Invalid),
    // 5 = jobs.list (held), 6 = players.list (held) -> drop.
    let first = record_session(
        &srv,
        ProxyMode::DropAfterRequests(5, 6),
        |client| async move {
            let desc = client
                .hello(&hello_params("conformance-client"))
                .await
                .unwrap();
            let server_id = desc.server.server_id;

            let sub = client
                .subscribe_player(Id::from(server_id), &[Topic::Playback, Topic::Queue])
                .await
                .unwrap();
            assert_eq!(sub.player_id, Some(Id::from(server_id).into()));
            assert_eq!(sub.topics, vec![Topic::Playback, Topic::Queue]);

            let unsub = client
                .unsubscribe_player(Id::from(server_id), &[Topic::Queue])
                .await
                .unwrap();
            assert_eq!(unsub.player_id, Some(Id::from(server_id).into()));
            assert_eq!(unsub.topics, vec![Topic::Playback]);

            let err = client
                .subscribe_player(Id::from(server_id), &[Topic::Servers])
                .await
                .unwrap_err();
            assert!(matches!(err, Error::Call(rpc) if rpc.data.code == ErrorCode::Invalid));

            let (jobs, players) = tokio::join!(
                client.call::<JobsList>(&NoParams {}),
                client.call::<PlayersListCall>(&NoParams {}),
            );
            assert!(matches!(jobs, Err(Error::Transport(_))));
            assert!(matches!(players, Err(Error::Transport(_))));
        },
    )
    .await;

    let second = record_session(&srv, ProxyMode::PassThrough, |client| async move {
        client
            .hello(&hello_params("conformance-client"))
            .await
            .unwrap();
        let pause = PlaybackCommandParams {
            player_id: None,
            command_id: idempotency_id(9).into(),
        };
        let first_receipt = client.call::<PlaybackPause>(&pause).await.unwrap();
        let retry_receipt = client.call::<PlaybackPause>(&pause).await.unwrap();
        assert_eq!(first_receipt, retry_receipt);
    })
    .await;

    srv.server.stop().await.unwrap();
    RecordedFixture {
        schema_version: FIXTURE_SCHEMA_VERSION,
        contract_version: CONTRACT_VERSION,
        name: "held_and_lost_connection".to_owned(),
        description: concat!(
            "Real ritornel-server targeted player subscriptions, mid-flight held ",
            "calls lost on abrupt disconnect, and idempotent retry on reconnect.",
        )
        .to_owned(),
        sessions: vec![first, second],
    }
}

#[tokio::test]
async fn recorded_fixture_out_of_order_responses_matches_real_server() {
    bounded(async {
        check_or_bless(record_out_of_order_responses().await);
    })
    .await;
}

#[tokio::test]
async fn recorded_fixture_server_and_playback_events_matches_real_server() {
    bounded(async {
        check_or_bless(record_server_and_playback_events().await);
    })
    .await;
}

#[tokio::test]
async fn recorded_fixture_reconnect_refresh_matches_real_server() {
    bounded(async {
        check_or_bless(record_reconnect_refresh().await);
    })
    .await;
}

#[tokio::test]
async fn recorded_fixture_held_and_lost_connection_matches_real_server() {
    bounded(async {
        check_or_bless(record_held_and_lost_connection().await);
    })
    .await;
}
