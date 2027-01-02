//! A satellite's link to its hub, while it runs: how it reaches the hub,
//! the connections it holds there, and what it knows of whether the hub
//! answers. See "Hub and satellites" in docs/internals/linking.md and
//! "Satellites" in docs/internals/contract.md.
//!
//! Each client session that makes a library call gets a connection of its
//! own to the hub, opened on its first such call and closed with it. Its
//! calls go through unchanged, with the client's own request IDs, so the
//! hub's library, players, devices, and job events come back to it alone.
//! The server keeps one more connection for its own work: what its player
//! reads, and its listens.
//!
//! A session's connection that the hub closes, as it does when it stops,
//! is let go at once. While the session follows the hub's library or job
//! events, a new one is opened and subscribed when the hub begins to answer
//! again, or at the next check while it answers, so that the session hears
//! the hub's events again without having to call.
//!
//! A connection is made at the best address the routes give now, this
//! network before a tailnet (`link::candidates`): at each, the satellite
//! checks that the server there proves it holds the hub's pinned key
//! before it presents its link session.

use ritornel_contract::ErrorReason;
use ritornel_contract::PlayerId;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use futures_util::future::{self, Either};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, ErrorCode, FocusParams, HelloParams, HubStatus, Id,
    MIN_CONTRACT_VERSION, Permission, PresenceHello, RpcError, ServerRole, Topic, TopicsParams,
};
use ritornel_client::{Client, Credential};
use ritornel_engine::{Clock, HubLink, SessionToken};
use serde_json::Value;
use tokio::runtime::Handle;
use tracing::{debug, info, warn};

use crate::dispatch::lock;
use crate::link;
use crate::session::Session;

mod media;

/// The topics whose events come from the hub. The rest are this server's
/// own: its player, its queue, and its status.
pub(crate) const HUB_TOPICS: [Topic; 5] = [
    Topic::Library,
    Topic::Jobs,
    Topic::Players,
    Topic::Devices,
    Topic::Providers,
];

/// Whether the hub at the other end of this connection knows a topic. One that
/// does not would refuse every topic of the call.
fn knows(client: &Client, topic: &Topic) -> bool {
    let hub = client.descriptor();
    let version = hub.map_or(MIN_CONTRACT_VERSION, |hub| hub.server.contract_version);
    topic.since() <= version
}

/// Whether the hub answers, as the satellite last found.
#[derive(Debug, Clone, Default)]
struct Reach {
    /// `None` until a connection has been tried.
    answers: Option<bool>,
    /// Since when it has, or has not.
    since_ms: Option<i64>,
    /// The address the last connection was made at.
    route: Option<String>,
    /// The route, as the link names it, that gave that address.
    via: Option<String>,
    /// Why the last try failed, while the hub does not answer.
    problem: Option<String>,
    /// When a connection was last tried and failed.
    failed_at_ms: Option<i64>,
    /// Whether the hub advertised portable sync, once it has answered hello.
    portable_sync: Option<bool>,
    /// The sizes that the hub last said it serves pictures at. Kept while it does not
    /// answer, as the pictures that are kept here are of these.
    image_sizes: Vec<u32>,
    /// The hub's advertised contract range, capabilities, and link-session
    /// permissions, refreshed on each `server.hello` and cleared atomically
    /// when lost.
    hub_info: Option<HubInfo>,
    /// Number of times the link recovered from an unreachable state since start.
    reconnects: u64,
    /// How many connections the hub has answered on since start.
    connections: u64,
    /// Round-trip time of the last `link.ping` answer, in milliseconds.
    last_rtt_ms: Option<u64>,
}

/// How long after a failed try a call is answered at once, without trying
/// again: a client that calls ten times a second while the hub is away is
/// not kept waiting on each.
const RETRY_AFTER_MS: i64 = 2_000;

/// How long a call waits for the hub's answer: a lookup of an album's
/// discs, of a release to choose or of the albums to choose from, as long as it
/// can take
/// ([`HUB_LOOKUP_WAIT`](crate::bounds::HUB_LOOKUP_WAIT)), device I/O calls as
/// long as the system can ([`HUB_DEVICE_WAIT`](crate::bounds::HUB_DEVICE_WAIT)),
/// listening-history zone rebuilds
/// ([`HUB_REBUILD_WAIT`](crate::bounds::HUB_REBUILD_WAIT)), full history
/// rebuilds until the hub answers (bounded by the uplink socket's WebSocket
/// heartbeat and shutdown), and any other `call_wait`.
fn wait_for(method: &str, call_wait: std::time::Duration) -> Option<std::time::Duration> {
    match method {
        "curation.lookup"
        | "identification.choose"
        | "identification.editions"
        | "identification.search" => Some(call_wait.max(crate::bounds::HUB_LOOKUP_WAIT)),
        "devices.eject" | "devices.forget" | "devices.formats" => {
            Some(call_wait.max(crate::bounds::HUB_DEVICE_WAIT))
        }
        "history.setTimeZones" => Some(call_wait.max(crate::bounds::HUB_REBUILD_WAIT)),
        "history.rebuild" => None,
        _ => Some(call_wait),
    }
}

/// Subscriptions to send on an existing connection. A new connection always restores all.
enum Subscribe {
    OnConnect,
    Player(Option<Id>),
    All,
}

/// The contract version, compatibility floor, capabilities, and link-session
/// permissions advertised by this satellite's hub on its latest `server.hello`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubInfo {
    pub(crate) contract_version: u32,
    pub(crate) min_contract_version: u32,
    pub(crate) capabilities: Vec<String>,
    pub(crate) permissions: Vec<Permission>,
    /// The sizes that it serves pictures at.
    pub(crate) image_sizes: Vec<u32>,
}

/// A satellite's link to its hub.
#[derive(Debug)]
pub(crate) struct Uplink {
    /// The link as it was when this began. Its token is the one it had then:
    /// `token` is the one it has.
    link: HubLink,
    /// The link session's token, replaced when it is rotated. What follows it
    /// connects again.
    token: tokio::sync::watch::Sender<SessionToken>,
    /// Whether this server is no longer linked, or is linked anew.
    over: AtomicBool,
    /// Held while something of the hub's is kept here, so that nothing is
    /// once [`end`](Self::end) has returned.
    keeping: Mutex<()>,
    name: tokio::sync::watch::Sender<String>,
    runtime: Handle,
    clock: Arc<dyn Clock>,
    /// The longest a call waits for the hub's answer:
    /// [`HUB_CALL_WAIT`](crate::bounds::HUB_CALL_WAIT), but for a test.
    call_wait: std::time::Duration,
    reach: Mutex<Reach>,
    /// Each client session's connection, by the session's ID.
    sessions: Arc<Mutex<HashMap<u64, Arc<Client>>>>,
    /// The sessions whose connection the hub closed while they followed
    /// its events: subscribed again on a new one once the hub answers.
    cut: Arc<Cut>,
    /// Counts the times the hub began or stopped answering, for whoever
    /// tells this server's clients.
    changes: tokio::sync::watch::Sender<u64>,
    /// Set when reachability transitions from `Some(false)` to `Some(true)`,
    /// so backed-off outbox deliveries reschedule only after an actual outage.
    recovered: std::sync::atomic::AtomicBool,
    /// The server's own connection.
    own: Mutex<Option<Arc<Client>>>,
    /// The connections kept open for media, beside the sockets.
    media: media::Pool,
    /// Once the server is stopping: when every wait on the hub ends,
    /// those already waiting too.
    stop_by: tokio::sync::watch::Sender<Option<tokio::time::Instant>>,
}

/// The route where the hub last answered, while it does.
fn route_of(reach: &Reach) -> Option<SocketAddr> {
    if reach.answers != Some(true) {
        return None;
    }
    reach.route.as_deref().and_then(|route| route.parse().ok())
}

impl Uplink {
    pub(crate) fn new(
        link: HubLink,
        name: String,
        runtime: Handle,
        clock: Arc<dyn Clock>,
        call_wait: std::time::Duration,
    ) -> Self {
        Self {
            token: tokio::sync::watch::Sender::new(link.token.clone()),
            over: AtomicBool::new(false),
            keeping: Mutex::default(),
            link,
            name: tokio::sync::watch::Sender::new(name),
            runtime,
            clock,
            call_wait,
            reach: Mutex::default(),
            sessions: Arc::default(),
            cut: Arc::default(),
            changes: tokio::sync::watch::Sender::new(0),
            recovered: std::sync::atomic::AtomicBool::new(false),
            own: Mutex::default(),
            media: media::Pool::default(),
            stop_by: tokio::sync::watch::Sender::new(None),
        }
    }

    /// The server is stopping: every wait on the hub ends by `by`, and no
    /// call is made after that, so that a hub that does not answer cannot
    /// hold the stop. What was not sent waits for the next run.
    pub(crate) fn stop_by(&self, by: tokio::time::Instant) {
        self.stop_by.send_if_modified(|stop_by| {
            let first = stop_by.is_none();
            stop_by.get_or_insert(by);
            first
        });
    }

    /// This link is over: no call is made on it from here on, every wait on
    /// the hub ends, its connections close, and nothing more of the hub's is
    /// kept here through it.
    pub(crate) fn end(&self) {
        // First, so that a connection being made as this clears them is not
        // kept.
        {
            let _keeping = lock(&self.keeping);
            self.over.store(true, Ordering::SeqCst);
        }
        self.stop_by.send_modify(|by| {
            let now = tokio::time::Instant::now();
            *by = Some(by.map_or(now, |by| by.min(now)));
        });
        lock(&self.sessions).clear();
        lock(&self.cut.sessions).clear();
        *lock(&self.own) = None;
        self.media.empty();
    }

    /// Whether this link is over, rather than the server stopping.
    pub(crate) fn ended(&self) -> bool {
        self.over.load(Ordering::SeqCst)
    }

    /// Keeps something of the hub's here, with `keep`, unless this link is
    /// over: what was read through it is then of a library this server may
    /// no longer be linked to, and is let go. `keep` waits on no hub.
    pub(crate) fn while_linked<T>(&self, keep: impl FnOnce() -> T) -> Option<T> {
        let _keeping = lock(&self.keeping);
        (!self.ended()).then(keep)
    }

    /// Whether the time a stop gave the hub has run out.
    pub(crate) fn stopped(&self) -> bool {
        self.stop_by
            .borrow()
            .is_some_and(|by| tokio::time::Instant::now() >= by)
    }

    /// Resolves once the time a stop gave the hub has run out, and never
    /// while the server is not stopping.
    pub(crate) async fn stop_passed(&self) {
        let mut stop_by = self.stop_by.subscribe();
        let by = match stop_by.wait_for(Option::is_some).await {
            Ok(by) => *by,
            // The sender is this uplink's own, so it outlives the wait.
            Err(_) => None,
        };
        match by {
            Some(by) => tokio::time::sleep_until(by).await,
            None => std::future::pending().await,
        }
    }

    /// What a call is answered with once the stop's time has run out, or
    /// the link is over.
    fn stopping(&self) -> RpcError {
        RpcError::new(ErrorCode::Unavailable, self.why_stopped())
    }

