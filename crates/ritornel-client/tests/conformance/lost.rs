//! A connection lost with calls waiting, at each point it can be.

use std::time::Duration;

use futures_util::future::join_all;
use ritornel_client::contract::{
    EVENT_METHOD, Frame, Notification, PlaybackStatus, RequestId, Response,
};
use ritornel_client::{Client, Error};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::held::played;
use crate::server::{CLOSE_WAIT, Server, connect, connect_holding, next_event, within};

/// Makes three calls, has `lose` lose the connection once the server has read
/// them all, and says what became of each.
async fn three_waiting(
    client: &Client,
    mut server: Server,
    lose: impl AsyncFnOnce(Server),
) -> Vec<Result<Value, Error>> {
    let calls = ["jobs.list", "players.list", "servers.list"];
    let (answers, ()) = within("answered", async {
        tokio::join!(
            join_all(calls.map(|method| client.call_raw(method, json!({})))),
            async {
                for method in calls {
                    server.asked(method).await;
                }
                lose(server).await;
            }
        )
    })
    .await;
    answers
}

/// Each call that waited is told the connection is lost, and so is the next,
/// and the events have ended.
async fn all_lost(mut client: Client, answers: Vec<Result<Value, Error>>) {
    for answer in answers {
        assert!(matches!(answer, Err(Error::Transport(_))), "{answer:?}");
    }
    let next = within("refused", client.call_raw("jobs.list", json!({}))).await;
    assert!(matches!(next, Err(Error::Transport(_))), "{next:?}");
    assert_eq!(within("ended the events", client.next_event()).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_connection_cut_off_ends_every_call_that_waits() {
    let (client, server) = connect().await;
    let answers = three_waiting(&client, server, async |server| drop(server)).await;
    all_lost(client, answers).await;
}

#[tokio::test(start_paused = true)]
async fn a_connection_the_server_closes_ends_every_call_that_waits() {
    let (client, server) = connect().await;
    let answers = three_waiting(&client, server, async |server| server.close().await).await;
    all_lost(client, answers).await;
}

#[tokio::test(start_paused = true)]
async fn a_connection_cut_off_in_the_middle_of_a_reply_ends_every_call_that_waits() {
    let (client, server) = connect().await;
    let answers = three_waiting(&client, server, async |mut server| {
        server.begin_a_message().await;
    })
    .await;
    all_lost(client, answers).await;
}

#[tokio::test(start_paused = true)]
async fn what_came_before_the_connection_was_lost_is_still_had() {
    let (mut client, mut server) = connect().await;
    let (answered, lost, ()) = tokio::join!(
        client.call_raw("jobs.list", json!({})),
        client.call_raw("players.list", json!({})),
        async {
            let asked = server.asked("jobs.list").await;
            server.asked("players.list").await;
            server.event(&played(4, PlaybackStatus::Playing)).await;
            server.answer(&asked, json!({ "jobs": [] })).await;
            server.event(&played(5, PlaybackStatus::Paused)).await;
            drop(server);
        }
    );
    assert_eq!(answered.unwrap(), json!({ "jobs": [] }));
    assert!(matches!(lost, Err(Error::Transport(_))), "{lost:?}");
    assert_eq!(
        next_event(&mut client).await,
        played(4, PlaybackStatus::Playing)
    );
    assert_eq!(
        next_event(&mut client).await,
        played(5, PlaybackStatus::Paused)
    );
    assert_eq!(client.next_event().await, None);
}

// Which of the two a connection task sees first is drawn at random, so it is
// done over and over: the reply that came is had each time.
#[tokio::test(start_paused = true)]
async fn a_call_that_cannot_be_sent_takes_nothing_from_what_has_come() {
    for _ in 0..64 {
        // A call this size fills the connection, so the next waits to be sent.
        let (mut client, mut server) = connect_holding(512).await;
        let large = json!({ "name": "a".repeat(1024) });
        let (answered, lost, ()) = tokio::join!(
            client.call_raw("jobs.list", json!({})),
            async {
                // Once the first has been read.
                tokio::task::yield_now().await;
                client.call_raw("players.list", large).await
            },
            async {
                let asked = server.asked("jobs.list").await;
                tokio::task::yield_now().await;
                // Sent, and the connection lost with the call after it half
                // written: both are there for the client to find at once.
                server.answer(&asked, json!({ "jobs": [] })).await;
                server.event(&played(4, PlaybackStatus::Playing)).await;
                drop(server);
            }
        );
        assert_eq!(answered.unwrap(), json!({ "jobs": [] }));
        assert!(matches!(lost, Err(Error::Transport(_))), "{lost:?}");
        assert_eq!(
            next_event(&mut client).await,
            played(4, PlaybackStatus::Playing)
        );
        assert_eq!(client.next_event().await, None);
    }
}

/// The request whose ID a script needs, from the server's end of a pair of
/// channels.
async fn asked(calls: &mut mpsc::Receiver<String>) -> RequestId {
    let text = within("asked", calls.recv()).await.unwrap();
    let Ok(Frame::Request(request)) = Frame::decode(&text) else {
        panic!("the client sends requests: {text}");
    };
    request.id
}

fn event(revision: u64) -> String {
    Frame::Notification(Notification {
        method: EVENT_METHOD.to_owned(),
        params: serde_json::to_value(played(revision, PlaybackStatus::Playing)).ok(),
    })
    .encode()
}

// A task reads only so much before it lets others run, and a pair of channels
// makes it stop with more still there.
#[tokio::test(start_paused = true)]
async fn a_call_that_cannot_be_sent_takes_nothing_from_a_burst_longer_than_a_turn() {
    const BURST: u64 = 1_000;
    for _ in 0..64 {
        let (outgoing, mut calls) = mpsc::channel(8);
        let (server, incoming) = mpsc::channel(BURST as usize + 1);
        let mut client = Client::over_memory(outgoing, incoming);
        let begun = Instant::now();
        let (answered, lost, ()) = tokio::join!(
            client.call_raw("jobs.list", json!({})),
            async {
                tokio::task::yield_now().await;
                client.call_raw("players.list", json!({})).await
            },
            async {
                let id = asked(&mut calls).await;
                for revision in 0..BURST {
                    server.try_send(event(revision)).unwrap();
                }
                let reply = Response {
                    id: Some(id),
                    outcome: Ok(json!({ "jobs": [] })),
                };
                server.try_send(Frame::Response(reply).encode()).unwrap();
                // Nothing more can be sent, and nothing more is said.
                drop(calls);
            }
        );
        assert_eq!(answered.unwrap(), json!({ "jobs": [] }));
        assert!(matches!(lost, Err(Error::Transport(_))), "{lost:?}");
        for revision in 0..BURST {
            assert_eq!(
                next_event(&mut client).await,
                played(revision, PlaybackStatus::Playing)
            );
        }
        assert_eq!(client.next_event().await, None);
        // A server that says nothing is not waited for.
        assert_eq!(begun.elapsed(), Duration::ZERO);
        drop(server);
    }
}

#[tokio::test(start_paused = true)]
async fn a_call_that_cannot_be_sent_is_lost_though_the_server_never_stops_talking() {
    let (outgoing, calls) = mpsc::channel(8);
    let (server, incoming) = mpsc::channel(1_000);
    let client = Client::over_memory(outgoing, incoming);
    drop(calls);
    let begun = Instant::now();
    // There is more to read whenever the client looks.
    while server.try_send(event(1)).is_ok() {}
    let talking = tokio::spawn(async move {
        while !server.is_closed() {
            tokio::time::advance(Duration::from_millis(10)).await;
            while server.try_send(event(1)).is_ok() {}
        }
    });
    let lost = within("lost", client.call_raw("jobs.list", json!({}))).await;
    assert!(matches!(lost, Err(Error::Transport(_))), "{lost:?}");
    let took = begun.elapsed();
    assert!(
        (CLOSE_WAIT..CLOSE_WAIT * 2).contains(&took),
        "it took {took:?}"
    );
    within("let go of the server", talking).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_call_given_up_leaves_nothing_for_its_late_answer_to_reach() {
    let (client, mut server) = connect().await;
    let given_up = {
        let call = client.call_raw("jobs.list", json!({}));
        tokio::select! {
            answer = call => panic!("nothing answered: {answer:?}"),
            asked = server.asked("jobs.list") => asked,
        }
    };
    let (next, ()) = within("answered", async {
        tokio::join!(client.call_raw("players.list", json!({})), async {
            let asked = server.asked("players.list").await;
            server.answer(&given_up, json!({ "for": "jobs" })).await;
            server.answer(&asked, json!({ "for": "players" })).await;
        })
    })
    .await;
    assert_eq!(next.unwrap(), json!({ "for": "players" }));
}
