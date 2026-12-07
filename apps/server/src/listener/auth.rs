//! Shared credential-transport authentication across every HTTP and WebSocket
//! route. See "Listener and transport boundaries" in docs/internals/linking.md
//! and "Transport, routes, and authentication" in docs/internals/contract.md.
//!
//! Transport, not IP range, is the credential boundary: `Listen::admits` still
//! admits private LAN and `100.64.0.0/10` connections, while [`enforce`]
//! accepts owner credentials and `/v1/ws?ticket=` strictly over loopback or
//! TLS (and link credentials and `POST /v1/link` strictly over TLS). Plain
//! HTTP off loopback admits only public `GET`/`HEAD /v1/descriptor`,
//! session-scoped media tokens on `GET`/`HEAD /v1/images/…`, and capability-scoped
//! renderer streams on `GET`/`HEAD /v1/stream/…`.

use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Extension;
use axum::extract::{FromRequestParts, MatchedPath, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ritornel_contract::{MEDIA_TOKEN_PARAM, Permission, PermissionSet, TICKET_PARAM, route};
use ritornel_engine::SessionToken;
use tracing::{debug, error};

use super::{IMAGES_ROUTE_SUFFIX, STREAM_ROUTE, until};
use crate::dispatch::Core;
use crate::link::Peer;
use crate::session::{Caller, SessionGrant};
use crate::ticket::Tickets;

/// Where an HTTP connection came from and whether it is protected by TLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Transport {
    peer: SocketAddr,
    tls: bool,
}

impl Transport {
    pub(crate) const fn new(peer: SocketAddr, tls: bool) -> Self {
        Self { peer, tls }
    }

    pub(super) const fn peer(self) -> SocketAddr {
        self.peer
    }

    pub(super) const fn is_tls(self) -> bool {
        self.tls
    }

    fn is_loopback(self) -> bool {
        self.peer.ip().to_canonical().is_loopback()
    }

    /// Whether owner credentials and socket tickets may travel on this
    /// connection. Link credentials and joins require TLS alone
    /// ([`Self::is_tls`]).
    pub(super) fn allows_credentials(self) -> bool {
        self.tls || self.is_loopback()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Transport {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts.extensions.get::<Self>().copied().ok_or_else(|| {
            error!("listener handler ran without connection transport metadata");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })
    }
}

/// Where a request carried what let it in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Presented {
    /// The credential, in an `Authorization` header.
    Header,
    /// A ticket, in the query string of the socket's route.
    Ticket,
    /// A media token, in the query string of a media route.
    MediaToken,
}

/// Verified caller and presentation mechanism produced exclusively by
/// [`enforce`]. Extracting this in a route handler guarantees the request
/// cleared the shared credential-transport gate.
#[derive(Debug, Clone, Copy)]
pub(super) struct Authenticated {
    caller: Caller,
    peer: Option<Peer>,
    presented: Presented,
}

impl Authenticated {
    pub(super) const fn caller(&self) -> Caller {
        self.caller
    }

    pub(super) const fn has(&self, permission: Permission) -> bool {
        self.caller.grant.permissions.contains(permission)
    }

    pub(super) const fn peer(&self) -> Option<Peer> {
        self.peer
    }

    pub(super) const fn presented(&self) -> Presented {
        self.presented
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Authenticated {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Self>()
            .copied()
            .ok_or_else(|| unauthorized(true))
    }
}

/// How a matched route interacts with the credential-transport boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RouteAccess {
    /// Public `GET | HEAD /v1/descriptor`: no credential required.
    Public,
    /// `GET | HEAD /v1/stream/{token}/{name}`: handler checks capability token
    /// and renderer source address.
    StreamCapability,
    /// `POST /v1/link`: handler enforces TLS and withdraws exposed invites.
    LinkJoin,
    /// `GET | HEAD /v1/images/{art}/{size}`: accepts bearer over loopback/TLS or
    /// session-scoped `?token=` media token over any admitted transport.
    Media,
    /// `GET /v1/ws`: accepts bearer or `?ticket=` strictly over loopback/TLS.
    WebSocket,
    /// Every other route and unmatched fallback path: requires bearer strictly
    /// over loopback or TLS.
    CredentialOnly,
}

