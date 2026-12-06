//! A connection to one server: typed calls, and the events it sends.

use std::collections::HashMap;
use std::fmt;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::task::Poll;
use std::time::Duration;

use crate::Stream;
use ritornel_contract::methods::{
    EventsSubscribe, EventsUnsubscribe, Method, ServerHello, TracksList,
};
use ritornel_contract::{
    Capability, ContractRange, Descriptor, EVENT_METHOD, Event, Frame, HelloParams, Id, ListParams,
    Page, Request, RequestId, Response, Section, Subscriptions, Topic, TopicsParams,
};
use serde_json::Value;
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::coop;

use crate::error::transport;
use crate::transport::{Incoming, Lost, Transport};
use crate::{Credential, Error};

/// All items and optional sections collected across paginated list calls
/// within a single consistent revision snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholeList<T> {
    /// Collected items in list order.
    pub items: Vec<T>,
    /// Section jump indices from the first page when requested.
    pub sections: Vec<Section>,
    /// Projected catalog revision shared by every page in this snapshot.
    pub catalog_revision: u64,
    /// Durable library revision shared by every page in this snapshot.
    pub library_revision: u64,
}

/// Bounded capacity of the outbound call queue before callers feel backpressure.
const CALL_QUEUE_CAPACITY: usize = 64;

/// Bounded capacity of prioritized `player_busy` refusals sent when the
/// incoming peer-request queue is full, independent of `CALL_QUEUE_CAPACITY`.
/// If this queue is also full, excess refusals are dropped so the reader never
/// stalls and the caller waits out its own timeout.
const BUSY_REPLY_CAPACITY: usize = 16;

/// Bounded capacity of the inbound event ring buffer before older unread events
/// are evicted and [`EventError::Lagged`] is surfaced.
const EVENT_QUEUE_CAPACITY: usize = 1024;

/// Default per-call RPC timeout applied when callers do not override it.
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a WebSocket may stay quiet before the client sends a Ping.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// How long the client waits for a matching Pong or other inbound traffic after
/// sending a Ping before closing the connection.
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a connection that ends is given to say so, or to hand over what
/// had already come.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// Non-fatal error surfaced on a [`Client`]'s event stream.
///
/// After [`Lagged`](Self::Lagged), subsequent reads continue with the newest
/// buffered events and callers should re-read snapshots to catch up. After
/// [`MalformedFrame`](Self::MalformedFrame), subsequent reads continue with
/// later frames (or yield `None` if the frame broke the connection's framing).
/// When the connection closes, the stream yields `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventError {
    /// The consumer fell behind the bounded event buffer and `dropped` older
    /// events were evicted.
    Lagged {
        /// Number of events evicted since the previous read.
        dropped: u64,
    },
    /// The server sent a malformed frame or event payload.
    MalformedFrame {
        /// Why the frame could not be decoded.
        reason: String,
    },
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lagged { dropped } => {
                write!(f, "event buffer lagged ({dropped} events dropped)")
            }
            Self::MalformedFrame { reason } => {
                write!(f, "the server sent a malformed event frame: {reason}")
            }
        }
    }
}

impl std::error::Error for EventError {}

type EventItem = Result<Event, String>;

/// Bounded receiver for server-pushed [`Event`]s taken from a [`Client`] via
/// [`Client::take_events`].
#[derive(Debug)]
pub struct EventReceiver(broadcast::Receiver<EventItem>);

impl EventReceiver {
    fn closed() -> Self {
        Self(broadcast::channel(1).1)
    }

    /// Waits for the next event or event-stream error. Returns `None` once the
    /// connection has closed and every buffered event has been read.
    pub async fn recv(&mut self) -> Option<Result<Event, EventError>> {
        match self.0.recv().await {
            Ok(Ok(event)) => Some(Ok(event)),
            Ok(Err(reason)) => Some(Err(EventError::MalformedFrame { reason })),
            Err(broadcast::error::RecvError::Lagged(dropped)) => {
                Some(Err(EventError::Lagged { dropped }))
            }
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }

    /// Reads the next buffered event or error without waiting, or `None` if
    /// nothing is ready right now.
    pub fn try_recv(&mut self) -> Option<Result<Event, EventError>> {
        match self.0.try_recv() {
            Ok(Ok(event)) => Some(Ok(event)),
            Ok(Err(reason)) => Some(Err(EventError::MalformedFrame { reason })),
            Err(broadcast::error::TryRecvError::Lagged(dropped)) => {
                Some(Err(EventError::Lagged { dropped }))
            }
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                None
            }
        }
    }
}

/// A full handler queue refuses just that call. The reader must still be able
/// to deliver responses and events while the handler waits on another RPC.
struct PeerRequests {
    queue: mpsc::Sender<Request>,
    replies: mpsc::Sender<String>,
}

impl PeerRequests {
    fn deliver(&self, request: Request) -> Result<(), Lost> {
        match self.queue.try_send(request) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(Lost::Transport("the request handler closed".into()))
            }
            Err(mpsc::error::TrySendError::Full(request)) => {
                let error = ritornel_contract::RpcError::new(
                    ritornel_contract::ErrorCode::Unavailable,
                    "the player is busy",
                )
                .with_detail("reason", "player_busy");
                let reply = Response {
                    id: Some(request.id),
                    outcome: Err(error),
                };
                match self.replies.try_send(Frame::Response(reply).encode()) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => Ok(()),
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        Err(Lost::Transport("the connection closed".into()))
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ResponseHook {
    None,
    Hello(ContractRange),
    Subscribe,
}

#[derive(Debug)]
struct PendingAnswer {
    sender: oneshot::Sender<Result<Value, Error>>,
    hook: ResponseHook,
}

#[derive(Debug, Default)]
struct Waiting {
    next: i64,
    closed: bool,
    answers: HashMap<i64, PendingAnswer>,
}

fn lock(waiting: &Mutex<Waiting>) -> MutexGuard<'_, Waiting> {
    waiting.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Dropping the calling future releases its reply slot even if the server never answers.
struct Pending<'a> {
    waiting: &'a Weak<Mutex<Waiting>>,
    id: Option<i64>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id
            && let Some(waiting) = self.waiting.upgrade()
        {
            lock(&waiting).answers.remove(&id);
        }
    }
}

#[derive(Debug)]
struct Outbound {
    id: Option<i64>,
    text: String,
}

/// A connection to one server.
///
/// Calls may be made from several tasks at once: each gets the response
/// that carries its own ID. Events are read from the same value, in the
/// order the server sent them, and an event the server sent before a
/// response is there to be read once that response has arrived.
///
/// Dropping it closes the connection.
#[derive(Debug)]
pub struct Client {
    error_observer: OnceLock<fn(&str, &Error)>,
    descriptor: Arc<RwLock<Option<Descriptor>>>,
    calls: mpsc::Sender<Outbound>,
    call_timeout: Option<Duration>,
    // The connection task owns pending senders. Its runtime may stop while callers live elsewhere.
    waiting: Weak<Mutex<Waiting>>,
    // A stalled writer cannot observe the call queue closing.
    _close_on_drop: oneshot::Sender<()>,
    events: EventReceiver,
    requests: Option<mpsc::Receiver<Request>>,
}

impl Client {
    /// Default per-call RPC timeout applied when callers do not override it.
    pub const DEFAULT_CALL_TIMEOUT: Duration = DEFAULT_CALL_TIMEOUT;
    /// Opens the socket of the server at `endpoint` and presents the
    /// credential. The first call must then be [`hello`](Self::hello).
    ///
    /// It must be called on a Tokio runtime, and the connection runs on
    /// that runtime.
    pub async fn connect(endpoint: SocketAddr, credential: &Credential) -> Result<Self, Error> {
        Ok(Self::start(
            Transport::connect(endpoint, credential).await?,
            None,
        ))
    }

    /// As [`connect`](Self::connect), over a connection that is already
    /// made to `endpoint`, such as a TLS session the caller has checked.
    /// Nothing has been sent on it yet, and the credential is the first
    /// thing that is.
    pub async fn connect_over(
        stream: impl Stream,
        endpoint: SocketAddr,
        credential: &Credential,
    ) -> Result<Self, Error> {
        Ok(Self::start(
            Transport::upgrade(stream, endpoint, credential).await?,
            None,
        ))
    }

    /// Joins the client to a server in the same process through a pair of
    /// channels: where the client sends frames, as text, and where it
    /// receives them. Embedded clients and tests use the same encoded frames
    /// as a client connected over a socket.
    ///
    /// It must be called on a Tokio runtime.
    pub fn over_memory(outgoing: mpsc::Sender<String>, incoming: mpsc::Receiver<String>) -> Self {
        Self::start(Transport::Memory { outgoing, incoming }, None)
    }

    /// Opens a satellite presence connection to a verified hub. Incoming calls
    /// wait on a bounded queue independent of responses to outgoing calls.
    pub async fn connect_peer(
        endpoint: SocketAddr,
        credential: &Credential,
    ) -> Result<Self, Error> {
        Self::connect_peer_over(crate::http::connect(endpoint).await?, endpoint, credential).await
    }

    /// As [`connect_peer`](Self::connect_peer), over a connection that is
    /// already made to `endpoint`. Nothing has been sent on it yet.
    pub async fn connect_peer_over(
        stream: impl Stream,
        endpoint: SocketAddr,
        credential: &Credential,
    ) -> Result<Self, Error> {
        let (send, receive) = mpsc::channel(16);
        let mut client = Self::start(
            Transport::upgrade(stream, endpoint, credential).await?,
            Some(send),
        );
        client.requests = Some(receive);
        Ok(client)
    }

    /// Overrides the default per-call RPC timeout for calls on this client
    /// (`None` disables the default timeout).
    pub fn with_call_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// Takes the hub's requests from a presence connection.
    pub fn take_requests(&mut self) -> Option<mpsc::Receiver<Request>> {
        self.requests.take()
    }

    /// Sends a response on the same connection as its request, waiting for
    /// outbound queue space and failing only if the connection has closed.
    pub async fn respond(&self, response: Response) -> Result<(), Error> {
        self.calls
            .send(Outbound {
                id: None,
                text: Frame::Response(response).encode(),
            })
            .await
            .map_err(|_| transport("the connection closed"))
    }

