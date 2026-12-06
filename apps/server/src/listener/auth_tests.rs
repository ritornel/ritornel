use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use ritornel_client::Client;
use ritornel_contract::methods::{LibraryCreate, LinkInvite as LinkInviteMethod, MediaTokenCall};
use ritornel_contract::{
    CONTRACT_VERSION, ClientKind, HelloParams, Id, ImageId, InviteLink, LibraryCreateParams,
    LinkGranted, LinkInviteParams, LinkRequest, MEDIA_TOKEN_PARAM, MIN_CONTRACT_VERSION, NoParams,
    PublicDescriptor, SecretString, SocketTicket, TICKET_PARAM, hex, link_request_proof, route,
};
use ritornel_engine::{OsEntropy, ServerStore, SystemClock};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use super::auth::{Authenticated, Transport};
use super::{router, serve_http};
use crate::data_dir::DataDir;
use crate::dispatch::{Core, Stores};
use crate::session::SessionGrant;
use crate::ticket::Tickets;
use crate::{Bounds, Listen};

const WAIT: Duration = Duration::from_secs(10);
const TAILNET_PEER: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(100, 64, 1, 9)), 51_000);
const LAN_PEER: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), 51_000);
const MAPPED_TAILNET_PEER: SocketAddr = SocketAddr::new(
    std::net::IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x6440, 0x0109)),
    51_000,
);
const ULA_PEER: SocketAddr = SocketAddr::new(
    std::net::IpAddr::V6(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1)),
    51_000,
);
const LOOPBACK_V4: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 51_000);
const LOOPBACK_V6: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 51_000);
const MAPPED_LOOPBACK: SocketAddr = SocketAddr::new(
    std::net::IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001)),
    51_000,
);
const COVER_JPEG: &[u8] = b"\xff\xd8\xff\xe0cached-cover-jpeg\xff\xd9";