fn route_access(request: &Request) -> RouteAccess {
    let method = request.method();
    let read_only = matches!(*method, Method::GET | Method::HEAD);
    let matched = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str);

    match matched {
        Some(path) if read_only && path == route::DESCRIPTOR => RouteAccess::Public,
        Some(path) if read_only && path == STREAM_ROUTE => RouteAccess::StreamCapability,
        Some(path) if *method == Method::POST && path == route::LINK => RouteAccess::LinkJoin,
        Some(path)
            if read_only && path.strip_prefix(route::IMAGES) == Some(IMAGES_ROUTE_SUFFIX) =>
        {
            RouteAccess::Media
        }
        Some(path) if *method == Method::GET && path == route::WS => RouteAccess::WebSocket,
        _ => RouteAccess::CredentialOnly,
    }
}

/// Single shared credential-transport middleware wrapping every route and the
/// fallback handler.
///
/// The places a credential may ride are tried in order: the `Authorization`
/// header, then `/v1/ws?ticket=`, then `/v1/images/...?token=`. A ticket tried
/// on `/v1/ws` (or leaked over plain HTTP off loopback in any credential slot)
/// is spent immediately; a link token seen over plain HTTP on any route is
/// revoked before anything is answered.
pub(super) async fn enforce(
    State(core): State<Arc<Core>>,
    Extension(tickets): Extension<Arc<Tickets>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(&transport) = request.extensions().get::<Transport>() else {
        error!("listener auth called without connection transport metadata");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let access = route_access(&request);

    let mut exposed_link = false;
    if !transport.is_tls() {
        let mut exposed: Vec<Peer> = Vec::new();
        for token in exposure_candidates(&request) {
            if let Some((_, Some(peer))) = core.authenticate(&SessionToken::new(token.as_ref()))
                && !exposed.iter().any(|seen| seen.session == peer.session)
            {
                exposed.push(peer);
            }
            // Any socket ticket sent in cleartext off loopback (in a query slot
            // or bearer header) may have been read on the network: spend it so
            // it cannot be replayed over TLS.
            if !transport.allows_credentials() {
                let _ = tickets.redeem(&token);
            }
        }
        if !exposed.is_empty() {
            exposed_link = true;
            let core = Arc::clone(&core);
            // Revoking persists to `server.db`.
            let _ = tokio::task::spawn_blocking(move || {
                for peer in exposed {
                    core.revoke_exposed(peer);
                }
            })
            .await;
        }
    }

    // A join checks `Transport::is_tls` in its handler so plain-HTTP joins
    // withdraw any exposed invite secret from the body before refusing.
    if access == RouteAccess::LinkJoin {
        return next.run(request).await;
    }

    let has_auth_header = request.headers().contains_key(header::AUTHORIZATION);
    let has_ticket_param =
        query_params(&request).any(|(name, _)| percent_decode(name) == TICKET_PARAM);

    if !transport.allows_credentials()
        && (has_auth_header
            || has_ticket_param
            || !matches!(
                access,
                RouteAccess::Public | RouteAccess::StreamCapability | RouteAccess::Media
            ))
    {
        if has_auth_header || has_ticket_param {
            debug!(
                peer = %transport.peer().ip(),
                "rejected credential presented over plain HTTP off loopback"
            );
        }
        return transport_required();
    }
    if exposed_link {
        return unauthorized(transport.allows_credentials());
    }

    if matches!(access, RouteAccess::Public | RouteAccess::StreamCapability) {
        return next.run(request).await;
    }

    // Each check is a comparison in memory: no file or database I/O runs on an
    // async worker thread.
    let authenticated = if transport.allows_credentials() {
        bearer(request.headers())
            .and_then(|token| core.authenticate(&token))
            // Defense in depth: exposed plain-HTTP link tokens are already
            // revoked and refused above.
            .filter(|(_, peer)| peer.is_none() || transport.is_tls())
            .map(|(caller, peer)| Authenticated {
                caller,
                peer,
                presented: Presented::Header,
            })
            .or_else(|| {
                (access == RouteAccess::WebSocket)
                    .then(|| query_param(&request, TICKET_PARAM))
                    .flatten()
                    .and_then(|ticket| tickets.redeem(ticket))
                    .map(|caller| Authenticated {
                        caller,
                        peer: None,
                        presented: Presented::Ticket,
                    })
            })
    } else {
        None
    }
    .or_else(|| {
        (access == RouteAccess::Media)
            .then(|| query_param(&request, MEDIA_TOKEN_PARAM))
            .flatten()
            .filter(|token| core.media_accepts(token))
            .map(|_| Authenticated {
                caller: Caller {
                    client: None,
                    grant: SessionGrant::custom(
                        None,
                        PermissionSet::from_slice(&[Permission::LibraryRead]),
                    ),
                },
                peer: None,
                presented: Presented::MediaToken,
            })
    });

    let Some(auth) = authenticated else {
        return unauthorized(transport.allows_credentials());
    };
    request.extensions_mut().insert(auth);

    let Some(peer) = auth.peer else {
        return next.run(request).await;
    };
    // A request of a link session ends with it, however much of its answer is
    // still to send.
    let Some(mut ended) = core.link_session_ended(peer.session) else {
        return unauthorized(transport.allows_credentials());
    };
    tokio::select! {
        response = next.run(request) => until(response, ended),
        _ = ended.changed() => unauthorized(transport.allows_credentials()),
    }
}

/// Only advertise `WWW-Authenticate: Bearer` when the connection accepts
/// bearer credentials; advertising it over plain HTTP off loopback would invite
/// clients to resend credentials in cleartext.
fn unauthorized(advertise_bearer: bool) -> Response {
    if advertise_bearer {
        (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            "a credential is needed\n",
        )
            .into_response()
    } else {
        (StatusCode::UNAUTHORIZED, "a media token is needed\n").into_response()
    }
}

fn transport_required() -> Response {
    (
        StatusCode::FORBIDDEN,
        "credentials require loopback or TLS\n",
    )
        .into_response()
}

/// Every credential-like string carried in any `Authorization: Bearer` header
/// or `ticket` / `token` query slot (percent-decoded for cleanup so encoded
/// names or values cannot evade revocation or ticket burning).
fn exposure_candidates(request: &Request) -> impl Iterator<Item = Cow<'_, str>> {
    let from_headers = request
        .headers()
        .get_all(header::AUTHORIZATION)
        .iter()
        .filter_map(|value| {
            let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
            scheme
                .eq_ignore_ascii_case("bearer")
                .then(|| Cow::Borrowed(token.trim()))
        });
    let from_query = query_params(request).filter_map(|(name, value)| {
        let name = percent_decode(name);
        [TICKET_PARAM, MEDIA_TOKEN_PARAM]
            .contains(&name.as_ref())
            .then(|| percent_decode(value))
    });
    from_headers.chain(from_query)
}