    fn start(transport: Transport, requests: Option<mpsc::Sender<Request>>) -> Self {
        let (calls, queued) = mpsc::channel(CALL_QUEUE_CAPACITY);
        let (events_tx, events_rx) = broadcast::channel(EVENT_QUEUE_CAPACITY);
        let waiting = Arc::new(Mutex::new(Waiting::default()));
        let descriptor = Arc::new(RwLock::new(None));
        let (lifetime, dropped) = oneshot::channel();
        tokio::spawn(run(
            transport,
            queued,
            events_tx,
            requests,
            waiting.clone(),
            Arc::clone(&descriptor),
            dropped,
        ));
        Self {
            error_observer: OnceLock::new(),
            descriptor,
            calls,
            call_timeout: Some(DEFAULT_CALL_TIMEOUT),
            waiting: Arc::downgrade(&waiting),
            _close_on_drop: lifetime,
            events: EventReceiver(events_rx),
            requests: None,
        }
    }

    /// Installs this session's observer for failed calls. The first observer is
    /// kept for the session. It runs after the reply, outside the pending-call lock.
    pub fn observe_call_errors(&self, observer: fn(&str, &Error)) {
        self.error_observer.get_or_init(|| observer);
    }

    fn observed<T>(&self, method: &str, result: Result<T, Error>) -> Result<T, Error> {
        result.inspect_err(|error| {
            if let Some(observer) = self.error_observer.get() {
                observer(method, error);
            }
        })
    }

    /// Calls a method by name with params of any shape, and returns its
    /// result as JSON. The typed methods are built on it. It is also how a
    /// program calls a method this crate has no type for.
    pub async fn call_raw(&self, method: &str, params: Value) -> Result<Value, Error> {
        self.observed(
            method,
            self.request(method, params, self.call_timeout).await,
        )
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, Error> {
        let send_and_wait = async {
            let permit = self
                .calls
                .reserve()
                .await
                .map_err(|_| transport("the connection closed"))?;
            let hook = match method {
                ServerHello::NAME => {
                    let version = params
                        .get("contractVersion")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(ContractRange::CURRENT.version);
                    let min = params
                        .get("minContractVersion")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(ContractRange::CURRENT.min);
                    ResponseHook::Hello(ContractRange::new(version, min))
                }
                EventsSubscribe::NAME => ResponseHook::Subscribe,
                _ => ResponseHook::None,
            };
            let (answer, answered) = oneshot::channel();
            let id = {
                let shared = self
                    .waiting
                    .upgrade()
                    .ok_or_else(|| transport("the connection closed"))?;
                let mut waiting = lock(&shared);
                if waiting.closed {
                    return Err(transport("the connection closed"));
                }
                waiting.next += 1;
                let id = waiting.next;
                waiting.answers.insert(
                    id,
                    PendingAnswer {
                        sender: answer,
                        hook,
                    },
                );
                id
            };
            let mut pending = Pending {
                waiting: &self.waiting,
                id: Some(id),
            };
            let frame = Frame::Request(Request {
                id: RequestId::Number(id),
                method: method.to_owned(),
                params: Some(params),
            });
            permit.send(Outbound {
                id: Some(id),
                text: frame.encode(),
            });
            let reply = answered
                .await
                .map_err(|_| transport("the connection closed"))?;
            pending.id = None;
            reply
        };
        match timeout {
            Some(limit) => tokio::time::timeout(limit, send_and_wait)
                .await
                .map_err(|_| Error::Timeout {
                    method: method.to_owned(),
                    timeout: limit,
                })?,
            None => send_and_wait.await,
        }
    }

    /// Calls a method of the contract, with the params and the result the
    /// method table gives it.
    pub async fn call<M: Method>(&self, params: &M::Params) -> Result<M::Result, Error> {
        self.call_with_timeout::<M>(params, self.call_timeout).await
    }

    /// As [`call`](Self::call), overriding this client's default RPC timeout
    /// for this call (`None` disables the timeout).
    pub async fn call_with_timeout<M: Method>(
        &self,
        params: &M::Params,
        timeout: Option<Duration>,
    ) -> Result<M::Result, Error> {
        let result = async {
            let params = serde_json::to_value(params)
                .map_err(|error| Error::Protocol(format!("the params of {}: {error}", M::NAME)))?;
            let result = self.request(M::NAME, params, timeout).await?;
            serde_json::from_value(result)
                .map_err(|error| Error::Protocol(format!("the result of {}: {error}", M::NAME)))
        }
        .await;
        self.observed(M::NAME, result)
    }

    /// Reads all pages of a paginated list RPC within a single consistent
    /// snapshot (`catalogRevision`, plus `libraryRevision` for track lists or
    /// queries reading mutable plays/ratings), retrying up to three times on
    /// concurrent writes.
    pub async fn read_all_pages<M, T>(&self, base: &ListParams) -> Result<WholeList<T>, Error>
    where
        M: Method<Params = ListParams, Result = Page<T>>,
    {
        const MAX_ATTEMPTS: usize = 3;
        let page_size = base.limit.unwrap_or(500);
        let mut pinned = base.clone();
        if pinned.as_of_ms.is_none()
            && pinned
                .filter
                .as_ref()
                .is_some_and(|filter| filter.predicate.reads_relative_time())
        {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
            pinned.as_of_ms = Some(now_ms);
        }
        let check_library_rev = M::NAME == TracksList::NAME || pinned.reads_mutable_state();
        for _ in 0..MAX_ATTEMPTS {
            let first = self
                .call::<M>(&ListParams {
                    offset: 0,
                    limit: Some(page_size),
                    ..pinned.clone()
                })
                .await?;
            let catalog_revision = first.catalog_revision;
            let library_revision = first.library_revision;
            let total = first.total;
            let sections = first.sections.unwrap_or_default();
            let mut items = first.items;
            if items.is_empty() && total > 0 {
                return Err(Error::Protocol("incomplete list page".into()));
            }
            let mut drifted = false;
            while (items.len() as u64) < total {
                let page = self
                    .call::<M>(&ListParams {
                        offset: items.len() as u64,
                        limit: Some(page_size),
                        include_sections: None,
                        ..pinned.clone()
                    })
                    .await?;
                if page.catalog_revision != catalog_revision
                    || (check_library_rev && page.library_revision != library_revision)
                {
                    drifted = true;
                    break;
                }
                if page.items.is_empty() {
                    return Err(Error::Protocol("incomplete list page".into()));
                }
                items.extend(page.items);
            }
            if !drifted {
                return Ok(WholeList {
                    items,
                    sections,
                    catalog_revision,
                    library_revision,
                });
            }
        }
        Err(Error::Protocol("catalog changed while reading list".into()))
    }

    /// `server.hello`: says who this program is, checks symmetric contract
    /// compatibility against the server's reply, stores the negotiated
    /// descriptor on this client in wire order, and returns it. It is the
    /// first call on a connection.
    pub async fn hello(&self, hello: &HelloParams) -> Result<Descriptor, Error> {
        self.call::<ServerHello>(hello).await
    }

    /// The descriptor returned by the most recent successful [`hello`](Self::hello).
    pub fn descriptor(&self) -> Option<Descriptor> {
        self.descriptor
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether this session's negotiated server (and hub, for forwarded calls
    /// through a satellite) can serve method `M`. Returns `false` before
    /// [`hello`](Self::hello) succeeds.
    pub fn can<M: Method>(&self) -> bool {
        self.descriptor
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(Descriptor::can::<M>)
    }

    /// Whether this session's negotiated server (and hub, for hub-served
    /// capabilities on a satellite) supports `capability`. Returns `false`
    /// before [`hello`](Self::hello) succeeds.
    pub fn can_feature(&self, capability: Capability) -> bool {
        self.descriptor
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|descriptor| descriptor.can_feature(capability))
    }

    /// `events.subscribe`: asks to be sent events on these topics, and
    /// returns every topic the session then has.
    pub async fn subscribe(&self, topics: &[Topic]) -> Result<Subscriptions, Error> {
        self.call::<EventsSubscribe>(&TopicsParams {
            player_id: None,
            topics: topics.to_vec(),
        })
        .await
    }

    /// `events.subscribe` for a specific player's per-player topics
    /// (`Playback`, `Progress`, `Queue`), returning every topic then active for
    /// that player.
    pub async fn subscribe_player(
        &self,
        player: Id,
        topics: &[Topic],
    ) -> Result<Subscriptions, Error> {
        self.call::<EventsSubscribe>(&TopicsParams {
            player_id: Some(player.into()),
            topics: topics.to_vec(),
        })
        .await
    }

    /// `events.unsubscribe`: asks for no more events on these topics, and
    /// returns every topic the session then has. No event on them follows
    /// the response.
    pub async fn unsubscribe(&self, topics: &[Topic]) -> Result<Subscriptions, Error> {
        self.call::<EventsUnsubscribe>(&TopicsParams {
            player_id: None,
            topics: topics.to_vec(),
        })
        .await
    }

    /// `events.unsubscribe` for a specific player, returning the topics still
    /// active for that player. No event for them follows the response.
    pub async fn unsubscribe_player(
        &self,
        player: Id,
        topics: &[Topic],
    ) -> Result<Subscriptions, Error> {
        self.call::<EventsUnsubscribe>(&TopicsParams {
            player_id: Some(player.into()),
            topics: topics.to_vec(),
        })
        .await
    }

    /// The next event or event-stream error, waiting until there is one. `None`
    /// once the connection has closed and every buffered event has been read.
    ///
    /// There is no replay: after a lost connection a client connects,
    /// subscribes and reads everything again.
    pub async fn next_event(&mut self) -> Option<Result<Event, EventError>> {
        self.events.recv().await
    }

    /// The next buffered event or error without waiting, or `None` if nothing
    /// is ready right now.
    pub fn try_next_event(&mut self) -> Option<Result<Event, EventError>> {
        self.events.try_recv()
    }

    /// Takes the bounded event receiver, for a program that reads events on a
    /// task of their own while the client is shared for calls (calls take
    /// `&self`, and reading an event takes `&mut self`). Events arrive in the
    /// order the server sent them, and the stream ends when the connection
    /// closes. After this, [`next_event`](Self::next_event) returns `None`.
    pub fn take_events(&mut self) -> EventReceiver {
        std::mem::replace(&mut self.events, EventReceiver::closed())
    }
}

enum ReadEnd {
    Clean,
    Lost(Lost),
}

enum EventDecode {
    Event(Event),
    UnknownTopic,
    Malformed(String),
}

/// Decodes an `event` notification payload, passing over unknown future topics
/// while surfacing malformed payloads on missing or known topics.
fn decode_event(params: Option<Value>) -> EventDecode {
    let Some(params) = params else {
        return EventDecode::Malformed("event notification is missing params".to_owned());
    };
    let Some(topic) = params.get("topic").and_then(Value::as_str) else {
        return EventDecode::Malformed(
            "event notification params must be an object with a string topic".to_owned(),
        );
    };
    let Some(known) = Topic::ALL.iter().find(|known| known.as_str() == topic) else {
        return EventDecode::UnknownTopic;
    };
    match serde_json::from_value::<Event>(params) {
        Ok(event) => EventDecode::Event(event),
        Err(error) => {
            EventDecode::Malformed(format!("malformed {:?} event: {error}", known.as_str()))
        }
    }
}

/// Owns the transport: sends each call, drives WebSocket ping/pong liveness,
/// and hands each frame that arrives to whoever it is for. It ends when the
/// client is dropped or the connection is lost.
async fn run(
    connection: Transport,
    mut calls: mpsc::Receiver<Outbound>,
    events: broadcast::Sender<EventItem>,
    requests: Option<mpsc::Sender<Request>>,
    waiting: Arc<Mutex<Waiting>>,
    descriptor: Arc<RwLock<Option<Descriptor>>>,
    dropped: oneshot::Receiver<()>,
) {
    let supports_ping = connection.supports_ping();
    let (mut writer, mut reader) = connection.split();
    let (requests, mut busy_rx) = match requests {
        Some(queue) => {
            let (replies, busy_rx) = mpsc::channel::<String>(BUSY_REPLY_CAPACITY);
            (Some(PeerRequests { queue, replies }), Some(busy_rx))
        }
        None => (None, None),
    };
    let ping = Notify::new();
    let (last_seen_tx, mut last_seen_rx) = watch::channel(tokio::time::Instant::now());

    let (lost, graceful_close) = {
        let write = async {
            loop {
                tokio::select! {
                    biased;
                    () = ping.notified() => writer.ping().await?,
                    Some(reply) = async {
                        match busy_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => std::future::pending().await,
                        }
                    } => writer.send(reply).await?,
                    outbound = calls.recv() => match outbound {
                        Some(outbound) => {
                            if let Some(id) = outbound.id
                                && !lock(&waiting).answers.contains_key(&id)
                            {
                                continue;
                            }
                            writer.send(outbound.text).await?;
                        }
                        None => return Ok::<(), Lost>(()),
                    },
                }
            }
        };

        let read = async {
            while let Some(incoming) = reader.receive().await {
                let text = match incoming {
                    Ok(Incoming::Text(text)) => {
                        last_seen_tx.send_replace(tokio::time::Instant::now());
                        text
                    }
                    Ok(Incoming::Alive) => {
                        last_seen_tx.send_replace(tokio::time::Instant::now());
                        continue;
                    }
                    Err(lost) => return ReadEnd::Lost(lost),
                };
                let frame = match Frame::decode(&text) {
                    Ok(frame) => frame,
                    Err(_) => {
                        return ReadEnd::Lost(Lost::Protocol(
                            "the server sent something that is not a frame".to_owned(),
                        ));
                    }
                };
                match frame {
                    Frame::Response(Response {
                        id: Some(RequestId::Number(id)),
                        outcome,
                    }) => {
                        let pending = lock(&waiting).answers.remove(&id);
                        if let Some(pending) = pending {
                            let delivered = match (pending.hook, outcome) {
                                (ResponseHook::Hello(client_range), Ok(value)) => {
                                    match serde_json::from_value::<Descriptor>(value.clone()) {
                                        Ok(desc) => {
                                            let server_range = ContractRange::new(
                                                desc.server.contract_version,
                                                desc.server.min_contract_version,
                                            );
                                            if !client_range.overlaps(server_range) {
                                                Err(Error::ContractVersion {
                                                    server: desc.server.contract_version,
                                                    server_min: desc.server.min_contract_version,
                                                })
                                            } else {
                                                let mut held = descriptor
                                                    .write()
                                                    .unwrap_or_else(PoisonError::into_inner);
                                                let stale = held.as_ref().is_some_and(|current| {
                                                    current.server.server_id
                                                        == desc.server.server_id
                                                        && current.server.revision
                                                            > desc.server.revision
                                                });
                                                if !stale {
                                                    *held = Some(desc);
                                                }
                                                Ok(value)
                                            }
                                        }
                                        Err(_) => Ok(value),
                                    }
                                }
                                (ResponseHook::Subscribe, Ok(value)) => {
                                    if let Ok(subscribed) =
                                        serde_json::from_value::<Subscriptions>(value.clone())
                                        && let Some(snapshot) = subscribed.server
                                        && let Some(desc) = descriptor
                                            .write()
                                            .unwrap_or_else(PoisonError::into_inner)
                                            .as_mut()
                                    {
                                        desc.apply_servers_event(&snapshot);
                                    }
                                    Ok(value)
                                }
                                (_, outcome) => outcome.map_err(Error::Call),
                            };
                            let _ = pending.sender.send(delivered);
                        }
                    }
                    Frame::Response(Response { id: None, .. }) => {
                        return ReadEnd::Lost(Lost::Protocol(
                            "the server answered without a request ID".to_owned(),
                        ));
                    }
                    Frame::Request(request) => {
                        if let Some(requests) = &requests
                            && let Err(lost) = requests.deliver(request)
                        {
                            return ReadEnd::Lost(lost);
                        }
                    }
                    Frame::Notification(note) if note.method == EVENT_METHOD => {
                        match decode_event(note.params) {
                            EventDecode::Event(event) => {
                                if let Event::Servers(ref servers) = event
                                    && let Some(desc) = descriptor
                                        .write()
                                        .unwrap_or_else(PoisonError::into_inner)
                                        .as_mut()
                                {
                                    desc.apply_servers_event(servers);
                                }
                                let _ = events.send(Ok(event));
                            }
                            EventDecode::UnknownTopic => {}
                            EventDecode::Malformed(reason) => {
                                let _ = events.send(Err(reason));
                            }
                        }
                    }
                    _ => {}
                }
            }
            ReadEnd::Clean
        };

        let heartbeat = async {
            if !supports_ping {
                return std::future::pending::<Lost>().await;
            }
            let idle = tokio::time::sleep(HEARTBEAT_INTERVAL);
            tokio::pin!(idle);
            loop {
                let seen = *last_seen_rx.borrow_and_update();
                let deadline = seen + HEARTBEAT_INTERVAL;
                if tokio::time::Instant::now() < deadline {
                    idle.as_mut().reset(deadline);
                    (&mut idle).await;
                    continue;
                }
                ping.notify_one();
                idle.as_mut()
                    .reset(tokio::time::Instant::now() + HEARTBEAT_TIMEOUT);
                loop {
                    if *last_seen_rx.borrow_and_update() != seen {
                        break;
                    }
                    tokio::select! {
                        biased;
                        changed = last_seen_rx.changed() => {
                            if changed.is_err() {
                                return std::future::pending().await;
                            }
                        }
                        () = &mut idle => {
                            return Lost::Transport("the server did not answer ping".to_owned());
                        }
                    }
                }
            }
        };

        let mut read = pin!(read);
        tokio::select! {
            result = write => match result {
                // A call that cannot be sent takes nothing from what the server
                // sent before the connection was lost: whatever has come is read.
                Err(lost) => {
                    let effective = match tokio::time::timeout(CLOSE_WAIT, read_out(read.as_mut()))
                        .await
                        .ok()
                        .flatten()
                    {
                        Some(ReadEnd::Lost(read_lost)) => read_lost,
                        Some(ReadEnd::Clean) | None => lost,
                    };
                    (Some(effective), false)
                }
                Ok(()) => (None, true),
            },
            end = &mut read => match end {
                ReadEnd::Clean => (Some(Lost::Transport("the connection closed".into())), true),
                ReadEnd::Lost(lost) => (Some(lost), false),
            },
            lost = heartbeat => (Some(lost), false),
            _ = dropped => (None, true),
        }
    };

