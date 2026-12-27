//! A connection to the server, once one is found (`link.rs` finds it, and
//! finds it again). Calls and events go over `ritornel_client` on one Tokio
//! runtime for the app's life; GPUI's foreground awaits Tokio's join handles
//! directly, since they wake on any executor.
//!
//! Covers come over HTTP (`GET /v1/images/{imageId}/{size}?token=`), on a few
//! kept-alive connections. `ritornel_client::get` reads at most 64 KB of a
//! body, which a large cover passes, so this has its own small GET.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use hyper::client::conn::http1::SendRequest;
use hyper::header::HOST;
use hyper_util::rt::TokioIo;
use ritornel_client::local::LocalServer;
use ritornel_client::{Client, EventReceiver};
use ritornel_contract::methods::{MediaTokenCall, Method, ServerStatus as ServerStatusCall};
use ritornel_contract::{
    CONTRACT_VERSION, ClientKind, Descriptor, ErrorCode, ErrorReason, HelloParams, Id, LibraryId,
    MEDIA_TOKEN_PARAM, MIN_CONTRACT_VERSION, NoParams, Permission, ServerRole, ServerStatus, Topic,
    Versions, capability, route,
};
use tokio::net::TcpStream;
use tokio::runtime::{Handle, Runtime};
use tokio::sync::Semaphore;

/// Covers asked of the server, for the script's `count` step.
static ART_READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many covers have been asked of the server so far.
#[cfg(feature = "dev-tools")]
pub(crate) fn art_reads() -> u64 {
    ART_READS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The runtime calls, events and covers run on, for as long as the app does.
pub(crate) fn rt() -> &'static Handle {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            #[allow(clippy::expect_used)]
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("net")
                .enable_all()
                .build()
                .or_else(|_| fallback_runtime())
                .expect("could not start the desktop network runtime")
        })
        .handle()
}

fn fallback_runtime() -> std::io::Result<Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("net")
        .enable_all()
        .build()
}

/// One session with the server.
pub(crate) struct Net {
    pub client: Arc<Client>,
    pub art: Arc<ArtHttp>,
    pub image_sizes: Vec<u32>,
    /// The server's name, as the title bar shows it.
    pub name: String,
    pub role: ServerRole,
    pub versions: Option<Versions>,
    /// Whether the server holds a library.
    pub holds: bool,
    /// The library's ID when reported by `server.status`.
    pub library_id: Option<LibraryId>,
    /// On a satellite, its hub, and whether it answers.
    pub hub: Option<ritornel_contract::HubStatus>,
    /// Whether the server lists places to play (`players.list`), so the
    /// bar may offer to play somewhere else.
    pub players: bool,
    /// Whether it syncs portable players and folders (`devices.*`).
    pub devices: bool,
    /// Whether this session may read the library, and on a satellite its
    /// hub's too.
    pub reads_library: bool,
    /// Whether this session may change the library, and on a satellite its
    /// hub's too.
    pub changes_library: bool,
    /// Whether this session may choose folders of the server's.
    pub manages_folders: bool,
    /// Whether this session may run server-level operations (such as creating a library).
    pub manages_server: bool,
    /// Whether this session may connect or configure external services (such as Last.fm).
    pub connects_services: bool,
}

/// Whether a session described so may do what `permission` allows, on this
/// server and, on a satellite, through its link to the hub.
fn allowed(descriptor: &Descriptor, permission: Permission) -> bool {
    descriptor.permissions.contains(&permission)
        && descriptor
            .hub_permissions
            .as_ref()
            .is_none_or(|hub| hub.contains(&permission))
}

/// What this session may read, change, and follow, derived from a server's
/// descriptor.
#[derive(Clone, Copy)]
struct Capabilities {
    players: bool,
    devices: bool,
    reads_library: bool,
    changes_library: bool,
    manages_folders: bool,
    manages_server: bool,
    connects_services: bool,
}

impl Capabilities {
    fn of(descriptor: &Descriptor) -> Self {
        let reads_library = allowed(descriptor, Permission::LibraryRead);
        let changes_library = allowed(descriptor, Permission::LibraryWrite);
        // Local-only permissions: hub-only calls are refused on satellites regardless.
        let manages_folders = descriptor.permissions.contains(&Permission::FoldersManage);
        let manages_server = descriptor.permissions.contains(&Permission::ServerManage);
        let connects_services = descriptor
            .permissions
            .contains(&Permission::ServicesConnect);
        let players = descriptor.server.has(capability::PLAYERS);
        // While a satellite's hub is away, `hub_capabilities` is `None` and the
        // satellite retains its last known `devices` flag in `server.capabilities`.
        let has_devices = descriptor.server.has(capability::DEVICES)
            && descriptor
                .hub_capabilities
                .as_deref()
                .is_none_or(|hub| hub.iter().any(|flag| flag == capability::DEVICES));
        let devices = has_devices && reads_library;
        Self {
            players,
            devices,
            reads_library,
            changes_library,
            manages_folders,
            manages_server,
            connects_services,
        }
    }
}