    fn why_stopped(&self) -> &'static str {
        if self.ended() {
            "this server's link to its hub has ended"
        } else {
            "the server is stopping"
        }
    }

    /// Awaits `work` for at most `wait`, if given, and never past the stop's
    /// deadline. Returns `None` if either deadline passes first.
    async fn wait_async<T>(
        &self,
        wait: Option<std::time::Duration>,
        work: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        tokio::select! {
            biased;
            () = self.stop_passed() => None,
            done = work => Some(done),
            () = tokio::time::sleep(wait.unwrap_or_default()), if wait.is_some() => None,
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn renamed(&self, name: &str) {
        self.name.send_if_modified(|held| {
            if held == name {
                return false;
            }
            name.clone_into(held);
            true
        });
    }

    /// Whether a connection attempt has already found the hub away.
    pub(crate) fn away(&self) -> bool {
        lock(&self.reach).answers == Some(false)
    }

    /// The library the hub holds.
    pub(crate) fn library_id(&self) -> Id {
        self.link.library_id
    }

    /// The link session's token, as it now is.
    pub(crate) fn token(&self) -> SessionToken {
        self.token.borrow().clone()
    }

    /// The link session's token, for the media routes.
    pub(crate) fn credential(&self) -> Credential {
        Credential::new(self.token.borrow().expose())
    }

    /// The link's token is `token` from now on: the server's own connection
    /// and those kept for media are let go, and presence connects again with it. A client session's
    /// connection stays until [`reconnect`](Self::reconnect).
    pub(crate) fn set_token(&self, token: SessionToken) {
        *lock(&self.own) = None;
        self.token.send_replace(token);
        // One made with the old token in between.
        *lock(&self.own) = None;
        self.media.empty();
    }

    /// Lets go of the client sessions' connections, and marks `open`, the
    /// sessions there are, to be subscribed on new ones.
    pub(crate) fn reconnect(&self, open: &[Arc<Session>]) {
        lock(&self.sessions).clear();
        for session in open {
            self.cut.mark(session);
        }
    }

    /// Tells the hub, on a connection made with the token as it now is, that
    /// this server keeps that token: the hub ends those before it. The
    /// connection becomes the server's own.
    pub(crate) fn confirm_token(&self) -> Result<(), RpcError> {
        use ritornel_contract::methods::{LinkConfirm, Method};
        self.runtime.block_on(async {
            let client = Arc::new(
                self.wait_async(None, self.connect(None, true))
                    .await
                    .ok_or_else(|| self.stopping())?
                    .map_err(|_| self.unreachable())?,
            );
            let (confirmed, _) = self
                .ask_async(&client, LinkConfirm::NAME, serde_json::json!({}))
                .await;
            self.answer(confirmed)?;
            let mut own = lock(&self.own);
            if !self.ended() {
                *own = Some(client);
            }
            Ok(())
        })
    }

    /// The hub this link is to.
    pub(crate) fn hub(&self) -> Id {
        self.link.hub
    }

    /// The route where the hub last answered a handshake signed with its
    /// key, while it answers there: where media is fetched outside a
    /// socket, over a TLS connection of its own. `None` until a connection has been made, and
    /// while the hub does not answer.
    pub(crate) fn route(&self) -> Option<SocketAddr> {
        route_of(&lock(&self.reach))
    }

    /// What changes each time the hub begins or stops answering.
    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changes.subscribe()
    }

    /// Returns `true` once after the hub transitions from unreachable back to
    /// answering.
    pub(crate) fn take_recovered(&self) -> bool {
        self.recovered
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }

    /// Reconnect count and last measured `link.ping` RTT (ms) since start.
    pub(crate) fn metrics(&self) -> (u64, Option<u64>) {
        let reach = lock(&self.reach);
        (reach.reconnects, reach.last_rtt_ms)
    }

    fn record_rtt(&self, elapsed: std::time::Duration) {
        let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        lock(&self.reach).last_rtt_ms = Some(ms);
    }

    /// The hub, as `link.status` and `server.status` show it.
    pub(crate) fn status(&self) -> HubStatus {
        let reach = lock(&self.reach).clone();
        HubStatus {
            server_id: self.link.hub.into(),
            name: self.link.hub_name.clone(),
            library_id: self.link.library_id.into(),
            epoch: self.link.hub_epoch,
            routes: self.link.routes.clone(),
            linked_at_ms: self.link.linked_at_ms,
            answers: reach.answers,
            since_at_ms: reach.since_ms,
            route: reach.route.map(|address| match reach.via {
                Some(via) if via != address => format!("{via} ({address})"),
                _ => address,
            }),
            problem: reach.problem,
        }
    }

    /// What a library call is answered with while the hub does not: what
    /// is wrong, since when, and what still works.
    pub(crate) fn unreachable(&self) -> RpcError {
        let reach = lock(&self.reach).clone();
        let mut error = RpcError::new(
            ErrorCode::Unavailable,
            format!(
                "{} does not answer, so the library cannot be read from here. What is playing \
                 plays on, and listens wait on this server until it is back.",
                self.link.hub_name
            ),
        )
        .with_reason(ErrorReason::HubUnreachable)
        .with_detail("hub", self.link.hub_name.clone());
        if let Some(since) = reach.since_ms {
            error = error.with_detail("sinceAtMs", since);
        }
        if let Some(problem) = reach.problem {
            error = error.with_detail("problem", problem);
        }
        error
    }

    /// Records that the hub answered, updating reachability and (when given)
    /// its hello metadata in one transition. Returns `false` without marking
    /// the hub reachable if no `hub_info` is currently held and none was given,
    /// so reachability and advertised hub metadata never disagree.
    fn answered(&self, route: Option<(String, SocketAddr)>, info: Option<HubInfo>) -> bool {
        let now = self.clock.now_ms();
        let mut reach = lock(&self.reach);
        let mut info_changed = false;
        if let Some(next_info) = info {
            reach.portable_sync = Some(
                next_info
                    .capabilities
                    .iter()
                    .any(|flag| flag == ritornel_contract::capability::DEVICES),
            );
            reach.image_sizes.clone_from(&next_info.image_sizes);
            info_changed = reach.hub_info.as_ref() != Some(&next_info);
            reach.hub_info = Some(next_info);
        } else if reach.hub_info.is_none() {
            return false;
        }
        if reach.answers == Some(false) {
            reach.reconnects = reach.reconnects.saturating_add(1);
            self.recovered
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let answers_changed = reach.answers != Some(true);
        if answers_changed {
            info!(hub = %self.link.hub, "the hub answers");
            reach.since_ms = Some(now);
        }
        reach.answers = Some(true);
        if let Some((via, address)) = route {
            reach.connections += 1;
            let address_was = reach.route.replace(address.to_string());
            if address_was != reach.route {
                self.media.empty();
            }
            reach.via = Some(via);
        }
        reach.problem = None;
        reach.failed_at_ms = None;
        drop(reach);
        if answers_changed || info_changed {
            self.changes.send_modify(|count| *count += 1);
        }
        true
    }

    fn lost(&self, why: &str) {
        let mut reach = lock(&self.reach);
        let had_info = reach.hub_info.take().is_some();
        let answers_changed = reach.answers != Some(false);
        if answers_changed {
            warn!(hub = %self.link.hub, problem = why, "the hub does not answer");
            reach.since_ms = Some(self.clock.now_ms());
        }
        reach.answers = Some(false);
        reach.problem = Some(why.to_owned());
        self.media.empty();
        drop(reach);
        if answers_changed || had_info {
            self.changes.send_modify(|count| *count += 1);
        }
    }

    /// Opens a connection to the hub at `address`, over TLS pinned to the
    /// hub's key, so the link session is sent to the hub alone.
    async fn open(&self, address: SocketAddr, presence: bool) -> Result<Client, String> {
        let stream = self.dial(address).await?;
        let credential = self.credential();
        if presence {
            Client::connect_peer_over(stream, address, &credential).await
        } else {
            Client::connect_over(stream, address, &credential).await
        }
        .map(|client| client.with_call_timeout(None))
        .map_err(|error| match error {
            ritornel_client::Error::Refused { status: 401 } => {
                "the hub no longer takes this server's link: join it again with a new invite from \
                 `ritornelctl link invite` on the hub"
                    .to_owned()
            }
            error => error.to_string(),
        })
    }

    /// A TLS connection to the hub at `address`, once it has proved it
    /// holds the hub's key: what anything of the link's is sent over, the
    /// socket and media alike.
    pub(crate) async fn dial(
        &self,
        address: SocketAddr,
    ) -> Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>, String> {
        crate::tls::dial(address, self.link.hub_public_key, link::CONNECT_WAIT)
            .await
            .map_err(|error| error.to_string())
    }

    /// The size to ask the hub for a picture at where this one is wanted: the largest
    /// that it serves up to it, or this one where it has not said that it serves any.
    pub(crate) fn served_size(&self, wanted: u32) -> u32 {
        let reach = lock(&self.reach);
        let sizes = reach.image_sizes.iter().copied();
        sizes.filter(|size| *size <= wanted).max().unwrap_or(wanted)
    }

    /// Atomic snapshot of the hub's last-known device-sync support and current
    /// advertised hello metadata, read under one `reach` lock.
    pub(crate) fn snapshot(&self) -> (Option<bool>, Option<HubInfo>) {
        let reach = lock(&self.reach);
        (reach.portable_sync, reach.hub_info.clone())
    }

    #[cfg(test)]
    pub(crate) fn answered_for_test(&self, info: HubInfo) {
        self.answered(None, Some(info));
    }

    #[cfg(test)]
    pub(crate) fn seed_media_route_for_test(&self, via: &str, addr: SocketAddr, info: HubInfo) {
        self.answered(Some((via.to_owned(), addr)), Some(info));
    }

    #[cfg(test)]
    pub(crate) fn media_pool_emptied_for_test(&self) -> u64 {
        self.media.emptied_for_test()
    }

    #[cfg(test)]
    pub(crate) fn lost_for_test(&self, why: &str) {
        self.lost(why);
    }

    async fn hello(
        &self,
        client: &Client,
        presence: Option<PresenceHello>,
    ) -> Result<HubInfo, String> {
        let name = self.name.borrow().clone();
        let descriptor = client
            .hello(&HelloParams {
                presence,
                name,
                kind: ClientKind::Server,
                version: env!("RITORNEL_VERSION_DISPLAY").to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .map_err(|error| match &error {
                // The hub says which contract range it speaks, so the satellite
                // can say which of the two to update.
                ritornel_client::Error::Call(refused)
                    if refused.kind() == ErrorCode::Unsupported =>
                {
                    let version = |key| {
                        refused
                            .data
                            .details
                            .get(key)
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok())
                    };
                    let hub = version("contractVersion");
                    hub.zip(version("minContractVersion").or(hub)).map_or_else(
                        || error.to_string(),
                        |(hub, hub_min)| {
                            link::versions_incompatible(
                                hub,
                                hub_min,
                                CONTRACT_VERSION,
                                MIN_CONTRACT_VERSION,
                            )
                        },
                    )
                }
                ritornel_client::Error::ContractVersion { server, server_min } => {
                    link::versions_incompatible(
                        *server,
                        *server_min,
                        CONTRACT_VERSION,
                        MIN_CONTRACT_VERSION,
                    )
                }
                _ => error.to_string(),
            })?;
        // The handshake proved the key; the hub's own word says it is still
        // the hub of this link.
        if descriptor.server.server_id != self.link.hub.into() {
            return Err("another server answered there, not the hub the link names".to_owned());
        }
        if descriptor.server.role != ServerRole::Hub {
            return Err("that server is no longer a library's hub".to_owned());
        }
        Ok(HubInfo {
            contract_version: descriptor.server.contract_version,
            min_contract_version: descriptor.server.min_contract_version,
            capabilities: descriptor.server.capabilities,
            permissions: descriptor.permissions,
            image_sizes: descriptor.server.image_sizes,
        })
    }

    /// Opens a connection to the hub on the first route that works, and
    /// says hello. When `report_loss` is `false` (used by the media-target
    /// follower), dial or handshake failures do not mark a healthy hub away or
    /// arm the shared reconnect backoff.
    async fn connect(
        &self,
        presence: Option<PresenceHello>,
        report_loss: bool,
    ) -> Result<Client, String> {
        let known = {
            let reach = lock(&self.reach);
            if let (Some(failed), Some(problem)) = (reach.failed_at_ms, &reach.problem)
                && (0..RETRY_AFTER_MS).contains(&self.clock.now_ms().saturating_sub(failed))
            {
                return Err(problem.clone());
            }
            // Forgotten once the hub is lost, as the network may be another,
            // until the hub answers again: by a new dial, or on a connection
            // that lived on, which shows it is still there.
            route_of(&reach)
        };
        // Each route is resolved again at each dial, so a hub found by its
        // name is found wherever its address has moved, and the best way
        // to it is chosen again: this network before a tailnet, and the
        // next tried soon when one does not answer, the sooner on the way to
        // where the hub last did (`link::first_answer`).
        let ordinary = presence.is_none();
        // An address that both dials below come to is tried by one at a time: a second
        // connection could be refused for the first, which holds the hub's last session.
        let turns = Mutex::new(HashMap::<SocketAddr, Arc<tokio::sync::Mutex<()>>>::new());
        let attempt = |address| {
            let turn = Arc::clone(lock(&turns).entry(address).or_default());
            async move {
                let _turn = turn.lock().await;
                let client = self.open(address, !ordinary).await?;
                let info = if ordinary {
                    Some(self.hello(&client, None).await?)
                } else {
                    None
                };
                Ok((client, info))
            }
        };
        // The dial that waits for every name, and beside it one that acts only if
        // it gave up on a name, which proves nothing when it fails.
        let whole = async {
            let (candidates, problems, _) = link::candidates(&self.link.routes, None).await;
            let found = link::first_answer(candidates, known, attempt).await;
            found.map_err(|failed| [problems, failed].concat())
        };
        let quick = async {
            let (candidates, _, gave_up) = link::candidates(&self.link.routes, known).await;
            if !gave_up {
                return Err(Vec::new());
            }
            link::first_answer(candidates, known, attempt).await
        };
        // One that fails does not end the other, which may be about to connect.
        let found = match future::select(pin!(quick), pin!(whole)).await {
            Either::Left((Ok(found), _)) | Either::Right((Ok(found), _)) => Ok(found),
            Either::Left((Err(_), whole)) => whole.await,
            Either::Right((Err(tried), quick)) => quick.await.map_err(|_| tried),
        };
        let tried = match found {
            Ok((via, address, (client, ordinary_info))) => {
                // Only the winning route may register a presence socket.
                let info = match (presence, ordinary_info) {
                    (Some(presence), _) => tokio::time::timeout(
                        link::CONNECT_WAIT,
                        self.hello(&client, Some(presence)),
                    )
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|answer| answer),
                    (None, Some(info)) => Ok(info),
                    (None, None) => Err("the hub did not answer hello".to_owned()),
                };
                let info = match info {
                    Ok(info) => info,
                    Err(why) => {
                        if report_loss {
                            self.lost(&why);
                        }
                        return Err(why);
                    }
                };
                self.answered(Some((via, address)), Some(info));
                return Ok(client);
            }
            Err(tried) => tried,
        };
        let why = if tried.is_empty() {
            "the link has no route to the hub".to_owned()
        } else {
            tried.join("; ")
        };
        if report_loss {
            self.lost(&why);
            lock(&self.reach).failed_at_ms = Some(self.clock.now_ms());
        }
        Err(why)
    }

    /// What became of a call: the hub's own answer, or the hub lost.
    fn answer(&self, result: Result<Value, ritornel_client::Error>) -> Result<Value, RpcError> {
        match result {
            // An answer, even a refusal, is the hub answering.
            Ok(value) => {
                let _ = self.answered(None, None);
                Ok(value)
            }
            Err(ritornel_client::Error::Call(error)) => {
                let _ = self.answered(None, None);
                Err(*error)
            }
            // Cut short by the stop: the hub was not given the time to
            // answer, so nothing is known of it.
            Err(_) if self.stopped() => Err(self.stopping()),
            Err(other) => {
                self.lost(&other.to_string());
                Err(self.unreachable())
            }
        }
    }

    /// `let_go` forgets a connection that failed.
    async fn call_with_retry<Get, Fut, DropFn>(
        &self,
        method: &str,
        params: Value,
        mut get: Get,
        mut let_go: DropFn,
    ) -> Result<Value, RpcError>
    where
        Get: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<Arc<Client>, RpcError>>,
        DropFn: FnMut(&Arc<Client>),
    {
        let mut result = None;
        let mut answers_elsewhere = false;
        for _ in 0..2 {
            if self.stopped() {
                return Err(self.stopping());
            }
            let client = get().await?;
            let connections = lock(&self.reach).connections;
            let (sent, again) = self.ask_async(&client, method, params.clone()).await;
            let lost =
                matches!(&sent, Err(error) if !matches!(error, ritornel_client::Error::Call(_)));
            result = Some(sent);
            if lost {
                let_go(&client);
            }
            answers_elsewhere = lost && lock(&self.reach).connections > connections;
            if !(lost && again) {
                break;
            }
        }
        match result {
            // The hub has answered on a newer connection since this was sent, so it is not
            // what is gone. Whether the session still has that connection says nothing.
            Some(Err(_)) if answers_elsewhere && !self.stopped() => Err(self.unreachable()),
            Some(result) => self.answer(result),
            None => Err(self.unreachable()),
        }
    }

    /// Removes `session`'s hub connection if it is still `client`.
    fn evict_session_client(&self, session: &Session, client: &Arc<Client>) {
        let mut sessions = lock(&self.sessions);
        if (sessions.get(&session.id())).is_some_and(|held| Arc::ptr_eq(held, client)) {
            sessions.remove(&session.id());
        }
    }

    /// Sends a client's library call to the hub, unchanged, on the
    /// session's own connection, and returns the hub's answer.
    pub(crate) async fn forward_async(
        &self,
        session: &Arc<Session>,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        let params = params.unwrap_or(Value::Object(serde_json::Map::new()));
        // A connection that was lost is found out by using it. The call
        // is sent once more on a new one: a command carries its
        // idempotency key, so the hub never carries it out twice, and a
        // view that went with the old connection is reported expired.
        self.call_with_retry(
            method,
            params,
            || self.session_client_async(session, Subscribe::OnConnect),
            |client| {
                // Only the connection that was lost: another call may
                // have opened a new one meanwhile. Mark the session cut even
                // if the retry opens a replacement before the old relay exits,
                // so downstream clients still receive a reconcile nudge.
                self.cut.mark(session);
                self.evict_session_client(session, client);
            },
        )
        .await
    }

    /// Blocking wrapper over [`Self::forward_async`] for synchronous callers
    /// running off async workers.
    pub(crate) fn forward(
        &self,
        session: &Arc<Session>,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        self.runtime
            .block_on(self.forward_async(session, method, params))
    }

    /// Makes one call on a connection and waits for its answer up to
    /// [`wait_for`] (unbounded for `history.rebuild`, which relies on the
    /// uplink WebSocket heartbeat), and never past a stop's deadline. Also
    /// says whether the call may be sent again at once on a new connection.
    /// After a wait that ran out only a pause or a stop may, as it may have gone
    /// ahead of a read on a connection that had died. A command's ID keeps the
    /// hub from carrying it out twice, but one that never reached it would be
    /// carried out late: a volume, say, over a mute set there since.
    async fn ask_async(
        &self,
        client: &Client,
        method: &str,
        params: Value,
    ) -> (Result<Value, ritornel_client::Error>, bool) {
        let wait = wait_for(method, self.call_wait);
        let again = matches!(method, "playback.pause" | "playback.stop");
        match self.wait_async(wait, client.call_raw(method, params)).await {
            Some(answer) => (answer, true),
            None => (
                Err(ritornel_client::Error::Transport(match wait {
                    Some(wait) if !self.stopped() => {
                        format!("no answer in {} seconds", wait.as_secs())
                    }
                    _ => self.why_stopped().to_owned(),
                })),
                again,
            ),
        }
    }

    /// Asks the hub for these topics on the session's connection, opening
    /// it if it is not open: a client that subscribes is waiting for the
    /// hub's events, and need not call first. The hub not answering is
    /// not an error here: the next call says so, and the session is
    /// subscribed once the hub answers.
    pub(crate) async fn subscribe_async(&self, session: &Arc<Session>, player: Option<Id>) {
        if self
            .session_client_async(session, Subscribe::Player(player))
            .await
            .is_err()
        {
            self.cut.mark(session);
        }
    }

    /// Says on a new connection what the client has on screen, which the hub forgot with the
    /// one before. Where the hub cannot be told, that is only asked about in its turn.
    async fn repeat_focus(&self, session: &Session, client: &Arc<Client>) {
        let Some(subject) = session.focus() else {
            return;
        };
        let params = serde_json::json!(FocusParams {
            subject: Some(subject),
        });
        let (said, _) = self.ask_async(client, "focus", params).await;
        if let Err(error) = said {
            debug!(%error, "the hub was not told what a client has on screen");
        }
    }

    /// The session's connection, opened if it is not. A new one, or one
    /// asked to, is subscribed to the hub's topics the session has.
    async fn session_client_async(
        &self,
        session: &Arc<Session>,
        subscribe: Subscribe,
    ) -> Result<Arc<Client>, RpcError> {
        let _updating = session.upstream.lock().await;
        let held = lock(&self.sessions).get(&session.id()).cloned();
        let is_new = held.is_none();
        let (client, subscribe) = match held {
            Some(client) => (client, subscribe),
            None => {
                let mut client = self
                    .wait_async(None, self.connect(None, true))
                    .await
                    .ok_or_else(|| self.stopping())?
                    .map_err(|_| self.unreachable())?;
                let events = client.take_events();
                let client = Arc::new(client);
                {
                    // Checked under the lock `forget` takes, so a session
                    // that closed while this connected keeps no connection.
                    let mut sessions = lock(&self.sessions);
                    if self.ended() {
                        return Err(self.stopping());
                    }
                    if session.is_closed() {
                        return Err(RpcError::new(
                            ErrorCode::Unavailable,
                            "the session has closed",
                        ));
                    }
                    sessions.insert(session.id(), Arc::clone(&client));
                }
                self.runtime.spawn(relay(
                    events,
                    self.link.hub,
                    Arc::downgrade(session),
                    Arc::downgrade(&client),
                    Arc::clone(&self.sessions),
                    Arc::clone(&self.cut),
                ));
                (client, Subscribe::All)
            }
        };
        if is_new {
            self.repeat_focus(session, &client).await;
        }
        // The topics as they are once connected: one unsubscribed from
        // meanwhile is not asked for.
        if matches!(subscribe, Subscribe::OnConnect) {
            return Ok(client);
        }
        for (player, mut topics) in followed(session) {
            if matches!(subscribe, Subscribe::Player(selected) if selected != player) {
                continue;
            }
            topics.retain(|topic| knows(&client, topic));
            if topics.is_empty() {
                continue;
            }
            let params = topics_params(player, topics);
            match self.ask_async(&client, "events.subscribe", params).await {
                (Ok(_), _) => {}
                // The hub refused: asking again would be refused again.
                (Err(ritornel_client::Error::Call(error)), _) => {
                    warn!(error = %error.message, "the hub refused to send its events");
                }
                // The connection failed: it is let go, if it is still this
                // one, and the session is subscribed on another later.
                (Err(error), _) => {
                    warn!(%error, "the hub's events could not be subscribed to");
                    self.evict_session_client(session, &client);
                    self.cut.mark(session);
                    return Err(self.unreachable());
                }
            }
        }
        Ok(client)
    }

    /// Calls the hub on the server's own connection, opening it if it is
    /// not open.
    pub(crate) async fn call_async(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.call_with_retry(
            method,
            params,
            || async {
                if let Some(client) = lock(&self.own).clone() {
                    return Ok(client);
                }
                let client = Arc::new(
                    self.wait_async(None, self.connect(None, true))
                        .await
                        .ok_or_else(|| self.stopping())?
                        .map_err(|_| self.unreachable())?,
                );
                let mut own = lock(&self.own);
                if self.ended() {
                    return Err(self.stopping());
                }
                *own = Some(Arc::clone(&client));
                Ok(client)
            },
            |client| {
                // Only the connection that was lost: another thread may
                // have opened a new one meanwhile.
                let mut own = lock(&self.own);
                drop(own.take_if(|held| Arc::ptr_eq(held, client)));
            },
        )
        .await
    }

    /// Blocking wrapper over [`Self::call_async`] for synchronous callers
    /// running off async workers.
    pub(crate) fn call(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.runtime.block_on(self.call_async(method, params))
    }

    /// Converts a reply on the follower's dedicated hub connection without
    /// marking the whole hub away on a follower-only transport drop.
    #[cfg(feature = "media-session")]
    fn follower_answer(
        &self,
        reply: Result<Value, ritornel_client::Error>,
    ) -> Result<Value, RpcError> {
        match reply {
            reply @ (Ok(_) | Err(ritornel_client::Error::Call(_))) => self.answer(reply),
            Err(_) if self.stopped() => Err(self.stopping()),
            Err(_) => Err(self.unreachable()),
        }
    }

    /// Calls the hub on an already-open follower connection without opening a
    /// second hub session or marking the whole hub away if only this follower
    /// socket closed. It waits, so it runs where waiting is allowed.
    #[cfg(feature = "media-session")]
    pub(crate) fn call_on(
        &self,
        client: &Client,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        self.follower_answer(
            self.runtime
                .block_on(self.ask_async(client, method, params))
                .0,
        )
    }

    /// Runs `work`, for what goes to the hub other than calls, such as a master
    /// pulled, on the server's runtime.
    pub(crate) fn spawn(&self, work: impl std::future::Future<Output = ()> + Send + 'static) {
        self.runtime.spawn(work);
    }

    /// Tells the hub that the session no longer follows these topics, on
    /// its connection, if it has one: the hub stops sending what would
    /// only be dropped here.
    pub(crate) async fn unsubscribe_async(
        &self,
        session: &Arc<Session>,
        player: Option<Id>,
        topics: &[Topic],
    ) {
        let _updating = session.upstream.lock().await;
        let mut topics: Vec<_> = topics
            .iter()
            .filter(|t| player.is_some() || HUB_TOPICS.contains(t))
            .collect();
        if topics.is_empty() {
            return;
        }
        if !needs_hub(session) {
            lock(&self.cut.sessions).remove(&session.id());
        }
        let Some(client) = lock(&self.sessions).get(&session.id()).cloned() else {
            return;
        };
        topics.retain(|topic| knows(&client, topic));
        if topics.is_empty() {
            return;
        }
        let params = topics_params(player, topics.into_iter().cloned());
        if let (Err(error), _) = self.ask_async(&client, "events.unsubscribe", params).await {
            warn!(%error, "the hub's events could not be unsubscribed from");
            if !matches!(error, ritornel_client::Error::Call(_)) {
                self.evict_session_client(session, &client);
                self.cut.mark(session);
            }
        }
    }

    /// Subscribes each session that follows the hub's events after its upstream
    /// connection was lost or could not be subscribed. A connection is opened
    /// where there is none. One the hub does not answer for yet waits for the
    /// next try. Returns each session whose reconnect and subscribe pass
    /// completed without a transport error (including sessions where the hub
    /// refused an individual topic, so permanent refusals are not retried in a
    /// loop).
    pub(crate) async fn restore_async(&self) -> Vec<Arc<Session>> {
        // Draining before awaiting is safe while this future is only dropped
        // when the server is stopping or this uplink has ended: after a
        // re-join, `follow_hub` marks every open session that follows the hub's
        // events again through `uplink.reconnect`. Any new `select!` arm that
        // can drop this future must preserve that invariant.
        let cut: Vec<Weak<Session>> = lock(&self.cut.sessions)
            .drain()
            .map(|(_, held)| held)
            .collect();
        let mut restored = Vec::new();
        for session in cut.iter().filter_map(Weak::upgrade) {
            // Closed, or no longer in need of the hub, since it was marked.
            if session.is_closed() || !needs_hub(&session) {
                continue;
            }
            if self
                .session_client_async(&session, Subscribe::All)
                .await
                .is_err()
            {
                self.cut.mark(&session);
            } else {
                restored.push(session);
            }
        }
        restored
    }

    /// Blocking wrapper over [`Self::restore_async`] for synchronous callers
    /// running off async workers.
    pub(crate) fn restore(&self) -> Vec<Arc<Session>> {
        self.runtime.block_on(self.restore_async())
    }

    /// Opens a hub event stream for the internal media-target follower,
    /// subscribed to `player`'s playback events and `players` before any
    /// initial state read. Both subscriptions must be acknowledged.
    #[cfg(feature = "media-session")]
    pub(crate) async fn subscribe_media(
        &self,
        player: Id,
    ) -> Option<(Arc<Client>, ritornel_client::EventReceiver)> {
        let mut client = self
            .wait_async(None, self.connect(None, false))
            .await?
            .ok()?;
        let events = client.take_events();
        let client = Arc::new(client);
        self.subscribe_media_topics(&client, player)
            .await
            .then_some((client, events))
    }

    #[cfg(feature = "media-session")]
    async fn subscribe_media_topics(&self, client: &Client, player: Id) -> bool {
        for (scope, topic) in [(Some(player), Topic::Playback), (None, Topic::Players)] {
            let params = topics_params(scope, [topic]);
            let (sent, _) = self.ask_async(client, "events.subscribe", params).await;
            if let Err(error) = self.follower_answer(sent) {
                warn!(%error, "the hub refused to send its events");
                return false;
            }
        }
        true
    }

    /// Lets go of a session's connection: the session has closed.
    pub(crate) fn forget(&self, session: u64) {
        lock(&self.sessions).remove(&session);
        lock(&self.cut.sessions).remove(&session);
    }

    #[cfg(all(test, feature = "media-session"))]
    pub(crate) fn clear_own(&self) {
        *lock(&self.own) = None;
    }

    #[cfg(all(test, feature = "media-session"))]
    pub(crate) fn has_own(&self) -> bool {
        lock(&self.own).is_some()
    }
}

/// The sessions that need their connection to the hub, as they follow its events or have
/// something in focus. Those here need their upstream subscriptions restored and/or a
/// downstream reconcile nudge after a hub connection drop (including when a forwarded
/// retry opened a replacement connection before the old relay exited). They are restored
/// when the hub begins to answer again, or at the next check while it answers, never at
/// once: a hub that closes each new connection is not dialled in a loop.
#[derive(Debug, Default)]
struct Cut {
    sessions: Mutex<HashMap<u64, Weak<Session>>>,
}

impl Cut {
    /// Marks `session` to be subscribed when the hub next answers, if it
    /// is open and [needs the hub](needs_hub).
    fn mark(&self, session: &Arc<Session>) {
        let mut cut = lock(&self.sessions);
        if !session.is_closed() && needs_hub(session) {
            cut.insert(session.id(), Arc::downgrade(session));
        }
    }
}

/// The params of `events.subscribe` or `events.unsubscribe`: the hub's own
/// player is named by leaving `playerId` out, never by `null`.
fn topics_params(player: Option<Id>, topics: impl IntoIterator<Item = Topic>) -> Value {
    serde_json::json!(TopicsParams {
        player_id: player.map(PlayerId::from),
        topics: topics.into_iter().collect(),
    })
}

/// The topics of a session that its hub sends, whether or not the hub it has now
/// knows them all.
fn followed(session: &Session) -> BTreeMap<Option<Id>, BTreeSet<Topic>> {
    let mut groups = session.subscriptions();
    if let Some(local) = groups.get_mut(&None) {
        local.retain(|topic| HUB_TOPICS.contains(topic));
        if local.is_empty() {
            groups.remove(&None);
        }
    }
    groups
}

/// Whether the hub is to know of a session also while it makes no call: by the topics that
/// it follows, or by what it has on screen.
fn needs_hub(session: &Session) -> bool {
    !followed(session).is_empty() || session.focus().is_some()
}

/// Hands the hub's events on one connection to the session it is for,
/// until the connection closes or the session goes. A connection that
/// closes is let go, and a session that follows the hub's events is
/// marked to be subscribed again on a new one.
async fn relay(
    mut events: ritornel_client::EventReceiver,
    hub: Id,
    session: Weak<Session>,
    client: Weak<Client>,
    sessions: Arc<Mutex<HashMap<u64, Arc<Client>>>>,
    cut: Arc<Cut>,
) {
    while let Some(item) = events.recv().await {
        let mut event = match item {
            Ok(event) => event,
            Err(ritornel_client::EventError::MalformedFrame { reason }) => {
                warn!(hub = %hub, reason, "ignoring malformed hub event");
                continue;
            }
            Err(ritornel_client::EventError::Lagged { dropped }) => {
                warn!(hub = %hub, dropped, "hub event relay lagged; closing downstream session");
                if let Some(session) = session.upgrade() {
                    session.close();
                }
                break;
            }
        };
        let Some(session) = session.upgrade() else {
            return;
        };
        let active = lock(&sessions);
        if !active
            .get(&session.id())
            .zip(client.upgrade())
            .is_some_and(|(held, ours)| Arc::ptr_eq(held, &ours))
        {
            break;
        }
        if event.topic().is_per_player() {
            if event.player().is_none() {
                event.set_player(Some(hub));
            }
            session.publish(event);
        } else if HUB_TOPICS.contains(&event.topic()) {
            session.publish(event);
        }
    }
    let Some(session) = session.upgrade() else {
        return;
    };
    {
        // Let go if it is still held. Another in its place was opened, and
        // subscribed, by a call meanwhile; none means a call let this one
        // go and could not open another.
        let mut sessions = lock(&sessions);
        if let Some(held) = sessions.get(&session.id()) {
            if !client
                .upgrade()
                .is_some_and(|ours| Arc::ptr_eq(held, &ours))
            {
                return;
            }
            sessions.remove(&session.id());
        }
    }
    cut.mark(&session);
}

/// How often a satellite asks its hub whether it answers, while nothing
/// else does: often enough that its clients hear within seconds that the
/// hub is away, or back.
const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

async fn notify_hub_changed(core: &Arc<crate::dispatch::Core>, uplink: &Uplink) {
    core.hub_changed();
    // What the player shows may be read from it now.
    core.pulls().wake();
    if uplink.take_recovered() {
        let core = Arc::clone(core);
        let _ = tokio::task::spawn_blocking(move || core.reschedule_deliveries()).await;
    }
}

/// Maintains satellite presence and restores subscriptions when the hub returns.
/// A server can join a library after startup, so wait until it has an uplink.
pub(crate) async fn follow(core: std::sync::Arc<crate::dispatch::Core>) {
    let mut stop = core.shutdown_signal();
    loop {
        let Some(uplink) = core.uplink() else {
            if !crate::dispatch::wait_or_stop(&mut stop, std::time::Duration::from_secs(2)).await {
                return;
            }
            continue;
        };
        let mut changes = uplink.changes();
        // What changed before this began to look is told as well.
        notify_hub_changed(&core, &uplink).await;
        let monitor = async {
            loop {
                tokio::select! {
                    changed = changes.changed() => {
                        if changed.is_err() { return; }
                        // Subscribe before telling clients the hub is back;
                        // `notify_hub_changed` broadcasts `servers` to every
                        // open session, so no per-session reconcile is needed.
                        let _ = restore(&uplink).await;
                        notify_hub_changed(&core, &uplink).await;
                    }
                    () = tokio::time::sleep(CHECK_EVERY) => {
                        let restored = restore(&uplink).await;
                        core.reconcile_sessions(&uplink, &restored);
                    }
                }
            }
        };
        tokio::select! {
            biased;
            () = crate::dispatch::stopped(&mut stop) => return,
            () = monitor => (),
            // Its link is over, or the server is stopping. It may be linked
            // anew already.
            () = presence(&core, &uplink) => if !uplink.ended() { return },
        }
    }
}

/// Subscribes again the sessions whose connection the hub closed, if there are
/// any and the hub answers as last found: a hub that does not is tried by the
/// ping alone.
async fn restore(uplink: &Arc<Uplink>) -> Vec<Arc<Session>> {
    let answers = lock(&uplink.reach).answers == Some(true);
    if !answers || lock(&uplink.cut.sessions).is_empty() || uplink.stopped() {
        return Vec::new();
    }
    uplink.restore_async().await
}

/// Maximum concurrent read-only diagnostic calls (`ops.runtime`,
/// `ops.logs`) running off the satellite presence loop.
const MAX_CONCURRENT_DIAGNOSTICS: usize = 4;

/// Handles incoming hub commands independently of the presence socket's reader:
/// playback and handoff commands run strictly in arrival order, while read-only
/// diagnostics (`ops.runtime`, `ops.logs`) run concurrently on bounded
/// tasks so a slow log tail or disk walk cannot stall playback control.
async fn answer_player_calls(
    core: &Arc<crate::dispatch::Core>,
    client: &Arc<Client>,
    mut requests: tokio::sync::mpsc::Receiver<ritornel_contract::Request>,
) {
    use ritornel_contract::methods::{Method, OpsLogsCall, OpsRuntime};
    // A hub gets playback access on this satellite's player.
    // Its session has no library views or subscriptions from other clients,
    // and is none this server issued.
    let session = Arc::new(Session::linked(
        0,
        crate::session::Caller {
            client: None,
            grant: crate::session::SessionGrant::for_role(ritornel_contract::TokenRole::Guest),
        },
        None,
    ));
    session.greet();
    let diag_permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DIAGNOSTICS));
    while let Some(request) = requests.recv().await {
        if matches!(
            request.method.as_str(),
            OpsRuntime::NAME | OpsLogsCall::NAME
        ) {
            let Ok(permit) = Arc::clone(&diag_permits).try_acquire_owned() else {
                let busy = ritornel_contract::Response {
                    id: Some(request.id),
                    outcome: Err(RpcError::new(
                        ErrorCode::Unavailable,
                        "too many concurrent diagnostic requests on this satellite",
                    )),
                };
                if client.respond(busy).await.is_err() {
                    break;
                }
                continue;
            };
            let session = Arc::clone(&session);
            let run = core.run_in_flight(move |core| core.answer_hub_call(&session, request));
            let mut stop = core.shutdown_signal();
            let client = Arc::clone(client);
            tokio::spawn(async move {
                let _permit = permit;
                let Some(response) = run.await else {
                    return;
                };
                // The in-flight guard and `Arc<Core>` are already released;
                // bound response delivery by shutdown so a backpressured hub
                // cannot hold shutdown open.
                tokio::select! {
                    biased;
                    () = crate::dispatch::stopped(&mut stop) => {}
                    _ = client.respond(response) => {}
                }
            });
            continue;
        }
        let session_for_call = Arc::clone(&session);
        let Some(response) = core
            .run_in_flight(move |core| core.answer_hub_call(&session_for_call, request))
            .await
        else {
            break;
        };
        if client.respond(response).await.is_err() {
            break;
        }
    }
}

