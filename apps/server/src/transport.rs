//! What a session's frames travel on, and the one loop that moves them.
//! A transport is a [`Wire`]: the socket, or a pair of channels in memory.
//! Both carry a frame as text and both are run by [`pump`], so whatever is
//! decided here is decided for every transport. See "Transport-neutral
//! dispatcher" in docs/internals/contract.md.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use ritornel_contract::{ErrorCode, ErrorReason, Frame, Request, Response, RpcError};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};

use crate::bounds::{MAX_SESSION_SLOW_CALLS, MAX_WAITING_CALLS};
use crate::dispatch::{Core, Received, Turn, is_slow_call};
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
/// On a satellite, a control of its own player ([`Turn::Control`]) passes the
/// reads before it, running or waiting ([`Turn::Passable`]), as those may wait
/// for the hub. It passes nothing else, and one control runs at a time, so a
/// player's commands keep their order.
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
    // The turn of the call in `serial`, and a control that has passed it.
    let mut running = Turn::Ordered;
    let mut control: Option<JoinHandle<()>> = None;
    let mut waiting: VecDeque<(Turn, Request)> = VecDeque::new();
    // Whether the client has said its last. What it asked is still carried out,
    // though it may no longer be there to be answered.
    let mut heard_all = false;
    let mut concurrent = DetachedSet(JoinSet::new());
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
        if heard_all && serial.is_none() && control.is_none() && waiting.is_empty() {
            break false;
        }
        // Whether a control may pass the call that runs, and so is looked for.
        let passable = serial.is_some() && running == Turn::Passable;
        // Which waiting call may start. With none waiting, the next frame is heard.
        let ready = match (&serial, &control) {
            (None, None) => Some(0),
            (Some(_), None) if passable => waiting
                .iter()
                .enumerate()
                .find(|(_, (turn, _))| *turn != Turn::Passable)
                .and_then(|(at, (turn, _))| (*turn == Turn::Control).then_some(at)),
            _ => None,
        };
        let hears = passable && !heard_all && waiting.len() < MAX_WAITING_CALLS;
        tokio::select! {
            () = &mut closed => break true,
            _ = async {
                match ping.as_mut() {
                    Some((_, interval)) => interval.tick().await,
                    None => std::future::pending().await,
                }
            }, if ping.is_some() && !heard_all => {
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
            passed = finish_serial(&mut control), if control.is_some() => {
                control = None;
                if passed.is_err() {
                    break false;
                }
            }
            Some(finished) = concurrent.0.join_next(), if !concurrent.0.is_empty() => {
                if finished.is_err() {
                    break false;
                }
            }
            // A waiting call is taken and given in one poll, so it cannot be lost.
            next = async {
                match ready.and_then(|at| waiting.remove(at)) {
                    Some(call) => Ok(call),
                    None => Err(wire.recv().await),
                }
            }, if ready.is_some() || hears => {
                let (turn, request) = match next {
                    Ok(call) => call,
                    Err(None) => {
                        heard_all = true;
                        continue;
                    }
                    Err(Some(message)) => {
                        session.heard();
                        let Incoming::Text(text) = message else { continue };
                        match core.receive(session, &text) {
                            Received::Request(call) => waiting.push_back((core.turn(&call), call)),
                            Received::Handled => {}
                            Received::Refused => heard_all = true,
                        }
                        continue;
                    }
                };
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
                let guard = core.enter_in_flight();
                let (core, session, answer) =
                    (Arc::clone(core), Arc::clone(session), answer.clone());
                let run = async move {
                    let _guard = guard;
                    // Rebind after `_guard` so `session` and `answer` drop before
                    // releasing the in-flight slot.
                    let (session, answer) = (session, answer);
                    let reply = answer(core, Arc::clone(&session), request).await;
                    // Free permits before queuing the reply so the caller can
                    // reuse the slot as soon as it receives the response.
                    drop(permits);
                    session.reply(reply);
                };
                if slow {
                    concurrent.0.spawn(run);
                } else if serial.is_some() {
                    control = Some(tokio::spawn(run));
                } else {
                    running = turn;
                    serial = Some(tokio::spawn(run));
                }
            }
            frame = session.next() => {
                let Some(frame) = frame else { break true };
                tokio::select! {
                    // The client is not reading, so there is no telling it
                    // anything.
                    () = &mut closed => break false,
                    sent = wire.send(frame.encode()) => {
                        if !sent && !heard_all {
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use ritornel_contract::{Event, RequestId, Topic};
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use crate::session::SessionGrant;

    use super::*;

    /// What a satellite's own controls may pass, and what they may not.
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
