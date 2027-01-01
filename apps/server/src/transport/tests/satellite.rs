use std::collections::HashMap;

use ritornel_contract::{Id, MethodKind, PlayerId};
use tokio::sync::oneshot;

use crate::dispatch::is_heavy_read;

use super::*;

type Outcome = Result<Value, RpcError>;

/// A client of a satellite. Each call it makes is held until the test answers
/// it, as one is that waits for a hub. All of it runs on the test's one thread,
/// so once everything else has had its turns, whatever can start has started.
struct Desk {
    to_server: Option<mpsc::Sender<Incoming>>,
    from_server: mpsc::Receiver<String>,
    started: mpsc::UnboundedReceiver<i64>,
    answers: HashMap<i64, oneshot::Sender<Outcome>>,
    pump: JoinHandle<()>,
    _scratch: crate::testing::Scratch,
}

impl Desk {
    fn new() -> Self {
        let (core, scratch) = crate::testing::core();
        core.link_for_test();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();
        let (to_server, incoming) = mpsc::channel(64);
        let (outgoing, from_server) = mpsc::channel(64);
        let (starts, started) = mpsc::unbounded_channel();
        let (answers, held): (HashMap<_, _>, HashMap<_, _>) = (1..64)
            .map(|id| {
                let (answer, held) = oneshot::channel::<Outcome>();
                ((id, answer), (id, held))
            })
            .unzip();
        let held = Arc::new(std::sync::Mutex::new(held));
        let pump = tokio::spawn({
            let mut wire = ChannelWire { incoming, outgoing };
            async move {
                let slow_calls = Arc::clone(core.slow_calls());
                exchange_async(&core, &session, &mut wire, 2, slow_calls, {
                    move |_, _, request: Request| {
                        let RequestId::Number(id) = request.id else {
                            panic!("a test's IDs are numbers");
                        };
                        let answer = held.lock().unwrap().remove(&id).unwrap();
                        let _ = starts.send(id);
                        async move {
                            Frame::Response(Response {
                                id: Some(request.id),
                                outcome: answer.await.expect("the test ended"),
                            })
                        }
                    }
                })
                .await;
            }
        });
        Self {
            to_server: Some(to_server),
            from_server,
            started,
            answers,
            pump,
            _scratch: scratch,
        }
    }

    /// Sends calls, numbered from 1.
    async fn send(&self, calls: &[(&str, Value)]) {
        let to_server = self.to_server.as_ref().unwrap();
        for (id, (method, params)) in (1..).zip(calls) {
            let request = Request {
                id: RequestId::Number(id),
                method: (*method).to_owned(),
                params: Some(params.clone()),
            };
            let text = Frame::Request(request).encode();
            to_server.send(Incoming::Text(text)).await.unwrap();
        }
    }

    /// The calls that have started since this was last asked, with all that
    /// could start given the turns to.
    async fn started(&mut self) -> Vec<i64> {
        for _ in 0..500 {
            tokio::task::yield_now().await;
        }
        std::iter::from_fn(|| self.started.try_recv().ok()).collect()
    }

    /// Answers a call, whose reply is the next.
    async fn answer(&mut self, id: i64, outcome: Outcome) {
        self.answers.remove(&id).unwrap().send(outcome).unwrap();
        self.replied(id).await;
    }

    /// Takes the next reply, which is to that call.
    async fn replied(&mut self, id: i64) {
        let Frame::Response(reply) = next_frame(&mut self.from_server).await else {
            panic!("expected a response");
        };
        assert_eq!(reply.id, Some(RequestId::Number(id)));
    }
}

