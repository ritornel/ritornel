//! A connection to one server: typed calls, and the events it sends.

use std::collections::HashMap;
use std::future::poll_fn;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock, Weak};
use std::task::Poll;
use std::time::Duration;

use crate::Stream;
use ritornel_contract::methods::{
    EventsSubscribe, EventsUnsubscribe, JobsCancel, JobsGet, JobsList, LibraryCreate, LibraryStats,
    ListClose, ListLocate, ListOpen, ListSectionsCall, ListWindowCall, MediaTokenCall, Method,
    ScanStart, ServerHello, ServerStatus, ServersList, SourcesAdd, SourcesList,
};
use ritornel_contract::{
    Capability, ContractRange, Descriptor, EVENT_METHOD, Event, Frame, HelloParams, Id,
    JobCancelParams, JobCancelled, JobDetail, JobGetParams, LibraryCreateParams, LibraryCreated,
    ListClosed, ListLocateParams, ListLocated, ListOpenParams, ListOpened, ListSections,
    ListWindow, ListWindowParams, MediaToken, NoParams, Request, RequestId, Response,
    ScanStartParams, ScanStarted, SourceAdded, SourcesAddParams, Subscriptions, Topic,
    TopicsParams, ViewParams,
};
use serde_json::Value;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::task::coop;

use crate::error::transport;
use crate::transport::{Lost, Transport};
use crate::{Credential, Error};

/// How long a connection that ends is given to say so, or to hand over what
/// had already come.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// A full handler queue refuses just that call. The reader must still be able
/// to deliver responses and events while the handler waits on another RPC.
struct PeerRequests {
    queue: mpsc::Sender<Request>,
    replies: UnboundedSender<String>,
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
                self.replies
                    .send(Frame::Response(reply).encode())
                    .map_err(|_| Lost::Transport("the connection closed".into()))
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
    calls: UnboundedSender<String>,
    // The connection task owns pending senders. Its runtime may stop while callers live elsewhere.
    waiting: Weak<Mutex<Waiting>>,
    // A stalled writer cannot observe the call queue closing.
    _close_on_drop: oneshot::Sender<()>,
    events: UnboundedReceiver<Event>,
    requests: Option<mpsc::Receiver<Request>>,
}

impl Client {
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

    /// Takes the hub's requests from a presence connection.
    pub fn take_requests(&mut self) -> Option<mpsc::Receiver<Request>> {
        self.requests.take()
    }

    /// Sends a response on the same connection as its request.
    pub fn respond(&self, response: Response) -> Result<(), Error> {
        self.calls
            .send(Frame::Response(response).encode())
            .map_err(|_| transport("the connection closed"))
    }

