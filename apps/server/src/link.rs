//! The link between a hub and its satellites: the invites a hub holds, the
//! link sessions it checks, the addresses it offers, and how a satellite
//! makes sure it has reached its hub. See "Hub and satellites" in
//! docs/internals/linking.md.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use ritornel_contract::route;
use ritornel_contract::{
    CONTRACT_VERSION, ContractRange, Id, InviteLink, LinkGranted, LinkRequest,
    MIN_CONTRACT_VERSION, NONCE_PARAM, PublicDescriptor, SecretString, ServerRole,
    descriptor_proof, hex, link_request_proof,
};
use ritornel_engine::{Client, Entropy, LinkSession, SessionToken, Signer, SubjectKind};

use tokio::sync::watch;

use crate::Listen;
use crate::session::{Caller, SessionGrant};

/// How long an invite works.
pub(crate) const INVITE_LIFE: Duration = Duration::from_secs(10 * 60);

/// The invites a hub has made and not yet seen used. They are kept in
/// memory only: a restart ends them all, which an invite that lives ten
/// minutes can bear. A secret is 256 random bits, so wrong ones are not
/// counted: nothing guesses one, and a count would only let a stranger on
/// the network end the invites someone is about to use.
#[derive(Debug, Default)]
pub(crate) struct Invites(Mutex<Open>);

#[derive(Debug, Default)]
struct Open {
    /// The SHA-256 of each secret, when it stops working, and what grant it issues.
    invites: Vec<([u8; 32], Instant, SessionGrant)>,
}

impl Invites {
    /// Makes an invite's secret carrying `grant`.
    pub(crate) fn issue(
        &self,
        entropy: &dyn Entropy,
        grant: SessionGrant,
    ) -> Result<[u8; 32], ritornel_engine::Error> {
        let mut secret = [0; 32];
        entropy.fill(&mut secret)?;
        let now = Instant::now();
        let mut open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        open.invites.retain(|(_, until, _)| *until > now);
        open.invites.push((hash(&secret), now + INVITE_LIFE, grant));
        Ok(secret)
    }

    /// Consumes an open invite and returns the grant it carries, if valid.
    pub(crate) fn redeem(&self, secret: &[u8]) -> Option<SessionGrant> {
        let hash = hash(secret);
        let now = Instant::now();
        let mut open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        open.invites.retain(|(_, until, _)| *until > now);
        let index = open.invites.iter().position(|(held, _, _)| *held == hash)?;
        Some(open.invites.remove(index).2)
    }
}

/// What an invite's secret is kept as: the SHA-256 of its hex, as a
/// session token's is.
fn hash(secret: &[u8]) -> [u8; 32] {
    SessionToken::new(hex::encode(secret)).hash()
}

/// A satellite a link session belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    /// The satellite's server ID.
    pub(crate) server: Id,
    /// The link session's public ID.
    pub(crate) session: Id,
    /// The permissions granted to this satellite's link session.
    pub(crate) grant: SessionGrant,
}

impl Peer {
    /// The satellite as the caller of what its link carries.
    pub(crate) fn caller(&self) -> Caller {
        Caller {
            client: Some(Client {
                session: self.session,
                kind: SubjectKind::Server,
            }),
            grant: self.grant.clone(),
        }
    }
}

/// The link sessions a hub has issued, by the hash of their tokens. A
/// request's token is checked against them in memory, as the local
/// credential is. A satellite holds one, and two from when it renews its
/// token until it uses the new one.
#[derive(Debug, Default)]
pub(crate) struct LinkSessions(RwLock<HashMap<[u8; 32], Active>>);

/// A link session that has not been revoked.
#[derive(Debug)]
struct Active {
    peer: Peer,
    /// Dropped with it, which ends whatever HTTP request it has under way.
    ended: watch::Sender<()>,
}

impl LinkSessions {
    pub(crate) fn new(sessions: Vec<LinkSession>) -> Self {
        let held = Self::default();
        for session in sessions {
            held.add(
                session.token_hash,
                Peer {
                    server: session.peer,
                    session: session.session,
                    grant: SessionGrant::custom(session.role, session.permissions),
                },
            );
        }
        held
    }

    /// Takes a session in, beside any the satellite holds.
    pub(crate) fn add(&self, token_hash: [u8; 32], peer: Peer) {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                token_hash,
                Active {
                    peer,
                    ended: watch::Sender::new(()),
                },
            );
    }

    /// Ends the sessions that `which` picks, and returns their public IDs.
    pub(crate) fn end(&self, which: impl Fn(&Peer) -> bool) -> Vec<Id> {
        let mut ended = Vec::new();
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, active| {
                let ends = which(&active.peer);
                if ends {
                    ended.push(active.peer.session);
                }
                !ends
            });
        ended
    }

    /// The satellite whose link session `token` is, if it is one.
    pub(crate) fn peer(&self, token: &SessionToken) -> Option<Peer> {
        // A map lookup is not constant time, but the key is a SHA-256 of
        // the token: how long it takes says nothing of the token.
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&token.hash())
            .map(|active| active.peer.clone())
    }

    /// Whether `session` is still an active link session of `server`.
    pub(crate) fn is_current(&self, server: Id, session: Id) -> bool {
        self.held(|peer| peer.server == server && peer.session == session) > 0
    }

    /// How many active sessions `server` holds.
    pub(crate) fn of(&self, server: Id) -> usize {
        self.held(|peer| peer.server == server)
    }

    fn held(&self, which: impl Fn(&Peer) -> bool) -> usize {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|active| which(&active.peer))
            .count()
    }

    /// What closes when `session` ends. `None` if it has.
    pub(crate) fn ended(&self, session: Id) -> Option<watch::Receiver<()>> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .find(|active| active.peer.session == session)
            .map(|active| active.ended.subscribe())
    }
}

