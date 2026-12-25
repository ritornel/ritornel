use ritornel_client::contract::methods::{
    LibraryCreate, LinkConfirm, LinkManage, LinkRenew, PlayersListCall, ServerStatus, TracksList,
};
use ritornel_client::contract::{
    LibraryCreateParams, LinkManageParams, LinkRenewParams, MIN_CONTRACT_VERSION, NoParams,
    PlayerInfo, link_renew_proof,
};
use ritornel_contract::CommandId;

use super::*;

type Id = ritornel_client::contract::Id;

fn server_db(scratch: &Scratch, name: &str) -> rusqlite::Connection {
    rusqlite::Connection::open(scratch.data_dir(name).join("server.db")).unwrap()
}

/// The token the satellite holds, as its `server.db` keeps it.
fn token(scratch: &Scratch) -> String {
    server_db(scratch, "desk")
        .query_row("SELECT secret_token FROM hub_link", [], |row| row.get(0))
        .unwrap()
}

/// What a satellite's player announced to its hub, as the hub keeps it.
fn announced(scratch: &Scratch) -> i64 {
    server_db(scratch, "hub")
        .query_row(
            "SELECT count(*) FROM session
             WHERE peer_server_uuid IS NOT NULL AND revoked_at_ms IS NULL AND peer_has_player = 1",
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
             WHERE peer_server_uuid IS NOT NULL AND revoked_at_ms IS NULL",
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
        .call::<LinkManage>(&LinkManageParams::Unlink {
            command_id: idempotency_key.into(),
            server_id: server_id.map(Into::into),
        })
        .await
        .map(|managed| managed.link_status)
}

pub(super) async fn unlink(
    client: &Client,
    server_id: Option<Id>,
) -> Result<LinkStatus, ritornel_client::Error> {
    unlink_as(client, key(), server_id).await
}

pub(super) async fn rotate(
    client: &Client,
    idempotency_key: Id,
) -> Result<LinkStatus, ritornel_client::Error> {
    client
        .call::<LinkManage>(&LinkManageParams::Rotate {
            command_id: idempotency_key.into(),
        })
        .await
        .map(|managed| managed.link_status)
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
        min_contract_version: MIN_CONTRACT_VERSION,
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
        .any(|row| row.player_id == player.into() && row.reachable)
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

/// The key the satellite holds.
fn desk_signer(scratch: &Scratch) -> ritornel_engine::Signer {
    let seed: [u8; 32] = server_db(scratch, "desk")
        .query_row(
            "SELECT secret_signing_key FROM server_identity",
            [],
            |row| row.get(0),
        )
        .unwrap();
    ritornel_engine::Signer::from_seed(seed)
}

/// What the satellite `desk` sends to join with `invite`.
fn request_of_desk(scratch: &Scratch, invite: &InviteLink, desk: Id) -> LinkRequest {
    let signer = desk_signer(scratch);
    LinkRequest {
        name: "desk".to_owned(),
        public_key: hex::encode(&signer.public_key()),
        proof: hex::encode(&signer.sign(&link_request_proof(
            invite.hub.into(),
            desk,
            CONTRACT_VERSION,
            MIN_CONTRACT_VERSION,
            &invite.secret,
        ))),
        ..request(invite, desk, 0)
    }
}

/// What the satellite `desk` signs to renew the token `held` at `hub`, as
/// the attempt `attempt`.
fn proof(scratch: &Scratch, hub: Id, desk: Id, held: &str, attempt: Id) -> String {
    let hash = ritornel_engine::SessionToken::new(held).hash();
    let signer = desk_signer(scratch);
    hex::encode(&signer.sign(&link_renew_proof(hub, desk, &hash, attempt)))
}

/// Asks the hub, on a socket of its own, for a token in place of `held`.
async fn renew_as(
    scratch: &Scratch,
    hub: &Server,
    desk: Id,
    held: &str,
    attempt: Id,
) -> Result<String, ritornel_client::Error> {
    greeted(hub, held)
        .await
        .call::<LinkRenew>(&LinkRenewParams {
            command_id: attempt.into(),
            proof: proof(scratch, hub.server_id(), desk, held, attempt),
        })
        .await
        .map(|renewed| renewed.token.into_inner())
}

async fn renew(scratch: &Scratch, hub: &Server, desk: Id, held: &str) -> String {
    renew_as(scratch, hub, desk, held, key()).await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_unlinks_a_satellite_and_keeps_what_it_heard() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, mut desk_client) = linked_player(&scratch).await;
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: ids.clone().into_iter().collect::<Vec<_>>(),
            },
        )
        .await;
        delivered(&scratch).await;
        present(&hub_client, desk.server_id()).await;
        let held = token(&scratch);
        let mut socket = greeted(&hub, &held).await;
        assert_eq!(announced(&scratch), 1);

        // Only the hub's own machine unlinks, and by name.
        let refused = socket
            .call_raw(
                "link.manage",
                serde_json::json!({ "type": "unlink", "commandId": CommandId::from(key()) }),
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
                .all(|row| row.player_id != desk.server_id().into())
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
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: ids.clone().into_iter().collect::<Vec<_>>(),
            },
        )
        .await;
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
    hub_client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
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
    let ids = song_ids(
        &desk_client
            .call::<TracksList>(&songs())
            .await
            .unwrap()
            .items,
    );
    desk_client
        .call::<PlaybackPlay>(&PlaybackPlayParams {
            player_id: None,
            command_id: key().into(),
            source: PlaySource::Tracks {
                track_ids: ids.into_iter().collect::<Vec<_>>(),
            },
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
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: ids.clone().into_iter().collect::<Vec<_>>(),
            },
        )
        .await;
        delivered(&scratch).await;
        kept_masters(&scratch, &ids).await;
        assert!(!cached(&scratch).is_empty());
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        // One more listen, which the hub has not.
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: vec![ids[0]],
            },
        )
        .await;
        assert_eq!(waiting(&scratch), 1);

        let other = unlink(&desk_client, Some(desk.server_id()))
            .await
            .unwrap_err();
        assert_eq!(code(&other), Some(ErrorCode::NotFound), "{other}");
        let command = key();
        let after = unlink_as(&desk_client, command, None).await.unwrap();
        assert_eq!((after.role, after.hub), (ServerRole::Unassigned, None));
        let now = desk_client
            .call::<ServerStatus>(&NoParams {})
            .await
            .unwrap();
        assert_eq!((now.role, now.library), (ServerRole::Unassigned, None));
        // What it kept of the hub's library is gone, and its listen is not.
        assert_eq!(cached(&scratch), Vec::<PathBuf>::new());
        let index = scratch.data_dir("desk").join("cache/audio-index.json");
        let index: serde_json::Value =
            serde_json::from_slice(&std::fs::read(index).unwrap()).unwrap();
        assert_eq!(
            index,
            serde_json::json!({ "copies": {}, "tracks": {}, "digests": {}, "shown": null })
        );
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
                player_id: None,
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
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: ids.clone().into_iter().collect::<Vec<_>>(),
            },
        )
        .await;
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
            .any(|row| row.player_id == desk.server_id().into() && row.reachable)
        {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(status(&hub_client).await.satellites.len(), 1);
        desk_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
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
            .execute("DELETE FROM session WHERE peer_server_uuid IS NOT NULL", [])
            .unwrap();
        let hub = start(&scratch, "hub").await;
        let hub_client = client(&scratch, "hub", &hub).await;
        assert!(!takes(&hub, &held).await);

        // Another hub does not take the satellite without it being unlinked.
        let other = start(&scratch, "other").await;
        let other_client = client(&scratch, "other", &other).await;
        other_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let elsewhere = invite(&other, &other_client).await;
        let refused = join(&desk_client, &elsewhere).await.unwrap_err();
        assert_eq!(
            reason(&refused).as_deref(),
            Some("another_hub"),
            "{refused}"
        );
        // Nor one that gives itself the hub's ID.
        let mut posing = InviteLink::parse(&elsewhere).unwrap();
        posing.hub = hub.server_id().into();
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
        let again = || join_as(&desk_client, command, &link);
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
        while !matches!(desk_client.try_next_event(), Some(Ok(Event::Library(_)))) {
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
            .execute("UPDATE hub_link SET library_uuid = ?1", [[9_u8; 16]])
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
        // The link it has works, as it did before it tried.
        assert!(takes(&hub, &held).await);
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(status(&hub_client).await.satellites.len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_whose_answer_is_lost_leaves_the_link_there_was() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked(&scratch).await;
        let held = token(&scratch);
        // The satellite's join, whose answer goes nowhere.
        let parsed = InviteLink::parse(&invite(&hub, &hub_client).await).unwrap();
        let asked = request_of_desk(&scratch, &parsed, desk.server_id());
        assert_eq!(post(&hub, &asked).await.0, 200);
        assert_eq!(active(&scratch), 2);
        assert!(takes(&hub, &held).await);
        forwards(&desk_client).await;
        assert_eq!(status(&hub_client).await.satellites.len(), 1);
        // Joined again for good, both end: the join returns once the hub has
        // seen the new token used.
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        assert!(!takes(&hub, &held).await);
        assert_eq!(active(&scratch), 1);
        forwards(&desk_client).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn listens_of_one_hubs_library_are_not_sent_to_another() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, mut desk_client) = linked_player(&scratch).await;
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        // Pulled, so that it plays with the hub away.
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: ids.clone().into_iter().collect::<Vec<_>>(),
            },
        )
        .await;
        kept_masters(&scratch, &ids).await;
        delivered(&scratch).await;
        let before = at_hub(&scratch, desk.server_id()).len();
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: vec![ids[0]],
            },
        )
        .await;
        assert_eq!(waiting(&scratch), 1);
        unlink(&desk_client, None).await.unwrap();

        // Another hub, whose library holds the same files.
        let other = start(&scratch, "other").await;
        let mut other_client = client(&scratch, "other", &other).await;
        other_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan(&scratch, &mut other_client).await;
        join(&desk_client, &invite(&other, &other_client).await)
            .await
            .unwrap();
        // What is heard there goes there, and the other listen does not: a
        // pass that took the new one had it to send before.
        let theirs = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: theirs.clone().into_iter().collect::<Vec<_>>(),
            },
        )
        .await;
        while waiting(&scratch) > 1 {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let heard = |name: &str| -> Vec<Vec<u8>> {
            rusqlite::Connection::open(scratch.data_dir(name).join("library.db"))
                .unwrap()
                .prepare("SELECT external_key FROM history_observation")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let outbox = || -> (Vec<u8>, i64, Option<String>) {
            server_db(&scratch, "desk")
                .query_row(
                    "SELECT observation_uuid, attempts, last_error FROM observation_outbox
                     WHERE next_attempt_at_ms IS NOT NULL",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap()
        };
        let (held, attempts, _) = outbox();
        // Never tried there: not refused, and not set aside.
        assert_eq!(heard("other").len(), theirs.len());
        assert!(!heard("other").contains(&held));
        // Nor by the next run of this server.
        drop(desk_client);
        desk.stop().await.unwrap();
        let desk = start_playing_with(&scratch, "desk", 100, None).await;
        let mut desk_client = client(&scratch, "desk", &desk).await;
        let theirs = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: theirs.clone().into_iter().collect::<Vec<_>>(),
            },
        )
        .await;
        while waiting(&scratch) > 1 {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // A pass ran, and took only the new ones there.
        assert_eq!(heard("other").len(), 2 * theirs.len());
        assert_eq!((outbox().0, outbox().1), (held.clone(), attempts));
        assert!(!heard("other").contains(&held));

        // Its own hub takes it, once it is joined again.
        unlink(&desk_client, None).await.unwrap();
        let hub = restart_hub(&scratch, port).await;
        let hub_client = client(&scratch, "hub", &hub).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        delivered(&scratch).await;
        assert_eq!(at_hub(&scratch, desk.server_id()).len(), before + 1);
        assert!(heard("hub").contains(&held));
        assert_eq!(staged(&scratch), 0);
        // And nothing is left of what held it.
        assert_eq!(
            server_db(&scratch, "desk")
                .query_row(
                    "SELECT count(*) FROM observation_outbox WHERE target_library_uuid IS NOT NULL",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            0
        );
    })
    .await;
}

