//! Unshipped deterministic synthetic peer fixture for mixed-version contract
//! tests against `ritornel-server` and `ritornel-client`.
//!
//! While `MIN_CONTRACT_VERSION == CONTRACT_VERSION` on trunk, no released
//! older-floor server binary exists yet to pin in `contract/version.toml`. This
//! crate provides a real loopback HTTP, pinned-TLS, and JSON-RPC WebSocket peer
//! configurable at below-floor (`MIN_CONTRACT_VERSION - 1`), floor
//! (`MIN_CONTRACT_VERSION`), or newer-compatible (`CONTRACT_VERSION + 1`)
//! ranges, plus pinned client/satellite probe helpers for driving real servers
//! in the reverse direction.
//!
//! End-to-end `catalog.db` replica snapshot delivery and additive schema
//! upgrades will plug into this crate once `schema/replica.sql` and the real
//! satellite upgrade pass land; until then `scripts/contract_replica.py` gates
//! additive replica DDL rules in CI.

#![cfg(feature = "test-hooks")]

use std::collections::BTreeSet;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use futures_util::StreamExt;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use ritornel_client::{Client, Credential};
use ritornel_contract::{
    CONTRACT_VERSION, ClientKind, ContractRange, EVENT_METHOD, ErrorCode, ErrorReason, Event,
    Frame, HelloParams, IMAGE_SIZES, Id, InviteLink, LibraryStats, Limits, LinkGranted,
    LinkPingParams, LinkPinged, LinkRequest, ListSupport, MIN_CONTRACT_VERSION, NONCE_PARAM,
    PublicDescriptor, RpcError, SecretString, ServerInfo, ServerRole, ServersEvent, Subscriptions,
    TokenRole, Topic, TopicsParams, capability, descriptor_proof, hex, link_request_proof, route,
};
use ritornel_server::test_support::{dial_hub, hub_tls};
use ritornel_store::{Signer, verify_signature};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, broadcast, watch};
use tokio::task::JoinSet;

/// First byte of a TLS 1.3 ClientHello record, matching `apps/server/src/tls.rs`.
const TLS_HANDSHAKE: u8 = 0x16;

const MAX_LINK_BODY: usize = 4 * 1024;
const MIN_NONCE_BYTES: usize = 16;
const MAX_NONCE_BYTES: usize = 64;

/// Strictly below-floor contract range (`MIN_CONTRACT_VERSION - 1`), always
/// incompatible with the current build before and after post-cutover bumps.
pub const fn below_floor_range() -> ContractRange {
    let older = MIN_CONTRACT_VERSION.saturating_sub(1);
    ContractRange::new(older, older)
}

/// Floor-compatible contract range (`MIN_CONTRACT_VERSION`), overlapping the
/// current build both while `MIN == CONTRACT` and after incremental bumps.
pub const fn floor_range() -> ContractRange {
    ContractRange::new(MIN_CONTRACT_VERSION, MIN_CONTRACT_VERSION)
}

/// Newer-compatible contract range (`CONTRACT_VERSION + 1`, floor
/// `MIN_CONTRACT_VERSION`), overlapping the current build while exercising
/// forward compatibility and capability degradation.
pub const fn newer_compatible_range() -> ContractRange {
    ContractRange::new(CONTRACT_VERSION + 1, MIN_CONTRACT_VERSION)
}

/// Failure returned by synthetic peer startup or probe helpers.
#[derive(Debug)]
pub enum PeerError {
    /// I/O or TCP error.
    Io(std::io::Error),
    /// TLS configuration or handshake error.
    Tls(String),
    /// Client transport or protocol error.
    Client(String),
    /// JSON serialization/deserialization error.
    Json(serde_json::Error),
    /// Descriptor or signature verification failed.
    Verification(String),
}

impl fmt::Display for PeerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "peer I/O failed: {err}"),
            Self::Tls(why) => write!(f, "peer TLS failed: {why}"),
            Self::Client(why) => write!(f, "peer client failed: {why}"),
            Self::Json(err) => write!(f, "peer JSON failed: {err}"),
            Self::Verification(why) => write!(f, "peer verification failed: {why}"),
        }
    }
}

impl std::error::Error for PeerError {}

