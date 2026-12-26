//! The link between a hub and a satellite: two real servers inside the
//! test process, each on a data directory of its own and a port the system
//! picks, joined over loopback as two machines are over their network.

use ritornel_contract::ErrorReason;
use ritornel_contract::{ArtistId, CommandId, PlayerId, RecordingId, ServerId};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ritornel_client::contract::methods::{
    AlbumsList, ArtistsGet, ArtistsList, ArtworkChoose, ArtworkLook, ArtworkOffersCall,
    ArtworkUndo, LibraryCreate, LibraryScan, LibrarySetRating, LibraryStats, LinkInvite,
    LinkManage, LinkObservation, LinkPing, LinkStatusCall, LookupsStatusCall, PlaybackGet,
    PlaybackPause, PlaybackPlay, QueueWindow, ServerSetSettings, ServerSettingsCall, ServerStatus,
    ServersList, SourcesAdd, TracksList,
};
use ritornel_client::contract::{
    ArtistGetParams, ArtworkChoice, ArtworkChooseParams, ArtworkInForce, ArtworkLookParams,
    ArtworkOffersParams, ArtworkSubject, ArtworkUndoParams, Awake, CONTRACT_VERSION, ClientKind,
    ErrorCode, Event, HelloParams, Id, ImageId, InviteLink, LibraryChange, LibraryCreateParams,
    LinkInviteParams, LinkManageParams, LinkObservationParams, LinkPingParams, LinkRequest,
    LinkStatus, ListParams, MIN_CONTRACT_VERSION, NoParams, ObservationTaken, Permission,
    PermissionSet, PlaySource, PlaybackCommandParams, PlaybackGetParams, PlaybackPlayParams,
    PlaybackStatus, PlayerKind, QueryCollection, QueueOrder, QueueWindowParams, RatingSetParams,
    ScanStartParams, SecretString, SecretUrl, ServerRole, SetBy, SetServerSettingsParams,
    SourcesAddParams, TokenRole, Topic, TrackId, TrackRow, capability, hex, link_request_proof,
    route,
};
use ritornel_client::{Client, Credential};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_server::{Bounds, HeldDir, Listen, Output, PlaybackRun, Run, Server};

use super::support::{self, album, bounded, key};

/// What a satellite keeps of its hub's masters and covers.
mod cache;
/// Ending a link, joining again, and replacing a link's token.
mod changes;
/// Masters played as they come from the hub.
mod progressive;

/// How long a slow hub waits before each part of a master it sends: far
/// longer than anything a test does while the pull is under way, so that
/// none can outlast it however slow the machine.
const PULL_PACE: Duration = Duration::from_secs(600);

struct Scratch(support::Scratch);

impl Scratch {
    fn new() -> Self {
        Self(support::Scratch::new("ritornel-link-"))
    }

    fn data_dir(&self, name: &str) -> PathBuf {
        self.0.0.join(name)
    }
}

async fn start(scratch: &Scratch, name: &str) -> Server {
    Server::start(
        HeldDir::take(scratch.data_dir(name)).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .await
    .unwrap()
}

/// A server with a player on the null output, `speed` times real time,
/// and a cache of `cache_bytes` for the masters it pulls, or the default.
async fn start_playing_with(
    scratch: &Scratch,
    name: &str,
    speed: u32,
    cache_bytes: Option<u64>,
) -> Server {
    start_with_run(
        scratch,
        name,
        Run {
            playback: PlaybackRun {
                output: Some(Output::Null { speed }),
                ..PlaybackRun::default()
            },
            cache_bytes,
            ..Run::default()
        },
    )
    .await
}

async fn start_with_run(scratch: &Scratch, name: &str, run: Run) -> Server {
    Server::start_run(
        HeldDir::take(scratch.data_dir(name)).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        run,
    )
    .await
    .unwrap()
}

/// Adds the album to the hub's library and scans it, and waits for the
/// scan to end.
async fn scan(scratch: &Scratch, hub: &mut Client) {
    scan_folder(hub, &album(&scratch.0)).await;
}

async fn scan_folder(hub: &mut Client, folder: &Path) {
    scan_named(hub, "music", folder).await;
}

async fn scan_named(hub: &mut Client, name: &str, folder: &Path) {
    let source = hub
        .call::<SourcesAdd>(&SourcesAddParams {
            command_id: key().into(),
            name: name.to_owned(),
            path: folder.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap()
        .source;
    hub.subscribe(&[Topic::Jobs]).await.unwrap();
    let job = hub
        .call::<LibraryScan>(&ScanStartParams {
            command_id: key().into(),
            source_id: source.source_id,
        })
        .await
        .unwrap()
        .job;
    loop {
        if let Event::Jobs(event) = hub.next_event().await.unwrap().unwrap()
            && event.job.job_id == job.job_id
            && event.job.state.ended()
        {
            break;
        }
    }
    hub.unsubscribe(&[Topic::Jobs]).await.unwrap();
}

/// A hub with the album scanned, and a satellite linked to it, with a
/// client of each.
async fn linked(scratch: &Scratch) -> (Server, Client, Server, Client) {
    let (hub, mut hub_client, desk, desk_client) = two(scratch).await;
    scan(scratch, &mut hub_client).await;
    join(&desk_client, &invite(&hub, &hub_client).await)
        .await
        .unwrap();
    (hub, hub_client, desk, desk_client)
}

fn songs() -> ListParams {
    ListParams {
        limit: Some(100),
        ..ListParams::default()
    }
}

/// A client of `server` with the local credential, that has said hello.
async fn client(scratch: &Scratch, name: &str, server: &Server) -> Client {
    let token = std::fs::read_to_string(scratch.data_dir(name).join("credential")).unwrap();
    let client = Client::connect(server.endpoint(), &Credential::new(token))
        .await
        .unwrap();
    client
        .hello(&HelloParams {
            presence: None,
            name: "link-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
    client
}

fn code(error: &ritornel_client::Error) -> Option<ErrorCode> {
    match error {
        ritornel_client::Error::Call(error) => Some(error.kind()),
        _ => None,
    }
}

/// What a server holding the key made from `seed` sends to join with
/// `invite`, as the server `server_id`.
fn request(invite: &InviteLink, server_id: ritornel_client::contract::Id, seed: u8) -> LinkRequest {
    request_with_versions(
        invite,
        server_id,
        seed,
        CONTRACT_VERSION,
        MIN_CONTRACT_VERSION,
    )
}

fn request_with_versions(
    invite: &InviteLink,
    server_id: ritornel_client::contract::Id,
    seed: u8,
    contract_version: u32,
    min_contract_version: u32,
) -> LinkRequest {
    let signer = ritornel_engine::Signer::from_seed([seed; 32]);
    LinkRequest {
        secret: SecretString::new(hex::encode(&invite.secret)),
        server_id: server_id.into(),
        name: "invented".to_owned(),
        public_key: hex::encode(&signer.public_key()),
        proof: hex::encode(&signer.sign(&link_request_proof(
            invite.hub.into(),
            server_id,
            contract_version,
            min_contract_version,
            &invite.secret,
        ))),
        contract_version,
        min_contract_version,
    }
}

/// A connection to `hub` over TLS pinned to its key, as a satellite makes
/// one before it sends anything of its link.
async fn tls(hub: &Server) -> impl ritornel_client::Stream {
    let key = hex::decode_array::<32>(&hub.public_key()).unwrap();
    ritornel_server::test_support::dial_hub(hub.endpoint(), key)
        .await
        .unwrap()
}

/// A socket at `hub` with a link session, over TLS as a satellite opens it.
async fn linked_socket(hub: &Server, credential: &Credential) -> Client {
    Client::connect_over(tls(hub).await, hub.endpoint(), credential)
        .await
        .unwrap()
}

/// `GET <path>` at `hub` over TLS, as a satellite asks.
async fn get_linked(hub: &Server, path: &str, credential: &Credential) -> u16 {
    ritornel_client::get_over(tls(hub).await, hub.endpoint(), path, Some(credential))
        .await
        .unwrap()
        .status
}

async fn post(hub: &Server, asked: &impl serde::Serialize) -> (u16, String) {
    let answer =
        ritornel_client::post_over(tls(hub).await, hub.endpoint(), route::LINK, None, asked)
            .await
            .unwrap();
    (
        answer.status,
        String::from_utf8_lossy(&answer.body).into_owned(),
    )
}

/// An invite from `hub`, offering its loopback address.
async fn invite(hub: &Server, client: &Client) -> String {
    invite_with_role(hub, client, None).await
}

async fn invite_with_role(hub: &Server, client: &Client, role: Option<TokenRole>) -> String {
    client
        .call::<LinkInvite>(&LinkInviteParams {
            routes: vec![hub.endpoint().to_string()],
            role,
            ..Default::default()
        })
        .await
        .unwrap()
        .link
        .into_inner()
}

/// Joins, again under the same key while the hub has not answered in time:
/// nothing has been asked of it by then, and a slow machine can keep it from
/// answering for the few seconds a satellite gives it.
async fn join(client: &Client, link: &str) -> Result<LinkStatus, ritornel_client::Error> {
    join_as(client, key(), link).await
}

async fn join_as(
    client: &Client,
    command: Id,
    link: &str,
) -> Result<LinkStatus, ritornel_client::Error> {
    let params = LinkManageParams::Join {
        command_id: command.into(),
        link: SecretUrl::new(link.to_owned()),
    };
    loop {
        match client.call::<LinkManage>(&params).await {
            Err(ritornel_client::Error::Call(late))
                if late.kind() == ErrorCode::Unavailable
                    && late.message.ends_with("it did not answer in time") => {}
            answer => return answer.map(|managed| managed.link_status),
        }
    }
}

/// A hub with a library, and a server with none.
async fn two(scratch: &Scratch) -> (Server, Client, Server, Client) {
    let hub = start(scratch, "hub").await;
    let hub_client = client(scratch, "hub", &hub).await;
    hub_client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: ritornel_client::idempotency_key().unwrap().into(),
        })
        .await
        .unwrap();
    let desk = start(scratch, "desk").await;
    let desk_client = client(scratch, "desk", &desk).await;
    (hub, hub_client, desk, desk_client)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_joins_a_hub_with_an_invite_and_becomes_its_satellite() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        let descriptor = ritornel_client::descriptor(hub.endpoint()).await.unwrap();
        assert!(descriptor.has(capability::LINK));

        let link = invite(&hub, &hub_client).await;
        let parsed = InviteLink::parse(&link).unwrap();
        assert_eq!(parsed.hub, hub.server_id().into());
        assert_eq!(hex::encode(&parsed.key), hub.public_key());

        let joined = join(&desk_client, &link).await.unwrap();
        assert_eq!(joined.role, ServerRole::Satellite);
        let held = joined.hub.clone().unwrap();
        assert_eq!(held.server_id, hub.server_id().into());
        assert_eq!(held.routes, vec![hub.endpoint().to_string()]);
        let library = hub_client
            .call::<ServerStatus>(&NoParams {})
            .await
            .unwrap()
            .library
            .unwrap();
        assert_eq!(held.library_id, library.library_id);
        assert_eq!(
            desk_client
                .call::<ServerStatus>(&NoParams {})
                .await
                .unwrap()
                .role,
            ServerRole::Satellite
        );

        // A forwarded call completes the hub hello before we check its capabilities.
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        // Device calls are served at the hub, including when reached through a satellite.
        assert_eq!(
            descriptor.has(capability::DEVICES),
            cfg!(feature = "portable-sync")
        );
        assert_eq!(
            ritornel_client::descriptor(desk.endpoint())
                .await
                .unwrap()
                .has(capability::DEVICES),
            descriptor.has(capability::DEVICES)
        );

        // The hub knows it, and has it in the library's registry.
        let at_hub = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(at_hub.role, ServerRole::Hub);
        assert_eq!(
            at_hub
                .satellites
                .iter()
                .map(|satellite| satellite.server_id)
                .collect::<Vec<_>>(),
            vec![desk.server_id().into()]
        );

        // Joining again needs an invite that works, and one that does not
        // leaves the link as it is.
        let refused = join(&desk_client, &link).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Conflict), "{refused}");
        let status = desk_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(
            status.hub.unwrap().linked_at_ms,
            joined.hub.unwrap().linked_at_ms
        );

        // The satellite stays one when it starts again.
        drop(desk_client);
        desk.stop().await.unwrap();
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        let status = desk_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(status.role, ServerRole::Satellite);
        assert_eq!(status.hub.unwrap().server_id, hub.server_id().into());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_satellite_advertises_devices_until_its_hub_answers() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();

        let desk = start(&scratch, "desk").await;
        let descriptor = ritornel_client::descriptor(desk.endpoint()).await.unwrap();
        assert_eq!(descriptor.role, ServerRole::Satellite);
        assert!(descriptor.has(capability::DEVICES));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_route_may_be_a_name_resolved_at_each_dial_and_a_name_for_another_server_is_refused() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = two(&scratch).await;
        let link = invite(&hub, &hub_client).await;
        let by_name = |port: u16| {
            let mut named = InviteLink::parse(&link).unwrap();
            named.routes = vec![format!("localhost:{port}")];
            named.to_string()
        };

        // A name that answers with another server is harmless: that server
        // cannot prove it holds the hub's key, and is sent nothing else.
        let other = start(&scratch, "other").await;
        let refused = join(&desk_client, &by_name(other.endpoint().port()))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("not the hub the link names"),
            "{refused}"
        );

        // A name that answers with the hub links, after one that resolves
        // to nothing. The routes are kept as the invite named them, the
        // name as a name, to be resolved and ordered again each time the
        // satellite dials.
        // A tailnet's route named first is tried last, after this network.
        let mut named = InviteLink::parse(&by_name(hub.endpoint().port())).unwrap();
        named.routes.insert(0, "nowhere.invalid:4747".to_owned());
        named.routes.insert(0, "100.64.0.1:9".to_owned());
        // That the silent tailnet address holds up nothing, and the order
        // the routes are tried in, are `first_answer`'s and `candidates`'s,
        // each tested exactly on its own; here the join through them is.
        let status = join(&desk_client, &named.to_string()).await.unwrap();
        let hub_status = status.hub.unwrap();
        assert_eq!(hub_status.server_id, hub.server_id().into());
        assert_eq!(hub_status.routes, named.routes);
        let stats = desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(stats.artists, 0);
        // It says how it reached the hub: the route as the link names it,
        // and the address that was.
        let reached = desk_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap()
            .hub
            .unwrap();
        let port = hub.endpoint().port();
        assert_eq!(reached.answers, Some(true));
        assert_eq!(
            reached.route.as_deref(),
            Some(format!("localhost:{port} (127.0.0.1:{port})").as_str())
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_works_once_and_only_for_the_hub_it_names() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = two(&scratch).await;
        let link = invite(&hub, &hub_client).await;

        // Another machine answering at the route is not the hub: the
        // satellite sends it nothing but a nonce.
        let other = start(&scratch, "other").await;
        let mut forged = InviteLink::parse(&link).unwrap();
        forged.routes = vec![other.endpoint().to_string()];
        let refused = join(&desk_client, &forged.to_string()).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Unavailable), "{refused}");
        assert!(
            refused.to_string().contains("not the hub the link names"),
            "{refused}"
        );

        // A route off the private network is never dialled.
        let mut public = InviteLink::parse(&link).unwrap();
        public.routes = vec!["8.8.8.8:4747".to_owned()];
        let refused = join(&desk_client, &public.to_string()).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Invalid), "{refused}");

        // A satellite that does not prove it holds the key it names is
        // refused, and the invite is not spent.
        let parsed = InviteLink::parse(&link).unwrap();
        let mut unproved = request(&parsed, other.server_id(), 1);
        unproved.proof = request(&parsed, other.server_id(), 2).proof;
        assert_eq!(post(&hub, &unproved).await.0, 400);

        // A join read on its way cannot be sent again as another server:
        // the proof names the server it is for.
        let mut taken = request(&parsed, other.server_id(), 1);
        taken.server_id = (ritornel_client::contract::Id::from_bytes([3; 16])).into();
        assert_eq!(post(&hub, &taken).await.0, 400);

        // A join is never taken over plain HTTP. Its secret has travelled
        // where anyone between could read it, so the invite it names no
        // longer opens anything, for any key, and the satellite is told to
        // update and ask for a new one.
        let exposed = InviteLink::parse(&invite(&hub, &hub_client).await).unwrap();
        let plain = ritornel_client::post(
            hub.endpoint(),
            route::LINK,
            None,
            &request(&exposed, other.server_id(), 1),
        )
        .await
        .unwrap();
        assert_eq!(plain.status, 409);
        let said = String::from_utf8_lossy(&plain.body);
        assert!(said.contains("update this server") && said.contains("new invite"), "{said}");
        for seed in [1, 4] {
            assert_eq!(post(&hub, &request(&exposed, other.server_id(), seed)).await.0, 403);
        }
        // So is one whose join is otherwise not a join, for any secret it
        // carries.
        let garbled = InviteLink::parse(&invite(&hub, &hub_client).await).unwrap();
        let plain = ritornel_client::post(
            hub.endpoint(),
            route::LINK,
            None,
            &serde_json::json!({ "secret": hex::encode(&garbled.secret), "proof": 7 }),
        )
        .await
        .unwrap();
        assert_eq!(plain.status, 409);
        assert_eq!(post(&hub, &request(&garbled, other.server_id(), 1)).await.0, 403);

        // The secret is spent by the satellite that uses it first.
        assert_eq!(
            post(&hub, &request(&parsed, other.server_id(), 1)).await.0,
            200
        );
        assert_eq!(
            post(&hub, &request(&parsed, other.server_id(), 1)).await.0,
            403
        );
        let refused = join(&desk_client, &link).await.unwrap_err();
        assert!(
            refused.to_string().contains("refused the link"),
            "{refused}"
        );
        // The hub answered, so it is not said to be unreachable.
        assert_eq!(code(&refused), Some(ErrorCode::Conflict), "{refused}");
        // And a page in a browser may not try at all. It is refused on its
        // origin alone, before a body is read, so it sends none: a body the
        // hub never reads could reset the connection before the answer.
        let page = {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let endpoint = hub.endpoint();
            let mut stream = tls(&hub).await;
            stream
                .write_all(
                    format!(
                        "POST /v1/link HTTP/1.1\r\nHost: {endpoint}\r\nOrigin: http://example.invalid\r\n\
                         Content-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).await.unwrap();
            String::from_utf8_lossy(&answer).into_owned()
        };
        assert!(page.starts_with("HTTP/1.1 403"), "{page}");
        assert!(page.contains("a page may not link"), "{page}");
        assert_eq!(
            desk_client.call::<ServerStatus>(&NoParams {}).await.unwrap().role,
            ServerRole::Unassigned
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_of_another_contract_version_is_refused() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, _desk_client) = two(&scratch).await;
        let parsed = InviteLink::parse(&invite(&hub, &hub_client).await).unwrap();

        // Incompatible range (newer minimum than hub's current version) is refused with 409.
        let incompatible = request_with_versions(
            &parsed,
            desk.server_id(),
            1,
            CONTRACT_VERSION + 1,
            CONTRACT_VERSION + 1,
        );
        let (status, body) = post(&hub, &incompatible).await;
        assert_eq!(status, 409);
        assert!(body.contains("update the hub"), "{body}");

        // Invalid range (min > current, or min == 0) is refused with 400.
        let inverted = request_with_versions(
            &parsed,
            desk.server_id(),
            1,
            CONTRACT_VERSION,
            CONTRACT_VERSION + 1,
        );
        assert_eq!(post(&hub, &inverted).await.0, 400);
        let zero_min = request_with_versions(&parsed, desk.server_id(), 1, CONTRACT_VERSION, 0);
        assert_eq!(post(&hub, &zero_min).await.0, 400);

        // Tampering min_contract_version after signing invalidates the v3 proof without burning the invite.
        let mut tampered = request_with_versions(
            &parsed,
            desk.server_id(),
            1,
            CONTRACT_VERSION + 1,
            MIN_CONTRACT_VERSION,
        );
        tampered.min_contract_version = MIN_CONTRACT_VERSION - 1;
        assert_eq!(post(&hub, &tampered).await.0, 400);

        // A field the hub does not know is refused, but a satellite outside
        // its range is still told which side to update, not that it sent
        // something unreadable.
        let unknown = |request: &LinkRequest| {
            let mut body = serde_json::to_value(request).unwrap();
            body["fromTheFuture"] = serde_json::json!(true);
            body
        };
        let (status, body) = post(&hub, &unknown(&incompatible)).await;
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("update the hub"), "{body}");
        let within = request(&parsed, desk.server_id(), 1);
        let (status, body) = post(&hub, &unknown(&within)).await;
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("not a request to link"), "{body}");

        // None of those refusals spent the invite; an overlapping newer satellite still joins.
        let overlapping = request_with_versions(
            &parsed,
            desk.server_id(),
            1,
            CONTRACT_VERSION + 1,
            MIN_CONTRACT_VERSION,
        );
        let (status, body) = post(&hub, &overlapping).await;
        assert_eq!(status, 200, "{body}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_hub_listening_beyond_loopback_invites_and_only_an_empty_server_joins() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = two(&scratch).await;
        // On loopback, with no route given, there is nowhere to offer.
        let refused = hub_client
            .call::<LinkInvite>(&LinkInviteParams::default())
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Invalid));
        assert!(
            refused.to_string().contains("--listen private"),
            "{refused}"
        );
        // A server with no library invites no one.
        let refused = desk_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec!["127.0.0.1:1".to_owned()],
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Invalid));
        // A hub joins no other hub.
        let other = start(&scratch, "other").await;
        let other_client = client(&scratch, "other", &other).await;
        other_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: ritornel_client::idempotency_key().unwrap().into(),
            })
            .await
            .unwrap();
        let refused = join(&other_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Conflict), "{refused}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_opens_a_socket_at_its_hub_with_its_link_session_and_no_ticket() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        drop(desk_client);
        desk.stop().await.unwrap();
        // The token is the satellite's, in its server.db, as it will
        // present it.
        let token = {
            let db =
                rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
            db.query_row("SELECT secret_token FROM hub_link", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
        };
        let credential = Credential::new(&token);
        let linked = linked_socket(&hub, &credential).await;
        linked
            .hello(&HelloParams {
                presence: None,
                name: "desk".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        // It reads the library it forwards for, and not the hub's own status,
        // which a satellite answers for itself.
        linked.call::<LibraryStats>(&NoParams {}).await.unwrap();
        let refused = linked.call::<ServerStatus>(&NoParams {}).await.unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");
        // Through its link it may not invite another server.
        let refused = linked
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Forbidden));
        // Nor touch what is the hub's own machine's: its folders and its
        // backups.
        for method in [
            "sources.add",
            "server.backup",
            "history.export",
            "transcode.run",
        ] {
            let refused = linked
                .call_raw(method, serde_json::json!({}))
                .await
                .unwrap_err();
            assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{method}");
        }
        // And it is given no ticket.
        let ticket = ritornel_client::post_over(
            tls(&hub).await,
            hub.endpoint(),
            route::TICKET,
            Some(&credential),
            &serde_json::json!({}),
        )
        .await
        .unwrap();
        assert_eq!(ticket.status, 403);
        assert_eq!(get_linked(&hub, route::HEALTH, &credential).await, 200);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invite_does_not_take_over_a_satellite_that_is_linked_already() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        // Someone else with an invite names the satellite's ID, with a key
        // of their own.
        let parsed = InviteLink::parse(&invite(&hub, &hub_client).await).unwrap();
        let (status, body) = post(&hub, &request(&parsed, desk.server_id(), 9)).await;
        assert_eq!(status, 409, "{body}");
        let at_hub = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(at_hub.satellites.len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_reads_the_hubs_library_through_its_link() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, hub_client, _desk, desk_client) = linked(&scratch).await;
        let at_hub = hub_client.call::<LibraryStats>(&NoParams {}).await.unwrap();
        let through = desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(through, at_hub);

        let at_hub = hub_client.call::<TracksList>(&songs()).await.unwrap();
        let through = desk_client.call::<TracksList>(&songs()).await.unwrap();
        assert!(through.total > 0);
        assert_eq!(through.total, at_hub.total);
        assert_eq!(through.items, at_hub.items);
        let window = desk_client
            .call::<TracksList>(&ListParams {
                limit: Some(10),
                ..songs()
            })
            .await
            .unwrap();
        assert_eq!(window.items, at_hub.items);

        // The satellite says whose library it reads, and that it answers.
        let status = desk_client
            .call::<ServerStatus>(&NoParams {})
            .await
            .unwrap();
        let library = hub_client
            .call::<ServerStatus>(&NoParams {})
            .await
            .unwrap()
            .library
            .unwrap();
        assert_eq!(status.library.unwrap().library_id, library.library_id);
        let hub = status.hub.unwrap();
        assert_eq!(hub.answers, Some(true));
        assert!(hub.since_at_ms.is_some() && hub.problem.is_none());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_embedded_client_reads_album_art_through_its_satellite_and_keeps_it_offline() {
    bounded(async {
        let scratch = Scratch::new();
        support::invent(
            &scratch.data_dir("hub"),
            &scratch.data_dir("music"),
            &[
                "--albums",
                "3",
                "--seed",
                "3",
                "--cover-min",
                "200",
                "--cover-max",
                "300",
            ],
        );
        let hub = start(&scratch, "hub").await;
        let hub_client = client(&scratch, "hub", &hub).await;
        let satellite = start(&scratch, "desk").await;
        let (tx, rx) = satellite.connect_in_memory(TokenRole::Owner);
        let client = Client::over_memory(tx, rx);
        client
            .hello(&HelloParams {
                presence: None,
                name: "embedded player".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        join(&client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let albums = client.call::<AlbumsList>(&songs()).await.unwrap();
        let art = albums
            .items
            .iter()
            .find_map(|album| album.image_id)
            .unwrap();
        let jpeg = satellite.cover(art.into(), 128).await.unwrap();
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        assert_eq!(jpeg, hub.cover(art.into(), 128).await.unwrap());
        hub.stop().await.unwrap();
        assert_eq!(satellite.cover(art.into(), 128).await.unwrap(), jpeg);
        assert_eq!(
            satellite.cover(art.into(), 100).await,
            Err(ritornel_server::NoCover::NotFound)
        );
        assert_eq!(
            satellite.cover(art.into(), 96).await,
            Err(ritornel_server::NoCover::Unavailable)
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellites_clients_reach_what_its_link_forwards() {
    use ritornel_client::contract::methods::PlayersListCall;
    use serde_json::json;
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = two(&scratch).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        // One call of each kind a client of a satellite makes at the hub,
        // all of which the hub takes from the satellite's link.
        for (method, params) in [
            ("library.stats", json!({})),
            ("sources.list", json!({})),
            ("jobs.list", json!({})),
            ("history.recent", json!({})),
            ("history.timeZones", json!({})),
            ("imports.list", json!({})),
            ("library.settings", json!({})),
            ("curation.list", json!({})),
            ("curation.list", json!({})),
            ("ops.conflicts", json!({})),
            ("ops.revisions", json!({})),
        ] {
            desk_client
                .call_raw(method, params)
                .await
                .unwrap_or_else(|error| panic!("{method}: {error}"));
        }
        let _ = desk_client.call::<TracksList>(&songs()).await.unwrap();
        desk_client
            .call::<PlayersListCall>(&NoParams {})
            .await
            .unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hubs_library_events_reach_a_satellites_client() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, hub_client, _desk, mut desk_client) = linked(&scratch).await;
        desk_client.subscribe(&[Topic::Library]).await.unwrap();
        let song = hub_client.call::<TracksList>(&songs()).await.unwrap().items[0].clone();
        // A change made at the hub, by any client.
        hub_client
            .call::<LibrarySetRating>(&RatingSetParams {
                command_id: key().into(),
                recording_id: song.recording_id,
                rating: Some(80),
            })
            .await
            .unwrap();
        loop {
            if let Event::Library(_) = desk_client.next_event().await.unwrap().unwrap() {
                break;
            }
        }
    })
    .await;
}

/// A satellite's link never holds `folders:manage`, whoever its client is.
#[tokio::test(flavor = "multi_thread")]
async fn lookups_are_read_through_a_satellite_without_the_addresses() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, mut hub_client, _desk, mut desk_client) = linked(&scratch).await;
        let no_params = NoParams {};
        let at_hub = hub_client
            .call::<LookupsStatusCall>(&no_params)
            .await
            .unwrap();
        let mut at_desk = desk_client
            .call::<LookupsStatusCall>(&no_params)
            .await
            .unwrap();
        assert!(at_hub.identification.releases > 0);
        for (here, there) in at_desk.services.iter_mut().zip(&at_hub.services) {
            assert_eq!(here.url.value, None);
            assert_eq!(here.url.set_by, there.url.set_by);
            assert!(there.url.value.is_some());
            here.url.clone_from(&there.url);
        }
        assert_eq!(at_desk, at_hub);

        desk_client.subscribe(&[Topic::Lookups]).await.unwrap();
        let more = scratch.0.0.join("more");
        std::fs::create_dir(&more).unwrap();
        std::fs::copy(
            album(&scratch.0).join("Tin Weather/01.flac"),
            more.join("01.flac"),
        )
        .unwrap();
        scan_named(&mut hub_client, "more", &more).await;
        while desk_client.next_event().await.unwrap().unwrap() != Event::Lookups {}
    })
    .await;
}

/// Links a satellite whose clients may change the hub's library.
async fn join_to_write(hub: &Server, hub_client: &Client, desk_client: &Client) {
    let invite = LinkInviteParams {
        routes: vec![hub.endpoint().to_string()],
        role: None,
        permissions: Some(vec![
            Permission::LibraryRead,
            Permission::LibraryWrite,
            Permission::StatusRead,
        ]),
    };
    let invited = hub_client.call::<LinkInvite>(&invite).await.unwrap().link;
    join(desk_client, &invited.into_inner()).await.unwrap();
}

/// The choice is the hub's: a satellite's client makes it there, and every client
/// sees it. Its link has to let it write.
#[tokio::test(flavor = "multi_thread")]
async fn cover_is_chosen_through_a_satellite() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut hub_client, _desk, mut desk_client) = two(&scratch).await;
        scan_folder(&mut hub_client, &album(&scratch.0)).await;
        join_to_write(&hub, &hub_client, &desk_client).await;
        desk_client.subscribe(&[Topic::Library]).await.unwrap();
        let albums = hub_client.call::<AlbumsList>(&ListParams::default()).await;
        let of = ArtworkOffersParams {
            subject: ArtworkSubject::AlbumCover {
                album: albums.unwrap().items[0].album,
            },
        };
        let offers = desk_client.call::<ArtworkOffersCall>(&of).await.unwrap();
        let look = ArtworkLookParams {
            command_id: key().into(),
            target: *offers.target.known().unwrap(),
        };
        let looked = desk_client.call::<ArtworkLook>(&look).await.unwrap();
        // The hub of a test may ask nobody.
        assert!(!looked.looking);
        let choose = ArtworkChooseParams {
            command_id: key().into(),
            target: *offers.target.known().unwrap(),
            seen: offers.seen,
            choice: ArtworkChoice::None {},
        };
        let chosen = desk_client.call::<ArtworkChoose>(&choose).await.unwrap();
        loop {
            if let Event::Library(event) = desk_client.next_event().await.unwrap().unwrap()
                && event.changed == [LibraryChange::Artwork]
            {
                break;
            }
        }
        let at_hub = hub_client.call::<ArtworkOffersCall>(&of).await.unwrap();
        assert_eq!(at_hub.in_force, ArtworkInForce::None);
        assert_eq!(at_hub.decision_id, Some(chosen.decision_id));
        let undo = ArtworkUndoParams {
            command_id: key().into(),
            decision_id: chosen.decision_id,
        };
        desk_client.call::<ArtworkUndo>(&undo).await.unwrap();
        let at_hub = hub_client.call::<ArtworkOffersCall>(&of).await.unwrap();
        assert_eq!(at_hub.in_force, offers.in_force);
        assert_eq!(at_hub.decision_id, None);
    })
    .await;
}

