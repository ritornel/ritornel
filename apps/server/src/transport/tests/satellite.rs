use std::collections::HashMap;

use ritornel_contract::{Id, PlayerId};
use tokio::sync::oneshot;

use crate::dispatch::{is_heavy_read, waits_for_reads};

use super::*;

type Outcome = Result<Value, RpcError>;

/// A client of a satellite. Each call it makes is held until the test answers
/// it, as one is that waits for a hub. All of it runs on the test's one thread,
/// so once everything else has had its turns, whatever can start has started.
struct Desk {
    session: Arc<Session>,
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
            let session = Arc::clone(&session);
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
            session,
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
        let Frame::Response(reply) = next_frame(&mut self.from_server).await else {
            panic!("expected a response");
        };
        assert_eq!(reply.id, Some(RequestId::Number(id)));
    }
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
        ("focus", json!({})),
        ("queue.window", json!({})),
        ("playback.get", elsewhere()),
        ("playback.pause", json!({})),
        ("albums.list", json!({})),
        ("playback.set", json!({ "volume": 0.4 })),
    ])
    .await;
    assert_eq!(desk.started().await, [1, 6]);
    // One control at a time.
    desk.answer(6, ok()).await;
    assert_eq!(desk.started().await, [8]);
    desk.answer(8, ok()).await;
    // What was passed is still asked in turn.
    for id in [1, 2, 3, 4, 5, 7] {
        desk.answer(id, ok()).await;
        let next = match id {
            5 => vec![7],
            7 => vec![],
            id => vec![id + 1],
        };
        assert_eq!(desk.started().await, next);
    }
}

#[tokio::test]
async fn control_passes_no_call_that_may_change_what_it_acts_on() {
    let track = json!({ "type": "tracks", "trackIds": [] });
    for (method, params) in [
        ("playback.play", json!({ "source": track })),
        ("queue.edit", json!({ "type": "add", "source": track })),
        ("playback.pause", elsewhere()),
        ("library.setRating", json!({})),
        ("events.subscribe", json!({})),
        ("server.hello", json!({})),
        ("playback.setMediaTarget", json!({})),
        ("no.such", json!({})),
    ] {
        let mut desk = Desk::new();
        desk.send(&[
            ("history.songs", json!({})),
            (method, params),
            ("albums.list", json!({})),
            ("playback.pause", json!({})),
        ])
        .await;
        assert_eq!(desk.started().await, [1], "{method}");
        desk.answer(1, ok()).await;
        assert_eq!(desk.started().await, [2], "{method}");
        desk.answer(2, ok()).await;
        assert_eq!(desk.started().await, [3, 4], "{method}");
    }
}

#[tokio::test]
async fn control_waits_for_a_move_to_begin() {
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
        ("playback.skip", json!({})),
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
async fn order_holds_when_the_hub_is_lost() {
    let lost = || Err(RpcError::new(ErrorCode::Unavailable, "the hub is away"));
    let mut desk = Desk::new();
    desk.send(&[
        ("history.songs", json!({})),
        ("playback.pause", json!({})),
        ("playback.play", json!({ "source": {} })),
        ("history.span", json!({})),
        ("playback.stop", json!({})),
    ])
    .await;
    assert_eq!(desk.started().await, [1, 2]);
    desk.answer(1, lost()).await;
    desk.answer(2, ok()).await;
    assert_eq!(desk.started().await, [3]);
    desk.answer(3, lost()).await;
    assert_eq!(desk.started().await, [4, 5]);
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
async fn waiting_calls_end_with_their_session() {
    let mut desk = Desk::new();
    desk.send(&[
        ("history.songs", json!({})),
        ("library.setRating", json!({})),
        ("playback.pause", json!({})),
    ])
    .await;
    assert_eq!(desk.started().await, [1]);
    desk.session.close();
    assert_eq!(desk.started().await, [0; 0]);
    desk.pump.await.unwrap();
}

#[tokio::test]
async fn no_more_reads_wait_than_the_bound() {
    let mut desk = Desk::new();
    let reads = vec![("history.songs", json!({})); 1 + MAX_WAITING_HEAVY_READS + 3];
    desk.send(&reads).await;
    assert_eq!(desk.started().await, [1]);
    let to_server = desk.to_server.clone().unwrap();
    let unread = || to_server.max_capacity() - to_server.capacity();
    assert_eq!(unread(), 3);
    desk.answer(1, ok()).await;
    assert_eq!(desk.started().await, [2]);
    assert_eq!(unread(), 2);
}

#[tokio::test]
async fn turns_follow_the_method_table() {
    let (core, _scratch) = crate::testing::core();
    let turns = |params: &Value| -> HashMap<&str, Turn> {
        let turn = |method: &str| {
            core.turn(&Request {
                id: RequestId::Number(1),
                method: method.to_owned(),
                params: Some(params.clone()),
            })
        };
        let methods = ritornel_contract::METHODS.iter();
        methods.map(|row| (row.name, turn(row.name))).collect()
    };
    let that_are = |params: &Value, wanted: Turn| {
        let mut names: Vec<_> = turns(params)
            .into_iter()
            .filter_map(|(name, turn)| (turn == wanted).then_some(name))
            .collect();
        names.sort_unstable();
        names
    };

    // A hub's do not depend on what a call names.
    for (name, turn) in turns(&elsewhere()) {
        let expected = match name {
            _ if is_heavy_read(name) => Turn::Read,
            _ if waits_for_reads(name) => Turn::AfterReads,
            _ => Turn::Beside,
        };
        assert_eq!(turn, expected, "{name}");
    }

    core.link_for_test();
    // `playback.play` and a `queue.edit` that adds always have a `source`.
    let controls = [
        "playback.jump",
        "playback.pause",
        "playback.play",
        "playback.resume",
        "playback.seek",
        "playback.set",
        "playback.skip",
        "playback.stop",
        "queue.edit",
    ];
    let own = json!({ "playerId": PlayerId::from(core.server_id()) });
    for params in [json!({}), json!({ "playerId": null }), own] {
        assert_eq!(that_are(&params, Turn::Beside), controls, "{params}");
    }
    for params in [
        elsewhere(),
        json!({ "source": {} }),
        json!({ "playerId": 7 }),
    ] {
        assert_eq!(that_are(&params, Turn::Beside), [""; 0], "{params}");
    }
    let turns = turns(&json!({}));
    for row in ritornel_contract::METHODS {
        let is_query = row.kind == ritornel_contract::MethodKind::Query;
        let is_read = (is_query && !is_slow_call(row.name)) || row.name == "focus";
        assert_eq!(turns[row.name] == Turn::Read, is_read, "{}", row.name);
    }
}