struct Fixture {
    _dir: TempDir,
    core: Arc<Core>,
    tickets: Arc<Tickets>,
    router: Router,
    owner_token: String,
    media_token: String,
    art_id: Id,
    _client: Client,
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("ritornel-listener-auth-")
            .tempdir()
            .unwrap();
        let data = DataDir::prepare(dir.path().join("data")).unwrap();
        let store =
            ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let (identity, issued) = store.ensure_identity("hub").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &data.credential(), issued).unwrap();
        let owner_token = std::fs::read_to_string(data.credential())
            .unwrap()
            .trim()
            .to_owned();
        let bounds = Bounds {
            max_sessions: 16,
            ..Bounds::default()
        };
        let core = Core::new(
            Stores::new(store, None),
            &identity,
            &data,
            verifier,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            crate::dispatch::CoreServices {
                bounds,
                private_port: Some(4747),
                ..Default::default()
            },
        )
        .unwrap();
        let tickets = Arc::new(Tickets::new(Arc::new(OsEntropy), bounds.ticket_life));
        let app = router(Arc::clone(&core), Arc::clone(&tickets));

        let (to_server, from_server) =
            crate::memory::attach(&core, core.as_owner(SessionGrant::OWNER));
        let client = Client::over_memory(to_server, from_server);
        client
            .hello(&HelloParams {
                presence: None,
                name: "auth-test".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: ritornel_client::idempotency_key().unwrap().into(),
            })
            .await
            .unwrap();
        let media_token = client
            .call::<MediaTokenCall>(&NoParams {})
            .await
            .unwrap()
            .token
            .into_inner();

        let art_id = Id::from_bytes([7; 16]);
        let cover_path = core.cover_path(art_id, 128);
        std::fs::create_dir_all(cover_path.parent().unwrap()).unwrap();
        std::fs::write(cover_path, COVER_JPEG).unwrap();

        Self {
            _dir: dir,
            core,
            tickets,
            router: app,
            owner_token,
            media_token,
            art_id,
            _client: client,
        }
    }

    fn art_path(&self, token: Option<&str>) -> String {
        match token {
            Some(token) => format!(
                "{}/{}/128?{MEDIA_TOKEN_PARAM}={token}",
                route::ART,
                ImageId::from(self.art_id)
            ),
            None => format!("{}/{}/128", route::ART, ImageId::from(self.art_id)),
        }
    }

    fn owner_auth(&self) -> String {
        format!("Bearer {}", self.owner_token)
    }

    async fn invite(&self) -> InviteLink {
        let link = self
            ._client
            .call::<LinkInviteMethod>(&LinkInviteParams {
                routes: vec!["127.0.0.1:4747".to_owned()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link
            .into_inner();
        InviteLink::parse(&link).unwrap()
    }

    fn link_request(invite: &InviteLink, seed: u8) -> LinkRequest {
        let server_id = Id::from_bytes([seed; 16]);
        let signer = ritornel_engine::Signer::from_seed([seed; 32]);
        LinkRequest {
            secret: SecretString::new(hex::encode(&invite.secret)),
            server_id: server_id.into(),
            name: format!("sat-{seed}"),
            public_key: hex::encode(&signer.public_key()),
            proof: hex::encode(&signer.sign(&link_request_proof(
                invite.hub.into(),
                server_id,
                CONTRACT_VERSION,
                MIN_CONTRACT_VERSION,
                &invite.secret,
            ))),
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
        }
    }

    async fn issue_link_token(&self, seed: u8) -> String {
        let invite = self.invite().await;
        let body = serde_json::to_vec(&Self::link_request(&invite, seed)).unwrap();
        let response = send_body(
            self.router.clone(),
            TAILNET_PEER,
            true,
            "POST",
            route::LINK,
            &[("Content-Type", "application/json")],
            &body,
        )
        .await;
        assert_eq!(response.status, 200, "{}", response.text());
        let granted: LinkGranted = serde_json::from_slice(&response.body).unwrap();
        granted.token.into_inner()
    }

    fn issue_ticket(&self) -> String {
        self.tickets
            .issue(self.core.as_owner(SessionGrant::OWNER))
            .unwrap()
            .ticket
            .into_inner()
    }
}

struct WireResponse {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl WireResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn send(
    app: Router,
    peer: SocketAddr,
    tls: bool,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> WireResponse {
    send_body(app, peer, tls, method, path, headers, &[]).await
}

async fn send_body(
    app: Router,
    peer: SocketAddr,
    tls: bool,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> WireResponse {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let (stop, stopping) = watch::channel(false);
    let served = tokio::spawn(serve_http(
        server,
        Transport::new(peer, tls),
        app,
        tokio::time::Instant::now() + WAIT,
        stopping,
        WAIT,
    ));

    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("connection"))
    {
        raw.push_str("Connection: close\r\n");
    }
    for (name, value) in headers {
        raw.push_str(&format!("{name}: {value}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    raw.push_str("\r\n");

    let mut client = BufReader::new(client);
    client.write_all(raw.as_bytes()).await.unwrap();
    if !body.is_empty() {
        client.write_all(body).await.unwrap();
    }
    client.flush().await.unwrap();

    let mut status_line = String::new();
    client.read_line(&mut status_line).await.unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("malformed status line: {status_line:?}"))
        .parse()
        .unwrap();

    let mut parsed_headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        let read = client.read_line(&mut line).await.unwrap();
        assert_ne!(read, 0, "EOF before end of headers");
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.trim_end_matches("\r\n").split_once(':').unwrap();
        parsed_headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
    }

    let mut response_body = Vec::new();
    if status != 101 {
        if method != "HEAD"
            && let Some(len) = parsed_headers
                .get("content-length")
                .and_then(|value| value.parse::<usize>().ok())
        {
            response_body.resize(len, 0);
            client.read_exact(&mut response_body).await.unwrap();
        } else {
            client.read_to_end(&mut response_body).await.unwrap();
        }
    }
    drop(client);
    let _ = stop.send(true);
    let _ = tokio::time::timeout(WAIT, served).await;

    WireResponse {
        status,
        headers: parsed_headers,
        body: response_body,
    }
}

async fn send_ws_upgrade(
    app: Router,
    peer: SocketAddr,
    tls: bool,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> WireResponse {
    let mut headers = vec![
        ("Connection", "Upgrade"),
        ("Upgrade", "websocket"),
        ("Sec-WebSocket-Version", "13"),
        ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ];
    headers.extend_from_slice(extra_headers);
    send(app, peer, tls, "GET", path, &headers).await
}

mod plain_off_loopback {
    use super::*;

    #[tokio::test]
    async fn listener_admits_tailnet_and_private_ranges() {
        let listen = Listen::private_on_port(0);
        for peer in [TAILNET_PEER, LAN_PEER, MAPPED_TAILNET_PEER, ULA_PEER] {
            assert!(listen.admits(peer.ip()), "{peer}");
        }
    }

    #[tokio::test]
    async fn rejects_owner_credential() {
        let fixture = Fixture::new().await;
        let owner = fixture.owner_auth();
        let bogus = format!("Bearer {}", "0".repeat(64));
        let art_plain = fixture.art_path(None);
        let art_with_media = fixture.art_path(Some(&fixture.media_token));
        let audio = format!(
            "{}/{}/{}/1",
            route::AUDIO,
            Id::from_bytes([1; 16]),
            Id::from_bytes([2; 16])
        );
        let cache = format!("{}/{}", route::CACHE_DERIVATIVE, "00".repeat(32));

        for peer in [TAILNET_PEER, LAN_PEER, MAPPED_TAILNET_PEER, ULA_PEER] {
            for (method, path) in [
                ("GET", route::HEALTH),
                ("HEAD", route::HEALTH),
                ("POST", route::TICKET),
                ("GET", art_plain.as_str()),
                ("HEAD", art_plain.as_str()),
                ("GET", art_with_media.as_str()),
                ("GET", audio.as_str()),
                ("GET", cache.as_str()),
                ("GET", route::DESCRIPTOR),
                ("GET", "/v1/nothing"),
            ] {
                for auth in [owner.as_str(), bogus.as_str()] {
                    let response = send(
                        fixture.router.clone(),
                        peer,
                        false,
                        method,
                        path,
                        &[("Authorization", auth)],
                    )
                    .await;
                    assert_eq!(response.status, 403, "{peer} {method} {path}");
                    if method != "HEAD" {
                        assert!(
                            response.text().contains("loopback or TLS"),
                            "{peer} {method} {path}: {}",
                            response.text()
                        );
                    }
                }
            }

            let ws = send_ws_upgrade(
                fixture.router.clone(),
                peer,
                false,
                route::WS,
                &[("Authorization", &owner)],
            )
            .await;
            assert_eq!(ws.status, 403, "{peer} ws owner");
        }
    }

    #[tokio::test]
    async fn revokes_link_credential() {
        let fixture = Fixture::new().await;
        let art_plain = fixture.art_path(None);

        // Header on protected and public routes -> 403 and revoked.
        for (peer, path) in [
            (TAILNET_PEER, route::HEALTH),
            (LAN_PEER, route::DESCRIPTOR),
            (TAILNET_PEER, art_plain.as_str()),
        ] {
            let link = fixture.issue_link_token(11).await;
            let auth = format!("Bearer {link}");
            let response = send(
                fixture.router.clone(),
                peer,
                false,
                "GET",
                path,
                &[("Authorization", &auth)],
            )
            .await;
            assert_eq!(response.status, 403, "{peer} {path}");

            let retry_tls = send(
                fixture.router.clone(),
                peer,
                true,
                "GET",
                route::HEALTH,
                &[("Authorization", &auth)],
            )
            .await;
            assert_eq!(
                retry_tls.status, 401,
                "revoked link token must fail over TLS"
            );
        }

        // Duplicate Authorization header still revokes the exposed link token.
        let link = fixture.issue_link_token(12).await;
        let auth = format!("Bearer {link}");
        let duplicate = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "GET",
            route::HEALTH,
            &[("Authorization", "Bearer bogus"), ("Authorization", &auth)],
        )
        .await;
        assert_eq!(duplicate.status, 403);
        assert_eq!(
            send(
                fixture.router.clone(),
                TAILNET_PEER,
                true,
                "GET",
                route::HEALTH,
                &[("Authorization", &auth)],
            )
            .await
            .status,
            401
        );

        // Link token in media-token query slot -> 401 (no oracle vs bogus media token) and revoked.
        let link = fixture.issue_link_token(13).await;
        let response = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "GET",
            &fixture.art_path(Some(&link)),
            &[],
        )
        .await;
        assert_eq!(response.status, 401);
        assert_eq!(response.header("www-authenticate"), None);
        assert_eq!(
            send(
                fixture.router.clone(),
                TAILNET_PEER,
                true,
                "GET",
                route::HEALTH,
                &[("Authorization", &format!("Bearer {link}"))],
            )
            .await
            .status,
            401
        );

        // Percent-encoded query name and value still revoke the exposed link token.
        let link = fixture.issue_link_token(14).await;
        let encoded_value = format!("%{:02x}{}", link.as_bytes()[0], &link[1..]);
        let encoded = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "GET",
            &format!("{}?tok%65n={encoded_value}", route::DESCRIPTOR),
            &[],
        )
        .await;
        assert_eq!(encoded.status, 401);
        assert_eq!(
            send(
                fixture.router.clone(),
                TAILNET_PEER,
                true,
                "GET",
                route::HEALTH,
                &[("Authorization", &format!("Bearer {link}"))],
            )
            .await
            .status,
            401
        );
    }

    #[tokio::test]
    async fn rejects_ticket_issuance() {
        let fixture = Fixture::new().await;
        let owner = fixture.owner_auth();
        for peer in [TAILNET_PEER, LAN_PEER] {
            for headers in [&[][..], &[("Authorization", owner.as_str())][..]] {
                let response = send(
                    fixture.router.clone(),
                    peer,
                    false,
                    "POST",
                    route::TICKET,
                    headers,
                )
                .await;
                assert_eq!(response.status, 403, "{peer}");
                assert!(
                    !response.text().contains("\"ticket\""),
                    "{}",
                    response.text()
                );
            }
        }
    }

    #[tokio::test]
    async fn withdraws_link_join_invite() {
        let fixture = Fixture::new().await;
        let invite = fixture.invite().await;
        let body = serde_json::to_vec(&Fixture::link_request(&invite, 21)).unwrap();

        let plain = send_body(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "POST",
            route::LINK,
            &[("Content-Type", "application/json")],
            &body,
        )
        .await;
        assert_eq!(plain.status, 409, "{}", plain.text());
        assert!(plain.text().contains("TLS alone"), "{}", plain.text());

        // The withdrawn invite cannot be redeemed over TLS.
        let tls = send_body(
            fixture.router.clone(),
            TAILNET_PEER,
            true,
            "POST",
            route::LINK,
            &[("Content-Type", "application/json")],
            &body,
        )
        .await;
        assert_eq!(tls.status, 403, "{}", tls.text());

        // Plain-HTTP join carrying an Origin header still withdraws its invite before returning 403.
        let invite_with_origin = fixture.invite().await;
        let body = serde_json::to_vec(&Fixture::link_request(&invite_with_origin, 22)).unwrap();
        let with_origin = send_body(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "POST",
            route::LINK,
            &[
                ("Content-Type", "application/json"),
                ("Origin", "https://example.invalid"),
            ],
            &body,
        )
        .await;
        assert_eq!(with_origin.status, 403, "{}", with_origin.text());
        let retry_tls = send_body(
            fixture.router.clone(),
            TAILNET_PEER,
            true,
            "POST",
            route::LINK,
            &[("Content-Type", "application/json")],
            &body,
        )
        .await;
        assert_eq!(
            retry_tls.status, 403,
            "origin-carrying plain join must withdraw invite"
        );
    }

    #[tokio::test]
    async fn spends_ws_ticket() {
        let fixture = Fixture::new().await;
        for peer in [TAILNET_PEER, LAN_PEER] {
            let ticket = fixture.issue_ticket();
            let path = format!("{}?{TICKET_PARAM}={ticket}", route::WS);
            let rejected = send_ws_upgrade(fixture.router.clone(), peer, false, &path, &[]).await;
            assert_eq!(rejected.status, 403, "{peer}");

            // Replaying the exposed ticket over TLS or loopback must fail.
            let replay = send_ws_upgrade(fixture.router.clone(), peer, true, &path, &[]).await;
            assert_eq!(replay.status, 401, "exposed ticket must be spent");
        }

        // Even a second ticket param on a public route over plain HTTP off loopback is spent.
        let ticket = fixture.issue_ticket();
        let leaked = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "GET",
            &format!(
                "{}?{TICKET_PARAM}=wrong&{TICKET_PARAM}={ticket}",
                route::DESCRIPTOR
            ),
            &[],
        )
        .await;
        assert_eq!(leaked.status, 403);
        let replay = send_ws_upgrade(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            &format!("{}?{TICKET_PARAM}={ticket}", route::WS),
            &[],
        )
        .await;
        assert_eq!(replay.status, 401);

        // Percent-encoded ticket slot and misplaced bearer/token slots off loopback also spend tickets.
        let encoded_ticket = fixture.issue_ticket();
        let encoded_val = format!(
            "%{:02x}{}",
            encoded_ticket.as_bytes()[0],
            &encoded_ticket[1..]
        );
        let resp = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "GET",
            &format!("{}?tick%65t={encoded_val}", route::DESCRIPTOR),
            &[],
        )
        .await;
        assert_eq!(resp.status, 403);
        assert_eq!(
            send_ws_upgrade(
                fixture.router.clone(),
                LOOPBACK_V4,
                false,
                &format!("{}?{TICKET_PARAM}={encoded_ticket}", route::WS),
                &[],
            )
            .await
            .status,
            401
        );

        let bearer_ticket = fixture.issue_ticket();
        let resp = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "GET",
            route::HEALTH,
            &[("Authorization", &format!("Bearer {bearer_ticket}"))],
        )
        .await;
        assert_eq!(resp.status, 403);
        assert_eq!(
            send_ws_upgrade(
                fixture.router.clone(),
                LOOPBACK_V4,
                false,
                &format!("{}?{TICKET_PARAM}={bearer_ticket}", route::WS),
                &[],
            )
            .await
            .status,
            401
        );

        let query_token_ticket = fixture.issue_ticket();
        let resp = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "GET",
            &fixture.art_path(Some(&query_token_ticket)),
            &[],
        )
        .await;
        assert_eq!(resp.status, 401);
        assert_eq!(
            send_ws_upgrade(
                fixture.router.clone(),
                LOOPBACK_V4,
                false,
                &format!("{}?{TICKET_PARAM}={query_token_ticket}", route::WS),
                &[],
            )
            .await
            .status,
            401
        );
    }

    #[tokio::test]
    async fn admits_descriptor() {
        let fixture = Fixture::new().await;
        for peer in [TAILNET_PEER, LAN_PEER, MAPPED_TAILNET_PEER, ULA_PEER] {
            let get = send(
                fixture.router.clone(),
                peer,
                false,
                "GET",
                route::DESCRIPTOR,
                &[],
            )
            .await;
            assert_eq!(get.status, 200, "{peer}");
            let descriptor: PublicDescriptor = serde_json::from_slice(&get.body).unwrap();
            assert_eq!(descriptor.server_id, fixture.core.server_id().into());

            let head = send(
                fixture.router.clone(),
                peer,
                false,
                "HEAD",
                route::DESCRIPTOR,
                &[],
            )
            .await;
            assert_eq!(head.status, 200, "{peer}");
            assert!(head.body.is_empty());
            assert_eq!(head.header("content-type"), get.header("content-type"));
            assert_eq!(
                head.header("content-length"),
                Some(get.body.len().to_string().as_str())
            );
        }
    }

    #[tokio::test]
    async fn admits_media_token() {
        let fixture = Fixture::new().await;
        let valid = fixture.art_path(Some(&fixture.media_token));
        let bogus = fixture.art_path(Some(&"0".repeat(64)));
        let missing = fixture.art_path(None);

        for peer in [TAILNET_PEER, LAN_PEER] {
            let get = send(fixture.router.clone(), peer, false, "GET", &valid, &[]).await;
            assert_eq!(get.status, 200, "{peer}");
            assert_eq!(get.body, COVER_JPEG);
            assert_eq!(get.header("content-type"), Some("image/jpeg"));
            assert_eq!(
                get.header("cache-control"),
                Some("private, max-age=31536000, immutable")
            );

            let head = send(fixture.router.clone(), peer, false, "HEAD", &valid, &[]).await;
            assert_eq!(head.status, 200, "{peer}");
            assert!(head.body.is_empty());
            assert_eq!(head.header("content-type"), get.header("content-type"));
            assert_eq!(head.header("cache-control"), get.header("cache-control"));
            assert_eq!(
                head.header("content-length"),
                Some(COVER_JPEG.len().to_string().as_str())
            );

            let bogus_resp = send(fixture.router.clone(), peer, false, "GET", &bogus, &[]).await;
            assert_eq!(bogus_resp.status, 401);
            assert_eq!(bogus_resp.header("www-authenticate"), None);
            let missing_resp =
                send(fixture.router.clone(), peer, false, "GET", &missing, &[]).await;
            assert_eq!(missing_resp.status, 401);
            assert_eq!(missing_resp.header("www-authenticate"), None);
        }
    }

    #[tokio::test]
    async fn hides_allow_header_on_unauthenticated_method_mismatch() {
        let fixture = Fixture::new().await;
        for (peer, expected_status) in [(LOOPBACK_V4, 401), (TAILNET_PEER, 403)] {
            let unknown = send(
                fixture.router.clone(),
                peer,
                false,
                "POST",
                "/v1/nothing",
                &[],
            )
            .await;
            let health = send(
                fixture.router.clone(),
                peer,
                false,
                "POST",
                route::HEALTH,
                &[],
            )
            .await;
            let ticket_opt = send(
                fixture.router.clone(),
                peer,
                false,
                "OPTIONS",
                route::TICKET,
                &[],
            )
            .await;
            assert_eq!(unknown.status, expected_status);
            assert_eq!(health.status, expected_status);
            assert_eq!(ticket_opt.status, expected_status);
            assert_eq!(health.header("allow"), None);
            assert_eq!(ticket_opt.header("allow"), None);
            assert_eq!(health.body, unknown.body);
        }

        // Authenticated unsupported method still returns 405 with Allow.
        let owner = fixture.owner_auth();
        let method_not_allowed = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            "GET",
            route::TICKET,
            &[("Authorization", &owner)],
        )
        .await;
        assert_eq!(method_not_allowed.status, 405);
        assert!(method_not_allowed.header("allow").is_some());
    }

    #[cfg(feature = "upnp")]
    #[tokio::test]
    async fn admits_stream_route_without_bearer() {
        let fixture = Fixture::new().await;
        let path = format!("/v1/stream/{}/track.flac", "a".repeat(64));

        // Without bearer/ticket, /v1/stream/* reaches stream_file (404 for unknown token, not 403/401).
        for method in ["GET", "HEAD"] {
            let response = send(fixture.router.clone(), LAN_PEER, false, method, &path, &[]).await;
            assert_eq!(response.status, 404, "{method}");
            assert!(response.body.is_empty(), "{method}");
        }

        // Attaching an owner bearer over plain HTTP off loopback is still rejected with 403.
        let owner = fixture.owner_auth();
        let with_bearer = send(
            fixture.router.clone(),
            LAN_PEER,
            false,
            "GET",
            &path,
            &[("Authorization", &owner)],
        )
        .await;
        assert_eq!(with_bearer.status, 403);
    }

    #[cfg(not(feature = "upnp"))]
    #[tokio::test]
    async fn rejects_unregistered_stream_route_without_upnp() {
        let fixture = Fixture::new().await;
        let path = format!("/v1/stream/{}/track.flac", "a".repeat(64));

        // Without `upnp`, `/v1/stream/*` is unregistered and rejected like any
        // other unknown path over plain HTTP off loopback.
        for method in ["GET", "HEAD"] {
            let response = send(fixture.router.clone(), LAN_PEER, false, method, &path, &[]).await;
            assert_eq!(response.status, 403, "{method}");
        }
    }
}