/// The routes an invite offers when it is not told what to offer, each
/// with `port`, best first:
///
/// - this machine's multicast DNS name, such as `studio-mac.local`, which
///   still finds the hub after its address changes;
/// - the address the system sends from on the default route, if private;
/// - its addresses on a tailnet (`100.64.0.0/10`), read from its network
///   interfaces, which finds both Tailscale's and NetBird's.
///
/// A satellite that cannot resolve the name uses the addresses.
pub(crate) fn found_routes(port: u16) -> Vec<String> {
    let mut found = Vec::new();
    if let Some(name) = crate::platform::mdns_name() {
        found.push(format!("{name}:{port}"));
    }
    // TEST-NET-1 is never answered, so only the route toward it matters,
    // and nothing is sent.
    let default = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|socket| {
            socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9))?;
            socket.local_addr()
        })
        .map(|address| address.ip());
    let tailnet = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|interface| interface.oper_status != if_addrs::IfOperStatus::Down)
        .map(|interface| interface.ip())
        .filter(|ip| matches!(ip, IpAddr::V4(v4) if crate::config::is_tailnet(*v4)));
    for ip in default.into_iter().chain(tailnet) {
        let route = SocketAddr::new(ip, port).to_string();
        if !ip.is_loopback() && is_private_route(ip) && !found.contains(&route) {
            found.push(route);
        }
    }
    found
}

/// Whether `ip` is an address a satellite may dial: this machine, or one
/// on a private or link-local network or in the shared address space
/// tailnets use, never a public address. That bounds who can reach the
/// hub's listener. What travels is TLS pinned to the hub's key, which is
/// what keeps it private and proves the hub ([`crate::tls`]).
pub(crate) fn is_private_route(ip: IpAddr) -> bool {
    !ip.is_unspecified() && Listen::private_on_port(0).admits(ip)
}

/// The most routes an invite names, so that a connection to a hub that
/// does not answer is bounded.
pub(crate) const MAX_ROUTES: usize = 8;

/// The most addresses of one route's name a satellite tries.
const MAX_ADDRESSES: usize = 4;

/// The longest a name may take to resolve.
const RESOLVE_WAIT: Duration = Duration::from_secs(3);

/// The longest a connection to the hub may take at one address, the proof
/// and the hello included. On a home network it takes milliseconds.
pub(crate) const CONNECT_WAIT: Duration = Duration::from_secs(4);

/// Checks routes as an invite names them: at most [`MAX_ROUTES`], each a
/// host and a port, the host an address on a private network or a
/// tailnet, or a name, such as `studio-mac.local` or a tailnet's name for
/// the machine. A name is resolved at each dial ([`resolve`]), so a hub
/// whose address changes is still found.
pub(crate) fn check_routes(routes: &[String]) -> Result<(), String> {
    if routes.len() > MAX_ROUTES {
        return Err(format!("a link names at most {MAX_ROUTES} routes"));
    }
    for route in routes {
        if let Ok(address) = route.parse::<SocketAddr>() {
            if address.port() == 0 {
                return Err(format!("{route} is not a host and a port"));
            }
            if !is_private_route(address.ip()) {
                return Err(format!(
                    "{route} is not on a private network or a tailnet, and a hub listens on \
                     no other"
                ));
            }
        } else if !is_name_and_port(route) {
            return Err(format!("{route} is not a host and a port"));
        }
    }
    Ok(())
}

