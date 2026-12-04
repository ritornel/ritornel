//! A connection lost and made again: nothing is replayed, so a program asks
//! for everything again, and what it is then told stands alone.

use ritornel_client::contract::methods::{
    EventsSubscribe, PlaybackGet, PlaybackPause, ServerHello,
};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, Event, HelloParams, LibraryChange, LibraryEvent, ListEvent,
    MIN_CONTRACT_VERSION, PlaybackChanged, PlaybackCommandParams, PlaybackGetParams, PlaybackState,
    PlaybackStatus, Receipt, ReceiptStatus, Subscriptions, Topic,
};
use ritornel_client::{Client, Error};
use serde_json::json;

use crate::held::{Held, played, playing};
use crate::server::{Server, connect, id, next_event, within};

const ASK: PlaybackGetParams = PlaybackGetParams { player: None };

/// Connects, says hello, subscribes and reads the player again, as a program
/// does each time. The server says `meanwhile` once the program is subscribed
/// and before it answers with `snapshot`.
async fn restated(meanwhile: &[Event], snapshot: PlaybackState) -> (Client, Server, Held) {
    let (mut client, mut server) = connect().await;
    let mut held = Held::default();
    let hello = HelloParams {
        presence: None,
        name: "test".to_owned(),
        kind: ClientKind::Cli,
        version: "1".to_owned(),
        contract_version: CONTRACT_VERSION,
        min_contract_version: MIN_CONTRACT_VERSION,
    };
    let (read, ()) = tokio::join!(
        async {
            let server = client.hello(&hello).await?.server;
            assert_eq!(server.server_id, id(0x11));
            assert_eq!(
                client.subscribe(&[Topic::Playback]).await?.topics,
                [Topic::Playback]
            );
            client.call::<PlaybackGet>(&ASK).await
        },
        async {
            let (asked, said) = server.asked_for::<ServerHello>().await;
            assert_eq!(said, hello);
            let descriptor = json!({
                "serverId": id(0x11), "name": "desk", "role": "hub",
                "contractVersion": CONTRACT_VERSION,
                "minContractVersion": MIN_CONTRACT_VERSION,
                "capabilities": [],
                "limits": { "maxMessageBytes": 1024 }, "permissions": [],
            });
            server.answer(&asked, descriptor).await;
            let (asked, wanted) = server.asked_for::<EventsSubscribe>().await;
            let topics = wanted.topics;
            server
                .answer(
                    &asked,
                    Subscriptions {
                        player: None,
                        topics,
                        server: None,
                    },
                )
                .await;
            let asked = server.asked("playback.get").await;
            for event in meanwhile {
                server.event(event).await;
            }
            server.answer(&asked, snapshot).await;
        }
    );
    held.take_playback(read.unwrap());
    while let Some(event) = client.try_next_event() {
        held.take(event.unwrap());
    }
    (client, server, held)
}

/// Every event of a connection that has ended, to the end of them.
async fn rest(client: &mut Client) -> Vec<Event> {
    let mut left = Vec::new();
    while let Some(event) = within("ended the events", client.next_event()).await {
        left.push(event.expect("no event stream error"));
    }
    left
}

#[tokio::test(start_paused = true)]
async fn what_was_missed_while_away_is_restated_and_one_event_stands_for_many() {
    let (mut client, mut server, mut held) =
        restated(&[], playing(3, PlaybackStatus::Stopped)).await;
    server.event(&played(4, PlaybackStatus::Playing)).await;
    held.take(next_event(&mut client).await);
    assert_eq!(held.shown(), Some((4, PlaybackStatus::Playing)));

    // Lost: 5 to 7 are never sent, and nothing of them comes later.
    drop(server);
    assert_eq!(rest(&mut client).await, []);

    // 8 is read for the reply, and 9, which 10 to 12 were merged into, goes
    // out before it.
    let (mut client, mut server, held) = restated(
        &[played(12, PlaybackStatus::Paused)],
        playing(8, PlaybackStatus::Playing),
    )
    .await;
    assert_eq!(held.shown(), Some((12, PlaybackStatus::Paused)));

    // And it goes on from there.
    let mut held = held;
    server.event(&played(13, PlaybackStatus::Playing)).await;
    held.take(next_event(&mut client).await);
    assert_eq!(held.shown(), Some((13, PlaybackStatus::Playing)));
}

#[tokio::test(start_paused = true)]
async fn a_server_started_again_counts_from_the_start_and_nothing_old_outranks_it() {
    let (mut before, mut server, held) = restated(&[], playing(40, PlaybackStatus::Playing)).await;
    assert_eq!(held.shown(), Some((40, PlaybackStatus::Playing)));
    // On its way as the server stops, and read only after the next one has
    // been: it is on the old connection, and stays there.
    server.event(&played(41, PlaybackStatus::Stopped)).await;
    server.close().await;

    let (mut after, server, held) = restated(
        &[played(2, PlaybackStatus::Paused)],
        playing(1, PlaybackStatus::Paused),
    )
    .await;
    assert_eq!(held.shown(), Some((2, PlaybackStatus::Paused)));
    assert_eq!(
        rest(&mut before).await,
        [played(41, PlaybackStatus::Stopped)]
    );
    assert_eq!(after.try_next_event(), None);
    drop(server);
    assert_eq!(rest(&mut after).await, []);
}

#[tokio::test(start_paused = true)]
async fn an_event_merged_from_several_says_all_they_said() {
    let (mut client, mut server) = connect().await;
    let library = Event::Library(LibraryEvent {
        library_revision: 9,
        changed: vec![
            LibraryChange::Membership,
            LibraryChange::Metadata,
            LibraryChange::Stats,
            LibraryChange::Ratings,
        ],
    });
    let list = Event::List(ListEvent {
        view: "v1".to_owned(),
        library_revision: 9,
        reorder: true,
    });
    server.event(&library).await;
    server.event(&Event::Players).await;
    server.event(&list).await;
    for event in [library, Event::Players, list] {
        assert_eq!(next_event(&mut client).await, event);
    }
}

#[tokio::test(start_paused = true)]
async fn a_command_cut_off_is_sent_again_under_its_key_and_gets_its_first_receipt() {
    let pause = PlaybackCommandParams {
        player: None,
        idempotency_key: id(0xc1),
    };
    let receipt = PlaybackChanged {
        receipt: Receipt {
            command_id: id(0xc1),
            status: ReceiptStatus::Done,
            revision: None,
        },
        queue_revision: 1,
        entry_id: None,
    };
    let (client, mut server) = connect().await;
    let (cut_off, ()) = tokio::join!(client.call::<PlaybackPause>(&pause), async {
        // Carried out, with the answer lost.
        server.asked("playback.pause").await;
        drop(server);
    });
    assert!(matches!(cut_off, Err(Error::Transport(_))), "{cut_off:?}");

    let (client, mut server) = connect().await;
    let (again, ()) = tokio::join!(client.call::<PlaybackPause>(&pause), async {
        let (asked, params) = server.asked_for::<PlaybackPause>().await;
        assert_eq!(params, pause);
        server.answer(&asked, &receipt).await;
    });
    assert_eq!(again.unwrap(), receipt);
}