    if let Some(Lost::Protocol(ref why)) = lost {
        let _ = events.send(Err(why.clone()));
    }
    calls.close();
    drop(events);
    {
        let mut waiting = lock(&waiting);
        waiting.closed = true;
        for (_, pending) in waiting.answers.drain() {
            if let Some(ref lost) = lost {
                let _ = pending.sender.send(Err(lost.clone().into()));
            }
        }
    }
    if graceful_close {
        let _ = tokio::time::timeout(CLOSE_WAIT, writer.close()).await;
    }
}

/// Goes on with `read` until nothing more has come, and says how it ended if
/// it did. A task is made to give way after so much in one turn: one that was,
/// with more there to read, goes on in its next.
async fn read_out(mut read: Pin<&mut impl Future<Output = ReadEnd>>) -> Option<ReadEnd> {
    loop {
        let turn = poll_fn(|cx| {
            Poll::Ready(match read.as_mut().poll(cx) {
                Poll::Ready(end) => ControlFlow::Break(Some(end)),
                Poll::Pending if coop::has_budget_remaining() => ControlFlow::Break(None),
                Poll::Pending => ControlFlow::Continue(()),
            })
        });
        if let ControlFlow::Break(ended) = turn.await {
            return ended;
        }
        tokio::task::yield_now().await;
    }
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use ritornel_contract::ServerId;
    use ritornel_contract::methods::{JobsList, LibraryStats, ServerStatus, ServersList};
    use ritornel_contract::{ClientKind, ErrorCode, Id, NoParams, RpcError};
    use serde_json::json;
    use tokio::sync::mpsc::{Receiver, Sender};

    use super::*;

    #[test]
    fn a_full_peer_queue_refuses_just_the_new_call() {
        let (queue, mut requests) = mpsc::channel(1);
        let (replies, mut sent) = mpsc::channel(4);
        let peer = PeerRequests { queue, replies };
        let request = |id| Request {
            id: RequestId::Number(id),
            method: "playback.get".into(),
            params: None,
        };
        assert!(peer.deliver(request(1)).is_ok());
        assert!(peer.deliver(request(2)).is_ok());
        let Frame::Response(reply) = Frame::decode(&sent.try_recv().unwrap()).unwrap() else {
            panic!("expected a refusal for the second call");
        };
        assert_eq!(reply.id, Some(RequestId::Number(2)));
        let error = reply.outcome.unwrap_err();
        assert_eq!(error.kind(), ErrorCode::Unavailable);
        assert_eq!(error.data.details["reason"], "player_busy");
        assert_eq!(requests.try_recv().unwrap(), request(1));
        assert!(peer.deliver(request(3)).is_ok());
        assert_eq!(requests.try_recv().unwrap(), request(3));
    }

    /// A client, and the two ends a server would hold.
    fn pair() -> (Client, Receiver<String>, Sender<String>) {
        let (outgoing, from_client) = mpsc::channel(8);
        let (to_client, incoming) = mpsc::channel(8);
        (
            Client::over_memory(outgoing, incoming),
            from_client,
            to_client,
        )
    }

    /// The next request the client sent: its ID, method and params.
    async fn sent(from_client: &mut Receiver<String>) -> (i64, String, Value) {
        let Frame::Request(request) = Frame::decode(&from_client.recv().await.unwrap()).unwrap()
        else {
            panic!("the client sends requests");
        };
        let RequestId::Number(id) = request.id else {
            panic!("the client numbers its requests");
        };
        (id, request.method, request.params.unwrap())
    }

    fn result(id: i64, result: Value) -> String {
        Frame::Response(Response {
            id: Some(RequestId::Number(id)),
            outcome: Ok(result),
        })
        .encode()
    }

    fn server_event(revision: u64) -> String {
        json!({ "jsonrpc": "2.0", "method": "event", "params": {
            "topic": "servers",
            "server": {
                "serverId": ServerId::from(Id::from_bytes([0x11; 16])),
                "name": "desk",
                "role": "unassigned",
                "isThisServer": true,
                "reachable": true,
                "revision": revision,
            },
        }})
        .to_string()
    }

    #[tokio::test]
    async fn a_typed_call_sends_the_tables_name_and_params_and_reads_its_result() {
        let (client, mut from_client, to_client) = pair();
        assert!(!client.can::<LibraryStats>());
        let version = ritornel_contract::CONTRACT_VERSION;
        let floor = ritornel_contract::MIN_CONTRACT_VERSION;
        let call = tokio::spawn(async move {
            let hello = HelloParams {
                presence: None,
                name: "test".to_owned(),
                kind: ClientKind::Cli,
                version: "1.2.3".to_owned(),
                contract_version: version,
                min_contract_version: floor,
            };
            (client.hello(&hello).await, client)
        });

        let (id, method, params) = sent(&mut from_client).await;
        assert_eq!(method, "server.hello");
        assert_eq!(
            params,
            json!({
                "name": "test",
                "kind": "cli",
                "version": "1.2.3",
                "contractVersion": version,
                "minContractVersion": floor,
            })
        );
        let descriptor = json!({
            "serverId": "server_11111111111111111111111111111111",
            "name": "desk",
            "role": "hub",
            "contractVersion": version,
            "minContractVersion": floor,
            "capabilities": ["playback"],
            "limits": { "maxMessageBytes": 1024 },
            "permissions": ["library:read"],
            "tokenRole": "guest",
        });
        to_client.send(result(id, descriptor)).await.unwrap();
        let (answer, client) = call.await.unwrap();
        assert_eq!(answer.unwrap().server.name, "desk");
        assert!(client.can::<LibraryStats>());
        assert!(!client.can::<ServerStatus>());
        assert!(client.can_feature(Capability::Playback));
        assert!(!client.can_feature(Capability::Devices));
    }

    #[tokio::test]
    async fn hello_rejects_an_incompatible_server_floor_and_accepts_an_overlapping_range() {
        let version = ritornel_contract::CONTRACT_VERSION;
        let floor = ritornel_contract::MIN_CONTRACT_VERSION;

        // Server is one version ahead but still supports our floor: compatible.
        let (client, mut from_client, to_client) = pair();
        let call = tokio::spawn(async move {
            let hello = HelloParams {
                presence: None,
                name: "test".to_owned(),
                kind: ClientKind::Cli,
                version: "1.2.3".to_owned(),
                contract_version: version,
                min_contract_version: floor,
            };
            (client.hello(&hello).await, client)
        });
        let (id, _, _) = sent(&mut from_client).await;
        to_client
            .send(result(
                id,
                json!({
                    "serverId": "server_11111111111111111111111111111111",
                    "name": "desk",
                    "role": "hub",
                    "contractVersion": version + 1,
                    "minContractVersion": floor,
                    "capabilities": [],
                    "limits": { "maxMessageBytes": 1024 },
                    "permissions": ["library:read"],
                }),
            ))
            .await
            .unwrap();
        let (answer, client) = call.await.unwrap();
        assert!(answer.is_ok(), "{answer:?}");
        assert!(client.can::<LibraryStats>());

        // Server raised its floor past our version: rejected, descriptor stays unset.
        let (client, mut from_client, to_client) = pair();
        let call = tokio::spawn(async move {
            let hello = HelloParams {
                presence: None,
                name: "test".to_owned(),
                kind: ClientKind::Cli,
                version: "1.2.3".to_owned(),
                contract_version: version,
                min_contract_version: floor,
            };
            (client.hello(&hello).await, client)
        });
        let (id, _, _) = sent(&mut from_client).await;
        to_client
            .send(result(
                id,
                json!({
                    "serverId": "server_11111111111111111111111111111111",
                    "name": "desk",
                    "role": "hub",
                    "contractVersion": version + 2,
                    "minContractVersion": version + 1,
                    "capabilities": [],
                    "limits": { "maxMessageBytes": 1024 },
                    "permissions": ["library:read"],
                }),
            ))
            .await
            .unwrap();
        let (answer, client) = call.await.unwrap();
        assert!(matches!(
            answer,
            Err(Error::ContractVersion { server, server_min })
                if server == version + 2 && server_min == version + 1
        ));
        assert!(client.descriptor().is_none());
        assert!(!client.can::<LibraryStats>());
    }

    #[tokio::test]
    async fn servers_events_update_the_held_descriptor_for_this_server() {
        let version = ritornel_contract::CONTRACT_VERSION;
        let floor = ritornel_contract::MIN_CONTRACT_VERSION;
        let (client, mut from_client, to_client) = pair();
        let hello_call = tokio::spawn(async move {
            let hello = HelloParams {
                presence: None,
                name: "test".to_owned(),
                kind: ClientKind::Cli,
                version: "1.2.3".to_owned(),
                contract_version: version,
                min_contract_version: floor,
            };
            let _ = client.hello(&hello).await.unwrap();
            client
        });
        let (id, _, _) = sent(&mut from_client).await;
        to_client
            .send(result(
                id,
                json!({
                    "serverId": "server_11111111111111111111111111111111",
                    "name": "sat",
                    "role": "satellite",
                    "contractVersion": version,
                    "minContractVersion": floor,
                    "capabilities": ["playback"],
                    "limits": { "maxMessageBytes": 1024 },
                    "permissions": ["library:read"],
                    "hubPermissions": ["library:read"],
                    "hubContractVersion": version,
                    "hubMinContractVersion": floor,
                    "hubCapabilities": ["curation.lookup"],
                }),
            ))
            .await
            .unwrap();
        let mut client = hello_call.await.unwrap();
        assert!(client.can::<LibraryStats>());
        assert!(client.can_feature(Capability::CurationLookup));
        assert!(client.can_feature(Capability::Playback));

        // An event for a different server does not disturb this descriptor.
        to_client
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "event",
                    "params": {
                        "topic": "servers",
                        "server": {
                            "serverId": "server_22222222222222222222222222222222",
                            "name": "other",
                            "role": "hub",
                            "isThisServer": false,
                            "reachable": true,
                            "revision": 1,
                        },
                    },
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(matches!(
            client.next_event().await,
            Some(Ok(Event::Servers(_)))
        ));
        assert!(client.can::<LibraryStats>());
        assert!(client.can_feature(Capability::CurationLookup));

        // Hub goes away: forwarded calls and features flip false without a new hello.
        to_client
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "event",
                    "params": {
                        "topic": "servers",
                        "server": {
                            "serverId": "server_11111111111111111111111111111111",
                            "name": "sat",
                            "role": "satellite",
                            "isThisServer": true,
                            "reachable": true,
                            "revision": 2,
                        },
                        "capabilities": ["playback"],
                    },
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(matches!(
            client.next_event().await,
            Some(Ok(Event::Servers(_)))
        ));
        assert!(!client.can::<LibraryStats>());
        assert!(!client.can_feature(Capability::CurationLookup));
        assert!(client.can_feature(Capability::Playback));

        // Hub returns with updated capabilities; open client picks them up live.
        to_client
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "event",
                    "params": {
                        "topic": "servers",
                        "server": {
                            "serverId": "server_11111111111111111111111111111111",
                            "name": "sat-renamed",
                            "role": "satellite",
                            "isThisServer": true,
                            "reachable": true,
                            "revision": 3,
                        },
                        "capabilities": ["playback", "devices"],
                        "hubPermissions": ["library:read"],
                        "hubContractVersion": version,
                        "hubMinContractVersion": floor,
                        "hubCapabilities": ["curation.lookup", "devices"],
                    },
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(matches!(
            client.next_event().await,
            Some(Ok(Event::Servers(_)))
        ));
        assert_eq!(client.descriptor().unwrap().server.name, "sat-renamed");
        assert!(client.can::<LibraryStats>());
        assert!(client.can_feature(Capability::CurationLookup));
        assert!(client.can_feature(Capability::Devices));
    }

    #[tokio::test]
    async fn hello_subscribe_and_servers_events_apply_in_wire_order_without_races() {
        let version = ritornel_contract::CONTRACT_VERSION;
        let floor = ritornel_contract::MIN_CONTRACT_VERSION;
        let (client, mut from_client, to_client) = pair();
        let hello = HelloParams {
            presence: None,
            name: "test".to_owned(),
            kind: ClientKind::Cli,
            version: "1.2.3".to_owned(),
            contract_version: version,
            min_contract_version: floor,
        };
        let hello_call = {
            let hello = hello.clone();
            tokio::spawn(async move {
                let _ = client.hello(&hello).await.unwrap();
                client
            })
        };
        let (id, _, _) = sent(&mut from_client).await;
        // Send the hello reply AND a hub-loss event back-to-back before the
        // hello caller can even resume; the reader installs the descriptor in
        // wire order and applies the hub-loss event on top of it.
        to_client
            .send(result(
                id,
                json!({
                    "serverId": "server_11111111111111111111111111111111",
                    "name": "sat",
                    "role": "satellite",
                    "revision": 1,
                    "contractVersion": version,
                    "minContractVersion": floor,
                    "capabilities": ["playback"],
                    "limits": { "maxMessageBytes": 1024 },
                    "permissions": ["library:read"],
                    "hubPermissions": ["library:read"],
                    "hubContractVersion": version,
                    "hubMinContractVersion": floor,
                    "hubCapabilities": ["lists"],
                }),
            ))
            .await
            .unwrap();
        to_client
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "event",
                    "params": {
                        "topic": "servers",
                        "server": {
                            "serverId": "server_11111111111111111111111111111111",
                            "name": "sat",
                            "role": "satellite",
                            "isThisServer": true,
                            "reachable": true,
                            "revision": 2,
                        },
                        "capabilities": ["playback"],
                    },
                })
                .to_string(),
            )
            .await
            .unwrap();
        let mut client = hello_call.await.unwrap();
        assert!(matches!(
            client.next_event().await,
            Some(Ok(Event::Servers(_)))
        ));
        assert!(
            !client.can::<LibraryStats>(),
            "hello returning must not overwrite a hub-loss event sent behind it"
        );
        assert_eq!(client.descriptor().unwrap().server.revision, 2);

        // Subscribing to `servers` carries a fresh snapshot that updates the
        // descriptor in wire order even without an event frame.
        let sub_call = tokio::spawn(async move {
            client.subscribe(&[Topic::Servers]).await.unwrap();
            client
        });
        let (sub_id, method, _) = sent(&mut from_client).await;
        assert_eq!(method, "events.subscribe");
        to_client
            .send(result(
                sub_id,
                json!({
                    "topics": ["servers"],
                    "server": {
                        "server": {
                            "serverId": "server_11111111111111111111111111111111",
                            "name": "sat",
                            "role": "satellite",
                            "isThisServer": true,
                            "reachable": true,
                            "revision": 3,
                        },
                        "capabilities": ["playback"],
                        "hubPermissions": ["library:read"],
                        "hubContractVersion": version,
                        "hubMinContractVersion": floor,
                        "hubCapabilities": ["lists"],
                    },
                }),
            ))
            .await
            .unwrap();
        let client = sub_call.await.unwrap();
        assert!(client.can::<LibraryStats>());
        assert_eq!(client.descriptor().unwrap().server.revision, 3);

        // A repeated hello carrying an older revision cannot clobber revision 3.
        let stale_hello = tokio::spawn(async move {
            let _ = client.hello(&hello).await.unwrap();
            client
        });
        let (id2, _, _) = sent(&mut from_client).await;
        to_client
            .send(result(
                id2,
                json!({
                    "serverId": "server_11111111111111111111111111111111",
                    "name": "sat-stale",
                    "role": "satellite",
                    "revision": 2,
                    "contractVersion": version,
                    "minContractVersion": floor,
                    "capabilities": ["playback"],
                    "limits": { "maxMessageBytes": 1024 },
                    "permissions": ["library:read"],
                }),
            ))
            .await
            .unwrap();
        let client = stale_hello.await.unwrap();
        assert_eq!(client.descriptor().unwrap().server.revision, 3);
        assert!(client.can::<LibraryStats>());
    }

    #[tokio::test]
    async fn answers_reach_the_calls_they_are_for_in_whatever_order_they_come() {
        let (client, mut from_client, to_client) = pair();
        let client = std::sync::Arc::new(client);
        let first = tokio::spawn({
            let client = client.clone();
            async move { client.call_raw("first", json!({})).await }
        });
        let (first_id, method, _) = sent(&mut from_client).await;
        assert_eq!(method, "first");
        let second = tokio::spawn({
            let client = client.clone();
            async move { client.call_raw("second", json!({})).await }
        });
        let (second_id, method, _) = sent(&mut from_client).await;
        assert_eq!(method, "second");
        assert_ne!(first_id, second_id);

        to_client
            .send(result(second_id, json!({ "for": "second" })))
            .await
            .unwrap();
        to_client
            .send(result(first_id, json!({ "for": "first" })))
            .await
            .unwrap();
        assert_eq!(first.await.unwrap().unwrap(), json!({ "for": "first" }));
        assert_eq!(second.await.unwrap().unwrap(), json!({ "for": "second" }));
    }

    #[tokio::test]
    async fn an_error_from_the_server_is_a_call_error_with_its_code() {
        let (client, mut from_client, to_client) = pair();
        let call =
            tokio::spawn(async move { (client.call::<ServerStatus>(&NoParams {}).await, client) });
        let (id, _, _) = sent(&mut from_client).await;
        let refused = Frame::Response(Response {
            id: Some(RequestId::Number(id)),
            outcome: Err(RpcError::new(ErrorCode::Forbidden, "needs a full session")),
        });
        to_client.send(refused.encode()).await.unwrap();
        let (answer, _client) = call.await.unwrap();
        let Err(Error::Call(error)) = answer else {
            panic!("{answer:?}");
        };
        assert_eq!(error.kind(), ErrorCode::Forbidden);
    }

    #[tokio::test]
    async fn events_are_read_in_order_and_one_sent_before_a_response_is_there_after_it() {
        let (mut client, mut from_client, to_client) = pair();
        assert_eq!(client.try_next_event(), None);
        to_client.send(server_event(2)).await.unwrap();
        to_client.send(server_event(3)).await.unwrap();
        // A topic from a newer server, and a notification that is no event.
        to_client
            .send(
                json!({ "jsonrpc": "2.0", "method": "event", "params": { "topic": "weather" } })
                    .to_string(),
            )
            .await
            .unwrap();
        to_client
            .send(json!({ "jsonrpc": "2.0", "method": "later" }).to_string())
            .await
            .unwrap();

        let call = client.call_raw("servers.list", json!({}));
        let answer = async {
            let (id, _, _) = sent(&mut from_client).await;
            to_client.send(result(id, json!({}))).await.unwrap();
        };
        let (answered, ()) = tokio::join!(call, answer);
        answered.unwrap();

        let revisions: Vec<_> = std::iter::from_fn(|| client.try_next_event())
            .filter_map(|event| match event {
                Ok(Event::Servers(event)) => Some(event.server.revision),
                _ => None,
            })
            .collect();
        assert_eq!(revisions, [2, 3]);
    }

    #[tokio::test]
    async fn taken_events_arrive_while_the_client_is_shared_and_end_with_the_connection() {
        let (mut client, mut from_client, to_client) = pair();
        let mut events = client.take_events();
        let client = std::sync::Arc::new(client);
        let call = tokio::spawn({
            let client = client.clone();
            async move { client.call_raw("first", json!({})).await }
        });
        let (id, _, _) = sent(&mut from_client).await;
        to_client.send(server_event(4)).await.unwrap();
        to_client.send(result(id, json!({}))).await.unwrap();
        assert!(matches!(events.recv().await, Some(Ok(Event::Servers(_)))));
        assert!(call.await.unwrap().is_ok());
        drop(to_client);
        assert!(
            events.recv().await.is_none(),
            "the stream ends with the connection"
        );
    }

    #[tokio::test]
    async fn a_lost_connection_is_a_transport_error_for_the_call_waiting_and_the_next() {
        let (mut client, mut from_client, to_client) = pair();
        let call = client.call_raw("servers.list", json!({}));
        let lose = async {
            sent(&mut from_client).await;
            drop(to_client);
        };
        let (answer, ()) = tokio::join!(call, lose);
        assert!(matches!(answer, Err(Error::Transport(_))), "{answer:?}");

        let next = client.call_raw("servers.list", json!({})).await;
        assert!(matches!(next, Err(Error::Transport(_))), "{next:?}");
        assert_eq!(client.next_event().await, None);
    }

    #[tokio::test]
    async fn text_that_is_not_a_frame_ends_the_connection() {
        let (client, mut from_client, to_client) = pair();
        let call = client.call_raw("servers.list", json!({}));
        let garble = async {
            sent(&mut from_client).await;
            to_client.send("not a frame".to_owned()).await.unwrap();
        };
        let (answer, ()) = tokio::join!(call, garble);
        assert!(matches!(answer, Err(Error::Protocol(_))), "{answer:?}");
    }

    // Time stands still but while every task waits, so the deadline
    // fails only a call that would never be answered.
    #[tokio::test(start_paused = true)]
    async fn a_reply_arrives_while_another_request_waits_to_be_written() {
        let (outgoing, mut requests) = mpsc::channel(1);
        let (replies, incoming) = mpsc::channel(1);
        let client = Client::over_memory(outgoing, incoming);
        let mut calls = futures_util::stream::FuturesUnordered::new();
        for _ in 0..3 {
            calls.push(client.call_raw("one", json!({})));
        }
        let serve = async {
            let (id, _, _) = sent(&mut requests).await;
            tokio::task::yield_now().await;
            replies.send(result(id, json!(7))).await.unwrap();
            std::future::pending::<()>().await;
        };
        tokio::select! {
            reply = tokio::time::timeout(std::time::Duration::from_secs(1), calls.next()) => {
                let reply = reply.expect("the reply arrived before the deadline").expect("a call was pending");
                assert_eq!(reply.unwrap(), json!(7));
            }
            () = serve => unreachable!(),
        }
    }

    // Time stands still but while every task waits, so the deadline
    // fails only a call that would never be answered.
    #[tokio::test(start_paused = true)]
    async fn an_error_without_a_request_id_ends_pending_calls() {
        let (client, mut requests, replies) = pair();
        let peer = async {
            sent(&mut requests).await;
            replies
                .send(
                    Frame::Response(Response {
                        id: None,
                        outcome: Err(RpcError::parse_error()),
                    })
                    .encode(),
                )
                .await
                .unwrap();
        };
        let (reply, ()) = tokio::join!(
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                client.call_raw("one", json!({}))
            ),
            peer
        );
        assert!(matches!(reply, Ok(Err(Error::Protocol(_)))), "{reply:?}");
    }

    #[tokio::test]
    async fn cancelling_a_call_releases_its_reply_slot() {
        let (client, mut requests, _replies) = pair();
        let mut pending = Box::pin(client.call_raw("one", json!({})));
        tokio::select! {
            _ = &mut pending => panic!("no reply was sent"),
            _ = sent(&mut requests) => {}
        }
        assert_eq!(lock(&client.waiting.upgrade().unwrap()).answers.len(), 1);
        drop(pending);
        assert!(lock(&client.waiting.upgrade().unwrap()).answers.is_empty());
    }

    #[tokio::test]
    async fn write_errors_only_report_the_transport_context_once() {
        let (client, requests, _replies) = pair();
        drop(requests);
        let err = client.call_raw("test", json!({})).await.unwrap_err();
        assert_eq!(
            err.to_string()
                .matches("no connection to the server")
                .count(),
            1,
            "{err}"
        );
    }

    #[test]
    fn stopping_the_connections_runtime_releases_calls_from_other_runtimes() {
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let connection = runtime();
        let (client, mut requests, _replies) = connection.block_on(async { pair() });
        let mut call = Box::pin(client.call_raw("one", json!({})));
        connection.block_on(async {
            tokio::select! {
                _ = &mut call => panic!("no reply was sent"),
                _ = sent(&mut requests) => {}
            }
        });
        drop(connection);
        // Time stands still but while the call waits, so the deadline fails
        // only a call that would never be released.
        let other = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap();
        other.block_on(async {
            let reply = tokio::time::timeout(std::time::Duration::from_secs(1), call).await;
            assert!(matches!(reply, Ok(Err(Error::Transport(_)))), "{reply:?}");
        });
    }

    #[tokio::test]
    async fn dropping_the_client_closes_its_end() {
        let (client, mut from_client, _to_client) = pair();
        drop(client);
        assert_eq!(from_client.recv().await, None);
    }

    mod bounded_channels {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn call_queue_applies_backpressure_until_drained() {
            let (outgoing, mut from_client) = mpsc::channel(1);
            let (to_client, incoming) = mpsc::channel(CALL_QUEUE_CAPACITY + 8);
            let client = Arc::new(Client::over_memory(outgoing, incoming));

            // Fill: 1 in `outgoing`, 1 held in `writer.send`, and `CALL_QUEUE_CAPACITY` in `calls`.
            let inflight = CALL_QUEUE_CAPACITY + 2;
            let mut handles = Vec::with_capacity(inflight);
            for i in 0..inflight {
                let client = Arc::clone(&client);
                handles.push(tokio::spawn(async move {
                    client.call_raw(&format!("m{i}"), json!({})).await
                }));
            }
            while client.calls.capacity() > 0 {
                tokio::task::yield_now().await;
            }

            // One more call waits for a permit and times out without allocating a reply slot.
            let timed_out = client
                .call_with_timeout::<ServerStatus>(&NoParams {}, Some(Duration::from_millis(200)))
                .await;
            assert!(
                matches!(
                    timed_out,
                    Err(Error::Timeout { ref method, timeout })
                        if method == ServerStatus::NAME && timeout == Duration::from_millis(200)
                ),
                "{timed_out:?}"
            );

            // Draining every queued call succeeds and never sends the timed-out call.
            let mut seen = Vec::with_capacity(inflight);
            for _ in 0..inflight {
                let (id, method, _) = sent(&mut from_client).await;
                seen.push(method);
                to_client.send(result(id, json!("ok"))).await.unwrap();
            }
            assert!(seen.iter().all(|method| method != ServerStatus::NAME));
            for handle in handles {
                assert_eq!(handle.await.unwrap().unwrap(), json!("ok"));
            }
            assert!(from_client.try_recv().is_err());
        }

        #[test]
        fn peer_requests_stays_connected_when_busy_queue_full() {
            let (queue, _requests) = mpsc::channel(1);
            let (replies, mut sent) = mpsc::channel(1);
            let peer = PeerRequests { queue, replies };
            let request = |id| Request {
                id: RequestId::Number(id),
                method: "playback.get".into(),
                params: None,
            };
            assert!(peer.deliver(request(1)).is_ok());
            assert!(peer.deliver(request(2)).is_ok());
            // Full busy-reply queue drops the extra refusal instead of killing the socket.
            assert!(peer.deliver(request(3)).is_ok());
            let Frame::Response(reply) = Frame::decode(&sent.try_recv().unwrap()).unwrap() else {
                panic!("expected busy refusal");
            };
            assert_eq!(reply.id, Some(RequestId::Number(2)));
            assert!(sent.try_recv().is_err());
        }

        #[tokio::test]
        async fn event_queue_surfaces_lag_before_newest_events() {
            let (outgoing, mut from_client) = mpsc::channel(8);
            let (to_client, incoming) = mpsc::channel(EVENT_QUEUE_CAPACITY + 16);
            let mut client = Client::over_memory(outgoing, incoming);

            let total = EVENT_QUEUE_CAPACITY as u64 + 3;
            for rev in 1..=total {
                to_client.send(server_event(rev)).await.unwrap();
            }
            // Fence with a call so all events are processed before reading.
            let (reply, ()) = tokio::join!(client.call_raw("ping", json!({})), async {
                let (id, _, _) = sent(&mut from_client).await;
                to_client.send(result(id, json!({}))).await.unwrap();
            });
            reply.unwrap();

            assert_eq!(
                client.next_event().await,
                Some(Err(EventError::Lagged { dropped: 3 }))
            );
            let mut revisions = Vec::with_capacity(EVENT_QUEUE_CAPACITY);
            while let Some(Ok(Event::Servers(ev))) = client.try_next_event() {
                revisions.push(ev.server.revision);
            }
            assert_eq!(revisions.len(), EVENT_QUEUE_CAPACITY);
            assert_eq!(revisions.first().copied(), Some(4));
            assert_eq!(revisions.last().copied(), Some(total));
        }

        #[tokio::test]
        async fn dropped_event_receiver_keeps_calls_unblocked() {
            let (outgoing, mut from_client) = mpsc::channel(8);
            let (to_client, incoming) = mpsc::channel(32);
            let mut client = Client::over_memory(outgoing, incoming);
            drop(client.take_events());

            for rev in 1..=20 {
                to_client.send(server_event(rev)).await.unwrap();
            }
            let (reply, ()) = tokio::join!(client.call_raw("ping", json!({})), async {
                let (id, _, _) = sent(&mut from_client).await;
                to_client.send(result(id, json!(true))).await.unwrap();
            });
            assert_eq!(reply.unwrap(), json!(true));
        }
    }

    mod rpc_timeouts {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn default_timeout_clears_waiting_slot() {
            let (outgoing, mut from_client) = mpsc::channel(8);
            let (_to_client, incoming) = mpsc::channel(8);
            let client = Client::over_memory(outgoing, incoming);
            let begun = tokio::time::Instant::now();
            let (answer, ()) = tokio::join!(client.call_raw("slow.call", json!({})), async {
                let _ = sent(&mut from_client).await;
            });
            assert!(
                matches!(
                    answer,
                    Err(Error::Timeout { ref method, timeout })
                        if method == "slow.call" && timeout == DEFAULT_CALL_TIMEOUT
                ),
                "{answer:?}"
            );
            assert_eq!(begun.elapsed(), DEFAULT_CALL_TIMEOUT);
            assert!(lock(&client.waiting.upgrade().unwrap()).answers.is_empty());
        }

        #[tokio::test(start_paused = true)]
        async fn per_call_timeout_overrides_client_default() {
            let (outgoing, mut from_client) = mpsc::channel(8);
            let (to_client, incoming) = mpsc::channel(8);
            let client = Client::over_memory(outgoing, incoming)
                .with_call_timeout(Some(Duration::from_secs(1)));

            // Shorter override fires before the client default.
            let begun = tokio::time::Instant::now();
            let (short, late_id) = tokio::join!(
                client.call_with_timeout::<ServersList>(
                    &NoParams {},
                    Some(Duration::from_millis(150))
                ),
                async { sent(&mut from_client).await.0 }
            );
            assert!(
                matches!(
                    short,
                    Err(Error::Timeout { ref method, timeout })
                        if method == ServersList::NAME && timeout == Duration::from_millis(150)
                ),
                "{short:?}"
            );
            assert_eq!(begun.elapsed(), Duration::from_millis(150));

            // Late answer for the timed-out call is ignored; longer override succeeds.
            let (long, ()) = tokio::join!(
                client.call_with_timeout::<JobsList>(&NoParams {}, Some(Duration::from_secs(10))),
                async {
                    let (id, _, _) = sent(&mut from_client).await;
                    to_client
                        .send(result(late_id, json!({ "servers": [] })))
                        .await
                        .unwrap();
                    // sleep: simulated slow handler on paused time.
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    to_client
                        .send(result(id, json!({ "jobs": [] })))
                        .await
                        .unwrap();
                }
            );
            assert!(long.unwrap().jobs.is_empty());
        }

        #[tokio::test(start_paused = true)]
        async fn timed_out_queued_command_is_skipped_before_writing() {
            let (to_server, mut from_client) = mpsc::channel::<String>(1);
            let (_to_client, from_server) = mpsc::channel::<String>(1);
            let client = Arc::new(Client::over_memory(to_server, from_server));

            // First call occupies the 1-slot transport; second blocks the writer;
            // third stays queued in `calls` and times out before the writer drains.
            let c1 = Arc::clone(&client);
            let c2 = Arc::clone(&client);
            let f1 = tokio::spawn(async move {
                c1.call_with_timeout::<JobsList>(&NoParams {}, Some(Duration::from_secs(60)))
                    .await
            });
            let f2 = tokio::spawn(async move {
                c2.call_with_timeout::<ServerStatus>(&NoParams {}, Some(Duration::from_secs(60)))
                    .await
            });
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            let err = client
                .call_with_timeout::<ServersList>(&NoParams {}, Some(Duration::from_millis(50)))
                .await
                .unwrap_err();
            assert!(matches!(err, Error::Timeout { .. }), "{err:?}");

            let (_, m1, _) = sent(&mut from_client).await;
            let (_, m2, _) = sent(&mut from_client).await;
            assert_eq!(m1, JobsList::NAME);
            assert_eq!(m2, ServerStatus::NAME);
            // Give the writer turns to inspect the queued third call and drop it.
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert!(
                from_client.try_recv().is_err(),
                "timed-out queued command must not be written to the wire"
            );
            f1.abort();
            f2.abort();
        }
    }

    mod malformed_frames {
        use super::*;

        #[tokio::test]
        async fn known_topic_bad_payload_surfaces_error() {
            let (mut client, mut from_client, to_client) = pair();
            to_client
                .send(
                    json!({
                        "jsonrpc": "2.0",
                        "method": "event",
                        "params": { "topic": "playback", "state": "not an object" }
                    })
                    .to_string(),
                )
                .await
                .unwrap();
            to_client.send(server_event(9)).await.unwrap();

            let first = client.next_event().await;
            assert!(
                matches!(first, Some(Err(EventError::MalformedFrame { ref reason })) if reason.contains("playback")),
                "{first:?}"
            );
            assert!(matches!(
                client.next_event().await,
                Some(Ok(Event::Servers(ev))) if ev.server.revision == 9
            ));

            // Connection remains usable after surfacing the malformed event.
            let (reply, ()) = tokio::join!(client.call_raw("ping", json!({})), async {
                let (id, _, _) = sent(&mut from_client).await;
                to_client.send(result(id, json!("alive"))).await.unwrap();
            });
            assert_eq!(reply.unwrap(), json!("alive"));
        }

        #[tokio::test]
        async fn missing_or_null_event_params_surfaces_error() {
            let (mut client, _from_client, to_client) = pair();
            for frame in [
                json!({ "jsonrpc": "2.0", "method": "event" }),
                json!({ "jsonrpc": "2.0", "method": "event", "params": null }),
                json!({ "jsonrpc": "2.0", "method": "event", "params": {} }),
                json!({ "jsonrpc": "2.0", "method": "event", "params": { "topic": 42 } }),
            ] {
                to_client.send(frame.to_string()).await.unwrap();
            }
            for _ in 0..4 {
                let next = client.next_event().await;
                assert!(
                    matches!(next, Some(Err(EventError::MalformedFrame { .. }))),
                    "{next:?}"
                );
            }
        }

        #[tokio::test]
        async fn invalid_wire_frame_surfaces_error_before_ending_events() {
            let (mut client, _from_client, to_client) = pair();
            to_client.send(server_event(1)).await.unwrap();
            to_client.send("not json".to_owned()).await.unwrap();

            assert!(matches!(
                client.next_event().await,
                Some(Ok(Event::Servers(ev))) if ev.server.revision == 1
            ));
            let err = client.next_event().await;
            assert!(
                matches!(err, Some(Err(EventError::MalformedFrame { .. }))),
                "{err:?}"
            );
            assert_eq!(client.next_event().await, None);
        }
    }

    mod liveness {
        use std::net::Ipv4Addr;

        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message;

        use super::*;

        const ENDPOINT: SocketAddr =
            SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 4747);

        async fn ws_pair() -> (
            Client,
            tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>,
        ) {
            let (ours, theirs) = tokio::io::duplex(64 * 1024);
            let credential = Credential::new("invented");
            let (client, server) = tokio::join!(
                Client::connect_over(ours, ENDPOINT, &credential),
                tokio_tungstenite::accept_async(theirs),
            );
            (client.unwrap(), server.unwrap())
        }

        #[tokio::test(start_paused = true)]
        async fn ping_timeout_closes_silent_socket() {
            let (client, _silent_server) = ws_pair().await;
            let mut client = client.with_call_timeout(None);
            let begun = tokio::time::Instant::now();
            let call = client.call_raw("slow", json!({})).await;
            assert!(
                matches!(call, Err(Error::Transport(ref why)) if why.contains("ping")),
                "{call:?}"
            );
            assert_eq!(begun.elapsed(), HEARTBEAT_INTERVAL + HEARTBEAT_TIMEOUT);
            assert_eq!(client.next_event().await, None);
        }

        #[tokio::test(start_paused = true)]
        async fn pong_keeps_idle_socket_alive() {
            let (client, mut server) = ws_pair().await;
            let responder = tokio::spawn(async move {
                let mut pings = 0usize;
                while let Some(Ok(msg)) = server.next().await {
                    match msg {
                        Message::Ping(payload) => {
                            pings += 1;
                            server.send(Message::Pong(payload)).await.unwrap();
                        }
                        Message::Text(text) => {
                            let Frame::Request(req) = Frame::decode(&text).unwrap() else {
                                panic!("expected request");
                            };
                            let reply = Frame::Response(Response {
                                id: Some(req.id),
                                outcome: Ok(json!(pings)),
                            });
                            server
                                .send(Message::Text(reply.encode().into()))
                                .await
                                .unwrap();
                            break;
                        }
                        _ => {}
                    }
                }
            });

            // sleep: span multiple heartbeat intervals on paused time.
            tokio::time::sleep(HEARTBEAT_INTERVAL * 3 + Duration::from_secs(5)).await;
            let seen_pings = client.call_raw("check", json!({})).await.unwrap();
            assert!(seen_pings.as_u64().unwrap() >= 3, "{seen_pings}");
            responder.await.unwrap();
        }

        fn raw_text_frame(payload: &[u8]) -> Vec<u8> {
            let mut frame = Vec::with_capacity(payload.len() + 4);
            frame.push(0x81);
            if payload.len() < 126 {
                frame.push(payload.len() as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(payload);
            frame
        }

        #[tokio::test(start_paused = true)]
        async fn inbound_frame_satisfies_pending_ping() {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let (mut client, server) = ws_pair().await;
            // Switch to raw duplex after the HTTP upgrade so no automatic Pong is sent.
            let mut raw = server.into_inner();
            let responder = tokio::spawn(async move {
                // Wait for the client's masked Ping frame (opcode 0x9) without replying Pong.
                let mut head = [0u8; 2];
                raw.read_exact(&mut head).await.unwrap();
                assert_eq!(head[0] & 0x0f, 0x9, "expected Ping opcode");
                let len = usize::from(head[1] & 0x7f);
                let mut rest = vec![0u8; 4 + len];
                raw.read_exact(&mut rest).await.unwrap();

                // Send only a text event frame (zero Pong) while the ping is pending.
                let text = server_event(7);
                raw.write_all(&raw_text_frame(text.as_bytes()))
                    .await
                    .unwrap();
                raw.flush().await.unwrap();

                // Read the later masked text request frame and reply to it.
                raw.read_exact(&mut head).await.unwrap();
                assert_eq!(head[0] & 0x0f, 0x1, "expected Text opcode");
                let len = match head[1] & 0x7f {
                    126 => {
                        let mut ext = [0u8; 2];
                        raw.read_exact(&mut ext).await.unwrap();
                        usize::from(u16::from_be_bytes(ext))
                    }
                    n => usize::from(n),
                };
                let mut mask = [0u8; 4];
                raw.read_exact(&mut mask).await.unwrap();
                let mut body = vec![0u8; len];
                raw.read_exact(&mut body).await.unwrap();
                for (i, byte) in body.iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
                let text = String::from_utf8(body).unwrap();
                let Frame::Request(req) = Frame::decode(&text).unwrap() else {
                    panic!("expected request");
                };
                let reply = Frame::Response(Response {
                    id: Some(req.id),
                    outcome: Ok(json!("alive")),
                })
                .encode();
                raw.write_all(&raw_text_frame(reply.as_bytes()))
                    .await
                    .unwrap();
                raw.flush().await.unwrap();
            });
            assert!(matches!(
                client.next_event().await,
                Some(Ok(Event::Servers(ev))) if ev.server.revision == 7
            ));
            // Wait past the original ping deadline to confirm the timer reset on text alone.
            // sleep: verify heartbeat reset on paused time.
            tokio::time::sleep(HEARTBEAT_TIMEOUT + Duration::from_secs(5)).await;
            assert_eq!(
                client.call_raw("check", json!({})).await.unwrap(),
                json!("alive")
            );
            responder.await.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn stalled_write_closes_socket_despite_inbound_pings() {
            let (ours, theirs) = tokio::io::duplex(64);
            let credential = Credential::new("invented");
            let (client, server) = tokio::join!(
                Client::connect_over(ours, ENDPOINT, &credential),
                tokio_tungstenite::accept_async(theirs),
            );
            let client = client.unwrap().with_call_timeout(None);
            let (mut server_tx, _server_rx_unread) = server.unwrap().split();
            // Keep sending server Pings every 10s while never reading from the socket.
            let pinger = tokio::spawn(async move {
                loop {
                    // sleep: periodic inbound Ping on paused time while writes are stalled.
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    if server_tx
                        .send(Message::Ping(Default::default()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });

            let begun = tokio::time::Instant::now();
            let large = json!({ "payload": "x".repeat(4096) });
            let err = client.call_raw("slow", large).await.unwrap_err();
            assert!(
                matches!(err, Error::Transport(ref why) if why.contains("timed out writing")),
                "{err:?}"
            );
            assert_eq!(begun.elapsed(), Duration::from_secs(30));
            pinger.abort();
        }

        #[tokio::test(start_paused = true)]
        async fn server_ping_flushes_pong_while_idle() {
            let (_client, mut server) = ws_pair().await;
            server
                .send(Message::Ping(b"hi".as_slice().into()))
                .await
                .unwrap();
            let pong = tokio::time::timeout(Duration::from_secs(5), server.next())
                .await
                .expect("client flushed Pong promptly")
                .unwrap()
                .unwrap();
            assert_eq!(pong, Message::Pong(b"hi".as_slice().into()));
        }

        #[tokio::test(start_paused = true)]
        async fn subscribe_player_and_unsubscribe_player_target_wire_player_id() {
            let (to_server, mut from_client) = mpsc::channel::<String>(8);
            let (to_client, from_server) = mpsc::channel::<String>(8);
            let client = Client::over_memory(to_server, from_server);
            let player = Id::from_bytes([0x42; 16]);

            let server = tokio::spawn(async move {
                let sub_frame = Frame::decode(&from_client.recv().await.unwrap()).unwrap();
                let Frame::Request(sub_req) = sub_frame else {
                    panic!("expected subscribe request");
                };
                assert_eq!(sub_req.method, EventsSubscribe::NAME);
                let sub_params: TopicsParams =
                    serde_json::from_value(sub_req.params.unwrap()).unwrap();
                assert_eq!(sub_params.player_id, Some(player.into()));
                assert_eq!(sub_params.topics, vec![Topic::Playback, Topic::Queue]);
                to_client
                    .send(
                        Frame::Response(Response {
                            id: Some(sub_req.id),
                            outcome: Ok(serde_json::to_value(Subscriptions {
                                player_id: Some(player.into()),
                                topics: vec![Topic::Playback, Topic::Queue],
                                server: None,
                            })
                            .unwrap()),
                        })
                        .encode(),
                    )
                    .await
                    .unwrap();

                let unsub_frame = Frame::decode(&from_client.recv().await.unwrap()).unwrap();
                let Frame::Request(unsub_req) = unsub_frame else {
                    panic!("expected unsubscribe request");
                };
                assert_eq!(unsub_req.method, EventsUnsubscribe::NAME);
                let unsub_params: TopicsParams =
                    serde_json::from_value(unsub_req.params.unwrap()).unwrap();
                assert_eq!(unsub_params.player_id, Some(player.into()));
                assert_eq!(unsub_params.topics, vec![Topic::Queue]);
                to_client
                    .send(
                        Frame::Response(Response {
                            id: Some(unsub_req.id),
                            outcome: Ok(serde_json::to_value(Subscriptions {
                                player_id: Some(player.into()),
                                topics: vec![Topic::Playback],
                                server: None,
                            })
                            .unwrap()),
                        })
                        .encode(),
                    )
                    .await
                    .unwrap();
            });

            let subscribed = client
                .subscribe_player(player, &[Topic::Playback, Topic::Queue])
                .await
                .unwrap();
            assert_eq!(subscribed.player_id, Some(player.into()));
            assert_eq!(subscribed.topics, vec![Topic::Playback, Topic::Queue]);

            let remaining = client
                .unsubscribe_player(player, &[Topic::Queue])
                .await
                .unwrap();
            assert_eq!(remaining.player_id, Some(player.into()));
            assert_eq!(remaining.topics, vec![Topic::Playback]);

            server.await.unwrap();
        }

        #[tokio::test]
        async fn read_all_pages_retries_when_rated_at_least_library_revision_drifts() {
            use ritornel_contract::methods::TracksList;
            use ritornel_contract::{FILTER_VERSION, Filter, Predicate, SongRow};

            let (client_tx, mut server_rx) = mpsc::channel::<String>(16);
            let (server_tx, client_rx) = mpsc::channel::<String>(16);
            let client = Client::over_memory(client_tx, client_rx);

            let server = tokio::spawn(async move {
                let mut calls = 0_u64;
                while let Some(raw) = server_rx.recv().await {
                    let Frame::Request(req) = Frame::decode(&raw).unwrap() else {
                        continue;
                    };
                    assert_eq!(req.method, TracksList::NAME);
                    calls += 1;
                    let song = |b: u8| {
                        let id = Id::from_bytes([b; 16]);
                        SongRow {
                            track_id: id.into(),
                            recording_id: id.into(),
                            release_id: None,
                            title: Some(format!("T{b}")),
                            artist_credit: None,
                            album_title: None,
                            disc: None,
                            track: None,
                            year: None,
                            duration_ms: None,
                            play_count: 0,
                            last_played_at: None,
                            added_at: None,
                            copies: Vec::new(),
                            rating: Some(90),
                            loved: false,
                        }
                    };
                    // Attempt 1: page 1 at (cat=3, lib=10), page 2 at (cat=3, lib=11).
                    // Attempt 2: both pages stable at (cat=3, lib=11).
                    let (offset, items, lib_rev) = match calls {
                        1 => (0, vec![song(1)], 10),
                        2 => (1, vec![song(2)], 11),
                        3 => (0, vec![song(1)], 11),
                        _ => (1, vec![song(2)], 11),
                    };
                    let page = Page {
                        items,
                        total: 2,
                        offset,
                        catalog_revision: 3,
                        library_revision: lib_rev,
                        sections: None,
                    };
                    server_tx
                        .send(
                            Frame::Response(Response {
                                id: Some(req.id),
                                outcome: Ok(serde_json::to_value(page).unwrap()),
                            })
                            .encode(),
                        )
                        .await
                        .unwrap();
                    if calls == 4 {
                        break;
                    }
                }
            });

            let whole = client
                .read_all_pages::<TracksList, SongRow>(&ListParams {
                    filter: Some(Filter {
                        version: FILTER_VERSION,
                        predicate: Predicate::RatedAtLeast { rating: 80 },
                    }),
                    limit: Some(1),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            assert_eq!(whole.items.len(), 2);
            assert_eq!(whole.catalog_revision, 3);
            assert_eq!(whole.library_revision, 11);
            server.await.unwrap();
        }

        #[tokio::test]
        async fn read_all_pages_retries_when_tracks_list_title_sort_library_revision_drifts() {
            use ritornel_contract::methods::TracksList;
            use ritornel_contract::{SongRow, SortKey};

            let (client_tx, mut server_rx) = mpsc::channel::<String>(16);
            let (server_tx, client_rx) = mpsc::channel::<String>(16);
            let client = Client::over_memory(client_tx, client_rx);

            let server = tokio::spawn(async move {
                let mut calls = 0_u64;
                while let Some(raw) = server_rx.recv().await {
                    let Frame::Request(req) = Frame::decode(&raw).unwrap() else {
                        continue;
                    };
                    assert_eq!(req.method, TracksList::NAME);
                    calls += 1;
                    let song = |b: u8, plays: u64| {
                        let id = Id::from_bytes([b; 16]);
                        SongRow {
                            track_id: id.into(),
                            recording_id: Id::from_bytes([0xaa; 16]).into(),
                            release_id: None,
                            title: Some(format!("T{b}")),
                            artist_credit: None,
                            album_title: None,
                            disc: None,
                            track: None,
                            year: None,
                            duration_ms: None,
                            play_count: plays,
                            last_played_at: None,
                            added_at: None,
                            copies: Vec::new(),
                            rating: None,
                            loved: false,
                        }
                    };
                    let (offset, items, lib_rev) = match calls {
                        1 => (0, vec![song(1, 5)], 10),
                        2 => (1, vec![song(2, 6)], 11),
                        3 => (0, vec![song(1, 6)], 11),
                        _ => (1, vec![song(2, 6)], 11),
                    };
                    let page = Page {
                        items,
                        total: 2,
                        offset,
                        catalog_revision: 3,
                        library_revision: lib_rev,
                        sections: None,
                    };
                    server_tx
                        .send(
                            Frame::Response(Response {
                                id: Some(req.id),
                                outcome: Ok(serde_json::to_value(page).unwrap()),
                            })
                            .encode(),
                        )
                        .await
                        .unwrap();
                    if calls == 4 {
                        break;
                    }
                }
            });

            let whole = client
                .read_all_pages::<TracksList, SongRow>(&ListParams {
                    sort: Some(SortKey::Title),
                    limit: Some(1),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            assert_eq!(whole.items.len(), 2);
            assert_eq!(whole.items[0].play_count, 6);
            assert_eq!(whole.items[1].play_count, 6);
            assert_eq!(whole.library_revision, 11);
            server.await.unwrap();
        }

        #[tokio::test]
        async fn read_all_pages_pins_as_of_ms_once_for_relative_time_filters() {
            use ritornel_contract::{
                FILTER_VERSION, Filter, ListParams, Page, Predicate, SongRow, TrackId,
                methods::TracksList,
            };

            let (client_tx, mut server_rx) = mpsc::channel::<String>(16);
            let (server_tx, client_rx) = mpsc::channel::<String>(16);
            let client = Client::over_memory(client_tx, client_rx);
            let server = tokio::spawn(async move {
                let mut seen_as_of: Vec<Option<i64>> = Vec::new();
                for calls in 1..=2_u64 {
                    let text = server_rx.recv().await.unwrap();
                    let Frame::Request(req) = Frame::decode(&text).unwrap() else {
                        panic!("expected request");
                    };
                    let params: ListParams = serde_json::from_value(req.params.unwrap()).unwrap();
                    seen_as_of.push(params.as_of_ms);
                    let id = Id::from_bytes([calls as u8; 16]);
                    let song = SongRow {
                        track_id: TrackId::from(id),
                        recording_id: id.into(),
                        release_id: None,
                        title: Some(format!("Song {calls}")),
                        artist_credit: None,
                        album_title: None,
                        disc: None,
                        track: None,
                        year: None,
                        duration_ms: None,
                        play_count: 1,
                        last_played_at: None,
                        added_at: None,
                        copies: Vec::new(),
                        rating: None,
                        loved: false,
                    };
                    let page = Page {
                        items: vec![song],
                        total: 2,
                        offset: calls - 1,
                        catalog_revision: 4,
                        library_revision: 9,
                        sections: None,
                    };
                    server_tx
                        .send(
                            Frame::Response(Response {
                                id: Some(req.id),
                                outcome: Ok(serde_json::to_value(page).unwrap()),
                            })
                            .encode(),
                        )
                        .await
                        .unwrap();
                }
                assert!(seen_as_of[0].is_some());
                assert_eq!(seen_as_of[0], seen_as_of[1]);
            });

            let whole = client
                .read_all_pages::<TracksList, SongRow>(&ListParams {
                    filter: Some(Filter {
                        version: FILTER_VERSION,
                        predicate: Predicate::PlayedWithin { days: 7 },
                    }),
                    limit: Some(1),
                    ..ListParams::default()
                })
                .await
                .unwrap();
            assert_eq!(whole.items.len(), 2);
            server.await.unwrap();
        }
    }
}