/// Whether `route` is a DNS name and a port: labels of letters, digits and
/// inner hyphens, of at most 63 characters, and a final dot allowed.
fn is_name_and_port(route: &str) -> bool {
    let Some((host, port)) = route.rsplit_once(':') else {
        return false;
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|port| port != 0)
        && !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// `work`, given at most `wait`.
pub(crate) async fn within<T>(
    wait: Duration,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(wait, work)
        .await
        .unwrap_or_else(|_| Err(format!("no answer in {} seconds", wait.as_secs())))
}

/// The addresses `route` dials now: an address as it is, a name as the
/// system resolves it at this moment, by DNS or multicast DNS. Only IPv4
/// addresses on a private network or a tailnet are kept: the hub listens
/// on IPv4, and on no other network.
///
/// A name that answers with another machine, by mistake or by spoofing,
/// gets nothing from the satellite: every connection is TLS pinned to the
/// hub's key, and one that answers with another key is closed in the
/// handshake, before anything is sent ([`crate::tls::dial`]).
pub(crate) async fn resolve(route: String) -> Result<Vec<SocketAddr>, String> {
    let found: Vec<SocketAddr> = within(RESOLVE_WAIT, async {
        tokio::net::lookup_host(&route)
            .await
            .map(Iterator::collect)
            .map_err(|error| format!("it could not be resolved: {error}"))
    })
    .await?;
    let usable = usable(&route, &found);
    if usable.is_empty() {
        return Err(if found.is_empty() {
            "it resolves to no address".to_owned()
        } else {
            "it resolves to no IPv4 address on a private network or a tailnet".to_owned()
        });
    }
    Ok(usable)
}

/// What a satellite may dial of what `route` resolved to: its IPv4
/// addresses on a private network or a tailnet, best first ([`Way`]), and
/// at most [`MAX_ADDRESSES`] of them.
fn usable(route: &str, found: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut usable: Vec<SocketAddr> = Vec::new();
    for address in found {
        if address.is_ipv4() && is_private_route(address.ip()) && !usable.contains(address) {
            usable.push(*address);
        }
    }
    // Stable, so the resolver's order holds among equals.
    usable.sort_by_key(|address| Way::of(route, *address));
    usable.truncate(MAX_ADDRESSES);
    usable
}

/// How long a satellite waits on one address before it also tries the
/// next. An address on a home network answers in milliseconds.
const STAGGER: Duration = Duration::from_millis(500);

/// The same wait on the way to the address that answered last. It is a choice,
/// not a measured best. For an ordinary dial it covers the TCP connection, the
/// TLS handshake, the WebSocket's upgrade and the hello, about four round trips.
/// A home address that takes this much longer than a tunnel loses to it.
const HEAD_START: Duration = Duration::from_millis(50);

/// Tries `attempt` at each of `candidates`, best first, each given
/// [`CONNECT_WAIT`], and returns the first that succeeds, with the route and
/// the address it was. The next is
/// started when the one started last fails or has not answered within
/// [`STAGGER`], so the best way that answers soon is taken, and one that
/// never answers does not hold up the rest. One started earlier that fails
/// takes nothing from the wait of the one started last. What failed is said.
///
/// `known` is the address that answered last. Each one before it is given only
/// [`HEAD_START`]. The order stays, none is passed over, and `known` is not
/// tried unless it is a candidate.
pub(crate) async fn first_answer<T, F>(
    candidates: Vec<(String, SocketAddr)>,
    known: Option<SocketAddr>,
    attempt: impl Fn(SocketAddr) -> F,
) -> Result<(String, SocketAddr, T), Vec<String>>
where
    F: Future<Output = Result<T, String>>,
{
    use futures_util::StreamExt;
    let start = |(route, address): (String, SocketAddr)| {
        let tried = within(CONNECT_WAIT, attempt(address));
        async move { (route, address, tried.await) }
    };
    let mut waiting = candidates.into_iter();
    let mut running = futures_util::stream::FuturesUnordered::new();
    let mut failed = Vec::new();
    let mut last = None;
    let mut is_due = true;
    let mut due = tokio::time::Instant::now();
    loop {
        if is_due && let Some(next) = waiting.next() {
            let known_waits = waiting.as_slice().iter().any(|next| Some(next.1) == known);
            due = tokio::time::Instant::now() + if known_waits { HEAD_START } else { STAGGER };
            last = Some(next.1);
            is_due = false;
            running.push(start(next));
        }
        tokio::select! {
            tried = running.next() => match tried {
                Some((route, address, Ok(answer))) => return Ok((route, address, answer)),
                Some((route, address, Err(why))) => {
                    failed.push(format!("{route} ({address}): {why}"));
                    is_due |= last == Some(address);
                }
                None => return Err(failed),
            },
            () = tokio::time::sleep_until(due), if waiting.len() > 0 => is_due = true,
        }
    }
}

/// Where a route's address leads, in the order a satellite tries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Way {
    /// An address on this network, written as an address.
    Here,
    /// A name, such as `studio-mac.local`, that resolves to an address on
    /// this network.
    NamedHere,
    /// An address on a tailnet: through a tunnel, which is slower for the
    /// masters a satellite pulls.
    Tailnet,
}

impl Way {
    fn of(route: &str, address: SocketAddr) -> Self {
        match address.ip() {
            IpAddr::V4(v4) if crate::config::is_tailnet(v4) => Self::Tailnet,
            _ if route.parse::<SocketAddr>().is_ok() => Self::Here,
            _ => Self::NamedHere,
        }
    }
}

/// The addresses a satellite tries to reach its hub, best first, with the
/// route each came from, and why any route gave none. Every route is
/// resolved again, all at once, and what it gives is ordered by where it
/// leads ([`Way`]): an address on this network, then a name that resolves
/// to one, then a tailnet, so a satellite at home pulls masters over its
/// own network and uses a tunnel only when that fails. Among equals, the
/// order the invite named them holds.
///
/// `known` is as in [`first_answer`]. While a route written as an address gives
/// it, a name that did not resolve the last time is waited for only briefly.
/// Also says whether it gave up on a name.
pub(crate) async fn candidates(
    routes: &[String],
    known: Option<SocketAddr>,
) -> (Vec<(String, SocketAddr)>, Vec<String>, bool) {
    let is_brief = needs_no_name(routes, known);
    let routes: Vec<String> = routes.iter().take(MAX_ROUTES).cloned().collect();
    let look = |route: &String| resolve_recently(route.clone(), is_brief, resolve(route.clone()));
    let resolved = futures_util::future::join_all(routes.iter().map(look)).await;
    let mut problems = Vec::new();
    let mut found = Vec::new();
    let mut gave_up = false;
    for (route, addresses) in routes.into_iter().zip(resolved) {
        match addresses {
            Some(Ok(addresses)) => found.push((route, addresses)),
            Some(Err(why)) => problems.push(format!("{route}: {why}")),
            None => gave_up = true,
        }
    }
    (order(found), problems, gave_up)
}

/// Whether the hub is `known` to answer at an address that a route gives
/// without a lookup, so that a dial can do without the names.
fn needs_no_name(routes: &[String], known: Option<SocketAddr>) -> bool {
    known.is_some_and(|known| routes.iter().any(|route| route.parse() == Ok(known)))
}

/// What routes resolved to, one address a line, best first: by where each
/// leads ([`Way`]), then in the order the routes were named, and an
/// address that two routes give only once, where it ranks best.
fn order(resolved: Vec<(String, Vec<SocketAddr>)>) -> Vec<(String, SocketAddr)> {
    let mut found: Vec<(Way, String, SocketAddr)> = resolved
        .into_iter()
        .flat_map(|(route, addresses)| {
            addresses
                .into_iter()
                .map(move |address| (Way::of(&route, address), route.clone(), address))
        })
        .collect();
    // Stable, so the routes' order holds among equals.
    found.sort_by_key(|(way, ..)| *way);
    let mut seen = Vec::new();
    found
        .into_iter()
        .filter(|(_, _, address)| {
            let new = !seen.contains(address);
            seen.push(*address);
            new
        })
        .map(|(_, route, address)| (route, address))
        .collect()
}

/// How long what a route resolved to, or that it resolved to nothing, is
/// used again. A satellite opens a connection for each client session,
/// and a name that does not resolve, such as a `.local` name away from
/// home, would make each of them wait out [`RESOLVE_WAIT`] again.
const RESOLVED_FOR: Duration = Duration::from_secs(30);