/// Initial reconnect wait for a satellite's presence socket.
const PRESENCE_BACKOFF_MIN: std::time::Duration = std::time::Duration::from_millis(250);

/// Maximum reconnect wait for a satellite's presence socket.
const PRESENCE_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// Exponential backoff for the satellite presence loop. Resets to
/// [`PRESENCE_BACKOFF_MIN`] only after a session was accepted (initial ping
/// and player event reporting succeeded without refusal), so a refused role
/// backs off cleanly instead of looping reconnects.
#[derive(Debug, Clone, Copy)]
struct PresenceBackoff {
    next: std::time::Duration,
    #[cfg(test)]
    fixed: Option<std::time::Duration>,
}

impl PresenceBackoff {
    const fn new() -> Self {
        Self {
            next: PRESENCE_BACKOFF_MIN,
            #[cfg(test)]
            fixed: None,
        }
    }

    #[cfg(test)]
    const fn fixed(delay: std::time::Duration) -> Self {
        Self {
            next: delay,
            fixed: Some(delay),
        }
    }

    fn delay(&mut self, accepted: bool) -> std::time::Duration {
        #[cfg(test)]
        if let Some(delay) = self.fixed {
            return delay;
        }
        if accepted {
            self.next = PRESENCE_BACKOFF_MIN;
        }
        let wait = self.next;
        self.next = (2 * self.next).min(PRESENCE_BACKOFF_MAX);
        wait
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportEnd {
    Closed,
    Refused,
}

/// Refreshes a hub watcher's snapshot on each connection and after a buffer overrun.
#[cfg(test)]
pub(crate) async fn send_player_events(
    core: &Arc<crate::dispatch::Core>,
    client: &Client,
    wait: std::time::Duration,
) -> Result<(), &'static str> {
    let accepted = AtomicBool::new(false);
    send_player_events_tracked(core, client, wait, &accepted)
        .await
        .map(|_| ())
}

async fn send_player_events_tracked(
    core: &Arc<crate::dispatch::Core>,
    client: &Client,
    wait: std::time::Duration,
    accepted: &AtomicBool,
) -> Result<ReportEnd, &'static str> {
    use ritornel_contract::methods::LinkEvent;
    use tokio::sync::broadcast::error::RecvError;
    loop {
        let source = Arc::clone(core);
        let feed = tokio::task::spawn_blocking(move || source.player_feed())
            .await
            .map_err(|_| "player feed task panicked")?;
        // An unavailable or poisoned local player is not a hub fault; close
        // without marking the hub lost.
        let Ok((snapshot, mut live)) = feed else {
            return Ok(ReportEnd::Closed);
        };
        let mut snapshot = snapshot.into_iter();
        loop {
            let event = if let Some(event) = snapshot.next() {
                event
            } else {
                match live.recv().await {
                    Ok((id, event)) if id == core.server_id() => event,
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => break,
                    Err(RecvError::Closed) => return Ok(ReportEnd::Closed),
                }
            };
            match tokio::time::timeout(wait, client.call::<LinkEvent>(&event)).await {
                Ok(Ok(_)) => accepted.store(true, Ordering::Release),
                Ok(Err(ritornel_client::Error::Call(error))) => {
                    // A refusal means the hub answered. An obsolete or unpermitted
                    // presence must back off before registering again.
                    warn!(%error, "the hub refused a player report");
                    let refused = error.known_kind();
                    if matches!(refused, ErrorCode::Unavailable | ErrorCode::Forbidden) {
                        return Ok(ReportEnd::Refused);
                    }
                }
                _ => return Err("the player report was not answered"),
            }
        }
    }
}