/// Makes every revocation in the hub's `server.db` fail, or work again.
fn revoking(scratch: &Scratch, works: bool) {
    server_db(scratch, "hub")
        .execute_batch(if works {
            "DROP TRIGGER no_revoking"
        } else {
            "CREATE TRIGGER no_revoking BEFORE UPDATE OF revoked_at_ms ON session
             BEGIN SELECT RAISE(ABORT, 'invented'); END"
        })
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hello_is_refused_while_the_token_before_cannot_be_ended() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, _hub_client, desk, desk_client) = linked(&scratch).await;
        let id = desk.server_id();
        drop(desk_client);
        desk.stop().await.unwrap();
        let old = token(&scratch);
        let new = renew(&scratch, &hub, id, &old).await;
        revoking(&scratch, false);
        let socket = linked_socket(&hub, &Credential::new(&new)).await;
        let refused = socket.hello(&hello()).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Internal), "{refused}");
        assert!(takes(&hub, &old).await);
        // Said again once it can be, it is taken, and the old one ends.
        revoking(&scratch, true);
        socket.hello(&hello()).await.unwrap();
        assert!(!takes(&hub, &old).await);
        assert_eq!(active(&scratch), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exposed_token_the_database_could_not_revoke_is_revoked_later() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked(&scratch).await;
        drop(desk_client);
        let desk_id = desk.server_id();
        desk.stop().await.unwrap();
        let held = token(&scratch);
        revoking(&scratch, false);
        let plain =
            ritornel_client::get(hub.endpoint(), route::HEALTH, Some(&Credential::new(&held)))
                .await
                .unwrap();
        assert_eq!(plain.status, 401);
        // It opens nothing and is listed nowhere, though it is not revoked.
        assert!(!takes(&hub, &held).await);
        assert_eq!(status(&hub_client).await.satellites.len(), 0);
        assert_eq!(active(&scratch), 1);
        // A satellite is not greeted while it waits, though the token it joined
        // again with is the only one.
        let parsed = InviteLink::parse(&invite(&hub, &hub_client).await).unwrap();
        let again = request_of_desk(&scratch, &parsed, desk_id);
        let (status_code, granted) = post(&hub, &again).await;
        assert_eq!(status_code, 200, "{granted}");
        let granted: serde_json::Value = serde_json::from_str(&granted).unwrap();
        let new = granted["token"].as_str().unwrap();
        let socket = linked_socket(&hub, &Credential::new(new)).await;
        let refused = socket.hello(&hello()).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Internal), "{refused}");
        // The stop tries again, so the next run does not take it.
        revoking(&scratch, true);
        drop(hub_client);
        let port = hub.endpoint().port();
        drop(socket);
        hub.stop().await.unwrap();
        assert_eq!(active(&scratch), 1);
        let hub = restart_hub(&scratch, port).await;
        assert!(!takes(&hub, &held).await);
        greeted(&hub, new).await;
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
        assert_eq!(after.hub.unwrap().server_id, hub.server_id().into());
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
                &satellites[0].token_role
            ),
            (before[0].server_id, &before[0].name, &before[0].token_role)
        );
        // Calls, presence and events go on.
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        present(&hub_client, desk.server_id()).await;
        rate(&hub_client, 3).await;
        loop {
            if let Event::Library(_) = desk_client.next_event().await.unwrap().unwrap() {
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
            if let Event::Playback(event) = desk_client.next_event().await.unwrap().unwrap() {
                match event.state.status {
                    PlaybackStatus::Stopped => break,
                    PlaybackStatus::Paused => panic!("{:?}", event.state),
                    PlaybackStatus::Buffering | PlaybackStatus::Playing => {}
                }
            }
        }
        let window = desk_client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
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
        let attempt = key();
        for wrong in [
            String::new(),
            hex::encode(&thief.sign(&link_renew_proof(hub.server_id(), id, &hash, attempt))),
            proof(&scratch, hub.server_id(), id, "another token", attempt),
            proof(&scratch, id, id, &old, attempt),
            proof(&scratch, hub.server_id(), id, &old, key()),
        ] {
            let refused = socket
                .call::<LinkRenew>(&LinkRenewParams {
                    command_id: attempt.into(),
                    proof: wrong,
                })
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

        // One whose answer is lost ends with the old, once another is used.
        let lost = renew(&scratch, &hub, id, &old).await;
        let new = renew_as(&scratch, &hub, id, &old, attempt).await.unwrap();
        assert_eq!(active(&scratch), 3);
        // The same request again is refused: it is given no token, and ends
        // none that was.
        let refused = renew_as(&scratch, &hub, id, &old, attempt)
            .await
            .unwrap_err();
        assert_eq!(
            reason(&refused).as_deref(),
            Some("attempt_used"),
            "{refused}"
        );
        assert!(takes(&hub, &new).await && takes(&hub, &lost).await);
        assert_eq!(active(&scratch), 3);
        // Listed once.
        assert_eq!(status(&hub_client).await.satellites.len(), 1);

        // The old one works, and using it ends nothing, even confirmed.
        assert!(takes(&hub, &old).await);
        let _other = greeted(&hub, &old).await;
        socket.call::<LinkConfirm>(&NoParams {}).await.unwrap();
        socket.call::<LibraryStats>(&NoParams {}).await.unwrap();
        // So does the new, until it opens a session.
        assert!(takes(&hub, &new).await);
        assert_eq!(active(&scratch), 3);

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
        assert!(!takes(&hub, &old).await && !takes(&hub, &lost).await);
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
            .execute("UPDATE hub_link SET secret_token = ?1", [&kept])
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
        // and each place a credential may ride.
        let art = format!("{}/{}/64", route::IMAGES, key());
        for (path, in_query) in [
            (route::HEALTH, None),
            (route::DESCRIPTOR, None),
            (route::WS, None),
            ("/v1/nothing-here", None),
            (route::LINK, None),
            (route::WS, Some("ticket")),
            (art.as_str(), Some("token")),
            // On a route that takes neither, and where nothing is asked for.
            (route::HEALTH, Some("token")),
            (route::DESCRIPTOR, Some("ticket")),
            (route::AUDIO, Some("other=1&token")),
            (route::LINK, Some("ticket")),
        ] {
            present(&hub_client, desk.server_id()).await;
            let held = token(&scratch);
            let credential = Credential::new(&held);
            let mut socket = greeted(&hub, &held).await;
            let joins = path == route::LINK && in_query.is_none();
            let status_code = if joins {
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
            } else if let Some(name) = in_query {
                let path = format!("{path}?{name}={held}");
                ritornel_client::get(hub.endpoint(), &path, None)
                    .await
                    .unwrap()
                    .status
            } else {
                ritornel_client::get(hub.endpoint(), path, Some(&credential))
                    .await
                    .unwrap()
                    .status
            };
            let expected = if joins { 409 } else { 401 };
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
                    .all(|row| row.player_id != desk.server_id().into())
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
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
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
        join(&desk_client, link.expose()).await.unwrap();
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

/// The real `ritornel-server`, killed when the test is done with it.
struct Program(std::process::Child);

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_token_seen_in_plain_http_is_in_no_log() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked(&scratch).await;
        drop((hub_client, desk_client));
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
        // The hub as its program runs it, with its log.
        let data_dir = scratch.data_dir("hub");
        let _program = Program(
            std::process::Command::new(env!("CARGO_BIN_EXE_ritornel-server"))
                .env("RITORNEL_NO_VOLUMES", "1")
                .env("RITORNEL_NO_LOOKUPS", "1")
                .args(["serve", "--listen", "127.0.0.1:0", "--data-dir"])
                .arg(&data_dir)
                .env("RITORNEL_LOG_LEVEL", "debug")
                .env_remove("RITORNEL_BACKUP_DIR")
                .env_remove("RITORNEL_NAME")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        );
        let endpoint = loop {
            if let Ok(found) = ritornel_client::local::find(&data_dir).await
                && found.connect().await.is_ok()
            {
                let named = std::fs::read(data_dir.join("server.json")).unwrap();
                let named: ritornel_client::contract::local::ServerJson =
                    serde_json::from_slice(&named).unwrap();
                break named.endpoint;
            }
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let held = token(&scratch);
        let plain = ritornel_client::get(endpoint, route::HEALTH, Some(&Credential::new(&held)))
            .await
            .unwrap();
        assert_eq!(plain.status, 401);
        let path = format!("{}?ticket={held}", route::WS);
        ritornel_client::get(endpoint, &path, None).await.unwrap();
        let logged = || -> String {
            std::fs::read_dir(data_dir.join("logs"))
                .unwrap()
                .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
                .collect()
        };
        while !logged().contains("link token came over plain HTTP") {
            // sleep: the log is written behind the answer; the test's WAIT
            // bounds the looks.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!logged().contains(&held));
        assert_eq!(active(&scratch), 0);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_again_after_unlinking_here_ends_the_old_link_at_the_hub() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = linked(&scratch).await;
        let held = token(&scratch);
        unlink(&desk_client, None).await.unwrap();
        // The hub was not told.
        assert!(takes(&hub, &held).await);
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        assert!(!takes(&hub, &held).await);
        assert_eq!(active(&scratch), 1);
    })
    .await;
}

/// Begins a join on the server `desk` whose hub grants it, and holds the grant
/// back: until the relay is let go, it is under way.
async fn delayed_join(
    scratch: &Scratch,
    hub: &Server,
    hub_client: &Client,
    desk: &Server,
) -> (
    Relay,
    tokio::task::JoinHandle<Result<LinkStatus, ritornel_client::Error>>,
) {
    let relay = Relay::to(scratch, "hub", hub).await;
    let slow = hub_client
        .call::<LinkInvite>(&LinkInviteParams {
            routes: vec![relay.address.to_string()],
            ..Default::default()
        })
        .await
        .unwrap()
        .link;
    // What the hub sends after its proof, which is asked for first, is held.
    *relay.holds_after.lock().unwrap() = Some(br#""proof":""#);
    let granted = active(scratch) + 1;
    let caller = client(scratch, "desk", desk).await;
    let joining = tokio::spawn(async move { join(&caller, slow.expose()).await });
    while active(scratch) < granted {
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    (relay, joining)
}

async fn interrupt_creation(scratch: &Scratch, desk_client: &Client) -> LibraryCreateParams {
    let create = LibraryCreateParams {
        command_id: key().into(),
    };
    let db = server_db(scratch, "desk");
    db.execute_batch(
        "CREATE TRIGGER abort_claim BEFORE UPDATE OF role ON server_identity
             WHEN NEW.role = 'hub' BEGIN SELECT RAISE(ABORT, 'claim interrupted'); END",
    )
    .unwrap();
    let failed = desk_client
        .call::<LibraryCreate>(&create)
        .await
        .unwrap_err();
    db.execute_batch("DROP TRIGGER abort_claim").unwrap();
    assert_eq!(code(&failed), Some(ErrorCode::Internal), "{failed}");
    create
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupted_creation_blocks_join() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        let create = interrupt_creation(&scratch, &desk_client).await;
        let path = scratch.data_dir("desk").join("library.db");
        let local = ritornel_engine::LibraryStore::check(&path, desk.server_id()).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(status(&desk_client).await.role, ServerRole::Unassigned);

        // A local refusal must leave both the invite and the hub untouched.
        let command = key();
        let link = invite(&hub, &hub_client).await;
        for _ in 0..2 {
            let refused = join_as(&desk_client, command, &link).await.unwrap_err();
            assert_eq!(code(&refused), Some(ErrorCode::Conflict), "{refused}");
            assert_eq!(reason(&refused), None);
            assert!(
                refused.to_string().contains("interrupted creation"),
                "{refused}"
            );
            assert!(status(&hub_client).await.satellites.is_empty());
            assert_eq!(active(&scratch), 0);
        }
        let held = status(&desk_client).await;
        assert_eq!((held.role, held.hub), (ServerRole::Unassigned, None));
        assert!(std::fs::read(&path).unwrap() == before);
        drop(desk_client);
        desk.stop().await.unwrap();

        // Startup claims that same library, including the original receipt.
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        assert_eq!(status(&desk_client).await.role, ServerRole::Hub);
        let created = desk_client.call::<LibraryCreate>(&create).await.unwrap();
        assert_eq!(created.library_id, local.library_id.into());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_claim_is_finished_by_sending_creation_again() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, _hub_client, desk, desk_client) = two(&scratch).await;
        let create = interrupt_creation(&scratch, &desk_client).await;
        let path = scratch.data_dir("desk").join("library.db");
        let local = ritornel_engine::LibraryStore::check(&path, desk.server_id()).unwrap();

        let created = desk_client.call::<LibraryCreate>(&create).await.unwrap();
        assert_eq!(created.library_id, local.library_id.into());
        assert_eq!(status(&desk_client).await.role, ServerRole::Hub);
        drop(desk_client);
        desk.stop().await.unwrap();

        // `server.db` holds the claim, so the next start opens it as a hub.
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        assert_eq!(status(&desk_client).await.role, ServerRole::Hub);
        let again = desk_client.call::<LibraryCreate>(&create).await.unwrap();
        assert_eq!(again, created);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn hub_is_told_it_has_its_own_library_when_it_joins() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = two(&scratch).await;
        desk_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let link = invite(&hub, &hub_client).await;
        let refused = join(&desk_client, &link).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Conflict), "{refused}");
        assert_eq!(reason(&refused), None);
        let said = refused.to_string();
        assert!(said.contains("is the hub of its own library"), "{said}");
        assert!(!said.contains("library.db"), "{said}");
        assert_eq!(status(&desk_client).await.role, ServerRole::Hub);
        assert!(status(&hub_client).await.satellites.is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn existing_satellite_can_repair_its_link_with_a_local_library_present() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked(&scratch).await;
        // A satellite affected by an earlier interrupted creation already
        // has a local library naming it as hub. Repair must leave it alone.
        let path = scratch.data_dir("desk").join("library.db");
        rusqlite::Connection::open(scratch.data_dir("hub").join("library.db"))
            .unwrap()
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE library_meta SET hub_server_id =
                 (SELECT id FROM server WHERE public_uuid = ?1)",
                [desk.server_id().as_bytes()],
            )
            .unwrap();
        ritornel_engine::LibraryStore::check(&path, desk.server_id()).unwrap();
        let before = std::fs::read(&path).unwrap();
        drop(desk_client);
        desk.stop().await.unwrap();
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        assert_eq!(status(&desk_client).await.role, ServerRole::Satellite);
        let repaired = join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        assert_eq!(repaired.role, ServerRole::Satellite);
        assert!(std::fs::read(&path).unwrap() == before);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn local_creation_wins_while_join_waits_for_the_hub() {
    bounded(async {
        for interrupted in [false, true] {
            let scratch = Scratch::new();
            let (hub, hub_client, desk, desk_client) = two(&scratch).await;
            let (relay, joining) = delayed_join(&scratch, &hub, &hub_client, &desk).await;
            let (role, why) = if interrupted {
                interrupt_creation(&scratch, &desk_client).await;
                (ServerRole::Unassigned, "interrupted creation")
            } else {
                desk_client
                    .call::<LibraryCreate>(&LibraryCreateParams {
                        command_id: key().into(),
                    })
                    .await
                    .unwrap();
                (ServerRole::Hub, "is the hub of its own library")
            };
            relay.hold(false);
            let refused = joining.await.unwrap().unwrap_err();
            assert_eq!(code(&refused), Some(ErrorCode::Conflict), "{refused}");
            assert_eq!(
                reason(&refused).as_deref(),
                Some("link_changed"),
                "{refused}"
            );
            assert!(refused.to_string().contains(why), "{refused}");
            let held = status(&desk_client).await;
            assert_eq!((held.role, held.hub), (role, None));
            ritornel_engine::LibraryStore::check(
                &scratch.data_dir("desk").join("library.db"),
                desk.server_id(),
            )
            .unwrap();
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn join_can_retry_after_a_library_read_error() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = two(&scratch).await;
        let path = scratch.data_dir("desk").join("library.db");
        // A directory in the way makes the ownership check fail on every OS.
        std::fs::create_dir(&path).unwrap();
        let command = key();
        let link = invite(&hub, &hub_client).await;
        let refused = join_as(&desk_client, command, &link).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Internal), "{refused}");
        assert_eq!(status(&desk_client).await.role, ServerRole::Unassigned);
        assert!(status(&hub_client).await.satellites.is_empty());
        assert_eq!(active(&scratch), 0);

        std::fs::remove_dir(&path).unwrap();
        let joined = join_as(&desk_client, command, &link).await.unwrap();
        assert_eq!(joined.role, ServerRole::Satellite);
        assert!(!path.try_exists().unwrap());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn join_leaves_empty_or_foreign_library_files_alone() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = two(&scratch).await;
        let path = scratch.data_dir("desk").join("library.db");
        std::fs::File::create_new(&path).unwrap();
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        assert_eq!(path.metadata().unwrap().len(), 0);
        unlink(&desk_client, None).await.unwrap();

        // A copy of the hub's library still names the hub, not this server.
        rusqlite::Connection::open(scratch.data_dir("hub").join("library.db"))
            .unwrap()
            .execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let joined = join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        assert_eq!(joined.role, ServerRole::Satellite);
        assert!(std::fs::read(&path).unwrap() == before);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_does_not_replace_a_link_made_while_its_hub_answered() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked(&scratch).await;
        let (relay, joining) = delayed_join(&scratch, &hub, &hub_client, &desk).await;
        // Meanwhile the link there is rotates.
        rotate(&desk_client, key()).await.unwrap();
        let now = token(&scratch);
        relay.hold(false);
        let refused = joining.await.unwrap().unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Conflict), "{refused}");
        assert_eq!(
            reason(&refused).as_deref(),
            Some("link_changed"),
            "{refused}"
        );
        assert_eq!(token(&scratch), now);
        assert!(takes(&hub, &now).await);
        forwards(&desk_client).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_does_not_land_after_another_was_made_and_ended_while_its_hub_answered() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        let (relay, joining) = delayed_join(&scratch, &hub, &hub_client, &desk).await;
        // Meanwhile it is linked, at which the hub ends what it granted
        // before, and unlinked: it is as it was, and the grant is worth
        // nothing.
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        unlink(&desk_client, None).await.unwrap();
        relay.hold(false);
        let refused = joining.await.unwrap().unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Conflict), "{refused}");
        assert_eq!(
            reason(&refused).as_deref(),
            Some("link_changed"),
            "{refused}"
        );
        assert_eq!(status(&desk_client).await.role, ServerRole::Unassigned);
        assert_eq!(
            server_db(&scratch, "desk")
                .query_row("SELECT count(*) FROM hub_link", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        // It joins as any unassigned server does.
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        forwards(&desk_client).await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_unlink_sent_many_times_at_once_is_answered_each_time() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, _hub_client, desk, _desk_client) = linked_player(&scratch).await;
        let command = key();
        let mut callers = Vec::new();
        for _ in 0..8 {
            callers.push(client(&scratch, "desk", &desk).await);
        }
        let sent = callers
            .into_iter()
            .map(|caller| tokio::spawn(async move { unlink_as(&caller, command, None).await }));
        for answer in sent.collect::<Vec<_>>() {
            let answer = answer.await.unwrap().unwrap();
            assert_eq!(answer.role, ServerRole::Unassigned);
        }
    })
    .await;
}