/// Up to eight reads that go to the hub as they are. A read answered here, a
/// subscription and a command wait for them all.
#[tokio::test]
async fn forwarded_reads_are_under_way_together_and_answered_in_turn() {
    let mut desk = Desk::new();
    let mut calls = vec![("albums.list", json!({})); 10];
    calls.extend([
        ("queue.window", json!({})),
        ("albums.list", json!({})),
        ("events.subscribe", json!({})),
        ("albums.list", json!({})),
        ("albums.get", json!({})),
        ("library.setRating", json!({})),
    ]);
    desk.send(&calls).await;
    assert_eq!(desk.started().await, [1, 2, 3, 4, 5, 6, 7, 8]);
    // The second is ready first, and is not let out before the first.
    desk.answers.remove(&2).unwrap().send(ok()).unwrap();
    assert_eq!(desk.started().await, [0; 0]);
    assert!(desk.from_server.try_recv().is_err());
    desk.answer(1, ok()).await;
    desk.replied(2).await;
    assert_eq!(desk.started().await, [9, 10]);
    for id in 3..=16 {
        desk.answer(id, ok()).await;
        let next = match id {
            10..=12 | 15 => vec![id + 1],
            13 => vec![14, 15],
            _ => vec![],
        };
        assert_eq!(desk.started().await, next, "after {id}");
    }
}

/// Whichever thread the next call then runs on, this one has gone out before it.
#[tokio::test]
async fn a_read_has_been_sent_once_it_is_started() {
    let sent = Arc::new(AtomicBool::new(false));
    let sending = Arc::clone(&sent);
    let read = start_in_turn(async move {
        sending.store(true, Ordering::SeqCst);
        std::future::pending::<()>().await;
    });
    let read = read.await;
    assert!(sent.load(Ordering::SeqCst));
    read.abort();
}

fn ok() -> Outcome {
    Ok(json!({}))
}

/// Params that name another player than this server's.
fn elsewhere() -> Value {
    json!({ "playerId": PlayerId::from(Id::from_bytes([0xee; 16])) })
}

#[tokio::test]
async fn controls_pass_reads_the_hub_never_answers() {
    let mut desk = Desk::new();
    desk.send(&[
        ("history.songs", json!({})),
        ("history.span", json!({})),
        ("events.subscribe", json!({})),
        ("queue.window", json!({})),
        ("playback.get", elsewhere()),
        ("playback.pause", json!({})),
        ("albums.list", json!({})),
        ("playback.set", json!({ "volume": 0.4 })),
    ])
    .await;
    assert_eq!(desk.started().await, [1, 2, 6]);
    // One control at a time.
    desk.answer(6, ok()).await;
    assert_eq!(desk.started().await, [8]);
    desk.answer(8, ok()).await;
    // What was passed is still answered in turn.
    for id in [1, 2, 3, 4, 5, 7] {
        desk.answer(id, ok()).await;
        let next = match id {
            5 => vec![7],
            1 | 7 => vec![],
            id => vec![id + 1],
        };
        assert_eq!(desk.started().await, next);
    }
}

/// Sends a read, the call, another read and a pause. The call is carried out
/// before the read is answered only if it `passes`, and the pause never before
/// the call.
async fn assert_order(method: &str, params: Value, passes: bool) {
    let said = format!("{method} {params}");
    let mut desk = Desk::new();
    desk.send(&[
        ("history.songs", json!({})),
        (method, params),
        ("albums.list", json!({})),
        ("playback.pause", json!({})),
    ])
    .await;
    if passes {
        assert_eq!(desk.started().await, [1, 2], "{said}");
        desk.answer(2, ok()).await;
        assert_eq!(desk.started().await, [3, 4], "{said}");
    } else {
        assert_eq!(desk.started().await, [1], "{said}");
        desk.answer(1, ok()).await;
        assert_eq!(desk.started().await, [2], "{said}");
        desk.answer(2, ok()).await;
        assert_eq!(desk.started().await, [3, 4], "{said}");
    }
}

/// The commands for a player, and whether one passes a satellite's reads, whosever
/// player it is. It may only if nothing that it does, or that follows from it, has a
/// song fetched. If it may, say in `Uplink::ask_async` whether it is sent again.
const PLAYER_COMMANDS: [(&str, bool); 9] = [
    ("playback.play", false),
    ("playback.pause", true),
    ("playback.resume", false),
    ("playback.stop", true),
    ("playback.seek", false),
    ("playback.skip", false),
    ("playback.jump", false),
    // Its volume and muting. Which song is next is fetched.
    ("playback.set", true),
    ("queue.edit", false),
];