mod loopback_plain {
    use super::*;

    #[tokio::test]
    async fn accepts_owner_credential() {
        let fixture = Fixture::new().await;
        let owner = fixture.owner_auth();
        for peer in [LOOPBACK_V4, LOOPBACK_V6, MAPPED_LOOPBACK] {
            let health = send(
                fixture.router.clone(),
                peer,
                false,
                "GET",
                route::HEALTH,
                &[("Authorization", &owner)],
            )
            .await;
            assert_eq!(health.status, 200, "{peer}");

            let ticket = send(
                fixture.router.clone(),
                peer,
                false,
                "POST",
                route::TICKET,
                &[("Authorization", &owner)],
            )
            .await;
            assert_eq!(ticket.status, 200, "{peer}");
            let _: SocketTicket = serde_json::from_slice(&ticket.body).unwrap();

            let ws = send_ws_upgrade(
                fixture.router.clone(),
                peer,
                false,
                route::WS,
                &[("Authorization", &owner)],
            )
            .await;
            assert_eq!(ws.status, 101, "{peer}");
        }
    }

    #[tokio::test]
    async fn accepts_ws_ticket() {
        let fixture = Fixture::new().await;
        for peer in [LOOPBACK_V4, LOOPBACK_V6, MAPPED_LOOPBACK] {
            let ticket = fixture.issue_ticket();
            let ws = send_ws_upgrade(
                fixture.router.clone(),
                peer,
                false,
                &format!("{}?{TICKET_PARAM}={ticket}", route::WS),
                &[],
            )
            .await;
            assert_eq!(ws.status, 101, "{peer}");
        }
    }