/// Owns the satellite's presence socket through reconnects. A separate socket
/// carries library reads so a slow query cannot delay a heartbeat.
type PresenceRx = tokio::sync::mpsc::Receiver<ritornel_contract::Request>;

async fn presence(core: &Arc<crate::dispatch::Core>, uplink: &Uplink) {
    presence_loop(core, uplink, PresenceBackoff::new(), |hello| async move {
        let mut client = uplink.connect(Some(hello), true).await?;
        let requests = client.take_requests().ok_or_else(String::new)?;
        Ok((client, requests))
    })
    .await;
}

async fn presence_loop<F, Fut>(
    core: &Arc<crate::dispatch::Core>,
    uplink: &Uplink,
    mut backoff: PresenceBackoff,
    mut connect: F,
) where
    F: FnMut(PresenceHello) -> Fut,
    Fut: std::future::Future<Output = Result<(Client, PresenceRx), String>>,
{
    let run = async {
        let mut name = uplink.name.subscribe();
        let mut token = uplink.token.subscribe();
        loop {
            name.borrow_and_update();
            token.borrow_and_update();
            let mut updates = core.player_updates();
            let player = updates.borrow().as_ref().map(|(_, state)| state.clone());
            let has_player = player.is_some();
            let hello = PresenceHello {
                has_player,
                player,
                // This player relies on its hub for Now Playing.
                sends_now_playing: false,
                audio_problem: core.audio_problem(),
            };
            let mut accepted = false;
            let mut rotated = false;
            if let Ok((mut client, requests)) = connect(hello).await {
                let mut events = client.take_events();
                let client = Arc::new(client);
                let ping_ok = AtomicBool::new(false);
                let events_ok = AtomicBool::new(!has_player);
                let refused = AtomicBool::new(false);
                let report = async {
                    loop {
                        let player = updates
                            .borrow_and_update()
                            .as_ref()
                            .map(|(_, state)| state.clone());
                        if has_player && player.is_none() {
                            break;
                        }
                        let params = serde_json::to_value(ritornel_contract::LinkPingParams {
                            playing: core.playing(),
                            player,
                            audio_problem: core.audio_problem(),
                        })
                        .unwrap_or_else(|_| serde_json::json!({}));
                        let ping_started = std::time::Instant::now();
                        match tokio::time::timeout(
                            uplink.call_wait,
                            client.call_raw("link.ping", params),
                        )
                        .await
                        {
                            Ok(Ok(_)) => {
                                ping_ok.store(true, Ordering::Release);
                                uplink.record_rtt(ping_started.elapsed());
                                if !uplink.answered(None, None) {
                                    match tokio::time::timeout(
                                        uplink.call_wait,
                                        uplink.hello(&client, None),
                                    )
                                    .await
                                    {
                                        Ok(Ok(info)) => {
                                            let _ = uplink.answered(None, Some(info));
                                        }
                                        _ => {
                                            uplink.lost("the hub did not answer hello");
                                            break;
                                        }
                                    }
                                }
                            }
                            Ok(Err(ritornel_client::Error::Call(_))) => {
                                // Even a refusal is an answer. Back off before trying again.
                                refused.store(true, Ordering::Release);
                                uplink.record_rtt(ping_started.elapsed());
                                let _ = uplink.answered(None, None);
                                break;
                            }
                            _ => {
                                uplink.lost("the presence ping was not answered");
                                break;
                            }
                        }
                        tokio::select! {
                            _ = name.changed() => {
                                // A hello on the live link updates the name without interrupting playback presence.
                                match tokio::time::timeout(uplink.call_wait, uplink.hello(&client, None)).await {
                                    Ok(Ok(info)) => {
                                        let _ = uplink.answered(None, Some(info));
                                    }
                                    _ => break,
                                }
                            }
                            _ = events.recv() => {
                                uplink.lost("the presence connection closed");
                                break;
                            }
                            _ = updates.changed() => (),
                            () = tokio::time::sleep(CHECK_EVERY) => (),
                        }
                    }
                };
                tokio::select! {
                    // The old token's connections end, so this one is made
                    // again with the new before they do.
                    _ = token.changed() => rotated = true,
                    () = report => (),
                    result = send_player_events_tracked(core, &client, uplink.call_wait, &events_ok) => {
                        match result {
                            Ok(ReportEnd::Refused) => refused.store(true, Ordering::Release),
                            Ok(ReportEnd::Closed) => (),
                            Err(why) => uplink.lost(why),
                        }
                    }
                    () = answer_player_calls(core, &client, requests) => uplink.lost("the presence connection closed"),
                }
                accepted = ping_ok.load(Ordering::Acquire)
                    && events_ok.load(Ordering::Acquire)
                    && !refused.load(Ordering::Acquire);
            }
            if !rotated && !(has_player && updates.borrow().is_none()) {
                tokio::select! {
                    () = tokio::time::sleep(backoff.delay(accepted)) => (),
                    _ = updates.wait_for(Option::is_none), if has_player => (),
                    // There is a new one to try, which may be why.
                    _ = token.changed() => (),
                }
            }
        }
    };
    tokio::select! {
        () = uplink.stop_passed() => (),
        () = run => (),
    }
}