/// Deterministic configuration for a [`SyntheticPeer`].
#[derive(Debug, Clone)]
pub struct PeerConfig {
    /// Deterministic seed deriving Ed25519 key, IDs, invite secret, and tokens.
    pub seed: [u8; 32],
    /// Display name advertised in descriptors and `servers` events.
    pub name: String,
    /// Contract version and compatibility floor spoken by this peer.
    pub contract_range: ContractRange,
    /// Omit `minContractVersion` on descriptors and `hello` replies to simulate
    /// legacy pre-v14 peers.
    pub legacy_omits_min_version: bool,
    /// Capability flags advertised in `PublicDescriptor.capabilities`.
    pub capabilities: Vec<String>,
    /// Append additive unknown fields to descriptors, responses, and `servers`
    /// events to exercise client unknown-field tolerance.
    pub extra_wire_fields: bool,
    /// When `true`, `server.hello` rejects non-overlapping peers with
    /// `ErrorCode::Unsupported`. When `false`, returns the descriptor anyway so
    /// client-side floor checks can be tested directly.
    pub enforce_hello_floor: bool,
    /// The sizes that pictures are served at, as the descriptor says. A picture of any
    /// other is not found.
    pub image_sizes: Vec<u32>,
}

/// The sizes that hubs served before contract 23 added a larger one.
const OLDER_IMAGE_SIZES: [u32; 9] = [64, 96, 128, 192, 256, 384, 512, 768, 1024];

impl PeerConfig {
    fn minimal_hub(seed: u8, name: &str, contract_range: ContractRange) -> Self {
        Self {
            seed: [seed; 32],
            name: name.to_owned(),
            contract_range,
            legacy_omits_min_version: false,
            capabilities: vec![capability::LINK.to_owned(), capability::PLAYERS.to_owned()],
            extra_wire_fields: false,
            enforce_hello_floor: true,
            image_sizes: OLDER_IMAGE_SIZES.to_vec(),
        }
    }

    /// Strictly below-floor hub speaking [`below_floor_range()`].
    pub fn below_floor_hub(seed: u8) -> Self {
        Self::minimal_hub(seed, "Synthetic Below-Floor Hub", below_floor_range())
    }

    /// Older/floor-compatible hub speaking [`floor_range()`] with a minimal
    /// capability set.
    pub fn floor_compatible_hub(seed: u8) -> Self {
        Self::minimal_hub(seed, "Synthetic Floor Hub", floor_range())
    }

    /// Newer-compatible hub speaking [`newer_compatible_range()`] with additive
    /// unknown wire fields and a minimal capability set.
    pub fn newer_compatible_hub(seed: u8) -> Self {
        Self {
            extra_wire_fields: true,
            image_sizes: IMAGE_SIZES.to_vec(),
            ..Self::minimal_hub(seed, "Synthetic Newer Hub", newer_compatible_range())
        }
    }
}

/// Deterministic counters exposed by [`SyntheticPeer::stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerStats {
    /// Number of `GET`/`HEAD /v1/descriptor` requests served.
    pub descriptor_hits: u64,
    /// Number of `POST /v1/link` requests received.
    pub link_attempts: u64,
    /// Number of `POST /v1/link` requests that redeemed the invite.
    pub link_grants: u64,
    /// Whether the one-time invite secret is still unburned.
    pub invite_available: bool,
    /// Number of `server.hello` calls refused for contract mismatch.
    pub rejected_hellos: u64,
}

#[derive(Debug, Clone, Copy)]
struct ConnMeta {
    is_tls: bool,
    is_loopback: bool,
}

#[derive(Debug, Clone)]
enum BroadcastMsg {
    Servers(Value),
    RawNotification { method: String, params: Value },
}

#[derive(Debug)]
struct MutableState {
    revision: u64,
    capabilities: Vec<String>,
    stats: PeerStats,
    /// The size of each picture that was asked for, in order.
    asked_sizes: Vec<u32>,
}

#[derive(Debug)]
struct PeerCore {
    config: PeerConfig,
    signer: Signer,
    server_id: Id,
    library_id: Id,
    invite_secret: [u8; 32],
    owner_token: String,
    link_token: String,
    state: Mutex<MutableState>,
    events: broadcast::Sender<BroadcastMsg>,
}

/// Live synthetic hub listening on `127.0.0.1:0` for plain HTTP, pinned TLS,
/// and WebSocket RPCs.
pub struct SyntheticPeer {
    endpoint: SocketAddr,
    core: Arc<PeerCore>,
    shutdown: watch::Sender<bool>,
    tasks: JoinSet<()>,
}