impl Net {
    /// Opens a session with a server that has been found: says hello,
    /// subscribes to everything the app follows, and reads what the Library
    /// page needs to say. The events come back apart, to be read on a task
    /// of their own; their end is the session's.
    pub(crate) async fn open(
        server: &LocalServer,
    ) -> Result<(Self, EventReceiver), ritornel_client::Error> {
        let mut client = server.connect().await?;
        let descriptor = client
            .hello(&HelloParams {
                presence: None,
                name: "ritornel-desktop-gpui".to_owned(),
                kind: ClientKind::Desktop,
                version: env!("RITORNEL_VERSION_DISPLAY").to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await?;
        let events = client.take_events();
        let initial = Capabilities::of(&descriptor);
        let mut topics = vec![
            Topic::Servers,
            // Scans and imports as they run, for Settings.
            Topic::Jobs,
            Topic::Library,
            Topic::Playback,
            Topic::Progress,
            Topic::Queue,
        ];
        if initial.players {
            topics.push(Topic::Players);
        }
        if initial.devices {
            topics.push(Topic::Devices);
        }
        client.subscribe(&topics).await?;
        // `events.subscribe` can deliver a newer server snapshot directly into
        // `client.descriptor()` without emitting a separate `servers` event.
        let caps = client
            .descriptor()
            .map_or(initial, |desc| Capabilities::of(&desc));
        let mut add = Vec::new();
        let mut remove = Vec::new();
        if caps.players && !initial.players {
            add.push(Topic::Players);
        }
        if caps.devices && !initial.devices {
            add.push(Topic::Devices);
        } else if !caps.devices && initial.devices {
            remove.push(Topic::Devices);
        }
        if !add.is_empty() {
            client.subscribe(&add).await?;
        }
        if !remove.is_empty() {
            let _ = client.unsubscribe(&remove).await;
        }
        // A session of the local owner is `full`, and may read the status.
        let (token, status) = tokio::join!(
            client.call::<MediaTokenCall>(&NoParams {}),
            client.call::<ServerStatusCall>(&NoParams {}),
        );
        let token = token?.token.into_inner();
        let status = status.ok();
        let art = Arc::new(ArtHttp::new(server.endpoint, token));
        Ok((
            Self {
                client: Arc::new(client),
                art,
                image_sizes: descriptor.server.image_sizes,
                name: status
                    .as_ref()
                    .map_or(descriptor.server.name, |status| status.name.clone()),
                role: status
                    .as_ref()
                    .map_or(descriptor.server.role, |status| status.role),
                versions: status.as_ref().map(|status| status.versions.clone()),
                holds: status
                    .as_ref()
                    .is_none_or(|status| status.library.is_some()),
                library_id: status
                    .as_ref()
                    .and_then(|status| status.library.as_ref().map(|library| library.library_id)),
                hub: status.as_ref().and_then(|status| status.hub.clone()),
                players: caps.players,
                devices: caps.devices,
                reads_library: caps.reads_library,
                changes_library: caps.changes_library,
                manages_folders: caps.manages_folders,
                manages_server: caps.manages_server,
                connects_services: caps.connects_services,
            },
            events,
        ))
    }

    /// The same session, with what the server now says of itself.
    pub(crate) fn restated(&self, status: &ServerStatus) -> Self {
        let caps = self.client.descriptor().map_or(
            Capabilities {
                players: self.players,
                devices: self.devices,
                reads_library: self.reads_library,
                changes_library: self.changes_library,
                manages_folders: self.manages_folders,
                manages_server: self.manages_server,
                connects_services: self.connects_services,
            },
            |descriptor| {
                let mut caps = Capabilities::of(&descriptor);
                // While a satellite's hub is temporarily away, `hub_permissions`
                // is absent: keep the last known hub permissions so edit
                // controls do not briefly appear on a read-only link.
                if self.role == ServerRole::Satellite
                    && status.role == ServerRole::Satellite
                    && descriptor.hub_permissions.is_none()
                {
                    caps.reads_library = self.reads_library;
                    caps.changes_library = self.changes_library;
                    caps.devices = caps.devices && caps.reads_library;
                }
                caps
            },
        );
        Self {
            client: Arc::clone(&self.client),
            art: Arc::clone(&self.art),
            image_sizes: self.image_sizes.clone(),
            name: status.name.clone(),
            role: status.role,
            versions: Some(status.versions.clone()),
            holds: status.library.is_some(),
            library_id: status.library.as_ref().map(|library| library.library_id),
            hub: status.hub.clone(),
            players: caps.players,
            devices: caps.devices,
            reads_library: caps.reads_library,
            changes_library: caps.changes_library,
            manages_folders: caps.manages_folders,
            manages_server: caps.manages_server,
            connects_services: caps.connects_services,
        }
    }

    /// Whether this server is a satellite linked to a hub.
    pub(crate) fn is_satellite(&self) -> bool {
        self.role == ServerRole::Satellite
    }

    /// The hub's name on a satellite, if known and non-empty.
    pub(crate) fn hub_name(&self) -> Option<&str> {
        self.hub
            .as_ref()
            .map(|hub| hub.name.as_str().trim())
            .filter(|name| !name.is_empty())
    }

    /// Whether this session may manage folders and watching on this server
    /// (`sources.setWatching`, `images.folders`, `images.import`): requires
    /// `folders:manage` and is refused on satellites.
    pub(crate) fn can_manage_folders(&self) -> bool {
        !self.is_satellite() && self.manages_folders
    }

    /// Whether this session may add a music folder (`sources.add`, plus
    /// `library.create` when unassigned): refused on satellites.
    pub(crate) fn can_add_folder(&self) -> bool {
        self.can_manage_folders() && (self.role != ServerRole::Unassigned || self.manages_server)
    }

    /// Whether this session may connect Last.fm or toggle scrobbling
    /// (`lastfm.signInStart`, `lastfm.signInFinish`, `lastfm.signOut`,
    /// `lastfm.setScrobbling`): requires `services:connect`, refused on satellites.
    pub(crate) fn can_manage_lastfm(&self) -> bool {
        !self.is_satellite() && self.connects_services
    }

    /// Whether the server, or the hub behind a satellite, is known to speak a
    /// contract older than `M`. Nothing is known of a hub that is away.
    pub(crate) fn predates<M: Method>(&self) -> bool {
        // Asked many times a frame, and nearly always no, which takes no copy of
        // the descriptor to say.
        if self.client.can::<M>() {
            return false;
        }
        self.client.descriptor().is_some_and(|desc| {
            let spoken = desc.server.contract_version;
            let hub = match desc.server.role {
                ServerRole::Satellite => desc.hub_contract_version,
                ServerRole::Hub | ServerRole::Unassigned => None,
            };
            hub.map_or(spoken, |hub| hub.min(spoken)) < M::SINCE
        })
    }

    /// Whether `other` is the same server session, even after its status was
    /// read again (`restated`).
    pub(crate) fn same_session(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.client, &other.client)
    }

    /// A session over `client` with `role`, for tests.
    #[cfg(test)]
    pub(crate) fn test_session(client: Arc<Client>, role: ServerRole) -> Self {
        Self {
            client,
            art: Arc::new(ArtHttp::at(SocketAddr::from(([127, 0, 0, 1], 9)))),
            image_sizes: vec![300],
            name: "Test Server".to_owned(),
            role,
            versions: None,
            holds: role != ServerRole::Unassigned,
            library_id: None,
            hub: None,
            players: false,
            devices: false,
            reads_library: true,
            changes_library: true,
            manages_folders: true,
            manages_server: true,
            connects_services: true,
        }
    }

    /// A session over `client`, for tests: a satellite whose hub answers
    /// or not, with no covers to read.
    #[cfg(test)]
    pub(crate) fn satellite(client: Arc<Client>, answers: bool) -> Self {
        let id = ritornel_contract::Id::from_bytes([1; 16]);
        Self {
            client,
            art: Arc::new(ArtHttp::at(SocketAddr::from(([127, 0, 0, 1], 9)))),
            image_sizes: vec![300],
            name: "Study Mac".to_owned(),
            role: ritornel_contract::ServerRole::Satellite,
            versions: None,
            holds: true,
            library_id: Some(id.into()),
            hub: Some(ritornel_contract::HubStatus {
                server_id: id.into(),
                name: "Studio Mac".to_owned(),
                library_id: id.into(),
                epoch: 1,
                routes: Vec::new(),
                linked_at_ms: 0,
                answers: Some(answers),
                since_at_ms: Some(0),
                route: None,
                problem: None,
            }),
            players: false,
            devices: false,
            reads_library: true,
            changes_library: true,
            manages_folders: true,
            manages_server: true,
            connects_services: true,
        }
    }

    /// The same, on a server that syncs devices, for tests.
    #[cfg(test)]
    pub(crate) fn with_devices(mut self) -> Self {
        self.devices = true;
        self
    }

    /// The same, on a server that lists places to play, for tests.
    #[cfg(test)]
    pub(crate) fn with_players(mut self) -> Self {
        self.players = true;
        self
    }

    /// The same, reading pictures from `endpoint` at `sizes`, for tests.
    #[cfg(test)]
    pub(crate) fn with_art(mut self, endpoint: SocketAddr, sizes: Vec<u32>) -> Self {
        self.art = Arc::new(ArtHttp::at(endpoint));
        self.image_sizes = sizes;
        self
    }

    /// The same, reporting `library_id`, for tests.
    #[cfg(test)]
    pub(crate) fn with_library_id(mut self, library_id: LibraryId) -> Self {
        self.library_id = Some(library_id);
        if let Some(hub) = &mut self.hub {
            hub.library_id = library_id;
        }
        self
    }

    pub(crate) fn rt(&self) -> &'static Handle {
        rt()
    }

