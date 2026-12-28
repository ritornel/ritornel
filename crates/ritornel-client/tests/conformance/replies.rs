//! Replies and events in whatever order they come.

use std::sync::Arc;

use ritornel_client::contract::methods::{PlaybackGet, PlayersListCall};
use ritornel_client::contract::{Event, NoParams, PlaybackGetParams, PlaybackStatus};
use serde_json::json;

use crate::held::{Held, played, playing};
use crate::server::{connect, within};

const ASK: PlaybackGetParams = PlaybackGetParams { player_id: None };

#[tokio::test(start_paused = true)]
async fn a_snapshot_answered_after_a_newer_event_does_not_undo_it() {
    let (mut client, mut server) = connect().await;
    let (read, ()) = tokio::join!(client.call::<PlaybackGet>(&ASK), async {
        let asked = server.asked("playback.get").await;
        // Read at 5, and held up while the player moves on.
        server.event(&played(6, PlaybackStatus::Paused)).await;
        server.event(&played(7, PlaybackStatus::Playing)).await;
        server
            .answer(&asked, playing(5, PlaybackStatus::Buffering))
            .await;
    });
    let read = read.unwrap();
    assert_eq!(read, playing(5, PlaybackStatus::Buffering));

    // What was sent before the reply is there to be read once it has come,
    // and which of the two a program takes first makes no difference.
    let events: Vec<Event> = std::iter::from_fn(|| client.try_next_event())
        .map(|item| item.unwrap())
        .collect();
    assert_eq!(
        events,
        [
            played(6, PlaybackStatus::Paused),
            played(7, PlaybackStatus::Playing)
        ]
    );
    let (mut reply_first, mut events_first) = (Held::default(), Held::default());
    reply_first.take_playback(read.clone());
    for event in events {
        reply_first.take(event.clone());
        events_first.take(event);
    }
    events_first.take_playback(read);
    assert_eq!(reply_first.shown(), Some((7, PlaybackStatus::Playing)));
    assert_eq!(events_first, reply_first);
}

#[tokio::test(start_paused = true)]
async fn events_read_on_a_task_of_their_own_are_whole_and_in_order() {
    let (mut client, mut server) = connect().await;
    let mut events = client.take_events();
    let client = Arc::new(client);
    let reader = tokio::spawn(async move {
        let mut held = Held::default();
        let mut revisions = Vec::new();
        while let Some(event) = events.recv().await {
            held.take(event.unwrap());
            revisions.extend(held.shown().map(|(revision, _)| revision));
        }
        (held, revisions)
    });
    for revision in 1..=100 {
        server
            .event(&played(revision, PlaybackStatus::Playing))
            .await;
        // A reply between any two takes nothing from them.
        let (players, ()) = tokio::join!(client.call::<PlayersListCall>(&NoParams {}), async {
            let asked = server.asked("players.list").await;
            server.answer(&asked, json!({ "players": [] })).await;
        });
        assert_eq!(players.unwrap().players, []);
    }
    server.close().await;
    let (held, revisions) = within("ended the events", reader).await.unwrap();
    assert_eq!(held.shown(), Some((100, PlaybackStatus::Playing)));
    assert_eq!(revisions, (1..=100).collect::<Vec<u64>>());
}