    #[tokio::test]
    async fn rejects_duplicate_authorization_headers() {
        let fixture = Fixture::new().await;
        let owner = fixture.owner_auth();
        let response = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            "GET",
            route::HEALTH,
            &[("Authorization", &owner), ("Authorization", &owner)],
        )
        .await;
        assert_eq!(response.status, 401);
    }

    #[tokio::test]
    async fn revokes_link_credential() {
        let fixture = Fixture::new().await;
        let link = fixture.issue_link_token(31).await;
        let auth = format!("Bearer {link}");
        let plain = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            "GET",
            route::HEALTH,
            &[("Authorization", &auth)],
        )
        .await;
        assert_eq!(plain.status, 401);
        let tls = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            true,
            "GET",
            route::HEALTH,
            &[("Authorization", &auth)],
        )
        .await;
        assert_eq!(tls.status, 401);
    }
}

/// Exercises the transport gate over `serve_http` with `Transport { tls: true }`
/// on an in-memory duplex stream; real rustls TLS handshakes are tested end to
/// end in `tests/integration/ticket.rs::tls_listener` and `link/progressive.rs`.
mod tls_off_loopback {
    use super::*;

    #[tokio::test]
    async fn accepts_owner_credential() {
        let fixture = Fixture::new().await;
        let owner = fixture.owner_auth();
        for peer in [TAILNET_PEER, LAN_PEER] {
            assert_eq!(
                send(
                    fixture.router.clone(),
                    peer,
                    true,
                    "GET",
                    route::HEALTH,
                    &[("Authorization", &owner)],
                )
                .await
                .status,
                200
            );
            assert_eq!(
                send(
                    fixture.router.clone(),
                    peer,
                    true,
                    "POST",
                    route::TICKET,
                    &[("Authorization", &owner)],
                )
                .await
                .status,
                200
            );
            assert_eq!(
                send(
                    fixture.router.clone(),
                    peer,
                    true,
                    "GET",
                    &fixture.art_path(None),
                    &[("Authorization", &owner)],
                )
                .await
                .status,
                200
            );
            assert_eq!(
                send_ws_upgrade(
                    fixture.router.clone(),
                    peer,
                    true,
                    route::WS,
                    &[("Authorization", &owner)],
                )
                .await
                .status,
                101
            );
        }
    }