    /// The bucket a cover drawn `px` pixels wide is asked for at.
    pub(crate) fn bucket(&self, px: u32) -> u32 {
        bucket_in(&self.image_sizes, px)
    }
}

/// Whether moving from a session with `(prev_holds, prev_library)` to `next`
/// leaves the library that earlier navigation state belonged to.
pub(crate) fn library_switched(
    prev_holds: bool,
    prev_library: Option<LibraryId>,
    next: &Net,
) -> bool {
    if !prev_holds {
        return false;
    }
    if !next.holds {
        return true;
    }
    matches!((prev_library, next.library_id), (Some(a), Some(b)) if a != b)
}

/// Whether a call was refused because the server holds no library yet.
pub(crate) fn no_library(error: &ritornel_client::Error) -> bool {
    matches!(
        error,
        ritornel_client::Error::Call(rpc)
            if rpc.known_kind() == ErrorCode::Unavailable
                && rpc.reason() == Some(ErrorReason::NoLibrary)
    )
}

/// Whether a call was refused because the requested record or artist is no
/// longer in the library (or the server holds no library).
pub(crate) fn not_found(error: &ritornel_client::Error) -> bool {
    no_library(error)
        || matches!(
            error,
            ritornel_client::Error::Call(rpc) if rpc.known_kind() == ErrorCode::NotFound
        )
}