impl fmt::Debug for SyntheticPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyntheticPeer")
            .field("endpoint", &self.endpoint)
            .field("server_id", &self.core.server_id)
            .field("contract_range", &self.core.config.contract_range)
            .finish_non_exhaustive()
    }
}

fn derived_bytes32(seed: &[u8; 32], tag: u8) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(seed);
    hasher.update([tag]);
    hasher.finalize().into()
}

fn derived_id(seed: &[u8; 32], tag: u8) -> Id {
    let digest = derived_bytes32(seed, tag);
    let mut bytes = [0u8; 16];
    for (slot, byte) in bytes.iter_mut().zip(digest) {
        *slot = byte;
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x70;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Id::from_bytes(bytes)
}

impl SyntheticPeer {
    /// Starts a deterministic synthetic peer bound to `127.0.0.1:0`.
    pub async fn start(config: PeerConfig) -> Result<Self, PeerError> {
        let seed = config.seed;
        let tls = hub_tls(seed).map_err(PeerError::Tls)?;
        let capabilities = config.capabilities.clone();
        let (events, _) = broadcast::channel(64);
        let core = Arc::new(PeerCore {
            config,
            signer: Signer::from_seed(seed),
            server_id: derived_id(&seed, 1),
            library_id: derived_id(&seed, 2),
            invite_secret: derived_bytes32(&seed, 3),
            owner_token: hex::encode(&derived_bytes32(&seed, 4)),
            link_token: hex::encode(&derived_bytes32(&seed, 5)),
            state: Mutex::new(MutableState {
                revision: 1,
                capabilities,
                stats: PeerStats {
                    invite_available: true,
                    ..PeerStats::default()
                },
                asked_sizes: Vec::new(),
            }),
            events,
        });

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(PeerError::Io)?;
        let endpoint = listener.local_addr().map_err(PeerError::Io)?;
        let (shutdown, mut stopped) = watch::channel(false);
        let router = Router::new()
            .route(route::DESCRIPTOR, get(handle_descriptor))
            .route(route::LINK, post(handle_link))
            .route(route::WS, get(handle_ws))
            .route(
                &format!("{}/{{image}}/{{size}}", route::IMAGES),
                get(handle_image),
            )
            .with_state(Arc::clone(&core));

        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            let mut conns = JoinSet::new();
            loop {
                while conns.try_join_next().is_some() {}
                let accepted = tokio::select! {
                    _ = stopped.wait_for(|done| *done) => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, peer)) = accepted else { break };
                let router = router.clone();
                let tls = tls.clone();
                conns.spawn(async move {
                    let mut buf = [0u8; 1];
                    let Ok(n) = stream.peek(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let is_loopback = peer.ip().is_loopback();
                    let [first] = buf;
                    if first == TLS_HANDSHAKE {
                        let Ok(tls_stream) = tls.accept(stream).await else {
                            return;
                        };
                        serve_http(
                            tls_stream,
                            router,
                            ConnMeta {
                                is_tls: true,
                                is_loopback,
                            },
                        )
                        .await;
                    } else {
                        serve_http(
                            stream,
                            router,
                            ConnMeta {
                                is_tls: false,
                                is_loopback,
                            },
                        )
                        .await;
                    }
                });
            }
            conns.abort_all();
            while conns.join_next().await.is_some() {}
        });

        Ok(Self {
            endpoint,
            core,
            shutdown,
            tasks,
        })
    }

    /// Loopback TCP address where this peer listens.
    pub fn endpoint(&self) -> SocketAddr {
        self.endpoint
    }

    /// Deterministic server UUID.
    pub fn server_id(&self) -> Id {
        self.core.server_id
    }

    /// Raw Ed25519 public key bytes.
    pub fn public_key(&self) -> [u8; 32] {
        self.core.signer.public_key()
    }

    /// One-time invite link pointing at this peer's loopback endpoint.
    pub fn invite_link(&self) -> InviteLink {
        InviteLink {
            hub: self.core.server_id.into(),
            key: self.public_key(),
            routes: vec![self.endpoint.to_string()],
            secret: self.core.invite_secret,
        }
    }

    /// Owner credential accepted on loopback or TLS.
    pub fn owner_credential(&self) -> Credential {
        Credential::new(&self.core.owner_token)
    }

    /// Current deterministic interaction counters.
    pub async fn stats(&self) -> PeerStats {
        self.core.state.lock().await.stats
    }

    /// The size of each picture that this peer was asked for, in order.
    pub async fn asked_sizes(&self) -> Vec<u32> {
        self.core.state.lock().await.asked_sizes.clone()
    }

    /// Replaces this peer's advertised capability flags, advances its server
    /// revision, and broadcasts `Event::Servers` to subscribed clients.
    pub async fn set_capabilities(&self, capabilities: Vec<String>) {
        let payload = {
            let mut state = self.core.state.lock().await;
            state.revision += 1;
            state.capabilities = capabilities;
            self.core.servers_event_value(&state)
        };
        let _ = self.core.events.send(BroadcastMsg::Servers(payload));
    }

    /// Broadcasts a raw JSON-RPC notification (such as an unknown future event
    /// topic) to every connected, greeted WebSocket session.
    pub fn push_raw_notification(&self, method: &str, params: Value) {
        let _ = self.core.events.send(BroadcastMsg::RawNotification {
            method: method.to_owned(),
            params,
        });
    }

    /// Stops accepting new connections and terminates active peer tasks.
    pub async fn stop(mut self) {
        let _ = self.shutdown.send(true);
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }
}

