use ritornel_client::contract::methods::{
    LinkConfirm, LinkRenew, LinkRotate, LinkUnlink, PlayersListCall,
};
use ritornel_client::contract::{
    LinkRenewParams, LinkRotateParams, LinkUnlinkParams, PlayerInfo, link_renew_proof,
};

use super::*;

type Id = ritornel_client::contract::Id;

fn server_db(scratch: &Scratch, name: &str) -> rusqlite::Connection {
    rusqlite::Connection::open(scratch.data_dir(name).join("server.db")).unwrap()
}

/// The token the satellite holds, as its `server.db` keeps it.
fn token(scratch: &Scratch) -> String {
    server_db(scratch, "desk")
        .query_row("SELECT token FROM hub_link", [], |row| row.get(0))
        .unwrap()
}

/// What a satellite's player announced to its hub, as the hub keeps it.
fn announced(scratch: &Scratch) -> i64 {
    server_db(scratch, "hub")
        .query_row(
            "SELECT count(*) FROM server_setting WHERE key LIKE 'player.%'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// How many link sessions the hub has that are not revoked.
fn active(scratch: &Scratch) -> i64 {
    server_db(scratch, "hub")
        .query_row(
            "SELECT count(*) FROM session
             WHERE peer_server_pid IS NOT NULL AND revoked_at_ms IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

async fn status(client: &Client) -> LinkStatus {
    client.call::<LinkStatusCall>(&NoParams {}).await.unwrap()
}

async fn unlink_as(
    client: &Client,
    idempotency_key: Id,
    server_id: Option<Id>,
) -> Result<LinkStatus, ritornel_client::Error> {
    client
        .call::<LinkUnlink>(&LinkUnlinkParams {
            idempotency_key,
            server_id,
        })
        .await
}

async fn unlink(
    client: &Client,
    server_id: Option<Id>,
) -> Result<LinkStatus, ritornel_client::Error> {
    unlink_as(client, key(), server_id).await
}

async fn rotate(
    client: &Client,
    idempotency_key: Id,
) -> Result<LinkStatus, ritornel_client::Error> {
    client
        .call::<LinkRotate>(&LinkRotateParams { idempotency_key })
        .await
}

fn reason(error: &ritornel_client::Error) -> Option<String> {
    match error {
        ritornel_client::Error::Call(error) => error
            .data
            .details
            .get("reason")
            .and_then(|reason| reason.as_str())
            .map(str::to_owned),
        _ => None,
    }
}

fn hello() -> HelloParams {
    HelloParams {
        presence: None,
        name: "desk".to_owned(),
        kind: ClientKind::Server,
        version: "1".to_owned(),
        contract_version: CONTRACT_VERSION,
    }
}

/// A socket at `hub` with the link token `token`, that has said hello.
async fn greeted(hub: &Server, token: &str) -> Client {
    let client = linked_socket(hub, &Credential::new(token)).await;
    client.hello(&hello()).await.unwrap();
    client
}

/// What the hub answers `token` with over TLS.
async fn takes(hub: &Server, token: &str) -> bool {
    match get_linked(hub, route::HEALTH, &Credential::new(token)).await {
        200 => true,
        401 => false,
        other => panic!("HTTP {other}"),
    }
}

/// Waits until the hub has closed `socket`.
async fn closed(socket: &mut Client) {
    while socket.next_event().await.is_some() {}
}

async fn players(client: &Client) -> Vec<PlayerInfo> {
    client
        .call::<PlayersListCall>(&NoParams {})
        .await
        .unwrap()
        .players
}

/// Waits until the hub lists `player` as reachable.
async fn present(hub_client: &Client, player: Id) {
    while !players(hub_client)
        .await
        .iter()
        .any(|row| row.player_id == player && row.reachable)
    {
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until a library call goes through the satellite to its hub.
async fn forwards(desk_client: &Client) {
    while desk_client
        .call::<LibraryStats>(&NoParams {})
        .await
        .is_err()
    {
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What the satellite `desk` signs to renew the token `held` at `hub`.
fn proof(scratch: &Scratch, hub: Id, desk: Id, held: &str) -> String {
    let seed: [u8; 32] = server_db(scratch, "desk")
        .query_row("SELECT signing_key FROM server_identity", [], |row| {
            row.get(0)
        })
        .unwrap();
    let hash = ritornel_engine::SessionToken::new(held).hash();
    let signer = ritornel_engine::Signer::from_seed(seed);
    hex::encode(&signer.sign(&link_renew_proof(hub, desk, &hash)))
}

/// Asks the hub, on a socket of its own, for a token in place of `held`.
async fn renew(scratch: &Scratch, hub: &Server, desk: Id, held: &str) -> String {
    greeted(hub, held)
        .await
        .call::<LinkRenew>(&LinkRenewParams {
            proof: proof(scratch, hub.server_id(), desk, held),
        })
        .await
        .unwrap()
        .token
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_unlinks_a_satellite_and_keeps_what_it_heard() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, mut desk_client) = linked_player(&scratch).await;
        let ids = song_ids(&desk_client.list_open(&songs()).await.unwrap().rows);
        play_to_the_end(&mut desk_client, PlaySource::Tracks { ids: ids.clone() }).await;
        delivered(&scratch).await;
        present(&hub_client, desk.server_id()).await;
        let held = token(&scratch);
        let mut socket = greeted(&hub, &held).await;
        assert_eq!(announced(&scratch), 1);

        // Only the hub's own machine unlinks, and by name.
        let refused = socket
            .call_raw(
                "link.unlink",
                serde_json::json!({ "idempotencyKey": key() }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");
        let refused = unlink(&hub_client, None).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Invalid), "{refused}");
        let refused = unlink(&hub_client, Some(hub.server_id()))
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::NotFound), "{refused}");

        let command = key();
        let after = unlink_as(&hub_client, command, Some(desk.server_id()))
            .await
            .unwrap();
        assert_eq!((after.role, after.satellites.len()), (ServerRole::Hub, 0));
        // Its token opens nothing, and what it had open is closed.
        closed(&mut socket).await;
        assert!(!takes(&hub, &held).await);
        assert!(matches!(
            Client::connect_over(tls(&hub).await, hub.endpoint(), &Credential::new(&held)).await,
            Err(ritornel_client::Error::Refused { status: 401 })
        ));
        // Its player is gone, not away.
        assert!(
            players(&hub_client)
                .await
                .iter()
                .all(|row| row.player_id != desk.server_id())
        );
        assert_eq!(announced(&scratch), 0);
        // Its listens, and its place in the registry, stay.
        assert_eq!(at_hub(&scratch, desk.server_id()).len(), ids.len());

        // The satellite says what is wrong, and what to do.
        while !status(&desk_client)
            .await
            .hub
            .unwrap()
            .problem
            .is_some_and(|why| why.contains("join it again"))
        {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Joined again with a new invite, and sent again, the command does
        // not end that link.
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        forwards(&desk_client).await;
        present(&hub_client, desk.server_id()).await;
        let again = unlink_as(&hub_client, command, Some(desk.server_id()))
            .await
            .unwrap();
        assert_eq!(again.satellites.len(), 1);
        let reused = unlink_as(&hub_client, command, None).await.unwrap_err();
        assert_eq!(code(&reused), Some(ErrorCode::IdempotencyMismatch));
        assert!(takes(&hub, &token(&scratch)).await);
        play_to_the_end(&mut desk_client, PlaySource::Tracks { ids: ids.clone() }).await;
        delivered(&scratch).await;
        assert_eq!(at_hub(&scratch, desk.server_id()).len(), 2 * ids.len());
    })
    .await;
}

/// A hub that sends each master's parts `pace` apart, and a satellite with a
/// player, linked.
async fn linked_to_a_slow_hub(
    scratch: &Scratch,
    pace: Duration,
) -> (Server, Client, Server, Client) {
    let hub = start_with_run(
        scratch,
        "hub",
        Run {
            audio_pace: Some(pace),
            ..Run::default()
        },
    )
    .await;
    let mut hub_client = client(scratch, "hub", &hub).await;
    hub_client.create_library(key()).await.unwrap();
    scan(scratch, &mut hub_client).await;
    let desk = start_playing_with(scratch, "desk", 100, None).await;
    let desk_client = client(scratch, "desk", &desk).await;
    join(&desk_client, &invite(&hub, &hub_client).await)
        .await
        .unwrap();
    (hub, hub_client, desk, desk_client)
}

/// Starts playing, and waits until a master is being pulled for it.
async fn pulling(scratch: &Scratch, desk_client: &Client) {
    let ids = song_ids(&desk_client.list_open(&songs()).await.unwrap().rows);
    desk_client
        .call::<PlaybackPlay>(&PlaybackPlayParams {
            player: None,
            idempotency_key: key(),
            source: PlaySource::Tracks { ids },
            start: None,
            context: None,
            shuffle: None,
        })
        .await
        .unwrap();
    while partial(scratch).is_empty() {
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unlinking_on_the_hub_cuts_off_a_master_being_sent() {
    bounded(async {
        let scratch = Scratch::new();
        // The pull would outlast the test.
        let (_hub, hub_client, desk, desk_client) = linked_to_a_slow_hub(&scratch, PULL_PACE).await;
        pulling(&scratch, &desk_client).await;
        unlink(&hub_client, Some(desk.server_id())).await.unwrap();
        while !partial(&scratch).is_empty() {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_unlinks_itself_while_its_hub_is_away_and_joins_again() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, mut desk_client) = linked_player(&scratch).await;
        let ids = song_ids(&desk_client.list_open(&songs()).await.unwrap().rows);
        play_to_the_end(&mut desk_client, PlaySource::Tracks { ids: ids.clone() }).await;
        delivered(&scratch).await;
        assert!(!cached(&scratch).is_empty());
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        // One more listen, which the hub has not.
        play_to_the_end(&mut desk_client, PlaySource::Tracks { ids: vec![ids[0]] }).await;
        assert_eq!(waiting(&scratch), 1);

        let other = unlink(&desk_client, Some(desk.server_id()))
            .await
            .unwrap_err();
        assert_eq!(code(&other), Some(ErrorCode::NotFound), "{other}");
        let command = key();
        let after = unlink_as(&desk_client, command, None).await.unwrap();
        assert_eq!((after.role, after.hub), (ServerRole::Unassigned, None));
        let now = desk_client.status().await.unwrap();
        assert_eq!((now.role, now.library), (ServerRole::Unassigned, None));
        // What it kept of the hub's library is gone, and its listen is not.
        assert_eq!(cached(&scratch), Vec::<PathBuf>::new());
        let index = scratch.data_dir("desk").join("cache/audio-index.json");
        let index: serde_json::Value =
            serde_json::from_slice(&std::fs::read(index).unwrap()).unwrap();
        assert_eq!(index, serde_json::json!({ "copies": {}, "tracks": {} }));
        assert_eq!(waiting(&scratch), 1);
        assert_eq!(
            server_db(&scratch, "desk")
                .query_row("SELECT count(*) FROM hub_link", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        // The queue stays.
        let window = desk_client
            .call::<QueueWindow>(&QueueWindowParams {
                player: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        assert_eq!(window.entries.len(), 1);
        // There is nothing more to unlink, and the command again is done.
        let refused = unlink(&desk_client, None).await.unwrap_err();
        assert_eq!(reason(&refused).as_deref(), Some("not_linked"), "{refused}");
        let refused = rotate(&desk_client, key()).await.unwrap_err();
        assert_eq!(reason(&refused).as_deref(), Some("not_linked"), "{refused}");
        unlink_as(&desk_client, command, None).await.unwrap();

        // It is unassigned when it starts again, too, and joins.
        drop(desk_client);
        desk.stop().await.unwrap();
        let desk = start_playing_with(&scratch, "desk", 100, None).await;
        let mut desk_client = client(&scratch, "desk", &desk).await;
        assert_eq!(status(&desk_client).await.role, ServerRole::Unassigned);
        let hub = restart_hub(&scratch, port).await;
        let hub_client = client(&scratch, "hub", &hub).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        // The listen that waited is delivered, and it plays.
        delivered(&scratch).await;
        assert_eq!(at_hub(&scratch, desk.server_id()).len(), ids.len() + 1);
        play_to_the_end(&mut desk_client, PlaySource::Tracks { ids: ids.clone() }).await;
        unlink_as(&desk_client, command, None).await.unwrap();
        assert_eq!(status(&desk_client).await.role, ServerRole::Satellite);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_unlinked_as_it_pulls_stops_and_may_make_a_library_of_its_own() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, hub_client, desk, desk_client) = linked_to_a_slow_hub(&scratch, PULL_PACE).await;
        present(&hub_client, desk.server_id()).await;
        pulling(&scratch, &desk_client).await;
        unlink(&desk_client, None).await.unwrap();
        let state = desk_client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(state.status, PlaybackStatus::Stopped);
        while !partial(&scratch).is_empty() {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Its presence ends at the hub, which knows of it until it is
        // unlinked there too.
        while players(&hub_client)
            .await
            .iter()
            .any(|row| row.player_id == desk.server_id() && row.reachable)
        {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(status(&hub_client).await.satellites.len(), 1);
        desk_client.create_library(key()).await.unwrap();
        assert_eq!(status(&desk_client).await.role, ServerRole::Hub);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_joins_its_hub_again_after_the_hub_is_restored() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, mut desk_client) = linked(&scratch).await;
        let before = status(&desk_client).await.hub.unwrap();
        let held = token(&scratch);
        // A subscription made on the link there is.
        desk_client.subscribe(&[Topic::Library]).await.unwrap();

        // The hub comes back as it was before the satellite joined, on
        // another port.
        drop(hub_client);
        hub.stop().await.unwrap();
        server_db(&scratch, "hub")
            .execute("DELETE FROM session WHERE peer_server_pid IS NOT NULL", [])
            .unwrap();
        let hub = start(&scratch, "hub").await;
        let hub_client = client(&scratch, "hub", &hub).await;
        assert!(!takes(&hub, &held).await);

        // Another hub does not take the satellite without it being unlinked.
        let other = start(&scratch, "other").await;
        let other_client = client(&scratch, "other", &other).await;
        other_client.create_library(key()).await.unwrap();
        let elsewhere = invite(&other, &other_client).await;
        let refused = join(&desk_client, &elsewhere).await.unwrap_err();
        assert_eq!(
            reason(&refused).as_deref(),
            Some("another_hub"),
            "{refused}"
        );
        // Nor one that gives itself the hub's ID.
        let mut posing = InviteLink::parse(&elsewhere).unwrap();
        posing.hub = hub.server_id();
        let refused = join(&desk_client, &posing.to_string()).await.unwrap_err();
        assert_eq!(
            reason(&refused).as_deref(),
            Some("another_key"),
            "{refused}"
        );
        assert_eq!(token(&scratch), held);
        // The invite the refusals named was not spent.
        let parsed = InviteLink::parse(&elsewhere).unwrap();
        let (taken, body) = post(&other, &request(&parsed, key(), 9)).await;
        assert_eq!(taken, 200, "{body}");

        let command = key();
        let link = invite(&hub, &hub_client).await;
        let again = async || {
            desk_client
                .call::<LinkJoin>(&LinkJoinParams {
                    idempotency_key: command,
                    link: link.clone(),
                })
                .await
        };
        let joined = again().await.unwrap().hub.unwrap();
        assert_eq!(
            (joined.server_id, joined.library_id),
            (before.server_id, before.library_id)
        );
        assert_eq!(joined.routes, [hub.endpoint().to_string()]);
        let now = token(&scratch);
        assert_ne!(now, held);
        assert!(takes(&hub, &now).await);
        // Sent again, it does not spend an invite, and changes nothing.
        again().await.unwrap();
        assert_eq!(token(&scratch), now);
        forwards(&desk_client).await;
        // The session hears the hub's events again without a call.
        let mut rating = 0;
        while !matches!(desk_client.try_next_event(), Some(Event::Library(_))) {
            rating = rating % 5 + 1;
            rate(&hub_client, rating).await;
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(status(&hub_client).await.satellites.len(), 1);
        assert_eq!(active(&scratch), 1);

        // Its link is the new one when it starts again.
        drop(desk_client);
        desk.stop().await.unwrap();
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        forwards(&desk_client).await;
        assert_eq!(
            status(&desk_client).await.hub.unwrap().routes,
            joined.routes
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_refuses_its_hub_with_another_library() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = linked(&scratch).await;
        let held = token(&scratch);
        // As if the link had been made to another of the hub's libraries.
        server_db(&scratch, "desk")
            .execute("UPDATE hub_link SET library_id = ?1", [[9_u8; 16]])
            .unwrap();
        let refused = join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap_err();
        assert_eq!(
            reason(&refused).as_deref(),
            Some("another_library"),
            "{refused}"
        );
        assert_eq!(token(&scratch), held);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_rotates_its_token_and_goes_on() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, mut desk_client) = linked_player(&scratch).await;
        present(&hub_client, desk.server_id()).await;
        desk_client.subscribe(&[Topic::Library]).await.unwrap();
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        let before = status(&hub_client).await.satellites;
        let held = token(&scratch);
        let mut socket = greeted(&hub, &held).await;

        let command = key();
        let after = rotate(&desk_client, command).await.unwrap();
        assert_eq!(after.hub.unwrap().server_id, hub.server_id());
        let now = token(&scratch);
        assert_ne!(now, held);
        // The hub has ended the old token, with what it had open, and takes
        // the new one, which grants what the old did.
        closed(&mut socket).await;
        assert!(!takes(&hub, &held).await);
        assert!(takes(&hub, &now).await);
        assert_eq!(active(&scratch), 1);
        let satellites = status(&hub_client).await.satellites;
        assert_eq!(satellites.len(), 1);
        assert_eq!(
            (
                satellites[0].server_id,
                &satellites[0].name,
                satellites[0].token_role
            ),
            (before[0].server_id, &before[0].name, before[0].token_role)
        );
        // Calls, presence and events go on.
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        present(&hub_client, desk.server_id()).await;
        rate(&hub_client, 3).await;
        loop {
            if let Event::Library(_) = desk_client.next_event().await.unwrap() {
                break;
            }
        }
        // Sent again, it is not carried out again.
        rotate(&desk_client, command).await.unwrap();
        assert_eq!(token(&scratch), now);
        rotate(&desk_client, key()).await.unwrap();
        assert_ne!(token(&scratch), now);
        assert!(!takes(&hub, &now).await);
        assert_eq!(active(&scratch), 1);

        // The new token is the link's when both start again.
        drop(desk_client);
        desk.stop().await.unwrap();
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        let hub = restart_hub(&scratch, port).await;
        assert!(takes(&hub, &token(&scratch)).await);
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        forwards(&desk_client).await;

        // With the hub away nothing changes.
        let held = token(&scratch);
        hub.stop().await.unwrap();
        let refused = rotate(&desk_client, key()).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Unavailable), "{refused}");
        assert_eq!(token(&scratch), held);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_master_being_pulled_survives_a_rotation() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, _hub_client, _desk, mut desk_client) =
            linked_to_a_slow_hub(&scratch, Duration::from_secs(1)).await;
        desk_client.subscribe(&[Topic::Playback]).await.unwrap();
        pulling(&scratch, &desk_client).await;
        rotate(&desk_client, key()).await.unwrap();
        // Neither failed nor paused for it.
        loop {
            if let Event::Playback(event) = desk_client.next_event().await.unwrap() {
                match event.state.status {
                    PlaybackStatus::Stopped => break,
                    PlaybackStatus::Paused => panic!("{:?}", event.state),
                    PlaybackStatus::Buffering | PlaybackStatus::Playing => {}
                }
            }
        }
        let window = desk_client
            .call::<QueueWindow>(&QueueWindowParams {
                player: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        assert!(
            window
                .entries
                .iter()
                .all(|entry| entry.failed_reason.is_none()),
            "{window:?}"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn both_tokens_work_until_the_new_one_is_used() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        // The satellite's part is played here.
        drop(desk_client);
        let id = desk.server_id();
        desk.stop().await.unwrap();
        let old = token(&scratch);

        // A token does not renew itself: the satellite proves its key, for
        // this hub and this token.
        let socket = greeted(&hub, &old).await;
        let thief = ritornel_engine::Signer::from_seed([9; 32]);
        let hash = ritornel_engine::SessionToken::new(&old).hash();
        for wrong in [
            String::new(),
            hex::encode(&thief.sign(&link_renew_proof(hub.server_id(), id, &hash))),
            proof(&scratch, hub.server_id(), id, "another token"),
            proof(&scratch, id, id, &old),
        ] {
            let refused = socket
                .call::<LinkRenew>(&LinkRenewParams { proof: wrong })
                .await
                .unwrap_err();
            assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");
        }
        assert_eq!(active(&scratch), 1);
        // And no client renews one, or confirms one.
        for method in ["link.renew", "link.confirm"] {
            let refused = hub_client
                .call_raw(method, serde_json::json!({}))
                .await
                .unwrap_err();
            assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{method}");
        }

        // One whose answer is lost gives way to the next.
        let lost = renew(&scratch, &hub, id, &old).await;
        let new = renew(&scratch, &hub, id, &old).await;
        assert!(!takes(&hub, &lost).await);
        assert_eq!(active(&scratch), 2);
        // Listed once.
        assert_eq!(status(&hub_client).await.satellites.len(), 1);

        // The old one works, and using it ends nothing, even confirmed.
        assert!(takes(&hub, &old).await);
        let _other = greeted(&hub, &old).await;
        socket.call::<LinkConfirm>(&NoParams {}).await.unwrap();
        socket.call::<LibraryStats>(&NoParams {}).await.unwrap();
        // So does the new, until it opens a session.
        assert!(takes(&hub, &new).await);
        assert_eq!(active(&scratch), 2);

        // A hub that starts again takes both.
        let port = hub.endpoint().port();
        drop((socket, hub_client));
        hub.stop().await.unwrap();
        let hub = restart_hub(&scratch, port).await;
        assert!(takes(&hub, &old).await && takes(&hub, &new).await);
        let mut socket = greeted(&hub, &old).await;

        let confirmed = linked_socket(&hub, &Credential::new(&new)).await;
        assert!(takes(&hub, &old).await);
        confirmed.hello(&hello()).await.unwrap();
        closed(&mut socket).await;
        assert!(!takes(&hub, &old).await);
        assert_eq!(active(&scratch), 1);
        // Confirmed in words as well, which changes nothing more.
        confirmed.call::<LinkConfirm>(&NoParams {}).await.unwrap();
        confirmed.call::<LibraryStats>(&NoParams {}).await.unwrap();
        assert!(takes(&hub, &new).await);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_cut_short_is_finished_or_forgotten_by_the_next_run() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked(&scratch).await;
        let id = desk.server_id();
        drop(desk_client);
        desk.stop().await.unwrap();

        // Stopped after the hub issued a token and before it was kept: the
        // old one is the link's, and the satellite rotates again.
        let old = token(&scratch);
        let unkept = renew(&scratch, &hub, id, &old).await;
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        forwards(&desk_client).await;
        assert!(takes(&hub, &old).await);
        rotate(&desk_client, key()).await.unwrap();
        assert!(!takes(&hub, &old).await);
        assert!(!takes(&hub, &unkept).await);
        assert_eq!(active(&scratch), 1);
        drop(desk_client);
        desk.stop().await.unwrap();

        // Stopped after the new one was kept and before it was confirmed:
        // the hello of the next run confirms it.
        let old = token(&scratch);
        let kept = renew(&scratch, &hub, id, &old).await;
        server_db(&scratch, "desk")
            .execute("UPDATE hub_link SET token = ?1", [&kept])
            .unwrap();
        assert!(takes(&hub, &old).await);
        let desk = start(&scratch, "desk").await;
        while takes(&hub, &old).await {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(takes(&hub, &kept).await);
        assert_eq!(active(&scratch), 1);
        let desk_client = client(&scratch, "desk", &desk).await;
        forwards(&desk_client).await;
        assert_eq!(status(&hub_client).await.satellites.len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_token_seen_in_plain_http_is_revoked_at_once() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked_player(&scratch).await;
        // Each route a token may come to in the open, those that ask for no
        // credential among them.
        for path in [
            route::HEALTH,
            route::DESCRIPTOR,
            route::WS,
            "/v1/nothing-here",
            route::LINK,
        ] {
            present(&hub_client, desk.server_id()).await;
            let held = token(&scratch);
            let credential = Credential::new(&held);
            let mut socket = greeted(&hub, &held).await;
            let status_code = if path == route::LINK {
                // A join is refused as ever, with the invite it names.
                let link = invite(&hub, &hub_client).await;
                let parsed = InviteLink::parse(&link).unwrap();
                let stream = tokio::net::TcpStream::connect(hub.endpoint())
                    .await
                    .unwrap();
                let asked = request(&parsed, key(), 9);
                let answer = ritornel_client::post_over(
                    stream,
                    hub.endpoint(),
                    path,
                    Some(&credential),
                    &asked,
                )
                .await
                .unwrap();
                assert_eq!(post(&hub, &asked).await.0, 403);
                answer.status
            } else {
                ritornel_client::get(hub.endpoint(), path, Some(&credential))
                    .await
                    .unwrap()
                    .status
            };
            let expected = if path == route::LINK { 409 } else { 401 };
            assert_eq!(status_code, expected, "{path}");
            // As the refusal comes, the token opens nothing over TLS either,
            // and what it had open is closed.
            assert!(!takes(&hub, &held).await, "{path}");
            closed(&mut socket).await;
            assert_eq!(active(&scratch), 0, "{path}");
            assert_eq!(status(&hub_client).await.satellites.len(), 0, "{path}");
            assert!(
                players(&hub_client)
                    .await
                    .iter()
                    .all(|row| row.player_id != desk.server_id())
            );
            // Again, it is any unknown token.
            let again = ritornel_client::get(hub.endpoint(), route::HEALTH, Some(&credential))
                .await
                .unwrap();
            assert_eq!(again.status, 401);

            join(&desk_client, &invite(&hub, &hub_client).await)
                .await
                .unwrap();
        }

        // The local owner's plain HTTP is as it was, a wrong token revokes
        // nothing, and the satellite's link stands.
        let owner = std::fs::read_to_string(scratch.data_dir("hub").join("credential")).unwrap();
        for (token, expected) in [(owner.as_str(), 200), ("unknown", 401)] {
            let credential = Credential::new(token);
            let health = ritornel_client::get(hub.endpoint(), route::HEALTH, Some(&credential))
                .await
                .unwrap();
            assert_eq!(health.status, expected);
        }
        ritornel_client::ticket(hub.endpoint(), &Credential::new(&owner))
            .await
            .unwrap();
        assert_eq!(status(&hub_client).await.satellites.len(), 1);
        forwards(&desk_client).await;

        // The token is in no log.
        let exposed = token(&scratch);
        let logs = scratch.data_dir("hub").join("logs");
        for entry in std::fs::read_dir(logs).into_iter().flatten().flatten() {
            let text = std::fs::read_to_string(entry.path()).unwrap();
            assert!(!text.contains(&exposed));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exposed_token_ends_alone_while_it_is_being_replaced() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked(&scratch).await;
        let id = desk.server_id();
        drop(desk_client);
        desk.stop().await.unwrap();
        let old = token(&scratch);
        let new = renew(&scratch, &hub, id, &old).await;
        let plain =
            ritornel_client::get(hub.endpoint(), route::HEALTH, Some(&Credential::new(&old)))
                .await
                .unwrap();
        assert_eq!(plain.status, 401);
        assert!(!takes(&hub, &old).await);
        assert!(takes(&hub, &new).await);
        assert_eq!(status(&hub_client).await.satellites.len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_its_hub_does_not_confirm_is_finished_later_and_holds_up_no_unlink() {
    bounded(async {
        let scratch = Scratch::new();
        let hub = start(&scratch, "hub").await;
        let hub_client = client(&scratch, "hub", &hub).await;
        hub_client.create_library(key()).await.unwrap();
        let relay = Relay::to(&scratch, "hub", &hub).await;
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        let link = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![relay.address.to_string()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        join(&desk_client, &link).await.unwrap();
        forwards(&desk_client).await;
        let old = token(&scratch);

        // The hub goes silent once it has sent the new token.
        *relay.holds_after.lock().unwrap() = Some(br#""token":""#);
        let command = key();
        let refused = rotate(&desk_client, command).await.unwrap_err();
        assert_eq!(
            reason(&refused).as_deref(),
            Some("rotation_unconfirmed"),
            "{refused}"
        );
        // The new token is kept, and the hub takes it.
        let new = token(&scratch);
        assert_ne!(new, old);
        assert!(takes(&hub, &new).await);
        // Sent again once the hub answers, it finishes, and asks for no more.
        relay.hold(false);
        while rotate(&desk_client, command).await.is_err() {
            // sleep: the satellite tries a hub that did not answer again after
            // two seconds; the test's WAIT bounds the looks.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(token(&scratch), new);
        assert!(!takes(&hub, &old).await);
        assert_eq!(active(&scratch), 1);

        // While the hub is silent and a call waits on it, the satellite
        // unlinks, and the call ends with the link.
        forwards(&desk_client).await;
        relay.hold(true);
        let caller = client(&scratch, "desk", &desk).await;
        let waiting = tokio::spawn(async move { rotate(&caller, key()).await });
        unlink(&desk_client, None).await.unwrap();
        assert_eq!(status(&desk_client).await.role, ServerRole::Unassigned);
        assert!(waiting.await.unwrap().is_err());
        relay.hold(false);
    })
    .await;
}