/// Whether the server explicitly refused the call's parameters as invalid for
/// this scope (for example a filter not supported in the requested scope).
pub(crate) fn invalid(error: &ritornel_client::Error) -> bool {
    matches!(
        error,
        ritornel_client::Error::Call(rpc) if rpc.known_kind() == ErrorCode::Invalid
    )
}

/// A few HTTP/1.1 connections to the server, kept alive between covers.
pub(crate) struct ArtHttp {
    endpoint: SocketAddr,
    token: String,
    idle: Mutex<Vec<SendRequest<Empty<Bytes>>>>,
    in_flight: Semaphore,
    timeout: Duration,
}

/// The largest cover read: 1024 pixels square is well under it.
const MAX_ART_BYTES: usize = 8 * 1024 * 1024;
/// Most cover fetches run at once, across the wall and any open view, so a
/// prolific artist or album page does not open dozens of sockets at once.
const MAX_ART_IN_FLIGHT: usize = 12;

/// Why a cover could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoArt {
    /// The server has none: asked again, it gives the same answer.
    Missing,
    /// It could not be read this time: the connection, or the server, failed.
    Failed,
}

impl ArtHttp {
    fn new(endpoint: SocketAddr, token: String) -> Self {
        Self {
            endpoint,
            token,
            idle: Mutex::new(Vec::new()),
            in_flight: Semaphore::new(MAX_ART_IN_FLIGHT),
            timeout: Duration::from_secs(10),
        }
    }

    #[cfg(test)]
    pub(crate) fn at(endpoint: SocketAddr) -> Self {
        Self::new(endpoint, String::new())
    }

    /// Reads one cover. Dropped part way, the connection is closed, and the
    /// server drops the cover from its queue if it has not begun it. A kept
    /// connection the server has closed meanwhile fails before it is
    /// answered: the cover is asked for once more, on a new one.
    pub(crate) async fn get(&self, art: Id, size: u32) -> Result<Vec<u8>, NoArt> {
        let _permit = self.in_flight.acquire().await.map_err(|_| NoArt::Failed)?;
        tokio::time::timeout(self.timeout, self.read(art, size))
            .await
            .map_err(|_| NoArt::Failed)?
    }