impl PeerCore {
    fn public_descriptor_value(&self, state: &MutableState, nonce: Option<&[u8]>) -> Value {
        let range = self.config.contract_range;
        let desc = PublicDescriptor {
            server_id: self.server_id.into(),
            name: self.config.name.clone(),
            role: ServerRole::Hub,
            revision: state.revision,
            contract_version: range.version,
            min_contract_version: range.min,
            capabilities: state.capabilities.clone(),
            limits: Limits {
                max_message_bytes: 1 << 20,
                max_page_rows: 500,
            },
            lists: ListSupport::for_version(range.version),
            image_sizes: self.config.image_sizes.clone(),
            public_key: Some(hex::encode(&self.signer.public_key())),
            proof: nonce.map(|bytes| {
                hex::encode(&self.signer.sign(&descriptor_proof(
                    self.server_id.into(),
                    range.version,
                    range.min,
                    bytes,
                )))
            }),
        };
        let mut value = serde_json::to_value(desc).unwrap_or(Value::Null);
        if let Some(obj) = value.as_object_mut() {
            if self.config.legacy_omits_min_version {
                obj.remove("minContractVersion");
            }
            if self.config.extra_wire_fields {
                obj.insert("futureDescriptorNote".to_owned(), json!("v_next"));
            }
        }
        value
    }

    fn descriptor_value(&self, state: &MutableState, is_link: bool) -> Value {
        let role = if is_link {
            TokenRole::Personal
        } else {
            TokenRole::Owner
        };
        let mut value = self.public_descriptor_value(state, None);
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "permissions".to_owned(),
                serde_json::to_value(role.permissions()).unwrap_or(Value::Array(Vec::new())),
            );
            obj.insert(
                "tokenRole".to_owned(),
                serde_json::to_value(role).unwrap_or(Value::Null),
            );
            if self.config.extra_wire_fields {
                obj.insert("futureSessionFlag".to_owned(), json!(true));
            }
        }
        value
    }

    fn servers_event_struct(&self, state: &MutableState) -> ServersEvent {
        ServersEvent {
            server: ServerInfo {
                server_id: self.server_id.into(),
                name: self.config.name.clone(),
                role: ServerRole::Hub,
                is_this_server: true,
                reachable: true,
                revision: state.revision,
            },
            capabilities: state.capabilities.clone(),
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        }
    }

    fn servers_event_value(&self, state: &MutableState) -> Value {
        let mut value = serde_json::to_value(Event::Servers(self.servers_event_struct(state)))
            .unwrap_or(Value::Null);
        if self.config.extra_wire_fields
            && let Some(obj) = value.as_object_mut()
        {
            obj.insert("futureEventField".to_owned(), json!("additive"));
        }
        value
    }

    fn library_stats_value(&self) -> Value {
        let stats = LibraryStats {
            library_revision: 1,
            files: 2,
            file_bytes: 4_096,
            files_missing: 0,
            files_unreadable: 0,
            unreadable_reasons: Vec::new(),
            files_retired: 0,
            codecs: Vec::new(),
            files_with_musicbrainz_id: 0,
            unresolved: 0,
            artists: 1,
            release_groups: 1,
            releases: 1,
            recordings: 2,
            tracks: 2,
            loose_tracks: 0,
            decisions: Vec::new(),
            needs_review: 0,
            groups_with_kind: 1,
            kinds: Vec::new(),
            groups_with_first_year: 1,
            groups_with_first_year_from_tag: 1,
            images: 0,
            releases_with_cover: 0,
        };
        let mut value = serde_json::to_value(stats).unwrap_or(Value::Null);
        if self.config.extra_wire_fields
            && let Some(obj) = value.as_object_mut()
        {
            obj.insert("futureStatsCount".to_owned(), json!(42));
        }
        value
    }
}