type Resolved = Result<Vec<SocketAddr>, String>;

/// What a route last resolved to.
#[derive(Default)]
struct Looked {
    /// That, and when. Held by the lookup that runs.
    last: tokio::sync::Mutex<Option<(tokio::time::Instant, Resolved)>>,
    failed: AtomicBool,
}

static LOOKED: LazyLock<Mutex<HashMap<String, Arc<Looked>>>> = LazyLock::new(Mutex::default);

/// What `lookup`, which is [`resolve`], gives for `route`, or gave within
/// [`RESOLVED_FOR`]. One lookup of a route runs at a time: a dial that comes
/// meanwhile takes what that one finds.
///
/// If `is_brief`, a route that gave nothing the last time is waited for no longer
/// than [`HEAD_START`]: away from home a system can take seconds to give a
/// `.local` name up. `None` if that was not enough. The lookup goes on all the
/// same, for later dials.
async fn resolve_recently(
    route: String,
    is_brief: bool,
    lookup: impl Future<Output = Resolved> + Send + 'static,
) -> Option<Resolved> {
    let looked = {
        let mut routes = LOOKED.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(routes.entry(route).or_default())
    };
    let is_brief = is_brief && looked.failed.load(Ordering::Relaxed);
    let looking = tokio::spawn(async move {
        let mut last = looked.last.lock().await;
        if let Some((at, resolved)) = &*last
            && at.elapsed() < RESOLVED_FOR
        {
            return resolved.clone();
        }
        let resolved = lookup.await;
        looked.failed.store(resolved.is_err(), Ordering::Relaxed);
        *last = Some((tokio::time::Instant::now(), resolved.clone()));
        resolved
    });
    let found = if is_brief {
        tokio::time::timeout(HEAD_START, looking).await.ok()?
    } else {
        looking.await
    };
    Some(found.unwrap_or_else(|error| Err(error.to_string())))
}

/// Asks the server at `route` for its descriptor with a fresh nonce, over
/// TLS pinned to `key`, and returns it if that server is the hub `hub`: it
/// has that ID, proves it holds `key`, is a hub, and speaks this server's
/// contract. A satellite joining asks it before it sends the invite's
/// secret. Nothing but the nonce is sent.
pub(crate) async fn reach(
    route: SocketAddr,
    hub: Id,
    key: &[u8; 32],
    entropy: &dyn Entropy,
) -> Result<PublicDescriptor, String> {
    let mut nonce = [0; 16];
    entropy
        .fill(&mut nonce)
        .map_err(|error| error.to_string())?;
    let path = format!(
        "{}?{NONCE_PARAM}={}",
        route::DESCRIPTOR,
        hex::encode(&nonce)
    );
    // Over TLS pinned to the key the invite names, so what answers is the
    // hub before anything is read from it, or nothing is.
    let stream = crate::tls::dial(route, *key, CONNECT_WAIT)
        .await
        .map_err(|error| error.to_string())?;
    let answer = ritornel_client::get_over(stream, route, &path, None)
        .await
        .map_err(|error| error.to_string())?;
    if answer.status != 200 {
        return Err(format!("it answered with HTTP {}", answer.status));
    }
    let descriptor: PublicDescriptor = match serde_json::from_slice(&answer.body) {
        Ok(descriptor) => descriptor,
        Err(_) => {
            return Err(match advertised_range(&answer.body) {
                Some(hub) if !ContractRange::CURRENT.overlaps(hub) => versions_incompatible(
                    hub.version,
                    hub.min,
                    CONTRACT_VERSION,
                    MIN_CONTRACT_VERSION,
                ),
                _ => "what answered is not a Ritornel server".to_owned(),
            });
        }
    };
    let proof = descriptor
        .proof
        .as_deref()
        .and_then(hex::decode_array::<64>);
    let proved = descriptor.server_id == hub.into()
        && descriptor.public_key.as_deref() == Some(hex::encode(key).as_str())
        && proof.is_some_and(|proof| {
            ritornel_engine::verify_signature(
                key,
                &descriptor_proof(
                    hub.into(),
                    descriptor.contract_version,
                    descriptor.min_contract_version,
                    &nonce,
                ),
                &proof,
            )
        });
    if !proved {
        return Err("another server answered there, not the hub the link names".to_owned());
    }
    if !ContractRange::CURRENT.overlaps(ContractRange::new(
        descriptor.contract_version,
        descriptor.min_contract_version,
    )) {
        return Err(versions_incompatible(
            descriptor.contract_version,
            descriptor.min_contract_version,
            CONTRACT_VERSION,
            MIN_CONTRACT_VERSION,
        ));
    }
    if descriptor.role != ServerRole::Hub {
        return Err("that server is no longer a library's hub".to_owned());
    }
    Ok(descriptor)
}

/// The contract range a peer's descriptor or link request says it speaks,
/// read from its JSON alone, for one of another version whose other fields
/// this server cannot read. One that names no floor has its own version as
/// its floor, as releases before floors did. A floor that is not a number,
/// or above the version, is no range.
pub(crate) fn advertised_range(body: &[u8]) -> Option<ContractRange> {
    ContractRange::advertised(&serde_json::from_slice(body).ok()?)
}

/// What a satellite is told when it and its hub have no overlapping contract
/// range: which side is behind, and so which to update. The hub says it from
/// the satellite's side too, since the satellite shows it.
pub(crate) fn versions_incompatible(
    hub: u32,
    hub_min: u32,
    satellite: u32,
    satellite_min: u32,
) -> String {
    let hub_range = ContractRange::new(hub, hub_min);
    let sat_range = ContractRange::new(satellite, satellite_min);
    let advice = if !hub_range.is_valid() || !sat_range.is_valid() {
        "one side advertised an invalid contract range"
    } else if hub < satellite_min {
        "update the hub, which is the older"
    } else {
        "update this server, which is the older"
    };
    format!(
        "this server and its hub speak incompatible versions of the contract (the hub \
         {hub} [min {hub_min}], this server {satellite} [min {satellite_min}]): {advice}"
    )
}