    #[tokio::test]
    async fn accepts_ws_ticket() {
        let fixture = Fixture::new().await;
        for peer in [TAILNET_PEER, LAN_PEER] {
            let ticket = fixture.issue_ticket();
            let ws = send_ws_upgrade(
                fixture.router.clone(),
                peer,
                true,
                &format!("{}?{TICKET_PARAM}={ticket}", route::WS),
                &[],
            )
            .await;
            assert_eq!(ws.status, 101, "{peer}");
        }
    }

    #[tokio::test]
    async fn accepts_link_credential() {
        let fixture = Fixture::new().await;
        let link = fixture.issue_link_token(41).await;
        let auth = format!("Bearer {link}");
        for peer in [TAILNET_PEER, LAN_PEER] {
            assert_eq!(
                send(
                    fixture.router.clone(),
                    peer,
                    true,
                    "GET",
                    route::HEALTH,
                    &[("Authorization", &auth)],
                )
                .await
                .status,
                200
            );
            assert_eq!(
                send(
                    fixture.router.clone(),
                    peer,
                    true,
                    "GET",
                    &fixture.art_path(None),
                    &[("Authorization", &auth)],
                )
                .await
                .status,
                200
            );
            assert_eq!(
                send_ws_upgrade(
                    fixture.router.clone(),
                    peer,
                    true,
                    route::WS,
                    &[("Authorization", &auth)],
                )
                .await
                .status,
                101
            );
        }
    }

