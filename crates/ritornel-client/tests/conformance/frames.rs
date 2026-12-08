//! Frames the client does not know, or that are wrong. What a newer server
//! may send is passed over, one call's wrong answer is that call's alone, and
//! what is not the contract at all ends the connection for every call at once.

use ritornel_client::contract::methods::{PlaybackGet, ServersList};
use ritornel_client::contract::{
    ErrorCode, Event, NoParams, PlaybackGetParams, PlaybackStatus, RequestId, Response, RpcError,
};
use ritornel_client::{Error, EventError};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::frame::{Frame as Part, FrameHeader};

use crate::held::{played, playing};
use crate::server::{connect, connect_peer, next_event, within};

const ASK: PlaybackGetParams = PlaybackGetParams { player_id: None };

#[tokio::test(start_paused = true)]
async fn what_a_newer_server_may_say_is_passed_over() {
    let (mut client, mut server) = connect().await;
    let mut more = serde_json::to_value(played(4, PlaybackStatus::Playing)).unwrap();
    more["aFieldOfTheFuture"] = json!(true);
    more["state"]["another"] = json!({ "of": "it" });
    for (method, params) in [
        ("event", json!({ "topic": "weather", "sunny": true })),
        ("a.notification.of.the.future", json!({})),
        // One with more in it is the event it was.
        ("event", more),
    ] {
        server.notify(method, params).await;
    }
    server.call(1, "playback.get").await;
    assert_eq!(
        next_event(&mut client).await,
        played(4, PlaybackStatus::Playing)
    );
    let (read, ()) = tokio::join!(client.call::<PlaybackGet>(&ASK), async {
        let asked = server.asked("playback.get").await;
        let mut more = serde_json::to_value(playing(5, PlaybackStatus::Paused)).unwrap();
        more["aFieldOfTheFuture"] = json!(true);
        server.answer(&asked, more).await;
    });
    assert_eq!(read.unwrap(), playing(5, PlaybackStatus::Paused));
    // An error code a newer server added is that call's refusal.
    let (refused, ()) = tokio::join!(client.call_raw("jobs.list", json!({})), async {
        let RequestId::Number(id) = server.asked("jobs.list").await.id else {
            panic!("the client names its calls by number");
        };
        let error = json!({ "code": -32000, "message": "no", "data": {
            "code": "a_code_of_the_future", "retryable": false, "details": {},
        }});
        let frame = json!({ "jsonrpc": "2.0", "id": id, "error": error });
        server.say(&frame.to_string()).await;
    });
    let Err(Error::Call(said)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(
        said.kind(),
        ErrorCode::Unrecognized("a_code_of_the_future".into())
    );
    assert_eq!(client.try_next_event(), None);
}

#[tokio::test(start_paused = true)]
async fn malformed_events_surface_errors_without_dropping_connection() {
    let (mut client, mut server) = connect().await;
    for params in [
        json!({ "topic": "playback", "state": "unheard of" }),
        json!({}),
        Value::Null,
    ] {
        server.notify("event", params).await;
    }
    server.event(&played(4, PlaybackStatus::Playing)).await;
    for _ in 0..3 {
        let malformed = within("reported malformed event", client.next_event()).await;
        assert!(
            matches!(malformed, Some(Err(EventError::MalformedFrame { .. }))),
            "{malformed:?}"
        );
    }
    assert_eq!(
        next_event(&mut client).await,
        played(4, PlaybackStatus::Playing)
    );
    assert_eq!(client.try_next_event(), None);
}

#[tokio::test(start_paused = true)]
async fn an_answer_to_nothing_and_an_answer_given_twice_reach_no_call() {
    let (client, mut server) = connect().await;
    let (first, ()) = tokio::join!(client.call_raw("jobs.list", json!({})), async {
        for stray in [json!(999), json!(-1), json!("1")] {
            let answer = json!({ "jsonrpc": "2.0", "id": stray, "result": "stray" });
            server.say(&answer.to_string()).await;
        }
        let asked = server.asked("jobs.list").await;
        server.answer(&asked, json!("first")).await;
        server.answer(&asked, json!("again")).await;
    });
    assert_eq!(first.unwrap(), json!("first"));
    let (next, ()) = tokio::join!(client.call_raw("players.list", json!({})), async {
        let asked = server.asked("players.list").await;
        server.answer(&asked, json!("next")).await;
    });
    assert_eq!(next.unwrap(), json!("next"));
}

#[tokio::test(start_paused = true)]
async fn a_refusal_or_a_result_that_cannot_be_read_is_that_calls_alone() {
    let (client, mut server) = connect().await;
    for code in ErrorCode::ALL {
        let refusal = RpcError::new(code.clone(), "invented").with_detail("reason", "invented");
        let (refused, answered, ()) = within("answered", async {
            tokio::join!(
                client.call::<PlaybackGet>(&ASK),
                client.call::<ServersList>(&NoParams {}),
                async {
                    let refused = server.asked("playback.get").await;
                    let answered = server.asked("servers.list").await;
                    server.refuse(&refused, refusal.clone()).await;
                    server.answer(&answered, json!({ "servers": [] })).await;
                }
            )
        })
        .await;
        let Err(Error::Call(said)) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(*said, refusal);
        assert_eq!(answered.unwrap().servers, []);
    }
    for wrong in [json!(null), json!({}), json!({ "servers": "none" })] {
        let (unread, answered, ()) = within("answered", async {
            tokio::join!(
                client.call::<ServersList>(&NoParams {}),
                client.call::<PlaybackGet>(&ASK),
                async {
                    let unread = server.asked("servers.list").await;
                    let answered = server.asked("playback.get").await;
                    server.answer(&unread, &wrong).await;
                    server
                        .answer(&answered, playing(1, PlaybackStatus::Stopped))
                        .await;
                }
            )
        })
        .await;
        assert!(
            matches!(&unread, Err(Error::Protocol(why)) if why.contains("servers.list")),
            "{unread:?}"
        );
        assert_eq!(answered.unwrap(), playing(1, PlaybackStatus::Stopped));
    }
}

#[tokio::test(start_paused = true)]
async fn what_is_not_a_frame_ends_every_call_at_once_and_not_the_events_before_it() {
    let not_a_code = json!({ "code": -32000, "message": "no", "data": {
        "code": { "future": null }, "retryable": false, "details": {},
    }});
    for wrong in [
        Message::text("not json"),
        Message::text("[]"),
        Message::text("7"),
        Message::text(json!({ "jsonrpc": "1.0", "id": 1, "result": {} }).to_string()),
        Message::text(json!({ "jsonrpc": "2.0", "id": 1.5, "result": {} }).to_string()),
        Message::text(json!({ "jsonrpc": "2.0", "id": 1 }).to_string()),
        Message::text(json!({ "jsonrpc": "2.0", "result": {} }).to_string()),
        Message::text(json!({ "jsonrpc": "2.0", "id": 1, "error": not_a_code }).to_string()),
        Message::text(
            json!({ "jsonrpc": "2.0", "id": null, "error": RpcError::parse_error() }).to_string(),
        ),
        Message::binary(b"{}".as_slice()),
    ] {
        let (mut client, mut server) = connect().await;
        let (first, second, ()) = within("answered", async {
            tokio::join!(
                client.call_raw("jobs.list", json!({})),
                client.call_raw("players.list", json!({})),
                async {
                    server.asked("jobs.list").await;
                    server.asked("players.list").await;
                    server.event(&played(4, PlaybackStatus::Playing)).await;
                    server.send(wrong.clone()).await;
                    server.gone().await;
                }
            )
        })
        .await;
        for answer in [first, second] {
            assert!(
                matches!(answer, Err(Error::Protocol(_))),
                "{wrong:?}: {answer:?}"
            );
        }
        assert_eq!(
            next_event(&mut client).await,
            played(4, PlaybackStatus::Playing)
        );
        assert!(
            matches!(
                client.next_event().await,
                Some(Err(EventError::MalformedFrame { .. }))
            ),
            "{wrong:?}"
        );
        assert_eq!(client.next_event().await, None, "{wrong:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_ping_and_a_message_in_parts_change_nothing() {
    let (mut client, mut server) = connect().await;
    let text = json!({
        "jsonrpc": "2.0", "method": "event",
        "params": serde_json::to_value(played(4, PlaybackStatus::Playing)).unwrap(),
    })
    .to_string();
    let part = |text: &str, opcode, last| {
        let header = FrameHeader {
            is_final: last,
            opcode: OpCode::Data(opcode),
            ..FrameHeader::default()
        };
        Message::Frame(Part::from_payload(header, text.as_bytes().to_vec().into()))
    };
    let (start, end) = text.split_at(text.len() / 2);
    server
        .send(Message::Ping(b"there?".as_slice().into()))
        .await;
    server.send(part(start, Data::Text, false)).await;
    server
        .send(Message::Ping(b"still?".as_slice().into()))
        .await;
    server.send(part(end, Data::Continue, true)).await;
    assert_eq!(
        next_event(&mut client).await,
        played(4, PlaybackStatus::Playing)
    );
}

#[tokio::test(start_paused = true)]
async fn a_peers_calls_wait_their_turn_while_its_own_are_answered() {
    let (mut client, mut server) = connect_peer().await;
    let mut requests = client.take_requests().unwrap();
    assert!(client.take_requests().is_none());
    // The hub calls twice, and answers the peer's own call between, which has
    // the same number as the hub's.
    server.call(1, "playback.get").await;
    let (own, ()) = within("answered", async {
        tokio::join!(client.call_raw("link.ping", json!({})), async {
            let asked = server.asked("link.ping").await;
            server.call(2, "queue.window").await;
            server.event(&Event::Players).await;
            server.answer(&asked, json!({ "for": "ping" })).await;
        })
    })
    .await;
    assert_eq!(own.unwrap(), json!({ "for": "ping" }));
    assert_eq!(client.try_next_event(), Some(Ok(Event::Players)));
    for (number, method) in [(1, "playback.get"), (2, "queue.window")] {
        let request = within("called", requests.recv()).await.unwrap();
        assert_eq!(
            (&request.id, request.method.as_str()),
            (&RequestId::Number(number), method)
        );
        let answer = Response {
            id: Some(request.id),
            outcome: Ok(json!(method)),
        };
        client.respond(answer.clone()).await.unwrap();
        assert_eq!(server.answered().await, answer);
    }

    // A connection lost ends the calls too, and nothing can be answered.
    drop(server);
    assert_eq!(within("ended the calls", requests.recv()).await, None);
    let answer = Response {
        id: Some(RequestId::Number(3)),
        outcome: Ok(json!({})),
    };
    let late = client.respond(answer).await;
    assert!(matches!(late, Err(Error::Transport(_))), "{late:?}");
}