async fn serve_http<S>(stream: S, router: Router, meta: ConnMeta)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = TowerToHyperService::new(router.layer(Extension(meta)));
    let _ = http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}

fn json_response(value: &Value) -> Response {
    match serde_json::to_string(value) {
        Ok(text) => ([(header::CONTENT_TYPE, "application/json")], text).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn handle_descriptor(State(core): State<Arc<PeerCore>>, request: Request) -> Response {
    let nonce = request.uri().query().and_then(|query| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(NONCE_PARAM)?.strip_prefix('='))
    });
    let mut state = core.state.lock().await;
    state.stats.descriptor_hits += 1;
    let body = match nonce.map(hex::decode) {
        None => core.public_descriptor_value(&state, None),
        Some(Some(bytes)) if (MIN_NONCE_BYTES..=MAX_NONCE_BYTES).contains(&bytes.len()) => {
            core.public_descriptor_value(&state, Some(&bytes))
        }
        Some(_) => {
            return (StatusCode::BAD_REQUEST, "a nonce is 32 to 128 hex digits\n").into_response();
        }
    };
    drop(state);
    json_response(&body)
}

/// What a satellite whose range `own` does not share is told: which side
/// to update.
fn incompatible(own: ContractRange, peer_range: ContractRange) -> Response {
    let advice = if own.version < peer_range.min {
        "update the hub, which is the older"
    } else {
        "update this server, which is the older"
    };
    let why = format!(
        "this server and its hub speak incompatible versions of the contract \
         (the hub {} [min {}], this server {} [min {}]): {advice}\n",
        own.version, own.min, peer_range.version, peer_range.min
    );
    (StatusCode::CONFLICT, why).into_response()
}

async fn handle_link(
    State(core): State<Arc<PeerCore>>,
    Extension(meta): Extension<ConnMeta>,
    request: Request,
) -> Response {
    core.state.lock().await.stats.link_attempts += 1;
    if meta.is_tls && request.headers().contains_key(header::ORIGIN) {
        return (StatusCode::FORBIDDEN, "a page may not link a server\n").into_response();
    }
    let Ok(body) = axum::body::to_bytes(request.into_body(), MAX_LINK_BODY).await else {
        return (StatusCode::BAD_REQUEST, "request body too large\n").into_response();
    };
    if !meta.is_tls {
        if let Ok(raw) = serde_json::from_slice::<Value>(&body)
            && raw
                .get("secret")
                .and_then(Value::as_str)
                .and_then(hex::decode)
                .as_deref()
                == Some(core.invite_secret.as_slice())
        {
            core.state.lock().await.stats.invite_available = false;
        }
        return (
            StatusCode::CONFLICT,
            "this hub takes a join over TLS alone\n",
        )
            .into_response();
    }
    let own = core.config.contract_range;
    use ritornel_contract::request_shape::{LinkBodyError, link_body};
    let asked = match link_body(&body, own) {
        Ok(asked) => asked,
        Err(LinkBodyError::Incompatible(peer)) => return incompatible(own, peer),
        Err(LinkBodyError::Invalid(why)) => {
            return (StatusCode::BAD_REQUEST, format!("{why}\n")).into_response();
        }
    };
    let secret = hex::decode(asked.secret.expose()).unwrap_or_default();
    let proved = hex::decode_array::<32>(&asked.public_key)
        .zip(hex::decode_array::<64>(&asked.proof))
        .is_some_and(|(key, proof)| {
            verify_signature(
                &key,
                &link_request_proof(
                    core.server_id,
                    asked.server_id.into(),
                    asked.contract_version,
                    asked.min_contract_version,
                    &secret,
                ),
                &proof,
            )
        });
    if !proved {
        return (
            StatusCode::BAD_REQUEST,
            "the satellite did not prove it holds its key\n",
        )
            .into_response();
    }
    let mut state = core.state.lock().await;
    if !state.stats.invite_available || secret.as_slice() != core.invite_secret.as_slice() {
        return (StatusCode::FORBIDDEN, "no such invite\n").into_response();
    }
    state.stats.invite_available = false;
    state.stats.link_grants += 1;
    drop(state);

    let granted = LinkGranted {
        token: SecretString::new(core.link_token.clone()),
        library_id: core.library_id.into(),
        epoch: 1,
    };
    let mut value = serde_json::to_value(granted).unwrap_or(Value::Null);
    if core.config.extra_wire_fields
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert("futureGrantField".to_owned(), json!("ok"));
    }
    json_response(&value)
}

