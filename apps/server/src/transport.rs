//! What a session's frames travel on, and the one loop that moves them.
//! A transport is a [`Wire`]: the socket, or a pair of channels in memory.
//! Both carry a frame as text and both are run by [`pump`], so whatever is
//! decided here is decided for every transport. See "Transport-neutral
//! dispatcher" in docs/internals/contract.md.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use ritornel_contract::{ErrorCode, ErrorReason, Frame, Request, Response, RpcError};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};

use crate::bounds::{MAX_READS_AT_HUB, MAX_SESSION_SLOW_CALLS, MAX_WAITING_READS};
use crate::dispatch::{Core, Received, is_slow_call};
use crate::session::Session;

/// A data frame or evidence that the peer is still there.
pub(crate) enum Incoming {
    /// A contract frame to dispatch.
    Text(String),
    /// A transport ping or pong.
    Alive,
}

const PING_EVERY: Duration = Duration::from_secs(5);
const SESSION_PING_EVERY: Duration = Duration::from_secs(15);
const SILENT_FOR: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, PartialEq, Eq)]
enum PingMode {
    Session,
    Presence,
}

impl PingMode {
    fn period(self) -> Duration {
        match self {
            Self::Session => SESSION_PING_EVERY,
            Self::Presence => PING_EVERY,
        }
    }
}

async fn silent(session: &Session) {
    let mut heard = session.heartbeat();
    loop {
        let last = *heard.borrow_and_update();
        tokio::select! {
            biased;
            _ = heard.changed() => {}
            () = async {
                match last {
                    Some(at) => tokio::time::sleep_until(at + SILENT_FOR).await,
                    None => std::future::pending().await,
                }
            } => return,
        }
    }
}

/// Something that carries text frames to and from one client.
pub(crate) trait Wire: Send {
    /// The next frame from the client. `None` when the client has gone, or
    /// has sent something the transport itself refuses.
    fn recv(&mut self) -> impl Future<Output = Option<Incoming>> + Send;

    /// Sends a transport heartbeat.
    fn ping(&mut self) -> impl Future<Output = bool> + Send;

    /// Sends one frame to the client. `false` when the client has gone.
    fn send(&mut self, text: String) -> impl Future<Output = bool> + Send;

    /// Tells the client the server is closing, if the transport has a way
    /// to.
    fn close(&mut self) -> impl Future<Output = ()> + Send;
}

/// A [`JoinSet`] whose tasks detach instead of aborting on drop, so an
/// accepted slow call goes on to its end where it is even if the session
/// closes, disconnects, or times out.
struct DetachedSet(JoinSet<()>);

impl Drop for DetachedSet {
    fn drop(&mut self) {
        self.0.detach_all();
    }
}

/// Moves frames between a session and its transport until either side
/// closes.
///
/// Frame size checks and JSON decoding ([`Core::receive`]) run on this task
/// before dispatching each request, matching `Frame::encode` on send. Requests
/// run through [`Core::dispatch_request_async`], which awaits native-async
/// uplink forwarding, remote player and diagnostic routing, outbound HTTP, and
/// session-turn methods on the Tokio runtime and runs blocking disk, device, or
/// database work on Tokio's blocking pool so async workers never stall.
///
/// Ordinary requests on one session run one at a time in arrival order among
/// themselves, while outbound replies, pushed events and outbound pings keep
/// flowing. Once a session has greeted, slow calls ([`is_slow_call`]) start
/// after any earlier ordered call has finished, but later calls may overtake
/// them and two slow calls have no ordering between them; clients must await a
/// slow call's reply before sending a dependent call. Slow calls are bounded
/// per session ([`MAX_SESSION_SLOW_CALLS`]) and across the server
/// (`MAX_SERVER_SLOW_CALLS`) by owned semaphore permits released before the
/// reply is queued, and any accepted slow call detaches on session exit while
/// keeping its server-wide permit until it finishes.
///
/// Reads that could hold up the others ([`Core::reads_beside`]) run one at a
/// time in arrival order as well, but beside the ordered calls: one starts only
/// after any ordered call before it has finished, and later calls may overtake
/// it. They are queued and never refused. A call that must not overtake them
/// ([`Core::follows_reads`]) waits for them all. Up to `MAX_READS_AT_HUB` of those
/// that a satellite sends to its hub ([`Core::goes_with_others`]) are under way at
/// once. They too start, and are answered, in arrival order.
///
/// Whatever this is waiting on, it stops waiting when the session closes.
/// A write to a client that has stopped reading never finishes by itself,
/// and neither that nor anything else here may outlast the server.
pub(crate) async fn pump(core: &Arc<Core>, session: &Arc<Session>, wire: &mut impl Wire) {
    tokio::select! {
        () = silent(session) => (),
        () = exchange_async(
            core,
            session,
            wire,
            MAX_SESSION_SLOW_CALLS,
            Arc::clone(core.slow_calls()),
            Core::dispatch_request_async,
        ) => (),
    }
}

#[cfg(test)]
pub(crate) async fn pump_with<W, F>(
    core: &Arc<Core>,
    session: &Arc<Session>,
    wire: &mut W,
    answer: F,
) where
    W: Wire,
    F: Fn(&Core, &Session, Request) -> Frame + Send + Sync + Clone + 'static,
{
    tokio::select! {
        () = silent(session) => (),
        () = exchange_with(
            core,
            session,
            wire,
            MAX_SESSION_SLOW_CALLS,
            Arc::clone(core.slow_calls()),
            answer,
        ) => (),
    }
}