    #[tokio::test]
    async fn accepts_link_join() {
        let fixture = Fixture::new().await;
        let invite = fixture.invite().await;
        let body = serde_json::to_vec(&Fixture::link_request(&invite, 42)).unwrap();
        let response = send_body(
            fixture.router.clone(),
            TAILNET_PEER,
            true,
            "POST",
            route::LINK,
            &[("Content-Type", "application/json")],
            &body,
        )
        .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.header("cache-control"), Some("no-store"));
    }
}

mod head_parity {
    use super::*;

    #[tokio::test]
    async fn descriptor_matches_get() {
        let fixture = Fixture::new().await;
        let with_nonce = format!("{}?nonce={}", route::DESCRIPTOR, hex::encode(&[0xab; 16]));
        for path in [route::DESCRIPTOR, with_nonce.as_str()] {
            let get = send(fixture.router.clone(), LOOPBACK_V4, false, "GET", path, &[]).await;
            let head = send(
                fixture.router.clone(),
                LOOPBACK_V4,
                false,
                "HEAD",
                path,
                &[],
            )
            .await;
            assert_eq!(get.status, 200, "{path}");
            assert_eq!(head.status, 200, "{path}");
            assert!(head.body.is_empty(), "{path}");
            assert_eq!(head.header("content-type"), get.header("content-type"));
            assert_eq!(
                head.header("content-length"),
                Some(get.body.len().to_string().as_str())
            );
        }

        let bad_nonce = format!("{}?nonce=zz", route::DESCRIPTOR);
        let head_bad = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            "HEAD",
            &bad_nonce,
            &[],
        )
        .await;
        assert_eq!(head_bad.status, 400);
        assert!(head_bad.body.is_empty());
    }

    #[tokio::test]
    async fn art_media_token_matches_get() {
        let fixture = Fixture::new().await;
        let path = fixture.art_path(Some(&fixture.media_token));
        let get = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "GET",
            &path,
            &[],
        )
        .await;
        let head = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "HEAD",
            &path,
            &[],
        )
        .await;
        assert_eq!((get.status, head.status), (200, 200));
        assert_eq!(get.body, COVER_JPEG);
        assert!(head.body.is_empty());
        assert_eq!(head.header("content-type"), get.header("content-type"));
        assert_eq!(head.header("cache-control"), get.header("cache-control"));
        assert_eq!(
            head.header("content-length"),
            Some(get.body.len().to_string().as_str())
        );

        let missing = format!(
            "{}/{}/128?{MEDIA_TOKEN_PARAM}={}",
            route::ART,
            ImageId::from(Id::from_bytes([9; 16])),
            fixture.media_token
        );
        let head_missing = send(
            fixture.router.clone(),
            TAILNET_PEER,
            false,
            "HEAD",
            &missing,
            &[],
        )
        .await;
        assert_eq!(head_missing.status, 404);
        assert!(head_missing.body.is_empty());
    }

    #[tokio::test]
    async fn art_bearer_matches_get() {
        let fixture = Fixture::new().await;
        let owner = fixture.owner_auth();
        let path = fixture.art_path(None);
        let get = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            "GET",
            &path,
            &[("Authorization", &owner)],
        )
        .await;
        let head = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            "HEAD",
            &path,
            &[("Authorization", &owner)],
        )
        .await;
        assert_eq!((get.status, head.status), (200, 200));
        assert!(head.body.is_empty());
        assert_eq!(head.header("content-type"), get.header("content-type"));
        assert_eq!(head.header("cache-control"), get.header("cache-control"));
        assert_eq!(
            head.header("content-length"),
            Some(get.body.len().to_string().as_str())
        );
    }

    #[tokio::test]
    async fn health_matches_get() {
        let fixture = Fixture::new().await;
        let owner = fixture.owner_auth();
        let get = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            "GET",
            route::HEALTH,
            &[("Authorization", &owner)],
        )
        .await;
        let head = send(
            fixture.router.clone(),
            LOOPBACK_V4,
            false,
            "HEAD",
            route::HEALTH,
            &[("Authorization", &owner)],
        )
        .await;
        assert_eq!((get.status, head.status), (200, 200));
        assert!(head.body.is_empty());
        assert_eq!(head.header("content-type"), get.header("content-type"));
        assert_eq!(
            head.header("content-length"),
            Some(get.body.len().to_string().as_str())
        );
    }
}