/// What stands for the JPEG of any picture at this size.
pub fn jpeg_of(size: u32) -> Vec<u8> {
    let [a, b, c, d] = size.to_be_bytes();
    vec![0xFF, 0xD8, a, b, c, d, 0xFF, 0xD9]
}

async fn handle_image(
    State(core): State<Arc<PeerCore>>,
    Path((_, size)): Path<(String, u32)>,
    headers: HeaderMap,
) -> Response {
    let token = headers.get(header::AUTHORIZATION);
    if token
        .is_none_or(|token| token.as_bytes() != format!("Bearer {}", core.link_token).as_bytes())
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    core.state.lock().await.asked_sizes.push(size);
    if !core.config.image_sizes.contains(&size) {
        return StatusCode::NOT_FOUND.into_response();
    }
    ([(header::CONTENT_TYPE, "image/jpeg")], jpeg_of(size)).into_response()
}

async fn handle_ws(
    State(core): State<Arc<PeerCore>>,
    Extension(meta): Extension<ConnMeta>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let Some(token) = token else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let is_link = if token == core.link_token {
        if !meta.is_tls {
            return StatusCode::FORBIDDEN.into_response();
        }
        true
    } else if token == core.owner_token {
        if !meta.is_loopback && !meta.is_tls {
            return StatusCode::FORBIDDEN.into_response();
        }
        false
    } else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    ws.on_upgrade(move |socket| run_ws(socket, core, is_link))
}

/// Whether an event goes to a session that follows these topics. One on a topic
/// that this build does not know goes to all.
fn is_followed(event: &Value, topics: &BTreeSet<Topic>) -> bool {
    let topic = event.get("topic").and_then(Value::as_str);
    let topic = topic.map(Topic::parse).filter(Topic::is_known);
    topic.is_none_or(|topic| topics.contains(&topic))
}