    fn start(transport: Transport, requests: Option<mpsc::Sender<Request>>) -> Self {
        let (calls, queued) = mpsc::unbounded_channel();
        let (events, received) = mpsc::unbounded_channel();
        let waiting = Arc::new(Mutex::new(Waiting::default()));
        let descriptor = Arc::new(RwLock::new(None));
        let (lifetime, dropped) = oneshot::channel();
        tokio::spawn(run(
            transport,
            queued,
            events,
            requests.map(|queue| PeerRequests {
                queue,
                replies: calls.clone(),
            }),
            waiting.clone(),
            Arc::clone(&descriptor),
            dropped,
        ));
        Self {
            error_observer: OnceLock::new(),
            descriptor,
            calls,
            waiting: Arc::downgrade(&waiting),
            _close_on_drop: lifetime,
            events: received,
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
        self.observed(method, self.request(method, params).await)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, Error> {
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
        self.calls
            .send(frame.encode())
            .map_err(|_| transport("the connection closed"))?;
        let reply = answered
            .await
            .map_err(|_| transport("the connection closed"))?;
        pending.id = None;
        reply
    }

    /// Calls a method of the contract, with the params and the result the
    /// method table gives it.
    pub async fn call<M: Method>(&self, params: &M::Params) -> Result<M::Result, Error> {
        let result = async {
            let params = serde_json::to_value(params)
                .map_err(|error| Error::Protocol(format!("the params of {}: {error}", M::NAME)))?;
            let result = self.request(M::NAME, params).await?;
            serde_json::from_value(result)
                .map_err(|error| Error::Protocol(format!("the result of {}: {error}", M::NAME)))
        }
        .await;
        self.observed(M::NAME, result)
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

    /// `server.status`: the health of the server.
    pub async fn status(&self) -> Result<ritornel_contract::ServerStatus, Error> {
        self.call::<ServerStatus>(&NoParams {}).await
    }

    /// `servers.list`: every server this one knows, itself included.
    pub async fn servers(&self) -> Result<ritornel_contract::ServersList, Error> {
        self.call::<ServersList>(&NoParams {}).await
    }

    /// `events.subscribe`: asks to be sent events on these topics, and
    /// returns every topic the session then has.
    pub async fn subscribe(&self, topics: &[Topic]) -> Result<Subscriptions, Error> {
        let topics = topics.to_vec();
        self.call::<EventsSubscribe>(&TopicsParams {
            player: None,
            topics,
        })
        .await
    }

    /// `events.unsubscribe`: asks for no more events on these topics, and
    /// returns every topic the session then has. No event on them follows
    /// the response.
    pub async fn unsubscribe(&self, topics: &[Topic]) -> Result<Subscriptions, Error> {
        let topics = topics.to_vec();
        self.call::<EventsUnsubscribe>(&TopicsParams {
            player: None,
            topics,
        })
        .await
    }

    /// `library.create`: creates a library on the server and makes the
    /// server its hub. The key is the command's: sent again with the same
    /// key, the call returns what it returned the first time.
    pub async fn create_library(&self, idempotency_key: Id) -> Result<LibraryCreated, Error> {
        self.call::<LibraryCreate>(&LibraryCreateParams { idempotency_key })
            .await
    }

    /// `sources.list`: every source of the library, with where its root is
    /// on the server.
    pub async fn sources(&self) -> Result<ritornel_contract::SourcesList, Error> {
        self.call::<SourcesList>(&NoParams {}).await
    }

    /// `sources.add`: adds a folder on the server as a named root. The
    /// server only ever reads it.
    pub async fn add_source(
        &self,
        idempotency_key: Id,
        name: &str,
        path: &str,
    ) -> Result<SourceAdded, Error> {
        self.call::<SourcesAdd>(&SourcesAddParams {
            idempotency_key,
            name: name.to_owned(),
            path: path.to_owned(),
        })
        .await
    }

    /// `scan.start`: starts a scan of a source as a job. A source that is
    /// being scanned answers with the job that is running.
    pub async fn start_scan(
        &self,
        idempotency_key: Id,
        source_id: Id,
    ) -> Result<ScanStarted, Error> {
        self.call::<ScanStart>(&ScanStartParams {
            idempotency_key,
            source_id,
        })
        .await
    }

    /// `jobs.list`: the newest jobs, newest first.
    pub async fn jobs(&self) -> Result<ritornel_contract::JobsList, Error> {
        self.call::<JobsList>(&NoParams {}).await
    }

    /// `jobs.get`: one job, with the first of its items that failed.
    pub async fn job(&self, job_id: Id) -> Result<JobDetail, Error> {
        self.call::<JobsGet>(&JobGetParams { job_id }).await
    }

    /// `jobs.cancel`: asks a job to stop.
    pub async fn cancel_job(&self, idempotency_key: Id, job_id: Id) -> Result<JobCancelled, Error> {
        self.call::<JobsCancel>(&JobCancelParams {
            idempotency_key,
            job_id,
        })
        .await
    }

    /// `library.stats`: what the library holds and what the scans made of
    /// it.
    pub async fn library_stats(&self) -> Result<ritornel_contract::LibraryStats, Error> {
        self.call::<LibraryStats>(&NoParams {}).await
    }

    /// `list.open`: resolves a query into a view, and answers with its ID,
    /// its total and the window asked for.
    pub async fn list_open(&self, params: &ListOpenParams) -> Result<ListOpened, Error> {
        self.call::<ListOpen>(params).await
    }

    /// `list.window`: rows of a view, read as the library has them now.
    pub async fn list_window(
        &self,
        view: &str,
        offset: u64,
        limit: u64,
    ) -> Result<ListWindow, Error> {
        let params = ListWindowParams {
            view: view.to_owned(),
            offset,
            limit,
        };
        self.call::<ListWindowCall>(&params).await
    }

    /// `list.sections`: where each letter, year or stretch of time begins.
    pub async fn list_sections(&self, view: &str) -> Result<ListSections, Error> {
        let view = view.to_owned();
        self.call::<ListSectionsCall>(&ViewParams { view }).await
    }

    /// `list.locate`: a row's index, by its ID or the start of its name.
    pub async fn list_locate(&self, params: &ListLocateParams) -> Result<ListLocated, Error> {
        self.call::<ListLocate>(params).await
    }

    /// `list.close`: ends a view.
    pub async fn list_close(&self, view: &str) -> Result<ListClosed, Error> {
        let view = view.to_owned();
        self.call::<ListClose>(&ViewParams { view }).await
    }

    /// `media.token`: the token that reads covers from the query string.
    pub async fn media_token(&self) -> Result<MediaToken, Error> {
        self.call::<MediaTokenCall>(&NoParams {}).await
    }

    /// The next event, waiting until there is one. `None` once the
    /// connection has closed and every event it carried has been read.
    ///
    /// There is no replay: after a lost connection a client connects,
    /// subscribes and reads everything again.
    pub async fn next_event(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    /// The next event if one has arrived, without waiting.
    pub fn try_next_event(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// Takes the events, for a program that reads them on a task of their
    /// own while the client is shared for calls (calls take `&self`, and
    /// reading an event takes `&mut self`). They arrive in the order the
    /// server sent them, and the stream ends when the connection closes,
    /// which is how such a program learns that it has. After this,
    /// [`next_event`](Self::next_event) has nothing more to give.
    pub fn take_events(&mut self) -> UnboundedReceiver<Event> {
        let (_, closed) = mpsc::unbounded_channel();
        std::mem::replace(&mut self.events, closed)
    }
}

/// Owns the transport: sends each call, and hands each frame that arrives
/// to whoever it is for. It ends when the client is dropped or the
/// connection is lost.
async fn run(
    connection: Transport,
    mut calls: UnboundedReceiver<String>,
    events: UnboundedSender<Event>,
    requests: Option<PeerRequests>,
    waiting: Arc<Mutex<Waiting>>,
    descriptor: Arc<RwLock<Option<Descriptor>>>,
    dropped: oneshot::Receiver<()>,
) {
    let (mut writer, mut reader) = connection.split();
    let write = async {
        while let Some(text) = calls.recv().await {
            writer.send(text).await?;
        }
        Ok::<(), Lost>(())
    };
    let read = async {
        while let Some(text) = reader.receive().await {
            let frame = Frame::decode(&text?).map_err(|_| {
                Lost::Protocol("the server sent something that is not a frame".to_owned())
            })?;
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
                                                current.server.server_id == desc.server.server_id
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
                    return Err(Lost::Protocol(
                        "the server answered without a request ID".to_owned(),
                    ));
                }
                Frame::Request(request) => {
                    if let Some(requests) = &requests {
                        requests.deliver(request)?;
                    }
                }
                Frame::Notification(note) if note.method == EVENT_METHOD => {
                    if let Some(event) = note.params.and_then(known) {
                        if let Event::Servers(ref servers) = event
                            && let Some(desc) = descriptor
                                .write()
                                .unwrap_or_else(PoisonError::into_inner)
                                .as_mut()
                        {
                            desc.apply_servers_event(servers);
                        }
                        let _ = events.send(event);
                    }
                }
                _ => {}
            }
        }
        Err::<(), Lost>(Lost::Transport("the connection closed".into()))
    };
    let mut read = pin!(read);
    let lost = tokio::select! {
        result = write => match result {
            // A call that cannot be sent takes nothing from what the server
            // sent before the connection was lost: whatever has come is read.
            Err(lost) => tokio::time::timeout(CLOSE_WAIT, read_out(read.as_mut()))
                .await
                .ok()
                .flatten()
                .or(Some(lost)),
            Ok(()) => None,
        },
        result = &mut read => result.err(),
        _ = dropped => None,
    };
    calls.close();
    if let Some(lost) = lost {
        for (_, pending) in lock(&waiting).answers.drain() {
            let _ = pending.sender.send(Err(lost.clone().into()));
        }
    } else {
        let _ = tokio::time::timeout(CLOSE_WAIT, writer.close()).await;
    }
}

/// Goes on with `read` until nothing more has come, and says how it ended if
/// it did. A task is made to give way after so much in one turn: one that was,
/// with more there to read, goes on in its next.
async fn read_out(mut read: Pin<&mut impl Future<Output = Result<(), Lost>>>) -> Option<Lost> {
    loop {
        let turn = poll_fn(|cx| {
            Poll::Ready(match read.as_mut().poll(cx) {
                Poll::Ready(result) => ControlFlow::Break(result.err()),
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

/// The event these params are, if it is one this program knows.
fn known(params: Value) -> Option<Event> {
    serde_json::from_value(params).ok()
}

#[cfg(test)]
mod tests {
    use futures_util::StreamExt;
    use ritornel_contract::{ClientKind, ErrorCode, Id, RpcError};
    use serde_json::json;
    use tokio::sync::mpsc::{Receiver, Sender};

    use super::*;

    #[test]
    fn a_full_peer_queue_refuses_just_the_new_call() {
        let (queue, mut requests) = mpsc::channel(1);
        let (replies, mut sent) = mpsc::unbounded_channel();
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
                "serverId": Id::from_bytes([0x11; 16]),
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
            "serverId": "11111111-1111-1111-1111-111111111111",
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
                    "serverId": "11111111-1111-1111-1111-111111111111",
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
                    "serverId": "11111111-1111-1111-1111-111111111111",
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
                    "serverId": "11111111-1111-1111-1111-111111111111",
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
                    "hubCapabilities": ["corrections.lookup"],
                }),
            ))
            .await
            .unwrap();
        let mut client = hello_call.await.unwrap();
        assert!(client.can::<LibraryStats>());
        assert!(client.can_feature(Capability::CorrectionsLookup));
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
                            "serverId": "22222222-2222-2222-2222-222222222222",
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
        assert!(matches!(client.next_event().await, Some(Event::Servers(_))));
        assert!(client.can::<LibraryStats>());
        assert!(client.can_feature(Capability::CorrectionsLookup));

        // Hub goes away: forwarded calls and features flip false without a new hello.
        to_client
            .send(
                json!({
                    "jsonrpc": "2.0",
                    "method": "event",
                    "params": {
                        "topic": "servers",
                        "server": {
                            "serverId": "11111111-1111-1111-1111-111111111111",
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
        assert!(matches!(client.next_event().await, Some(Event::Servers(_))));
        assert!(!client.can::<LibraryStats>());
        assert!(!client.can_feature(Capability::CorrectionsLookup));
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
                            "serverId": "11111111-1111-1111-1111-111111111111",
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
                        "hubCapabilities": ["corrections.lookup", "devices"],
                    },
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert!(matches!(client.next_event().await, Some(Event::Servers(_))));
        assert_eq!(client.descriptor().unwrap().server.name, "sat-renamed");
        assert!(client.can::<LibraryStats>());
        assert!(client.can_feature(Capability::CorrectionsLookup));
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
                    "serverId": "11111111-1111-1111-1111-111111111111",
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
                            "serverId": "11111111-1111-1111-1111-111111111111",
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
        assert!(matches!(client.next_event().await, Some(Event::Servers(_))));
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
                            "serverId": "11111111-1111-1111-1111-111111111111",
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
                    "serverId": "11111111-1111-1111-1111-111111111111",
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
        let call = tokio::spawn(async move { (client.status().await, client) });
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
                Event::Servers(event) => Some(event.server.revision),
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
        assert!(matches!(events.recv().await, Some(Event::Servers(_))));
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
}