/// The same for both pictures of an artist, whose page says so.
#[tokio::test(flavor = "multi_thread")]
async fn artist_picture_is_chosen_through_a_satellite() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut hub_client, _desk, desk_client) = two(&scratch).await;
        scan_folder(&mut hub_client, &album(&scratch.0)).await;
        join_to_write(&hub, &hub_client, &desk_client).await;
        let artists = desk_client
            .call::<ArtistsList>(&ListParams::default())
            .await;
        let artist_id = artists.unwrap().items[0].artist_id;
        for subject in [
            ArtworkSubject::ArtistPortrait { artist_id },
            ArtworkSubject::ArtistHeader { artist_id },
        ] {
            let of = ArtworkOffersParams { subject };
            let offers = desk_client.call::<ArtworkOffersCall>(&of).await.unwrap();
            let choose = ArtworkChooseParams {
                command_id: key().into(),
                target: *offers.target.known().unwrap(),
                seen: offers.seen,
                choice: ArtworkChoice::None {},
            };
            let chosen = desk_client.call::<ArtworkChoose>(&choose).await.unwrap();
            let at_hub = hub_client.call::<ArtworkOffersCall>(&of).await.unwrap();
            assert_eq!(at_hub.in_force, ArtworkInForce::None);
            assert_eq!(at_hub.decision_id, Some(chosen.decision_id));
        }
        let page = ArtistGetParams { artist_id };
        let page = desk_client.call::<ArtistsGet>(&page).await.unwrap();
        // Not the cover of a record either.
        assert_eq!((page.artist.image_id, page.header_image_id), (None, None));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_names_the_hubs_folders_is_done_on_the_hub() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, _hub_client, _desk, desk_client) = linked(&scratch).await;
        for method in ["transcode.run", "devices.addFolder"] {
            assert_eq!(
                code(
                    &desk_client
                        .call_raw(method, serde_json::json!({}))
                        .await
                        .unwrap_err()
                ),
                Some(ErrorCode::Unsupported)
            );
        }
        let refused = desk_client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "music".to_owned(),
                path: "/music".to_owned(),
            })
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Unsupported), "{refused}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn while_the_hub_is_away_a_satellite_says_so_and_comes_back_with_it() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = linked(&scratch).await;
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();

        let refused = desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap_err();
        let ritornel_client::Error::Call(error) = &refused else {
            panic!("{refused}");
        };
        assert_eq!(error.kind(), ErrorCode::Unavailable);
        assert_eq!(error.data.details["reason"], "hub_unreachable");
        assert!(error.data.details.contains_key("sinceAtMs"));
        let hub_status = desk_client
            .call::<ServerStatus>(&NoParams {})
            .await
            .unwrap()
            .hub
            .unwrap();
        assert_eq!(hub_status.answers, Some(false));
        assert!(hub_status.problem.is_some());
        // Its library is still the hub's: nothing says it is gone.
        assert!(
            desk_client
                .call::<ServerStatus>(&NoParams {})
                .await
                .unwrap()
                .library
                .is_some()
        );

        // The hub comes back where it was, and the satellite reads it
        // again, on the same session.
        let hub = restart_hub(&scratch, port).await;
        loop {
            match desk_client.call::<LibraryStats>(&NoParams {}).await {
                Ok(_) => break,
                // sleep: between looks; the test's WAIT bounds them.
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
        let hub_status = desk_client
            .call::<ServerStatus>(&NoParams {})
            .await
            .unwrap()
            .hub
            .unwrap();
        assert_eq!(hub_status.answers, Some(true));
        drop(hub);
    })
    .await;
}