async fn finish_serial(serial: &mut Option<JoinHandle<()>>) -> Result<(), tokio::task::JoinError> {
    match serial.as_mut() {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

/// Starts a call, and waits until it stands in line at `Session::upstream`, before the
/// call that is started after it. It is there after one poll: that takes one unit of
/// the task's cooperative budget, which even one it inherits has left, and nothing is
/// awaited before (`Core::dispatch_call_async`).
async fn start_in_turn<T: Send + 'static>(
    call: impl Future<Output = T> + Send + 'static,
) -> JoinHandle<T> {
    let (begun, has_begun) = tokio::sync::oneshot::channel::<()>();
    let started = tokio::spawn(async move {
        let mut call = std::pin::pin!(call);
        let first = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
        drop(begun);
        match first {
            Poll::Ready(done) => done,
            Poll::Pending => call.await,
        }
    });
    let _ = has_begun.await;
    started
}

#[cfg(test)]
async fn exchange_with<W, F>(
    core: &Arc<Core>,
    session: &Arc<Session>,
    wire: &mut W,
    max_session_slow: usize,
    server_permits: Arc<Semaphore>,
    answer: F,
) where
    W: Wire,
    F: Fn(&Core, &Session, Request) -> Frame + Send + Sync + Clone + 'static,
{
    exchange_async(
        core,
        session,
        wire,
        max_session_slow,
        server_permits,
        move |core, session, request| {
            let answer = answer.clone();
            let id = request.id.clone();
            async move {
                match tokio::task::spawn_blocking(move || answer(&core, &session, request)).await {
                    Ok(reply) => reply,
                    Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
                    Err(_) => Frame::Response(Response {
                        id: Some(id),
                        outcome: Err(RpcError::new(
                            ErrorCode::Unavailable,
                            "the server is stopping",
                        )),
                    }),
                }
            }
        },
    )
    .await;
}

async fn exchange_async<W, F, Fut>(
    core: &Arc<Core>,
    session: &Arc<Session>,
    wire: &mut W,
    max_session_slow: usize,
    server_permits: Arc<Semaphore>,
    answer: F,
) where
    W: Wire,
    F: Fn(Arc<Core>, Arc<Session>, Request) -> Fut + Send + Sync + Clone + 'static,
    Fut: Future<Output = Frame> + Send + 'static,
{
    let presence = session.heartbeat();
    let mut ping: Option<(PingMode, tokio::time::Interval)> = None;
    let closed = session.closed();
    tokio::pin!(closed);
    let session_permits = Arc::new(Semaphore::new(max_session_slow));
    let mut serial: Option<JoinHandle<()>> = None;
    let mut concurrent = DetachedSet(JoinSet::new());
    // The reads that run beside the ordered calls, oldest first, each with whether
    // others may run with it, and those that wait for them.
    let mut reading: VecDeque<(bool, JoinHandle<_>)> = VecDeque::new();
    let mut waiting: VecDeque<Request> = VecDeque::new();
    // A call that waits for all of them. Nothing is read while there is one.
    let mut held: Option<Incoming> = None;
    let begin = |request: Request, permits: Option<_>| {
        let guard = core.enter_in_flight();
        let (core, session, answer) = (Arc::clone(core), Arc::clone(session), answer.clone());
        async move {
            let _guard = guard;
            // Rebind after `_guard` so these drop before releasing the
            // in-flight slot.
            let (core, session, answer) = (core, session, answer);
            let reply = answer(core, Arc::clone(&session), request).await;
            // Free permits before queuing the reply so the caller can
            // reuse the slot as soon as it receives the response.
            drop(permits);
            session.reply(reply);
        }
    };
    // Whether the client can still be told that the server is closing.
    let goodbye = loop {
        if !matches!(ping, Some((PingMode::Presence, _))) {
            let wanted = if presence.borrow().is_some() {
                Some(PingMode::Presence)
            } else if session.greeted() {
                Some(PingMode::Session)
            } else {
                None
            };
            if let Some(mode) = wanted
                && ping.as_ref().map(|(current, _)| *current) != Some(mode)
            {
                let mut interval = tokio::time::interval(mode.period());
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                interval.reset();
                ping = Some((mode, interval));
            }
        }
        // Neither a read nor a held call starts once the session has closed.
        if session.is_closed() {
            break true;
        }
        while let Some(joins) = waiting
            .front()
            .map(|read| core.goes_with_others(&read.method))
            && reading.len() < MAX_READS_AT_HUB
            && reading.back().is_none_or(|(joined, _)| *joined && joins)
            && let Some(request) = waiting.pop_front()
        {
            let guard = core.enter_in_flight();
            let reply = answer(Arc::clone(core), Arc::clone(session), request);
            let read = start_in_turn(async move { (reply.await, guard) }).await;
            reading.push_back((joins, read));
        }
        let room = waiting.len() < MAX_WAITING_READS;
        tokio::select! {
            () = &mut closed => break true,
            _ = async {
                match ping.as_mut() {
                    Some((_, interval)) => interval.tick().await,
                    None => std::future::pending().await,
                }
            }, if ping.is_some() => {
                tokio::select! {
                    () = &mut closed => break false,
                    sent = wire.ping() => if !sent { break false; },
                }
            }
            // A call that panicked ends its session, and no other.
            received = finish_serial(&mut serial), if serial.is_some() => {
                serial = None;
                if received.is_err() {
                    break false;
                }
            }
            Some(finished) = concurrent.0.join_next(), if !concurrent.0.is_empty() => {
                if finished.is_err() {
                    break false;
                }
            }
            // Only the oldest is answered, whichever is done first.
            read = async {
                match reading.front_mut() {
                    Some((_, read)) => read.await,
                    None => std::future::pending().await,
                }
            }, if !reading.is_empty() => {
                reading.pop_front();
                let Ok((reply, _guard)) = read else { break false };
                session.reply(reply);
            }
            // The held call is taken and given in one poll, so it cannot be lost.
            message = async {
                match held.take() {
                    Some(call) => Some(call),
                    None => wire.recv().await,
                }
            }, if serial.is_none() && room && (held.is_none() || reading.is_empty()) => {
                let Some(message) = message else { break false };
                session.heard();
                let Incoming::Text(text) = message else { continue };
                let request = match core.receive(session, &text) {
                    Received::Request(request) => request,
                    Received::Handled => continue,
                    Received::Refused => break false,
                };
                if session.greeted() && core.reads_beside(&request.method) {
                    waiting.push_back(request);
                    continue;
                }
                if !reading.is_empty() && core.follows_reads(&request) {
                    held = Some(Incoming::Text(text));
                    continue;
                }
                let slow = session.greeted() && is_slow_call(&request.method);
                let permits = if slow {
                    let acquired = Arc::clone(&session_permits)
                        .try_acquire_owned()
                        .ok()
                        .and_then(|session_permit| {
                            Arc::clone(&server_permits)
                                .try_acquire_owned()
                                .ok()
                                .map(|server_permit| (session_permit, server_permit))
                        });
                    let Some(permits) = acquired else {
                        session.reply(Frame::Response(Response {
                            id: Some(request.id),
                            outcome: Err(RpcError::new(
                                ErrorCode::Unavailable,
                                "too many slow calls are already under way",
                            )
                            .with_reason(ErrorReason::TooManyCalls)),
                        }));
                        continue;
                    };
                    Some(permits)
                } else {
                    None
                };
                if slow {
                    concurrent.0.spawn(begin(request, permits));
                } else {
                    serial = Some(tokio::spawn(begin(request, None)));
                }
            }
            frame = session.next() => {
                let Some(frame) = frame else { break true };
                tokio::select! {
                    // The client is not reading, so there is no telling it
                    // anything.
                    () = &mut closed => break false,
                    sent = wire.send(frame.encode()) => {
                        if !sent {
                            break false;
                        }
                    }
                }
            }
        }
    };
    if goodbye {
        // Said if it can be said at once. A goodbye is not worth waiting
        // for either.
        let _ = tokio::time::timeout(Duration::ZERO, wire.close()).await;
    }
}

/// Waits for every task in `tasks` to end, for at most `grace`, and then
/// ends those that are left and waits for them to be gone. When this
/// returns none of them is running. `true` if they all ended by themselves.
pub(crate) async fn end_within(tasks: &mut JoinSet<()>, grace: Duration) -> bool {
    let ended = async { while tasks.join_next().await.is_some() {} };
    let by_themselves = tokio::time::timeout(grace, ended).await.is_ok();
    if !by_themselves {
        tasks.shutdown().await;
    }
    by_themselves
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

    use ritornel_contract::{Event, RequestId, Topic};
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use crate::dispatch::is_heavy_read;
    use crate::session::SessionGrant;

    use super::*;

    /// What may pass a satellite's reads, and what waits for them.
    mod satellite;

    /// Says when it has been dropped.
    struct Gone(Arc<AtomicBool>);

    impl Drop for Gone {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct ChannelWire {
        incoming: mpsc::Receiver<Incoming>,
        outgoing: mpsc::Sender<String>,
    }

    impl Wire for ChannelWire {
        async fn recv(&mut self) -> Option<Incoming> {
            self.incoming.recv().await
        }

        async fn ping(&mut self) -> bool {
            true
        }

        async fn send(&mut self, text: String) -> bool {
            self.outgoing.send(text).await.is_ok()
        }

        async fn close(&mut self) {}
    }

    fn req(id: i64, method: &str) -> Incoming {
        Incoming::Text(
            Frame::Request(Request {
                id: RequestId::Number(id),
                method: method.to_owned(),
                params: Some(json!({})),
            })
            .encode(),
        )
    }

    fn ok_frame(id: RequestId, value: Value) -> Frame {
        Frame::Response(Response {
            id: Some(id),
            outcome: Ok(value),
        })
    }

    async fn next_frame(outgoing: &mut mpsc::Receiver<String>) -> Frame {
        let text = tokio::time::timeout(Duration::from_secs(60), outgoing.recv())
            .await
            .expect("frame arrived in time")
            .expect("wire still open");
        Frame::decode(&text).unwrap()
    }

    #[tokio::test]
    async fn tasks_that_end_in_time_are_waited_for_and_the_rest_are_ended() {
        let mut tasks = JoinSet::new();
        tasks.spawn(async {});
        assert!(end_within(&mut tasks, Duration::from_secs(60)).await);

        // One that would never end by itself.
        let gone = Arc::new(AtomicBool::new(false));
        let held = Gone(Arc::clone(&gone));
        tasks.spawn(async {});
        tasks.spawn(async move {
            let _held = held;
            std::future::pending::<()>().await;
        });
        assert!(!end_within(&mut tasks, Duration::from_millis(20)).await);
        // It is not left running: it is gone, with what it held.
        assert!(gone.load(Ordering::SeqCst));
        assert!(tasks.is_empty());
    }

    #[tokio::test]
    async fn ordered_calls_run_one_at_a_time_in_arrival_order() {
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();

        let (to_server, incoming) = mpsc::channel(16);
        let (outgoing, mut from_server) = mpsc::channel(16);
        let mut wire = ChannelWire { incoming, outgoing };

        let (first_entered_tx, mut first_entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let events_log = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));

        let pump = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session);
            let events_log = Arc::clone(&events_log);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire,
                    2,
                    Arc::new(Semaphore::new(4)),
                    move |_, _, request| {
                        if request.id == RequestId::Number(1) {
                            events_log.lock().unwrap().push("start-1");
                            let _ = first_entered_tx.send(());
                            let _ = release_rx.lock().unwrap().recv();
                            events_log.lock().unwrap().push("end-1");
                        } else {
                            events_log.lock().unwrap().push("start-2");
                            events_log.lock().unwrap().push("end-2");
                        }
                        ok_frame(request.id, json!({}))
                    },
                )
                .await;
            }
        });

        to_server.send(req(1, "devices.get")).await.unwrap();
        to_server.send(req(2, "devices.list")).await.unwrap();
        first_entered_rx.recv().await.unwrap();
        // While call 1 is blocked, call 2 has not started.
        assert_eq!(*events_log.lock().unwrap(), ["start-1"]);

        release_tx.send(()).unwrap();
        let Frame::Response(first) = next_frame(&mut from_server).await else {
            panic!("expected first response");
        };
        assert_eq!(first.id, Some(RequestId::Number(1)));
        let Frame::Response(second) = next_frame(&mut from_server).await else {
            panic!("expected second response");
        };
        assert_eq!(second.id, Some(RequestId::Number(2)));
        assert_eq!(
            *events_log.lock().unwrap(),
            ["start-1", "end-1", "start-2", "end-2"]
        );

        drop(to_server);
        pump.await.unwrap();
    }

    #[tokio::test]
    async fn a_slow_call_does_not_block_other_calls_or_events_on_the_same_session() {
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();
        session.subscribe(&[Topic::Players]);

        let (to_server, incoming) = mpsc::channel(16);
        let (outgoing, mut from_server) = mpsc::channel(16);
        let mut wire = ChannelWire { incoming, outgoing };

        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        let pump = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire,
                    2,
                    Arc::new(Semaphore::new(4)),
                    move |_, _, request| {
                        if request.method == "devices.eject" {
                            let _ = entered_tx.send(());
                            let _ = release_rx.lock().unwrap().recv();
                        }
                        ok_frame(request.id, json!({ "method": request.method }))
                    },
                )
                .await;
            }
        });

        to_server.send(req(1, "devices.eject")).await.unwrap();
        entered_rx.recv().await.unwrap();

        // Ordered calls and pushed events flow while the eject is still blocked.
        to_server.send(req(2, "devices.get")).await.unwrap();
        let Frame::Response(reply) = next_frame(&mut from_server).await else {
            panic!("expected response to devices.get");
        };
        assert_eq!(reply.id, Some(RequestId::Number(2)));
        assert_eq!(reply.outcome.unwrap(), json!({ "method": "devices.get" }));

        session.publish(Event::Players);
        let Frame::Notification(note) = next_frame(&mut from_server).await else {
            panic!("expected pushed event during slow call");
        };
        assert_eq!(note.method, ritornel_contract::EVENT_METHOD);

        release_tx.send(()).unwrap();
        let Frame::Response(eject_reply) = next_frame(&mut from_server).await else {
            panic!("expected response to devices.eject");
        };
        assert_eq!(eject_reply.id, Some(RequestId::Number(1)));
        assert_eq!(
            eject_reply.outcome.unwrap(),
            json!({ "method": "devices.eject" })
        );

        drop(to_server);
        pump.await.unwrap();
    }

    #[tokio::test]
    async fn pushed_events_are_sent_while_an_ordered_call_is_running() {
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();
        session.subscribe(&[Topic::Players]);

        let (to_server, incoming) = mpsc::channel(16);
        let (outgoing, mut from_server) = mpsc::channel(16);
        let mut wire = ChannelWire { incoming, outgoing };

        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        let pump = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire,
                    2,
                    Arc::new(Semaphore::new(4)),
                    move |_, _, request| {
                        let _ = entered_tx.send(());
                        let _ = release_rx.lock().unwrap().recv();
                        ok_frame(request.id, json!({}))
                    },
                )
                .await;
            }
        });

        to_server.send(req(1, "devices.get")).await.unwrap();
        entered_rx.recv().await.unwrap();

        session.publish(Event::Players);
        let Frame::Notification(note) = next_frame(&mut from_server).await else {
            panic!("expected pushed event during serial call");
        };
        assert_eq!(note.method, ritornel_contract::EVENT_METHOD);

        release_tx.send(()).unwrap();
        let Frame::Response(reply) = next_frame(&mut from_server).await else {
            panic!("expected response to serial call");
        };
        assert_eq!(reply.id, Some(RequestId::Number(1)));

        drop(to_server);
        pump.await.unwrap();
    }

    #[tokio::test]
    async fn too_many_concurrent_slow_calls_are_refused_without_blocking_ordered_calls() {
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();

        let (to_server, incoming) = mpsc::channel(16);
        let (outgoing, mut from_server) = mpsc::channel(16);
        let mut wire = ChannelWire { incoming, outgoing };

        let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        let pump = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire,
                    1,
                    Arc::new(Semaphore::new(4)),
                    move |_, _, request| {
                        if request.id == RequestId::Number(1) {
                            let _ = entered_tx.send(());
                            let _ = release_rx.lock().unwrap().recv();
                        }
                        ok_frame(request.id, json!({}))
                    },
                )
                .await;
            }
        });

        to_server.send(req(1, "devices.eject")).await.unwrap();
        entered_rx.recv().await.unwrap();

        // Second slow call past the cap is refused immediately.
        to_server.send(req(2, "devices.forget")).await.unwrap();
        let Frame::Response(refused) = next_frame(&mut from_server).await else {
            panic!("expected refusal past concurrent slow-call cap");
        };
        assert_eq!(refused.id, Some(RequestId::Number(2)));
        let error = refused.outcome.unwrap_err();
        assert_eq!(error.kind(), ErrorCode::Unavailable);
        assert_eq!(
            error.data.details.get("reason"),
            Some(&json!("too_many_calls"))
        );

        // Ordered calls still go through while the concurrent slot is full.
        to_server.send(req(3, "devices.get")).await.unwrap();
        let Frame::Response(ordered) = next_frame(&mut from_server).await else {
            panic!("expected ordered response");
        };
        assert_eq!(ordered.id, Some(RequestId::Number(3)));
        assert!(ordered.outcome.is_ok());

        // Once the first slow call replies, its permit is already free.
        release_tx.send(()).unwrap();
        let Frame::Response(first) = next_frame(&mut from_server).await else {
            panic!("expected first slow call response");
        };
        assert_eq!(first.id, Some(RequestId::Number(1)));
        assert!(first.outcome.is_ok());

        to_server.send(req(4, "devices.eject")).await.unwrap();
        let Frame::Response(fourth) = next_frame(&mut from_server).await else {
            panic!("expected reused slot response");
        };
        assert_eq!(fourth.id, Some(RequestId::Number(4)));
        assert!(fourth.outcome.is_ok());

        drop(to_server);
        pump.await.unwrap();
    }

    #[tokio::test]
    async fn a_slow_call_pipelined_after_hello_waits_for_hello() {
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let session = core.open_session(SessionGrant::OWNER).unwrap();

        let (to_server, incoming) = mpsc::channel(16);
        let (outgoing, mut from_server) = mpsc::channel(16);
        let mut wire = ChannelWire { incoming, outgoing };

        let (hello_entered_tx, mut hello_entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));

        let pump = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire,
                    2,
                    Arc::new(Semaphore::new(4)),
                    move |_, session, request| {
                        if request.method == "server.hello" {
                            let _ = hello_entered_tx.send(());
                            let _ = release_rx.lock().unwrap().recv();
                            session.greet();
                            ok_frame(request.id, json!({ "greeted": true }))
                        } else {
                            ok_frame(request.id, json!({ "greeted": session.greeted() }))
                        }
                    },
                )
                .await;
            }
        });

        to_server.send(req(1, "server.hello")).await.unwrap();
        to_server.send(req(2, "devices.eject")).await.unwrap();
        hello_entered_rx.recv().await.unwrap();
        release_tx.send(()).unwrap();

        let Frame::Response(first) = next_frame(&mut from_server).await else {
            panic!("expected hello reply first");
        };
        assert_eq!(first.id, Some(RequestId::Number(1)));
        let Frame::Response(second) = next_frame(&mut from_server).await else {
            panic!("expected slow call reply second");
        };
        assert_eq!(second.id, Some(RequestId::Number(2)));
        assert_eq!(second.outcome.unwrap(), json!({ "greeted": true }));

        drop(to_server);
        pump.await.unwrap();
    }

    #[tokio::test]
    async fn a_panicking_ordered_call_ends_its_session() {
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();

        let (to_server, incoming) = mpsc::channel(16);
        let (outgoing, _from_server) = mpsc::channel(16);
        let mut wire = ChannelWire { incoming, outgoing };

        let pump = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire,
                    2,
                    Arc::new(Semaphore::new(4)),
                    |_, _, _| panic!("simulated panic in ordered handler"),
                )
                .await;
            }
        });

        to_server.send(req(1, "devices.get")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), pump)
            .await
            .expect("session ended after ordered handler panic")
            .unwrap();
    }

    #[tokio::test]
    async fn a_panicking_concurrent_call_ends_its_session() {
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();

        let (to_server, incoming) = mpsc::channel(16);
        let (outgoing, _from_server) = mpsc::channel(16);
        let mut wire = ChannelWire { incoming, outgoing };

        let pump = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire,
                    2,
                    Arc::new(Semaphore::new(4)),
                    |_, _, _| panic!("simulated panic in concurrent handler"),
                )
                .await;
            }
        });

        to_server.send(req(1, "devices.eject")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), pump)
            .await
            .expect("session ended after handler panic")
            .unwrap();
    }

    /// A greeted session whose heavy reads each wait to be let go, by ID.
    struct Reads {
        core: Arc<Core>,
        session: Arc<Session>,
        to_server: mpsc::Sender<Incoming>,
        from_server: mpsc::Receiver<String>,
        started: mpsc::UnboundedReceiver<i64>,
        /// Dropping one lets its read go as well, so a failed test ends.
        gates: HashMap<i64, std::sync::mpsc::Sender<()>>,
        pump: JoinHandle<()>,
        _scratch: crate::testing::Scratch,
    }

    impl Reads {
        fn open(gated: std::ops::Range<i64>) -> Self {
            let (core, scratch) = crate::testing::core();
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            session.greet();
            let (to_server, incoming) = mpsc::channel(64);
            let (outgoing, from_server) = mpsc::channel(64);
            let (started_tx, started) = mpsc::unbounded_channel();
            let (gates, waits): (HashMap<_, _>, HashMap<_, _>) = gated
                .map(|id| {
                    let (open, wait) = std::sync::mpsc::channel::<()>();
                    ((id, open), (id, wait))
                })
                .unzip();
            let waits = Arc::new(std::sync::Mutex::new(waits));
            let pump = tokio::spawn({
                let (core, session) = (Arc::clone(&core), Arc::clone(&session));
                let mut wire = ChannelWire { incoming, outgoing };
                async move {
                    pump_with(&core, &session, &mut wire, move |_, _, request| {
                        let RequestId::Number(id) = request.id else {
                            panic!("a test's IDs are numbers");
                        };
                        let _ = started_tx.send(id);
                        let wait = waits.lock().unwrap().remove(&id);
                        if let Some(wait) = wait {
                            let _ = wait.recv();
                        }
                        ok_frame(request.id, json!({}))
                    })
                    .await;
                }
            });
            Self {
                core,
                session,
                to_server,
                from_server,
                started,
                gates,
                pump,
                _scratch: scratch,
            }
        }

        async fn send(&self, id: i64, method: &str) {
            self.to_server.send(req(id, method)).await.unwrap();
        }

        async fn started(&mut self) -> i64 {
            tokio::time::timeout(Duration::from_secs(60), self.started.recv())
                .await
                .expect("a call started in time")
                .unwrap()
        }

        /// The ID of the next reply, which is no refusal.
        async fn answered(&mut self) -> i64 {
            match next_frame(&mut self.from_server).await {
                Frame::Response(Response {
                    id: Some(RequestId::Number(id)),
                    outcome: Ok(_),
                }) => id,
                other => panic!("expected an answer, not {other:?}"),
            }
        }

        fn let_go(&mut self, id: i64) {
            self.gates.remove(&id);
        }
    }

    #[tokio::test]
    async fn later_calls_overtake_heavy_reads() {
        let mut reads = Reads::open(1..2);
        reads.send(1, "library.stats").await;
        reads.send(2, "playback.pause").await;
        reads.send(3, "albums.list").await;
        assert_eq!(reads.answered().await, 2);
        assert_eq!(reads.answered().await, 3);
        reads.let_go(1);
        assert_eq!(reads.answered().await, 1);
    }

    #[tokio::test]
    async fn heavy_read_waits_for_the_ordered_call_before_it() {
        let mut reads = Reads::open(1..2);
        reads.send(1, "library.setRating").await;
        reads.send(2, "library.stats").await;
        assert_eq!(reads.started().await, 1);
        assert!(reads.started.try_recv().is_err());
        reads.let_go(1);
        assert_eq!(reads.answered().await, 1);
        assert_eq!(reads.answered().await, 2);
    }

    #[tokio::test]
    async fn library_change_waits_for_every_heavy_read_before_it() {
        let mut reads = Reads::open(1..4);
        reads.send(1, "library.stats").await;
        reads.send(2, "history.songs").await;
        reads.send(3, "history.span").await;
        reads.send(4, "library.setRating").await;
        for id in 1..4 {
            reads.let_go(id);
            assert_eq!(reads.answered().await, id);
        }
        assert_eq!(reads.answered().await, 4);
        let mut order = Vec::new();
        for _ in 0..4 {
            order.push(reads.started().await);
        }
        assert_eq!(order.last(), Some(&4));
    }

    #[tokio::test(start_paused = true)]
    async fn heavy_reads_are_queued_and_answered_in_order() {
        let unread = 8;
        let count = 1 + (MAX_WAITING_READS + unread) as i64;
        let (core, _scratch) = crate::testing::core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();
        let (to_server, incoming) = mpsc::channel(64);
        let (outgoing, mut from_server) = mpsc::channel(64);
        let methods = ["history.songs", "library.stats", "library.search"];
        for id in 0..count {
            let read = req(id, methods[id as usize % 3]);
            to_server.send(read).await.unwrap();
        }
        // Behind more reads than may wait, so it is not read before room is made.
        to_server.send(req(count, "playback.get")).await.unwrap();
        let started = Arc::new(std::sync::Mutex::new(Vec::new()));
        let may_end = Arc::new(Semaphore::new(0));
        let answer = {
            let (started, may_end) = (Arc::clone(&started), Arc::clone(&may_end));
            move |_, _, request: Request| {
                started.lock().unwrap().push(request.id.clone());
                let may_end = Arc::clone(&may_end);
                async move {
                    if is_heavy_read(&request.method) {
                        may_end.acquire().await.unwrap().forget();
                    }
                    ok_frame(request.id, json!({}))
                }
            }
        };
        let pump = tokio::spawn(async move {
            let mut wire = ChannelWire { incoming, outgoing };
            let permits = Arc::clone(core.slow_calls());
            exchange_async(&core, &session, &mut wire, 1, permits, answer).await;
        });
        for ended in 0..=count {
            // sleep: the paused clock moves on once every task can only wait.
            tokio::time::sleep(Duration::from_millis(1)).await;
            let mut started = started.lock().unwrap().clone();
            let playback = started
                .iter()
                .position(|id| *id == RequestId::Number(count));
            // The unread ones find places first, and playback needs one more.
            assert_eq!(playback.is_some(), ended > unread as i64, "{ended} ended");
            playback.map(|at| started.remove(at));
            let reads = 0..count.min(ended + 1);
            assert_eq!(started, reads.map(RequestId::Number).collect::<Vec<_>>());
            may_end.add_permits(1);
        }
        let mut answered = Vec::new();
        for _ in 0..=count {
            let Frame::Response(reply) = next_frame(&mut from_server).await else {
                panic!("expected a reply");
            };
            answered.extend(reply.id.filter(|id| *id != RequestId::Number(count)));
        }
        assert_eq!(
            answered,
            (0..count).map(RequestId::Number).collect::<Vec<_>>()
        );
        drop(to_server);
        pump.await.unwrap();
    }

    /// The read under way closes its session as it ends, so the pump finds both
    /// at once, with another read or a change waiting for the read.
    #[tokio::test]
    async fn nothing_that_waits_starts_in_a_session_that_has_closed() {
        for round in 0..64 {
            let (core, _scratch) = crate::testing::core();
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            session.greet();
            let (to_server, incoming) = mpsc::channel(2);
            let (outgoing, _from_server) = mpsc::channel(2);
            let waits = ["history.songs", "library.setRating"][round % 2];
            to_server.send(req(1, "library.stats")).await.unwrap();
            to_server.send(req(2, waits)).await.unwrap();
            let started = Arc::new(std::sync::Mutex::new(Vec::new()));
            let answer = {
                let (started, to_server) = (Arc::clone(&started), to_server.clone());
                move |_, session: Arc<Session>, request: Request| {
                    started.lock().unwrap().push(request.id.clone());
                    let to_server = to_server.clone();
                    async move {
                        // Until the pump has taken what waits.
                        while to_server.capacity() < to_server.max_capacity() {
                            tokio::task::yield_now().await;
                        }
                        session.close();
                        ok_frame(request.id, json!({}))
                    }
                }
            };
            let mut wire = ChannelWire { incoming, outgoing };
            let permits = Arc::clone(core.slow_calls());
            exchange_async(&core, &session, &mut wire, 1, permits, answer).await;
            // Whatever the pump began has run by then.
            core.wait_in_flight().await;
            assert_eq!(*started.lock().unwrap(), [RequestId::Number(1)], "{waits}");
        }
    }

    #[tokio::test]
    async fn heavy_reads_that_have_not_started_end_with_their_session() {
        let mut reads = Reads::open(1..4);
        for id in 1..4 {
            reads.send(id, "library.stats").await;
        }
        reads.send(4, "playback.get").await;
        assert_eq!(reads.answered().await, 4);
        reads.session.close();
        reads.pump.await.unwrap();
        reads.gates.clear();
        tokio::time::timeout(Duration::from_secs(60), reads.core.wait_in_flight())
            .await
            .expect("only what had started is waited for");
        let mut started = vec![reads.started.recv().await, reads.started.recv().await];
        started.sort_unstable();
        assert_eq!(started, [Some(1), Some(4)]);
        assert_eq!(reads.started.recv().await, None, "another read started");
    }

    /// What a connection may be asked in the tests below.
    #[derive(Clone, Copy, PartialEq)]
    enum Asked {
        Heavy(&'static str),
        Ordered(&'static str),
        Playback,
        Change,
    }

    impl Asked {
        fn method(self) -> &'static str {
            match self {
                Self::Heavy(method) | Self::Ordered(method) => method,
                Self::Playback => "playback.pause",
                Self::Change => "library.setRating",
            }
        }
    }

    /// Numbers that look random and are the same for one seed (SplitMix64).
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, bound: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) % bound as u64) as usize
        }
    }

    /// Reads, changes and playback in a random order, each answered when chance
    /// lets it go, over a library that others change as well. A read answers with
    /// the revision it began at. Half of the connections end on the way, at either
    /// side.
    async fn answer_random_calls(on_satellite: bool) {
        const CALLS: i64 = 60;
        let heavy: Vec<_> = ritornel_contract::METHODS
            .iter()
            .map(|row| row.name)
            .filter(|method| is_heavy_read(method))
            .collect();
        let most = if on_satellite { MAX_READS_AT_HUB } else { 1 };
        for seed in 0..100 {
            let mut dice = Dice(seed);
            let asked: Vec<_> = (0..CALLS)
                .map(|_| match dice.below(10) {
                    0..5 => Asked::Heavy(heavy[dice.below(heavy.len())]),
                    5..7 => Asked::Ordered(["albums.list", "artists.get"][dice.below(2)]),
                    7 => Asked::Playback,
                    _ => Asked::Change,
                })
                .collect();
            let (core, _scratch) = crate::testing::core();
            if on_satellite {
                core.link_for_test();
            }
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            session.greet();
            let (to_server, incoming) = mpsc::channel(CALLS as usize);
            let (outgoing, mut from_server) = mpsc::channel(CALLS as usize);
            let revision = Arc::new(AtomicI64::new(0));
            let running = Arc::new(std::sync::Mutex::new(Vec::new()));
            let (mut gates, waits): (Vec<_>, Vec<_>) = asked
                .iter()
                .map(|_| {
                    let (open, wait) = std::sync::mpsc::channel::<()>();
                    (Some(open), std::sync::Mutex::new(wait))
                })
                .unzip();
            let pump = tokio::spawn({
                let (core, session) = (Arc::clone(&core), Arc::clone(&session));
                let (asked, waits) = (asked.clone(), Arc::new(waits));
                let (revision, running) = (Arc::clone(&revision), Arc::clone(&running));
                let mut wire = ChannelWire { incoming, outgoing };
                async move {
                    let slow_calls = Arc::clone(core.slow_calls());
                    exchange_async(
                        &core,
                        &session,
                        &mut wire,
                        2,
                        slow_calls,
                        move |_, _, request| {
                            let RequestId::Number(id) = request.id else {
                                panic!("a test's IDs are numbers");
                            };
                            let call = asked[id as usize];
                            assert_eq!(request.method, call.method(), "seed {seed}");
                            {
                                let mut running = running.lock().unwrap();
                                running.push(call);
                                let heavy = running.iter().filter(|c| matches!(c, Asked::Heavy(_)));
                                let heavy = heavy.count();
                                assert!(heavy <= most, "seed {seed}");
                                // On a satellite every read runs where a heavy one does.
                                let is_beside = |c: &&Asked| match c {
                                    Asked::Ordered(_) => on_satellite,
                                    call => matches!(call, Asked::Heavy(_)),
                                };
                                let reads = running.iter().filter(is_beside).count();
                                assert!(reads <= most, "seed {seed}");
                                assert!(running.len() <= reads + 1, "seed {seed}");
                            }
                            let began = revision.load(Ordering::SeqCst);
                            let (waits, revision) = (Arc::clone(&waits), Arc::clone(&revision));
                            let running = Arc::clone(&running);
                            let answer = move || {
                                let _ = waits[id as usize].lock().unwrap().recv();
                                let at = match call {
                                    Asked::Change => revision.fetch_add(1, Ordering::SeqCst) + 1,
                                    _ => began,
                                };
                                let mut running = running.lock().unwrap();
                                let ended = running.iter().position(|c| *c == call).unwrap();
                                running.remove(ended);
                                ok_frame(request.id, json!(at))
                            };
                            async move { tokio::task::spawn_blocking(answer).await.unwrap() }
                        },
                    )
                    .await;
                }
            });

            let lost = (seed % 2 == 1).then(|| dice.below(CALLS as usize));
            let mut held: Vec<usize> = Vec::new();
            for (id, call) in asked.iter().enumerate() {
                if lost == Some(id) {
                    break;
                }
                to_server.send(req(id as i64, call.method())).await.unwrap();
                held.push(id);
                while !held.is_empty() && dice.below(3) > 0 {
                    gates[held.swap_remove(dice.below(held.len()))] = None;
                    if dice.below(4) == 0 {
                        revision.fetch_add(1, Ordering::SeqCst);
                    }
                    tokio::task::yield_now().await;
                }
            }
            if lost.is_some() {
                if seed % 4 == 1 {
                    drop(to_server);
                    gates.clear();
                } else {
                    session.close();
                }
                pump.await.unwrap();
                core.close_session(&session);
                gates.clear();
            } else {
                while !held.is_empty() {
                    gates[held.swap_remove(dice.below(held.len()))] = None;
                }
                let mut answered: Vec<(usize, i64)> = Vec::new();
                while answered.len() < asked.len() {
                    let Frame::Response(Response {
                        id: Some(RequestId::Number(id)),
                        outcome: Ok(at),
                    }) = next_frame(&mut from_server).await
                    else {
                        panic!("seed {seed}: refused");
                    };
                    let (id, at) = (id as usize, at.as_i64().unwrap());
                    for &(before, was) in &answered {
                        assert_ne!(before, id, "seed {seed}: answered twice");
                        let (one, other) = (asked[before], asked[id]);
                        // Only a heavy read is overtaken, and by no change. On a
                        // satellite any read is, but by no other read.
                        let may_overtake = match (one, other) {
                            (Asked::Playback, Asked::Heavy(_)) => true,
                            (Asked::Playback, Asked::Ordered(_)) => on_satellite,
                            (Asked::Ordered(_), Asked::Heavy(_)) => !on_satellite,
                            _ => false,
                        };
                        assert!(
                            may_overtake || before < id,
                            "seed {seed}: {before} over {id}"
                        );
                        // Nothing after the answer to a change is from before it,
                        // and what is read again is never older.
                        if one == Asked::Change || one.method() == other.method() {
                            assert!(was <= at, "seed {seed}: {id} is older than {before}");
                        }
                    }
                    answered.push((id, at));
                }
                drop(to_server);
                pump.await.unwrap();
            }
            // Whatever began has ended, and what had not began never does.
            tokio::time::timeout(Duration::from_secs(60), core.wait_in_flight())
                .await
                .unwrap_or_else(|_| panic!("seed {seed}: a call is left"));
            assert!(running.lock().unwrap().is_empty(), "seed {seed}");
        }
    }

    #[tokio::test]
    async fn random_calls_are_answered_as_if_in_order() {
        answer_random_calls(false).await;
    }

    #[tokio::test]
    async fn satellite_reads_are_overtaken_by_playback_alone() {
        answer_random_calls(true).await;
    }

    #[tokio::test]
    async fn disconnect_and_close_detach_slow_calls_and_hold_their_server_permit() {
        let (core, _scratch) = crate::testing::core();
        let core = Arc::new(core);
        let server_permits = Arc::new(Semaphore::new(1));

        // 1. Immediate disconnect right after sending a slow call still lets
        //    the accepted call run to completion and keeps its server permit
        //    held until it finishes.
        let session1 = core.open_session(SessionGrant::OWNER).unwrap();
        session1.greet();
        let (to_s1, in_s1) = mpsc::channel(16);
        let (out_s1, _from_s1) = mpsc::channel(16);
        let mut wire1 = ChannelWire {
            incoming: in_s1,
            outgoing: out_s1,
        };
        let (entered1_tx, mut entered1_rx) = mpsc::unbounded_channel();
        let (done1_tx, mut done1_rx) = mpsc::unbounded_channel();
        let (release1_tx, release1_rx) = std::sync::mpsc::channel::<()>();
        let release1_rx = Arc::new(std::sync::Mutex::new(release1_rx));

        let pump1 = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session1);
            let server_permits = Arc::clone(&server_permits);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire1,
                    2,
                    server_permits,
                    move |_, _, request| {
                        let _ = entered1_tx.send(());
                        let _ = release1_rx.lock().unwrap().recv();
                        let _ = done1_tx.send(());
                        ok_frame(request.id, json!({}))
                    },
                )
                .await;
            }
        });

        to_s1.send(req(1, "devices.eject")).await.unwrap();
        drop(to_s1);
        tokio::time::timeout(Duration::from_secs(60), pump1)
            .await
            .expect("session 1 exited on disconnect")
            .unwrap();
        // The detached slow call was not aborted by JoinSet drop.
        tokio::time::timeout(Duration::from_secs(60), entered1_rx.recv())
            .await
            .expect("detached slow call started")
            .unwrap();

        // 2. While session 1's detached call is still running, session 2 hits
        //    the shared server-wide permit cap, while its ordered calls still run.
        let session2 = core.open_session(SessionGrant::OWNER).unwrap();
        session2.greet();
        let (to_s2, in_s2) = mpsc::channel(16);
        let (out_s2, mut from_s2) = mpsc::channel(16);
        let mut wire2 = ChannelWire {
            incoming: in_s2,
            outgoing: out_s2,
        };
        let (entered2_tx, mut entered2_rx) = mpsc::unbounded_channel();
        let (done2_tx, mut done2_rx) = mpsc::unbounded_channel();
        let (release2_tx, release2_rx) = std::sync::mpsc::channel::<()>();
        let release2_rx = Arc::new(std::sync::Mutex::new(release2_rx));

        let pump2 = tokio::spawn({
            let core = Arc::clone(&core);
            let session = Arc::clone(&session2);
            let server_permits = Arc::clone(&server_permits);
            async move {
                exchange_with(
                    &core,
                    &session,
                    &mut wire2,
                    2,
                    server_permits,
                    move |_, _, request| {
                        if request.method == "devices.eject" {
                            let _ = entered2_tx.send(());
                            let _ = release2_rx.lock().unwrap().recv();
                            let _ = done2_tx.send(());
                        }
                        ok_frame(request.id, json!({}))
                    },
                )
                .await;
            }
        });

        to_s2.send(req(10, "devices.eject")).await.unwrap();
        let Frame::Response(refused) = next_frame(&mut from_s2).await else {
            panic!("expected server-wide too_many_calls refusal");
        };
        assert_eq!(refused.id, Some(RequestId::Number(10)));
        assert_eq!(refused.outcome.unwrap_err().kind(), ErrorCode::Unavailable);

        to_s2.send(req(11, "devices.get")).await.unwrap();
        let Frame::Response(ordered) = next_frame(&mut from_s2).await else {
            panic!("expected ordered call to succeed");
        };
        assert_eq!(ordered.id, Some(RequestId::Number(11)));
        assert!(ordered.outcome.is_ok());

        // Release session 1's detached call; wait for it to release its permit.
        release1_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(60), done1_rx.recv())
            .await
            .expect("detached call 1 completed")
            .unwrap();
        // Wait until the server permit is actually returned (one-shot acquire & drop).
        drop(
            tokio::time::timeout(Duration::from_secs(60), server_permits.acquire())
                .await
                .expect("server permit returned after detached call 1")
                .unwrap(),
        );

        // 3. Session 2 now acquires the freed server permit; closing session 2
        //    while its slow call is running exits the transport promptly while
        //    the slow call still finishes and frees the server permit.
        to_s2.send(req(12, "devices.eject")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(60), entered2_rx.recv())
            .await
            .expect("session 2 slow call started")
            .unwrap();
        assert_eq!(server_permits.available_permits(), 0);
        session2.close();
        tokio::time::timeout(Duration::from_secs(60), pump2)
            .await
            .expect("session 2 exited on close")
            .unwrap();
        assert_eq!(server_permits.available_permits(), 0);

        release2_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(60), done2_rx.recv())
            .await
            .expect("detached call 2 completed after session close")
            .unwrap();
        drop(
            tokio::time::timeout(Duration::from_secs(60), server_permits.acquire())
                .await
                .expect("server permit returned after detached call 2")
                .unwrap(),
        );
    }
}