#[cfg(test)]
pub(crate) mod wait_tests {
    use std::time::Duration;

    #[test]
    fn a_lookup_waits_as_long_as_it_can_take_and_any_other_call_the_usual_wait() {
        let usual = Duration::from_secs(8);
        assert_eq!(super::wait_for("library.status", usual), Some(usual));
        // One that asks nobody.
        assert_eq!(
            super::wait_for("identification.compare", usual),
            Some(usual)
        );
        for lookup in [
            "curation.lookup",
            "identification.choose",
            "identification.editions",
            "identification.search",
        ] {
            let wait = super::wait_for(lookup, usual);
            assert_eq!(wait, Some(crate::bounds::HUB_LOOKUP_WAIT), "{lookup}");
        }
        assert_eq!(
            super::wait_for("devices.formats", usual),
            Some(crate::bounds::HUB_DEVICE_WAIT)
        );
        assert_eq!(
            super::wait_for("history.setTimeZones", usual),
            Some(crate::bounds::HUB_REBUILD_WAIT)
        );
        assert_eq!(super::wait_for("history.rebuild", usual), None);
    }

    /// What a hub of this build says of itself, with nothing that it can do.
    pub(super) fn hub_info() -> super::HubInfo {
        super::HubInfo {
            contract_version: ritornel_contract::CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            capabilities: Vec::new(),
            permissions: Vec::new(),
            image_sizes: Vec::new(),
        }
    }

    /// A link to a hub that is not there.
    pub(crate) fn uplink() -> super::Uplink {
        use ritornel_engine::{HubLink, Id, SessionToken, SystemClock};
        super::Uplink::new(
            HubLink {
                hub: Id::from_bytes([1; 16]),
                hub_public_key: [2; 32],
                hub_name: "attic".to_owned(),
                library_id: Id::from_bytes([3; 16]),
                hub_epoch: 1,
                routes: Vec::new(),
                token: SessionToken::new("held"),
                linked_at_ms: 0,
            },
            "desk".to_owned(),
            tokio::runtime::Handle::current(),
            std::sync::Arc::new(SystemClock),
            Duration::from_secs(8),
        )
    }

    #[tokio::test]
    async fn backward_clock_step_does_not_extend_the_redial_delay() {
        use crate::testing::SetClock;
        use std::sync::Arc;

        let clock = Arc::new(SetClock::at(60_000));
        let mut uplink = uplink();
        uplink.clock = clock.clone();
        let failure = uplink.connect(None, true).await.unwrap_err();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        uplink
            .link
            .routes
            .push(listener.local_addr().unwrap().to_string());
        clock.set(61_999);
        assert_eq!(uplink.connect(None, true).await.unwrap_err(), failure);
        clock.set(59_999);
        tokio::select! {
            accepted = listener.accept() => { accepted.unwrap(); }
            result = uplink.connect(None, true) => panic!("expected a redial, got {result:?}"),
        }
    }

    /// The clock moves only as the test moves it, and by less than an address
    /// that did not answer last would wait.
    #[tokio::test(start_paused = true)]
    async fn where_the_hub_last_answered_is_dialled_after_a_head_start() {
        // tokio moves a paused clock by itself, but not beside blocking work.
        let (done, held) = std::sync::mpsc::channel::<()>();
        let holding =
            tokio::task::spawn_blocking(move || held.recv_timeout(Duration::from_secs(60)));
        let home = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let away = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let last = away.local_addr().unwrap();
        let mut uplink = uplink();
        uplink.link.routes = vec![home.local_addr().unwrap().to_string(), last.to_string()];
        let info = hub_info();
        uplink.seed_media_route_for_test(&last.to_string(), last, info.clone());
        // Once the hub is lost, there is no such address. Then presence, which
        // lived on, has its answer: the hub is still there.
        uplink.lost("another connection failed");
        assert_eq!(uplink.route(), None);
        assert!(uplink.answered(None, Some(info)));
        assert_eq!(uplink.route(), Some(last));
        let dialled = async {
            let _silent = home.accept().await.unwrap();
            tokio::time::advance(Duration::from_millis(100)).await;
            away.accept().await.unwrap()
        };
        tokio::select! {
            _dialled = dialled => {}
            result = uplink.connect(None, true) => panic!("never dialled: {result:?}"),
        }
        drop(done);
        let held = holding.await.unwrap();
        let let_go = std::sync::mpsc::RecvTimeoutError::Disconnected;
        assert_eq!(held, Err(let_go), "not dialled until the clock moved on");
    }

    /// A link by `name` and by the address of `tunnel`, where the hub answers as
    /// far as is known. The name gave nothing the last time.
    async fn away_with(name: &str, tunnel: std::net::SocketAddr) -> super::Uplink {
        crate::link::tests::failed_before(name).await;
        let mut uplink = uplink();
        uplink.link.routes = vec![name.to_owned(), tunnel.to_string()];
        let info = hub_info();
        uplink.seed_media_route_for_test(&tunnel.to_string(), tunnel, info);
        uplink
    }