/// The single `Authorization: Bearer` token, wrapped immediately so it cannot
/// be printed. Duplicate `Authorization` headers are refused.
fn bearer(headers: &HeaderMap) -> Option<SessionToken> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| SessionToken::new(token.trim()))
}

fn query_params(request: &Request) -> impl Iterator<Item = (&str, &str)> {
    request
        .uri()
        .query()
        .into_iter()
        .flat_map(|query| query.split('&'))
        .filter_map(|pair| pair.split_once('='))
}

fn query_param<'a>(request: &'a Request, wanted: &str) -> Option<&'a str> {
    query_params(request)
        .find(|(name, _)| *name == wanted)
        .map(|(_, value)| value)
}

/// Decodes `%XX` escapes in a query name or value for exposure scanning.
/// Invalid `%` sequences are preserved literally.
fn percent_decode(input: &str) -> Cow<'_, str> {
    if !input.contains('%') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(index + 1), bytes.get(index + 2))
            && let (Some(hi), Some(lo)) = (hex_nibble(hi), hex_nibble(lo))
        {
            out.push((hi << 4) | lo);
            index += 3;
            continue;
        }
        out.push(byte);
        index += 1;
    }
    match String::from_utf8(out) {
        Ok(decoded) => Cow::Owned(decoded),
        Err(err) => Cow::Owned(String::from_utf8_lossy(err.as_bytes()).into_owned()),
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
