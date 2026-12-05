//! Replies and events in whatever order they come.

use std::sync::Arc;

use ritornel_client::contract::methods::{PlaybackGet, PlayersListCall, ServersList};
use ritornel_client::contract::{Event, NoParams, PlaybackGetParams, PlaybackStatus};
use serde_json::json;

use crate::held::{Held, desk, played, playing, seen};
use crate::server::{connect, next_event, within};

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
async fn an_event_sent_after_a_snapshot_is_not_there_before_it() {
    let (mut client, mut server) = connect().await;
    let mut held = Held::default();
    let (read, ()) = tokio::join!(client.call::<PlaybackGet>(&ASK), async {
        let asked = server.asked("playback.get").await;
        server
            .answer(&asked, playing(5, PlaybackStatus::Buffering))
            .await;
    });
    held.take_playback(read.unwrap());
    assert_eq!(client.try_next_event(), None);
    assert_eq!(held.shown(), Some((5, PlaybackStatus::Buffering)));

    server.event(&played(6, PlaybackStatus::Playing)).await;
    held.take(next_event(&mut client).await);
    assert_eq!(held.shown(), Some((6, PlaybackStatus::Playing)));
}

#[tokio::test(start_paused = true)]
async fn snapshots_answered_out_of_order_each_reach_their_call_and_the_newest_stands() {
    let (client, mut server) = connect().await;
    let held = std::cell::RefCell::new(Held::default());
    let read = async || {
        let state = client.call::<PlaybackGet>(&ASK).await.unwrap();
        held.borrow_mut().take_playback(state.clone());
        state
    };
    let (first, second, ()) = tokio::join!(read(), read(), async {
        let first = server.asked("playback.get").await;
        let second = server.asked("playback.get").await;
        server
            .answer(&second, playing(9, PlaybackStatus::Playing))
            .await;
        server
            .answer(&first, playing(8, PlaybackStatus::Paused))
            .await;
    });
    assert_eq!(first, playing(8, PlaybackStatus::Paused));
    assert_eq!(second, playing(9, PlaybackStatus::Playing));
    assert_eq!(
        held.borrow().shown(),
        Some((9, PlaybackStatus::Playing)),
        "the older one came last"
    );
}

#[tokio::test(start_paused = true)]
async fn each_resource_keeps_its_own_newest_however_they_are_mixed() {
    let (mut client, mut server) = connect().await;
    let mut held = Held::default();
    let (players, servers, ()) = tokio::join!(
        client.call::<PlaybackGet>(&ASK),
        client.call::<ServersList>(&NoParams {}),
        async {
            let player = server.asked("playback.get").await;
            let servers = server.asked("servers.list").await;
            server.event(&seen(12, false)).await;
            // Newer than the server's, and of another resource.
            server.event(&played(40, PlaybackStatus::Playing)).await;
            server
                .answer(&servers, json!({ "servers": [desk(11, true)] }))
                .await;
            server.event(&played(41, PlaybackStatus::Paused)).await;
            server
                .answer(&player, playing(39, PlaybackStatus::Stopped))
                .await;
        }
    );
    while let Some(event) = client.try_next_event() {
        held.take(event.unwrap());
    }
    held.take_playback(players.unwrap());
    for server in servers.unwrap().servers {
        held.take_server(server);
    }
    assert_eq!(held.shown(), Some((41, PlaybackStatus::Paused)));
    assert_eq!(
        held.servers.into_values().collect::<Vec<_>>(),
        [desk(12, false)]
    );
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