    async fn listener() -> (tokio::net::TcpListener, std::net::SocketAddr) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        (listener, address)
    }

    /// Home again, before presence has noticed that the tunnel is down.
    #[tokio::test(start_paused = true)]
    async fn slow_home_name_is_dialled_beside_the_quick_way() {
        let (_silent, tunnel) = listener().await;
        let (hub, home) = listener().await;
        let name = "slow-home.local:4747";
        let uplink = away_with(name, tunnel).await;
        crate::link::tests::lookup_runs(name, 800, Some(home)).await;
        tokio::select! {
            biased;
            dialled = hub.accept() => { dialled.unwrap(); }
            result = uplink.connect(None, true) => panic!("never dialled: {result:?}"),
        }
        assert!(!uplink.away(), "held lost before every way was tried");
    }

    #[tokio::test(start_paused = true)]
    async fn hub_that_is_gone_is_held_lost_no_later() {
        let (_silent, tunnel) = listener().await;
        let name = "gone.local:4747";
        let uplink = away_with(name, tunnel).await;
        crate::link::tests::lookup_runs(name, 3000, None).await;
        let started = tokio::time::Instant::now();
        let why = uplink.connect(None, true).await.unwrap_err();
        // The name's three seconds, and the address's four: as long as when each
        // dial waited for the name.
        assert_eq!(started.elapsed(), Duration::from_secs(7));
        let said: Vec<&str> = why.split("; ").collect();
        assert_eq!(said.len(), 2, "{why}");
        assert!(
            why.contains(name) && why.contains(&tunnel.to_string()),
            "{why}"
        );
        assert!(uplink.away());
    }

    /// What a name gave runs out while another is waited for. It is not asked for
    /// again: the dial that waits has asked for every name at the start.
    #[tokio::test(start_paused = true)]
    async fn hub_with_many_names_is_held_lost_no_later() {
        use crate::link::tests::lookup_runs;
        let (_silent, tunnel) = listener().await;
        let (missing, new) = ("many-missing.local:1", "many-new.local:1");
        // Asked for again, this one would resolve, and be one more to dial.
        let (_other, again) = listener().await;
        let kept = format!("localhost:{}", again.port());
        let mut uplink = away_with(missing, tunnel).await;
        uplink.link.routes.extend([new.to_owned(), kept.clone()]);
        lookup_runs(&kept, 0, None).await;
        tokio::time::advance(Duration::from_secs(29)).await;
        lookup_runs(missing, 3000, None).await;
        lookup_runs(new, 2000, None).await;
        let started = tokio::time::Instant::now();
        let why = uplink.connect(None, true).await.unwrap_err();
        assert!(!why.contains(&again.to_string()), "{why}");
        assert_eq!(started.elapsed(), Duration::from_secs(7), "{why}");
        assert_eq!(why.split("; ").count(), 4, "{why}");
    }

    /// A hub at `listener` that takes one connection and answers its hello.
    async fn answers_hello(
        listener: tokio::net::TcpListener,
        signer: ritornel_engine::Signer,
        id: ritornel_contract::ServerId,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use ritornel_contract::{Frame, Request, RequestId, Response};
        use tokio_tungstenite::tungstenite::Message;

        let (core, _scratch) = crate::testing::core();
        let session = core.open_session(crate::session::SessionGrant::OWNER);
        let request = Request {
            id: RequestId::Number(1),
            method: "server.hello".to_owned(),
            params: Some(serde_json::json!({
                "name": "desk", "kind": "satellite", "version": "1",
                "contractVersion": ritornel_contract::CONTRACT_VERSION,
                "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
            })),
        };
        let greeting = core.dispatch(&session.unwrap(), Frame::Request(request));
        let Some(Frame::Response(greeting)) = greeting else {
            panic!("a request gets a response");
        };
        let mut descriptor = greeting.outcome.unwrap();
        descriptor["serverId"] = serde_json::json!(id);
        descriptor["role"] = serde_json::json!("hub");

        let acceptor = crate::tls::acceptor(std::sync::Arc::new(signer)).unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(tls).await.unwrap();
        while let Some(Ok(message)) = socket.next().await {
            let Ok(Frame::Request(request)) = Frame::decode(message.to_text().unwrap_or("")) else {
                continue;
            };
            let reply = Frame::Response(Response {
                id: Some(request.id),
                outcome: Ok(descriptor.clone()),
            });
            let _ = socket.send(Message::Text(reply.encode().into())).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn quick_way_connects_while_a_name_is_looked_up() {
        let (hub, tunnel) = listener().await;
        let name = "never-back.local:4747";
        let mut uplink = away_with(name, tunnel).await;
        let signer = ritornel_engine::Signer::from_seed([2; 32]);
        uplink.link.hub_public_key = signer.public_key();
        // A handshake takes real time. The lookup goes on far beyond it.
        tokio::time::resume();
        crate::link::tests::lookup_runs(name, 3_600_000, None).await;
        let connected = tokio::select! {
            () = answers_hello(hub, signer, uplink.link.hub.into()) => panic!("the satellite left"),
            connected = uplink.connect(None, true) => connected,
            // sleep: a backstop, for a connection that never comes.
            () = tokio::time::sleep(Duration::from_secs(60)) => panic!("it waited for the name"),
        };
        connected.unwrap();
        assert_eq!(uplink.route(), Some(tunnel));
    }

    /// The hub has one session left. The quick dial has it, and waits for the hub's
    /// hello when the name is given up and the other dial comes to the same address.
    #[tokio::test(start_paused = true)]
    async fn address_is_not_dialled_again_while_it_may_still_answer() {
        let (hub, tunnel) = listener().await;
        let (relay, seen) = listener().await;
        let name = "gone-while-dialling.local:4747";
        let mut uplink = away_with(name, seen).await;
        let signer = ritornel_engine::Signer::from_seed([2; 32]);
        uplink.link.hub_public_key = signer.public_key();
        // A handshake takes real time.
        tokio::time::resume();
        crate::link::tests::lookup_runs(name, 200, None).await;
        let dials = std::sync::atomic::AtomicUsize::new(0);
        let relayed = async {
            let (mut satellite, _) = relay.accept().await.unwrap();
            dials.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut to_hub = tokio::net::TcpStream::connect(tunnel).await.unwrap();
            let refuses = async {
                loop {
                    // Closed at once: there is no session for it.
                    drop(relay.accept().await.unwrap());
                    dials.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            };
            let carries = async {
                // sleep: a hub that is slow to answer, until well after the name was given up.
                tokio::time::sleep(Duration::from_millis(600)).await;
                tokio::io::copy_bidirectional(&mut satellite, &mut to_hub).await
            };
            tokio::select! { () = refuses => {}, _ = carries => {} }
        };
        let id = uplink.link.hub.into();
        let connected = tokio::select! {
            connected = uplink.connect(None, true) => connected,
            () = relayed => panic!("the satellite left"),
            () = answers_hello(hub, signer, id) => panic!("the satellite left"),
        };
        connected.unwrap();
        assert_eq!(dials.into_inner(), 1);
        assert_eq!(uplink.route(), Some(seen));
        assert!(!uplink.away());
    }

    #[tokio::test(start_paused = true)]
    async fn address_with_another_key_is_sent_nothing() {
        let (other, tunnel) = listener().await;
        let (hub, home) = listener().await;
        let name = "beside-a-stranger.local:4747";
        let uplink = away_with(name, tunnel).await;
        // A handshake takes real time.
        tokio::time::resume();
        crate::link::tests::lookup_runs(name, 800, Some(home)).await;
        let stranger = std::sync::Arc::new(ritornel_engine::Signer::from_seed([7; 32]));
        let acceptor = crate::tls::acceptor(stranger).unwrap();
        let handshakes = std::sync::atomic::AtomicUsize::new(0);
        let answers = async {
            loop {
                let (tcp, _) = other.accept().await.unwrap();
                handshakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // The satellite ends each, before there is anything to read.
                assert!(acceptor.accept(tcp).await.is_err());
            }
        };
        let dialled = async {
            // The hub's is, closed at once so that the dial ends.
            drop(hub.accept().await.unwrap());
            std::future::pending::<()>().await;
        };
        let why = tokio::select! {
            () = answers => unreachable!(),
            () = dialled => unreachable!(),
            result = uplink.connect(None, true) => result.unwrap_err(),
        };
        assert_eq!(handshakes.into_inner(), 2, "{why}");
        assert!(why.contains(&home.to_string()), "{why}");
        assert_eq!(
            why.matches("another server answered there").count(),
            1,
            "{why}"
        );
    }

    #[tokio::test]
    async fn nothing_is_kept_through_a_link_that_is_over() {
        let uplink = uplink();
        assert_eq!(uplink.while_linked(|| 1), Some(1));
        uplink.end();
        assert!(uplink.ended() && uplink.stopped());
        assert_eq!(uplink.while_linked(|| 1), None);
    }

    #[test]
    fn presence_backoff_resets_only_after_an_accepted_session() {
        let mut backoff = super::PresenceBackoff::new();
        assert_eq!(backoff.delay(false), Duration::from_millis(250));
        assert_eq!(backoff.delay(false), Duration::from_millis(500));
        assert_eq!(backoff.delay(false), Duration::from_secs(1));
        assert_eq!(backoff.delay(false), Duration::from_secs(2));
        assert_eq!(backoff.delay(false), Duration::from_secs(4));
        assert_eq!(backoff.delay(false), Duration::from_secs(5));
        assert_eq!(backoff.delay(false), Duration::from_secs(5));
        // Only an accepted session resets back to the minimum wait.
        assert_eq!(backoff.delay(true), Duration::from_millis(250));
        assert_eq!(backoff.delay(false), Duration::from_millis(500));
    }
}

#[cfg(test)]
mod report_tests {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use ritornel_client::Client;
    use serde_json::{Value, json};

    use super::{ReportEnd, send_player_events_tracked};
    use crate::testing::{core, with_player};

    /// A newer hub's refusal of a player report, in a code this build does
    /// not know, that may pass later ends the report as `unavailable` does:
    /// the presence backs off and registers again.
    #[tokio::test]
    async fn newer_hub_refusal_that_may_pass_ends_report_as_refused() {
        let (core, _scratch) = core();
        with_player(&core);
        let (out, mut requests) = tokio::sync::mpsc::channel(1);
        let (replies, incoming) = tokio::sync::mpsc::channel(1);
        let client = Client::over_memory(out, incoming);
        let hub = async {
            let frame: Value = serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
            let data = json!({"code": "overloaded_later", "retryable": true, "details": {}});
            let error = json!({"code": -32000, "message": "later", "data": data});
            let refusal = json!({"jsonrpc": "2.0", "id": frame["id"], "error": error});
            replies.send(refusal.to_string()).await.unwrap();
            std::future::pending::<()>().await;
        };
        let accepted = AtomicBool::new(false);
        let ended = tokio::select! {
            () = hub => unreachable!("the hub never stops answering"),
            ended = send_player_events_tracked(&core, &client, Duration::from_secs(60), &accepted)
                => ended,
        };
        assert_eq!(ended, Ok(ReportEnd::Refused));
    }
}

#[cfg(test)]
mod relay_tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use ritornel_client::Client;
    use ritornel_contract::{EVENT_METHOD, Frame, Id, Notification};
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use super::{Cut, relay};
    use crate::session::SessionGrant;

    fn server_event_frame(revision: u64) -> String {
        Frame::Notification(Notification {
            method: EVENT_METHOD.to_owned(),
            params: Some(json!({
                "topic": "servers",
                "server": {
                    "serverId": "server_00000000000070008000000000000001",
                    "name": "Hub",
                    "role": "hub",
                    "isThisServer": true,
                    "reachable": true,
                    "sinceAtMs": null,
                    "contractVersion": 14,
                    "minContractVersion": 14,
                    "capabilities": [],
                    "revision": revision,
                }
            })),
        })
        .encode()
    }

    /// A volume waits on a connection that has died. Its session may have let go of that
    /// by the time it fails, as its relay does, or a client that leaves. Whether the hub
    /// is gone goes by whether it has answered on another since, and not by that.
    #[tokio::test(start_paused = true)]
    async fn call_that_fails_holds_the_hub_lost_unless_it_answered_on_another_connection_since() {
        let (core, _scratch) = crate::testing::core();
        for (is_found_again, is_let_go) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let uplink = super::wait_tests::uplink();
            uplink.answered_for_test(super::wait_tests::hub_info());
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            let (to_hub, mut from_client) = mpsc::channel(8);
            let (_to_client, from_hub) = mpsc::channel(8);
            let client = Arc::new(Client::over_memory(to_hub, from_hub));
            super::lock(&uplink.sessions).insert(session.id(), client);
            let called = uplink.forward_async(&session, "playback.set", Some(json!({})));
            let meanwhile = async {
                from_client.recv().await.unwrap();
                if is_found_again {
                    let address = ([127, 0, 0, 1], 1).into();
                    uplink.seed_media_route_for_test("hub", address, super::wait_tests::hub_info());
                }
                if is_let_go {
                    uplink.forget(session.id());
                }
            };
            let (called, ()) = tokio::join!(called, meanwhile);
            called.unwrap_err();
            assert_eq!(uplink.away(), !is_found_again, "let go: {is_let_go}");
        }
    }

    async fn lagged_upstream() -> (
        Arc<Client>,
        ritornel_client::EventReceiver,
        mpsc::Sender<String>,
    ) {
        let (to_hub, _from_client) = mpsc::channel::<String>(16);
        let (to_client, from_hub) = mpsc::channel::<String>(2048);
        let mut client = Client::over_memory(to_hub, from_hub);
        let events = client.take_events();
        // Overrun the client's 1024-event ring buffer before relay starts reading.
        for revision in 1..=1100 {
            to_client.send(server_event_frame(revision)).await.unwrap();
        }
        // Wait until the client's background reader has drained the channel into the ring.
        while to_client.capacity() < to_client.max_capacity() {
            tokio::task::yield_now().await;
        }
        (Arc::new(client), events, to_client)
    }

    #[tokio::test]
    async fn lag_closes_downstream_session_and_ends_event_wait() {
        let (core, _scratch) = crate::testing::core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let (upstream, events, _keep_hub_open) = lagged_upstream().await;
        let sessions = Arc::new(Mutex::new(HashMap::from([(
            session.id(),
            Arc::clone(&upstream),
        )])));
        let cut = Arc::new(Cut::default());

        let waiter = tokio::spawn({
            let session = Arc::clone(&session);
            async move { session.next().await }
        });
        relay(
            events,
            Id::from_bytes([1; 16]),
            Arc::downgrade(&session),
            Arc::downgrade(&upstream),
            Arc::clone(&sessions),
            cut,
        )
        .await;

        assert!(session.is_closed());
        let next = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("downstream waiter unblocked")
            .unwrap();
        assert!(next.is_none());
        assert!(!sessions.lock().unwrap().contains_key(&session.id()));
    }

    #[tokio::test]
    async fn lag_closes_downstream_session_after_upstream_replacement() {
        let (core, _scratch) = crate::testing::core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let (old_upstream, events, _keep_old_open) = lagged_upstream().await;
        let (to_hub, _from_client) = mpsc::channel::<String>(16);
        let (_to_client, from_hub) = mpsc::channel::<String>(16);
        let replacement = Arc::new(Client::over_memory(to_hub, from_hub));
        // Simulate a concurrent forwarded RPC replacing the active upstream before lag is handled.
        let sessions = Arc::new(Mutex::new(HashMap::from([(
            session.id(),
            Arc::clone(&replacement),
        )])));
        let cut = Arc::new(Cut::default());

        relay(
            events,
            Id::from_bytes([1; 16]),
            Arc::downgrade(&session),
            Arc::downgrade(&old_upstream),
            Arc::clone(&sessions),
            cut,
        )
        .await;

        assert!(session.is_closed());
        let held = sessions
            .lock()
            .unwrap()
            .get(&session.id())
            .cloned()
            .unwrap();
        assert!(Arc::ptr_eq(&held, &replacement));
    }

    /// Subscribing and unsubscribing a session's topics of the hub's own
    /// player leaves `playerId` out, as the contract asks, rather than
    /// sending it as `null`.
    #[tokio::test]
    async fn hub_topics_leave_player_id_out() {
        use ritornel_contract::{Response, Topic};

        use crate::session::Session;

        let (to_hub, mut from_client) = mpsc::channel::<String>(8);
        let (to_client, from_hub) = mpsc::channel::<String>(8);
        let (asked, heard) = std::sync::mpsc::channel();
        tokio::spawn(async move {
            while let Some(raw) = from_client.recv().await {
                let Ok(Frame::Request(request)) = Frame::decode(&raw) else {
                    continue;
                };
                asked.send((request.method, request.params)).unwrap();
                let reply = Frame::Response(Response {
                    id: Some(request.id),
                    outcome: Ok(json!({ "topics": [] })),
                });
                to_client.send(reply.encode()).await.unwrap();
            }
        });
        let uplink = super::wait_tests::uplink();
        let session = Arc::new(Session::new(1, SessionGrant::OWNER));
        session.subscribe(&[Topic::Library]);
        let client = Arc::new(Client::over_memory(to_hub, from_hub));
        super::lock(&uplink.sessions).insert(session.id(), client);

        uplink.subscribe_async(&session, None).await;
        uplink
            .unsubscribe_async(&session, None, &[Topic::Library])
            .await;

        for method in ["events.subscribe", "events.unsubscribe"] {
            let (sent, params) = heard.recv_timeout(Duration::from_secs(60)).unwrap();
            assert_eq!(sent, method);
            let params = params.unwrap();
            assert_eq!(params["topics"], json!(["library"]));
            assert!(params.get("playerId").is_none(), "{method} sent {params}");
        }
    }

    /// A hub that knows no topic `weather`, by what it answers and by what it refuses.
    /// Hands on what it is asked, and sends a library event once it is
    /// subscribed to.
    async fn hub_without_weather() -> (Client, std::sync::mpsc::Receiver<(String, Value)>) {
        use ritornel_contract::{ErrorCode, Response, RpcError};

        let hello = json!({
            "name": "desk", "kind": "satellite", "version": "1",
            "contractVersion": ritornel_contract::CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        });
        let (core, scratch) = crate::testing::core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let request = ritornel_contract::Request {
            id: ritornel_contract::RequestId::Number(1),
            method: "server.hello".to_owned(),
            params: Some(hello.clone()),
        };
        let Some(Frame::Response(greeting)) = core.dispatch(&session, Frame::Request(request))
        else {
            panic!("a request gets a response");
        };
        let descriptor = greeting.outcome.unwrap();

        let (to_hub, mut from_client) = mpsc::channel::<String>(8);
        let (to_client, from_hub) = mpsc::channel::<String>(8);
        let (asked, heard) = std::sync::mpsc::channel();
        tokio::spawn(async move {
            let _scratch = scratch;
            while let Some(raw) = from_client.recv().await {
                let Ok(Frame::Request(request)) = Frame::decode(&raw) else {
                    continue;
                };
                let params = request.params.unwrap_or_default();
                let topics = params["topics"].as_array().cloned().unwrap_or_default();
                let outcome = if request.method == "server.hello" {
                    Ok(descriptor.clone())
                } else if topics.contains(&json!("weather")) {
                    Err(RpcError::new(ErrorCode::Invalid, "unknown topic"))
                } else {
                    Ok(json!({ "topics": topics }))
                };
                let follows = request.method == "events.subscribe" && outcome.is_ok();
                let _ = asked.send((request.method, params));
                let reply = Frame::Response(Response {
                    id: Some(request.id),
                    outcome,
                });
                to_client.send(reply.encode()).await.unwrap();
                if follows && topics.contains(&json!("library")) {
                    let event = Frame::Notification(Notification {
                        method: EVENT_METHOD.to_owned(),
                        params: Some(json!({"topic": "library", "libraryRevision": 4,
                            "catalogRevision": 4, "changed": ["stats"]})),
                    });
                    to_client.send(event.encode()).await.unwrap();
                }
            }
        });
        let client = Client::over_memory(to_hub, from_hub);
        client
            .hello(&serde_json::from_value(hello).unwrap())
            .await
            .unwrap();
        assert_eq!(heard.recv().unwrap().0, "server.hello");
        (client, heard)
    }

    /// A hub refuses a call for a topic that it does not know, and every other
    /// topic with it.
    #[tokio::test]
    async fn hub_is_not_asked_for_a_topic_it_does_not_know() {
        use ritornel_contract::Topic;

        let (mut client, heard) = hub_without_weather().await;
        let events = client.take_events();
        let client = Arc::new(client);
        let uplink = super::wait_tests::uplink();
        let session = Arc::new(crate::session::Session::new(1, SessionGrant::OWNER));
        // As a later contract may add.
        let weather = Topic::parse("weather");
        let topics = [
            Topic::Library,
            Topic::Jobs,
            Topic::Players,
            Topic::Devices,
            weather.clone(),
        ];
        session.subscribe(&topics);
        super::lock(&uplink.sessions).insert(session.id(), Arc::clone(&client));
        tokio::spawn(relay(
            events,
            uplink.link.hub,
            Arc::downgrade(&session),
            Arc::downgrade(&client),
            Arc::clone(&uplink.sessions),
            Arc::clone(&uplink.cut),
        ));

        uplink.subscribe_async(&session, None).await;
        let known = json!(["library", "jobs", "players", "devices"]);
        let sorted = |topics: &serde_json::Value| {
            let mut topics: Vec<String> = serde_json::from_value(topics.clone()).unwrap();
            topics.sort();
            topics
        };
        let (method, params) = heard.recv().unwrap();
        assert_eq!(method, "events.subscribe");
        assert_eq!(sorted(&params["topics"]), sorted(&known));
        let event = tokio::time::timeout(Duration::from_secs(60), session.next());
        let event = event.await.expect("the hub's event arrives").unwrap();
        assert!(event.encode().contains("\"library\""), "{event:?}");

        // Alone, it is not worth a call.
        uplink
            .unsubscribe_async(&session, None, std::slice::from_ref(&weather))
            .await;
        uplink.unsubscribe_async(&session, None, &topics).await;
        let (method, params) = heard.recv().unwrap();
        assert_eq!(method, "events.unsubscribe");
        assert_eq!(sorted(&params["topics"]), sorted(&known));
        // The session is subscribed on the next connection, which may be to a
        // newer hub.
        assert!(session.subscriptions()[&None].contains(&weather));
    }

    #[tokio::test]
    async fn forward_and_call_async_run_on_current_thread_runtime() {
        use ritornel_contract::{Response, Topic};

        use crate::session::Session;

        let (to_session_hub, mut from_session_client) = mpsc::channel::<String>(8);
        let (to_session_client, from_session_hub) = mpsc::channel::<String>(8);
        let (to_own_hub, mut from_own_client) = mpsc::channel::<String>(8);
        let (to_own_client, from_own_hub) = mpsc::channel::<String>(8);

        let session_hub = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(raw) = from_session_client.recv().await {
                let Ok(Frame::Request(request)) = Frame::decode(&raw) else {
                    continue;
                };
                seen.push(request.method.clone());
                let outcome = match request.method.as_str() {
                    "library.stats" => Ok(json!({ "tracks": 42 })),
                    "events.subscribe" | "events.unsubscribe" => Ok(json!({ "topics": [] })),
                    other => panic!("unexpected session hub method {other}"),
                };
                let reply = Frame::Response(Response {
                    id: Some(request.id),
                    outcome,
                });
                to_session_client.send(reply.encode()).await.unwrap();
            }
            seen
        });
        let own_hub = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(raw) = from_own_client.recv().await {
                let Ok(Frame::Request(request)) = Frame::decode(&raw) else {
                    continue;
                };
                seen.push(request.method.clone());
                let reply = Frame::Response(Response {
                    id: Some(request.id),
                    outcome: Ok(json!({ "players": [] })),
                });
                to_own_client.send(reply.encode()).await.unwrap();
            }
            seen
        });

        let uplink = super::wait_tests::uplink();
        let session = Arc::new(Session::new(7, SessionGrant::OWNER));
        session.subscribe(&[Topic::Library]);
        super::lock(&uplink.sessions).insert(
            session.id(),
            Arc::new(Client::over_memory(to_session_hub, from_session_hub)),
        );
        *super::lock(&uplink.own) = Some(Arc::new(Client::over_memory(to_own_hub, from_own_hub)));

        // Calling `runtime.block_on` inside this current-thread Tokio test
        // would panic; every method here must complete natively async.
        let stats = uplink
            .forward_async(&session, "library.stats", Some(json!({})))
            .await
            .unwrap();
        assert_eq!(stats["tracks"], 42);

        let players = uplink.call_async("players.list", json!({})).await.unwrap();
        assert_eq!(players["players"], json!([]));

        uplink.cut.mark(&session);
        let restored = uplink.restore_async().await;
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id(), session.id());
        uplink
            .unsubscribe_async(&session, None, &[Topic::Library])
            .await;

        super::lock(&uplink.sessions).clear();
        *super::lock(&uplink.own) = None;
        assert_eq!(
            session_hub.await.unwrap(),
            vec!["library.stats", "events.subscribe", "events.unsubscribe"]
        );
        assert_eq!(own_hub.await.unwrap(), vec!["players.list"]);
    }

    #[tokio::test]
    async fn new_connection_is_told_what_is_on_screen_and_nothing_else() {
        use ritornel_contract::Response;

        use crate::session::Session;

        let (to_hub, mut from_client) = mpsc::channel::<String>(8);
        let (to_client, from_hub) = mpsc::channel::<String>(8);
        let hub = tokio::spawn(async move {
            let mut heard = Vec::new();
            while let Some(raw) = from_client.recv().await {
                let Ok(Frame::Request(request)) = Frame::decode(&raw) else {
                    continue;
                };
                heard.push((request.method, request.params));
                let reply = Frame::Response(Response {
                    id: Some(request.id),
                    outcome: Ok(json!({})),
                });
                to_client.send(reply.encode()).await.unwrap();
            }
            heard
        });
        let uplink = super::wait_tests::uplink();
        let client = Arc::new(Client::over_memory(to_hub, from_hub));
        let session = Session::new(7, SessionGrant::OWNER);
        uplink.repeat_focus(&session, &client).await;
        let shown = ritornel_contract::LibrarySubject::Artist {
            id: ritornel_contract::Id::from_bytes([1; 16]).into(),
        };
        session.note_focus(Some(shown));
        uplink.repeat_focus(&session, &client).await;
        session.note_focus(None);
        uplink.repeat_focus(&session, &client).await;
        drop(client);
        let said = json!({ "subject": shown });
        assert_eq!(hub.await.unwrap(), [("focus".to_owned(), Some(said))]);
    }

    /// Its client may follow nothing, and make no call for as long as the page is open.
    #[test]
    fn session_with_a_focus_alone_is_connected_again() {
        let cut = super::Cut::default();
        let session = Arc::new(crate::session::Session::new(7, SessionGrant::OWNER));
        cut.mark(&session);
        assert!(super::lock(&cut.sessions).is_empty());
        session.note_focus(Some(ritornel_contract::LibrarySubject::Artist {
            id: ritornel_contract::Id::from_bytes([1; 16]).into(),
        }));
        cut.mark(&session);
        assert_eq!(super::lock(&cut.sessions).len(), 1);
    }

    #[tokio::test]
    async fn restore_returns_only_sessions_whose_resubscribe_succeeded() {
        use ritornel_contract::{Response, Topic};

        use crate::session::Session;

        let (ok_to_hub, mut ok_from_client) = mpsc::channel::<String>(8);
        let (ok_to_client, ok_from_hub) = mpsc::channel::<String>(8);
        let ok_hub = tokio::spawn(async move {
            while let Some(raw) = ok_from_client.recv().await {
                let Ok(Frame::Request(request)) = Frame::decode(&raw) else {
                    continue;
                };
                let reply = Frame::Response(Response {
                    id: Some(request.id),
                    outcome: Ok(json!({ "topics": ["jobs"] })),
                });
                ok_to_client.send(reply.encode()).await.unwrap();
            }
        });

        let (drop_to_hub, mut drop_from_client) = mpsc::channel::<String>(8);
        let (drop_to_client, drop_from_hub) = mpsc::channel::<String>(8);
        let drop_hub = tokio::spawn(async move {
            if let Some(_raw) = drop_from_client.recv().await {
                drop(drop_to_client);
            }
        });

        let uplink = super::wait_tests::uplink();
        let ok_session = Arc::new(Session::new(11, SessionGrant::OWNER));
        ok_session.subscribe(&[Topic::Jobs, Topic::Servers]);
        let drop_session = Arc::new(Session::new(12, SessionGrant::OWNER));
        drop_session.subscribe(&[Topic::Jobs, Topic::Servers]);

        {
            let mut sessions = super::lock(&uplink.sessions);
            sessions.insert(
                ok_session.id(),
                Arc::new(Client::over_memory(ok_to_hub, ok_from_hub)),
            );
            sessions.insert(
                drop_session.id(),
                Arc::new(Client::over_memory(drop_to_hub, drop_from_hub)),
            );
        }
        uplink.cut.mark(&ok_session);
        uplink.cut.mark(&drop_session);

        let restored = uplink.restore_async().await;
        let ids: Vec<u64> = restored.iter().map(|s| s.id()).collect();
        assert_eq!(ids, vec![ok_session.id()]);
        assert!(
            super::lock(&uplink.cut.sessions).contains_key(&drop_session.id()),
            "failed resubscribe must stay queued for retry"
        );
        assert!(
            !super::lock(&uplink.cut.sessions).contains_key(&ok_session.id()),
            "restored session must be cleared from cut"
        );

        super::lock(&uplink.sessions).clear();
        ok_hub.await.unwrap();
        drop_hub.await.unwrap();
    }

    #[cfg(feature = "media-session")]
    #[tokio::test]
    async fn subscribe_media_topics_rejects_refused_rpc_on_open_session() {
        use ritornel_contract::{ErrorCode, Response, RpcError};

        async fn run_case(refuse_first: bool, refuse_second: bool) -> bool {
            let (to_hub, mut from_client) = mpsc::channel::<String>(8);
            let (to_client, from_hub) = mpsc::channel::<String>(8);
            let client = Client::over_memory(to_hub, from_hub);
            let hub = tokio::spawn(async move {
                for refuse in [refuse_first, refuse_second] {
                    let Some(raw) = from_client.recv().await else {
                        break;
                    };
                    let Frame::Request(req) = Frame::decode(&raw).unwrap() else {
                        panic!("expected request frame");
                    };
                    let outcome = if refuse {
                        Err(RpcError::new(ErrorCode::Forbidden, "refused"))
                    } else {
                        Ok(json!({ "topics": [] }))
                    };
                    let reply = Frame::Response(Response {
                        id: Some(req.id),
                        outcome,
                    });
                    to_client.send(reply.encode()).await.unwrap();
                }
            });
            let uplink = super::wait_tests::uplink();
            let ok = uplink
                .subscribe_media_topics(&client, Id::from_bytes([7; 16]))
                .await;
            drop(client);
            hub.await.unwrap();
            ok
        }

        assert!(!run_case(true, false).await);
        assert!(!run_case(false, true).await);
        assert!(run_case(false, false).await);

        // A follower socket closing before subscribe replies must return false
        // without marking an otherwise healthy hub away.
        let (to_hub, from_client) = mpsc::channel::<String>(1);
        let (_to_client, from_hub) = mpsc::channel::<String>(1);
        drop(from_client);
        let client = Client::over_memory(to_hub, from_hub);
        let uplink = super::wait_tests::uplink();
        let _ = uplink.answered(None, None);
        assert!(!uplink.away());
        assert!(
            !uplink
                .subscribe_media_topics(&client, Id::from_bytes([7; 16]))
                .await
        );
        assert!(!uplink.away());
    }

    #[cfg(feature = "media-session")]
    #[tokio::test]
    async fn call_on_transport_error_does_not_mark_hub_away() {
        let (to_hub, from_client) = mpsc::channel::<String>(1);
        let (_to_client, from_hub) = mpsc::channel::<String>(1);
        drop(from_client);
        let client = Client::over_memory(to_hub, from_hub);
        let uplink = Arc::new(super::wait_tests::uplink());
        let _ = uplink.answered(None, None);
        assert!(!uplink.away());

        let u = Arc::clone(&uplink);
        let err =
            tokio::task::spawn_blocking(move || u.call_on(&client, "playback.get", json!({})))
                .await
                .unwrap()
                .unwrap_err();
        assert_eq!(err.kind(), ritornel_contract::ErrorCode::Unavailable);
        assert!(!uplink.away());
    }

    #[tokio::test]
    async fn detached_diagnostic_releases_in_flight_guard_before_backpressured_respond() {
        use ritornel_contract::methods::{Method, OpsRuntime};
        use ritornel_contract::{Request, RequestId, Response};

        let (core, _scratch) = crate::testing::core();
        let (to_hub, _from_client) = mpsc::channel::<String>(1);
        to_hub.try_send("full".to_owned()).unwrap();
        let (_to_client, from_hub) = mpsc::channel::<String>(1);
        let client = Arc::new(Client::over_memory(to_hub, from_hub));

        // Fill the client's bounded outbound queue so `client.respond` blocks
        // on backpressure while `_from_client` stays unread.
        let mut backpressured = false;
        for id in 0..256 {
            let reply = Response {
                id: Some(RequestId::Number(id)),
                outcome: Ok(json!({})),
            };
            if tokio::time::timeout(Duration::from_millis(25), client.respond(reply))
                .await
                .is_err()
            {
                backpressured = true;
                break;
            }
        }
        assert!(backpressured, "client outbound queue must be backpressured");

        let (req_tx, req_rx) = mpsc::channel(4);
        let calls = tokio::spawn({
            let core = Arc::clone(&core);
            let client = Arc::clone(&client);
            async move {
                super::answer_player_calls(&core, &client, req_rx).await;
            }
        });
        req_tx
            .send(Request {
                id: RequestId::Number(999),
                method: OpsRuntime::NAME.to_owned(),
                params: None,
            })
            .await
            .unwrap();
        drop(req_tx);
        calls.await.unwrap();

        // The diagnostic work releases its in-flight guard and `Arc<Core>`
        // before awaiting the backpressured `client.respond`.
        tokio::time::timeout(Duration::from_secs(5), core.wait_in_flight())
            .await
            .expect("backpressured hub response must not hold in-flight guard");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&core) > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "detached diagnostic kept Arc<Core> across backpressured respond"
            );
            tokio::task::yield_now().await;
        }
        assert_eq!(
            Arc::strong_count(&client),
            2,
            "detached diagnostic should still be blocked in backpressured respond"
        );

        // Shutdown cancels the blocked response send cleanly.
        core.begin_shutdown();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&client) > 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "shutdown did not cancel backpressured diagnostic response"
            );
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn detached_diagnostic_registers_in_flight_before_spawn_returns() {
        use ritornel_contract::methods::{Method, OpsRuntime};
        use ritornel_contract::{Request, RequestId};

        let (core, _scratch) = crate::testing::core();
        let (to_hub, mut from_client) = mpsc::channel::<String>(8);
        let (_to_client, from_hub) = mpsc::channel::<String>(8);
        let client = Arc::new(Client::over_memory(to_hub, from_hub));

        let (req_tx, req_rx) = mpsc::channel(4);
        req_tx
            .try_send(Request {
                id: RequestId::Number(1),
                method: OpsRuntime::NAME.to_owned(),
                params: None,
            })
            .unwrap();
        drop(req_tx);

        // Hold `core.stores` on a helper thread so the blocking `ops.runtime`
        // call cannot finish before `wait_in_flight()` is polled (even under
        // CPU load), without holding an RwLock guard across `.await`.
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn({
            let core = Arc::clone(&core);
            move || {
                let _stall = core.stall();
                locked_tx.send(()).unwrap();
                let _ = release_rx.recv();
            }
        });
        locked_rx.recv().unwrap();

        // On a current-thread runtime, `answer_player_calls` dequeues the
        // diagnostic, starts `run_in_flight` and spawns its task, sees the
        // closed channel, and returns in a single poll. The in-flight guard
        // must already be registered so `wait_in_flight()` cannot observe zero.
        super::answer_player_calls(&core, &client, req_rx).await;
        tokio::select! {
            biased;
            () = core.wait_in_flight() => {
                drop(release_tx);
                let _ = holder.join();
                panic!("wait_in_flight observed zero before spawned diagnostic ran");
            }
            () = std::future::ready(()) => {}
        }

        drop(release_tx);
        holder.join().unwrap();

        tokio::time::timeout(Duration::from_secs(5), core.wait_in_flight())
            .await
            .expect("spawned diagnostic finishes and releases in-flight guard");
        let raw = tokio::time::timeout(Duration::from_secs(5), from_client.recv())
            .await
            .expect("diagnostic response sent")
            .expect("outbound frame present");
        assert!(matches!(Frame::decode(&raw).unwrap(), Frame::Response(_)));
    }

    async fn start_satellite_with_null_player(
        run_byte: u8,
    ) -> (Arc<crate::dispatch::Core>, crate::testing::Scratch) {
        use ritornel_contract::Id;
        use ritornel_engine::{OsEntropy, SystemClock};
        use ritornel_playback::{
            CHECKPOINT_EVERY_MS, CLOSE_OUTPUT_AFTER_MS, LocalAudioBackend, Output, Player,
            PlayerSetup, SystemTimekeeper,
        };

        let (core, scratch) = crate::testing::core();
        let core_init = Arc::clone(&core);
        tokio::task::spawn_blocking(move || {
            let player = core_init
                .with_stores(|stores| {
                    let setup = PlayerSetup {
                        server_id: core_init.server_id(),
                        player_id: core_init.server_id(),
                        device: None,
                        platform: None,
                        run: Id::from_bytes([run_byte; 16]),
                        clock: Arc::new(SystemClock),
                        timekeeper: Arc::new(SystemTimekeeper),
                        entropy: Arc::new(OsEntropy),
                        checkpoint_every_ms: CHECKPOINT_EVERY_MS,
                        close_output_after_ms: CLOSE_OUTPUT_AFTER_MS,
                    };
                    Player::restore(
                        setup,
                        Box::new(LocalAudioBackend::new(Output::Null { speed: 1 })),
                        stores.server(),
                        None,
                    )
                })
                .unwrap()
                .unwrap()
                .0;
            core_init.set_player(player);
        })
        .await
        .unwrap();
        assert!(core.player_updates().borrow().is_some());
        (core, scratch)
    }

    fn spawn_test_presence_loop(
        core: &Arc<crate::dispatch::Core>,
        uplink: &Arc<super::Uplink>,
        hello_tx: mpsc::Sender<ritornel_contract::PresenceHello>,
        ping_tx: Option<mpsc::Sender<()>>,
        closed_tx: Option<mpsc::Sender<()>>,
    ) -> tokio::task::JoinHandle<()> {
        use ritornel_contract::{Frame, Response};

        let core = Arc::clone(core);
        let uplink = Arc::clone(uplink);
        let uplink_conn = Arc::clone(&uplink);
        tokio::spawn(async move {
            super::presence_loop(
                &core,
                &uplink,
                super::PresenceBackoff::fixed(Duration::from_secs(300)),
                move |hello| {
                    let hello_tx = hello_tx.clone();
                    let ping_tx = ping_tx.clone();
                    let closed_tx = closed_tx.clone();
                    let uplink = Arc::clone(&uplink_conn);
                    async move {
                        let first = hello.has_player;
                        let _ = hello_tx.send(hello).await;
                        if !first {
                            uplink.end();
                            return Err("test complete".to_owned());
                        }
                        let (to_hub, mut from_client) = mpsc::channel::<String>(16);
                        let (to_client, from_hub) = mpsc::channel::<String>(16);
                        let (req_tx, req_rx) = mpsc::channel(4);
                        tokio::spawn(async move {
                            let _keep_req = req_tx;
                            while let Some(raw) = from_client.recv().await {
                                if let Ok(Frame::Request(req)) = Frame::decode(&raw)
                                    && matches!(req.method.as_str(), "link.ping" | "link.event")
                                {
                                    let method = req.method;
                                    let reply = Frame::Response(Response {
                                        id: Some(req.id),
                                        outcome: Ok(json!({})),
                                    });
                                    let _ = to_client.send(reply.encode()).await;
                                    if method == "link.ping"
                                        && let Some(ping_tx) = &ping_tx
                                    {
                                        let _ = ping_tx.send(()).await;
                                    }
                                }
                            }
                            if let Some(closed_tx) = closed_tx {
                                let _ = closed_tx.send(()).await;
                            }
                        });
                        Ok((Client::over_memory(to_hub, from_hub), req_rx))
                    }
                },
            )
            .await;
        })
    }

    #[tokio::test]
    async fn connected_satellite_clears_disposed_player_without_backoff() {
        let (core, _scratch) = start_satellite_with_null_player(0xbb).await;
        let uplink = Arc::new(super::wait_tests::uplink());
        uplink.answered_for_test(super::HubInfo {
            contract_version: ritornel_contract::CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            capabilities: Vec::new(),
            permissions: Vec::new(),
            image_sizes: Vec::new(),
        });

        let (hello_tx, mut hello_rx) = mpsc::channel(4);
        let (ping_tx, mut ping_rx) = mpsc::channel(4);
        let loop_task = spawn_test_presence_loop(&core, &uplink, hello_tx, Some(ping_tx), None);

        let first = tokio::time::timeout(Duration::from_secs(60), hello_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.has_player && first.player.is_some());
        tokio::time::timeout(Duration::from_secs(60), ping_rx.recv())
            .await
            .unwrap()
            .unwrap();

        // Poison OpenCancel and trigger live disposal on the already-connected satellite.
        let core_poison = Arc::clone(&core);
        tokio::task::spawn_blocking(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                core_poison.poison_open_for_test();
            }));
            core_poison.dispose_local_for_test();
            assert!(
                core_poison.player_updates().borrow().is_none(),
                "disposal must clear local player summary"
            );
        })
        .await
        .unwrap();

        // Reconnect must happen promptly without waiting for the 300s backoff
        // and advertise `has_player: false`.
        let second = tokio::time::timeout(Duration::from_secs(60), hello_rx.recv())
            .await
            .expect("satellite presence must reconnect promptly without backoff")
            .unwrap();
        assert!(!second.has_player && second.player.is_none());
        tokio::time::timeout(Duration::from_secs(60), loop_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn poisoned_player_feed_keeps_uplink_reachable_until_disposal() {
        let (core, _scratch) = start_satellite_with_null_player(0xbc).await;
        // Stop and join the player actor first so its background poll cannot
        // auto-dispose the poisoned slot before `dispose_local_for_test()` runs.
        if let Some(handle) = core.stop_local_actor_for_test() {
            let _ = handle.await;
        }
        let core_poison = Arc::clone(&core);
        tokio::task::spawn_blocking(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _held = core_poison.hold_player();
                panic!("poison player mutex before disposal");
            }));
        })
        .await
        .unwrap();
        assert!(core.player_updates().borrow().is_some());

        let uplink = Arc::new(super::wait_tests::uplink());
        let media_addr = std::net::SocketAddr::from(([127, 0, 0, 1], 48_000));
        uplink.seed_media_route_for_test(
            "lan",
            media_addr,
            super::HubInfo {
                contract_version: ritornel_contract::CONTRACT_VERSION,
                min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
                capabilities: Vec::new(),
                permissions: Vec::new(),
                image_sizes: Vec::new(),
            },
        );
        let emptied_before = uplink.media_pool_emptied_for_test();
        assert_eq!(uplink.route(), Some(media_addr));

        let (hello_tx, mut hello_rx) = mpsc::channel(4);
        let (closed_tx, mut closed_rx) = mpsc::channel(4);
        let loop_task = spawn_test_presence_loop(&core, &uplink, hello_tx, None, Some(closed_tx));

        let first = tokio::time::timeout(Duration::from_secs(60), hello_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(first.has_player && first.player.is_some());
        tokio::time::timeout(Duration::from_secs(60), closed_rx.recv())
            .await
            .expect("poisoned player_feed must close report without stalling")
            .unwrap();

        // While own.player is poisoned and before disposal, the hub stays
        // reachable and the seeded media route / pool remain intact.
        assert_eq!(uplink.route(), Some(media_addr));
        assert_eq!(uplink.media_pool_emptied_for_test(), emptied_before);
        assert_eq!(uplink.status().answers, Some(true));
        assert_eq!(uplink.status().problem, None);
        assert!(uplink.snapshot().1.is_some());

        let core_dispose = Arc::clone(&core);
        tokio::task::spawn_blocking(move || core_dispose.dispose_local_for_test())
            .await
            .unwrap();

        let second = tokio::time::timeout(Duration::from_secs(60), hello_rx.recv())
            .await
            .expect("disposal clearing updates must wake presence immediately")
            .unwrap();
        assert!(!second.has_player && second.player.is_none());
        tokio::time::timeout(Duration::from_secs(60), loop_task)
            .await
            .unwrap()
            .unwrap();
    }
}