async fn run_ws(mut socket: WebSocket, core: Arc<PeerCore>, is_link: bool) {
    let mut greeted = false;
    let mut topics: BTreeSet<Topic> = BTreeSet::new();
    let mut rx = core.events.subscribe();

    loop {
        tokio::select! {
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let reply =
                        handle_frame(&core, is_link, &mut greeted, &mut topics, &text).await;
                    if let Some(frame) = reply
                        && socket.send(Message::Text(frame.into())).await.is_err()
                    {
                        break;
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    if socket.send(Message::Pong(payload)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            pushed = rx.recv(), if greeted => match pushed {
                Ok(BroadcastMsg::Servers(payload)) if topics.contains(&Topic::Servers) => {
                    let note = Frame::Notification(ritornel_contract::Notification {
                        method: EVENT_METHOD.to_owned(),
                        params: Some(payload),
                    });
                    if socket.send(Message::Text(note.encode().into())).await.is_err() {
                        break;
                    }
                }
                Ok(BroadcastMsg::RawNotification { params, .. })
                    if !is_followed(&params, &topics) => {}
                Ok(BroadcastMsg::RawNotification { method, params }) => {
                    let note = Frame::Notification(ritornel_contract::Notification {
                        method,
                        params: Some(params),
                    });
                    if socket.send(Message::Text(note.encode().into())).await.is_err() {
                        break;
                    }
                }
                Ok(BroadcastMsg::Servers(_)) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
}

async fn handle_frame(
    core: &PeerCore,
    is_link: bool,
    greeted: &mut bool,
    topics: &mut BTreeSet<Topic>,
    text: &str,
) -> Option<String> {
    let frame = match Frame::decode(text) {
        Ok(frame) => frame,
        Err(bad) => return Some(Frame::Response(bad.into_response()).encode()),
    };
    let Frame::Request(req) = frame else {
        return None;
    };
    let outcome = dispatch_rpc(core, is_link, greeted, topics, &req.method, req.params).await;
    Some(
        Frame::Response(ritornel_contract::Response {
            id: Some(req.id),
            outcome,
        })
        .encode(),
    )
}

fn bad_params(method: &str, err: impl fmt::Display) -> RpcError {
    RpcError::new(
        ErrorCode::Invalid,
        format!("the params of {method} are wrong: {err}"),
    )
}

fn incompatible_error(own: ContractRange) -> RpcError {
    RpcError::new(
        ErrorCode::Unsupported,
        "this server speaks an incompatible version of the contract",
    )
    .with_detail("contractVersion", own.version)
    .with_detail("minContractVersion", own.min)
}

async fn dispatch_rpc(
    core: &PeerCore,
    is_link: bool,
    greeted: &mut bool,
    topics: &mut BTreeSet<Topic>,
    method: &str,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    if !*greeted && method != "server.hello" {
        return Err(RpcError::new(ErrorCode::Invalid, "say server.hello first")
            .with_reason(ErrorReason::HelloRequired));
    }
    let raw = params.unwrap_or_else(|| json!({}));
    let check_shape = || {
        ritornel_contract::request_shape::params(method, &raw)
            .map_err(|err| bad_params(method, err))
    };
    match method {
        "server.hello" => {
            let own = core.config.contract_range;
            if core.config.enforce_hello_floor && own.rejects_hello(&raw) {
                core.state.lock().await.stats.rejected_hellos += 1;
                return Err(incompatible_error(own));
            }
            check_shape()?;
            let parsed: HelloParams =
                serde_json::from_value(raw).map_err(|err| bad_params(method, err))?;
            let peer_range =
                ContractRange::new(parsed.contract_version, parsed.min_contract_version);
            if !peer_range.is_valid() {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "minContractVersion must be between 1 and contractVersion",
                ));
            }
            let state = core.state.lock().await;
            *greeted = true;
            Ok(core.descriptor_value(&state, is_link))
        }
        "events.subscribe" | "events.unsubscribe" => {
            check_shape()?;
            let parsed: TopicsParams =
                serde_json::from_value(raw).map_err(|err| bad_params(method, err))?;
            let version = core.config.contract_range.version;
            if let Some(unknown) = parsed.topics.iter().find(|of| of.since() > version) {
                let unknown = format!("unknown variant `{unknown}`");
                return Err(bad_params(method, unknown));
            }
            let is_sub = method == "events.subscribe";
            for topic in &parsed.topics {
                if is_sub {
                    topics.insert(topic.clone());
                } else {
                    topics.remove(topic);
                }
            }
            let server = if is_sub && parsed.player_id.is_none() && topics.contains(&Topic::Servers)
            {
                let state = core.state.lock().await;
                Some(core.servers_event_struct(&state))
            } else {
                None
            };
            let result = Subscriptions {
                player_id: parsed.player_id,
                topics: topics.iter().cloned().collect(),
                server,
            };
            serde_json::to_value(result)
                .map_err(|err| RpcError::new(ErrorCode::Internal, format!("encode: {err}")))
        }
        "library.stats" => Ok(core.library_stats_value()),
        "link.confirm" | "link.event" => Ok(json!({})),
        "link.ping" => {
            check_shape()?;
            let _: LinkPingParams =
                serde_json::from_value(raw).map_err(|err| bad_params(method, err))?;
            serde_json::to_value(LinkPinged { kept_awake: false })
                .map_err(|err| RpcError::new(ErrorCode::Internal, format!("encode: {err}")))
        }
        other => Err(RpcError::new(
            ErrorCode::Unsupported,
            format!("this peer does not support {other}"),
        )),
    }
}

/// Probes `GET /v1/descriptor?nonce=...` over pinned TLS and verifies the
/// server's Ed25519 `descriptor_proof` v2 signature.
pub async fn probe_hub_descriptor(
    endpoint: SocketAddr,
    hub_id: Id,
    key: [u8; 32],
    nonce: &[u8],
) -> Result<PublicDescriptor, PeerError> {
    let stream = dial_hub(endpoint, key).await.map_err(PeerError::Tls)?;
    let path = format!("{}?{NONCE_PARAM}={}", route::DESCRIPTOR, hex::encode(nonce));
    let answer = ritornel_client::get_over(stream, endpoint, &path, None)
        .await
        .map_err(|err| PeerError::Client(err.to_string()))?;
    if answer.status != 200 {
        return Err(PeerError::Verification(format!(
            "descriptor returned HTTP {}",
            answer.status
        )));
    }
    let desc: PublicDescriptor = serde_json::from_slice(&answer.body).map_err(PeerError::Json)?;
    let proof = desc
        .proof
        .as_deref()
        .and_then(hex::decode_array::<64>)
        .ok_or_else(|| PeerError::Verification("missing or malformed descriptor proof".into()))?;
    let valid = desc.server_id == hub_id.into()
        && desc.public_key.as_deref() == Some(hex::encode(&key).as_str())
        && verify_signature(
            &key,
            &descriptor_proof(
                hub_id.into(),
                desc.contract_version,
                desc.min_contract_version,
                nonce,
            ),
            &proof,
        );
    if !valid {
        return Err(PeerError::Verification(
            "descriptor proof signature verification failed".into(),
        ));
    }
    Ok(desc)
}

/// Posts a signed `POST /v1/link` [`LinkRequest`] over pinned TLS claiming the
/// given `range`, returning `(http_status, body_text)`.
pub async fn post_link_request(
    endpoint: SocketAddr,
    invite: &InviteLink,
    satellite_id: Id,
    name: &str,
    signer: &Signer,
    range: ContractRange,
) -> Result<(u16, String), PeerError> {
    let body = LinkRequest {
        secret: SecretString::new(hex::encode(&invite.secret)),
        server_id: satellite_id.into(),
        name: name.to_owned(),
        public_key: hex::encode(&signer.public_key()),
        proof: hex::encode(&signer.sign(&link_request_proof(
            invite.hub.into(),
            satellite_id,
            range.version,
            range.min,
            &invite.secret,
        ))),
        contract_version: range.version,
        min_contract_version: range.min,
    };
    let stream = dial_hub(endpoint, invite.key)
        .await
        .map_err(PeerError::Tls)?;
    let answer = ritornel_client::post_over(stream, endpoint, route::LINK, None, &body)
        .await
        .map_err(|err| PeerError::Client(err.to_string()))?;
    Ok((
        answer.status,
        String::from_utf8_lossy(&answer.body).into_owned(),
    ))
}

/// Posts an arbitrary JSON body to `POST /v1/link` over pinned TLS (for
/// legacy/malformed body checks).
pub async fn post_raw_link_body(
    endpoint: SocketAddr,
    key: [u8; 32],
    body: &Value,
) -> Result<(u16, String), PeerError> {
    let stream = dial_hub(endpoint, key).await.map_err(PeerError::Tls)?;
    let answer = ritornel_client::post_over(stream, endpoint, route::LINK, None, body)
        .await
        .map_err(|err| PeerError::Client(err.to_string()))?;
    Ok((
        answer.status,
        String::from_utf8_lossy(&answer.body).into_owned(),
    ))
}

/// Connects a [`Client`] to `endpoint` over pinned TLS with `credential`.
pub async fn connect_peer_ws(
    endpoint: SocketAddr,
    key: [u8; 32],
    credential: &Credential,
) -> Result<Client, PeerError> {
    let stream = dial_hub(endpoint, key).await.map_err(PeerError::Tls)?;
    Client::connect_over(stream, endpoint, credential)
        .await
        .map_err(|err| PeerError::Client(err.to_string()))
}

/// Builds a [`HelloParams`] for a synthetic or test client at `range`.
pub fn hello_params(name: &str, kind: ClientKind, range: ContractRange) -> HelloParams {
    HelloParams {
        name: name.to_owned(),
        kind,
        version: "0.2.0-test".to_owned(),
        contract_version: range.version,
        min_contract_version: range.min,
        presence: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_ranges_model_below_floor_and_compatible_peers() {
        let below = below_floor_range();
        let floor = floor_range();
        let newer = newer_compatible_range();

        assert!(below.is_valid());
        assert!(!ContractRange::CURRENT.overlaps(below));
        assert!(ContractRange::CURRENT.overlaps(floor));
        assert!(ContractRange::CURRENT.overlaps(newer));
        assert_eq!(floor.version, MIN_CONTRACT_VERSION);
        assert_eq!(newer.version, CONTRACT_VERSION + 1);
    }
}