    async fn read(&self, art: Id, size: u32) -> Result<Vec<u8>, NoArt> {
        ART_READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let kept = self
            .idle
            .lock()
            .ok()
            .and_then(|mut idle| idle.pop())
            .filter(|sender| !sender.is_closed());
        let asked = match kept {
            Some(sender) => match self.ask(sender, art, size).await {
                Ok(asked) => asked,
                Err(_) => self.ask(self.open().await?, art, size).await?,
            },
            None => self.ask(self.open().await?, art, size).await?,
        };
        let (sender, response) = asked;
        let status = response.status();
        let body = Limited::new(response.into_body(), MAX_ART_BYTES)
            .collect()
            .await
            .map_err(|_| NoArt::Failed)?
            .to_bytes();
        // At most MAX_ART_IN_FLIGHT permits exist, so the idle pool stays bounded.
        if let Ok(mut idle) = self.idle.lock() {
            idle.push(sender);
        }
        if status.is_success() {
            Ok(body.to_vec())
        } else if status == hyper::StatusCode::NOT_FOUND {
            Err(NoArt::Missing)
        } else {
            Err(NoArt::Failed)
        }
    }

    /// A new connection to the server.
    async fn open(&self) -> Result<SendRequest<Empty<Bytes>>, NoArt> {
        let stream = TcpStream::connect(self.endpoint)
            .await
            .map_err(|_| NoArt::Failed)?;
        stream.set_nodelay(true).map_err(|_| NoArt::Failed)?;
        ritornel_client::set_tcp_keepalive(&stream);
        let (sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|_| NoArt::Failed)?;
        tokio::spawn(connection);
        Ok(sender)
    }

    /// Asks for a cover on `sender`, and hands it back with the answer's head.
    async fn ask(
        &self,
        mut sender: SendRequest<Empty<Bytes>>,
        art: Id,
        size: u32,
    ) -> Result<
        (
            SendRequest<Empty<Bytes>>,
            hyper::Response<hyper::body::Incoming>,
        ),
        NoArt,
    > {
        sender.ready().await.map_err(|_| NoArt::Failed)?;
        let path = format!(
            "{}/{}/{size}?{MEDIA_TOKEN_PARAM}={}",
            route::IMAGES,
            ritornel_contract::ImageId::from(art),
            self.token
        );
        let request = hyper::Request::get(path)
            .header(HOST, self.endpoint.to_string())
            .body(Empty::<Bytes>::new())
            .map_err(|_| NoArt::Failed)?;
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| NoArt::Failed)?;
        Ok((sender, response))
    }
}

