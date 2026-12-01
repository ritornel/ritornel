//! A connection lost with calls waiting, at each point it can be.

use futures_util::future::join_all;
use ritornel_client::contract::PlaybackStatus;
use ritornel_client::{Client, Error};
use serde_json::{Value, json};

use crate::held::played;
use crate::server::{Server, connect, connect_holding, next_event, within};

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