async fn restart_hub(scratch: &Scratch, port: u16) -> Server {
    // The port was let go a moment ago, and another test's server, or
    // the system, may hold it a little longer: it is tried until free.
    loop {
        let tried = Server::start(
            HeldDir::take(scratch.data_dir("hub")).unwrap(),
            Listen::on_port(port),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .await;
        match tried {
            Ok(hub) => break hub,
            Err(ritornel_server::Error::Listen { source, .. })
                if source.kind() == std::io::ErrorKind::AddrInUse =>
            {
                // sleep: between tries; the test's WAIT bounds them.
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => panic!("the hub did not start again: {error}"),
        }
    }
}

/// A hub with the album scanned, and a satellite with a player linked to
/// it, with a client of each.
async fn linked_player(scratch: &Scratch) -> (Server, Client, Server, Client) {
    linked_player_at(scratch, 100).await
}

/// As [`linked_player`], with the satellite playing at `speed` times real
/// time.
async fn linked_player_at(scratch: &Scratch, speed: u32) -> (Server, Client, Server, Client) {
    linked_player_with(scratch, speed, None).await
}

/// As [`linked_player_at`], with a cache of `cache_bytes` on the satellite.
async fn linked_player_with(
    scratch: &Scratch,
    speed: u32,
    cache_bytes: Option<u64>,
) -> (Server, Client, Server, Client) {
    linked_player_of(scratch, &album(&scratch.0), speed, cache_bytes).await
}

/// As [`linked_player_with`], with the music in `folder` scanned.
async fn linked_player_of(
    scratch: &Scratch,
    folder: &Path,
    speed: u32,
    cache_bytes: Option<u64>,
) -> (Server, Client, Server, Client) {
    let hub = start(scratch, "hub").await;
    let mut hub_client = client(scratch, "hub", &hub).await;
    hub_client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    scan_folder(&mut hub_client, folder).await;
    let desk = start_playing_with(scratch, "desk", speed, cache_bytes).await;
    let desk_client = client(scratch, "desk", &desk).await;
    join(&desk_client, &invite(&hub, &hub_client).await)
        .await
        .unwrap();
    (hub, hub_client, desk, desk_client)
}

/// Plays `source` on the satellite and waits until the player has stopped
/// at the end of it, having played at least one of its entries.
async fn play_to_the_end(client: &mut Client, source: PlaySource) {
    client.subscribe(&[Topic::Playback]).await.unwrap();
    let play = client
        .call::<PlaybackPlay>(&PlaybackPlayParams {
            player_id: None,
            command_id: key().into(),
            source,
            start: None,
            context: None,
            shuffle: None,
        })
        .await
        .unwrap();
    // A session keeps only the newest of the topic's unsent events, so a
    // short track's `Playing` may never arrive: the play has ended once the
    // player is stopped on the queue it made.
    loop {
        if let Event::Playback(event) = client.next_event().await.unwrap().unwrap()
            && event.state.status == PlaybackStatus::Stopped
            && event.state.queue_revision == play.queue_revision
        {
            break;
        }
    }
    client.unsubscribe(&[Topic::Playback]).await.unwrap();
    // Stopped with every attempted entry failed is not the end of a play.
    let queue = client
        .call::<QueueWindow>(&QueueWindowParams {
            player_id: None,
            offset: 0,
            limit: None,
            order: Some(QueueOrder::Play),
        })
        .await
        .unwrap();
    assert_eq!(queue.queue_revision, play.queue_revision);
    let reached = queue
        .current_index
        .expect("stopped without an active queue entry") as usize;
    assert!(
        queue.entries[..=reached]
            .iter()
            .any(|entry| entry.failed_reason.is_none()),
        "no attempted entry played: {queue:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_keeps_no_more_of_the_hubs_music_than_its_cache_size() {
    bounded(async {
        let scratch = Scratch::new();
        // Two more songs beside the album, each with a master of its own.
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        for (folder, fixture) in [
            ("Somebody Else", "a.retagged.flac"),
            ("Field Notes", "b.no-artist.flac"),
        ] {
            let folder = scratch.0.0.join("music").join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::copy(fixtures.join(fixture), folder.join("01.flac")).unwrap();
        }
        // A cache smaller than any master: each is let go once another is
        // pulled, unless it plays.
        let (_hub, _hub_client, _desk, mut desk_client) =
            linked_player_with(&scratch, 100, Some(1)).await;
        let songs = desk_client.call::<TracksList>(&songs()).await.unwrap();
        let ids: Vec<_> = songs.items.iter().map(|song| song.track_id).collect();
        assert!(ids.len() >= 3, "{ids:?}");
        play_to_the_end(&mut desk_client, PlaySource::Tracks { track_ids: ids }).await;
        // Each played, and only the last is kept, and the one before it if
        // that still played as the last was pulled.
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
        while !(1..=2).contains(&cached(&scratch).len()) {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_answers_and_stops_while_a_slow_pull_is_under_way() {
    bounded(async {
        let scratch = Scratch::new();
        // A hub that sends each master slowly, so that the satellite's pull
        // is held open for longer than any of what follows may take.
        let hub = Server::start_run(
            HeldDir::take(scratch.data_dir("hub")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                audio_pace: Some(PULL_PACE),
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan(&scratch, &mut hub_client).await;
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let desk_client = client(&scratch, "desk", &desk).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );

        // Each call is answered while the master is pulled, long before
        // the pull could end.
        let quick = PULL_PACE / 20;
        tokio::time::timeout(
            quick,
            desk_client.call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: ids.into_iter().collect::<Vec<_>>(),
                },
                start: None,
                context: None,
                shuffle: None,
            }),
        )
        .await
        .expect("play waited on the pull")
        .unwrap();
        let state = tokio::time::timeout(
            quick,
            desk_client.call::<PlaybackGet>(&PlaybackGetParams::default()),
        )
        .await
        .expect("the player's state waited on the pull")
        .unwrap();
        assert_eq!(state.status, PlaybackStatus::Buffering);
        tokio::time::timeout(
            quick,
            desk_client.call::<PlaybackPause>(&PlaybackCommandParams {
                player_id: None,
                command_id: key().into(),
            }),
        )
        .await
        .expect("a pause waited on the pull")
        .unwrap();

        // And the satellite stops while it is still under way.
        drop(desk_client);
        tokio::time::timeout(PULL_PACE / 20, desk.stop())
            .await
            .expect("the stop waited on the pull")
            .unwrap();
        drop(hub_client);
        hub.stop().await.unwrap();
    })
    .await;
}

/// What a satellite's cache of masters holds: a pull under way writes a
/// `.part` file there, and renames it once the master has crossed.
fn cached(scratch: &Scratch) -> Vec<PathBuf> {
    let cache = scratch.data_dir("desk").join("cache").join("audio");
    std::fs::read_dir(cache).map_or_else(
        |_| Vec::new(),
        |entries| entries.flatten().map(|entry| entry.path()).collect(),
    )
}

/// What a pull under way is writing in a satellite's cache.
fn partial(scratch: &Scratch) -> Vec<PathBuf> {
    cached(scratch)
        .into_iter()
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "part")
        })
        .collect()
}

/// Waits until a satellite keeps the masters of these tracks, as its index
/// says: a track begins before its master is whole.
async fn kept_masters(scratch: &Scratch, ids: &[ritornel_client::contract::TrackId]) {
    let index = scratch.data_dir("desk").join("cache/audio-index.json");
    loop {
        let copies = std::fs::read(&index)
            .ok()
            .and_then(|index| serde_json::from_slice::<serde_json::Value>(&index).ok())
            .map_or(serde_json::Value::Null, |index| index["copies"].clone());
        // The index keys each track by its bare UUID.
        let bare = |id: &ritornel_client::contract::TrackId| Id::from(*id).to_string();
        if ids.iter().all(|id| copies[bare(id)].is_array()) {
            return;
        }
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A satellite's stop ends a pull under way and waits for it to remove
/// what it wrote: once the stop has returned, nothing of that server
/// writes to its data directory, which the same process may open again.
#[tokio::test(flavor = "multi_thread")]
async fn a_satellites_stop_ends_its_pull_and_leaves_nothing_behind() {
    bounded(async {
        let scratch = Scratch::new();
        // A hub that waits [`PULL_PACE`] before each part of a master.
        let hub = Server::start_run(
            HeldDir::take(scratch.data_dir("hub")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                audio_pace: Some(PULL_PACE),
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan(&scratch, &mut hub_client).await;
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let desk_client = client(&scratch, "desk", &desk).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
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
        while partial(&scratch).is_empty() {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // The stop does not wait for the master to cross, and leaves no
        // part of it. Nothing at all is cached: a master that had crossed
        // before the stop would mean the pull was not under way.
        drop(desk_client);
        let stopping = std::time::Instant::now();
        desk.stop().await.unwrap();
        let took = stopping.elapsed();
        assert!(took < PULL_PACE / 20, "{took:?}");
        assert_eq!(cached(&scratch), Vec::<PathBuf>::new());

        // The directory is opened again in this process, and its stop, too,
        // leaves no part of a master, whether it began a pull or not.
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        desk.stop().await.unwrap();
        assert_eq!(partial(&scratch), Vec::<PathBuf>::new());
        drop(hub_client);
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_discards_an_undecodable_master_and_plays_the_following_song() {
    bounded(async {
        let scratch = Scratch::new();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let music = scratch.data_dir("music");
        std::fs::create_dir(&music).unwrap();
        // A scannable WAV whose header declares an unsupported 999 Hz sample rate.
        let mut wav = std::fs::read(fixtures.join("a.wav")).unwrap();
        let fmt = wav.windows(4).position(|chunk| chunk == b"fmt ").unwrap();
        wav[fmt + 12..fmt + 16].copy_from_slice(&999_u32.to_le_bytes());
        wav[fmt + 16..fmt + 20].copy_from_slice(&1998_u32.to_le_bytes());
        std::fs::write(music.join("Paper Kites.wav"), wav).unwrap();
        let next = "b.no-artist.flac";
        std::fs::copy(fixtures.join(next), music.join(next)).unwrap();
        let hub = start(&scratch, "hub").await;
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams { command_id: key().into() })
            .await
            .unwrap();
        scan_folder(&mut hub_client, &music).await;
        let desk = start_playing_with(&scratch, "desk", 100, None).await;
        let mut client = client(&scratch, "desk", &desk).await;
        join(&client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let songs = client.call::<TracksList>(&songs()).await.unwrap();
        let id = |title| {
            songs
                .items
                .iter()
                .find_map(|song| (song.title.as_deref() == Some(title)).then_some(song.track_id))
                .unwrap_or_else(|| panic!("missing {title:?} from {:?}", songs.items))
        };
        let ids = vec![id("Paper Kites"), id("Salt Road")];
        play_to_the_end(&mut client, PlaySource::Tracks { track_ids: ids }).await;
        let window = client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        assert_eq!(
            window.entries[0].failed_reason.as_deref(),
            Some("unsupported_format")
        );
        assert!(window.entries[1].failed_reason.is_none());
        let is_the_other = |files: &[PathBuf]| {
            matches!(files, [file] if file.extension().is_some_and(|kind| kind == "flac"))
        };
        while !is_the_other(&cached(&scratch)) {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_plays_the_hubs_music_from_copies_it_pulls() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, _hub_client, _desk, mut desk_client) = linked_player(&scratch).await;
        let songs = desk_client.call::<TracksList>(&songs()).await.unwrap();
        let ids: Vec<_> = songs.items.iter().map(|song| song.track_id).collect();
        assert!(!ids.is_empty());
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: ids.clone(),
            },
        )
        .await;

        // Each master was pulled whole into the satellite's own cache.
        kept_masters(&scratch, &ids).await;
        let kept = std::fs::read_dir(scratch.data_dir("desk").join("cache").join("audio"))
            .unwrap()
            .count();
        assert_eq!(kept, ids.len());
        // And the queue shows what the hub says of each track.
        let window = desk_client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        assert_eq!(window.entries.len(), ids.len());
        assert!(
            window
                .entries
                .iter()
                .all(|entry| entry.track.title.is_some() && entry.failed_reason.is_none()),
            "{window:?}"
        );

        // An album, and a query resolved at the hub, play as well.
        let song = &songs.items[0];
        play_to_the_end(
            &mut desk_client,
            PlaySource::Release {
                release_id: song.release_id.unwrap(),
            },
        )
        .await;
        play_to_the_end(
            &mut desk_client,
            PlaySource::Query {
                collection: QueryCollection::Tracks,
                sort: None,
                filter: None,
                text: None,
                start_track_id: None,
            },
        )
        .await;
        // A query over an unknown collection is refused as invalid.
        let refused = desk_client
            .call_raw(
                "playback.play",
                serde_json::json!({
                    "commandId": CommandId::from(key()),
                    "source": {
                        "type": "query",
                        "collection": "albums",
                    },
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Invalid), "{refused}");

        // A master is read by a satellite's link session alone: not by a
        // client of the hub, and not by anyone without a credential.
        let path = format!("{}/{}/{}/1", route::AUDIO, song.track_id, song.track_id);
        let token = std::fs::read_to_string(scratch.data_dir("hub").join("credential")).unwrap();
        let local = ritornel_client::get(hub.endpoint(), &path, Some(&Credential::new(token)))
            .await
            .unwrap();
        assert_eq!(local.status, 403);
        let stranger = ritornel_client::get(hub.endpoint(), &path, None)
            .await
            .unwrap();
        assert_eq!(stranger.status, 401);
    })
    .await;
}

/// The listens the hub's record holds from the player of `satellite`, by
/// their IDs, read from its library as it stands.
fn at_hub(scratch: &Scratch, satellite: ritornel_client::contract::Id) -> Vec<Vec<u8>> {
    let db = rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
    let mut statement = db
        .prepare(
            "SELECT o.external_key FROM history_observation o
             JOIN history_endpoint e ON e.id = o.endpoint_id
             JOIN server s ON s.id = e.server_id
             WHERE e.kind = 'player' AND s.public_uuid = ?1 ORDER BY o.id",
        )
        .unwrap();
    statement
        .query_map([satellite.as_bytes()], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Who each revision of the hub's library that `method` made was made for,
/// oldest first.
fn revisions(scratch: &Scratch, method: &str) -> Vec<Who> {
    let db = rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
    let mut statement = db
        .prepare(
            "SELECT actor_kind, actor_session_uuid FROM library_revision
             WHERE method = ?1 ORDER BY rev",
        )
        .unwrap();
    statement
        .query_map([method], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The kind and the session a write was made for, if it was for one.
type Who = (Option<String>, Option<Vec<u8>>);

/// The public ID of the session of a server's `server.db` that `condition`
/// finds.
fn session_of(scratch: &Scratch, name: &str, condition: &str) -> Vec<u8> {
    rusqlite::Connection::open(scratch.data_dir(name).join("server.db"))
        .unwrap()
        .query_row(
            &format!("SELECT public_uuid FROM session WHERE revoked_at_ms IS NULL AND {condition}"),
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// The satellite, as the hub attributes what it sends.
fn by_satellite(scratch: &Scratch) -> Who {
    (
        Some("server".to_owned()),
        Some(session_of(scratch, "hub", "peer_server_uuid IS NOT NULL")),
    )
}

/// The listens a satellite has staged and not yet seen the hub take: its
/// outbox, read from its `server.db`.
fn waiting(scratch: &Scratch) -> usize {
    let db = rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
    db.query_row(
        "SELECT count(*) FROM observation_outbox WHERE next_attempt_at_ms IS NOT NULL",
        [],
        |row| row.get::<_, i64>(0),
    )
    .map(|count| usize::try_from(count).unwrap())
    .unwrap()
}

/// The listens a satellite has staged in all, delivered or not.
fn staged(scratch: &Scratch) -> usize {
    let db = rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
    db.query_row("SELECT count(*) FROM observation_outbox", [], |row| {
        row.get::<_, i64>(0)
    })
    .map(|count| usize::try_from(count).unwrap())
    .unwrap()
}

/// Waits until the satellite's outbox is empty.
async fn delivered(scratch: &Scratch) {
    while waiting(scratch) > 0 {
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn song_ids(rows: &[TrackRow]) -> Vec<ritornel_client::contract::TrackId> {
    rows.iter().map(|song| song.track_id).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellites_listens_reach_the_hubs_record_once() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, _hub_client, desk, mut desk_client) = linked_player(&scratch).await;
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
        let taken = at_hub(&scratch, desk.server_id());
        assert_eq!(taken.len(), ids.len());
        // The satellite keeps nothing once the hub has them.
        assert_eq!(staged(&scratch), 0);
        // The hub wrote each for the satellite, by its link session; who
        // queued the track is still the satellite's own client.
        assert_eq!(
            revisions(&scratch, "history.ingest"),
            vec![by_satellite(&scratch); ids.len()]
        );
        // The session each listen's record says queued it.
        let queued: Vec<Vec<u8>> =
            rusqlite::Connection::open(scratch.data_dir("hub").join("library.db"))
                .unwrap()
                .prepare("SELECT record FROM history_observation WHERE kind = 'capture'")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .map(|record| {
                    let record: serde_json::Value = serde_json::from_str(&record.unwrap()).unwrap();
                    let session: ritornel_client::contract::SessionId =
                        record["actorSessionId"].as_str().unwrap().parse().unwrap();
                    session.as_bytes().to_vec()
                })
                .collect();
        queued
            .windows(2)
            .for_each(|pair| assert_eq!(pair[0], pair[1]));
        let queued = queued.first().cloned().unwrap();
        assert_eq!(
            queued,
            session_of(&scratch, "desk", "actor_kind = 'person'")
        );

        // Played again, they are new listens, and each is taken once.
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: ids.clone().into_iter().collect::<Vec<_>>(),
            },
        )
        .await;
        delivered(&scratch).await;
        let mut taken = at_hub(&scratch, desk.server_id());
        assert_eq!(taken.len(), 2 * ids.len());
        taken.sort();
        taken.dedup();
        assert_eq!(taken.len(), 2 * ids.len());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn satellite_forgets_staged_resume_when_hub_quarantines_colliding_listen() {
    bounded(async {
        let scratch = Scratch::new();
        let music = scratch.data_dir("music");
        cache::write_track(&music.join("Only.wav"), 90, 100);
        let (hub, hub_client, desk, desk_client) =
            linked_player_of(&scratch, &music, 1, None).await;
        let hub_port = hub.endpoint().port();
        let hub_id = hub.server_id();
        let desk_id = desk.server_id();
        let track_id = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        )[0];

        cache::play(&desk_client, &[track_id]).await;
        cache::heard(&desk_client, track_id).await;

        // Stop the hub first so the satellite's shutdown listen stays staged
        // in `desk/server.db` with `resume_observation_uuid` pointing to it.
        drop(hub_client);
        hub.stop().await.unwrap();
        drop(desk_client);
        desk.stop().await.unwrap();

        struct StagedRow {
            listen_id: [u8; 16],
            listener_id: [u8; 16],
            appearance_id: [u8; 16],
            asset_id: [u8; 16],
            source_item_id: [u8; 16],
            source_rev: i64,
            started_at_ms: i64,
            ended_at_ms: i64,
            duration_ms: i64,
            resume_before: Option<Vec<u8>>,
        }
        let staged = {
            let db =
                rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
            let row = db
                .query_row(
                    "SELECT observation_uuid, listener_uuid, track_uuid, audio_asset_uuid,
                            source_item_uuid, source_revision_number, started_at_ms,
                            ended_at_ms, track_duration_ms
                     FROM observation_outbox
                     WHERE ended_at_ms IS NOT NULL
                     ORDER BY id DESC LIMIT 1",
                    [],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                        ))
                    },
                )
                .unwrap();
            let resume_before: Option<Vec<u8>> = db
                .query_row(
                    "SELECT resume_observation_uuid FROM playback_session WHERE player_uuid = ?1",
                    [desk_id.as_bytes()],
                    |r| r.get(0),
                )
                .unwrap();
            StagedRow {
                listen_id: row.0,
                listener_id: row.1,
                appearance_id: row.2,
                asset_id: row.3,
                source_item_id: row.4,
                source_rev: row.5,
                started_at_ms: row.6,
                ended_at_ms: row.7,
                duration_ms: row.8,
                resume_before,
            }
        };
        assert_eq!(
            staged.resume_before.as_deref(),
            Some(staged.listen_id.as_slice())
        );

        // Another player already delivered a continuable capture under the same
        // observation UUID for the same listener on the hub.
        {
            let library = ritornel_engine::LibraryStore::open(
                &scratch.data_dir("hub").join("library.db"),
                hub_id,
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
            .unwrap();
            let record = ritornel_playback::ListenRecord {
                record_version: ritornel_playback::LISTEN_RECORD_VERSION,
                observation_id: ritornel_engine::Id::from_bytes(staged.listen_id).into(),
                listener_id: ritornel_engine::Id::from_bytes(staged.listener_id).into(),
                actor_session_id: None,
                played_on_server_id: hub_id.into(),
                player_id: None,
                track_id: ritornel_engine::Id::from_bytes(staged.appearance_id).into(),
                audio_asset_id: ritornel_engine::Id::from_bytes(staged.asset_id).into(),
                copy_kind: "master".to_owned(),
                hardware_kind: None,
                via: Some(ritornel_playback::CapturePlayedVia::Local),
                source_item_id: ritornel_engine::Id::from_bytes(staged.source_item_id).into(),
                source_revision_number: staged.source_rev,
                started_at_ms: staged.started_at_ms - 40_000,
                zone_name: Some("UTC".to_owned()),
                started_mono_ms: 1000,
                boot_id: ritornel_engine::Id::from_bytes([0xde; 16]).into(),
                start_reason: "user_pick".to_owned(),
                continues_observation_id: None,
                start_position_ms: 0,
                track_duration_ms: staged.duration_ms,
                played_ms: 40_000,
                heard_ranges: vec![[0, 40_000]],
                heard_ranges_approximate: false,
                max_position_ms: 40_000,
                seek_count: 0,
                pause_count: 0,
                end_position_ms: 40_000,
                end_reason: "shutdown".to_owned(),
                ended_at_ms: staged.ended_at_ms,
                ended_mono_ms: Some(41_000),
                handoff_mono_ms: None,
                context_kind: "manual".to_owned(),
                context_id: None,
                shuffle: false,
                output_name: Some("null".to_owned()),
                platform: None,
            };
            let stamps = ritornel_engine::SendStamps {
                sent_at_ms: staged.ended_at_ms,
                sent_mono_ms: 41_000,
                sent_boot: ritornel_engine::Id::from_bytes([0xde; 16]),
            };
            let ingested = library
                .history()
                .ingest_listen(&record, stamps, None)
                .unwrap();
            assert!(matches!(ingested, ritornel_engine::Ingested::Stored(_)));
        }

        // Restart hub and satellite (with no local library.db on the satellite).
        let _hub = restart_hub(&scratch, hub_port).await;
        let desk = start_playing_with(&scratch, "desk", 100, None).await;
        let desk_client = client(&scratch, "desk", &desk).await;

        // Wait until the hub rejects the colliding listen and the satellite
        // quarantines it.
        loop {
            let quarantined: i64 =
                rusqlite::Connection::open(scratch.data_dir("desk").join("server.db"))
                    .unwrap()
                    .query_row(
                        "SELECT count(*) FROM observation_outbox
                         WHERE observation_uuid = ?1 AND quarantined_at_ms IS NOT NULL",
                        [staged.listen_id.as_slice()],
                        |r| r.get(0),
                    )
                    .unwrap();
            if quarantined == 1 {
                break;
            }
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let resume_after: Option<Vec<u8>> =
            rusqlite::Connection::open(scratch.data_dir("desk").join("server.db"))
                .unwrap()
                .query_row(
                    "SELECT resume_observation_uuid FROM playback_session WHERE player_uuid = ?1",
                    [desk_id.as_bytes()],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(
            resume_after, None,
            "quarantining a colliding listen must clear playback_session.resume_observation_uuid"
        );

        // Resume on the already-running satellite without restarting it again:
        // its live Player must also have cleared its in-memory resume pointer.
        cache::resume(&desk_client).await;
        cache::until(&desk_client, |state| {
            state.status == PlaybackStatus::Stopped
        })
        .await;
        loop {
            if !at_hub(&scratch, desk_id).is_empty() {
                break;
            }
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let db = rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
        let continues: Option<Vec<u8>> = db
            .query_row(
                "SELECT o.continues_observation_uuid FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 JOIN server s ON s.id = e.server_id
                 WHERE e.kind = 'player' AND s.public_uuid = ?1
                 ORDER BY o.id DESC LIMIT 1",
                [desk_id.as_bytes()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            continues, None,
            "successor listen after quarantine must not continue the colliding observation"
        );
        let plays: i64 = db
            .query_row("SELECT count(*) FROM play_event", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            plays, 2,
            "satellite's resumed listen must be its own play, not joined to the other player's"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn listens_wait_while_the_hub_is_away_and_arrive_once_when_it_is_back() {
    bounded(async {
        let scratch = Scratch::new();
        // In real time, and far longer than the hub takes to go.
        let music = scratch.data_dir("music");
        super::launch::long_track(&music);
        let (hub, hub_client, desk, mut desk_client) =
            linked_player_of(&scratch, &music, 1, None).await;
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );

        // The hub goes while the track plays from the copy pulled for it.
        desk_client.subscribe(&[Topic::Playback]).await.unwrap();
        desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![ids[0]],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        // It answers at once, and plays once its master is here.
        let entry_id = loop {
            if let Event::Playback(event) = desk_client.next_event().await.unwrap().unwrap()
                && event.state.status == PlaybackStatus::Playing
            {
                break event.state.entry_id;
            }
        };
        kept_masters(&scratch, &ids[..1]).await;
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        let near_the_end = serde_json::json!({
            "commandId": CommandId::from(key()), "entryId": entry_id,
            "positionMs": 39_500,
        });
        desk_client
            .call_raw("playback.seek", near_the_end)
            .await
            .unwrap();
        loop {
            if let Event::Playback(event) = desk_client.next_event().await.unwrap().unwrap()
                && event.state.status == PlaybackStatus::Stopped
            {
                break;
            }
        }
        // The track played to its end, and its listen waits.
        assert_eq!(waiting(&scratch), 1);

        // The hub comes back where it was, and takes the listen once.
        let _hub = restart_hub(&scratch, port).await;
        delivered(&scratch).await;
        assert_eq!(at_hub(&scratch, desk.server_id()).len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_listen_sent_again_is_taken_once_and_only_from_its_own_player() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, _hub_client, desk, mut desk_client) = linked_player(&scratch).await;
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
                track_ids: vec![ids[0]],
            },
        )
        .await;
        delivered(&scratch).await;
        // The listen as the hub stored it, as a satellite whose
        // acknowledgement was lost would send it again.
        let hub_db =
            rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
        let payload: String = hub_db
            .query_row(
                "SELECT record FROM history_observation WHERE kind = 'capture' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let record: serde_json::Value = serde_json::from_str(&payload).unwrap();
        let listen_id: ritornel_client::contract::ObservationId =
            record["observationId"].as_str().unwrap().parse().unwrap();
        let listen_id = Id::from(listen_id);

        let token = {
            let db =
                rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
            db.query_row("SELECT secret_token FROM hub_link", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
        };
        let linked = linked_socket(&hub, &Credential::new(&token)).await;
        linked
            .hello(&HelloParams {
                presence: None,
                name: "desk".to_owned(),
                kind: ClientKind::Server,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        let send = |record: serde_json::Value, id| LinkObservationParams {
            command_id: id,
            record,
            sent_at_ms: 1,
            sent_mono_ms: 1,
            sent_boot_id: Id::from(id).into(),
        };
        let again = linked
            .call::<LinkObservation>(&send(record.clone(), listen_id.into()))
            .await
            .unwrap();
        assert_eq!(again.taken, ObservationTaken::Duplicate);
        assert_eq!(at_hub(&scratch, desk.server_id()).len(), 1);

        // A listen of another server's player is not this satellite's to
        // report.
        let mut forged = record.clone();
        forged["playedOnServerId"] = serde_json::json!(
            ritornel_client::contract::ServerId::from(hub.server_id()).to_string()
        );
        // Nor is one of any player but its own, whoever drives it.
        let mut external = record.clone();
        external["playerId"] = serde_json::json!(
            ritornel_client::contract::PlayerId::from(hub.server_id()).to_string()
        );
        for forged in [forged, external] {
            let refused = linked
                .call::<LinkObservation>(&send(forged, listen_id.into()))
                .await
                .unwrap_err();
            assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");
        }
        // A number no clock reaches is refused before the record sees it,
        // and the hub takes listens as before.
        let mut wild = record.clone();
        wild["startedAtMs"] = serde_json::json!(i64::MAX);
        let refused = linked
            .call::<LinkObservation>(&send(wild, listen_id.into()))
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Invalid), "{refused}");
        let reason = |error: &ritornel_client::Error| match error {
            ritornel_client::Error::Call(error) => error.reason(),
            _ => None,
        };
        assert_eq!(reason(&refused), Some(ErrorReason::MalformedRecord));
        // A context ID is of the entity its context kind names, a release
        // for an album and an artist for an artist, and of no other kind:
        // one that is not is malformed, however often it is sent.
        let release = format!("release_{}", "5c".repeat(16));
        let artist = format!("artist_{}", "5c".repeat(16));
        let track = format!("track_{}", "5c".repeat(16));
        for (kind, context_id) in [
            ("album", &artist),
            ("artist", &release),
            ("manual", &release),
            ("query", &artist),
            ("album", &track),
        ] {
            let mut mismatched = record.clone();
            mismatched["contextKind"] = serde_json::json!(kind);
            mismatched["contextId"] = serde_json::json!(context_id);
            let refused = linked
                .call::<LinkObservation>(&send(mismatched, listen_id.into()))
                .await
                .unwrap_err();
            assert_eq!(
                code(&refused),
                Some(ErrorCode::Invalid),
                "{kind}: {refused}"
            );
            assert_eq!(
                reason(&refused),
                Some(ErrorReason::MalformedRecord),
                "{kind} {context_id}: {refused}"
            );
        }
        // A record of a later or an older version is unsupported, and one
        // naming what this hub lacks, as after a restore, is refused but not
        // called malformed: the satellite keeps each to send again.
        let fresh = Id::from_bytes([0x5e; 16]);
        let mut later = record.clone();
        later["recordVersion"] = serde_json::json!(record["recordVersion"].as_u64().unwrap() + 1);
        // Another version need not keep this one's shape.
        let mut reshaped = later.clone();
        reshaped.as_object_mut().unwrap().remove("trackId").unwrap();
        let mut older = record.clone();
        older["recordVersion"] = serde_json::json!(record["recordVersion"].as_u64().unwrap() - 1);
        older.as_object_mut().unwrap().remove("trackId").unwrap();
        let mut elsewhere = record.clone();
        elsewhere["sourceRevisionNumber"] = serde_json::json!(999_999);
        for (mut odd, refusal) in [
            (later, ErrorCode::Unsupported),
            (reshaped, ErrorCode::Unsupported),
            (older, ErrorCode::Unsupported),
            (elsewhere, ErrorCode::Invalid),
        ] {
            odd["observationId"] = serde_json::json!(
                ritornel_client::contract::ObservationId::from(fresh).to_string()
            );
            let refused = linked
                .call::<LinkObservation>(&send(odd, fresh.into()))
                .await
                .unwrap_err();
            assert_eq!(code(&refused), Some(refusal), "{refused}");
            assert_eq!(reason(&refused), None, "{refused}");
        }
        // Serde also reads a record as a positional array, in field order,
        // which no `recordVersion` key names: its version is still checked.
        let fields = [
            "recordVersion",
            "observationId",
            "listenerId",
            "actorSessionId",
            "playedOnServerId",
            "playerId",
            "trackId",
            "audioAssetId",
            "copyKind",
            "hardwareKind",
            "via",
            "sourceItemId",
            "sourceRevisionNumber",
            "startedAtMs",
            "zoneName",
            "startedMonoMs",
            "bootId",
            "startReason",
            "continuesObservationId",
            "startPositionMs",
            "trackDurationMs",
            "playedMs",
            "heardRanges",
            "heardRangesApproximate",
            "maxPositionMs",
            "seekCount",
            "pauseCount",
            "endPositionMs",
            "endReason",
            "endedAtMs",
            "endedMonoMs",
            "handoffMonoMs",
            "contextKind",
            "contextId",
            "shuffle",
            "outputName",
            "platform",
        ];
        let mut positional = record.clone();
        positional["observationId"] =
            serde_json::json!(ritornel_client::contract::ObservationId::from(fresh).to_string());
        let positional = |version: u64| {
            let values: Vec<_> = fields
                .iter()
                .map(|field| match (*field, positional.get(field)) {
                    ("recordVersion", _) => serde_json::json!(version),
                    ("heardRangesApproximate" | "shuffle", None) => serde_json::json!(false),
                    (_, value) => value.cloned().unwrap_or_default(),
                })
                .collect();
            serde_json::Value::Array(values)
        };
        let current = record["recordVersion"].as_u64().unwrap();
        for version in [current - 1, current + 1] {
            let refused = linked
                .call::<LinkObservation>(&send(positional(version), fresh.into()))
                .await
                .unwrap_err();
            assert_eq!(code(&refused), Some(ErrorCode::Unsupported), "{refused}");
        }
        let again = linked
            .call::<LinkObservation>(&send(record.clone(), listen_id.into()))
            .await
            .unwrap();
        assert_eq!(again.taken, ObservationTaken::Duplicate);
        // A platform a newer satellite names is read as `other`, not refused
        // as invalid: this listen, now differing from what was kept, conflicts.
        let mut future = record.clone();
        future["platform"] = serde_json::json!("future");
        let read = linked
            .call::<LinkObservation>(&send(future, listen_id.into()))
            .await
            .unwrap();
        assert_eq!(read.taken, ObservationTaken::Conflict);
        // Nor does a client of the hub report listens at all.
        let hub_client = client(&scratch, "hub", &hub).await;
        let refused = hub_client
            .call::<LinkObservation>(&send(record, listen_id.into()))
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_pings_its_hub_and_only_the_hubs_own_machine_says_when_it_stays_awake() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, _desk_client) = linked(&scratch).await;
        let token = {
            let db =
                rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
            db.query_row("SELECT secret_token FROM hub_link", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
        };
        let linked = linked_socket(&hub, &Credential::new(&token)).await;
        linked
            .hello(&HelloParams {
                presence: None,
                name: "desk".to_owned(),
                kind: ClientKind::Server,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        // Whether the hub is kept awake is the system's to grant, so only
        // the answer is looked for here; the rule has tests of its own.
        linked
            .call::<LinkPing>(&LinkPingParams {
                playing: true,
                player: None,
                audio_problem: None,
            })
            .await
            .unwrap();
        let refused = hub_client
            .call::<LinkPing>(&LinkPingParams {
                playing: true,
                player: None,
                audio_problem: None,
            })
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");

        // While active, for 30 minutes, until someone says otherwise.
        let status = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(status.awake, Awake::default());
        let settings = hub_client
            .call::<ServerSettingsCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(settings.awake.value, Awake::default());
        assert_eq!(settings.awake.set_by, SetBy::Default);
        let to = |awake| SetServerSettingsParams {
            command_id: ritornel_client::idempotency_key().unwrap().into(),
            awake: Some(awake),
        };
        let set = hub_client
            .call::<ServerSetSettings>(&to(Awake::Never))
            .await
            .unwrap();
        assert_eq!(set.settings.awake.value, Awake::Never);
        assert_eq!(set.settings.awake.set_by, SetBy::Call);
        // A satellite does not decide when its hub sleeps, nor read how
        // the hub is set.
        let refused = linked
            .call::<ServerSetSettings>(&to(Awake::Always))
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");
        let refused = linked
            .call::<ServerSettingsCall>(&NoParams {})
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");
        let refused = hub_client
            .call::<ServerSetSettings>(&to(Awake::WhileActive { minutes: 1_000_000 }))
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Invalid), "{refused}");
        let nothing = SetServerSettingsParams {
            awake: None,
            ..to(Awake::Never)
        };
        let refused = hub_client
            .call::<ServerSetSettings>(&nothing)
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Invalid), "{refused}");
        let status = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(status.awake, Awake::Never);
        assert!(!status.kept_awake);
        // A command sent again changes nothing, and its ID is not taken
        // for another.
        let once = to(Awake::Always);
        hub_client.call::<ServerSetSettings>(&once).await.unwrap();
        let other = SetServerSettingsParams {
            awake: Some(Awake::Never),
            ..once
        };
        let refused = hub_client
            .call::<ServerSetSettings>(&other)
            .await
            .unwrap_err();
        assert_eq!(
            code(&refused),
            Some(ErrorCode::IdempotencyMismatch),
            "{refused}"
        );
        let again = hub_client.call::<ServerSetSettings>(&once).await.unwrap();
        assert_eq!(again.settings.awake.value, Awake::Always);
        // Setting the default is a choice, and is kept as one.
        let set = hub_client
            .call::<ServerSetSettings>(&to(Awake::default()))
            .await
            .unwrap();
        assert_eq!(set.settings.awake.value, Awake::default());
        assert_eq!(set.settings.awake.set_by, SetBy::Call);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_answers_with_its_own_settings_and_changes_only_its_own() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, hub_client, desk, desk_client) = linked(&scratch).await;
        let desk_settings = desk_client
            .call::<ServerSettingsCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(desk_settings.name.value, desk.name());

        let set = desk_client
            .call::<ServerSetSettings>(&SetServerSettingsParams {
                command_id: key().into(),
                awake: Some(Awake::Always),
            })
            .await
            .unwrap();
        assert_eq!(set.settings.awake.value, Awake::Always);
        assert_eq!(set.settings.name.value, desk.name());
        let hub_settings = hub_client
            .call::<ServerSettingsCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(hub_settings.awake.value, Awake::default());
        assert_eq!(hub_settings.awake.set_by, SetBy::Default);

        // Kept with the satellite, across a restart.
        drop(desk_client);
        desk.stop().await.unwrap();
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        let desk_settings = desk_client
            .call::<ServerSettingsCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(desk_settings.awake.value, Awake::Always);
        assert_eq!(desk_settings.awake.set_by, SetBy::Call);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_renamed_after_its_computer_is_listed_by_its_new_name() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked(&scratch).await;
        let desk_id = desk.server_id();
        let before = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_ne!(before.satellites[0].name, "Studio PC");

        // Started again on a computer with a name, it takes that name over
        // the default.
        drop(desk_client);
        desk.stop().await.unwrap();
        let desk = Server::start_run(
            HeldDir::take(scratch.data_dir("desk")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                computer_name: Some("Studio PC".to_owned()),
                ..Run::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(desk.name(), "Studio PC");
        // Its next call to the hub says hello under that name.
        let desk_client = client(&scratch, "desk", &desk).await;
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        let after = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(after.satellites[0].name, "Studio PC");
        let registry: String =
            rusqlite::Connection::open(scratch.data_dir("hub").join("library.db"))
                .unwrap()
                .query_row(
                    "SELECT name FROM server WHERE public_uuid = ?1",
                    [desk_id.as_bytes()],
                    |row| row.get(0),
                )
                .unwrap();
        assert_eq!(registry, "Studio PC");
        // It joined before it had a session, and named itself through one.
        assert_eq!(
            revisions(&scratch, "link.register"),
            [(None, None), by_satellite(&scratch)]
        );
        drop(hub);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_takes_its_computers_name_and_keeps_one_chosen() {
    bounded(async {
        let scratch = Scratch::new();
        let named = |name: &str| Run {
            computer_name: Some(name.to_owned()),
            ..Run::default()
        };
        let start_named = async |name: &str| {
            Server::start_run(
                HeldDir::take(scratch.data_dir("desk")).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                named(name),
            )
            .await
            .unwrap()
        };
        let desk = start_named("Studio Mac").await;
        assert_eq!(desk.name(), "Studio Mac");
        desk.stop().await.unwrap();
        // The computer renamed later does not rename a server that already
        // has a name of its own.
        let desk = start_named("Other Name").await;
        assert_eq!(desk.name(), "Studio Mac");
        desk.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_setting_wins_over_the_computers_name_and_the_stored_one() {
    bounded(async {
        let scratch = Scratch::new();
        let start = async |dir: &str, computer: Option<&str>, setting: Option<&str>| {
            let run = Run {
                computer_name: computer.map(str::to_owned),
                name: setting.map(str::to_owned),
                ..Run::default()
            };
            let server = Server::start_run(
                HeldDir::take(scratch.data_dir(dir)).unwrap(),
                Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                Bounds::default(),
                run,
            )
            .await
            .unwrap();
            let name = server.name();
            server.stop().await.unwrap();
            name
        };
        // On a first start the setting wins over the computer's name.
        let porch = Some("Porch Speakers");
        assert_eq!(
            start("porch", Some("pi-zero"), porch).await,
            "Porch Speakers"
        );
        // Left out later, the name it gave stands.
        assert_eq!(
            start("porch", Some("pi-zero"), None).await,
            "Porch Speakers"
        );
        // Given again, it replaces a name the computer gave.
        assert_eq!(start("desk", Some("Studio Mac"), None).await, "Studio Mac");
        assert_eq!(
            start("desk", Some("Studio Mac"), porch).await,
            "Porch Speakers"
        );
        // A computer with no name leaves the default until it has one.
        assert_eq!(start("attic", None, None).await, "Ritornel server");
        assert_eq!(start("attic", Some("Attic Box"), None).await, "Attic Box");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellites_clients_hear_when_the_hub_goes_and_comes_back() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, mut desk_client) = linked(&scratch).await;
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        desk_client.subscribe(&[Topic::Servers]).await.unwrap();
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        // Nothing is asked of the hub: the satellite finds out by itself,
        // and says so on its own status.
        loop {
            if let Event::Servers(_) = desk_client.next_event().await.unwrap().unwrap()
                && desk_client
                    .call::<ServerStatus>(&NoParams {})
                    .await
                    .unwrap()
                    .hub
                    .unwrap()
                    .answers
                    == Some(false)
            {
                break;
            }
        }
        let _hub = restart_hub(&scratch, port).await;
        loop {
            if let Event::Servers(_) = desk_client.next_event().await.unwrap().unwrap()
                && desk_client
                    .call::<ServerStatus>(&NoParams {})
                    .await
                    .unwrap()
                    .hub
                    .unwrap()
                    .answers
                    == Some(true)
            {
                break;
            }
        }
    })
    .await;
}

/// A relay between a satellite and its hub that can hold back what the
/// hub sends while it still passes on what the satellite sends, as a hub
/// does that has stopped answering without closing its connections.
struct Relay {
    address: std::net::SocketAddr,
    holding: Arc<std::sync::atomic::AtomicBool>,
    /// What, once the hub has sent it and it has been passed on, holds back
    /// what follows on every connection.
    holds_after: Arc<std::sync::Mutex<Option<&'static [u8]>>>,
    /// Everything the hub has sent through it, a connection each.
    heard: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    /// Everything the satellite has sent through it, a connection each.
    asked: Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    /// Whether the ranges the satellite asks for are kept from the hub, which
    /// then answers as one of an older build does.
    hides_ranges: Arc<std::sync::atomic::AtomicBool>,
}

impl Relay {
    /// A relay to `hub`, whose data directory is `name`'s in `scratch`. It
    /// answers a satellite with the hub's own key, so the satellite takes
    /// it for the hub, and reaches the hub over TLS itself: what passes is
    /// plain to it.
    async fn to(scratch: &Scratch, name: &str, hub: &Server) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let seed: [u8; 32] = rusqlite::Connection::open(scratch.data_dir(name).join("server.db"))
            .unwrap()
            .query_row(
                "SELECT secret_signing_key FROM server_identity",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let acceptor = ritornel_server::test_support::hub_tls(seed).unwrap();
        let endpoint = hub.endpoint();
        let key = hex::decode_array::<32>(&hub.public_key()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let holding = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = Arc::clone(&holding);
        let holds_after = Arc::new(std::sync::Mutex::new(None::<&'static [u8]>));
        let holding_after = Arc::clone(&holds_after);
        let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hearing = Arc::clone(&heard);
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let asking = Arc::clone(&asked);
        let hides_ranges = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hiding = Arc::clone(&hides_ranges);
        tokio::spawn(async move {
            while let Ok((satellite, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                let held = Arc::clone(&held);
                let holding_after = Arc::clone(&holding_after);
                let hearing = Arc::clone(&hearing);
                let asking = Arc::clone(&asking);
                let hiding = Arc::clone(&hiding);
                tokio::spawn(async move {
                    let Ok(satellite) = acceptor.accept(satellite).await else {
                        return;
                    };
                    let Ok(hub) = ritornel_server::test_support::dial_hub(endpoint, key).await
                    else {
                        return;
                    };
                    let (mut from_satellite, mut to_satellite) = tokio::io::split(satellite);
                    let (mut from_hub, mut to_hub) = tokio::io::split(hub);
                    let connection = {
                        let mut asked = asking.lock().unwrap();
                        asked.push(Vec::new());
                        asked.len() - 1
                    };
                    let heard_connection = {
                        let mut heard = hearing.lock().unwrap();
                        heard.push(Vec::new());
                        heard.len() - 1
                    };
                    tokio::spawn(async move {
                        let mut chunk = vec![0; 16 * 1024];
                        while let Ok(read @ 1..) = from_satellite.read(&mut chunk).await {
                            asking.lock().unwrap()[connection].extend_from_slice(&chunk[..read]);
                            if hiding.load(Ordering::SeqCst) {
                                let range = b"\r\nrange: ";
                                let sent = &mut chunk[..read];
                                if let Some(at) =
                                    sent.windows(range.len()).position(|seen| seen == range)
                                {
                                    sent[at..at + range.len()].copy_from_slice(b"\r\nother: ");
                                }
                            }
                            if to_hub.write_all(&chunk[..read]).await.is_err()
                                || to_hub.flush().await.is_err()
                            {
                                break;
                            }
                        }
                        let _ = to_hub.shutdown().await;
                    });
                    let mut chunk = vec![0; 16 * 1024];
                    while let Ok(read @ 1..) = from_hub.read(&mut chunk).await {
                        while held.load(Ordering::SeqCst) {
                            // sleep: the relay holds what the hub sends for as
                            // long as the test says.
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        hearing.lock().unwrap()[heard_connection].extend_from_slice(&chunk[..read]);
                        {
                            let mut after = holding_after.lock().unwrap();
                            if after.is_some_and(|after| {
                                chunk[..read].windows(after.len()).any(|seen| seen == after)
                            }) {
                                *after = None;
                                held.store(true, Ordering::SeqCst);
                            }
                        }
                        if to_satellite.write_all(&chunk[..read]).await.is_err()
                            || to_satellite.flush().await.is_err()
                        {
                            break;
                        }
                    }
                    let _ = to_satellite.shutdown().await;
                });
            }
        });
        Self {
            address,
            holding,
            holds_after,
            heard,
            asked,
            hides_ranges,
        }
    }

    /// How many requests for `route` each connection the satellite made
    /// through it carried, of those that carried any.
    fn requests(&self, route: &str) -> Vec<usize> {
        let asks = format!("GET {route}/").into_bytes();
        let asked = self.asked.lock().unwrap();
        asked
            .iter()
            .map(|sent| {
                sent.windows(asks.len())
                    .filter(|seen| *seen == asks)
                    .count()
            })
            .filter(|requests| *requests > 0)
            .collect()
    }

    /// How many times `needle` has appeared in bytes from the hub, counted
    /// per connection so concurrent connections do not split a match.
    fn heard_count(&self, needle: &[u8]) -> usize {
        assert!(!needle.is_empty());
        let heard = self.heard.lock().unwrap();
        heard
            .iter()
            .map(|bytes| {
                bytes
                    .windows(needle.len())
                    .filter(|seen| *seen == needle)
                    .count()
            })
            .sum()
    }

    /// How many of the hub's library events have come through it.
    fn library_events(&self) -> usize {
        self.heard_count(br#""topic":"library""#)
    }

    fn hold(&self, holding: bool) {
        self.holding.store(holding, Ordering::SeqCst);
    }
}

/// A satellite whose hub stops answering stops within the time its stop
/// gives the hub, however long a call would wait, and the listens whose
/// answers it never had are each taken once, from the next run.
#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_stops_in_time_while_its_hub_does_not_answer_and_its_listens_arrive_once() {
    bounded(async {
        let scratch = Scratch::new();
        let hub = start(&scratch, "hub").await;
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan(&scratch, &mut hub_client).await;
        let relay = Relay::to(&scratch, "hub", &hub).await;
        let grace = Duration::from_secs(1);
        // In real time: a track lasts half a second.
        let desk = Server::start_run(
            HeldDir::take(scratch.data_dir("desk")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            // A call to the hub waits a minute here, so that a stop that
            // waited for one would be plain to see.
            Bounds {
                stop_grace: grace,
                hub_call_wait: Duration::from_secs(60),
                ..Bounds::default()
            },
            Run {
                playback: PlaybackRun {
                    output: Some(Output::Null { speed: 1 }),
                    ..PlaybackRun::default()
                },
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let mut desk_client = client(&scratch, "desk", &desk).await;
        let link = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![relay.address.to_string()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        join(&desk_client, link.expose()).await.unwrap();
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );

        // The hub stops answering while the first of two plays of a song
        // goes on. The second is ready by then, and the first's listen is
        // sent after.
        desk_client.subscribe(&[Topic::Playback]).await.unwrap();
        desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![ids[0], ids[0]],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        let mut held = false;
        loop {
            if let Event::Playback(event) = desk_client.next_event().await.unwrap().unwrap() {
                if event.state.status == PlaybackStatus::Playing && !held {
                    relay.hold(true);
                    held = true;
                }
                if held && event.state.status == PlaybackStatus::Stopped {
                    break;
                }
            }
        }
        // The hub has taken a listen whose answer is held back: one it has
        // that the satellite still waits to hear of. On a slow machine the
        // first may have been answered before the hold, but not the second.
        let id = desk.server_id();
        while at_hub(&scratch, id).len() + waiting(&scratch) <= 2 {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // A call waits on the hub for a minute; the stop gives it one
        // second, and spends that at most twice. A stop that waited for the
        // call would take the minute.
        drop(desk_client);
        let stopping = std::time::Instant::now();
        desk.stop().await.unwrap();
        let took = stopping.elapsed();
        assert!(took < Duration::from_secs(30), "{took:?}");
        assert!(waiting(&scratch) >= 1);

        // The hub answers again, and the next run sends what waits again:
        // each listen is taken once.
        relay.hold(false);
        let _desk = start_playing_with(&scratch, "desk", 100, None).await;
        delivered(&scratch).await;
        assert_eq!(at_hub(&scratch, id).len(), 2);
        assert_eq!(staged(&scratch), 0);
    })
    .await;
}

/// Rates the first song at the hub, as any client of the hub may.
async fn rate(hub_client: &Client, rating: u32) {
    let song = hub_client.call::<TracksList>(&songs()).await.unwrap().items[0].clone();
    hub_client
        .call::<LibrarySetRating>(&RatingSetParams {
            command_id: key().into(),
            recording_id: song.recording_id,
            rating: Some(rating),
        })
        .await
        .unwrap();
}

/// Waits for a `servers` event after which the satellite says its hub
/// answers, or does not.
async fn hub_answers(desk_client: &mut Client, answers: bool) {
    loop {
        if let Event::Servers(_) = desk_client.next_event().await.unwrap().unwrap()
            && desk_client
                .call::<ServerStatus>(&NoParams {})
                .await
                .unwrap()
                .hub
                .unwrap()
                .answers
                == Some(answers)
        {
            return;
        }
    }
}

/// A client that only listens hears the hub's events again once the hub
/// is back from a restart, on the same session and without a call to the
/// hub in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_satellites_client_hears_the_hubs_events_again_after_the_hub_restarts() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, mut desk_client) = linked(&scratch).await;
        desk_client
            .subscribe(&[Topic::Library, Topic::Servers])
            .await
            .unwrap();
        rate(&hub_client, 60).await;
        loop {
            if let Event::Library(_) = desk_client.next_event().await.unwrap().unwrap() {
                break;
            }
        }

        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        hub_answers(&mut desk_client, false).await;
        let hub = restart_hub(&scratch, port).await;
        let hub_client = client(&scratch, "hub", &hub).await;
        hub_answers(&mut desk_client, true).await;

        rate(&hub_client, 80).await;
        loop {
            if let Event::Library(_) = desk_client.next_event().await.unwrap().unwrap() {
                break;
            }
        }
    })
    .await;
}

/// A client that subscribes while the hub is away hears the hub's events
/// once it is back, without a call to the hub in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_satellites_client_that_subscribes_while_the_hub_is_away_hears_it_when_back() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, mut desk_client) = linked(&scratch).await;
        desk_client.subscribe(&[Topic::Servers]).await.unwrap();
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        hub_answers(&mut desk_client, false).await;

        desk_client.subscribe(&[Topic::Library]).await.unwrap();
        let hub = restart_hub(&scratch, port).await;
        let hub_client = client(&scratch, "hub", &hub).await;
        hub_answers(&mut desk_client, true).await;

        rate(&hub_client, 80).await;
        loop {
            if let Event::Library(_) = desk_client.next_event().await.unwrap().unwrap() {
                break;
            }
        }
    })
    .await;
}

/// A client that unsubscribes from the library's events is no longer sent
/// them by the hub, not only no longer handed them by the satellite.
#[tokio::test(flavor = "multi_thread")]
async fn a_satellites_client_that_unsubscribes_is_unsubscribed_at_the_hub() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut hub_client, _desk, desk_client) = two(&scratch).await;
        scan(&scratch, &mut hub_client).await;
        let relay = Relay::to(&scratch, "hub", &hub).await;
        let link = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![relay.address.to_string()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        join(&desk_client, link.expose()).await.unwrap();
        let mut desk_client = desk_client;
        desk_client.subscribe(&[Topic::Library]).await.unwrap();
        rate(&hub_client, 60).await;
        loop {
            if let Event::Library(_) = desk_client.next_event().await.unwrap().unwrap() {
                break;
            }
        }
        let before = relay.library_events();
        assert!(before >= 1);

        desk_client.unsubscribe(&[Topic::Library]).await.unwrap();
        rate(&hub_client, 80).await;
        // The hub answers a session's calls on its connection after the
        // events it queued for it before: once this is answered, an event
        // the hub sent for the change has come through the relay.
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(relay.library_events(), before);
    })
    .await;
}

#[cfg(feature = "transcode")]
#[tokio::test(flavor = "multi_thread")]
async fn cache_routes_require_a_link_and_serve_the_exact_pinned_bytes() {
    use ritornel_playback::FileFacts;
    use ritornel_transcode::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let link: String = rusqlite::Connection::open(scratch.data_dir("desk").join("server.db"))
            .unwrap()
            .query_row("SELECT secret_token FROM hub_link", [], |r| r.get(0))
            .unwrap();
        let local = std::fs::read_to_string(scratch.data_dir("hub").join("credential")).unwrap();
        let endpoint = hub.endpoint();
        let fetch = async |method: &str,
                           path: &str,
                           token: Option<&str>,
                           range: Option<&str>,
                           validator: Option<&str>| {
            let mut req =
                format!("{method} {path} HTTP/1.1\r\nHost: {endpoint}\r\nConnection: close\r\n");
            if let Some(token) = token {
                req.push_str(&format!("Authorization: Bearer {token}\r\n"));
            }
            if let Some(range) = range {
                req.push_str(&format!("Range: {range}\r\n"));
            }
            if let Some(tag) = validator {
                req.push_str(&format!("If-Range: {tag}\r\n"));
            }
            req.push_str("\r\n");
            let mut conn = tls(&hub).await;
            conn.write_all(req.as_bytes()).await.unwrap();
            let mut bytes = Vec::new();
            conn.read_to_end(&mut bytes).await.unwrap();
            let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let headers = std::str::from_utf8(&bytes[..end])
                .unwrap()
                .to_ascii_lowercase();
            let status = headers
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse::<u16>()
                .unwrap();
            (status, headers, bytes[end + 4..].to_vec())
        };

        // Seed the cache with the production pool, independent of PATH.
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/a.flac");
        let master = Master {
            asset: AudioAsset {
                scheme: 1,
                hash: [42; 32].into(),
            },
            facts: FileFacts::of(&path.metadata().unwrap()),
            path,
            gain: Some(GainTags::default()),
        };
        let jobs = ritornel_engine::ServerStore::open_in_memory(
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        let cancel = jobs.job_cancel(1, Arc::default()).unwrap();
        let item = |target| EncodeItem {
            master: master.clone(),
            encoding: Encoding {
                backend: Arc::new(FakeEncoder),
                id: FakeEncoder.probe().unwrap().unwrap(),
                profile: Profile {
                    target,
                    dsp: Dsp::default(),
                },
            },
        };
        let items = vec![item(Target::Mp3 { mode: Mp3::V2 }), item(Target::Flac {})];
        let mut batch = Vec::new();
        hub.transcode_pool()
            .encode_batch(items, &cancel, |_, result| batch.push(result.unwrap()))
            .await
            .unwrap();
        for encoded in &batch {
            let entry = encoded.entry();
            let mime = match entry.codec() {
                Codec::Mp3 => "audio/mpeg",
                Codec::Opus => "audio/ogg",
                Codec::Flac => "audio/flac",
            };
            let path = format!("/v1/cache/derivative/{}", entry.key());
            let content = std::fs::read(entry.path()).unwrap();
            let size = content.len();
            assert_eq!(fetch("GET", &path, None, None, None).await.0, 401);
            assert_eq!(
                fetch("GET", &path, Some(local.trim()), None, None).await.0,
                403
            );
            for method in ["GET", "HEAD"] {
                let (status, headers, body) = fetch(method, &path, Some(&link), None, None).await;
                assert_eq!(status, 200);
                assert!(
                    headers
                        .lines()
                        .any(|l| l == format!("content-length: {size}"))
                );
                assert!(headers.contains(&format!("content-type: {mime}")));
                assert!(headers.contains(&format!("etag: \"{}\"", entry.file_hash)));
                assert_eq!(
                    body.as_slice(),
                    if method == "GET" {
                        content.as_slice()
                    } else {
                        &[]
                    }
                );
            }
            for (range, start, end) in [
                ("bytes=1-8", 1, 8),
                ("bytes=9-", 9, size - 1),
                ("bytes=-5", size - 5, size - 1),
            ] {
                let (status, headers, body) =
                    fetch("GET", &path, Some(&link), Some(range), None).await;
                assert_eq!(status, 206);
                assert!(headers.contains(&format!("content-range: bytes {start}-{end}/{size}")));
                assert!(
                    headers
                        .lines()
                        .any(|l| l == format!("content-length: {}", end - start + 1))
                );
                assert_eq!(body, content[start..=end]);
            }
            let etag = format!("\"{}\"", entry.file_hash);
            for (validator, status, bytes) in [
                (etag.as_str(), 206, &content[..2]),
                ("\"stale\"", 200, content.as_slice()),
            ] {
                let got = fetch(
                    "GET",
                    &path,
                    Some(&link),
                    Some("bytes=0-1"),
                    Some(validator),
                )
                .await;
                assert_eq!((got.0, got.2.as_slice()), (status, bytes));
            }
            let (status, headers, _) =
                fetch("GET", &path, Some(&link), Some("bytes=4-2"), None).await;
            assert_eq!(status, 416);
            assert!(headers.contains(&format!("content-range: bytes */{size}")));
            for bad in ["abc", "%2E%2E%2Fsecret", &"g".repeat(64)] {
                let path = format!("/v1/cache/derivative/{bad}");
                assert_eq!(fetch("GET", &path, Some(&link), None, None).await.0, 400);
            }
            let missing = format!("/v1/cache/derivative/{}", "0".repeat(64));
            assert_eq!(fetch("GET", &missing, Some(&link), None, None).await.0, 404);
            // A tagged copy is never served from the cache.
            let tagged = format!("/v1/cache/packaged/{}", entry.key());
            assert_eq!(fetch("GET", &tagged, Some(&link), None, None).await.0, 404);
        }
        drop(batch);
        drop((hub_client, desk_client));
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[cfg(feature = "transcode")]
#[tokio::test(flavor = "multi_thread")]
async fn a_streaming_download_survives_prune_and_releases_its_pin_at_shutdown() {
    use ritornel_client::contract::methods::TranscodeRun;
    use ritornel_client::contract::transcode::{TranscodePruneParams, TranscodeRunParams};
    use ritornel_transcode::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        join(&desk_client, &invite(&hub, &hub_client).await).await.unwrap();
        let link: String = rusqlite::Connection::open(scratch.data_dir("desk").join("server.db"))
            .unwrap().query_row("SELECT secret_token FROM hub_link", [], |r| r.get(0)).unwrap();
        drop((hub_client, desk_client));
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();

        // Publish a synthetic file larger than the socket buffers while the hub is offline.
        let root = scratch.data_dir("hub");
        let store = ritornel_engine::ServerStore::open(&root.join("server.db"), Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let cache =
            TranscodeCache::open(&store, &root.join("cache"), TranscodeCache::DEFAULT_BUDGET)
                .unwrap();
        let pin = Pin { id: key(), owner: PinOwner::SyncBatch };
        let entry = cache.derivative(&store, Derivative {
            asset:AudioAsset { scheme:1, hash:[81;32].into() },
            encoder: &FakeEncoder.probe().unwrap().unwrap(),
            profile:Profile { target:Target::Mp3 {mode:Mp3::V2}, dsp:Default::default() },
            gain_tags: Default::default()
        }, pin, |path,_| std::fs::File::create(path)?.set_len(64 << 20)).unwrap();
        cache.release(&store, pin.id).unwrap();
        store.close().unwrap();

        let hub = start(&scratch,"hub").await;
        let mut c = client(&scratch,"hub",&hub).await;
        let ep = hub.endpoint();
        let mut socket = tls(&hub).await;
        socket.write_all(format!("GET /v1/cache/derivative/{} HTTP/1.1\r\nHost: {ep}\r\nAuthorization: Bearer {link}\r\n\r\n",entry.key()).as_bytes()).await.unwrap();
        let mut download = BufReader::new(socket);
        let mut first = String::new();
        download.read_line(&mut first).await.unwrap();
        assert!(first.contains("200 OK"), "{first}");
        c.subscribe(&[Topic::Jobs]).await.unwrap();
        let prune = TranscodeRunParams::Prune(TranscodePruneParams { command_id: key().into() });
        let job = c.call::<TranscodeRun>(&prune).await.unwrap().job;
        loop {
            if let Event::Jobs(event) = c.next_event().await.unwrap().unwrap()
                && event.job.job_id == job.job_id && event.job.state.ended() {
                assert_eq!(event.job.state, ritornel_client::contract::JobState::Succeeded);
                break;
            }
        }
        assert!(entry.path().exists());
        drop(c);
        hub.stop().await.unwrap(); // The client still holds its end of the transfer.
        assert!(!root.join("server.db-wal").exists());
        let db = rusqlite::Connection::open(root.join("server.db")).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM transcode_entry WHERE present = 1",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
            1
        );
    }).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn players_are_listed_from_either_server_and_the_local_player_stays_available_offline() {
    use ritornel_client::contract::methods::PlayersListCall;
    bounded(async {
        let scratch = Scratch::new();
        let hub = start_playing_with(&scratch, "hub", 1, None).await;
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let mut desk_client = client(&scratch, "desk", &desk).await;
        assert!(
            ritornel_client::descriptor(hub.endpoint())
                .await
                .unwrap()
                .has(capability::PLAYERS)
        );
        assert!(
            !ritornel_client::descriptor(desk.endpoint())
                .await
                .unwrap()
                .has(capability::PLAYERS)
        );
        hub_client.subscribe(&[Topic::Players]).await.unwrap();
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        assert!(matches!(
            hub_client.next_event().await.unwrap().unwrap(),
            Event::Players
        ));
        let list = hub_client
            .call::<PlayersListCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(list.players.len(), 2);
        for p in &list.players {
            assert!(p.reachable);
            assert_eq!(p.is_local, p.server_id == hub.server_id().into());
            assert_eq!(p.kind, PlayerKind::Server);
            assert_eq!(
                (p.fixed_volume, p.external_source.as_deref()),
                (false, None)
            );
            assert_eq!(p.status, Some(PlaybackStatus::Stopped));
            assert!(p.output.is_none());
        }
        assert!(
            ritornel_client::descriptor(desk.endpoint())
                .await
                .unwrap()
                .has(capability::PLAYERS)
        );
        let from_desk = desk_client
            .call::<PlayersListCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(from_desk.players.len(), 2);
        for p in from_desk.players {
            let from_hub = list
                .players
                .iter()
                .find(|q| q.player_id == p.player_id)
                .unwrap();
            assert_eq!(p.is_local, p.server_id == desk.server_id().into());
            assert_eq!(p.kind, PlayerKind::Server);
            assert_eq!(p.since_at_ms, from_hub.since_at_ms);
        }
        desk_client.subscribe(&[Topic::Players]).await.unwrap();
        hub.rename("Hall speakers").unwrap();
        loop {
            assert!(matches!(
                desk_client.next_event().await.unwrap().unwrap(),
                Event::Players
            ));
            let rows = desk_client
                .call::<PlayersListCall>(&NoParams {})
                .await
                .unwrap();
            if rows
                .players
                .iter()
                .any(|p| p.server_id == hub.server_id().into() && p.name == "Hall speakers")
            {
                break;
            }
        }
        desk.rename("Desk speakers").unwrap();
        loop {
            assert!(matches!(
                hub_client.next_event().await.unwrap().unwrap(),
                Event::Players
            ));
            let rows = hub_client
                .call::<PlayersListCall>(&NoParams {})
                .await
                .unwrap();
            let row = rows
                .players
                .iter()
                .find(|p| p.server_id == desk.server_id().into())
                .unwrap();
            let before = list
                .players
                .iter()
                .find(|p| p.server_id == desk.server_id().into())
                .unwrap();
            assert!(row.reachable);
            assert_eq!(row.since_at_ms, before.since_at_ms);
            if row.name == "Desk speakers" {
                break;
            }
        }
        let port = hub.endpoint().port();
        hub.stop().await.unwrap();
        let offline = desk_client
            .call::<PlayersListCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(offline.players.len(), 1);
        assert_eq!(offline.players[0].server_id, desk.server_id().into());
        assert!(offline.players[0].is_local && offline.players[0].reachable);
        assert_eq!(offline.players[0].kind, PlayerKind::Server);
        desk.stop().await.unwrap();
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        assert!(
            ritornel_client::descriptor(desk.endpoint())
                .await
                .unwrap()
                .has(capability::PLAYERS)
        );
        let hub = restart_hub(&scratch, port).await;
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client.subscribe(&[Topic::Players]).await.unwrap();
        loop {
            let rows = hub_client
                .call::<PlayersListCall>(&NoParams {})
                .await
                .unwrap();
            let peer = rows
                .players
                .iter()
                .find(|p| p.player_id == offline.players[0].player_id)
                .expect("the hub remembers its player across restart");
            if peer.reachable {
                break;
            }
            assert!(matches!(
                hub_client.next_event().await.unwrap().unwrap(),
                Event::Players
            ));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hub_reports_what_plays_on_the_satellite_and_its_open_output() {
    use ritornel_client::contract::methods::PlayersListCall;
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, mut hub_client, desk, desk_client) = linked_player_at(&scratch, 1).await;
        let song = desk_client
            .call::<TracksList>(&songs())
            .await
            .unwrap()
            .items[0]
            .clone();
        let title = song.title.unwrap();
        hub_client.subscribe(&[Topic::Players]).await.unwrap();
        // The same track keeps playing while the hub receives its state.
        desk_client
            .call_raw(
                "playback.set",
                serde_json::json!({"commandId":CommandId::from(key()),"repeat":"one"}),
            )
            .await
            .unwrap();
        desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![song.track_id],
                },
                start: None,
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        loop {
            assert!(matches!(
                hub_client.next_event().await.unwrap().unwrap(),
                Event::Players
            ));
            let list = hub_client
                .call::<PlayersListCall>(&NoParams {})
                .await
                .unwrap();
            if let Some(player) = list.players.iter().find(|p| {
                p.server_id == desk.server_id().into() && p.status == Some(PlaybackStatus::Playing)
            }) {
                assert_eq!(player.title.as_ref(), Some(&title));
                assert_eq!(player.output.as_ref().unwrap().name, "null");
                break;
            }
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limited_controller_routes_to_a_linked_player_and_replays_its_receipt() {
    use ritornel_contract::{TokenRole, methods::PlayersListCall};
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut observer, desk, desk_client) = linked_player_at(&scratch, 1).await;
        let id = desk.server_id();
        observer.subscribe(&[Topic::Players]).await.unwrap();
        loop {
            let list = observer
                .call::<PlayersListCall>(&NoParams {})
                .await
                .unwrap();
            if list
                .players
                .iter()
                .any(|p| p.player_id == id.into() && p.reachable)
            {
                break;
            }
            observer.next_event().await.unwrap().unwrap();
        }
        let (tx, rx) = hub.connect_in_memory(TokenRole::Guest);
        let limited = Client::over_memory(tx, rx);
        limited
            .hello(&HelloParams {
                name: "controller".into(),
                kind: ClientKind::Cli,
                version: "1".into(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
                presence: None,
            })
            .await
            .unwrap();

        let songs = limited.call::<TracksList>(&songs()).await.unwrap();
        let song = songs.items[0].clone();
        let source = PlaySource::Tracks {
            track_ids: vec![song.track_id],
        };
        let request = json!({
            "type":"add",
            "commandId":CommandId::from(key()),
            "source":source,
            "place":{"type":"end"},
        });
        let mut routed = request.clone();
        routed["playerId"] = json!(PlayerId::from(id));
        let receipt = limited
            .call_raw("queue.edit", routed.clone())
            .await
            .unwrap();
        assert_eq!(receipt["commandId"], request["commandId"]);
        assert_eq!(
            limited
                .call_raw("queue.edit", routed.clone())
                .await
                .unwrap(),
            receipt
        );
        assert_eq!(
            observer.call_raw("queue.edit", routed).await.unwrap(),
            receipt
        );

        // A second satellite's controller goes up to the hub and down to the
        // player, which must read the track's title back from the hub.
        let other = start(&scratch, "other").await;
        let other_client = client(&scratch, "other", &other).await;
        join(
            &other_client,
            &invite_with_role(&hub, &observer, Some(TokenRole::Personal)).await,
        )
        .await
        .unwrap();
        let window = other_client
            .call_raw("queue.window", json!({"playerId":PlayerId::from(id)}))
            .await
            .unwrap();
        assert_eq!(window["total"], 1);
        assert_eq!(window["entries"][0]["track"]["title"], song.title.unwrap());
        assert_eq!(
            window,
            desk_client
                .call_raw("queue.window", json!({}))
                .await
                .unwrap()
        );
        let state = limited
            .call_raw("playback.get", json!({"playerId":PlayerId::from(id)}))
            .await
            .unwrap();
        assert_eq!(state["queueLength"], 1);

        for target in [hub.server_id(), other.server_id(), key()] {
            let Err(ritornel_client::Error::Call(error)) = limited
                .call_raw("playback.get", json!({"playerId":PlayerId::from(target)}))
                .await
            else {
                panic!("expected a no_player error");
            };
            assert_eq!(error.kind(), ErrorCode::Unsupported);
            assert_eq!(error.data.details["reason"], "no_player");
        }
        desk.stop().await.unwrap();
        let away = loop {
            let list = observer
                .call::<PlayersListCall>(&NoParams {})
                .await
                .unwrap();
            if let Some(p) = list
                .players
                .into_iter()
                .find(|p| p.player_id == id.into() && !p.reachable)
            {
                break p;
            }
            observer.next_event().await.unwrap().unwrap();
        };
        let Err(ritornel_client::Error::Call(error)) = other_client
            .call_raw("playback.get", json!({"playerId":PlayerId::from(id)}))
            .await
        else {
            panic!("expected a player_unreachable error");
        };
        assert_eq!(error.kind(), ErrorCode::Unavailable);
        assert_eq!(error.data.details["reason"], "player_unreachable");
        assert_eq!(error.data.details["name"], away.name);
        assert_eq!(error.data.details["sinceAtMs"], away.since_at_ms);
    })
    .await;
}

/// Add reachable song rows to the scratch catalog without generating thousands of audio files.
fn add_view_rows(scratch: &Scratch, count: u64) {
    let mut db = rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
    let tx = db.transaction().unwrap();
    tx.execute(
        "CREATE TEMP TABLE added AS
         WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1)
         SELECT n + max((SELECT max(id) FROM source_item), (SELECT max(id) FROM entity)) AS id
         FROM seq",
        [i64::try_from(count).unwrap()],
    )
    .unwrap();
    tx.execute_batch(
        "INSERT INTO entity(id, kind, public_uuid, rev)
           SELECT id, 'track', randomblob(16), 1 FROM added;
         INSERT INTO track
           (id, public_uuid, recording_id, display_title, listed, filed_title, rev)
           SELECT e.id, e.public_uuid, (SELECT min(id) FROM recording),
                  'A fixture ' || e.id, 1, 'a fixture ' || e.id, 1
           FROM entity e JOIN added a ON a.id = e.id;
         INSERT INTO source_item
           (id, public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
           SELECT id, randomblob(16), (SELECT min(source_id) FROM source_item),
                  'file', 'row-' || id, 1, 1 FROM added;
         INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
           SELECT id, (SELECT min(id) FROM recording), id, 'new', 1 FROM added;",
    )
    .unwrap();
    tx.commit().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_query_over_twenty_thousand_rows_is_refused_before_loading_the_player() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (_hub, mut controller, desk, local) = linked_player_at(&scratch, 1).await;
        wait_for_player(&mut controller, desk.server_id()).await;
        let original = controller.call::<TracksList>(&songs()).await.unwrap();
        add_view_rows(&scratch, 20_001 - original.total);
        let after = controller.call::<TracksList>(&songs()).await.unwrap();
        assert_eq!(after.total, 20_001);
        let error = controller
            .call_raw(
                "queue.edit",
                json!({
                    "type": "add",
                    "playerId": PlayerId::from(desk.server_id()),
                    "commandId": CommandId::from(key()),
                    "source": {"type": "query", "collection": "tracks"},
                    "place": {"type": "end"}
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&error), Some(ErrorCode::Invalid));
        assert!(error.to_string().contains("20000"));
        assert_eq!(
            local
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap()
                .queue_length,
            0
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn routed_queries_keep_their_order_context_and_receipt_after_changes() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut controller, desk, local) = linked_player_at(&scratch, 1).await;
        let target = desk.server_id();
        wait_for_player(&mut controller, target).await;
        add_view_rows(&scratch, 2);
        let listed = controller.call::<TracksList>(&songs()).await.unwrap();
        let mut tracks = song_ids(&listed.items);
        let fixtures: Vec<_> = listed
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, song)| {
                song.title
                    .as_deref()?
                    .starts_with("A fixture")
                    .then_some((index, song.track_id))
            })
            .collect();
        let [(gone, first), (_, second)] = fixtures[..] else {
            panic!("expected two added rows")
        };
        let start = tracks.len() - 1;
        assert!(gone < start);
        let retire = |id: ritornel_contract::Id| {
            let db =
                rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
            // The fixture uses the appearance's row key for its source item.
            let changed = db
                .execute(
                    "UPDATE source_item SET retired_at_ms = 1
                 WHERE id = (SELECT id FROM track WHERE public_uuid = ?1)",
                    [id.as_bytes()],
                )
                .unwrap();
            assert_eq!(changed, 1);
            db.execute(
                "UPDATE track SET listed = 0, filed_title = NULL WHERE public_uuid = ?1",
                [id.as_bytes()],
            )
            .unwrap();
        };
        retire(first.into());
        tracks.remove(gone);
        let source = json!({"type": "query", "collection": "tracks"});
        let with_gone_start = json!({
            "type": "query",
            "collection": "tracks",
            "startTrackId": first,
        });
        let refused = controller
            .call_raw(
                "playback.play",
                json!({
                    "playerId": PlayerId::from(target),
                    "commandId": CommandId::from(key()),
                    "source": with_gone_start,
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::NotFound));
        let play = json!({
            "playerId": PlayerId::from(target),
            "commandId": CommandId::from(key()),
            "source": source,
            "start": start - 1,
        });
        let add = json!({
            "type": "add",
            "playerId": PlayerId::from(target),
            "commandId": CommandId::from(key()),
            "source": source,
            "place": {"type": "end"},
            "context": {"type": "artist", "artistId": ArtistId::from(key())}
        });
        let played = controller
            .call_raw("playback.play", play.clone())
            .await
            .unwrap();
        let window = local
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        assert_eq!(played["entryId"], json!(window.entries[start - 1].entry_id));
        assert_eq!(
            window
                .entries
                .iter()
                .map(|e| e.track.track_id)
                .collect::<Vec<_>>(),
            tracks
        );
        let added = controller
            .call_raw("queue.edit", add.clone())
            .await
            .unwrap();
        // Retiring another track does not change already-accepted command receipts.
        retire(second.into());
        assert_eq!(
            controller
                .call_raw("queue.edit", add.clone())
                .await
                .unwrap(),
            added
        );
        assert_eq!(
            controller
                .call_raw("playback.play", play.clone())
                .await
                .unwrap(),
            played
        );
        let contexts = {
            let db =
                rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
            db.prepare("SELECT context_kind, context_uuid FROM queue_entry ORDER BY position")
                .unwrap()
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<[u8; 16]>>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(contexts.len(), tracks.len() * 2);
        assert!(
            contexts[..tracks.len()]
                .iter()
                .all(|(kind, id)| kind == "query" && id.is_none())
        );
        let reference: ritornel_contract::Id =
            serde_json::from_value::<ArtistId>(add["context"]["artistId"].clone())
                .unwrap()
                .into();
        assert!(
            contexts[tracks.len()..]
                .iter()
                .all(|(kind, id)| kind == "artist" && id.as_ref() == Some(reference.as_bytes()))
        );
        let mut changed = play;
        changed["start"] = json!(0);
        assert_eq!(
            code(
                &controller
                    .call_raw("playback.play", changed)
                    .await
                    .unwrap_err()
            ),
            Some(ErrorCode::IdempotencyMismatch)
        );

        // Normal clients cannot call link-only player.loadTracks or bypass track validation.
        let hub_client = client(&scratch, "hub", &hub).await;
        assert_eq!(
            code(
                &hub_client
                    .call_raw(
                        "player.loadTracks",
                        json!({
                            "commandId": CommandId::from(key()),
                            "trackIds": [first],
                            "context": {"type": "query"},
                            "action": {"type": "play"},
                        }),
                    )
                    .await
                    .unwrap_err()
            ),
            Some(ErrorCode::Forbidden)
        );
        for method in ["queue.edit", "playback.play"] {
            let mut invalid = json!({
                "source": {"type": "tracks", "trackIds": [TrackId::from(key())]},
                "commandId": CommandId::from(key()),
            });
            if method == "queue.edit" {
                invalid["type"] = json!("add");
                invalid["place"] = json!({"type": "end"});
            }
            assert_eq!(
                code(&local.call_raw(method, invalid.clone()).await.unwrap_err()),
                Some(ErrorCode::NotFound)
            );
            let mut routed = invalid;
            routed["playerId"] = json!(PlayerId::from(target));
            assert_eq!(
                code(&controller.call_raw(method, routed).await.unwrap_err()),
                Some(ErrorCode::NotFound)
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn satellite_controller_can_play_its_song_query_on_another_satellite() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut observer, desk, local) = linked_player_at(&scratch, 1).await;
        wait_for_player(&mut observer, desk.server_id()).await;
        let other = start(&scratch, "other").await;
        let controller = client(&scratch, "other", &other).await;
        join(
            &controller,
            &invite_with_role(&hub, &observer, Some(TokenRole::Personal)).await,
        )
        .await
        .unwrap();
        let play = |collection| {
            json!({
                "playerId": PlayerId::from(desk.server_id()),
                "commandId": CommandId::from(key()),
                "source": {"type": "query", "collection": collection},
                "shuffle": true
            })
        };
        let error = controller
            .call_raw("playback.play", play("albums"))
            .await
            .unwrap_err();
        assert_eq!(code(&error), Some(ErrorCode::Invalid));
        let listed = controller.call::<TracksList>(&songs()).await.unwrap();
        let request = play("tracks");
        let played = controller
            .call_raw("playback.play", request.clone())
            .await
            .unwrap();
        let state = local
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert!(state.shuffle);
        assert_eq!(state.queue_length, listed.total);
        assert_eq!(
            controller.call_raw("playback.play", request).await.unwrap(),
            played
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_player_loads_hub_checked_tracks_without_validation_round_trips() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let hub = start(&scratch, "hub").await;
        let mut controller = client(&scratch, "hub", &hub).await;
        controller
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan(&scratch, &mut controller).await;
        let relay = Relay::to(&scratch, "hub", &hub).await;
        let link = controller
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![relay.address.to_string()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let local = client(&scratch, "desk", &desk).await;
        join(&local, link.expose()).await.unwrap();
        wait_for_player(&mut controller, desk.server_id()).await;

        let current = song_ids(&controller.call::<TracksList>(&songs()).await.unwrap().items)[0];
        add_view_rows(&scratch, 1);
        let probe = song_ids(&controller.call::<TracksList>(&songs()).await.unwrap().items)
            .into_iter()
            .find(|id| *id != current)
            .unwrap();
        let request = |ids| {
            json!({
                "type":"add",
                "commandId":CommandId::from(key()),
                "source":{"type":"tracks","trackIds": ids},
                "place":{"type":"end"},
            })
        };
        // Populate the stopped player's current entry (which reads its title once).
        local
            .call_raw("queue.edit", request(vec![current]))
            .await
            .unwrap();
        // Count only summaries of a song other than the current entry, so a
        // background read of the current song cannot affect the measurement.
        let reply = format!(r#""trackId":"{probe}""#);
        let count = || relay.heard_count(reply.as_bytes());
        let before = count();
        let ids = vec![probe; 1001];
        let mut routed = request(ids.clone());
        routed["playerId"] = json!(PlayerId::from(desk.server_id()));
        controller.call_raw("queue.edit", routed).await.unwrap();
        assert_eq!(count(), before);
        local.call_raw("queue.edit", request(ids)).await.unwrap();
        assert_eq!(
            count(),
            before + 1001,
            "local validation reads a summary for each submitted ID"
        );
        assert_eq!(
            local
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap()
                .queue_length,
            2003
        );
    })
    .await;
}

async fn wait_for_player(observer: &mut Client, id: ritornel_contract::Id) {
    observer.subscribe(&[Topic::Players]).await.unwrap();
    loop {
        let rows = observer
            .call::<ritornel_contract::methods::PlayersListCall>(&NoParams {})
            .await
            .unwrap();
        if rows
            .players
            .iter()
            .any(|p| p.player_id == id.into() && p.reachable)
        {
            break;
        }
        observer.next_event().await.unwrap().unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn player_subscriptions_follow_their_target_through_the_hub_and_a_restart() {
    use ritornel_contract::Id;
    use serde_json::json;

    let set = async |c: &Client, volume: f64| {
        c.call_raw(
            "playback.set",
            json!({"commandId":CommandId::from(key()),"volume":volume}),
        )
        .await
        .unwrap();
    };
    let volume = async |c: &mut Client, player: Option<Id>, volume: f64| {
        loop {
            if let Event::Playback(e) = c.next_event().await.unwrap().unwrap() {
                assert_eq!(e.player_id, player.map(Into::into));
                if (e.state.volume - volume).abs() < 0.0001 {
                    break;
                }
            }
        }
    };
    bounded(async {
        let scratch = Scratch::new();
        let hub = start_playing_with(&scratch, "hub", 1, None).await;
        let h = client(&scratch, "hub", &hub).await;
        h.call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let mut d = client(&scratch, "desk", &desk).await;
        join(
            &d,
            &invite_with_role(&hub, &h, Some(TokenRole::Personal)).await,
        )
        .await
        .unwrap();
        let other = start(&scratch, "other").await;
        let mut o = client(&scratch, "other", &other).await;
        join(
            &o,
            &invite_with_role(&hub, &h, Some(TokenRole::Personal)).await,
        )
        .await
        .unwrap();
        let id = desk.server_id();
        let hub_id = hub.server_id();
        let target = json!({"playerId":PlayerId::from(id),"topics":["playback"]});
        let hub_target = json!({"playerId":PlayerId::from(hub_id),"topics":["playback"]});
        // Wait for the presence hello before changing the remote player.
        let mut observer = client(&scratch, "hub", &hub).await;
        wait_for_player(&mut observer, id).await;
        assert_eq!(
            o.call_raw("events.subscribe", target.clone())
                .await
                .unwrap(),
            target
        );
        o.subscribe(&[Topic::Servers]).await.unwrap();
        d.subscribe(&[Topic::Playback]).await.unwrap();
        assert_eq!(
            d.call_raw("events.subscribe", hub_target.clone())
                .await
                .unwrap(),
            hub_target
        );
        set(&d, 0.31).await;
        volume(&mut d, None, 0.31).await;
        volume(&mut o, Some(id), 0.31).await;
        set(&h, 0.42).await;
        volume(&mut d, Some(hub_id), 0.42).await;
        assert_eq!(
            d.call_raw("events.unsubscribe", hub_target).await.unwrap(),
            json!({"playerId":PlayerId::from(hub_id),"topics":[]})
        );
        set(&h, 0.69).await;
        set(&d, 0.53).await;
        volume(&mut d, None, 0.53).await;
        volume(&mut o, Some(id), 0.53).await;

        let port = hub.endpoint().port();
        hub.stop().await.unwrap();
        hub_answers(&mut o, false).await;
        let restarted = restart_hub(&scratch, port).await;
        hub_answers(&mut o, true).await;
        let mut observer = client(&scratch, "hub", &restarted).await;
        wait_for_player(&mut observer, id).await;
        set(&d, 0.64).await;
        volume(&mut o, Some(id), 0.64).await;
        // Keep the controller and its hub connection. A restarted player that
        // stays stopped must still refresh both playback and queue watchers.
        o.call_raw(
            "events.subscribe",
            json!({"playerId":PlayerId::from(id),"topics":["queue"]}),
        )
        .await
        .unwrap();
        desk.stop().await.unwrap();
        let _desk = start_playing_with(&scratch, "desk", 1, None).await;
        let mut seen_state = false;
        let mut seen_queue = false;
        while !(seen_state && seen_queue) {
            match o.next_event().await.unwrap().unwrap() {
                Event::Playback(e) if e.player_id == Some(id.into()) => {
                    assert_eq!(e.state.status, PlaybackStatus::Stopped);
                    seen_state = true;
                }
                Event::Queue(e) if e.player_id == Some(id.into()) => seen_queue = true,
                _ => {}
            }
        }
        o.call_raw(
            "events.unsubscribe",
            json!({"playerId":PlayerId::from(id),"topics":["queue"]}),
        )
        .await
        .unwrap();
        assert_eq!(
            o.call_raw("events.unsubscribe", target).await.unwrap(),
            json!({"playerId":PlayerId::from(id),"topics":[]})
        );
    })
    .await;
}

/// A hub with a real player and a track long enough to stay current throughout the move.
async fn move_hub(scratch: &Scratch) -> (Server, Client, ritornel_contract::Id) {
    let hub = start_playing_with(scratch, "hub", 1, None).await;
    let mut c = client(scratch, "hub", &hub).await;
    c.call::<LibraryCreate>(&LibraryCreateParams {
        command_id: key().into(),
    })
    .await
    .unwrap();
    super::launch::long_track(&scratch.0.0.join("music"));
    scan(scratch, &mut c).await;
    let tone = c
        .call::<TracksList>(&songs())
        .await
        .unwrap()
        .items
        .into_iter()
        .find_map(|s| (s.duration_ms == Some(40_000)).then_some(s.track_id))
        .unwrap();
    (hub, c, tone.into())
}

async fn move_track(c: &Client, id: ritornel_contract::Id) -> serde_json::Value {
    use serde_json::json;
    c.call_raw(
        "playback.play",
        json!({
            "commandId":CommandId::from(key()),
            "source":{"type":"tracks","trackIds":vec![TrackId::from(id); 3]},
            "shuffle":true,
            "context":{"type":"query"},
        }),
    )
    .await
    .unwrap();
    loop {
        let s = c.call_raw("playback.get", json!({})).await.unwrap();
        if s["status"] == "playing" && s["positionMs"].as_u64().unwrap() > 0 {
            return s;
        }
    }
}

async fn wait_empty(c: &Client) {
    while c
        .call::<PlaybackGet>(&PlaybackGetParams::default())
        .await
        .unwrap()
        .queue_length
        != 0
    {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_music_between_three_players_keeps_queue_order_position_and_one_receipt() {
    use serde_json::json;
    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut h, tone) = move_hub(&scratch).await;
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let d = client(&scratch, "desk", &desk).await;
        join(
            &d,
            &invite_with_role(&hub, &h, Some(TokenRole::Personal)).await,
        )
        .await
        .unwrap();
        wait_for_player(&mut h, desk.server_id()).await;
        let other = start_playing_with(&scratch, "other", 1, None).await;
        let o = client(&scratch, "other", &other).await;
        join(
            &o,
            &invite_with_role(&hub, &h, Some(TokenRole::Personal)).await,
        )
        .await
        .unwrap();
        wait_for_player(&mut h, other.server_id()).await;
        for c in [&h, &d] {
            let refused = c.call_raw("link.handoff", json!({})).await.unwrap_err();
            assert_eq!(code(&refused), Some(ErrorCode::Forbidden));
        }

        move_track(&d, tone).await;
        let original = move_track(&h, tone).await;
        h.call_raw(
            "playback.set",
            json!({"commandId":CommandId::from(key()),"repeat":"one"}),
        )
        .await
        .unwrap();
        let queue = |order| json!({"order":order});
        let ordered = h.call_raw("queue.window", queue("play")).await.unwrap()["entries"].clone();
        let move_to = |from, to, entry| {
            json!({
                "commandId":CommandId::from(key()),
                "fromPlayerId": PlayerId::from(from),
                "toPlayerId": PlayerId::from(to),
                "entryId":entry,
            })
        };
        let stale = move_to(hub.server_id(), desk.server_id(), json!(key()));
        assert_eq!(
            code(&h.call_raw("playback.move", stale).await.unwrap_err()),
            Some(ErrorCode::Invalid)
        );
        let same = move_to(
            hub.server_id(),
            hub.server_id(),
            original["entryId"].clone(),
        );
        assert_eq!(
            code(&h.call_raw("playback.move", same).await.unwrap_err()),
            Some(ErrorCode::Invalid)
        );
        let first = move_to(
            hub.server_id(),
            desk.server_id(),
            original["entryId"].clone(),
        );
        let receipt = o.call_raw("playback.move", first.clone()).await.unwrap();
        assert_eq!(receipt["status"], "done");
        assert_eq!(h.call_raw("playback.move", first).await.unwrap(), receipt);
        wait_empty(&h).await;
        // A transferred position alone does not prove the destination has
        // rendered a frame. Wait for the continued listen to open there.
        let desk_db =
            rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
        while !desk_db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM observation_outbox
                 WHERE continues_observation_uuid IS NOT NULL AND ended_at_ms IS NULL)",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
        {
            tokio::task::yield_now().await;
        }
        d.call_raw(
            "playback.pause",
            json!({"commandId":CommandId::from(key())}),
        )
        .await
        .unwrap();
        // Seeking while paused gives the source a known position after the
        // last output callback has given up the playing span.
        d.call_raw(
            "playback.seek",
            json!({
                "commandId": CommandId::from(key()),
                "entryId": original["entryId"],
                "positionMs": 12_000,
            }),
        )
        .await
        .unwrap();
        let paused = d.call_raw("playback.get", json!({})).await.unwrap();
        assert_eq!(paused["positionMs"], 12_000);
        let second = move_to(
            desk.server_id(),
            other.server_id(),
            paused["entryId"].clone(),
        );
        d.call_raw("playback.move", second).await.unwrap();
        wait_empty(&d).await;
        let moved = o.call_raw("playback.get", json!({})).await.unwrap();
        for field in [
            "status",
            "positionMs",
            "entryId",
            "repeat",
            "shuffle",
            "queueLength",
        ] {
            assert_eq!(moved[field], paused[field], "{field}");
        }
        assert_eq!(moved["status"], "paused");
        assert_eq!(
            o.call_raw("queue.window", queue("play")).await.unwrap()["entries"],
            ordered
        );
        let db = rusqlite::Connection::open(scratch.data_dir("other").join("server.db")).unwrap();
        let query: i64 = db
            .query_row(
                "SELECT count(*) FROM queue_entry WHERE context_kind='query'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(query, 3);

        // Both the hub and Desk have released their part of the moved
        // listen. Desk also closed the listen it was playing beforehand.
        let history =
            rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
        while history
            .query_row(
                "SELECT count(*) FROM history_observation WHERE kind = 'capture'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            < 3
        {
            tokio::task::yield_now().await;
        }
        let joined: i64 = history
            .query_row(
                "SELECT count(*) FROM (SELECT p.play_event_id FROM play_event_observation p
             JOIN history_observation o ON o.id=p.observation_id GROUP BY p.play_event_id
             HAVING count(DISTINCT o.endpoint_id)=2 AND count(*)=2)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(joined, 1);
        let replaced: i64 = history
            .query_row(
                "SELECT count(*) FROM history_observation
                 WHERE kind = 'capture' AND record LIKE '%\"endReason\":\"replaced\"%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(replaced, 1);
    })
    .await;
}

async fn scripted_peer(
    scratch: &Scratch,
    hub: &Server,
) -> (
    Client,
    tokio::sync::mpsc::Receiver<ritornel_contract::Request>,
) {
    use serde_json::json;
    let token: String = rusqlite::Connection::open(scratch.data_dir("desk").join("server.db"))
        .unwrap()
        .query_row("SELECT secret_token FROM hub_link", [], |r| r.get(0))
        .unwrap();
    let mut c = Client::connect_peer_over(tls(hub).await, hub.endpoint(), &Credential::new(&token))
        .await
        .unwrap();
    let requests = c.take_requests().unwrap();
    c.call_raw(
        "server.hello",
        json!({"kind":"server","name":"Desk","version":"1","contractVersion":CONTRACT_VERSION,"minContractVersion":MIN_CONTRACT_VERSION,
        "presence":{"hasPlayer":true,"sendsNowPlaying":false,"player":{"status":"paused"}}}),
    )
    .await
    .unwrap();
    (c, requests)
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_load_preserves_the_source_and_an_unanswered_release_retries_on_reconnect() {
    use ritornel_contract::{Request, Response, RpcError};
    use serde_json::json;
    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut h, tone) = move_hub(&scratch).await;
        let desk = start(&scratch, "desk").await;
        let id = desk.server_id();
        let d = client(&scratch, "desk", &desk).await;
        join(&d, &invite(&hub, &h).await).await.unwrap();
        drop(d);
        desk.stop().await.unwrap();
        let (peer, mut requests) = scripted_peer(&scratch, &hub).await;
        wait_for_player(&mut h, id).await;
        let entry = move_track(&h, tone).await["entryId"].clone();
        let outbound = json!({
            "commandId":CommandId::from(key()),
            "entryId":entry,
            "fromPlayerId": PlayerId::from(hub.server_id()),
            "toPlayerId": PlayerId::from(id),
        });
        let respond = async |c: &Client, r: Request, outcome| {
            c.respond(Response {
                id: Some(r.id),
                outcome,
            })
            .await
            .unwrap()
        };
        let (result, snapshot) = tokio::join!(h.call_raw("playback.move", outbound), async {
            let r = requests.recv().await.unwrap();
            assert_eq!(r.method, "link.handoff");
            let snapshot = r.params.as_ref().unwrap()["snapshot"].clone();
            respond(
                &peer,
                r,
                Err(RpcError::new(ErrorCode::Invalid, "cannot accept queue")),
            )
            .await;
            snapshot
        });
        assert_eq!(code(&result.unwrap_err()), Some(ErrorCode::Invalid));
        let state = h.call_raw("playback.get", json!({})).await.unwrap();
        assert_eq!(state["status"], "paused");
        assert_eq!(state["queueLength"], 3);
        let db = rusqlite::Connection::open(scratch.data_dir("hub").join("server.db")).unwrap();
        let open: i64 = db
            .query_row(
                "SELECT count(*) FROM observation_outbox WHERE ended_at_ms IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open, 1);

        let inbound = json!({
            "commandId":CommandId::from(key()),
            "entryId":entry,
            "fromPlayerId": PlayerId::from(id),
            "toPlayerId": PlayerId::from(hub.server_id()),
        });
        let (receipt, ()) = tokio::join!(h.call_raw("playback.move", inbound.clone()), async {
            loop {
                let r = requests.recv().await.unwrap();
                if r.params.as_ref().unwrap()["type"] == "take" {
                    respond(&peer, r, Ok(json!({"type":"taken","snapshot":snapshot}))).await;
                    break;
                }
                respond(&peer, r, Ok(json!({"type": "not_loaded"}))).await;
            }
        });
        let receipt = receipt.unwrap();
        loop {
            let r = requests.recv().await.unwrap();
            if r.params.as_ref().unwrap()["type"] == "release" {
                break;
            }
            respond(&peer, r, Ok(json!({"type": "not_loaded"}))).await;
        }
        drop(peer);
        drop(db);
        drop(h);
        hub.stop().await.unwrap();
        let hub = start_playing_with(&scratch, "hub", 1, None).await;
        let h = client(&scratch, "hub", &hub).await;
        let (again, mut requests) = scripted_peer(&scratch, &hub).await;
        loop {
            let r = requests.recv().await.unwrap();
            if r.params.as_ref().unwrap()["type"] == "release" {
                assert_eq!(r.params.as_ref().unwrap()["movement"], inbound);
                respond(&again, r, Ok(json!({"type":"released"}))).await;
                break;
            }
            respond(&again, r, Ok(json!({"type": "not_loaded"}))).await;
        }
        assert_eq!(h.call_raw("playback.move", inbound).await.unwrap(), receipt);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_load_answer_is_confirmed_before_the_hub_releases_the_source() {
    recover_lost_load(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_player_retires_the_load_attempt_and_leaves_the_source_intact() {
    recover_lost_load(false).await;
}

async fn recover_lost_load(destination_kept_queue: bool) {
    use ritornel_contract::Response;
    use serde_json::json;
    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut controller, tone) = move_hub(&scratch).await;
        let desk = start(&scratch, "desk").await;
        let id = desk.server_id();
        let c = client(&scratch, "desk", &desk).await;
        join(&c, &invite(&hub, &controller).await).await.unwrap();
        drop(c);
        desk.stop().await.unwrap();
        let (peer, mut requests) = scripted_peer(&scratch, &hub).await;
        wait_for_player(&mut controller, id).await;
        let state = move_track(&controller, tone).await;
        let movement = json!({
            "commandId": CommandId::from(key()), "entryId": state["entryId"],
            "fromPlayerId": PlayerId::from(hub.server_id()), "toPlayerId": PlayerId::from(id),
        });
        let (lost, attempt) = tokio::join!(
            controller.call_raw("playback.move", movement.clone()),
            async {
                let load = requests.recv().await.unwrap().params.unwrap();
                assert_eq!(load["type"], "load");
                assert!(load["snapshot"].is_object());
                drop(peer);
                load["handoffId"].clone()
            }
        );
        assert_eq!(code(&lost.unwrap_err()), Some(ErrorCode::Unavailable));
        let paused = controller
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(paused.queue_length, 3);
        let (again, mut requests) = scripted_peer(&scratch, &hub).await;
        let probe = requests.recv().await.unwrap();
        let params = probe.params.unwrap();
        assert_eq!(params["handoffId"], attempt);
        assert!(params["snapshot"].is_null());
        let outcome = if destination_kept_queue {
            Ok(json!({"type": "loaded"}))
        } else {
            Err(
                ritornel_contract::RpcError::new(ErrorCode::Unsupported, "the player was removed")
                    .with_reason(ErrorReason::NoPlayer),
            )
        };
        let answer = Response {
            id: Some(probe.id),
            outcome,
        };
        if destination_kept_queue {
            let (retry, ()) = tokio::join!(
                controller.call_raw("playback.move", movement.clone()),
                async {
                    tokio::task::yield_now().await;
                    again.respond(answer).await.unwrap();
                }
            );
            assert_eq!(retry.unwrap()["status"], "done");
        } else {
            again.respond(answer).await.unwrap();
            let db = rusqlite::Connection::open(scratch.data_dir("hub").join("server.db")).unwrap();
            while db
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM command_receipt WHERE pending_move_json IS NOT NULL
                    )",
                    [],
                    |r| r.get::<_, bool>(0),
                )
                .unwrap()
            {
                tokio::task::yield_now().await;
            }
            let source = controller
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            assert_eq!(source.queue_length, paused.queue_length);
            assert_eq!(source.status, paused.status);
            return;
        }
        wait_empty(&controller).await;
        assert_eq!(
            controller
                .call_raw("playback.move", movement)
                .await
                .unwrap()["status"],
            "done"
        );
    })
    .await;
}

#[cfg(feature = "lastfm")]
#[tokio::test(flavor = "multi_thread")]
async fn a_move_to_a_satellite_and_repeat_one_each_show_a_new_now_playing() {
    use super::tone;
    use ritornel_lastfm::fake::{API_KEY, API_SECRET, FakeLastfm};
    use serde_json::json;

    async fn shown(fake: &FakeLastfm, count: usize) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while fake.now_playing().len() < count {
            assert!(
                std::time::Instant::now() < deadline,
                "waiting for update {count}: {:?}",
                fake.now_playing()
            );
            // sleep: poll only until the loopback service has received the settled start.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(fake.now_playing().len(), count);
    }

    bounded(async {
        let fake = FakeLastfm::start("someone", vec![]);
        let scratch = Scratch::new();
        let run = Run {
            playback: PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                ..PlaybackRun::default()
            },
            lastfm: ritornel_server::LastfmRun {
                credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
                base_url: Some(fake.base_url()),
                ..Default::default()
            },
            ..Run::default()
        };
        let hub = start_with_run(&scratch, "hub", run).await;
        let mut h = client(&scratch, "hub", &hub).await;
        h.call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
        let folder = scratch.data_dir("music");
        std::fs::create_dir_all(&folder).unwrap();
        tone::write_aiff(&folder.join("01.aiff"), "Paper Kites", "1", 440.0, 40);
        tone::write_aiff(&folder.join("02.aiff"), "River Stones", "2", 660.0, 40);
        scan_folder(&mut h, &folder).await;
        let tracks = h.call::<TracksList>(&songs()).await.unwrap().items;
        let appearance = |title| {
            tracks
                .iter()
                .find_map(|song| (song.title.as_deref() == Some(title)).then_some(song.track_id))
                .unwrap()
        };
        fake.approve_after(0);
        let login = h.call_raw("lastfm.signInStart", json!({})).await.unwrap();
        let finish = json!({
            "serviceAuthId": login["serviceAuthId"],
            "commandId": CommandId::from(key()),
        });
        h.call_raw("lastfm.signInFinish", finish).await.unwrap();
        h.call_raw(
            "lastfm.setScrobbling",
            json!({"on": true, "commandId": CommandId::from(key())}),
        )
        .await
        .unwrap();
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let d = client(&scratch, "desk", &desk).await;
        join(&d, &invite(&hub, &h).await).await.unwrap();
        wait_for_player(&mut h, desk.server_id()).await;

        let state = move_track(&h, (appearance("Paper Kites")).into()).await;
        h.call_raw(
            "playback.set",
            json!({"commandId": CommandId::from(key()), "repeat": "one"}),
        )
        .await
        .unwrap();
        shown(&fake, 1).await;
        let movement = json!({
            "commandId": CommandId::from(key()),
            "fromPlayerId": PlayerId::from(hub.server_id()),
            "toPlayerId": PlayerId::from(desk.server_id()),
            "entryId": state["entryId"]
        });
        h.call_raw("playback.move", movement).await.unwrap();
        shown(&fake, 2).await;
        let near_end = json!({
            "commandId": CommandId::from(key()),
            "entryId": state["entryId"],
            "positionMs": 39_950,
        });
        d.call_raw("playback.seek", near_end).await.unwrap();
        shown(&fake, 3).await;
        // Force the playing satellite to reconnect. Its new presence takes
        // over this socket and reports a snapshot of the track already heard.
        let (mut replacement, _requests) = scripted_peer(&scratch, &hub).await;
        assert!(replacement.next_event().await.is_none());
        // A later settled start on the hub gives the sender a chance to deliver
        // any extra report from the move or repeat before the final assertion.
        move_track(&h, (appearance("River Stones")).into()).await;
        shown(&fake, 4).await;
        let updates = fake.now_playing();
        assert_eq!(
            updates
                .iter()
                .map(|p| p["track"].as_str())
                .collect::<Vec<_>>(),
            ["Paper Kites", "Paper Kites", "Paper Kites", "River Stones"]
        );
        for fields in updates {
            assert_eq!(fields["artist"], "Invented Artist");
            assert_eq!(fields["album"], "Invented Album");
            assert_eq!(fields["duration"], "40");
        }
        assert!(fake.scrobbled().is_empty());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scoped_invites_enforce_delegation_http_permissions_and_report_role_in_link_status() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;

        // Caller with AccessManage + LibraryRead + StatusRead can invite Player and Monitor, not Personal.
        let limited_inviter_perms = PermissionSet::from_slice(&[
            Permission::LibraryRead,
            Permission::StatusRead,
            Permission::AccessManage,
        ]);
        let (tx, rx) = hub.connect_in_memory_with(limited_inviter_perms);
        let limited_inviter = Client::over_memory(tx, rx);
        limited_inviter
            .hello(&HelloParams {
                presence: None,
                name: "inviter".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        let err = limited_inviter
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: Some(TokenRole::Personal),
                permissions: None,
            })
            .await
            .unwrap_err();
        assert_eq!(code(&err), Some(ErrorCode::Forbidden));
        // Invites lacking library:read or status:read (such as Guest, Monitor, or
        // single-permission custom sets) are refused because a linked satellite
        // needs library:read to pull tracks/audio and status:read to ping.
        for bad in [
            LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: Some(TokenRole::Guest),
                permissions: None,
            },
            LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: Some(TokenRole::Monitor),
                permissions: None,
            },
            LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: None,
                permissions: Some(vec![Permission::LibraryRead]),
            },
            LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: None,
                permissions: Some(vec![Permission::StatusRead]),
            },
        ] {
            let err = hub_client.call::<LinkInvite>(&bad).await.unwrap_err();
            assert_eq!(code(&err), Some(ErrorCode::Invalid), "{bad:?}");
        }
        // Passing both role and permissions, or empty permissions, is invalid.
        let err = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: Some(TokenRole::Satellite),
                permissions: Some(vec![Permission::LibraryRead, Permission::StatusRead]),
            })
            .await
            .unwrap_err();
        assert_eq!(code(&err), Some(ErrorCode::Invalid));
        let err = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: None,
                permissions: Some(vec![]),
            })
            .await
            .unwrap_err();
        assert_eq!(code(&err), Some(ErrorCode::Invalid));

        // Default invite (no explicit role) grants the least-privilege Player role.
        let player_invite = limited_inviter
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: None,
                permissions: None,
            })
            .await
            .unwrap()
            .link;
        join(&desk_client, player_invite.expose()).await.unwrap();

        // Hub's link.status reports the satellite's granted role and permissions.
        let status = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap();
        assert_eq!(status.satellites.len(), 1);
        assert_eq!(status.satellites[0].token_role, Some(TokenRole::Satellite));
        assert_eq!(
            status.satellites[0].permissions,
            vec![Permission::LibraryRead, Permission::StatusRead]
        );

        let player_token = {
            let db =
                rusqlite::Connection::open(scratch.data_dir("desk").join("server.db")).unwrap();
            db.query_row("SELECT secret_token FROM hub_link", [], |row| {
                row.get::<_, String>(0)
            })
            .unwrap()
        };
        let player_cred = Credential::new(&player_token);
        // Player has status:read -> /v1/health is 200.
        assert_eq!(get_linked(&hub, route::HEALTH, &player_cred).await, 200);
        // Satellite has library:read -> /v1/images/* is NOT 403 (404 for unknown art ID).
        let art_path = format!(
            "{}/{}/96",
            route::IMAGES,
            ImageId::from(ritornel_client::contract::Id::from_bytes([1; 16]))
        );
        assert_eq!(get_linked(&hub, &art_path, &player_cred).await, 404);
        // Default Player satellite cannot invoke write/admin hub methods.
        for forbidden_method in ["imports.run", "curation.apply", "history.rebuild"] {
            let err = desk_client
                .call_raw(forbidden_method, serde_json::json!({}))
                .await
                .unwrap_err();
            assert_eq!(
                code(&err),
                Some(ErrorCode::Forbidden),
                "{forbidden_method} should be forbidden on default player satellite: {err}"
            );
        }

        // Owner cannot invite a satellite with hub-machine administration roles/permissions.
        let err = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: Some(TokenRole::Owner),
                permissions: None,
            })
            .await
            .unwrap_err();
        assert_eq!(code(&err), Some(ErrorCode::Forbidden));
        let err = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: None,
                permissions: Some(vec![
                    Permission::LibraryRead,
                    Permission::StatusRead,
                    Permission::FoldersManage,
                ]),
            })
            .await
            .unwrap_err();
        assert_eq!(code(&err), Some(ErrorCode::Forbidden));

        // Verify a legacy/persisted Monitor link session (lacking library:read)
        // still enforces HTTP 403 and WS Forbidden on library/audio/cache calls.
        drop(limited_inviter);
        drop(hub_client);
        hub.stop().await.unwrap();
        let monitor_cred = {
            let store = ritornel_engine::ServerStore::open(
                &scratch.data_dir("hub").join("server.db"),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
            .unwrap();
            let signer = ritornel_engine::Signer::from_seed([0x77; 32]);
            let (_, token) = store
                .issue_link_session(
                    key(),
                    signer.public_key(),
                    "monitor",
                    Some(TokenRole::Monitor),
                    PermissionSet::for_role(&TokenRole::Monitor),
                )
                .unwrap();
            Credential::new(token.expose())
        };
        let hub = start(&scratch, "hub").await;

        // Monitor has status:read -> /v1/health is 200.
        assert_eq!(get_linked(&hub, route::HEALTH, &monitor_cred).await, 200);
        // Monitor lacks library:read -> /v1/images/*, /v1/audio/*, /v1/cache/* are 403.
        assert_eq!(get_linked(&hub, &art_path, &monitor_cred).await, 403);
        let audio_path = format!(
            "{}/{}/{}/1",
            route::AUDIO,
            ritornel_client::contract::Id::from_bytes([1; 16]),
            ritornel_client::contract::Id::from_bytes([2; 16]),
        );
        assert_eq!(get_linked(&hub, &audio_path, &monitor_cred).await, 403);
        let cache_path = format!("{}/{}", route::CACHE_DERIVATIVE, "00".repeat(32));
        assert_eq!(get_linked(&hub, &cache_path, &monitor_cred).await, 403);

        // Over WebSocket, a Monitor link can ping, but is refused link.tracks,
        // link.copies, and link.observation.
        let monitor_ws = linked_socket(&hub, &monitor_cred).await;
        monitor_ws
            .hello(&HelloParams {
                presence: None,
                name: "monitor".to_owned(),
                kind: ClientKind::Server,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        // Its link carries its ping, but not a list of the hub's servers,
        // which a satellite answers for itself.
        let refused = monitor_ws
            .call::<ServersList>(&NoParams {})
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Forbidden), "{refused}");
        monitor_ws
            .call::<LinkPing>(&LinkPingParams {
                playing: false,
                player: None,
                audio_problem: None,
            })
            .await
            .unwrap();
        for forbidden_method in ["link.tracks", "link.copies", "link.observation"] {
            let err = monitor_ws
                .call_raw(forbidden_method, serde_json::json!({}))
                .await
                .unwrap_err();
            assert_eq!(code(&err), Some(ErrorCode::Forbidden), "{forbidden_method}");
        }
        drop(monitor_ws);

        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conflicting_peer_key_does_not_consume_the_invite() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = two(&scratch).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();

        // Issue a fresh invite.
        let raw_invite = invite(&hub, &hub_client).await;
        let parsed = InviteLink::parse(&raw_invite).unwrap();

        // An imposter tries to claim desk's server_id with a different keypair.
        let imposter_key = ritornel_engine::Signer::from_seed([0x99; 32]);
        let proof = link_request_proof(
            parsed.hub.into(),
            desk.server_id(),
            CONTRACT_VERSION,
            MIN_CONTRACT_VERSION,
            &parsed.secret,
        );
        let forged = LinkRequest {
            secret: SecretString::new(hex::encode(&parsed.secret)),
            server_id: desk.server_id().into(),
            name: "imposter".to_owned(),
            public_key: hex::encode(&imposter_key.public_key()),
            proof: hex::encode(&imposter_key.sign(&proof)),
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
        };
        let answer =
            ritornel_client::post_over(tls(&hub).await, hub.endpoint(), route::LINK, None, &forged)
                .await
                .unwrap();
        assert_eq!(answer.status, 409);

        // Nothing of desk's changed: not its name in the library's registry,
        // nor the label of its link session.
        let registered: String =
            rusqlite::Connection::open(scratch.data_dir("hub").join("library.db"))
                .unwrap()
                .query_row(
                    "SELECT name FROM server WHERE public_uuid = ?1",
                    [desk.server_id().as_bytes()],
                    |row| row.get(0),
                )
                .unwrap();
        assert_ne!(registered, "imposter");
        let satellites = hub_client
            .call::<LinkStatusCall>(&NoParams {})
            .await
            .unwrap()
            .satellites;
        assert_eq!(satellites.len(), 1);
        assert_eq!(satellites[0].name, registered);

        // The invite was NOT consumed: another server can still join with it.
        let legit = start(&scratch, "legit").await;
        let legit_client = client(&scratch, "legit", &legit).await;
        join(&legit_client, &raw_invite).await.unwrap();

        legit.stop().await.unwrap();
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cached_tracks_stay_playable_offline_and_uncached_tracks_are_not_marked_failed_when_hub_is_silent()
 {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let extra = scratch.0.0.join("music").join("Somebody Else");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::copy(fixtures.join("a.retagged.flac"), extra.join("01.flac")).unwrap();
        let (hub, hub_client, desk, desk_client) = linked_player_at(&scratch, 1).await;
        let tracks = hub_client.call::<TracksList>(&songs()).await.unwrap().items;
        assert!(tracks.len() >= 2, "need at least two scanned tracks");
        let first = tracks[0].track_id;
        let second = tracks[1].track_id;
        let first_title = tracks[0].title.clone();

        // Whatever plays goes on until it is told otherwise.
        desk_client
            .call_raw(
                "playback.set",
                json!({"commandId": CommandId::from(key()), "repeat": "one"}),
            )
            .await
            .unwrap();
        // Play track 0 so its master and metadata are cached on disk.
        desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![first, second],
                },
                start: Some(0),
                context: None,
                shuffle: Some(false),
            })
            .await
            .unwrap();
        let started = loop {
            let state = desk_client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing && state.position_ms > 0 {
                break state;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(
            started.track.as_ref().and_then(|t| t.title.clone()),
            first_title
        );

        kept_masters(&scratch, &[first]).await;
        // Pause before track 1 is prefetched/cached, stop hub, and restart the
        // satellite while the hub stays completely offline.
        desk_client
            .call_raw(
                "playback.pause",
                json!({"commandId": CommandId::from(key())}),
            )
            .await
            .unwrap();
        // Ensure only track 0 is cached (remove any prefetched file for track 1).
        let second_entry = desk_client
            .call_raw("queue.window", json!({}))
            .await
            .unwrap()["entries"][1]["entryId"]
            .clone();
        drop(desk_client);
        desk.stop().await.unwrap();
        drop(hub_client);
        hub.stop().await.unwrap();

        // Keep only the first cached master on disk if track 1 was prefetched.
        let index_path = scratch
            .data_dir("desk")
            .join("cache")
            .join("audio-index.json");
        assert!(index_path.exists(), "audio-index.json should be persisted");
        let mut index_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&index_path).unwrap()).unwrap();
        if let Some(copies) = index_json
            .get_mut("copies")
            .and_then(serde_json::Value::as_object_mut)
            && let Some(second_copies) = copies.remove(&second.to_string())
            && let Some(arr) = second_copies.as_array()
        {
            for copy in arr {
                if let (Some(si), Some(rev), Some(ext)) = (
                    copy.get("sourceItemId").and_then(|v| v.as_str()),
                    copy.get("revision").and_then(|v| v.as_i64()),
                    copy.get("extension").and_then(|v| v.as_str()),
                ) {
                    let path = scratch
                        .data_dir("desk")
                        .join("cache")
                        .join("audio")
                        .join(format!("{si}-{rev}.{ext}"));
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        std::fs::write(&index_path, serde_json::to_vec(&index_json).unwrap()).unwrap();

        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let desk_client = client(&scratch, "desk", &desk).await;

        // Track 0 plays offline from cache with its persisted title.
        desk_client
            .call_raw(
                "playback.resume",
                json!({"commandId": CommandId::from(key())}),
            )
            .await
            .unwrap();
        let resumed = loop {
            let state = desk_client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing {
                break state;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(
            resumed.track.as_ref().and_then(|t| t.title.clone()),
            first_title
        );

        // Jumping to uncached track 1 while the hub is silent pauses cleanly
        // without marking track 1 as no_copy_reachable.
        desk_client
            .call_raw(
                "playback.jump",
                json!({"commandId": CommandId::from(key()), "entryId": second_entry}),
            )
            .await
            .unwrap();
        loop {
            let state = desk_client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Paused {
                break;
            }
            tokio::task::yield_now().await;
        }
        let window = desk_client
            .call_raw("queue.window", json!({}))
            .await
            .unwrap();
        assert_eq!(window["entries"][1]["failedReason"], json!(null));
        assert_eq!(window["currentIndex"], json!(1));

        drop(desk_client);
        desk.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn local_playback_controls_stay_responsive_while_hub_is_stalled() {
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    bounded(async {
        let scratch = Scratch::new();
        let hub = start(&scratch, "hub").await;
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        // Long enough to be playing still once the controls are answered.
        let music = scratch.data_dir("music");
        super::launch::long_track(&music);
        scan_folder(&mut hub_client, &music).await;

        // Loopback TCP proxy between satellite and hub that can stall all
        // forwarded traffic mid-session (freezing `link.tracks` / `link.copies`
        // RPCs in flight) while keeping sockets open.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let hub_addr = hub.endpoint();
        let (pause_tx, pause_rx) = tokio::sync::watch::channel(false);
        let (stalled_tx, mut stalled_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let proxy = tokio::spawn(async move {
            loop {
                let Ok((client_stream, _)) = listener.accept().await else {
                    break;
                };
                let mut rx = pause_rx.clone();
                let stalled = stalled_tx.clone();
                tokio::spawn(async move {
                    let Ok(server_stream) = tokio::net::TcpStream::connect(hub_addr).await else {
                        return;
                    };
                    let (mut cr, mut cw) = client_stream.into_split();
                    let (mut sr, mut sw) = server_stream.into_split();
                    let mut rx_a = rx.clone();
                    let a = async move {
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = cr.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if *rx_a.borrow() {
                                let _ = stalled.send(());
                                if rx_a.wait_for(|paused| !*paused).await.is_err() {
                                    break;
                                }
                            }
                            if sw.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    };
                    let b = async move {
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = sr.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if *rx.borrow() && rx.wait_for(|paused| !*paused).await.is_err() {
                                break;
                            }
                            if cw.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    };
                    tokio::select! {
                        () = a => {},
                        () = b => {},
                    }
                });
            }
        });

        // A call to the hub waits a minute here, so that controls that waited
        // for the stalled one would be plain to see.
        let desk = Server::start_run(
            HeldDir::take(scratch.data_dir("desk")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds {
                hub_call_wait: Duration::from_secs(60),
                ..Bounds::default()
            },
            Run {
                playback: PlaybackRun {
                    output: Some(Output::Null { speed: 1 }),
                    ..PlaybackRun::default()
                },
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let desk_play = client(&scratch, "desk", &desk).await;
        let desk_ctl = client(&scratch, "desk", &desk).await;
        let invite = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![proxy_addr.to_string()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        join(&desk_play, invite.expose()).await.unwrap();

        let song = hub_client.call::<TracksList>(&songs()).await.unwrap().items[0].clone();
        let first = song.track_id;

        // Play once so desk is actively playing.
        desk_play
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![first],
                },
                start: Some(0),
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        loop {
            let state = desk_ctl
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing {
                break;
            }
            tokio::task::yield_now().await;
        }

        // All of it is here, so that it plays on while the hub is stalled.
        kept_masters(&scratch, &[first]).await;

        // Freeze the proxy so the next `playback.play`'s `link.tracks` validation
        // RPC stalls in flight.
        pause_tx.send(true).unwrap();
        let play_call = tokio::spawn({
            async move {
                desk_play
                    .call::<PlaybackPlay>(&PlaybackPlayParams {
                        player_id: None,
                        command_id: key().into(),
                        source: PlaySource::Tracks {
                            track_ids: vec![first],
                        },
                        start: Some(0),
                        context: None,
                        shuffle: None,
                    })
                    .await
            }
        });
        // Wait until the stalled call has actually sent bytes into the frozen proxy.
        stalled_rx.recv().await.unwrap();

        // While `link.tracks` is stalled mid-flight, local playback controls on a
        // second client must not block on the player lock.
        let started = std::time::Instant::now();
        let state = desk_ctl
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(state.status, PlaybackStatus::Playing);
        desk_ctl
            .call_raw(
                "playback.pause",
                json!({"commandId": CommandId::from(key())}),
            )
            .await
            .unwrap();
        desk_ctl
            .call_raw(
                "playback.set",
                json!({"commandId": CommandId::from(key()), "volume": 0.4}),
            )
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "local playback controls blocked for {:?}",
            started.elapsed()
        );
        assert!(
            !play_call.is_finished(),
            "link.tracks call should still be stalled while local controls finished"
        );

        // Unpause the proxy so the in-flight play completes cleanly.
        pause_tx.send(false).unwrap();
        play_call.await.unwrap().unwrap();
        proxy.abort();

        drop(desk_ctl);
        drop(hub_client);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cached_track_revalidates_and_plays_new_revision_while_hub_is_online() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut hub_client, desk, desk_client) = linked_player_at(&scratch, 1).await;
        let audio_file = scratch
            .0
            .0
            .join("music")
            .join("Tin Weather")
            .join("01.flac")
            .canonicalize()
            .unwrap();
        let other_file = scratch
            .0
            .0
            .join("music")
            .join("Tin Weather")
            .join("02.flac")
            .canonicalize()
            .unwrap();
        let tracked = hub_client
            .call_raw("sources.items", json!({"path": audio_file}))
            .await
            .unwrap();
        let appearance: ritornel_contract::Id =
            serde_json::from_value::<ritornel_contract::TrackId>(
                tracked["tracks"][0]["trackId"].clone(),
            )
            .unwrap()
            .into();
        let recording_id: ritornel_contract::Id =
            serde_json::from_value::<ritornel_contract::RecordingId>(
                tracked["tracks"][0]["recordingId"].clone(),
            )
            .unwrap()
            .into();
        let other_tracked = hub_client
            .call_raw("sources.items", json!({"path": other_file}))
            .await
            .unwrap();
        let other_appearance: ritornel_contract::Id =
            serde_json::from_value::<ritornel_contract::TrackId>(
                other_tracked["tracks"][0]["trackId"].clone(),
            )
            .unwrap()
            .into();

        // Whatever plays goes on until it is told otherwise.
        desk_client
            .call_raw(
                "playback.set",
                json!({"commandId": CommandId::from(key()), "repeat": "one"}),
            )
            .await
            .unwrap();
        // Queue both tracks and play entry 0 so revision 1 is pulled into the
        // satellite's cache with no rating yet.
        desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![appearance.into(), other_appearance.into()],
                },
                start: Some(0),
                context: None,
                shuffle: Some(false),
            })
            .await
            .unwrap();
        let first_play = loop {
            let state = desk_client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing {
                break state;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(first_play.track.as_ref().and_then(|t| t.rating), None);
        let window = desk_client
            .call_raw("queue.window", json!({}))
            .await
            .unwrap();
        let entry0 = window["entries"][0]["entryId"].clone();
        let entry1 = window["entries"][1]["entryId"].clone();

        // Jump to entry 1 (keeping the queue live without calling play or stop).
        desk_client
            .call_raw(
                "playback.jump",
                json!({"commandId": CommandId::from(key()), "entryId": entry1}),
            )
            .await
            .unwrap();
        loop {
            let state = desk_client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing
                && state.entry_id.map(|id| json!(id)) == Some(entry1.clone())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        desk_client
            .call_raw(
                "playback.pause",
                json!({"commandId": CommandId::from(key())}),
            )
            .await
            .unwrap();

        // While the hub is online, both replace entry 0's audio file with
        // `a.id3v1.flac` (bumping its copy revision) AND update its rating.
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let replacement = fixtures.join("a.id3v1.flac");
        let replacement_size = std::fs::metadata(&replacement).unwrap().len();
        std::fs::copy(&replacement, &audio_file).unwrap();
        // Bump mtime so the scanner always treats the file as modified even within the same ms.
        let future = std::time::SystemTime::now() + Duration::from_secs(5);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&audio_file)
            .unwrap()
            .set_modified(future)
            .unwrap();
        let sources = hub_client
            .call_raw("sources.list", json!({}))
            .await
            .unwrap();
        let source_id: ritornel_contract::Id =
            serde_json::from_value::<ritornel_contract::SourceId>(
                sources["sources"][0]["sourceId"].clone(),
            )
            .unwrap()
            .into();
        hub_client.subscribe(&[Topic::Jobs]).await.unwrap();
        let job = hub_client
            .call::<LibraryScan>(&ScanStartParams {
                command_id: key().into(),
                source_id: source_id.into(),
            })
            .await
            .unwrap()
            .job;
        loop {
            if let Event::Jobs(event) = hub_client.next_event().await.unwrap().unwrap()
                && event.job.job_id == job.job_id
                && event.job.state.ended()
            {
                break;
            }
        }
        hub_client
            .call_raw(
                "library.setRating",
                json!({
                    "commandId": CommandId::from(key()),
                    "recordingId": RecordingId::from(recording_id),
                    "rating": 80,
                }),
            )
            .await
            .unwrap();

        // Jumping back to entry 0 while the hub is online must revalidate via
        // `HubCatalog::fetch`, picking up BOTH revision 2 and the new rating.
        desk_client
            .call_raw(
                "playback.jump",
                json!({"commandId": CommandId::from(key()), "entryId": entry0}),
            )
            .await
            .unwrap();
        let jumped = loop {
            let state = desk_client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing
                && state.entry_id.map(|id| json!(id)) == Some(entry0.clone())
            {
                break state;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(
            jumped.track.as_ref().and_then(|t| t.rating),
            Some(80),
            "jumping back to a cached track while online must refresh its rating from the hub"
        );
        let index_path = scratch
            .data_dir("desk")
            .join("cache")
            .join("audio-index.json");
        // Recorded once it has come whole, which its start did not wait for.
        loop {
            let index_json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&index_path).unwrap()).unwrap();
            let copies = index_json["copies"][appearance.to_string()]
                .as_array()
                .expect("cached copies for appearance");
            if copies.iter().any(|c| {
                c["revision"].as_i64().unwrap_or(0) >= 2
                    && c["sizeBytes"].as_u64() == Some(replacement_size)
            }) {
                break;
            }
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        drop(desk_client);
        drop(hub_client);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_view_handles_gone_rows_at_and_before_start_like_the_hub() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio");
        let extra = scratch.0.0.join("music").join("Somebody Else");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::copy(fixtures.join("a.retagged.flac"), extra.join("01.flac")).unwrap();
        let (hub, hub_client, desk, desk_client) = linked_player_at(&scratch, 1).await;
        let listed = desk_client.call::<TracksList>(&songs()).await.unwrap();
        assert!(listed.items.len() >= 2, "need at least two rows");
        let first_id = listed.items[0].track_id;
        let second_id = listed.items[1].track_id;

        // Retire row 0's source_item(s) on the hub so startTrackId returns NotFound.
        {
            let db =
                rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
            let retired = db
                .execute(
                    "UPDATE source_item SET retired_at_ms = 1
                     WHERE id IN (
                         SELECT a.source_item_id FROM placement a
                         JOIN track ta ON ta.id = a.track_id
                         WHERE ta.public_uuid = ?1
                     )",
                    [first_id.as_bytes()],
                )
                .unwrap();
            assert!(retired > 0);
            db.execute(
                "UPDATE track SET listed = 0, filed_title = NULL WHERE public_uuid = ?1",
                [first_id.as_bytes()],
            )
            .unwrap();
        }

        // Asking for a retired startTrackId returns NotFound, matching the hub.
        let gone_err = desk_client
            .call_raw(
                "playback.play",
                json!({
                    "commandId": CommandId::from(key()),
                    "source": {
                        "type": "query",
                        "collection": "tracks",
                        "startTrackId": first_id,
                    },
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&gone_err), Some(ErrorCode::NotFound));

        // Asking with the remaining track (`startTrackId: second_id`) plays it at queue index 0.
        desk_client
            .call_raw(
                "playback.play",
                json!({
                    "commandId": CommandId::from(key()),
                    "source": {
                        "type": "query",
                        "collection": "tracks",
                        "startTrackId": second_id,
                    },
                }),
            )
            .await
            .unwrap();
        let window = desk_client
            .call_raw("queue.window", json!({}))
            .await
            .unwrap();
        assert_eq!(window["currentIndex"], json!(0));
        assert_eq!(window["entries"][0]["track"]["trackId"], json!(second_id));

        drop(desk_client);
        drop(hub_client);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_timed_out_handoff_load_settles_via_immediate_probe_without_false_failure_or_leaked_journal()
 {
    use ritornel_contract::Response;
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut controller, tone) = move_hub(&scratch).await;
        let desk = start(&scratch, "desk").await;
        let id = desk.server_id();
        let c = client(&scratch, "desk", &desk).await;
        join(&c, &invite(&hub, &controller).await).await.unwrap();
        drop(c);
        desk.stop().await.unwrap();
        let (peer, mut requests) = scripted_peer(&scratch, &hub).await;
        wait_for_player(&mut controller, id).await;

        // Case 1: Load times out (peer drops the Load request without replying),
        // but target actually loaded it. Hub's immediate probe learns Loaded and
        // returns Done instead of reporting a false failure.
        let state = move_track(&controller, tone).await;
        let movement = json!({
            "commandId": CommandId::from(key()),
            "entryId": state["entryId"],
            "fromPlayerId": PlayerId::from(hub.server_id()),
            "toPlayerId": PlayerId::from(id),
        });
        let (moved, ()) = tokio::join!(controller.call_raw("playback.move", movement), async {
            let load = requests.recv().await.unwrap();
            assert_eq!(load.params.as_ref().unwrap()["type"], "load");
            assert!(load.params.as_ref().unwrap()["snapshot"].is_object());
            // Do not reply to Load; wait for the hub's immediate probe after STEP_WAIT.
            let probe = requests.recv().await.unwrap();
            assert_eq!(probe.params.as_ref().unwrap()["type"], "load");
            assert!(probe.params.as_ref().unwrap()["snapshot"].is_null());
            peer.respond(Response {
                id: Some(probe.id),
                outcome: Ok(json!({"type": "loaded"})),
            })
            .await
            .unwrap();
        });
        assert_eq!(moved.unwrap()["status"], "done");
        wait_empty(&controller).await;

        // Case 2: Load times out and target did NOT load it. Hub's immediate probe
        // fences the attempt (NotLoaded), forgets the journal, and returns Unavailable.
        let state2 = move_track(&controller, tone).await;
        let movement2 = json!({
            "commandId": CommandId::from(key()),
            "entryId": state2["entryId"],
            "fromPlayerId": PlayerId::from(hub.server_id()),
            "toPlayerId": PlayerId::from(id),
        });
        let (failed, ()) = tokio::join!(controller.call_raw("playback.move", movement2), async {
            let load = requests.recv().await.unwrap();
            assert_eq!(load.params.as_ref().unwrap()["type"], "load");
            assert!(load.params.as_ref().unwrap()["snapshot"].is_object());
            let probe = requests.recv().await.unwrap();
            assert_eq!(probe.params.as_ref().unwrap()["type"], "load");
            assert!(probe.params.as_ref().unwrap()["snapshot"].is_null());
            peer.respond(Response {
                id: Some(probe.id),
                outcome: Ok(json!({"type": "not_loaded"})),
            })
            .await
            .unwrap();
        });
        assert_eq!(code(&failed.unwrap_err()), Some(ErrorCode::Unavailable));
        let db = rusqlite::Connection::open(scratch.data_dir("hub").join("server.db")).unwrap();
        let leaked: i64 = db
            .query_row(
                "SELECT count(*) FROM command_receipt WHERE pending_move_json IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0, "probed NotLoaded must not leak a move journal");

        drop(peer);
        drop(controller);
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_handoff_journal_is_cleared_instead_of_wedging_future_moves() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut controller, tone) = move_hub(&scratch).await;
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let d = client(&scratch, "desk", &desk).await;
        join(&d, &invite(&hub, &controller).await).await.unwrap();
        wait_for_player(&mut controller, desk.server_id()).await;

        // Link a second real player (`away`), then take it offline so the hub
        // knows it as an away linked player (`ErrorCode::Unavailable`), not an
        // unlinked unknown ID (`ErrorCode::Unsupported`).
        let away = start_playing_with(&scratch, "away", 1, None).await;
        let away_id = away.server_id();
        let away_client = client(&scratch, "away", &away).await;
        join(&away_client, &invite(&hub, &controller).await)
            .await
            .unwrap();
        wait_for_player(&mut controller, away_id).await;
        drop(away_client);
        away.stop().await.unwrap();
        loop {
            let players = controller
                .call_raw("players.list", json!({}))
                .await
                .unwrap();
            if players["players"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["playerId"] == json!(PlayerId::from(away_id)) && p["reachable"] == false)
            {
                break;
            }
            tokio::task::yield_now().await;
        }

        let state = move_track(&controller, tone).await;
        // Inject a stale UNACCEPTED move journal (older than STALE_MOVE_AGE_MS)
        // targeting the known-but-offline player `away`.
        let stale_key = key();
        let stale_move = ritornel_contract::PlaybackMoveParams {
            command_id: stale_key.into(),
            from_player_id: hub.server_id().into(),
            to_player_id: away_id.into(),
            entry_id: key().into(),
        };
        let stale_journal = ritornel_playback::PendingMove {
            movement: stale_move,
            handoff_id: key().into(),
            created_at_ms: 1_000,
        };
        {
            #[derive(Debug)]
            struct OldClock(i64);
            impl ritornel_engine::Clock for OldClock {
                fn now_ms(&self) -> i64 {
                    self.0
                }
            }
            let old_clock = Arc::new(OldClock(1_000));
            let store = ritornel_engine::ServerStore::open(
                &scratch.data_dir("hub").join("server.db"),
                old_clock,
                Arc::new(OsEntropy),
            )
            .unwrap();
            let fp = ritornel_engine::Fingerprint::of(
                "playback.move",
                &serde_json::to_vec(&stale_move).unwrap(),
            );
            ritornel_playback::begin_move(
                &store,
                ritornel_engine::Command {
                    id: stale_key,
                    fingerprint: fp,
                },
            )
            .unwrap();
            ritornel_playback::expect_load(&store, stale_journal).unwrap();
        }

        // A new move from hub to desk clears the stale unaccepted journal and succeeds.
        let fresh = json!({
            "commandId": CommandId::from(key()),
            "entryId": state["entryId"],
            "fromPlayerId": PlayerId::from(hub.server_id()),
            "toPlayerId": PlayerId::from(desk.server_id()),
        });
        let receipt = controller.call_raw("playback.move", fresh).await.unwrap();
        assert_eq!(receipt["status"], "done");
        wait_empty(&controller).await;

        let db = rusqlite::Connection::open(scratch.data_dir("hub").join("server.db")).unwrap();
        let remaining: i64 = db
            .query_row(
                "SELECT count(*) FROM command_receipt
                 WHERE command_uuid = ?1 AND pending_move_json IS NOT NULL",
                [stale_key.as_bytes()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "stale move journal should have been cleared");

        drop(d);
        drop(controller);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_done_handoff_journal_never_ages_out_and_releases_source_on_reconnect() {
    use ritornel_contract::{Request, Response, RpcError};
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut controller, tone) = move_hub(&scratch).await;
        let hub_id = hub.server_id();
        let desk = start(&scratch, "desk").await;
        let desk_id = desk.server_id();
        let d = client(&scratch, "desk", &desk).await;
        join(&d, &invite(&hub, &controller).await).await.unwrap();
        drop(d);
        desk.stop().await.unwrap();

        let (peer, mut requests) = scripted_peer(&scratch, &hub).await;
        wait_for_player(&mut controller, desk_id).await;
        let respond = async |c: &Client, r: Request, outcome| {
            c.respond(Response {
                id: Some(r.id),
                outcome,
            })
            .await
            .unwrap()
        };

        // Capture a real HandoffSnapshot from the hub via a refused outbound move.
        let entry_id = move_track(&controller, tone).await["entryId"].clone();
        let outbound = json!({
            "commandId": CommandId::from(key()),
            "entryId": entry_id,
            "fromPlayerId": PlayerId::from(hub_id),
            "toPlayerId": PlayerId::from(desk_id),
        });
        let (refused, snapshot) =
            tokio::join!(controller.call_raw("playback.move", outbound), async {
                let r = requests.recv().await.unwrap();
                let snapshot = r.params.as_ref().unwrap()["snapshot"].clone();
                respond(
                    &peer,
                    r,
                    Err(RpcError::new(ErrorCode::Invalid, "capture snapshot")),
                )
                .await;
                snapshot
            });
        assert_eq!(code(&refused.unwrap_err()), Some(ErrorCode::Invalid));

        // Now move inbound from `desk` to `hub`: hub loads locally and marks the
        // move `Done`, then attempts Release. Drop `peer` before answering Release.
        let move_key = key();
        let inbound = json!({
            "commandId": CommandId::from(move_key),
            "entryId": entry_id,
            "fromPlayerId": PlayerId::from(desk_id),
            "toPlayerId": PlayerId::from(hub_id),
        });
        let (moved, ()) = tokio::join!(controller.call_raw("playback.move", inbound), async {
            loop {
                let r = requests.recv().await.unwrap();
                if r.params.as_ref().unwrap()["type"] == "take" {
                    respond(&peer, r, Ok(json!({"type": "taken", "snapshot": snapshot}))).await;
                    break;
                }
                respond(&peer, r, Ok(json!({"type": "not_loaded"}))).await;
            }
        });
        assert_eq!(moved.unwrap()["status"], "done");
        loop {
            let r = requests.recv().await.unwrap();
            if r.params.as_ref().unwrap()["type"] == "release" {
                break;
            }
            respond(&peer, r, Ok(json!({"type": "not_loaded"}))).await;
        }
        drop(peer);
        drop(controller);
        hub.stop().await.unwrap();

        // Age the confirmed `Done` journal far past STALE_MOVE_AGE_MS.
        {
            let db = rusqlite::Connection::open(scratch.data_dir("hub").join("server.db")).unwrap();
            let raw: String = db
                .query_row(
                    "SELECT pending_move_json FROM command_receipt
                     WHERE command_uuid = ?1 AND pending_move_json IS NOT NULL",
                    [move_key.as_bytes()],
                    |r| r.get(0),
                )
                .unwrap();
            let mut parsed: ritornel_playback::PendingMove = serde_json::from_str(&raw).unwrap();
            parsed.created_at_ms = 1_000;
            db.execute(
                "UPDATE command_receipt SET pending_move_json = ?2 WHERE command_uuid = ?1",
                (move_key.as_bytes(), serde_json::to_string(&parsed).unwrap()),
            )
            .unwrap();
        }

        // Restart hub while `desk` remains offline.
        let hub = start_playing_with(&scratch, "hub", 1, None).await;
        let mut controller = client(&scratch, "hub", &hub).await;

        // An overlapping move involving `desk` must return Unavailable (busy)
        // rather than dropping the confirmed `Done` journal.
        let blocked = controller
            .call_raw(
                "playback.move",
                json!({
                    "commandId": CommandId::from(key()),
                    "fromPlayerId": PlayerId::from(hub_id),
                    "toPlayerId": PlayerId::from(desk_id),
                    "entryId": entry_id,
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&blocked), Some(ErrorCode::Unavailable));
        let still_there: i64 =
            rusqlite::Connection::open(scratch.data_dir("hub").join("server.db"))
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM command_receipt
                     WHERE command_uuid = ?1 AND pending_move_json IS NOT NULL",
                    [move_key.as_bytes()],
                    |r| r.get(0),
                )
                .unwrap();
        assert_eq!(
            still_there, 1,
            "confirmed Done handoff journal must never age out while source is offline"
        );

        // Reconnect `desk`: hub reconciles and sends Release, then clears the journal.
        let (peer, mut requests) = scripted_peer(&scratch, &hub).await;
        wait_for_player(&mut controller, desk_id).await;
        loop {
            let release = requests.recv().await.unwrap();
            if release.params.as_ref().unwrap()["type"] == "release" {
                assert_eq!(
                    release.params.as_ref().unwrap()["movement"]["commandId"],
                    json!(CommandId::from(move_key))
                );
                respond(&peer, release, Ok(json!({"type": "released"}))).await;
                break;
            }
            respond(&peer, release, Ok(json!({"type": "not_loaded"}))).await;
        }
        loop {
            let left: i64 = rusqlite::Connection::open(scratch.data_dir("hub").join("server.db"))
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM command_receipt
                     WHERE command_uuid = ?1 AND pending_move_json IS NOT NULL",
                    [move_key.as_bytes()],
                    |r| r.get(0),
                )
                .unwrap();
            if left == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }

        drop(peer);
        drop(controller);
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test]
#[cfg(feature = "portable-sync")]
async fn a_satellite_hands_every_devices_call_to_its_hub_but_the_one_that_names_a_folder() {
    use ritornel_client::contract::methods::{
        DevicesAddFolder, DevicesForget, DevicesGet, DevicesList, DevicesSet, DevicesSync, JobsGet,
    };
    use ritornel_client::contract::{
        AddDeviceFolderParams, DeviceParams, DeviceSyncParams, JobGetParams, NoParams,
    };
    use ritornel_client::contract::{DeviceActivity, DeviceId, SyncRuleId};

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut hub_client, desk, mut desk_client) = two(&scratch).await;
        scan(&scratch, &mut hub_client).await;
        let invite = invite_with_role(&hub, &hub_client, Some(TokenRole::Personal)).await;
        join(&desk_client, &invite).await.unwrap();
        let folder = scratch.data_dir("car");
        std::fs::create_dir_all(&folder).unwrap();
        let add = AddDeviceFolderParams {
            command_id: key().into(),
            path: folder.to_str().unwrap().to_owned(),
            name: "The car".to_owned(),
            purpose: None,
        };
        // It is the one call that names a path on the server called.
        let refused = desk_client
            .call::<DevicesAddFolder>(&add)
            .await
            .unwrap_err();
        assert_eq!(code(&refused), Some(ErrorCode::Unsupported));
        desk_client.subscribe(&[Topic::Devices]).await.unwrap();
        let device_id = hub_client
            .call::<DevicesAddFolder>(&add)
            .await
            .unwrap()
            .device
            .device_id;
        let list = desk_client.call::<DevicesList>(&NoParams {}).await.unwrap();
        assert_eq!(list.devices.len(), 1);
        assert_eq!(
            list.devices[0].connection.host_server_id,
            Some(Into::into(hub.server_id()))
        );
        let get = async |client: &Client| {
            client
                .call::<DevicesGet>(&DeviceParams { device_id })
                .await
                .unwrap()
        };
        let read = async |client: &Client| loop {
            let found = get(client).await;
            if found.device.activity == DeviceActivity::Idle
                && found.device.connection.attached
                && found.plan.is_some()
            {
                return found;
            }
            // sleep: the hub reads the folder, which says nothing here.
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        // Where it is on the hub is shown on the hub alone.
        let found = read(&desk_client).await;
        assert_eq!(found.facts.path, None);
        let shown = get(&hub_client).await.facts.path.unwrap();
        assert_eq!(
            Path::new(&shown).canonicalize().unwrap(),
            folder.canonicalize().unwrap()
        );
        let set = serde_json::from_value(serde_json::json!({
            "commandId": CommandId::from(key()), "deviceId": DeviceId::from(device_id),
            "rules": [{
                "syncRuleId": SyncRuleId::from(key()), "role": "in_order", "list": "tracks",
                "query": {},
                "unit": "tracks",
            }],
        }))
        .unwrap();
        desk_client.call::<DevicesSet>(&set).await.unwrap();
        let plan = read(&desk_client).await.plan.unwrap();
        let started = desk_client
            .call::<DevicesSync>(&DeviceSyncParams {
                command_id: key().into(),
                device_id,
                plan_revision: plan.plan_revision,
                begin_again: true,
                accept_cut: false,
                skip_retags: false,
            })
            .await
            .unwrap();
        // Its job and its events are the hub's, and reach the satellite.
        loop {
            let job = desk_client
                .call::<JobsGet>(&JobGetParams {
                    job_id: started.job.job_id,
                })
                .await
                .unwrap()
                .job;
            if job.state.ended() {
                break;
            }
            // sleep: between looks at the job.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        loop {
            if let Event::Devices(event) = desk_client.next_event().await.unwrap().unwrap() {
                assert_eq!(event.device_id, device_id);
                break;
            }
        }
        let run = read(&desk_client).await.run.unwrap();
        assert_eq!(run.sync_run_id, started.sync_run_id);
        assert!(run.outcome.is_some());
        assert!(folder.join(".ritornel/root.json").exists());
        let forget = serde_json::from_value(serde_json::json!({
            "commandId": CommandId::from(key()), "deviceId": DeviceId::from(device_id),
        }))
        .unwrap();
        desk_client.call::<DevicesForget>(&forget).await.unwrap();
        assert!(
            hub_client
                .call::<DevicesList>(&NoParams {})
                .await
                .unwrap()
                .devices
                .is_empty()
        );
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellites_descriptor_tracks_hub_versions_capabilities_and_clears_when_hub_is_away() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, mut desk_client) = linked(&scratch).await;
        desk_client.subscribe(&[Topic::Servers]).await.unwrap();
        // Force the uplink to greet the hub so its descriptor is cached.
        desk_client
            .call::<LibraryStats>(&NoParams {})
            .await
            .unwrap();

        let hello = HelloParams {
            presence: None,
            name: "capability-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
        };
        let connected = desk_client.hello(&hello).await.unwrap();
        assert_eq!(connected.server.role, ServerRole::Satellite);
        assert_eq!(connected.hub_contract_version, Some(CONTRACT_VERSION));
        assert_eq!(
            connected.hub_min_contract_version,
            Some(MIN_CONTRACT_VERSION)
        );
        let hub_caps = connected.hub_capabilities.as_ref().unwrap();
        assert!(
            hub_caps.iter().any(|c| c == capability::LINK),
            "{hub_caps:?}"
        );
        assert!(connected.hub_permissions.is_some());
        assert!(desk_client.can::<LibraryStats>());
        assert!(desk_client.can::<LinkManage>());
        assert!(!desk_client.can::<SourcesAdd>());
        assert!(
            desk_client.can_feature(ritornel_contract::Capability::Devices)
                == cfg!(feature = "portable-sync")
        );
        assert!(
            desk_client.can_feature(ritornel_contract::Capability::Lastfm)
                == cfg!(feature = "lastfm")
        );

        // Stop the hub: the open client's cached descriptor clears via the
        // `servers` event without calling `server.hello` again.
        let port = hub.endpoint().port();
        drop(hub_client);
        hub.stop().await.unwrap();
        hub_answers(&mut desk_client, false).await;

        let away = desk_client.descriptor().unwrap();
        assert_eq!(away.hub_contract_version, None);
        assert_eq!(away.hub_min_contract_version, None);
        assert_eq!(away.hub_capabilities, None);
        assert_eq!(away.hub_permissions, None);
        assert!(!desk_client.can::<LibraryStats>());
        assert!(!desk_client.can_feature(ritornel_contract::Capability::Devices));
        assert!(desk_client.can::<LinkManage>());

        // A second client that says hello while the hub is away and subscribes
        // only after the hub recovers still picks up the live hub snapshot from
        // `events.subscribe` without calling `server.hello` again.
        let late_online = client(&scratch, "desk", &desk).await;
        assert!(!late_online.can::<LibraryStats>());
        assert!(!late_online.can_feature(ritornel_contract::Capability::Devices));

        // Restart the hub on the same port: the open client refreshes its
        // cached descriptor via `servers` without another `server.hello`.
        let hub = restart_hub(&scratch, port).await;
        hub_answers(&mut desk_client, true).await;
        let back = desk_client.descriptor().unwrap();
        assert_eq!(back.hub_contract_version, Some(CONTRACT_VERSION));
        assert_eq!(back.hub_min_contract_version, Some(MIN_CONTRACT_VERSION));
        assert!(back.hub_capabilities.is_some());
        assert!(back.hub_permissions.is_some());
        assert!(desk_client.can::<LibraryStats>());
        assert!(
            desk_client.can_feature(ritornel_contract::Capability::Devices)
                == cfg!(feature = "portable-sync")
        );

        // Now `late_online` subscribes after the hub already came back.
        late_online.subscribe(&[Topic::Servers]).await.unwrap();
        assert!(late_online.can::<LibraryStats>());
        assert!(
            late_online.can_feature(ritornel_contract::Capability::Devices)
                == cfg!(feature = "portable-sync")
        );
        assert_eq!(
            late_online.descriptor().unwrap().hub_contract_version,
            Some(CONTRACT_VERSION)
        );

        // And the inverse: a client that says hello while the hub is online,
        // then subscribes after the hub goes away, drops forwarded features at once.
        let late_away = client(&scratch, "desk", &desk).await;
        assert!(late_away.can::<LibraryStats>());
        hub.stop().await.unwrap();
        hub_answers(&mut desk_client, false).await;
        late_away.subscribe(&[Topic::Servers]).await.unwrap();
        assert!(!late_away.can::<LibraryStats>());
        assert!(!late_away.can_feature(ritornel_contract::Capability::Devices));
        assert_eq!(late_away.descriptor().unwrap().hub_contract_version, None);

        desk.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_hello_refuses_as_unsupported_and_malformed_link_preserves_invite() {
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

        // A pre-v14 client calling `server.hello` without `minContractVersion`
        // gets `unsupported` with `contractVersion` rather than a parse error.
        let token = std::fs::read_to_string(scratch.data_dir("hub").join("credential")).unwrap();
        let raw = Client::connect(hub.endpoint(), &Credential::new(token))
            .await
            .unwrap();
        let legacy_hello = raw
            .call_raw(
                "server.hello",
                serde_json::json!({
                    "name": "legacy",
                    "kind": "cli",
                    "version": "0.1.0",
                    "contractVersion": MIN_CONTRACT_VERSION - 1,
                }),
            )
            .await
            .unwrap_err();
        let ritornel_client::Error::Call(error) = legacy_hello else {
            panic!("expected RPC error, got {legacy_hello:?}");
        };
        assert_eq!(error.kind(), ErrorCode::Unsupported);
        assert_eq!(error.data.details["contractVersion"], CONTRACT_VERSION);

        // A malformed `POST /v1/link` body over TLS (here missing
        // `minContractVersion`, or with a floor that is not a number or is
        // above its version) returns 400 Bad Request without burning the
        // invite, and one advertising only versions below the floor 409.
        let link = invite(&hub, &hub_client).await;
        let parsed = InviteLink::parse(&link).unwrap();
        let below = MIN_CONTRACT_VERSION - 1;
        for (range, status) in [
            (
                serde_json::json!({ "contractVersion": CONTRACT_VERSION }),
                400,
            ),
            (serde_json::json!({ "contractVersion": below }), 409),
            (
                serde_json::json!({ "contractVersion": below, "minContractVersion": "bad" }),
                400,
            ),
            (
                serde_json::json!({ "contractVersion": below, "minContractVersion": below + 1 }),
                400,
            ),
        ] {
            let mut malformed_body = serde_json::json!({
                "secret": hex::encode(&parsed.secret),
                "serverId": ServerId::from(key()),
                "name": "malformed-sat",
                "publicKey": hex::encode(&[0x44u8; 32]),
                "proof": hex::encode(&[0x55u8; 64]),
            });
            malformed_body
                .as_object_mut()
                .unwrap()
                .extend(range.as_object().unwrap().clone());
            let answer = ritornel_client::post_over(
                tls(&hub).await,
                hub.endpoint(),
                route::LINK,
                None,
                &malformed_body,
            )
            .await
            .unwrap();
            assert_eq!(
                answer.status,
                status,
                "{}",
                String::from_utf8_lossy(&answer.body)
            );
        }

        // Invite still works for a real satellite afterwards.
        let (ok_status, ok_body) = post(&hub, &request(&parsed, key(), 7)).await;
        assert_eq!(ok_status, 200, "{ok_body}");

        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn satellite_ratings_set_updates_playing_track_stars() {
    bounded(async {
        let scratch = Scratch::new();
        let hub = start(&scratch, "hub").await;
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan_folder(&mut hub_client, &album(&scratch.0)).await;
        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let mut desk_client = client(&scratch, "desk", &desk).await;
        let invited = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: None,
                permissions: Some(vec![
                    Permission::LibraryRead,
                    Permission::LibraryWrite,
                    Permission::StatusRead,
                ]),
            })
            .await
            .unwrap()
            .link;
        join(&desk_client, &invited.into_inner()).await.unwrap();
        desk_client.subscribe(&[Topic::Playback]).await.unwrap();

        let song = hub_client.call::<TracksList>(&songs()).await.unwrap().items[0].clone();
        desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![song.track_id],
                },
                start: Some(0),
                context: None,
                shuffle: None,
            })
            .await
            .unwrap();
        loop {
            let state = desk_client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            if state.status == PlaybackStatus::Playing {
                assert_eq!(state.track.as_ref().and_then(|t| t.rating), None);
                break;
            }
            tokio::task::yield_now().await;
        }

        // Rate the playing track through the satellite; the forwarded write must
        // wake the satellite player actor to refresh the playing track's stars.
        desk_client
            .call::<LibrarySetRating>(&RatingSetParams {
                command_id: key().into(),
                recording_id: song.recording_id,
                rating: Some(80),
            })
            .await
            .unwrap();
        loop {
            if let Event::Playback(ev) = desk_client.next_event().await.unwrap().unwrap()
                && ev.state.track.as_ref().and_then(|t| t.rating) == Some(80)
            {
                break;
            }
        }
        let after = desk_client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        assert_eq!(after.track.as_ref().and_then(|t| t.rating), Some(80));

        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn satellite_query_from_hub_resolves_merged_start_track_successor() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked_player_at(&scratch, 1).await;
        add_view_rows(&scratch, 1);

        let listed = hub_client.call::<TracksList>(&songs()).await.unwrap();
        assert!(listed.items.len() >= 2);
        let successor_track = listed
            .items
            .iter()
            .find(|s| {
                !s.title
                    .as_deref()
                    .unwrap_or_default()
                    .starts_with("A fixture")
            })
            .unwrap()
            .track_id;
        let old_track = listed
            .items
            .iter()
            .find(|s| s.track_id != successor_track)
            .unwrap()
            .track_id;
        {
            let db =
                rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
            db.execute(
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (
                   (SELECT id FROM track WHERE public_uuid = ?1),
                   'track',
                   (SELECT id FROM track WHERE public_uuid = ?2),
                   (SELECT rev + 1 FROM library_meta WHERE id = 1)
                 )",
                [
                    ritornel_contract::Id::from(old_track).as_bytes(),
                    ritornel_contract::Id::from(successor_track).as_bytes(),
                ],
            )
            .unwrap();
            db.execute(
                "UPDATE track
                 SET listed = 0,
                     filed_title = NULL,
                     rev = (SELECT rev + 1 FROM library_meta WHERE id = 1)
                 WHERE public_uuid = ?1",
                [ritornel_contract::Id::from(old_track).as_bytes()],
            )
            .unwrap();
            db.execute(
                "UPDATE library_meta
                 SET catalog_revision = catalog_revision + 1,
                     projected_catalog_revision = catalog_revision + 1
                 WHERE id = 1",
                [],
            )
            .unwrap();
        }

        let changed = desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Query {
                    collection: QueryCollection::Tracks,
                    sort: None,
                    filter: None,
                    text: None,
                    start_track_id: Some(old_track),
                },
                start: None,
                context: None,
                shuffle: Some(false),
            })
            .await
            .unwrap();
        let window = desk_client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        let current = window
            .entries
            .iter()
            .find(|e| Some(e.entry_id) == changed.entry_id)
            .expect("started entry in queue");
        assert_eq!(current.track.track_id, successor_track);

        drop(desk_client);
        drop(hub_client);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn routed_tracks_retry_after_retirement_replays_original_receipt() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut controller, desk, local) = linked_player_at(&scratch, 1).await;
        let target = desk.server_id();
        wait_for_player(&mut controller, target).await;
        add_view_rows(&scratch, 1);

        let listed = controller.call::<TracksList>(&songs()).await.unwrap();
        let track_ids: Vec<_> = listed.items.iter().take(2).map(|s| s.track_id).collect();
        assert_eq!(track_ids.len(), 2);

        let cmd = CommandId::from(key());
        let play = json!({
            "playerId": PlayerId::from(target),
            "commandId": cmd,
            "source": {
                "type": "tracks",
                "trackIds": track_ids,
            },
            "start": 0,
        });
        let first_receipt = controller
            .call_raw("playback.play", play.clone())
            .await
            .unwrap();

        // Simulate dropped reply + session reconnect (fresh session without in-memory
        // rewrites cache) + track retirement on the hub before the controller retries.
        drop(controller);
        {
            let db =
                rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
            let retired = db
                .execute(
                    "UPDATE source_item SET retired_at_ms = 1
                     WHERE id IN (
                       SELECT p.source_item_id FROM placement p
                       JOIN track t ON t.id = p.track_id
                       WHERE t.public_uuid = ?1
                     )",
                    [ritornel_contract::Id::from(track_ids[0]).as_bytes()],
                )
                .unwrap();
            assert!(retired >= 1);
        }

        let reconnected = client(&scratch, "hub", &hub).await;
        let retry_receipt = reconnected.call_raw("playback.play", play).await.unwrap();
        assert_eq!(retry_receipt, first_receipt);

        // Different params with the same commandId must still be rejected.
        let mismatched = reconnected
            .call_raw(
                "playback.play",
                json!({
                    "playerId": PlayerId::from(target),
                    "commandId": cmd,
                    "source": {
                        "type": "tracks",
                        "trackIds": [track_ids[1]],
                    },
                    "start": 0,
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&mismatched), Some(ErrorCode::IdempotencyMismatch));

        drop(reconnected);
        drop(local);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn satellite_query_from_hub_multi_page_rated_at_least_tracks_consistent_queue() {
    use ritornel_client::contract::{FILTER_VERSION, Filter, Predicate};
    use std::collections::HashSet;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked_player_at(&scratch, 1).await;
        let initial = hub_client.call::<TracksList>(&songs()).await.unwrap();
        let recordings: HashSet<_> = initial.items.iter().map(|s| s.recording_id).collect();
        for recording_id in recordings {
            hub_client
                .call::<LibrarySetRating>(&RatingSetParams {
                    command_id: key().into(),
                    recording_id,
                    rating: Some(90),
                })
                .await
                .unwrap();
        }
        add_view_rows(&scratch, 520);

        let rated_filter = Filter {
            version: FILTER_VERSION,
            predicate: Predicate::RatedAtLeast { rating: 80 },
        };
        let rated_page = hub_client
            .call::<TracksList>(&ListParams {
                filter: Some(rated_filter.clone()),
                limit: Some(500),
                ..ListParams::default()
            })
            .await
            .unwrap();
        assert!(rated_page.total >= 520);

        desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Query {
                    collection: QueryCollection::Tracks,
                    sort: None,
                    filter: Some(rated_filter),
                    text: None,
                    start_track_id: None,
                },
                start: Some(0),
                context: None,
                shuffle: Some(false),
            })
            .await
            .unwrap();

        let window = desk_client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: Some(50),
                order: None,
            })
            .await
            .unwrap();
        assert_eq!(window.total, rated_page.total);

        drop(desk_client);
        drop(hub_client);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn routed_query_retry_across_reconnect_and_cache_eviction_replays_receipt() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut controller, desk, local) = linked_player_at(&scratch, 1).await;
        let target = desk.server_id();
        wait_for_player(&mut controller, target).await;
        add_view_rows(&scratch, 3);

        let listed = controller.call::<TracksList>(&songs()).await.unwrap();
        let fixture_ids: Vec<_> = listed
            .items
            .iter()
            .filter(|s| {
                s.title
                    .as_deref()
                    .unwrap_or_default()
                    .starts_with("A fixture")
            })
            .map(|s| s.track_id)
            .collect();
        assert_eq!(fixture_ids.len(), 3);
        let keep = listed
            .items
            .iter()
            .find(|s| !fixture_ids.contains(&s.track_id))
            .expect("non-fixture track")
            .track_id;

        let retire_track = |track_id: TrackId| {
            let db =
                rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
            let retired = db
                .execute(
                    "UPDATE source_item SET retired_at_ms = 1
                     WHERE id IN (
                       SELECT p.source_item_id FROM placement p
                       JOIN track t ON t.id = p.track_id
                       WHERE t.public_uuid = ?1
                     )",
                    [ritornel_contract::Id::from(track_id).as_bytes()],
                )
                .unwrap();
            assert!(retired >= 1);
        };

        async fn evict_rewrite_cache(c: &Client, target: Id, keep: TrackId) {
            use serde_json::json;

            for _ in 0..33 {
                let err = c
                    .call_raw(
                        "queue.edit",
                        json!({
                            "type": "add",
                            "playerId": PlayerId::from(target),
                            "commandId": CommandId::from(key()),
                            "source": { "type": "tracks", "trackIds": [keep] },
                            "place": { "type": "end" },
                            "expectedRevision": 999_999,
                        }),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(code(&err), Some(ErrorCode::Conflict));
            }
        }

        let track_set = |ids: &[TrackId]| {
            json!({
                "version": 1,
                "where": { "type": "tracks", "trackIds": ids },
            })
        };

        // Case 1: `startTrackId` track is retired after rewrite-cache eviction and reconnect.
        let cmd1 = CommandId::from(key());
        let play1 = json!({
            "playerId": PlayerId::from(target),
            "commandId": cmd1,
            "source": {
                "type": "query",
                "collection": "tracks",
                "filter": track_set(&fixture_ids),
                "startTrackId": fixture_ids[0],
            },
        });
        let first_1 = controller
            .call_raw("playback.play", play1.clone())
            .await
            .unwrap();
        drop(controller);
        retire_track(fixture_ids[0]);
        let c1 = client(&scratch, "hub", &hub).await;
        evict_rewrite_cache(&c1, target, keep).await;
        let retry_1 = c1.call_raw("playback.play", play1).await.unwrap();
        assert_eq!(retry_1, first_1);

        // Case 2: query re-resolves fewer tracks after eviction and reconnect;
        // `commandFingerprint` still replays the original receipt even when all
        // remaining tracks later retire (`ListError::NotFound`), and mutated query
        // params with the same commandId fail with IdempotencyMismatch.
        let cmd2 = CommandId::from(key());
        let play2 = json!({
            "playerId": PlayerId::from(target),
            "commandId": cmd2,
            "source": {
                "type": "query",
                "collection": "tracks",
                "filter": track_set(&fixture_ids[1..]),
            },
            "start": 0,
        });
        let first_2 = c1.call_raw("playback.play", play2.clone()).await.unwrap();
        drop(c1);
        retire_track(fixture_ids[1]);
        let c2 = client(&scratch, "hub", &hub).await;
        evict_rewrite_cache(&c2, target, keep).await;
        let retry_2 = c2.call_raw("playback.play", play2.clone()).await.unwrap();
        assert_eq!(retry_2, first_2);

        retire_track(fixture_ids[2]);
        let c3 = client(&scratch, "hub", &hub).await;
        evict_rewrite_cache(&c3, target, keep).await;
        let retry_empty = c3.call_raw("playback.play", play2).await.unwrap();
        assert_eq!(retry_empty, first_2);

        let mismatch = c3
            .call_raw(
                "playback.play",
                json!({
                    "playerId": PlayerId::from(target),
                    "commandId": cmd2,
                    "source": {
                        "type": "query",
                        "collection": "tracks",
                        "filter": track_set(&fixture_ids[2..]),
                    },
                    "start": 0,
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&mismatch), Some(ErrorCode::IdempotencyMismatch));

        // Case 3: `sort: plays` retry after rewrite-cache eviction still replays
        // stored satellite receipt while hub is rebuilding history.
        let cmd3 = CommandId::from(key());
        let play3 = json!({
            "playerId": PlayerId::from(target),
            "commandId": cmd3,
            "source": {
                "type": "query",
                "collection": "tracks",
                "sort": "plays",
                "filter": track_set(&[keep]),
            },
            "start": 0,
        });
        let first_3 = c3.call_raw("playback.play", play3.clone()).await.unwrap();
        drop(c3);
        let hub_db =
            rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
        hub_db
            .execute(
                "UPDATE library_meta SET history_rebuild_pending = 1 WHERE id = 1",
                [],
            )
            .unwrap();
        drop(hub_db);
        let c4 = client(&scratch, "hub", &hub).await;
        evict_rewrite_cache(&c4, target, keep).await;
        let retry_3 = c4.call_raw("playback.play", play3).await.unwrap();
        assert_eq!(retry_3, first_3);
        let fresh_err = c4
            .call_raw(
                "playback.play",
                json!({
                    "playerId": PlayerId::from(target),
                    "commandId": CommandId::from(key()),
                    "source": {
                        "type": "query",
                        "collection": "tracks",
                        "sort": "plays",
                        "filter": track_set(&[keep]),
                    },
                    "start": 0,
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&fresh_err), Some(ErrorCode::Unavailable));

        drop(c2);
        drop(c4);
        drop(local);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn routed_query_20000_retry_after_eviction_and_growth_replays_receipt() {
    use serde_json::json;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, mut controller, desk, local) = linked_player_at(&scratch, 1).await;
        let target = desk.server_id();
        wait_for_player(&mut controller, target).await;
        let initial = controller.call::<TracksList>(&songs()).await.unwrap();
        let keep = initial.items[0].track_id;
        add_view_rows(&scratch, 20_000 - initial.total);
        assert_eq!(
            controller.call::<TracksList>(&songs()).await.unwrap().total,
            20_000
        );

        let cmd = CommandId::from(key());
        let play = json!({
            "playerId": PlayerId::from(target),
            "commandId": cmd,
            "source": { "type": "query", "collection": "tracks" },
            "start": 0,
        });
        let first_receipt = controller
            .call_raw("playback.play", play.clone())
            .await
            .unwrap();

        // Drop session + evict rewrite cache, then grow catalog past 20,000.
        drop(controller);
        add_view_rows(&scratch, 1);
        assert_eq!(
            client(&scratch, "hub", &hub)
                .await
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .total,
            20_001
        );
        let reconnected = client(&scratch, "hub", &hub).await;
        for _ in 0..33 {
            let err = reconnected
                .call_raw(
                    "queue.edit",
                    json!({
                        "type": "add",
                        "playerId": PlayerId::from(target),
                        "commandId": CommandId::from(key()),
                        "source": { "type": "tracks", "trackIds": [keep] },
                        "place": { "type": "end" },
                        "expectedRevision": 999_999,
                    }),
                )
                .await
                .unwrap_err();
            assert_eq!(code(&err), Some(ErrorCode::Conflict));
        }

        // Retry with same commandId must replay the stored receipt from satellite.
        let retry_receipt = reconnected.call_raw("playback.play", play).await.unwrap();
        assert_eq!(retry_receipt, first_receipt);

        // A fresh commandId against the 20,001-track query is still refused as invalid.
        let fresh = reconnected
            .call_raw(
                "playback.play",
                json!({
                    "playerId": PlayerId::from(target),
                    "commandId": CommandId::from(key()),
                    "source": { "type": "query", "collection": "tracks" },
                    "start": 0,
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(code(&fresh), Some(ErrorCode::Invalid));

        drop(reconnected);
        drop(local);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn as_of_ms_pins_added_within_boundary_across_pages_and_locate() {
    use ritornel_client::contract::methods::TracksLocate;
    use ritornel_client::contract::{
        FILTER_VERSION, Filter, Predicate, TrackLocateTarget, TracksLocateParams,
    };
    use ritornel_engine::Clock as _;

    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked_player_at(&scratch, 1).await;
        add_view_rows(&scratch, 520);
        let target_song = hub_client
            .call::<TracksList>(&ListParams {
                limit: Some(1),
                ..ListParams::default()
            })
            .await
            .unwrap()
            .items[0]
            .clone();

        // Pin exact `as_of_ms` on `tracks.list` and `tracks.locate` at the 1-day cutoff.
        let boundary_added_ms: i64 = 1_000_000_000;
        {
            let db =
                rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
            db.execute(
                "UPDATE track SET display_added_at_ms = ?1",
                [boundary_added_ms],
            )
            .unwrap();
        }
        let filter = Filter {
            version: FILTER_VERSION,
            predicate: Predicate::AddedWithin { days: 1 },
        };
        let pinned_as_of = boundary_added_ms + 86_400_000;
        let page1 = hub_client
            .call::<TracksList>(&ListParams {
                filter: Some(filter.clone()),
                offset: 0,
                limit: Some(500),
                as_of_at_ms: Some(pinned_as_of),
                ..ListParams::default()
            })
            .await
            .unwrap();
        assert!(page1.total >= 520);
        let located = hub_client
            .call::<TracksLocate>(&TracksLocateParams {
                text: None,
                filter: Some(filter.clone()),
                sort: None,
                as_of_at_ms: Some(pinned_as_of),
                target: TrackLocateTarget::Track {
                    track_id: target_song.track_id,
                },
            })
            .await
            .unwrap();
        assert_eq!(located.index, Some(0));
        assert_eq!(located.total, page1.total);

        // Also exercise multi-page `query_from_hub` with `AddedWithin` + `startTrackId`
        // (satellite sends pinned `asOfMs` across both `tracks.list` pages and `locate`).
        let recent_ms = SystemClock.now_ms() - 10_000;
        {
            let db =
                rusqlite::Connection::open(scratch.data_dir("hub").join("library.db")).unwrap();
            db.execute("UPDATE track SET display_added_at_ms = ?1", [recent_ms])
                .unwrap();
        }
        desk_client
            .call::<PlaybackPlay>(&PlaybackPlayParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Query {
                    collection: QueryCollection::Tracks,
                    sort: None,
                    filter: Some(filter),
                    text: None,
                    start_track_id: Some(target_song.track_id),
                },
                start: None,
                context: None,
                shuffle: Some(false),
            })
            .await
            .unwrap();
        let window = desk_client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: Some(10),
                order: None,
            })
            .await
            .unwrap();
        assert_eq!(window.total, page1.total);

        drop(desk_client);
        drop(hub_client);
        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}