/// The smallest of the server's sizes `sizes` that is at least `px`, or its
/// largest.
pub(crate) fn bucket_in(sizes: &[u32], px: u32) -> u32 {
    sizes
        .iter()
        .copied()
        .find(|size| *size >= px)
        .or_else(|| sizes.last().copied())
        .unwrap_or(256)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn fallback_runs_spawned_tasks() -> Result<(), Box<dyn std::error::Error>> {
        let runtime = fallback_runtime()?;
        let (sent, received) = std::sync::mpsc::channel();
        runtime.handle().spawn(async move { sent.send(()) });
        received.recv_timeout(Duration::from_secs(5))?;
        Ok(())
    }

    #[tokio::test]
    async fn restated_refreshes_devices_from_descriptor_without_role_change()
    -> Result<(), Box<dyn std::error::Error>> {
        use ritornel_contract::{
            Event, Frame, Limits, ListSupport, PublicDescriptor, Response, ServerId, ServerInfo,
            ServersEvent,
        };
        use serde_json::json;

        let server_id = ServerId::from(Id::from_bytes([9; 16]));
        let (send, mut calls) = tokio::sync::mpsc::channel::<String>(32);
        let (answer, receive) = tokio::sync::mpsc::channel::<String>(32);
        let mut client = Client::over_memory(send, receive);
        let mut events = client.take_events();
        let client = Arc::new(client);
        let hello_descriptor = Descriptor {
            server: PublicDescriptor {
                server_id,
                name: "Study Mac".to_owned(),
                role: ServerRole::Satellite,
                revision: 1,
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
                capabilities: vec![capability::LINK.to_owned(), capability::PLAYERS.to_owned()],
                lists: ListSupport::for_server(
                    ServerRole::Satellite,
                    CONTRACT_VERSION,
                    Some(CONTRACT_VERSION),
                ),
                image_sizes: vec![300],
                limits: Limits {
                    max_message_bytes: 1 << 20,
                    max_page_rows: 200,
                },
                public_key: None,
                proof: None,
            },
            permissions: vec![Permission::LibraryRead, Permission::LibraryWrite],
            token_role: None,
            hub_permissions: Some(vec![Permission::LibraryRead]),
            hub_contract_version: Some(CONTRACT_VERSION),
            hub_min_contract_version: Some(MIN_CONTRACT_VERSION),
            hub_capabilities: Some(vec![capability::LINK.to_owned()]),
        };
        let answer_task = answer.clone();
        let responder = tokio::spawn(async move {
            while let Some(text) = calls.recv().await {
                if let Ok(Frame::Request(req)) = Frame::decode(&text)
                    && req.method == "server.hello"
                {
                    let frame = Frame::Response(Response {
                        id: Some(req.id),
                        outcome: Ok(json!(hello_descriptor)),
                    });
                    let _ = answer_task.send(frame.encode()).await;
                }
            }
        });
        client
            .hello(&HelloParams {
                presence: None,
                name: "ritornel-desktop-gpui".to_owned(),
                kind: ClientKind::Desktop,
                version: "0.2.0".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: MIN_CONTRACT_VERSION,
            })
            .await?;
        let status: ServerStatus = serde_json::from_value(json!({
            "serverId": server_id,
            "name": "Study Mac",
            "role": "satellite",
            "versions": {
                "server": "0.2.0",
                "contract": CONTRACT_VERSION,
                "sqlite": "3.45.0",
                "librarySchema": 1,
                "serverSchema": 1
            },
            "freeDisk": { "availableBytes": 1000, "totalBytes": 2000 },
        }))?;
        let mut net = Net::satellite(Arc::clone(&client), true);
        net.changes_library = false;
        assert!(!net.devices);

        let push = |rev: u64,
                    caps: Vec<&str>,
                    hub_caps: Option<Vec<&str>>,
                    hub_perms: Option<Vec<Permission>>| {
            let ev = ServersEvent {
                server: ServerInfo {
                    server_id,
                    name: "Study Mac".to_owned(),
                    role: ServerRole::Satellite,
                    is_this_server: true,
                    reachable: true,
                    revision: rev,
                },
                capabilities: caps.into_iter().map(str::to_owned).collect(),
                hub_permissions: hub_perms,
                hub_contract_version: hub_caps.as_ref().map(|_| CONTRACT_VERSION),
                hub_min_contract_version: hub_caps.as_ref().map(|_| MIN_CONTRACT_VERSION),
                hub_capabilities: hub_caps
                    .map(|list| list.into_iter().map(str::to_owned).collect()),
            };
            Frame::Notification(ritornel_contract::Notification {
                method: ritornel_contract::EVENT_METHOD.to_owned(),
                params: Some(serde_json::to_value(Event::Servers(ev)).unwrap_or_default()),
            })
            .encode()
        };

        // Hub gains portable sync without changing role.
        answer
            .send(push(
                2,
                vec![capability::LINK, capability::PLAYERS, capability::DEVICES],
                Some(vec![capability::LINK, capability::DEVICES]),
                Some(vec![Permission::LibraryRead]),
            ))
            .await?;
        let _ = events.recv().await;
        let gained = net.restated(&status);
        assert!(
            gained.devices && !gained.changes_library,
            "restated must gain devices while keeping read-only hub permissions"
        );

        // Hub temporarily goes away: server keeps capability::DEVICES while
        // hub_capabilities and hub_permissions are None.
        answer
            .send(push(
                3,
                vec![capability::LINK, capability::PLAYERS, capability::DEVICES],
                None,
                None,
            ))
            .await?;
        let _ = events.recv().await;
        let away = gained.restated(&status);
        assert!(
            away.devices && !away.changes_library,
            "temporary hub absence must keep devices and read-only hub permissions"
        );

        // Hub returns without portable sync, still role Satellite.
        answer
            .send(push(
                4,
                vec![capability::LINK, capability::PLAYERS],
                Some(vec![capability::LINK]),
                Some(vec![Permission::LibraryRead]),
            ))
            .await?;
        let _ = events.recv().await;
        let lost = away.restated(&status);
        assert!(
            !lost.devices,
            "restated must drop devices when descriptor loses capability::DEVICES"
        );

        // Devices stays off when the link lacks library:read even with DEVICES.
        answer
            .send(push(
                5,
                vec![capability::LINK, capability::PLAYERS, capability::DEVICES],
                Some(vec![capability::LINK, capability::DEVICES]),
                Some(vec![]),
            ))
            .await?;
        let _ = events.recv().await;
        let unread = lost.restated(&status);
        assert!(
            !unread.devices && !unread.reads_library,
            "devices must require library:read permission"
        );

        responder.abort();
        Ok(())
    }

    #[tokio::test]
    async fn stalled_cover_releases_its_permit() -> Result<(), Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut art = ArtHttp::at(listener.local_addr()?);
        art.timeout = Duration::from_millis(50);
        let request = art.get(Id::from_bytes([1; 16]), 256);
        let stalled = async {
            // Keep the accepted socket open without answering the request.
            let (socket, result) = tokio::join!(listener.accept(), request);
            let _peer = socket?;
            assert_eq!(result, Err(NoArt::Failed));
            assert_eq!(art.in_flight.available_permits(), MAX_ART_IN_FLIGHT);
            Ok(())
        };
        tokio::time::timeout(Duration::from_secs(5), stalled).await?
    }

    #[test]
    fn art_http_bounds_in_flight_requests_and_idle_connections()
    -> Result<(), Box<dyn std::error::Error>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = listener.local_addr()?;
            let active = Arc::new(AtomicUsize::new(0));
            let peak = Arc::new(AtomicUsize::new(0));
            let server_active = Arc::clone(&active);
            let server_peak = Arc::clone(&peak);
            let server = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let active = Arc::clone(&server_active);
                    let peak = Arc::clone(&server_peak);
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 512];
                        while let Ok(n) = socket.read(&mut chunk).await {
                            if n == 0 {
                                break;
                            }
                            if let Some(bytes) = chunk.get(..n) {
                                buf.extend_from_slice(bytes);
                            }
                            while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                buf.drain(..end + 4);
                                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                                peak.fetch_max(now, Ordering::SeqCst);
                                // sleep: a slow reply, so that requests overlap
                                // if the bound lets them.
                                tokio::time::sleep(Duration::from_millis(25)).await;
                                let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                                let sent = socket.write_all(reply).await.is_ok();
                                active.fetch_sub(1, Ordering::SeqCst);
                                if !sent {
                                    return;
                                }
                            }
                        }
                    });
                }
            });

            let art = Arc::new(ArtHttp::at(endpoint));
            let mut tasks = Vec::new();
            for i in 0..(MAX_ART_IN_FLIGHT * 3) {
                let art = Arc::clone(&art);
                let id = Id::from_bytes([i as u8; 16]);
                tasks.push(tokio::spawn(async move { art.get(id, 256).await }));
            }
            for task in tasks {
                let got = tokio::time::timeout(Duration::from_secs(60), task).await??;
                assert_eq!(got, Ok(b"ok".to_vec()));
            }
            assert!(peak.load(Ordering::SeqCst) <= MAX_ART_IN_FLIGHT);
            let idle_len = art.idle.lock().map_or(usize::MAX, |idle| idle.len());
            assert!(idle_len <= MAX_ART_IN_FLIGHT);
            server.abort();
            Ok(())
        })
    }

    #[test]
    fn a_cover_the_server_has_not_is_missing_and_one_it_failed_to_give_is_failed()
    -> Result<(), Box<dyn std::error::Error>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = listener.local_addr()?;
            // The status asked for is the first byte of the art ID.
            let server = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 512];
                        while let Ok(n) = socket.read(&mut chunk).await {
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
                            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                                continue;
                            };
                            let head = String::from_utf8_lossy(buf.get(..end).unwrap_or_default())
                                .into_owned();
                            buf.drain(..end + 4);
                            let status = if head.contains("/image_01010101") {
                                "404 Not Found"
                            } else if head.contains("/image_05050505") {
                                "500 Internal Server Error"
                            } else if head.contains("/image_06060606") {
                                "503 Service Unavailable"
                            } else {
                                "200 OK"
                            };
                            let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\n\r\nok");
                            if socket.write_all(reply.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    });
                }
            });
            let art = ArtHttp::at(endpoint);
            let id = |byte| Id::from_bytes([byte; 16]);
            assert_eq!(art.get(id(1), 256).await, Err(NoArt::Missing));
            assert_eq!(art.get(id(5), 256).await, Err(NoArt::Failed));
            assert_eq!(art.get(id(6), 256).await, Err(NoArt::Failed));
            assert_eq!(art.get(id(2), 256).await, Ok(b"ok".to_vec()));
            server.abort();
            let _ = server.await;

            // No server to answer.
            let gone = ArtHttp::at(endpoint);
            assert_eq!(gone.get(id(2), 256).await, Err(NoArt::Failed));
            Ok(())
        })
    }

    #[test]
    fn a_kept_connection_the_server_has_closed_is_asked_again_on_a_new_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let endpoint = listener.local_addr()?;
            let connections = Arc::new(AtomicUsize::new(0));
            let accepted = Arc::clone(&connections);
            // The first connection answers one request and hangs up on the
            // next, as a server that has let a kept connection go; the
            // others answer every one.
            let server = tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let first = accepted.fetch_add(1, Ordering::SeqCst) == 0;
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 512];
                        let mut answered = 0;
                        while let Ok(n) = socket.read(&mut chunk).await {
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
                            while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                buf.drain(..end + 4);
                                if first && answered == 1 {
                                    return;
                                }
                                let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
                                if socket.write_all(reply).await.is_err() {
                                    return;
                                }
                                answered += 1;
                            }
                        }
                    });
                }
            });
            let art = ArtHttp::at(endpoint);
            let id = Id::from_bytes([2; 16]);
            assert_eq!(art.get(id, 256).await, Ok(b"ok".to_vec()));
            assert_eq!(art.get(id, 256).await, Ok(b"ok".to_vec()));
            assert_eq!(connections.load(Ordering::SeqCst), 2);
            server.abort();
            Ok(())
        })
    }

    #[test]
    fn library_switched_detects_library_changes_and_unlink() {
        let l1 = LibraryId::from(Id::from_bytes([1; 16]));
        let l2 = LibraryId::from(Id::from_bytes([2; 16]));
        let (base, _) = crate::places::tests::hub(Vec::new(), Default::default());

        let unassigned = Net::test_session(Arc::clone(&base.client), ServerRole::Unassigned);
        let hub_l1 =
            Net::test_session(Arc::clone(&base.client), ServerRole::Hub).with_library_id(l1);
        let hub_l2 =
            Net::test_session(Arc::clone(&base.client), ServerRole::Hub).with_library_id(l2);
        let sat_l1 = Net::satellite(Arc::clone(&base.client), true).with_library_id(l1);
        let sat_l2 = Net::satellite(Arc::clone(&base.client), true).with_library_id(l2);
        let hub_unknown = Net::test_session(Arc::clone(&base.client), ServerRole::Hub);

        assert!(!library_switched(false, None, &hub_l1));
        assert!(!library_switched(true, Some(l1), &hub_l1));
        assert!(!library_switched(true, Some(l1), &sat_l1));
        assert!(!library_switched(true, Some(l1), &hub_unknown));
        assert!(library_switched(true, Some(l1), &hub_l2));
        assert!(library_switched(true, Some(l1), &sat_l2));
        assert!(library_switched(true, Some(l1), &unassigned));
    }

    #[test]
    fn capabilities_and_locality_helpers_match_contract_permissions() {
        use ritornel_contract::{Limits, ListSupport, PublicDescriptor, ServerId};

        let descriptor =
            |role, perms: Vec<Permission>, hub_perms: Option<Vec<Permission>>| Descriptor {
                server: PublicDescriptor {
                    server_id: ServerId::from(Id::from_bytes([4; 16])),
                    name: "Server".to_owned(),
                    role,
                    revision: 1,
                    contract_version: CONTRACT_VERSION,
                    min_contract_version: MIN_CONTRACT_VERSION,
                    capabilities: Vec::new(),
                    lists: ListSupport::for_server(role, CONTRACT_VERSION, None),
                    image_sizes: vec![300],
                    limits: Limits {
                        max_message_bytes: 1 << 20,
                        max_page_rows: 200,
                    },
                    public_key: None,
                    proof: None,
                },
                permissions: perms,
                token_role: None,
                hub_permissions: hub_perms,
                hub_contract_version: None,
                hub_min_contract_version: None,
                hub_capabilities: None,
            };

        let owner = Capabilities::of(&descriptor(ServerRole::Hub, Permission::ALL.to_vec(), None));
        assert!(
            owner.reads_library
                && owner.changes_library
                && owner.manages_folders
                && owner.manages_server
                && owner.connects_services
        );

        let personal = Capabilities::of(&descriptor(
            ServerRole::Hub,
            vec![
                Permission::LibraryRead,
                Permission::LibraryWrite,
                Permission::StatusRead,
            ],
            None,
        ));
        assert!(personal.reads_library && personal.changes_library);
        assert!(
            !personal.manages_folders && !personal.manages_server && !personal.connects_services
        );

        let (base, _) = crate::places::tests::hub(Vec::new(), Default::default());
        let mut hub = Net::test_session(Arc::clone(&base.client), ServerRole::Hub);
        assert!(!hub.is_satellite() && hub.hub_name().is_none());
        assert!(hub.can_manage_folders() && hub.can_add_folder() && hub.can_manage_lastfm());

        hub.manages_folders = false;
        hub.connects_services = false;
        assert!(!hub.can_manage_folders() && !hub.can_add_folder() && !hub.can_manage_lastfm());

        let mut unassigned = Net::test_session(Arc::clone(&base.client), ServerRole::Unassigned);
        assert!(unassigned.can_add_folder());
        unassigned.manages_server = false;
        assert!(unassigned.can_manage_folders() && !unassigned.can_add_folder());

        let sat = Net::satellite(Arc::clone(&base.client), true);
        assert!(sat.is_satellite() && sat.hub_name() == Some("Studio Mac"));
        assert!(!sat.can_manage_folders() && !sat.can_add_folder() && !sat.can_manage_lastfm());
        assert!(sat.changes_library);
    }
}