/// Trades the invite's secret for a link session at the hub at `route`.
pub(crate) async fn request(
    route: SocketAddr,
    invite: &InviteLink,
    server_id: Id,
    name: &str,
    signer: &Signer,
) -> Result<LinkGranted, String> {
    let asked = LinkRequest {
        secret: SecretString::new(hex::encode(&invite.secret)),
        server_id: server_id.into(),
        name: name.to_owned(),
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
    };
    // The secret travels inside TLS pinned to the invite's key, so only
    // the hub can read it.
    let stream = crate::tls::dial(route, invite.key, CONNECT_WAIT)
        .await
        .map_err(|error| error.to_string())?;
    let answer = ritornel_client::post_over(stream, route, route::LINK, None, &asked)
        .await
        .map_err(|error| error.to_string())?;
    match answer.status {
        200 => serde_json::from_slice(&answer.body)
            .map_err(|_| "the hub's answer could not be read".to_owned()),
        403 => Err(
            "the hub refused the link: it has been used, has expired, or the hub has restarted \
             since it was made. Make another with `ritornelctl link invite` on the hub"
                .to_owned(),
        ),
        _ => Err(String::from_utf8_lossy(&answer.body).trim().to_owned()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn older_descriptor_is_read_for_its_range() {
        let v14 = serde_json::json!({
            "serverId": "11111111-1111-1111-1111-111111111111",
            "contractVersion": 14,
            "minContractVersion": 14,
        });
        let range = advertised_range(v14.to_string().as_bytes()).unwrap();
        assert_eq!((range.version, range.min), (14, 14));
        assert!(!ContractRange::CURRENT.overlaps(range));
        let v12 = serde_json::json!({ "contractVersion": 12 });
        let range = advertised_range(v12.to_string().as_bytes()).unwrap();
        assert_eq!((range.version, range.min), (12, 12));
        assert_eq!(advertised_range(b"<html>"), None);
        for unreadable in [
            serde_json::json!({ "contractVersion": 14, "minContractVersion": "bad" }),
            serde_json::json!({ "contractVersion": 14, "minContractVersion": 15 }),
        ] {
            assert_eq!(advertised_range(unreadable.to_string().as_bytes()), None);
        }
    }

    #[test]
    fn an_invite_works_once_and_wrong_secrets_end_none() {
        let invites = Invites::default();
        let entropy = ritornel_engine::OsEntropy;
        let grant = SessionGrant::for_role(ritornel_contract::TokenRole::Personal);
        let first = invites.issue(&entropy, grant.clone()).unwrap();
        assert_eq!(invites.redeem(&first), Some(grant.clone()));
        assert_eq!(invites.redeem(&first), None);

        let second = invites.issue(&entropy, grant.clone()).unwrap();
        for _ in 0..100 {
            assert_eq!(invites.redeem(&[0; 32]), None);
        }
        assert_eq!(invites.redeem(&second), Some(grant));
    }

    #[test]
    fn a_link_session_is_held_until_it_ends_and_then_says_so() {
        let sessions = LinkSessions::default();
        let held = |server, session| Peer {
            server: Id::from_bytes([server; 16]),
            session: Id::from_bytes([session; 16]),
            grant: SessionGrant::for_role(ritornel_contract::TokenRole::Personal),
        };
        let (old, new, other) = (held(1, 3), held(1, 5), held(2, 4));
        let token = |peer: &Peer| SessionToken::new(peer.session.to_string());
        for peer in [&old, &new, &other] {
            sessions.add(token(peer).hash(), peer.clone());
        }
        // Both of one satellite's work, while it replaces one with the other.
        assert_eq!(sessions.of(old.server), 2);
        assert_eq!(sessions.peer(&token(&old)), Some(old.clone()));
        assert_eq!(sessions.peer(&token(&new)), Some(new.clone()));
        let ending = sessions.ended(old.session).unwrap();
        let staying = sessions.ended(new.session).unwrap();

        let ended = sessions.end(|peer| peer.session == old.session);
        assert_eq!(ended, [old.session]);
        assert_eq!(sessions.peer(&token(&old)), None);
        assert!(!sessions.is_current(old.server, old.session));
        assert!(ending.has_changed().is_err());
        assert!(sessions.ended(old.session).is_none());
        // The others stay.
        assert_eq!(staying.has_changed().ok(), Some(false));
        assert!(sessions.is_current(new.server, new.session));
        assert_eq!(sessions.peer(&token(&other)), Some(other.clone()));
    }

    #[test]
    fn a_version_mismatch_says_which_side_to_update() {
        assert!(versions_incompatible(15, 15, 14, 14).contains("update this server"));
        assert!(versions_incompatible(13, 13, 14, 14).contains("update the hub"));
        assert!(
            versions_incompatible(13, 13, 14, 14)
                .contains("the hub 13 [min 13], this server 14 [min 14]")
        );
    }

    #[test]
    fn a_new_listen_record_is_a_new_contract() {
        // `link.observation` carries the listen record as JSON, which the
        // contract's digest does not see. A hub and a satellite that agree
        // on the contract must agree on the record too, so a change to the
        // record raises CONTRACT_VERSION, and this pair with it.
        assert_eq!(
            (
                ritornel_contract::CONTRACT_VERSION,
                ritornel_engine::LISTEN_RECORD_VERSION
            ),
            (27, 1),
            "the listen record changed: raise CONTRACT_VERSION too"
        );
    }

    #[test]
    fn only_private_routes_are_dialled() {
        for private in [
            "127.0.0.1",
            "192.168.1.20",
            "10.0.0.2",
            "100.101.7.3",
            "fd7a:115c:a1e0::1",
        ] {
            assert!(is_private_route(private.parse().unwrap()), "{private}");
        }
        for not in ["0.0.0.0", "8.8.8.8", "2001:db8::1"] {
            assert!(!is_private_route(not.parse().unwrap()), "{not}");
        }
        let check = |route: &str| check_routes(&[route.to_owned()]);
        assert!(check("192.168.1.20:4747").is_ok());
        assert!(check("[fd7a:115c:a1e0::1]:4747").is_ok());
        assert!(check("8.8.8.8:4747").is_err());
        // A name is checked when it is dialled, by what it resolves to.
        assert!(check("studio-mac.local:4747").is_ok());
        assert!(check("studio.example-overlay.net:4747").is_ok());
        assert!(check("Studio.Example-Overlay.NET.:4747").is_ok());
        let long = format!("{}.local:4747", "a".repeat(64));
        for wrong in [
            "127.0.0.1:0",
            "8.8.8.8:+4747",
            "-studio.local:4747",
            "studio-.local:4747",
            long.as_str(),
        ] {
            assert!(check(wrong).is_err(), "{wrong}");
        }
        let nine = vec!["192.168.1.20:4747".to_owned(); MAX_ROUTES + 1];
        assert!(check_routes(&nine).is_err());
        for wrong in [
            "attic",
            "attic:",
            "attic:0",
            ":4747",
            "http://attic:4747",
            "at tic:4747",
        ] {
            assert!(check(wrong).is_err(), "{wrong}");
        }
        for route in found_routes(4747) {
            if let Ok(address) = route.parse::<SocketAddr>() {
                assert!(is_private_route(address.ip()), "{route}");
            } else {
                assert!(route.ends_with(".local:4747"), "{route}");
            }
        }
    }

    #[test]
    fn addresses_are_ordered_by_where_they_lead_and_each_tried_once() {
        let routes = |list: &[(&str, &[&str])]| -> Vec<(String, Vec<SocketAddr>)> {
            list.iter()
                .map(|(route, addresses)| {
                    (
                        (*route).to_owned(),
                        addresses.iter().map(|a| a.parse().unwrap()).collect(),
                    )
                })
                .collect()
        };
        let ordered = order(routes(&[
            // A tailnet's name, first as a satellite may have kept it.
            ("studio.example-overlay.net:4747", &["100.64.0.9:4747"]),
            // A name for this network that also gives a tailnet address.
            (
                "studio-mac.local:4747",
                &["100.64.0.9:4747", "192.168.1.20:4747"],
            ),
            ("192.168.1.20:4747", &["192.168.1.20:4747"]),
            ("10.0.0.2:4747", &["10.0.0.2:4747"]),
        ]));
        let ordered: Vec<(&str, String)> = ordered
            .iter()
            .map(|(route, address)| (route.as_str(), address.to_string()))
            .collect();
        assert_eq!(
            ordered,
            [
                ("192.168.1.20:4747", "192.168.1.20:4747".to_owned()),
                ("10.0.0.2:4747", "10.0.0.2:4747".to_owned()),
                (
                    "studio.example-overlay.net:4747",
                    "100.64.0.9:4747".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn a_names_addresses_are_ranked_before_the_cap() {
        let found: Vec<SocketAddr> = [
            "100.64.0.1:4747",
            "100.64.0.2:4747",
            "8.8.8.8:4747",
            "100.64.0.3:4747",
            "100.64.0.4:4747",
            "192.168.1.20:4747",
            "100.64.0.1:4747",
        ]
        .iter()
        .map(|address| address.parse().unwrap())
        .collect();
        let kept = usable("studio.example-overlay.net:4747", &found);
        assert_eq!(kept.len(), MAX_ADDRESSES);
        assert_eq!(kept[0], "192.168.1.20:4747".parse().unwrap());
        assert_eq!(kept[1], "100.64.0.1:4747".parse().unwrap());
    }

    fn at(address: &str) -> (String, SocketAddr) {
        (address.to_owned(), address.parse().unwrap())
    }

    // Time stands still but while every task waits, so what is measured
    // is the dialer's own waiting, exactly, however busy the machine.
    #[tokio::test(start_paused = true)]
    async fn the_best_address_that_answers_soon_is_taken_and_a_silent_one_holds_up_nothing() {
        let (lan, tunnel) = ("192.168.1.20:4747", "100.64.0.1:4747");
        // The better answers a moment later than the next would: it is
        // still taken, since the next is not asked until it has had time.
        let answered = first_answer(vec![at(lan), at(tunnel)], None, |address| async move {
            if address.ip().to_string() == "192.168.1.20" {
                // sleep: the better address answers late, within the stagger.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok::<_, String>(address)
        })
        .await
        .unwrap();
        assert_eq!(answered.1, lan.parse().unwrap());

        // One that never answers: the next is asked after the stagger, not
        // after the whole connect wait.
        let started = tokio::time::Instant::now();
        let answered = first_answer(vec![at(lan), at(tunnel)], None, |address| async move {
            if address.ip().to_string() == "192.168.1.20" {
                std::future::pending::<()>().await;
            }
            Ok::<_, String>(address)
        })
        .await
        .unwrap();
        assert_eq!(answered.1, tunnel.parse().unwrap());
        assert_eq!(started.elapsed(), STAGGER);

        // None answers: each says why.
        let failed = first_answer(vec![at(lan), at(tunnel)], None, |_| async {
            Err::<(), _>("refused".to_owned())
        })
        .await
        .unwrap_err();
        assert_eq!(failed.len(), 2, "{failed:?}");
    }

    const HOME: &str = "192.168.1.20:4747";
    const NAMED: &str = "192.168.1.21:4747";
    const TUNNEL: &str = "100.64.0.1:4747";

    /// What an address does, after so many milliseconds.
    #[derive(Clone, Copy)]
    enum Does {
        Answer(u64),
        Refuse(u64),
        Nothing,
    }
    use Does::{Answer, Nothing, Refuse};

    /// Dials `candidates` when `known` answered last. Returns the one taken, and
    /// those that were dialled, with when.
    async fn dial(
        candidates: &[(&str, Does)],
        known: &str,
    ) -> (Option<String>, Vec<(String, Duration)>) {
        let started = tokio::time::Instant::now();
        let dialled = Mutex::new(Vec::new());
        let open = std::sync::Arc::new(());
        let answered = first_answer(
            candidates.iter().map(|(address, _)| at(address)).collect(),
            Some(known.parse().unwrap()),
            |address| {
                let held = std::sync::Arc::clone(&open);
                let address = address.to_string();
                let does = candidates.iter().find(|next| next.0 == address).unwrap().1;
                dialled.lock().unwrap().push((address, started.elapsed()));
                async move {
                    let _held = held;
                    let (takes, said) = match does {
                        Answer(takes) => (takes, Ok(())),
                        Refuse(takes) => (takes, Err("refused".to_owned())),
                        Nothing => return std::future::pending().await,
                    };
                    // sleep: how long the address takes, on the paused clock.
                    tokio::time::sleep(Duration::from_millis(takes)).await;
                    said
                }
            },
        )
        .await;
        assert_eq!(std::sync::Arc::strong_count(&open), 1, "a loser is open");
        let taken = answered.ok().map(|(route, ..)| route);
        (taken, dialled.into_inner().unwrap())
    }

    fn after(address: &str, wait: Duration) -> (String, Duration) {
        (address.to_owned(), wait)
    }

    #[tokio::test(start_paused = true)]
    async fn silent_home_holds_up_the_known_address_for_a_head_start_only() {
        let (taken, dialled) = dial(&[(HOME, Nothing), (TUNNEL, Answer(3))], TUNNEL).await;
        assert_eq!(taken.as_deref(), Some(TUNNEL));
        assert_eq!(
            dialled,
            [after(HOME, Duration::ZERO), after(TUNNEL, HEAD_START)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn home_that_is_back_is_taken_at_the_next_dial() {
        let (taken, dialled) = dial(&[(HOME, Answer(40)), (TUNNEL, Answer(3))], TUNNEL).await;
        assert_eq!(taken.as_deref(), Some(HOME));
        assert_eq!(dialled, [after(HOME, Duration::ZERO)]);
        // Slower than its head start, and still the first to answer.
        let (taken, dialled) = dial(&[(HOME, Answer(60)), (TUNNEL, Answer(20))], TUNNEL).await;
        assert_eq!(taken.as_deref(), Some(HOME));
        assert_eq!(dialled.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn known_address_passes_over_no_better_one() {
        let hub = [(HOME, Nothing), (NAMED, Answer(3)), (TUNNEL, Answer(3))];
        let (taken, dialled) = dial(&hub, TUNNEL).await;
        assert_eq!(taken.as_deref(), Some(NAMED));
        assert_eq!(
            dialled,
            [after(HOME, Duration::ZERO), after(NAMED, HEAD_START)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn known_address_that_died_leaves_the_next_its_chance() {
        let hub = [(HOME, Nothing), (NAMED, Nothing), (TUNNEL, Answer(3))];
        let (taken, dialled) = dial(&hub, NAMED).await;
        assert_eq!(taken.as_deref(), Some(TUNNEL));
        assert_eq!(dialled[1], after(NAMED, HEAD_START));
        assert_eq!(dialled[2], after(TUNNEL, HEAD_START + STAGGER));
    }

    #[tokio::test(start_paused = true)]
    async fn earlier_failure_takes_nothing_from_a_head_start() {
        let hub = [
            (HOME, Refuse(65)),
            (NAMED, Answer(40)),
            (TUNNEL, Answer(15)),
        ];
        let (taken, dialled) = dial(&hub, TUNNEL).await;
        assert_eq!(taken.as_deref(), Some(NAMED));
        assert_eq!(dialled.len(), 2);
        // What is left of it, and no more.
        let hub = [(HOME, Refuse(65)), (NAMED, Nothing), (TUNNEL, Answer(15))];
        let (_, dialled) = dial(&hub, TUNNEL).await;
        assert_eq!(dialled[2], after(TUNNEL, HEAD_START * 2));
    }

    #[tokio::test(start_paused = true)]
    async fn failure_of_the_last_started_starts_the_next_at_once() {
        let hub = [(HOME, Nothing), (NAMED, Refuse(5)), (TUNNEL, Answer(15))];
        let (taken, dialled) = dial(&hub, TUNNEL).await;
        assert_eq!(taken.as_deref(), Some(TUNNEL));
        let at_once = HEAD_START + Duration::from_millis(5);
        assert_eq!(dialled[2], after(TUNNEL, at_once));
    }

    #[tokio::test(start_paused = true)]
    async fn dead_addresses_are_each_dialled_once() {
        let (taken, dialled) = dial(&[(HOME, Nothing), (TUNNEL, Nothing)], TUNNEL).await;
        assert_eq!(taken, None);
        assert_eq!(dialled.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn known_address_the_link_no_longer_names_is_not_dialled() {
        let (taken, dialled) = dial(&[(HOME, Nothing), (NAMED, Answer(3))], TUNNEL).await;
        assert_eq!(taken.as_deref(), Some(NAMED));
        assert_eq!(
            dialled,
            [after(HOME, Duration::ZERO), after(NAMED, STAGGER)]
        );
    }

    #[tokio::test]
    async fn this_network_is_tried_before_a_name_for_it_and_a_tailnet_last() {
        let routes = [
            "100.64.7.3:4747",
            "localhost:4747",
            "nowhere.invalid:4747",
            "192.168.1.20:4747",
            "10.0.0.2:4747",
        ]
        .map(str::to_owned);
        let (found, problems, _) = candidates(&routes, None).await;
        let order: Vec<_> = found
            .iter()
            .map(|(route, address)| (route.as_str(), address.ip().to_string()))
            .collect();
        assert_eq!(
            order,
            [
                ("192.168.1.20:4747", "192.168.1.20".to_owned()),
                ("10.0.0.2:4747", "10.0.0.2".to_owned()),
                ("localhost:4747", "127.0.0.1".to_owned()),
                ("100.64.7.3:4747", "100.64.7.3".to_owned()),
            ]
        );
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("nowhere.invalid:4747"),
            "{problems:?}"
        );
    }

    /// Looks up the first of `routes`, a name, as a dial does when `known`
    /// answered last. The system gives `gives` after so many milliseconds.
    /// Returns what came, and when.
    async fn look_up(
        routes: &[&str],
        known: Option<&str>,
        (takes, gives): (u64, Resolved),
    ) -> (Option<Resolved>, Duration) {
        let started = tokio::time::Instant::now();
        let lookup = async move {
            // sleep: how long the system takes, on the paused clock.
            tokio::time::sleep(Duration::from_millis(takes)).await;
            gives
        };
        let all: Vec<String> = routes.iter().map(|&route| route.to_owned()).collect();
        let is_brief = needs_no_name(&all, known.map(|at| at.parse().unwrap()));
        let came = resolve_recently(routes[0].to_owned(), is_brief, lookup).await;
        (came, started.elapsed())
    }

    fn away() -> Resolved {
        Err("no answer".to_owned())
    }

    fn home() -> Resolved {
        Ok(vec![HOME.parse().unwrap()])
    }

    /// `name` gave nothing, long enough ago to be looked up again.
    pub(crate) async fn failed_before(name: &str) {
        let (came, _) = look_up(&[name], None, (3000, away())).await;
        assert_eq!(came, Some(away()));
        tokio::time::advance(RESOLVED_FOR).await;
    }

    /// A lookup of `name` that runs, for the dials made meanwhile to share: it
    /// gives `gives` after so many milliseconds.
    pub(crate) async fn lookup_runs(name: &str, takes: u64, gives: Option<SocketAddr>) {
        let gives = gives.map_or_else(away, |at| Ok(vec![at]));
        let lookup = async move {
            // sleep: how long the system takes.
            tokio::time::sleep(Duration::from_millis(takes)).await;
            gives
        };
        let _ = futures_util::poll!(std::pin::pin!(resolve_recently(
            name.to_owned(),
            true,
            lookup
        )));
        // Until it has its turn.
        tokio::task::yield_now().await;
    }

    #[tokio::test(start_paused = true)]
    async fn missing_name_is_waited_for_briefly_beside_an_address_that_answers() {
        let routes = ["missing.local:4747", TUNNEL];
        let dial = || look_up(&routes, Some(TUNNEL), (3000, away()));
        // Nothing is known of it yet.
        assert_eq!(dial().await, (Some(away()), Duration::from_secs(3)));
        assert_eq!(dial().await, (Some(away()), Duration::ZERO));
        tokio::time::advance(RESOLVED_FOR).await;
        assert_eq!(dial().await, (None, HEAD_START));
    }

    /// With no other way to the hub, giving up would leave it unreached.
    #[tokio::test(start_paused = true)]
    async fn slow_name_is_waited_for_in_full_when_no_address_is_known_to_answer() {
        let slow = Duration::from_millis(800);
        for (name, others, known) in [
            // The name alone: with nothing known, as for a join or after a loss,
            // and with the hub at the address the name gave.
            ("alone.local:4747", vec![], None),
            ("where-it-was.local:4747", vec![], Some(HOME)),
            // Beside an address that is out of date.
            ("beside-old.local:4747", vec![NAMED], None),
            ("beside-old-too.local:4747", vec![NAMED], Some(HOME)),
        ] {
            failed_before(name).await;
            let routes = [vec![name], others].concat();
            let (came, took) = look_up(&routes, known, (800, home())).await;
            assert_eq!((came, took), (Some(home()), slow), "{name}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dials_during_a_lookup_take_what_it_finds() {
        let routes = ["shared.local:4747", TUNNEL];
        failed_before(routes[0]).await;
        let first = look_up(&routes, Some(TUNNEL), (200, home()));
        // Its own would fail, and after the first has found the hub.
        let second = look_up(&routes, None, (500, away()));
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first, (None, HEAD_START));
        assert_eq!(second, (Some(home()), Duration::from_millis(200)));
        // sleep: until that failure would have come, on the paused clock.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let later = look_up(&routes, Some(TUNNEL), (0, away())).await;
        assert_eq!(later, (Some(home()), Duration::ZERO));
    }

    #[tokio::test(start_paused = true)]
    async fn name_that_is_back_is_waited_for_in_full_from_then_on() {
        let routes = ["back.local:4747", TUNNEL];
        failed_before(routes[0]).await;
        // Soon enough for this dial.
        let took = Duration::from_millis(40);
        let came = look_up(&routes, Some(TUNNEL), (40, home())).await;
        assert_eq!(came, (Some(home()), took));
        tokio::time::advance(RESOLVED_FOR).await;
        let took = Duration::from_millis(900);
        let came = look_up(&routes, Some(TUNNEL), (900, home())).await;
        assert_eq!(came, (Some(home()), took));
    }

    #[tokio::test]
    async fn a_route_resolves_to_its_private_addresses_only() {
        let resolved = resolve("localhost:4747".to_owned()).await.unwrap();
        assert!(!resolved.is_empty());
        assert!(
            resolved
                .iter()
                .all(|address| address.is_ipv4() && address.ip().is_loopback())
        );
        assert_eq!(
            resolve("192.168.1.20:4747".to_owned()).await.unwrap(),
            vec!["192.168.1.20:4747".parse().unwrap()]
        );
        assert!(resolve("8.8.8.8:4747".to_owned()).await.is_err());
    }
}