mod extractor {
    use super::*;

    #[tokio::test]
    async fn authenticated_fails_closed_without_middleware() {
        let bare = Router::new().route("/protected", get(|_: Authenticated| async { "ok" }));
        let response = send(bare, LOOPBACK_V4, false, "GET", "/protected", &[]).await;
        assert_eq!(response.status, 401);
    }

    #[tokio::test]
    async fn transport_fails_closed_without_extension() {
        use axum::extract::FromRequestParts;
        use axum::http::Request;

        let (mut parts, ()) = Request::builder()
            .uri("/transport")
            .body(())
            .unwrap()
            .into_parts();
        let rejection = Transport::from_request_parts(&mut parts, &())
            .await
            .unwrap_err();
        assert_eq!(
            rejection.status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}

#[cfg(not(feature = "transcode"))]
mod cache_disabled {
    use super::*;
    use ritornel_contract::{PermissionSet, TokenRole};

    #[tokio::test]
    async fn cache_route_enforces_auth_and_key_validation_before_503() {
        let fx = Fixture::new().await;
        let valid_key = "0".repeat(64);
        let valid_path = format!("{}/{valid_key}", route::CACHE_DERIVATIVE);

        let owner_auth = fx.owner_auth();
        let non_peer = send(
            fx.router.clone(),
            LOOPBACK_V4,
            false,
            "GET",
            &valid_path,
            &[("Authorization", &owner_auth)],
        )
        .await;
        assert_eq!(non_peer.status, 403);

        let signer = ritornel_engine::Signer::from_seed([0x77; 32]);
        let grant = SessionGrant {
            role: Some(TokenRole::Monitor),
            permissions: PermissionSet::for_role(TokenRole::Monitor),
        };
        let (session, monitor_token) = fx
            .core
            .with_stores(|stores| {
                stores
                    .server()
                    .issue_link_session(
                        Id::from_bytes([0x77; 16]),
                        signer.public_key(),
                        "monitor",
                        grant.role,
                        grant.permissions,
                    )
                    .unwrap()
            })
            .unwrap();
        fx.core.add_test_link_session(
            monitor_token.hash(),
            crate::link::Peer {
                server: Id::from_bytes([0x77; 16]),
                session,
                grant,
            },
        );
        let monitor_auth = format!("Bearer {}", monitor_token.expose());
        let forbidden = send(
            fx.router.clone(),
            TAILNET_PEER,
            true,
            "GET",
            &valid_path,
            &[("Authorization", &monitor_auth)],
        )
        .await;
        assert_eq!(forbidden.status, 403);

        let peer_token = fx.issue_link_token(43).await;
        let peer_auth = format!("Bearer {peer_token}");
        let bad_key = format!("{}/not-hex", route::CACHE_DERIVATIVE);
        let malformed = send(
            fx.router.clone(),
            TAILNET_PEER,
            true,
            "GET",
            &bad_key,
            &[("Authorization", &peer_auth)],
        )
        .await;
        assert_eq!(malformed.status, 400);

        let unavailable = send(
            fx.router.clone(),
            TAILNET_PEER,
            true,
            "GET",
            &valid_path,
            &[("Authorization", &peer_auth)],
        )
        .await;
        assert_eq!(unavailable.status, 503);
    }
}