#[tokio::test]
async fn only_pause_stop_and_volume_pass_reads() {
    let all = ritornel_contract::METHODS.iter();
    let all = all.filter(|row| row.player_routed && row.kind != MethodKind::Query);
    let decided: Vec<_> = PLAYER_COMMANDS.iter().map(|(method, _)| *method).collect();
    let all: Vec<_> = all.map(|row| row.name).collect();
    assert_eq!(
        decided, all,
        "say of each command whether it may pass reads"
    );
    for (method, passes) in PLAYER_COMMANDS {
        assert_order(method, json!({ "commandId": "" }), passes).await;
        assert_order(method, json!({ "playerId": null }), passes).await;
        assert_order(method, elsewhere(), passes).await;
        assert_order(method, json!({ "added": 1 }), false).await;
    }
    for (params, passes) in [
        (json!({ "volume": 0.5 }), true),
        (json!({ "volume": 0.5, "muted": true }), true),
        (json!({ "repeat": "one" }), false),
        (json!({ "shuffle": true, "volume": 0.5 }), false),
    ] {
        assert_order("playback.set", params, passes).await;
    }
}

#[tokio::test]
async fn every_other_call_waits_for_reads() {
    for (method, params) in [("library.setRating", json!({})), ("no.such", json!({}))] {
        assert_order(method, params, false).await;
    }
}

#[tokio::test]
async fn move_waits_for_reads_and_a_control_only_for_it_to_begin() {
    assert!(is_slow_call("playback.move"));
    let mut desk = Desk::new();
    desk.send(&[
        ("history.songs", json!({})),
        ("playback.move", json!({})),
        ("playback.pause", json!({})),
    ])
    .await;
    assert_eq!(desk.started().await, [1]);
    desk.answer(1, ok()).await;
    assert_eq!(desk.started().await, [2, 3]);
}

#[tokio::test]
async fn calls_after_a_control_wait_for_it() {
    let mut desk = Desk::new();
    desk.send(&[
        ("history.songs", json!({})),
        ("playback.stop", json!({})),
        ("playback.get", json!({})),
        ("library.setRating", json!({})),
    ])
    .await;
    assert_eq!(desk.started().await, [1, 2]);
    desk.answer(1, ok()).await;
    assert_eq!(desk.started().await, [0; 0]);
    desk.answer(2, ok()).await;
    assert_eq!(desk.started().await, [3]);
    desk.answer(3, ok()).await;
    assert_eq!(desk.started().await, [4]);
}

#[tokio::test]
async fn commands_sent_before_the_client_leaves_are_carried_out() {
    let mut desk = Desk::new();
    desk.send(&[
        ("history.songs", json!({})),
        ("library.setRating", json!({})),
        ("playback.pause", json!({})),
    ])
    .await;
    desk.to_server = None;
    assert_eq!(desk.started().await, [1]);
    desk.answer(1, ok()).await;
    assert_eq!(desk.started().await, [2]);
    desk.answer(2, ok()).await;
    assert_eq!(desk.started().await, [3]);
    // The pump then hears that the client has left, and may not answer it.
    desk.answers.remove(&3).unwrap().send(ok()).unwrap();
    desk.pump.await.unwrap();
}

#[tokio::test]
async fn reads_follow_the_method_table() {
    let (core, _scratch) = crate::testing::core();
    for row in ritornel_contract::METHODS {
        let heavy = is_heavy_read(row.name);
        assert_eq!(core.reads_beside(row.name), heavy, "{}", row.name);
    }

    core.link_for_test();
    assert!(!core.reads_beside("no.such"));
    for row in ritornel_contract::METHODS {
        let is_read = row.kind != MethodKind::Command && !is_slow_call(row.name);
        assert_eq!(core.reads_beside(row.name), is_read, "{}", row.name);
    }
}
