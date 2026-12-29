//! The dispatcher: routing from contract calls to engine methods. It takes
//! a decoded frame and a session and returns the frame that answers it, and
//! knows nothing of sockets. See "Transport-neutral dispatcher" in
//! docs/internals/contract.md.
//!
//! [`Core`] is what every session of a running server shares: the open
//! databases, who this server is, and the list of sessions that events are
//! published to.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use ritornel_contract::methods::{
    self, CurationLookup, DevicesEject, DevicesForget, DevicesFormats, HistoryExport,
    HistoryRebuild, ImportsStage, LibraryCreate, Method, MethodId, OpsLogsCall, OpsRuntime,
    PlaybackMove, PlaybackPause, PlaybackSet, PlaybackStop, ServerBackup,
};
use ritornel_contract::{
    Acknowledged, CONTRACT_VERSION, CommandId, ContractRange, Descriptor, ErrorCode, ErrorReason,
    Event, Frame, FreeDisk, HelloParams, IMAGE_SIZES, Id, LibraryCreateParams, LibraryCreated,
    LibraryStatus, Limits, ListSupport, MAX_CLIENT_TEXT, MAX_MESSAGE_BYTES, MIN_CONTRACT_VERSION,
    MethodKind, OnSatellite, Permission, PublicDescriptor, QueueEditParams, Receipt, Request,
    Response, RpcError, ServerInfo, ServerRole, ServersEvent, Topic, Versions, capability,
    descriptor_proof, hex,
};
use ritornel_engine::{
    Clock, Command, Entropy, Fingerprint, LibraryStore, MAX_PAGE_ROWS, Role, SQLITE_VERSION,
    ServerIdentity, ServerStore, SessionToken, WriteRequest, Written,
};
use ritornel_playback::reschedule_transient_deliveries;
use serde_json::{Map, Value};
use tokio::sync::watch as tokio_watch;
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use crate::credential::Verifier;
use crate::data_dir::DataDir;
#[cfg(feature = "upnp")]
use crate::external::discovery::Devices as ExternalDevices;
use crate::hub_catalog::DEFAULT_CACHE_BYTES;
use crate::media::{CoverPool, MediaTokens};
use crate::session::{Caller, Session, SessionGrant};
use crate::transport::{self, Wire};
use crate::{Bounds, Error};

mod backup;
mod calls;
#[cfg(feature = "invent")]
mod churn;
pub(crate) mod corrections;
mod coverage;
#[cfg(feature = "portable-sync")]
mod devices;
#[cfg(not(feature = "portable-sync"))]
#[path = "dispatch/no_devices.rs"]
mod devices;

/// Exhaustive discriminant for `devices.*` calls routed through `run_device`
/// across both portable-sync and headless builds (`devices.eject` and
/// `devices.forget` use `Core::run_with_handles` directly).
#[derive(Debug, Clone, Copy)]
enum DeviceMethod {
    List,
    Get,
    Formats,
    Actions,
    Music,
    Unmanaged,
    Plays,
    Set,
    AddFolder,
    Resolve,
    Sync,
}
pub(crate) mod album_credits;
mod artwork;
mod export;
mod external;
mod handoff;
mod history;
mod identification;
mod imports;
mod inspect;
mod lastfm;
mod link;
mod lists;
#[cfg(feature = "media-session")]
mod media_keys;
#[cfg(feature = "media-session")]
mod media_target;
mod pages;
mod playback;
mod players;
mod providers;
mod ratings;
mod record;
pub(crate) mod routed_source;
mod settings;
#[cfg(feature = "transcode")]
mod transcode;
#[cfg(not(feature = "transcode"))]
#[path = "dispatch/transcode_off.rs"]
mod transcode;
mod watch;
#[cfg(not(feature = "transcode"))]
pub(crate) use calls::DISABLED_TRANSCODE_REASON;
pub(crate) use calls::{ENCODE_JOB, PRUNE_JOB};
#[cfg(feature = "transcode")]
pub(crate) use transcode::Transcodes;

pub(crate) use backup::record_backup;
#[cfg(feature = "portable-sync")]
pub(crate) use devices::track_row;
pub(crate) use external::Slot;
#[cfg(feature = "upnp")]
pub(crate) use external::follow_devices;
use lists::Fanout;
pub use lists::NoCover;
pub use playback::LocalMediaKey;
#[cfg(feature = "media-session")]
pub(crate) use playback::repeat_of;
pub(crate) use settings::StartUp;
pub(crate) use settings::set_by;

/// Client-supplied log text stays readable on a single line in a terminal.
struct LogText<'a>(&'a str);

impl std::fmt::Display for LogText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        for c in self.0.chars() {
            if c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' |
                '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                write!(f, "{}", c.escape_debug())?;
            } else {
                f.write_char(c)?;
            }
        }
        Ok(())
    }
}

/// What became of a frame a transport handed over.
#[derive(Debug, PartialEq)]
pub(crate) enum Received {
    /// A request to answer with [`Core::dispatch_request_async`].
    Request(Request),
    /// Handled already: a reply to a hub call, a notification, or a
    /// malformed frame whose error response was queued.
    Handled,
    /// Over the limit and not read. The transport closes.
    Refused,
}

/// Fault/synchronization hook for deterministic background colour-fill tests.
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum ColorFillHook {
    /// Panic inside the `CoverPool` backfill worker when measuring this image.
    PanicOn(Id),
    /// Mark a scan active right after measuring the first picture of a page.
    ScanAfterFirst { fired: bool },
    /// Begin server shutdown right after measuring the first picture of a page.
    ShutdownAfterFirst { fired: bool },
}

/// Keeps [`Core::active_scans`] elevated while a scan job runs, waking the
/// background colour-fill pass once the last active scan ends.
pub(crate) struct ScanGuard<'a>(&'a Core);

impl Drop for ScanGuard<'_> {
    fn drop(&mut self) {
        if self
            .0
            .active_scans
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
            && !self.0.is_stopping()
        {
            self.0.wake_color_fill();
            self.0.reconciler.wake_all();
            self.0.provider_hints().changed();
        }
    }
}

/// Whether a call may run beside a session's ordered calls once the session
/// has greeted: calls that wait on a device, the disk or the network and would
/// otherwise stall other screens or playback on the same socket.
pub(crate) fn is_slow_call(method: &str) -> bool {
    matches!(
        method,
        DevicesEject::NAME
            | DevicesForget::NAME
            | DevicesFormats::NAME
            | CurationLookup::NAME
            | methods::IdentificationChoose::NAME
            | methods::IdentificationCompare::NAME
            | methods::IdentificationEditions::NAME
            | methods::IdentificationSearch::NAME
            | methods::LastfmSignInFinish::NAME
            | methods::LinkManage::NAME
            | PlaybackMove::NAME
            | methods::PlayersListCall::NAME
            | ServerBackup::NAME
            | HistoryExport::NAME
            | HistoryRebuild::NAME
            | OpsRuntime::NAME
            | OpsLogsCall::NAME
    )
}

/// Whether a call is a library or history read that can take tens of
/// milliseconds on a large library, and so runs beside a session's ordered
/// calls (docs/internals/contract.md, "Transport-neutral dispatcher"). A read
/// of a player's state, such as its queue, is never one of these.
pub(crate) fn is_heavy_read(method: &str) -> bool {
    matches!(
        method,
        methods::LibraryStats::NAME
            | methods::LibraryCoverage::NAME
            | methods::LibraryCoverageSubjects::NAME
            | methods::LibrarySearch::NAME
            | methods::HistoryAlbums::NAME
            | methods::HistoryArtists::NAME
            | methods::HistorySearch::NAME
            | methods::HistorySongs::NAME
            | methods::HistorySpanCall::NAME
            | methods::OpsIdentityReview::NAME
    )
}

/// Whether a call to a hub waits for the reads beside it that were sent before
/// it: every command but those for a player. So no read sent before a change is
/// answered after it.
fn waits_for_reads(method: &str) -> bool {
    MethodId::from_name(method).is_some_and(|id| {
        let row = id.info();
        row.kind == MethodKind::Command && !row.needs.contains(&Permission::PlaybackControl)
    })
}

/// Whether a command to a satellite's own player only pauses or stops it, or sets
/// its volume or muting. No other passes the reads before it: it may ask the hub,
/// or have a song fetched, over a connection that has died with a read on it.
fn needs_no_hub(request: &Request) -> bool {
    let method = request.method.as_str();
    let params = request.params.as_ref().and_then(Value::as_object);
    let known = |name: &String| matches!(&**name, "commandId" | "playerId" | "volume" | "muted");
    matches!(
        method,
        PlaybackPause::NAME | PlaybackSet::NAME | PlaybackStop::NAME
    ) && params.is_some_and(|params| params.keys().all(known))
}

/// Cloned database handles released from `Core.stores` and `Core.topology`
/// locks so per-player actors, audio opens, and slow calls routed through
/// `Core::run_with_handles` (`link.manage`, `server.backup`, `history.export`,
/// `devices.eject`, `devices.forget`) never hold shared store locks.
#[derive(Clone)]
pub(super) struct StoreHandles {
    pub(super) server: Arc<ServerStore>,
    pub(super) library: Option<Arc<LibraryStore>>,
}

/// Databases opened at startup, split inside [`Core::new`] into [`Stores`]
/// (`server.db`) and [`Topology::Hub`] (`library.db`).
pub(crate) struct OpenedStores {
    server: Arc<ServerStore>,
    library: Option<LibraryStore>,
}

impl OpenedStores {
    pub(crate) fn new(server: impl Into<Arc<ServerStore>>, library: Option<LibraryStore>) -> Self {
        Self {
            server: server.into(),
            library,
        }
    }
}

/// The server-local database and folder-registration lock kept open until
/// [`Core::close_store`]. Holding `&Stores` proves `Core.stores` is read-locked
/// when a [`LibraryStore`] handle is taken; shutdown separately waits for
/// in-flight calls to finish before closing the stores.
#[derive(Debug)]
pub(crate) struct Stores {
    server: Arc<ServerStore>,
    /// Held while a folder is registered, as a source or for a device: each
    /// is checked against every other.
    registering: Mutex<()>,
}

impl Stores {
    fn new(server: Arc<ServerStore>) -> Self {
        Self {
            server,
            registering: Mutex::default(),
        }
    }
}

/// Immutable service handles and startup configuration wired once into
/// [`Core::new`].
#[derive(Debug)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct CoreServices {
    pub(crate) bounds: Bounds,
    pub(crate) private_port: Option<u16>,
    pub(crate) audio_telemetry: Arc<crate::playback::AudioTelemetry>,
    pub(crate) host_audio: Option<ritornel_playback::HostAudio>,
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) audio_pace: Option<Duration>,
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fail_after_ingest: bool,
    /// The providers that the core starts with. It takes them out, as they change:
    /// [`Core::providers`] has those of now.
    pub(crate) providers: crate::providers::Providers,
    /// Which picture comes before which, also with lookups off. None are the policies
    /// as shipped.
    pub(crate) artwork_policies: Option<crate::covers::ArtworkPolicies>,
    /// Whether covers are looked for by suggested matches. The library is told as it is
    /// opened, and goes by it also with lookups off.
    pub(crate) suggested_covers: bool,
    /// What albums are identified by, and what tells whether a linked release is
    /// the same one, also with lookups off.
    pub(crate) policy: Option<Arc<ritornel_engine::identification::Policy>>,
    pub(crate) watch: Option<crate::watch::Watching>,
    pub(crate) backups: Option<crate::backup::Backups>,
    #[cfg(feature = "transcode")]
    pub(crate) transcodes: Option<std::sync::Weak<Transcodes>>,
    pub(crate) cache_bytes: Option<u64>,
    pub(crate) start_up: settings::StartUp,
    /// Listener endpoint and boot ID for this server run (shared by external
    /// players and portable-device sync).
    #[cfg(any(feature = "upnp", feature = "portable-sync"))]
    pub(crate) external_start: Option<(std::net::SocketAddr, Id)>,
    pub(crate) external_players: Option<Vec<url::Url>>,
    pub(crate) keep_awake: bool,
    #[cfg(feature = "portable-sync")]
    pub(crate) devices: crate::devices::DevicesRun,
}

/// Releases one in-flight detached RPC or hub-call slot when dropped.
#[derive(Debug)]
pub(crate) struct InFlightGuard(Arc<tokio_watch::Sender<usize>>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}

/// Resolves once a shutdown channel reports `true` or closes.
pub(crate) async fn stopped(stop: &mut tokio_watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopping| *stopping).await;
}

/// Sleeps for `duration` unless `stop` fires first; returns `false` on stop.
pub(crate) async fn wait_or_stop(
    stop: &mut tokio_watch::Receiver<bool>,
    duration: Duration,
) -> bool {
    tokio::select! {
        biased;
        () = stopped(stop) => false,
        () = tokio::time::sleep(duration) => true,
    }
}

/// Runtime hub/satellite topology of a running server.
///
/// Illegal combinations (a hub without an open [`LibraryStore`], a satellite
/// without an [`Uplink`](crate::uplink::Uplink), or both at once) are
/// unrepresentable.
#[derive(Debug, Clone)]
pub(super) enum Topology {
    Unassigned,
    Hub(Arc<LibraryStore>),
    Satellite(Arc<crate::uplink::Uplink>),
}

impl Topology {
    pub(super) fn role(&self) -> ServerRole {
        match self {
            Self::Unassigned => ServerRole::Unassigned,
            Self::Hub(_) => ServerRole::Hub,
            Self::Satellite(_) => ServerRole::Satellite,
        }
    }

    pub(super) fn library(&self) -> Option<&Arc<LibraryStore>> {
        match self {
            Self::Hub(library) => Some(library),
            Self::Unassigned | Self::Satellite(_) => None,
        }
    }

    pub(super) fn uplink(&self) -> Option<&Arc<crate::uplink::Uplink>> {
        match self {
            Self::Satellite(uplink) => Some(uplink),
            Self::Unassigned | Self::Hub(_) => None,
        }
    }
}

/// Cohesive runtime server identity, topology handles, and status revision
/// guarded by one lock. Never held across disk, SQLite, or network I/O; role
/// and link transitions serialize under [`Core::role_transition`] first.
#[derive(Debug)]
struct TopologyState {
    name: String,
    topology: Topology,
    /// Monotonic counter bumped on every committed `library.create`,
    /// `link.manage` join/unlink, or token rotation so an in-flight join
    /// detects concurrent changes before committing.
    generation: u64,
    /// Active shutdown deadline applied to the current uplink and any uplink
    /// installed by a join that completes during shutdown.
    stop_by: Option<tokio::time::Instant>,
    /// Counts the changes to this server's status since it started.
    revision: u64,
    /// Last hub device-sync support reflected in `revision`.
    hub_syncs_devices: Option<bool>,
    /// Last hub metadata snapshot reflected in `revision`.
    hub_info: Option<crate::uplink::HubInfo>,
}

impl TopologyState {
    /// Synchronizes cached hub metadata with the active uplink snapshot,
    /// advancing `revision` if anything changed.
    fn sync_hub(&mut self) -> bool {
        let (syncs, info) = match &self.topology {
            Topology::Satellite(uplink) => uplink.snapshot(),
            Topology::Unassigned | Topology::Hub(_) => (None, None),
        };
        if self.hub_syncs_devices != syncs || self.hub_info != info {
            self.hub_syncs_devices = syncs;
            self.hub_info = info;
            self.revision += 1;
            true
        } else {
            false
        }
    }

    fn take_library(&mut self) -> Option<Arc<LibraryStore>> {
        if let Topology::Hub(_) = self.topology
            && let Topology::Hub(library) =
                std::mem::replace(&mut self.topology, Topology::Unassigned)
        {
            return Some(library);
        }
        None
    }
}

/// What every session of a running server shares.
#[derive(Debug)]
pub(crate) struct Core {
    me: std::sync::Weak<Core>,
    shutdown: tokio_watch::Sender<bool>,
    in_flight: Arc<tokio_watch::Sender<usize>>,
    disposals: Arc<tokio_watch::Sender<usize>>,
    #[cfg(feature = "upnp")]
    devices: tokio_watch::Sender<ExternalDevices>,
    /// The players and folders the library is synced to.
    #[cfg(feature = "portable-sync")]
    synced: crate::devices::Devices,
    #[cfg(feature = "upnp")]
    discovery: Mutex<Option<crate::external::discovery::ExternalDiscovery>>,
    #[cfg(feature = "upnp")]
    pub(crate) stream_tokens: crate::external::StreamTokens,
    server_id: Id,
    started_at_ms: i64,
    started_at: std::time::Instant,
    players: players::Players,
    moves: handoff::Moves,
    schema_version: i64,
    dir: DataDir,
    /// Runtime server name, hub/satellite topology, shutdown deadline, and
    /// status revision. Never held across disk, SQLite, or network I/O.
    topology: Mutex<TopologyState>,
    /// The server-local store, until the server stops. A call that comes after
    /// that finds nothing here and is told the server is unavailable.
    stores: RwLock<Option<Stores>>,
    /// What a presented credential is checked against.
    local_credential: Verifier,
    /// What the descriptor's proof is signed with.
    signer: Arc<ritornel_engine::Signer>,
    /// The invites this hub has made and not seen used.
    invites: crate::link::Invites,
    /// The link sessions this hub has issued, checked as the local
    /// credential is.
    link_sessions: crate::link::LinkSessions,
    pub(crate) services: CoreServices,
    /// The runtime the server runs on, for the calls that go out to
    /// another server. `None` in the dispatcher's own tests.
    runtime: Option<tokio::runtime::Handle>,
    /// On a satellite, the local cache of hub copy metadata and track
    /// summaries, shared with every [`crate::hub_catalog::HubCatalog`] so the player lock never
    /// waits on hub RPCs and cached masters remain playable while offline.
    hub_cache: Arc<crate::hub_catalog::HubCache>,
    /// On a hub, its linked servers' activity, and what keeps the machine
    /// from sleeping while one is active.
    awake: Mutex<crate::awake::KeptAwake>,
    /// Held while a satellite's new name is kept, so that two hellos at
    /// once write it one after the other.
    naming: Mutex<()>,
    /// What a library created here takes its times and its IDs from.
    clock: Arc<dyn Clock>,
    entropy: Arc<dyn Entropy>,
    /// Server-wide bound on concurrent slow calls across all sessions,
    /// including calls detached after a session closes.
    slow_calls: Arc<tokio::sync::Semaphore>,
    sessions: Mutex<Sessions>,
    /// What wakes the worker that runs jobs.
    jobs: crate::playback::Wake,
    /// Who is told after a library write.
    fanout: Arc<Fanout>,
    /// Background keep-warm trigger for the History search index.
    search_warm: Arc<crate::search_warm::SearchWarmer>,
    /// What has online services asked for what the library needs.
    reconciler: Arc<crate::reconciler::Reconciler>,
    /// What tells clients of the providers and of how far the library is.
    provider_hints: Arc<crate::provider_hints::ProviderHints>,
    /// Whom that is asked.
    registry: crate::providers::Registry,
    media_tokens: MediaTokens,
    covers: ritornel_engine::covers::Covers,
    cover_pool: CoverPool,
    /// Wakes the background colour-fill pass after scans and portrait imports.
    color_fill_wake: Arc<tokio::sync::Notify>,
    /// Incremented after each completed background colour-fill sweep.
    color_fill_passes: tokio_watch::Sender<u64>,
    /// Incremented whenever the background colour-fill pass yields to a scan.
    #[cfg(test)]
    color_fill_yields: tokio_watch::Sender<u64>,
    /// Incremented after each page-open `submit_color` job completes.
    #[cfg(test)]
    page_color_jobs: Arc<tokio_watch::Sender<u64>>,
    /// Optional fault/synchronization hook for background colour-fill tests.
    #[cfg(test)]
    color_fill_hook: Mutex<Option<ColorFillHook>>,
    /// Number of scans currently running; the colour-fill pass yields while > 0.
    active_scans: std::sync::atomic::AtomicUsize,
    /// Orders a job's state check and publication against other publishers.
    job_events: Mutex<()>,
    /// This server's own player, on a server with an audio output.
    own: Arc<Slot>,
    /// The external players, on a hub.
    #[cfg(feature = "upnp")]
    externals: external::Externals,
    /// Whether there is one, read without waiting on it.
    has_player: std::sync::atomic::AtomicBool,
    /// What wakes the thread that delivers finished listens.
    deliveries: crate::playback::Wake,
    /// What wakes the pulling of a master a satellite's player waits for.
    pulls: Arc<crate::playback::Wake>,
    /// On a satellite, the masters on their way from its hub.
    masters: Arc<crate::masters::Masters>,
    /// The runs of streams staged for a dry run.
    staging: crate::imports::Staging,
    /// Held while a satellite's link sessions change, so that `server.db` and
    /// `link_sessions` agree: a join's key checks, invite redemption and
    /// publication, a renewal, and a revocation. It holds the sessions ended
    /// here whose revocation `server.db` has not taken yet.
    linking: Mutex<Vec<crate::link::Peer>>,
    /// Serializes role and link transitions (`library.create`, `link.manage`
    /// join/unlink, and link-token rotation commit) so `server.db`,
    /// `library.db`, and [`Self::topology`] stay in agreement. Never held
    /// across network waits on a hub.
    role_transition: Mutex<()>,
    #[cfg(test)]
    role_transition_waiters: std::sync::atomic::AtomicUsize,
    /// Held by a rotation of this server's link token from its first call to
    /// the hub to its last, so that there is one at a time.
    rotating: Mutex<()>,
    /// Held by a lookup from its receipt's check to its commit, so that no
    /// two lookups ask the same thing at once.
    lookup: tokio::sync::Mutex<()>,
    /// Held by a yes, an undo or a keep-apart from its check that no scan
    /// runs to the end of its write, and by the job worker while it claims
    /// a job, so that no scan is claimed between the two.
    pub(crate) answering: Mutex<()>,
    /// What the record's sign knows only while the server runs.
    signs: Mutex<record::Signs>,
    /// Caches rewritten hub-to-satellite playback/queue calls across reconnects.
    rewrites: Mutex<routed_source::Rewrites>,
    /// The system's media session, attached on the main thread when enabled.
    #[cfg(feature = "media-session")]
    media_session: Mutex<Option<Arc<crate::media_session::MediaSession>>>,
    /// Internal playback and player-list feed for the media-target follower.
    #[cfg(feature = "media-session")]
    media_events: tokio::sync::broadcast::Sender<Event>,
    /// The other player it shows and controls, if any.
    #[cfg(feature = "media-session")]
    media_target: media_target::MediaTargets,
}

/// How many threads make covers: enough to keep a screenful coming, and
/// few enough to leave the machine to the page that is drawing them.
const COVER_THREADS: usize = 4;

#[derive(Debug, Default)]
struct Sessions {
    next_id: u64,
    open: HashMap<u64, Arc<Session>>,
    /// The task that runs each session's transport. The server owns them,
    /// so that when it stops it can see that each has ended.
    transports: JoinSet<()>,
    /// Set when the server stops: no session opens after it.
    closed: bool,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing done under these locks can leave what they guard half
    // changed.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Core {
    pub(crate) fn new(
        opened: OpenedStores,
        identity: &ServerIdentity,
        dir: &DataDir,
        local_credential: Verifier,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
        services: CoreServices,
    ) -> Result<Arc<Self>, Error> {
        let OpenedStores { server, library } = opened;
        let stores = Stores::new(server);
        let started_at_ms = clock.now_ms();
        let mut services = services;
        let registry = crate::providers::Registry::taking(&mut services.providers);
        #[cfg(feature = "portable-sync")]
        let synced = crate::devices::Devices::new(
            std::mem::take(&mut services.devices),
            services.external_start.map(|(_, boot)| boot),
            u64::try_from(started_at_ms).unwrap_or(1),
        );
        let search_warm = Arc::new(crate::search_warm::SearchWarmer::default());
        let reconciler = Arc::new(crate::reconciler::Reconciler::default());
        let provider_hints = Arc::new(crate::provider_hints::ProviderHints::default());
        let fanout = Arc::new(Fanout::telling(
            #[cfg(feature = "portable-sync")]
            synced.lines(),
            Arc::clone(&search_warm),
            Arc::clone(&reconciler),
            Arc::clone(&provider_hints),
        ));
        let signer = stores
            .server
            .signer()
            .map_err(Error::Store)?
            .ok_or(Error::Store(ritornel_engine::Error::Corrupt(
                "a running server with no identity",
            )))?;
        let peers = stores.server.link_sessions().map_err(Error::Store)?;
        let players = players::Players::new(started_at_ms, &peers);
        let link_sessions = crate::link::LinkSessions::new(peers);
        let runtime = tokio::runtime::Handle::try_current().ok();
        let topology = match (
            identity.role,
            library,
            stores.server.hub_link().map_err(Error::Store)?,
        ) {
            (Role::Unassigned, None, None) => Topology::Unassigned,
            (Role::Hub, Some(library), None) => {
                lists::hook(&library, &fanout);
                let library = library.with_suggested_covers(services.suggested_covers);
                Topology::Hub(Arc::new(library))
            }
            (Role::Satellite, None, Some(link)) => {
                let runtime = runtime.as_ref().ok_or_else(|| {
                    Error::Runtime(std::io::Error::other(
                        "a satellite requires a Tokio runtime",
                    ))
                })?;
                Topology::Satellite(Arc::new(crate::uplink::Uplink::new(
                    link,
                    identity.name.clone(),
                    runtime.clone(),
                    Arc::clone(&clock),
                    services.bounds.hub_call_wait,
                )))
            }
            _ => {
                return Err(Error::Store(ritornel_engine::Error::Corrupt(
                    "server role, library, and hub link disagree at startup",
                )));
            }
        };
        let staging = crate::imports::Staging::start(dir.imports())?;
        let cache = dir.cache()?;
        let pulls = Arc::<crate::playback::Wake>::default();
        let hub_cache = Arc::new(crate::hub_catalog::HubCache::open(Some(
            cache.join("audio-index.json"),
        )));
        let covers = ritornel_engine::covers::Covers::new(&cache).map_err(|error| Error::Io {
            doing: "prepare",
            path: cache.clone(),
            source: std::io::Error::other(error.to_string()),
        })?;
        // Before anything is served, so that no cover is named that is not there.
        if let Topology::Hub(library) = &topology
            && let Err(error) = covers.reconcile_displayed_artwork(library, &stores.server)
        {
            warn!(%error, "the downloaded covers could not be checked");
        }
        #[cfg(feature = "artist-pictures")]
        if let Topology::Hub(library) = &topology {
            match covers.old_crops(library, ritornel_crop::CROP_RULE_VERSION) {
                Ok(old) => {
                    let _ = reconciler.artwork.old_crops.set(old);
                }
                Err(error) => warn!(%error, "older artist pictures could not be checked"),
            }
        }
        let core = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            shutdown: tokio_watch::Sender::new(false),
            in_flight: Arc::new(tokio_watch::Sender::new(0)),
            disposals: Arc::new(tokio_watch::Sender::new(0)),
            fanout,
            search_warm,
            reconciler,
            provider_hints,
            registry,
            #[cfg(feature = "portable-sync")]
            synced,
            #[cfg(feature = "upnp")]
            devices: tokio_watch::channel(Default::default()).0,
            #[cfg(feature = "upnp")]
            discovery: Default::default(),
            #[cfg(feature = "upnp")]
            stream_tokens: Default::default(),
            media_tokens: MediaTokens::default(),
            covers,
            cover_pool: CoverPool::start(COVER_THREADS),
            color_fill_wake: Arc::new(tokio::sync::Notify::new()),
            color_fill_passes: tokio_watch::Sender::new(0),
            #[cfg(test)]
            color_fill_yields: tokio_watch::Sender::new(0),
            #[cfg(test)]
            page_color_jobs: Arc::new(tokio_watch::Sender::new(0)),
            #[cfg(test)]
            color_fill_hook: Mutex::new(None),
            active_scans: std::sync::atomic::AtomicUsize::new(0),
            job_events: Mutex::default(),
            local_credential,
            signer: Arc::new(signer),
            invites: crate::link::Invites::default(),
            players,
            moves: Default::default(),
            link_sessions,
            runtime,
            hub_cache,
            awake: Mutex::default(),
            services,
            naming: Mutex::default(),
            linking: Mutex::default(),
            role_transition: Mutex::default(),
            #[cfg(test)]
            role_transition_waiters: std::sync::atomic::AtomicUsize::new(0),
            rotating: Mutex::default(),
            clock,
            entropy,
            slow_calls: Arc::new(tokio::sync::Semaphore::new(
                crate::bounds::MAX_SERVER_SLOW_CALLS,
            )),
            server_id: identity.server_id,
            started_at_ms,
            started_at: std::time::Instant::now(),
            schema_version: stores.server.schema_version(),
            dir: dir.clone(),
            topology: Mutex::new(TopologyState {
                name: identity.name.clone(),
                topology,
                generation: 0,
                stop_by: None,
                revision: 1,
                hub_syncs_devices: None,
                hub_info: None,
            }),
            stores: RwLock::new(Some(stores)),
            sessions: Mutex::default(),
            jobs: crate::playback::Wake::default(),
            own: Arc::new(Slot::own(identity.server_id)),
            #[cfg(feature = "upnp")]
            externals: external::Externals::default(),
            has_player: std::sync::atomic::AtomicBool::new(false),
            deliveries: crate::playback::Wake::default(),
            masters: Arc::new(crate::masters::Masters::new(Arc::clone(&pulls))),
            pulls,
            staging,
            lookup: tokio::sync::Mutex::new(()),
            answering: Mutex::new(()),
            signs: Mutex::default(),
            rewrites: Mutex::default(),
            #[cfg(feature = "media-session")]
            media_session: Mutex::default(),
            #[cfg(feature = "media-session")]
            media_events: tokio::sync::broadcast::Sender::new(64),
            #[cfg(feature = "media-session")]
            media_target: media_target::MediaTargets::default(),
        });
        #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
        crate::admission::load(&core)?;
        core.with_stores(|stores| core.follow_stored_awake(stores));
        Ok(core)
    }

    /// What has online services asked.
    pub(crate) fn reconciler(&self) -> &crate::reconciler::Reconciler {
        &self.reconciler
    }

    /// What the identification of albums shares.
    pub(crate) fn identifying(&self) -> &crate::identifying::Identifying {
        &self.reconciler.identifying
    }

    /// What the fetching of credits shares.
    pub(crate) fn crediting(&self) -> &crate::crediting::Crediting {
        &self.reconciler.crediting
    }

    /// What the fetching of pictures shares.
    pub(crate) fn artwork(&self) -> &crate::artwork::Artwork {
        &self.reconciler.artwork
    }

    pub(crate) fn covers(&self) -> &ritornel_engine::covers::Covers {
        &self.covers
    }

    /// What tells clients that the providers or how far the library is changed.
    pub(crate) fn provider_hints(&self) -> &crate::provider_hints::ProviderHints {
        &self.provider_hints
    }

    /// The providers as they are set now.
    pub(crate) fn providers(&self) -> Arc<crate::providers::Providers> {
        self.registry.now()
    }

    /// This core, for what outlives a call and is not to keep it.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    pub(crate) fn weak(&self) -> std::sync::Weak<Self> {
        self.me.clone()
    }

    /// What sets them otherwise, and Last.fm.
    pub(crate) fn registry(&self) -> &crate::providers::Registry {
        &self.registry
    }

    /// The time by the clock of this run, in Unix milliseconds.
    pub(crate) fn clock_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    #[cfg(any(
        feature = "portable-sync",
        all(
            test,
            feature = "artist-pictures",
            feature = "itunes",
            feature = "discogs"
        )
    ))]
    pub(crate) fn new_id(&self) -> Result<Id, ritornel_engine::Error> {
        ritornel_engine::new_id(self.clock.now_ms(), &*self.entropy)
    }

    /// Wakes the background pass that fills missing picture dominant colours.
    pub(crate) fn wake_color_fill(&self) {
        self.color_fill_wake.notify_one();
    }

    pub(crate) fn is_scanning(&self) -> bool {
        self.active_scans.load(std::sync::atomic::Ordering::Acquire) > 0
    }

    /// Marks a scan in progress until the returned guard drops, which wakes
    /// the background colour-fill pass once no scan remains active.
    pub(crate) fn enter_scan(&self) -> ScanGuard<'_> {
        self.active_scans
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        ScanGuard(self)
    }

    /// Subscribes to completed background colour-fill pass counts (for tests).
    #[cfg(test)]
    pub(crate) fn color_fill_passes(&self) -> tokio_watch::Receiver<u64> {
        self.color_fill_passes.subscribe()
    }

    /// Subscribes to scan-yield counts from the background colour-fill pass.
    #[cfg(test)]
    pub(crate) fn color_fill_yields(&self) -> tokio_watch::Receiver<u64> {
        self.color_fill_yields.subscribe()
    }

    #[cfg(test)]
    pub(super) fn note_color_fill_yield(&self) {
        self.color_fill_yields.send_modify(|yields| *yields += 1);
    }

    /// Subscribes to completed page-open `submit_color` fallback job counts.
    #[cfg(test)]
    pub(crate) fn page_color_jobs(&self) -> tokio_watch::Receiver<u64> {
        self.page_color_jobs.subscribe()
    }

    /// Clones the page-open colour job notifier for `CoverPool::submit_color`.
    #[cfg(test)]
    pub(super) fn page_color_notifier(&self) -> Arc<tokio_watch::Sender<u64>> {
        Arc::clone(&self.page_color_jobs)
    }

    #[cfg(test)]
    pub(crate) fn set_color_fill_hook(&self, hook: Option<ColorFillHook>) {
        if let Ok(mut slot) = self.color_fill_hook.lock() {
            *slot = hook;
        }
    }

    /// Whether the test hook requests an injected panic for `art`.
    #[cfg(test)]
    pub(super) fn color_fill_should_panic(&self, art: Id) -> bool {
        self.color_fill_hook.lock().ok().is_some_and(
            |slot| matches!(*slot, Some(ColorFillHook::PanicOn(target)) if target == art),
        )
    }

    /// Runs any post-measure test hook (mid-page scan or shutdown trigger).
    #[cfg(test)]
    pub(super) fn color_fill_after_measure(&self) {
        let action = self
            .color_fill_hook
            .lock()
            .ok()
            .and_then(|mut slot| match slot.as_mut() {
                Some(ColorFillHook::ScanAfterFirst { fired }) if !*fired => {
                    *fired = true;
                    Some(true)
                }
                Some(ColorFillHook::ShutdownAfterFirst { fired }) if !*fired => {
                    *fired = true;
                    Some(false)
                }
                _ => None,
            });
        match action {
            Some(true) => {
                self.active_scans
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            }
            Some(false) => {
                self.begin_shutdown();
            }
            None => {}
        }
    }

    /// Releases a scan marker acquired by [`ColorFillHook::ScanAfterFirst`].
    #[cfg(test)]
    pub(crate) fn release_test_scan(&self) {
        if self
            .active_scans
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
            && !self.is_stopping()
        {
            self.wake_color_fill();
        }
    }

    /// Shared background History search index keep-warm trigger.
    pub(crate) fn search_warmer(&self) -> Arc<crate::search_warm::SearchWarmer> {
        Arc::clone(&self.search_warm)
    }

    /// Wakes the background History search keep-warm loop (e.g. when a scan ends).
    pub(crate) fn wake_search_warm(&self) {
        self.search_warm.wake();
    }

    /// Signals background server loops and media followers to wind down cleanly.
    pub(crate) fn begin_shutdown(&self) {
        self.shutdown.send_replace(true);
        self.with_library(|_, library| library.stop_resolving());
        #[cfg(feature = "media-session")]
        self.unfollow();
    }

    pub(crate) fn is_stopping(&self) -> bool {
        *self.shutdown.borrow()
    }

    pub(crate) fn shutdown_signal(&self) -> tokio_watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Registers one started RPC or satellite hub-call task for shutdown drain.
    pub(crate) fn enter_in_flight(&self) -> InFlightGuard {
        self.in_flight.send_modify(|count| *count += 1);
        InFlightGuard(Arc::clone(&self.in_flight))
    }

    /// Runs `work` on the blocking pool while holding an in-flight guard that
    /// drops strictly after `Arc<Core>`. Registers the guard and starts the
    /// blocking task synchronously before returning the join future.
    pub(crate) fn run_in_flight<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> impl std::future::Future<Output = Option<T>> + Send + 'static {
        let core = Arc::clone(self);
        let guard = self.enter_in_flight();
        let handle = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            // Rebind after `_guard` so `Arc<Core>` drops before the in-flight slot releases.
            let core = core;
            work(&core)
        });
        async move { handle.await.ok() }
    }

    /// Waits until every started RPC or satellite hub-call task has finished.
    pub(crate) async fn wait_in_flight(&self) {
        let _ = self.in_flight.subscribe().wait_for(|&c| c == 0).await;
    }

    pub(crate) fn enter_disposal(&self) -> InFlightGuard {
        self.disposals.send_modify(|count| *count += 1);
        InFlightGuard(Arc::clone(&self.disposals))
    }

    pub(crate) async fn wait_disposals(&self) {
        let _ = self.disposals.subscribe().wait_for(|&c| c == 0).await;
    }

    #[cfg(test)]
    pub(crate) fn waiting_in_flight(&self) -> bool {
        self.in_flight.receiver_count() > 0
    }

    #[cfg(test)]
    pub(crate) fn in_flight_rx(&self) -> tokio_watch::Receiver<usize> {
        self.in_flight.subscribe()
    }

    pub(super) fn cache_bytes(&self) -> u64 {
        self.services.cache_bytes.unwrap_or(DEFAULT_CACHE_BYTES)
    }

    pub(crate) fn server_id(&self) -> Id {
        self.server_id
    }

    #[cfg(feature = "portable-sync")]
    pub(crate) fn synced(&self) -> &crate::devices::Devices {
        &self.synced
    }

    /// A new ID, for a device to compare.
    #[cfg(feature = "portable-sync")]
    pub(crate) fn new_token(&self) -> Result<ritornel_sync::device::Token, ritornel_engine::Error> {
        Ok(ritornel_sync::device::Token(*self.new_id()?.as_bytes()))
    }

    #[cfg(any(feature = "portable-sync", feature = "lastfm"))]
    pub(crate) fn runtime(&self) -> Option<tokio::runtime::Handle> {
        self.runtime.clone()
    }

    /// This server's public key, as 64 hex digits.
    pub(crate) fn public_key(&self) -> String {
        hex::encode(&self.signer.public_key())
    }

    pub(crate) fn name(&self) -> String {
        lock(&self.topology).name.clone()
    }

    pub(crate) fn role(&self) -> ServerRole {
        lock(&self.topology).topology.role()
    }

    #[cfg(feature = "upnp")]
    pub(crate) fn external_devices(&self) -> tokio_watch::Receiver<ExternalDevices> {
        self.devices.subscribe()
    }

    /// Construct a restored network output before its first discovery result,
    /// with the task that drives it.
    #[cfg(feature = "upnp")]
    pub(crate) fn external_renderer(
        &self,
        id: Id,
        listener: std::net::SocketAddr,
    ) -> Result<
        (
            crate::external::renderer::UpnpBackend,
            tokio::task::JoinHandle<()>,
        ),
        ritornel_playback::RenderError,
    > {
        let runtime = self.runtime.as_ref().ok_or_else(|| {
            ritornel_playback::RenderError::output(
                ritornel_contract::OutputProblemReason::Unreachable,
                None,
                "the hub runtime is unavailable",
            )
        })?;
        crate::external::renderer::UpnpBackend::new(
            runtime,
            id,
            self.external_devices(),
            listener,
            self.stream_tokens.clone(),
            Default::default(),
        )
    }

    pub(crate) fn start_discovery(&self) {
        #[cfg(feature = "upnp")]
        {
            if !self.is_hub() {
                return;
            }
            let mut registry = lock(&self.discovery);
            if registry.is_some() || self.is_stopping() || lock(&self.sessions).closed {
                return;
            }
            if let (Some(manual), Some(runtime)) =
                (&self.services.external_players, self.runtime.as_ref())
            {
                let _runtime = runtime.enter();
                *registry = crate::external::discovery::ExternalDiscovery::start_for_hub(
                    self.services.start_up.listen,
                    manual.clone(),
                    self.clock.clone(),
                    self.devices.clone(),
                );
            }
        }
        #[cfg(not(feature = "upnp"))]
        if let Some([_, ..]) = self.services.external_players.as_deref() {
            warn!("external players are configured, but this server was built without `upnp`");
        }
    }

    /// Whether this server is its library's hub, the one server that
    /// writes it and runs Last.fm.
    pub(crate) fn is_hub(&self) -> bool {
        self.role() == ServerRole::Hub
    }

    /// Whose `token` is and what it grants, if this server issued it, and
    /// the satellite it is the link of, if it is a link session. The local
    /// credential holds [`SessionGrant::OWNER`]; a link session holds the
    /// permissions recorded for it in `server.db`.
    ///
    /// Every credential check goes through here. It compares against what
    /// the server holds in memory and touches neither a file nor the
    /// database, so it is safe to call on an async worker.
    pub(crate) fn authenticate(
        &self,
        token: &SessionToken,
    ) -> Option<(Caller, Option<crate::link::Peer>)> {
        if self.local_credential.accepts(token) {
            return Some((self.local_credential.caller(), None));
        }
        self.link_sessions
            .peer(token)
            .map(|peer| (peer.caller(), Some(peer)))
    }

    #[cfg(test)]
    pub(crate) fn add_test_link_session(&self, hash: [u8; 32], peer: crate::link::Peer) {
        self.link_sessions.add(hash, peer);
    }

    /// Whether `session` is a client's on this machine: it holds the local
    /// credential, which only this machine's owner can read.
    fn is_local_client(&self, session: &Session) -> bool {
        session.client().is_some() && session.client() == self.local_credential.caller().client
    }

    /// The local owner, holding `grant` in place of every permission.
    pub(crate) fn as_owner(&self, grant: SessionGrant) -> Caller {
        Caller {
            grant,
            ..self.local_credential.caller()
        }
    }

    /// What this server signs with: its identity key, for the TLS its
    /// listener offers satellites.
    pub(crate) fn signer(&self) -> Arc<ritornel_engine::Signer> {
        Arc::clone(&self.signer)
    }

    /// On a satellite, its link to its hub.
    pub(crate) fn uplink(&self) -> Option<Arc<crate::uplink::Uplink>> {
        lock(&self.topology).topology.uplink().cloned()
    }

    /// Clones the hub's open library handle while `Core.stores` is read-locked
    /// (proven by `_stores`). Shutdown separately waits for in-flight calls
    /// before closing the stores.
    pub(crate) fn library_in(&self, _stores: &Stores) -> Option<Arc<LibraryStore>> {
        lock(&self.topology).topology.library().cloned()
    }

    /// Snapshots the runtime topology while `Core.stores` is read-locked.
    pub(super) fn topology_in(&self, _stores: &Stores) -> Topology {
        lock(&self.topology).topology.clone()
    }

    /// Monotonic generation counter advanced on every committed role or link
    /// transition (`library.create`, `link.manage` join/unlink/rotate).
    pub(super) fn topology_generation(&self) -> u64 {
        lock(&self.topology).generation
    }

    /// The server is stopping: every wait on its hub ends within `within`
    /// from now, on the link it has and on one a join still under way
    /// makes ([`Uplink::stop_by`](crate::uplink::Uplink::stop_by)).
    pub(crate) fn stop_hub_within(&self, within: std::time::Duration) {
        let (by, uplink) = {
            let mut state = lock(&self.topology);
            let by = *state
                .stop_by
                .get_or_insert(tokio::time::Instant::now() + within);
            (by, state.topology.uplink().cloned())
        };
        if let Some(uplink) = uplink {
            uplink.stop_by(by);
        }
    }

    /// The open session `session` is, shared: what a forwarded call hands
    /// the hub's events to.
    fn shared(&self, session: &Session) -> Option<Arc<Session>> {
        lock(&self.sessions).open.get(&session.id()).cloned()
    }

    /// Acquires `self.role_transition` to serialize role and hub-link changes.
    pub(super) fn lock_role_transition(&self) -> MutexGuard<'_, ()> {
        #[cfg(test)]
        self.role_transition_waiters
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let guard = lock(&self.role_transition);
        #[cfg(test)]
        self.role_transition_waiters
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        guard
    }

    /// Tells every session that follows this server's status that its hub
    /// began or stopped answering: their status, which carries the hub's,
    /// has changed.
    pub(crate) fn hub_changed(&self) {
        let mut state = lock(&self.topology);
        self.changed(&mut state);
        drop(state);
        self.publish(&Event::Players);
    }

    /// Notifies downstream sessions whose upstream hub subscriptions were
    /// re-established after a drop, so clients subscribed to `servers`
    /// (such as a CLI waiting on a hub job) reconcile missed hub events.
    pub(crate) fn reconcile_sessions(
        &self,
        uplink: &Arc<crate::uplink::Uplink>,
        sessions: &[Arc<Session>],
    ) {
        if sessions.is_empty() {
            return;
        }
        let mut state = lock(&self.topology);
        if !state
            .topology
            .uplink()
            .is_some_and(|held| Arc::ptr_eq(held, uplink))
        {
            return;
        }
        let event = self.servers_change(&mut state);
        for session in sessions {
            session.publish(event.clone());
        }
    }

    /// Reschedules backed-off (non-quarantined) outbox deliveries after the
    /// hub transitions from unreachable back to answering, then wakes the
    /// delivery worker. Must run on a blocking thread.
    pub(crate) fn reschedule_deliveries(&self) {
        let now = self.clock.now_ms();
        match self.with_stores(|stores| reschedule_transient_deliveries(&stores.server, now)) {
            Some(Ok(_)) => self.deliveries.wake(),
            Some(Err(error)) => {
                warn!(%error, "could not reschedule outbox deliveries after hub returned");
            }
            None => {}
        }
    }

    /// Follows the wake setting `server.db` keeps: at start, and after
    /// `server.setSettings`. It is read while the wake state is held, so of two
    /// settings made at once, the one the database kept last is the one
    /// followed. The machine is held, or let go, at once.
    pub(crate) fn follow_stored_awake(&self, stores: &Stores) {
        let mut awake = lock(&self.awake);
        awake.asks = self.services.keep_awake;
        (awake.setting, awake.set_by_call) = match stores.server().awake() {
            Ok(Some(setting)) if setting.is_valid() => (setting, true),
            Ok(None) => (ritornel_contract::Awake::default(), false),
            Ok(Some(setting)) => {
                warn!(
                    ?setting,
                    "the stored wake setting is out of range: the default holds until it is set again"
                );
                (ritornel_contract::Awake::default(), false)
            }
            Err(error) => {
                warn!(%error, "the stored wake setting cannot be read: the default holds until it is set again");
                (ritornel_contract::Awake::default(), false)
            }
        };
        awake.follow_the_rule(self.clock.now_ms());
    }

    /// This server's wake setting, and whether the machine is kept awake
    /// now.
    pub(crate) fn awake(&self) -> (ritornel_contract::Awake, bool) {
        let awake = lock(&self.awake);
        (awake.setting, awake.held())
    }

    /// The linked server `peer` made a call: the machine stays awake for
    /// it, its screen free to sleep.
    pub(crate) fn linked_server_called(&self, peer: Id) {
        let now = self.clock.now_ms();
        let mut awake = lock(&self.awake);
        awake.activity.called(peer, now);
        awake.follow_the_rule(now);
    }

    /// The linked server `peer` said whether it plays. Says whether the
    /// machine is kept awake now.
    pub(crate) fn linked_server_pinged(&self, peer: Id, playing: bool) -> bool {
        let now = self.clock.now_ms();
        let mut awake = lock(&self.awake);
        awake.activity.pinged(peer, playing, now);
        awake.follow_the_rule(now)
    }

    /// Lets the machine sleep again once no linked server is active.
    pub(crate) fn check_awake(&self) {
        let now = self.clock.now_ms();
        lock(&self.awake).follow_the_rule(now);
    }

    /// Whether this server's player is playing, or about to, as the last
    /// call or tick left it. It is read without waiting on the player, which a
    /// call may hold while it waits on the hub: the hub's ping reads it on
    /// the async runtime, which must never wait on a lock held by what
    /// waits on the runtime.
    pub(crate) fn playing(&self) -> bool {
        self.own.sounding.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// For a test: holds the player, as a call waiting on the hub does.
    #[cfg(test)]
    pub(crate) fn hold_player(&self) -> MutexGuard<'_, Option<ritornel_playback::Player>> {
        lock(&self.own.player)
    }

    /// Links this server to a hub that is not there.
    #[cfg(test)]
    pub(crate) fn link_for_test(&self) {
        let uplink = Arc::new(crate::uplink::wait_tests::uplink());
        lock(&self.topology).topology = Topology::Satellite(uplink);
    }

    #[cfg(test)]
    pub(crate) fn poison_open_for_test(&self) {
        self.own
            .open
            .with_state_for_test(|| panic!("test poison OpenCancel"));
    }

    #[cfg(test)]
    pub(crate) fn dispose_local_for_test(&self) {
        self.dispose_poisoned_slot(&self.own);
    }

    #[cfg(test)]
    pub(crate) fn stop_local_actor_for_test(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.own.stop_actor()
    }

    /// The routes an invite offers when it is not told which, found as it
    /// is made, so that a tailnet brought up since the server started is
    /// offered too. None when this server listens on loopback only.
    fn offered_routes(&self) -> Vec<String> {
        self.services
            .private_port
            .map(crate::link::found_routes)
            .unwrap_or_default()
    }

    /// The capability flags this server currently advertises for a consistent
    /// `TopologyState` snapshot.
    fn capabilities_for(&self, state: &TopologyState) -> Vec<String> {
        let role = state.topology.role();
        let mut capabilities = vec![capability::LINK.to_owned()];
        // Every hub speaks players.list. A satellite also serves its local
        // fallback, including before the first connection after startup.
        if matches!(role, ServerRole::Hub | ServerRole::Satellite) {
            capabilities.push(capability::PLAYERS.to_owned());
        }
        let syncs_devices = match role {
            ServerRole::Hub => cfg!(feature = "portable-sync"),
            // Clients read this descriptor at hello and keep it while the hub
            // reconnects. Only a hub that has answered can rule devices out.
            ServerRole::Satellite => state.hub_syncs_devices != Some(false),
            ServerRole::Unassigned => false,
        };
        if syncs_devices {
            capabilities.push(capability::DEVICES.to_owned());
        }
        if self.has_player() {
            capabilities.push(capability::PLAYBACK.to_owned());
        }
        if self.providers().catalogue.is_some() {
            capabilities.push(capability::CURATION_LOOKUP.to_owned());
        }
        if cfg!(feature = "lastfm") && matches!(role, ServerRole::Hub) {
            capabilities.push(capability::LASTFM.to_owned());
        }
        capabilities
    }

    fn public_descriptor_for(
        &self,
        state: &TopologyState,
        nonce: Option<&[u8]>,
    ) -> PublicDescriptor {
        let capabilities = self.capabilities_for(state);
        PublicDescriptor {
            server_id: self.server_id.into(),
            name: state.name.clone(),
            role: state.topology.role(),
            revision: state.revision,
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
            capabilities,
            limits: Limits {
                max_message_bytes: MAX_MESSAGE_BYTES as u64,
                max_page_rows: MAX_PAGE_ROWS as u32,
            },
            lists: ListSupport::for_server(
                state.topology.role(),
                CONTRACT_VERSION,
                state.hub_info.as_ref().map(|hub| hub.contract_version),
            ),
            image_sizes: IMAGE_SIZES.to_vec(),
            public_key: Some(self.public_key()),
            proof: nonce.map(|nonce| {
                hex::encode(&self.signer.sign(&descriptor_proof(
                    self.server_id.into(),
                    CONTRACT_VERSION,
                    MIN_CONTRACT_VERSION,
                    nonce,
                )))
            }),
        }
    }

    fn servers_event_for(&self, state: &TopologyState) -> ServersEvent {
        let hub = state.hub_info.as_ref();
        ServersEvent {
            server: self.info(state),
            capabilities: self.capabilities_for(state),
            hub_permissions: hub.map(|info| info.permissions.clone()),
            hub_contract_version: hub.map(|info| info.contract_version),
            hub_min_contract_version: hub.map(|info| info.min_contract_version),
            hub_capabilities: hub.map(|info| info.capabilities.clone()),
        }
    }

    /// What the server says about itself to anyone who asks. With a
    /// nonce, it proves it holds its key by signing it.
    pub(crate) fn public_descriptor(&self, nonce: Option<&[u8]>) -> PublicDescriptor {
        let mut state = lock(&self.topology);
        state.sync_hub();
        self.public_descriptor_for(&state, nonce)
    }

    /// Coarse audio problem note for `server.status` and satellite presence
    /// pings. Never takes the player lock.
    pub(crate) fn audio_problem(&self) -> Option<String> {
        self.local_output_problem().or_else(|| {
            self.services
                .audio_telemetry
                .coarse_problem(self.clock.now_ms())
        })
    }

    fn info(&self, state: &TopologyState) -> ServerInfo {
        ServerInfo {
            server_id: self.server_id.into(),
            name: state.name.clone(),
            role: state.topology.role(),
            is_this_server: true,
            // A client that reads this has just reached it.
            reachable: true,
            revision: state.revision,
        }
    }

    /// Whether one more session may open now.
    pub(crate) fn has_room(&self) -> bool {
        let sessions = lock(&self.sessions);
        !sessions.closed && sessions.open.len() < self.services.bounds.max_sessions
    }

    /// Opens a session for this caller. `None` once the server is stopping,
    /// and while it has as many sessions as it takes.
    fn open(
        &self,
        sessions: &mut Sessions,
        caller: Caller,
        peer: Option<Id>,
    ) -> Option<Arc<Session>> {
        if sessions.closed || sessions.open.len() >= self.services.bounds.max_sessions {
            return None;
        }
        sessions.next_id += 1;
        let session = Arc::new(Session::linked(sessions.next_id, caller, peer));
        sessions.open.insert(session.id(), Arc::clone(&session));
        self.fanout.add(&session);
        Some(session)
    }

    /// Opens a session of the local owner's with no transport, for a test to
    /// call through.
    #[cfg(test)]
    pub(crate) fn open_session(&self, grant: SessionGrant) -> Option<Arc<Session>> {
        self.open_session_as(self.as_owner(grant), None)
    }

    /// Opens a session of this caller's, as the link of `peer` if there is
    /// one, with no transport, for a test to call through.
    #[cfg(test)]
    pub(crate) fn open_session_as(&self, caller: Caller, peer: Option<Id>) -> Option<Arc<Session>> {
        self.open(&mut lock(&self.sessions), caller, peer)
    }

    /// Opens the link session of the satellite `server`, with no transport,
    /// for a test to call through.
    #[cfg(test)]
    pub(crate) fn open_link(&self, server: Id, grant: SessionGrant) -> Option<Arc<Session>> {
        let peer = crate::link::Peer {
            server,
            session: Id::from_bytes([0x1c; 16]),
            grant,
        };
        self.open_session_as(peer.caller(), Some(server))
    }

    /// The sessions that are open, oldest first.
    #[cfg(test)]
    pub(crate) fn sessions(&self) -> Vec<Arc<Session>> {
        let mut open: Vec<_> = lock(&self.sessions).open.values().cloned().collect();
        open.sort_by_key(|session| session.id());
        open
    }

    /// Opens a session for this caller and runs it over `wire`, as a task
    /// this server owns. It hands the wire back if no session may open:
    /// the server is stopping, or has as many as it takes.
    ///
    /// It must be called on the server's runtime.
    pub(crate) fn run<W: Wire + 'static>(
        self: &Arc<Self>,
        caller: Caller,
        peer: Option<crate::link::Peer>,
        mut wire: W,
    ) -> Result<(), W> {
        // One lock for the check and for the task, so that a stop sees
        // either none of this or all of it, and a link session that ended, with
        // its sockets closed, cannot be raced by an upgrade holding its token.
        let mut sessions = lock(&self.sessions);
        if let Some(peer) = &peer
            && !self.link_sessions.is_current(peer.server, peer.session)
        {
            return Err(wire);
        }
        let Some(session) = self.open(&mut sessions, caller, peer.map(|p| p.server)) else {
            return Err(wire);
        };
        // Tasks that have ended are forgotten as new ones come.
        while sessions.transports.try_join_next().is_some() {}
        let core = Arc::clone(self);
        sessions.transports.spawn(async move {
            debug!(session = session.id(), "a session opened");
            transport::pump(&core, &session, &mut wire).await;
            core.close_session(&session);
            debug!(session = session.id(), "a session closed");
        });
        Ok(())
    }

    /// Closes every open session that is one of the link sessions `ended`.
    fn close_linked(&self, ended: &[Id]) {
        for session in lock(&self.sessions).open.values() {
            if session.public_id().is_some_and(|id| ended.contains(&id)) {
                session.close();
            }
        }
    }

    fn open_sessions(&self) -> Vec<Arc<Session>> {
        lock(&self.sessions).open.values().cloned().collect()
    }

    /// Ends a session whose transport has gone.
    pub(crate) fn close_session(&self, session: &Session) {
        session.close();
        self.player_disconnected(session);
        self.fanout.remove(session.id());
        self.set_focus(session.id(), None);
        self.media_tokens.revoke(session.id());
        lock(&self.sessions).open.remove(&session.id());
        if let Some(uplink) = self.uplink() {
            uplink.forget(session.id());
        }
        #[cfg(feature = "media-session")]
        self.media_asker_closed(session);
    }

    /// Refuses new sessions and closes every open client session, stopping
    /// external discovery and catalogue lookups while leaving active renderer
    /// stream grants open until [`close_sessions`](Self::close_sessions) runs.
    pub(crate) fn close_client_sessions(&self) {
        let mut sessions = lock(&self.sessions);
        sessions.closed = true;
        self.registry.stop();
        for session in sessions.open.values() {
            session.close();
        }
        drop(sessions);
        #[cfg(feature = "upnp")]
        lock(&self.discovery).take();
    }

    /// Stops taking calls: revokes renderer stream grants, closes every open
    /// session so transports exit, and refuses new sessions from here on.
    pub(crate) fn close_sessions(&self) {
        #[cfg(feature = "upnp")]
        self.stream_tokens.shutdown();
        self.close_client_sessions();
    }

    /// Waits for every transport to end, for at most `grace`, then ends
    /// whatever is left. When this returns no transport of this server is
    /// running. [`close_sessions`](Self::close_sessions) comes first.
    pub(crate) async fn end_transports(&self, grace: Duration) {
        let mut transports = std::mem::take(&mut lock(&self.sessions).transports);
        if !transport::end_within(&mut transports, grace).await {
            warn!("a transport did not end when its session closed, and was ended");
        }
        lock(&self.sessions).open.clear();
    }

    #[cfg(test)]
    pub(crate) fn spawn_transport_for_test(
        &self,
        task: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        lock(&self.sessions).transports.spawn(task);
    }

    /// Ends every transport and player actor at once, without waiting for any.
    /// It is what is left to do for a server that is dropped and was never stopped.
    pub(crate) fn abandon(&self) {
        self.begin_shutdown();
        self.close_sessions();
        self.abandon_players();
        #[cfg(feature = "media-session")]
        self.abandon_media_target();
        // Dropping the set ends its tasks.
        drop(std::mem::take(&mut lock(&self.sessions).transports));
    }

    /// Closes the databases. Whatever calls the server afterwards is told
    /// it is unavailable. This waits for a call that is using a database to
    /// finish.
    pub(crate) fn close_store(&self) -> Result<(), Error> {
        // The cover threads read the databases, so they stop first.
        self.cover_pool.stop();
        self.finish_revocations();
        let stores = self
            .stores
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(stores) = stores else {
            return Ok(());
        };
        let library = lock(&self.topology).take_library();
        // Both are closed, whatever closing the first one says.
        let library = library.map_or(Ok(()), |library| {
            Arc::into_inner(library)
                .ok_or_else(|| {
                    Error::Runtime(std::io::Error::other("library store is still in use"))
                })?
                .close()
                .map_err(Error::Library)
        });
        Arc::into_inner(stores.server)
            .ok_or_else(|| Error::Runtime(std::io::Error::other("server store is still in use")))?
            .close()?;
        library
    }

    /// Renames the server, keeps its row in the library's registry of
    /// servers in step on a hub, and sends its new status to every session
    /// that subscribed to the `servers` topic. An error from the registry
    /// comes after the new name is stored and sent.
    ///
    /// No call of the contract reaches this yet; it is used by tests to
    /// change a server's status and exercise the `servers` topic.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn rename(&self, name: &str) -> Result<(), Error> {
        // Serialize renames from the store write through event publication so
        // two renames reach the registry and sessions in stored order without
        // holding `self.topology` across SQLite writes.
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let stores = stores.as_ref().ok_or(Error::Stopped)?;
        let _renaming = lock(&self.naming);
        let Some(identity) = stores.server.rename(name)? else {
            // A core is made from an identity, so there is always one.
            return Ok(());
        };
        // The name stored is the name, so it is sent whether or not the
        // registry took it; a registry left behind is said, and caught up
        // by the next start or rename.
        let registry = self.library_in(stores).map_or(Ok(()), |library| {
            crate::library::keep_registry_name(&library, &identity)
        });
        let (changed_name, uplink) = {
            let mut state = lock(&self.topology);
            let changed = state.name != identity.name;
            let uplink = changed.then(|| state.topology.uplink().cloned()).flatten();
            state.name = identity.name.clone();
            self.changed(&mut state);
            (changed, uplink)
        };
        if changed_name {
            if let Some(uplink) = uplink {
                uplink.renamed(&identity.name);
            }
            if self.has_player() {
                self.publish(&Event::Players);
            }
        }
        registry.map_err(Error::Library)
    }

    /// Counts a change to this server's status and builds the `servers` event
    /// carrying it.
    fn servers_change(&self, state: &mut TopologyState) -> Event {
        if !state.sync_hub() {
            state.revision += 1;
        }
        Event::Servers(self.servers_event_for(state))
    }

    /// Counts a change to this server's status and sends the new status to
    /// every session that subscribed to the `servers` topic. The event is a
    /// hint sent after the commit.
    fn changed(&self, state: &mut TopologyState) {
        let event = self.servers_change(state);
        for session in lock(&self.sessions).open.values() {
            session.publish(event.clone());
        }
    }

    /// Holds the database as something that is writing to it would, so a
    /// test can see what goes on working meanwhile.
    #[cfg(test)]
    pub(crate) fn stall(&self) -> std::sync::RwLockWriteGuard<'_, Option<Stores>> {
        self.stores.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Server-wide semaphore bounding concurrent slow calls across all
    /// sessions, including calls detached when a session closes.
    pub(crate) fn slow_calls(&self) -> &Arc<tokio::sync::Semaphore> {
        &self.slow_calls
    }

    /// Takes one frame as text from a session's transport.
    ///
    /// A frame over [`MAX_MESSAGE_BYTES`] is not read at all, and the
    /// transport must close. The limit is checked here, before anything is
    /// decoded, so that it holds on every transport. The socket also sets
    /// it on its own codec, so an oversized message is never buffered.
    ///
    /// Malformed frames, notifications and replies to hub calls are handled
    /// immediately; requests are returned to be answered with
    /// [`Self::dispatch_request_async`].
    pub(crate) fn receive(&self, session: &Session, text: &str) -> Received {
        if text.len() > MAX_MESSAGE_BYTES {
            debug!(
                session = session.id(),
                bytes = text.len(),
                "a frame over the limit"
            );
            return Received::Refused;
        }
        match Frame::decode(text) {
            Ok(Frame::Request(request)) => Received::Request(request),
            Ok(Frame::Response(response)) => {
                session.answered(response);
                Received::Handled
            }
            Ok(Frame::Notification(_)) => Received::Handled,
            Err(malformed) => {
                session.reply(Frame::Response(malformed.into_response()));
                Received::Handled
            }
        }
    }

    /// Whether a call is a read that runs beside its session's ordered calls. A
    /// hub's are the heavy ones. On a satellite every read may wait for the hub,
    /// so all of them are, but for those that are slow calls.
    pub(crate) fn reads_beside(&self, method: &str) -> bool {
        if self.uplink().is_none() {
            return is_heavy_read(method);
        }
        MethodId::from_name(method).is_some_and(|id| {
            // `focus` changes nothing but what the hub knows is on screen, and is
            // forwarded, so it may wait for the hub as well.
            id == MethodId::Focus || (id.info().kind == MethodKind::Query && !is_slow_call(method))
        })
    }

    /// Whether a call waits for the reads beside it that were sent before it. On a
    /// satellite every call does but the few of its own player that need no hub.
    pub(crate) fn follows_reads(&self, request: &Request) -> bool {
        if self.uplink().is_none() {
            return waits_for_reads(&request.method);
        }
        let player = request.params.as_ref().and_then(|p| p.get("playerId"));
        let own = serde_json::json!(ritornel_contract::PlayerId::from(self.server_id));
        !needs_no_hub(request) || player.is_some_and(|id| !id.is_null() && *id != own)
    }

    /// Answers one decoded request on a blocking thread and returns its
    /// response frame.
    #[cfg(test)]
    pub(crate) fn dispatch_request(&self, session: &Session, request: Request) -> Frame {
        let outcome = self.call(session, &request.method, request.params);
        Self::finish_request(session, request.id, outcome)
    }

    fn is_async_local(method: MethodId) -> bool {
        matches!(
            method,
            MethodId::CurationLookup
                | MethodId::IdentificationChoose
                | MethodId::IdentificationEditions
                | MethodId::IdentificationSearch
                | MethodId::LastfmSignInStart
                | MethodId::LastfmSignInFinish
                | MethodId::LastfmSignOut
                | MethodId::LastfmSetScrobbling
                | MethodId::EventsSubscribe
                | MethodId::EventsUnsubscribe
                | MethodId::PlayersListCall
        )
    }

    /// Answers one decoded request asynchronously.
    ///
    /// Satellite uplink forwarding, hub-to-satellite player and diagnostic
    /// calls, and local async methods (`curation.lookup`,
    /// `identification.choose`, `identification.editions`,
    /// `identification.search`, session-mutating Last.fm calls,
    /// `events.subscribe`/`unsubscribe`, and `players.list`) run natively
    /// async on the Tokio runtime; SQLite, disk, device, and local player
    /// handlers run on Tokio's blocking pool.
    pub(crate) async fn dispatch_request_async(
        core: Arc<Core>,
        session: Arc<Session>,
        request: Request,
    ) -> Frame {
        let outcome = core
            .call_async(&session, &request.method, request.params)
            .await;
        Self::finish_request(&session, request.id, outcome)
    }

    /// Runs a blocking store, parsing, or peer-activity closure off async
    /// workers, propagating any panic so the transport ends the caller's
    /// session as required.
    pub(super) async fn blocking_rpc<T: Send + 'static>(
        work: impl FnOnce() -> Result<T, RpcError> + Send + 'static,
    ) -> Result<T, RpcError> {
        match tokio::task::spawn_blocking(work).await {
            Ok(result) => result,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(_) => Err(RpcError::new(
                ErrorCode::Unavailable,
                "the server is stopping",
            )),
        }
    }

    fn finish_request(
        session: &Session,
        id: ritornel_contract::RequestId,
        outcome: Result<Value, RpcError>,
    ) -> Frame {
        if let Err(failed) = &outcome
            && failed.known_kind() == ErrorCode::Internal
        {
            error!(session = session.id(), error = %failed.message, "a call failed");
        }
        Frame::Response(Response {
            id: Some(id),
            outcome,
        })
    }

    async fn call_async(
        self: &Arc<Core>,
        session: &Arc<Session>,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        #[cfg(feature = "media-session")]
        let plays = media_target::plays_on(method, params.as_ref());
        let answer = self.dispatch_call_async(session, method, params).await?;
        #[cfg(feature = "media-session")]
        if let Some(player) = plays {
            self.media_follows_play(session, player);
        }
        Ok(answer)
    }

    async fn dispatch_call_async(
        self: &Arc<Core>,
        session: &Arc<Session>,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        // For linked callers, authorize, record activity, and run blocking
        // local handlers in the same blocking closure so a link revoked while
        // queued cannot record activity or proceed, and ordinary hub calls
        // take a single blocking-pool hop.
        let routed = if session.peer().is_some() {
            enum Peer {
                Done(Result<Value, RpcError>),
                Async(Routed),
            }
            let (core, session, method) =
                (Arc::clone(self), Arc::clone(session), method.to_owned());
            match Self::blocking_rpc(move || match core.admit_call(&session, &method, params)? {
                Routed::Local(id, external, params) if !Self::is_async_local(id) => Ok(Peer::Done(
                    core.dispatch_local(&session, id, external, params),
                )),
                other => Ok(Peer::Async(other)),
            })
            .await?
            {
                Peer::Done(outcome) => return outcome,
                Peer::Async(routed) => routed,
            }
        } else {
            self.admit_call(session, method, params)?
        };
        match routed {
            Routed::Forward(uplink, method_id, params) => {
                let shared = self.open_session_arc(session)?;
                note_focus(&shared, method_id, params.as_ref())?;
                let out = uplink
                    .forward_async(&shared, method_id.info().name, params)
                    .await?;
                self.after_forward(method_id);
                Ok(out)
            }
            Routed::Satellite(target, method, params) => {
                self.call_satellite(target, method, params).await
            }
            Routed::Player(target, method, params) => {
                let (routed_method, routed_params, fallback_err) =
                    if routed_source::needs_prepare(method) {
                        let core = Arc::clone(self);
                        Self::blocking_rpc(move || core.prepare_player_call(target, method, params))
                            .await?
                    } else {
                        (method, params, None)
                    };
                self.call_player(target, routed_method, routed_params, fallback_err)
                    .await
            }
            Routed::Local(MethodId::CurationLookup, _, params) => {
                run_async::<methods::CurationLookup, _>(params, |p| {
                    self.corrections_lookup_async(session, p)
                })
                .await
            }
            Routed::Local(MethodId::IdentificationChoose, _, params) => {
                run_async::<methods::IdentificationChoose, _>(params, |p| {
                    self.identification_choose_async(session, p)
                })
                .await
            }
            Routed::Local(MethodId::IdentificationEditions, _, params) => {
                run_async::<methods::IdentificationEditions, _>(params, |p| {
                    self.identification_editions_async(p)
                })
                .await
            }
            Routed::Local(MethodId::IdentificationSearch, _, params) => {
                run_async::<methods::IdentificationSearch, _>(params, |p| {
                    self.identification_search_async(p)
                })
                .await
            }
            Routed::Local(MethodId::LastfmSignInStart, _, params) => {
                run_async::<methods::LastfmSignInStart, _>(params, |_| {
                    self.lastfm_sign_in_start_async()
                })
                .await
            }
            Routed::Local(MethodId::LastfmSignInFinish, _, params) => {
                run_async::<methods::LastfmSignInFinish, _>(params, |p| {
                    self.lastfm_sign_in_finish_async(session, p)
                })
                .await
            }
            Routed::Local(MethodId::LastfmSignOut, _, params) => {
                run_async::<methods::LastfmSignOut, _>(params, |p| self.lastfm_sign_out_async(p))
                    .await
            }
            Routed::Local(MethodId::LastfmSetScrobbling, _, params) => {
                run_async::<methods::LastfmSetScrobbling, _>(params, |p| {
                    self.lastfm_set_scrobbling_async(p)
                })
                .await
            }
            Routed::Local(MethodId::EventsSubscribe, _, params) => {
                run_async::<methods::EventsSubscribe, _>(params, |p| {
                    self.change_subscription_async(session, p, true)
                })
                .await
            }
            Routed::Local(MethodId::EventsUnsubscribe, _, params) => {
                run_async::<methods::EventsUnsubscribe, _>(params, |p| {
                    self.change_subscription_async(session, p, false)
                })
                .await
            }
            Routed::Local(MethodId::PlayersListCall, _, params) => {
                run_async::<methods::PlayersListCall, _>(params, |_| self.players_list_async())
                    .await
            }
            Routed::Local(method_id, external, params) => {
                let (core, session) = (Arc::clone(self), Arc::clone(session));
                Self::blocking_rpc(move || {
                    core.dispatch_local(&session, method_id, external, params)
                })
                .await
            }
        }
    }

    fn admit_call(
        &self,
        session: &Session,
        method: &str,
        params: Option<Value>,
    ) -> Result<Routed, RpcError> {
        let method_id = self.check_call(session, method, params.as_ref())?;
        if let Some(peer) = session.peer() {
            self.note_peer_call(peer, method_id.info().name);
        }
        self.route_call(method_id, params)
    }

    fn route_call(
        &self,
        method_id: MethodId,
        mut params: Option<Value>,
    ) -> Result<Routed, RpcError> {
        let row = method_id.info();
        // Route diagnostic calls targeting a linked satellite before taking the stores.
        if matches!(method_id, MethodId::OpsRuntime | MethodId::OpsLogsCall)
            && let Some(target) = params.as_ref().and_then(|p| p.get("serverId"))
            && !target.is_null()
        {
            let target: Id = serde_json::from_value::<ritornel_contract::ServerId>(target.clone())
                .map_err(|_| RpcError::new(ErrorCode::Invalid, "serverId must be a server ID"))?
                .into();
            if let Some(Value::Object(fields)) = &mut params {
                fields.remove("serverId");
            }
            if target != self.server_id {
                if self.uplink().is_some() {
                    return Err(RpcError::new(
                        ErrorCode::Unsupported,
                        "inspecting another server is available on the library hub",
                    )
                    .with_reason(ErrorReason::HubOnly));
                }
                return Ok(Routed::Satellite(target, row.name, params));
            }
        }
        // Route before taking the stores: a player may need this hub to answer
        // a library call before it can answer the controller.
        let mut external = None;
        if row.player_routed
            && let Some(target) = params.as_ref().and_then(|p| p.get("playerId"))
            && !target.is_null()
        {
            let target: Id = serde_json::from_value::<ritornel_contract::PlayerId>(target.clone())
                .map_err(|_| RpcError::new(ErrorCode::Invalid, "playerId must be a player ID"))?
                .into();
            if target != self.server_id
                && let Some(uplink) = self.uplink()
            {
                return Ok(Routed::Forward(uplink, method_id, params));
            }
            // The player named stays in the params of a call carried out
            // here, so the same key sent for another player is refused.
            if target != self.server_id && self.is_external(target) {
                external = Some(target);
            } else if let Some(Value::Object(fields)) = &mut params {
                fields.remove("playerId");
            }
            if target != self.server_id && external.is_none() {
                return Ok(Routed::Player(target, row.name, params));
            }
        }
        if let Some(uplink) = self.uplink() {
            match row.on_satellite {
                OnSatellite::Local => {}
                OnSatellite::Forward => return Ok(Routed::Forward(uplink, method_id, params)),
                OnSatellite::Refused(what) => {
                    return Err(
                        RpcError::new(ErrorCode::Unsupported, link::on_the_hub(what))
                            .with_reason(ErrorReason::HubOnly),
                    );
                }
            }
        }
        Ok(Routed::Local(method_id, external, params))
    }

    fn check_call(
        &self,
        session: &Session,
        method: &str,
        params: Option<&Value>,
    ) -> Result<MethodId, RpcError> {
        let Some(method_id) = MethodId::from_name(method) else {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server has no such method",
            ));
        };
        let row = method_id.info();
        // A call that was waiting its turn as its link session was revoked.
        if session.peer().is_some() && session.is_closed() {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "the session has closed",
            ));
        }
        if !session.greeted() && method_id != MethodId::ServerHello {
            return Err(
                RpcError::new(ErrorCode::Invalid, "the first call is server.hello")
                    .with_reason(ErrorReason::HelloRequired),
            );
        }
        if row.link_only && session.peer().is_none() {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                format!("{} is for a satellite's link session", row.name),
            ));
        }
        if !session.has_all(row.needs) {
            let missing: Vec<&str> = row
                .needs
                .iter()
                .filter(|perm| !session.has(perm))
                .map(|perm| perm.as_str())
                .collect();
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                format!("{} requires {}", row.name, missing.join(", ")),
            ));
        }
        // A satellite's link carries only what a satellite sends, whatever
        // its permissions. Checked before anything it asks is acted on, or
        // keeps this hub awake.
        if session.peer().is_some() && !link::from_a_link(row, params) {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                format!("{} is not a call a satellite's link carries", row.name),
            ));
        }
        Ok(method_id)
    }

    /// Records linked-peer activity and keeps the hub awake when the call
    /// counts as activity. Must run off async workers because the `awake`
    /// mutex can spawn the OS wake helper or wait behind a SQLite read.
    fn note_peer_call(&self, peer: Id, method_name: &str) {
        self.peer_seen(peer);
        if crate::awake::is_activity(method_name) {
            self.linked_server_called(peer);
        }
    }

    /// Answers one decoded frame from a session.
    ///
    /// It may read the disk and the database and so may wait. A transport
    /// runs it where waiting is allowed, never on an async worker.
    #[cfg(test)]
    pub(crate) fn dispatch(&self, session: &Session, frame: Frame) -> Option<Frame> {
        match frame {
            Frame::Request(request) => Some(self.dispatch_request(session, request)),
            Frame::Response(response) => {
                session.answered(response);
                None
            }
            Frame::Notification(_) => None,
        }
    }

    fn call(
        &self,
        session: &Session,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        #[cfg(feature = "media-session")]
        let plays = media_target::plays_on(method, params.as_ref());
        let answer = self.dispatch_call(session, method, params)?;
        #[cfg(feature = "media-session")]
        if let Some(player) = plays {
            self.media_follows_play(session, player);
        }
        Ok(answer)
    }

    fn dispatch_call(
        &self,
        session: &Session,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        let rt = || {
            self.runtime
                .as_ref()
                .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the server is stopping"))
        };
        match self.admit_call(session, method, params)? {
            Routed::Forward(uplink, method_id, params) => {
                let shared = self.open_session_arc(session)?;
                note_focus(&shared, method_id, params.as_ref())?;
                let out = uplink.forward(&shared, method_id.info().name, params)?;
                self.after_forward(method_id);
                Ok(out)
            }
            Routed::Satellite(target, method, params) => {
                rt()?.block_on(self.call_satellite(target, method, params))
            }
            Routed::Player(target, method, params) => {
                let rt = rt()?;
                let (routed_method, routed_params, fallback_err) =
                    self.prepare_player_call(target, method, params)?;
                rt.block_on(self.call_player(target, routed_method, routed_params, fallback_err))
            }
            Routed::Local(method_id, external, params) => {
                self.dispatch_local(session, method_id, external, params)
            }
        }
    }

    fn dispatch_local(
        &self,
        session: &Session,
        method_id: MethodId,
        external: Option<Id>,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        let show_paths = session.has(&Permission::FoldersManage);
        match method_id {
            // Calls handled natively async in `dispatch_request_async`.
            MethodId::CurationLookup
            | MethodId::IdentificationChoose
            | MethodId::IdentificationEditions
            | MethodId::IdentificationSearch
            | MethodId::LastfmSignInStart
            | MethodId::LastfmSignInFinish
            | MethodId::LastfmSignOut
            | MethodId::LastfmSetScrobbling => Err(RpcError::new(
                ErrorCode::Internal,
                "async RPC method requires dispatch_request_async",
            )),
            MethodId::LinkHandoff => Err(RpcError::new(
                ErrorCode::Forbidden,
                "only the verified hub can hand off a queue",
            )),
            MethodId::PlayerLoadTracks => Err(RpcError::new(
                ErrorCode::Forbidden,
                "only the verified hub can load resolved tracks",
            )),
            MethodId::PlaybackMove => {
                run::<methods::PlaybackMove>(params, |p| self.move_playback(p))
            }
            MethodId::PlaybackSetMediaTarget => {
                run::<methods::PlaybackSetMediaTarget>(params, |p| {
                    self.set_media_target(session, p)
                })
            }
            MethodId::EventsSubscribe => run::<methods::EventsSubscribe>(params, |p| {
                self.change_subscription_local(session, p, true)
            }),
            MethodId::EventsUnsubscribe => run::<methods::EventsUnsubscribe>(params, |p| {
                self.change_subscription_local(session, p, false)
            }),
            MethodId::OpsRuntime => run::<methods::OpsRuntime>(params, |_| self.inspect_runtime()),
            MethodId::OpsLogsCall => {
                run::<methods::OpsLogsCall>(params, |params| self.server_logs(&params))
            }
            MethodId::ServerHello => self.run_hello(session, params),
            MethodId::ServerStatus => {
                self.run_stored::<methods::ServerStatus>(external, params, |stores, _| {
                    self.status(stores, show_paths)
                })
            }
            MethodId::PlayersListCall => {
                run::<methods::PlayersListCall>(params, |_| self.players_list())
            }
            MethodId::ServersList => {
                self.run_stored::<methods::ServersList>(external, params, |_, _| {
                    let mut state = lock(&self.topology);
                    state.sync_hub();
                    Ok(ritornel_contract::ServersList {
                        servers: vec![self.info(&state)],
                    })
                })
            }
            // Each of these may give the hub a folder to watch.
            MethodId::LibraryCreate => {
                self.run_stored::<methods::LibraryCreate>(external, params, |stores, params| {
                    let created = self.create_library(stores, session, &params);
                    self.wake_watch();
                    self.look_at_devices();
                    created
                })
            }
            MethodId::SourcesList => {
                self.run_stored::<methods::SourcesList>(external, params, |stores, _| {
                    self.sources_list(stores, show_paths)
                })
            }
            MethodId::SourcesAdd => {
                self.run_stored::<methods::SourcesAdd>(external, params, |stores, params| {
                    let added = self.sources_add(stores, session, &params);
                    self.wake_watch();
                    added
                })
            }
            MethodId::TranscodeRun => {
                self.run_stored::<methods::TranscodeRun>(external, params, |stores, p| {
                    self.transcode_run(stores, session, &p, show_paths)
                })
            }
            MethodId::DevicesList => self.run_device(session, DeviceMethod::List, params),
            MethodId::DevicesGet => self.run_device(session, DeviceMethod::Get, params),
            MethodId::DevicesFormats => self.run_device(session, DeviceMethod::Formats, params),
            MethodId::DevicesActions => self.run_device(session, DeviceMethod::Actions, params),
            MethodId::DevicesMusic => self.run_device(session, DeviceMethod::Music, params),
            MethodId::DevicesUnmanaged => self.run_device(session, DeviceMethod::Unmanaged, params),
            MethodId::DevicesPlays => self.run_device(session, DeviceMethod::Plays, params),
            MethodId::DevicesSet => self.run_device(session, DeviceMethod::Set, params),
            MethodId::DevicesAddFolder => self.run_device(session, DeviceMethod::AddFolder, params),
            MethodId::DevicesResolve => self.run_device(session, DeviceMethod::Resolve, params),
            MethodId::DevicesSync => self.run_device(session, DeviceMethod::Sync, params),
            MethodId::DevicesEject => {
                self.run_with_handles::<methods::DevicesEject>(external, params, |handles, p| {
                    self.devices_eject(handles, p)
                })
            }
            MethodId::DevicesForget => {
                self.run_with_handles::<methods::DevicesForget>(external, params, |handles, p| {
                    self.devices_forget(handles, session, p)
                })
            }
            MethodId::LibraryScan => {
                self.run_stored::<methods::LibraryScan>(external, params, |stores, params| {
                    self.scan_start(stores, session, &params, show_paths)
                })
            }
            MethodId::SourcesSetWatching => self.run_stored::<methods::SourcesSetWatching>(
                external,
                params,
                |stores, params| self.library_set_watching(stores, &params),
            ),
            MethodId::ServerBackup => {
                self.run_with_handles::<methods::ServerBackup>(external, params, |handles, p| {
                    self.server_backup(handles, &p, show_paths)
                })
            }
            MethodId::ImagesFolders => {
                self.run_stored::<methods::ImagesFolders>(external, params, |stores, _| {
                    self.artists_picture_folders(stores)
                })
            }
            MethodId::ImagesImport => {
                self.run_stored::<methods::ImagesImport>(external, params, |stores, params| {
                    let imported = self.artists_import_pictures(stores, session, &params);
                    self.wake_watch();
                    imported
                })
            }
            MethodId::JobsList => {
                self.run_stored::<methods::JobsList>(external, params, |stores, _| {
                    self.jobs_list(stores, show_paths)
                })
            }
            MethodId::JobsGet => {
                self.run_stored::<methods::JobsGet>(external, params, |stores, params| {
                    self.jobs_get(stores, &params, show_paths)
                })
            }
            MethodId::JobsCancel => {
                self.run_stored::<methods::JobsCancel>(external, params, |stores, params| {
                    self.jobs_cancel(stores, &params, session)
                })
            }
            MethodId::LibraryStats => {
                self.run_stored::<methods::LibraryStats>(external, params, |stores, _| {
                    self.library_stats(stores)
                })
            }
            MethodId::OpsIdentityReview => {
                self.run_stored::<methods::OpsIdentityReview>(external, params, |stores, _| {
                    self.identity_review(stores)
                })
            }
            MethodId::CurationDiscs => {
                self.run_stored::<methods::CurationDiscs>(external, params, |stores, params| {
                    self.corrections_discs(stores, &params)
                })
            }
            MethodId::LibraryEditMetadata => self.run_stored::<methods::LibraryEditMetadata>(
                external,
                params,
                |stores, params| self.library_edit_metadata(stores, session, &params),
            ),
            MethodId::CurationListCall => {
                self.run_stored::<methods::CurationListCall>(external, params, |stores, _| {
                    self.curation_list(stores)
                })
            }
            MethodId::CurationGet => {
                self.run_stored::<methods::CurationGet>(external, params, |stores, params| {
                    self.corrections_get(stores, &params)
                })
            }
            MethodId::CurationPreview => {
                self.run_stored::<methods::CurationPreview>(external, params, |stores, params| {
                    self.corrections_preview(stores, &params)
                })
            }
            MethodId::CurationApply => {
                self.run_stored::<methods::CurationApply>(external, params, |stores, params| {
                    self.curation_apply(stores, session, &params)
                })
            }
            MethodId::CurationAnswers => {
                self.run_stored::<methods::CurationAnswers>(external, params, |stores, params| {
                    self.corrections_answers(stores, params)
                })
            }
            MethodId::CurationAnswer => {
                self.run_stored::<methods::CurationAnswer>(external, params, |stores, params| {
                    self.corrections_answer(stores, &params)
                })
            }
            MethodId::IdentificationListCall => {
                self.run_stored::<methods::IdentificationListCall>(external, params, |stores, p| {
                    self.identification_list(stores, &p)
                })
            }
            MethodId::IdentificationCompare => {
                self.run_stored::<methods::IdentificationCompare>(external, params, |stores, p| {
                    self.identification_compare(stores, &p)
                })
            }
            MethodId::IdentificationRefuse => {
                self.run_stored::<methods::IdentificationRefuse>(external, params, |stores, p| {
                    self.identification_refuse(stores, session, &p)
                })
            }
            MethodId::IdentificationUndo => {
                self.run_stored::<methods::IdentificationUndo>(external, params, |stores, p| {
                    self.identification_undo(stores, session, &p)
                })
            }
            MethodId::ArtworkOffersCall => {
                self.run_stored::<methods::ArtworkOffersCall>(external, params, |stores, p| {
                    self.artwork_offers(stores, &p)
                })
            }
            MethodId::ArtworkLook => {
                self.run_stored::<methods::ArtworkLook>(external, params, |stores, p| {
                    self.artwork_look(stores, session, &p)
                })
            }
            MethodId::ArtworkChoose => {
                self.run_stored::<methods::ArtworkChoose>(external, params, |stores, p| {
                    self.artwork_choose(stores, session, &p)
                })
            }
            MethodId::ArtworkUndo => {
                self.run_stored::<methods::ArtworkUndo>(external, params, |stores, p| {
                    self.artwork_undo(stores, session, &p)
                })
            }
            MethodId::ProvidersListCall => {
                self.run_stored::<methods::ProvidersListCall>(external, params, |stores, _| {
                    self.providers_list(stores, show_paths)
                })
            }
            MethodId::ProvidersSetCall => {
                self.run_stored::<methods::ProvidersSetCall>(external, params, |stores, p| {
                    self.providers_set(stores, &p, show_paths)
                })
            }
            MethodId::LibraryCoverage => {
                self.run_stored::<methods::LibraryCoverage>(external, params, |stores, p| {
                    self.library_coverage(stores, p.scope)
                })
            }
            MethodId::LibraryCoverageSubjects => self
                .run_stored::<methods::LibraryCoverageSubjects>(external, params, |stores, p| {
                    self.coverage_subjects(stores, &p, show_paths)
                }),
            MethodId::Focus => run::<methods::Focus>(params, |p| {
                self.focus(session, p.subject);
                Ok(Acknowledged {})
            }),
            MethodId::ArtistsList => {
                self.run_stored::<methods::ArtistsList>(external, params, |stores, p| {
                    self.read_list(stores, |l| l.list_artists(&p))
                })
            }
            MethodId::AlbumsList => {
                self.run_stored::<methods::AlbumsList>(external, params, |stores, p| {
                    let lookups = self.providers().online.is_some();
                    self.read_list(stores, |l| l.list_albums(&p, lookups))
                })
            }
            MethodId::TracksList => {
                self.run_stored::<methods::TracksList>(external, params, |stores, p| {
                    self.read_list(stores, |l| l.list_tracks(&p))
                })
            }
            MethodId::ArtistsLocate => {
                self.run_stored::<methods::ArtistsLocate>(external, params, |stores, p| {
                    self.read_list(stores, |l| l.locate_artist(&p))
                })
            }
            MethodId::AlbumsLocate => {
                self.run_stored::<methods::AlbumsLocate>(external, params, |stores, p| {
                    let lookups = self.providers().online.is_some();
                    self.read_list(stores, |l| l.locate_album(&p, lookups))
                })
            }
            MethodId::TracksLocate => {
                self.run_stored::<methods::TracksLocate>(external, params, |stores, p| {
                    self.read_list(stores, |l| l.locate_track(&p))
                })
            }
            MethodId::LibrarySearch => {
                self.run_stored::<methods::LibrarySearch>(external, params, |stores, params| {
                    self.library_search(stores, &params)
                })
            }
            MethodId::AlbumsGet => {
                self.run_stored::<methods::AlbumsGet>(external, params, |stores, params| {
                    self.album_get(stores, &params)
                })
            }
            MethodId::AlbumsCredits => {
                self.run_stored::<methods::AlbumsCredits>(external, params, |stores, params| {
                    let knows_lead = session.knows(album_credits::LEAD_SINCE);
                    self.album_credits(stores, &params, knows_lead)
                })
            }
            MethodId::ArtistsGet => {
                self.run_stored::<methods::ArtistsGet>(external, params, |stores, params| {
                    self.artist_get(stores, &params)
                })
            }
            MethodId::MediaTokenCall => {
                self.run_stored::<methods::MediaTokenCall>(external, params, |_, _| {
                    self.media_token(session)
                })
            }
            MethodId::PlaybackGet => {
                self.run_player::<methods::PlaybackGet>(external, params, |_, _, slot, _| {
                    self.playback_get(slot)
                })
            }
            MethodId::PlaybackPlay => self.run_player::<methods::PlaybackPlay>(
                external,
                params,
                |core, handles, slot, params| core.playback_play(handles, slot, session, params),
            ),
            MethodId::PlaybackPause => {
                self.run_player::<methods::PlaybackPause>(external, params, Self::playback_pause)
            }
            MethodId::PlaybackResume => {
                self.run_player::<methods::PlaybackResume>(external, params, Self::playback_resume)
            }
            MethodId::PlaybackStop => {
                self.run_player::<methods::PlaybackStop>(external, params, Self::playback_stop)
            }
            MethodId::PlaybackSeek => {
                self.run_player::<methods::PlaybackSeek>(external, params, Self::playback_seek)
            }
            MethodId::PlaybackSkip => {
                self.run_player::<methods::PlaybackSkip>(external, params, Self::playback_skip)
            }
            MethodId::PlaybackJump => {
                self.run_player::<methods::PlaybackJump>(external, params, Self::playback_jump)
            }
            MethodId::PlaybackSet => {
                let handles = self.store_handles().ok_or_else(|| {
                    RpcError::new(ErrorCode::Unavailable, "the server is stopping")
                })?;
                run::<methods::PlaybackSet>(params, |params| {
                    if let Some(answer) = self.fixed_volume_answer(&handles, external, &params)? {
                        return Ok(answer);
                    }
                    let (_, slot) = self.player_target(external)?;
                    self.playback_set(&handles, &slot, &params)
                })
            }
            MethodId::QueueWindow => {
                self.run_player::<methods::QueueWindow>(external, params, Self::queue_window)
            }
            MethodId::QueueEdit => self.run_player::<methods::QueueEdit>(
                external,
                params,
                |core, handles, slot, edit| match edit {
                    QueueEditParams::Add(add) => core.queue_add(handles, slot, session, edit, add),
                    QueueEditParams::Remove(remove) => {
                        core.queue_remove(handles, slot, edit, remove)
                    }
                    QueueEditParams::Move(entries) => core.queue_move(handles, slot, edit, entries),
                    QueueEditParams::Clear(clear) => core.queue_clear(handles, slot, edit, clear),
                },
            ),
            MethodId::LibrarySetRating => {
                self.run_stored::<methods::LibrarySetRating>(external, params, |stores, params| {
                    self.ratings_set(stores, session, &params)
                })
            }
            MethodId::SourcesItems => {
                self.run_stored::<methods::SourcesItems>(external, params, |stores, params| {
                    self.sources_tracks(stores, &params)
                })
            }
            MethodId::HistoryRecent => {
                self.run_stored::<methods::HistoryRecent>(external, params, |stores, params| {
                    self.history_recent(stores, &params)
                })
            }
            MethodId::HistoryOnThisDay => {
                self.run_stored::<methods::HistoryOnThisDay>(external, params, |stores, params| {
                    self.history_on_this_day(stores, &params)
                })
            }
            MethodId::HistoryArtist => {
                self.run_stored::<methods::HistoryArtist>(external, params, |stores, params| {
                    self.history_artist(stores, &params)
                })
            }
            MethodId::HistoryAlbum => {
                self.run_stored::<methods::HistoryAlbum>(external, params, |stores, params| {
                    self.history_album(stores, &params)
                })
            }
            MethodId::HistoryArtists => {
                self.run_stored::<methods::HistoryArtists>(external, params, |stores, params| {
                    self.history_artists(stores, &params)
                })
            }
            MethodId::HistoryAlbums => {
                self.run_stored::<methods::HistoryAlbums>(external, params, |stores, params| {
                    self.history_albums(stores, &params)
                })
            }
            MethodId::HistoryRecording => {
                self.run_stored::<methods::HistoryRecording>(external, params, |stores, params| {
                    self.history_track(stores, &params)
                })
            }
            MethodId::HistoryStreamCall => {
                self.run_stored::<methods::HistoryStreamCall>(external, params, |stores, _| {
                    self.history_stream(stores)
                })
            }
            MethodId::HistorySpanCall => {
                self.run_stored::<methods::HistorySpanCall>(external, params, |stores, params| {
                    self.history_span(stores, &params)
                })
            }
            MethodId::HistorySongs => {
                self.run_stored::<methods::HistorySongs>(external, params, |stores, params| {
                    self.history_songs(stores, &params)
                })
            }
            MethodId::HistoryPlaysCall => {
                self.run_stored::<methods::HistoryPlaysCall>(external, params, |stores, params| {
                    self.history_plays(stores, &params)
                })
            }
            MethodId::HistorySessionsCall => self.run_stored::<methods::HistorySessionsCall>(
                external,
                params,
                |stores, params| self.history_sessions(stores, &params),
            ),
            MethodId::HistorySessionCall => self.run_stored::<methods::HistorySessionCall>(
                external,
                params,
                |stores, params| self.history_session(stores, &params),
            ),
            MethodId::HistoryNeighbors => {
                self.run_stored::<methods::HistoryNeighbors>(external, params, |stores, params| {
                    self.history_neighbors(stores, &params)
                })
            }
            MethodId::HistorySearch => {
                self.run_stored::<methods::HistorySearch>(external, params, |stores, params| {
                    self.history_search(stores, &params)
                })
            }
            MethodId::HistoryRebuild => {
                self.run_stored::<methods::HistoryRebuild>(external, params, |stores, params| {
                    self.history_rebuild(stores, session, &params)
                })
            }
            MethodId::HistoryExport => {
                self.run_with_handles::<methods::HistoryExport>(external, params, |handles, p| {
                    self.history_export(handles, &p)
                })
            }
            MethodId::HealthDismiss => {
                self.run_stored::<methods::HealthDismiss>(external, params, |stores, params| {
                    self.record_dismiss(stores, &params)
                })
            }
            MethodId::LinkInvite => {
                self.run_stored::<methods::LinkInvite>(external, params, |_, params| {
                    self.link_invite(session, &params)
                })
            }
            MethodId::LinkManage => {
                self.run_with_handles::<methods::LinkManage>(external, params, |handles, params| {
                    self.link_manage(handles, session, &params)
                })
            }
            MethodId::LinkStatusCall => {
                self.run_stored::<methods::LinkStatusCall>(external, params, |stores, _| {
                    self.link_status(stores.server())
                })
            }
            MethodId::LinkTracksCall => {
                self.run_stored::<methods::LinkTracksCall>(external, params, |stores, params| {
                    self.link_tracks(stores, &params)
                })
            }
            MethodId::LinkCopiesCall => {
                self.run_stored::<methods::LinkCopiesCall>(external, params, |stores, params| {
                    self.link_copies(stores, &params)
                })
            }
            MethodId::LinkObservation => {
                self.run_stored::<methods::LinkObservation>(external, params, |stores, params| {
                    self.link_observation(stores, session, params)
                })
            }
            MethodId::LinkEvent => {
                self.run_stored::<methods::LinkEvent>(external, params, |_, report| {
                    self.link_event(session, report)
                })
            }
            MethodId::LinkPing => {
                self.run_stored::<methods::LinkPing>(external, params, |_, params| {
                    self.link_ping(session, params)
                })
            }
            MethodId::LinkRenew => {
                self.run_stored::<methods::LinkRenew>(external, params, |stores, params| {
                    self.link_renew(stores, session, &params)
                })
            }
            MethodId::LinkConfirm => {
                self.run_stored::<methods::LinkConfirm>(external, params, |stores, _| {
                    self.link_confirm(stores, session)?;
                    Ok(ritornel_contract::Acknowledged {})
                })
            }
            MethodId::ServerSettingsCall => {
                self.run_stored::<methods::ServerSettingsCall>(external, params, |stores, _| {
                    self.server_settings(stores, show_paths)
                })
            }
            MethodId::ServerSetSettings => {
                self.run_stored::<methods::ServerSetSettings>(external, params, |stores, params| {
                    self.server_set_settings(stores, &params, show_paths)
                })
            }
            MethodId::HistoryTimeZones => {
                self.run_stored::<methods::HistoryTimeZones>(external, params, |stores, _| {
                    self.history_zones(stores)
                })
            }
            MethodId::HistorySetTimeZones => self.run_stored::<methods::HistorySetTimeZones>(
                external,
                params,
                |stores, params| self.history_set_zones(stores, session, &params),
            ),
            MethodId::TracksGet => {
                self.run_stored::<methods::TracksGet>(external, params, |stores, params| {
                    self.tracks_get(stores, &params)
                })
            }
            MethodId::LastfmStatusCall => {
                self.run_stored::<methods::LastfmStatusCall>(external, params, |stores, _| {
                    self.lastfm_status(stores)
                })
            }
            MethodId::LastfmSync => {
                self.run_stored::<methods::LastfmSync>(external, params, |stores, params| {
                    self.lastfm_sync(stores, session, &params, show_paths)
                })
            }
            MethodId::ImportsStage => {
                self.run_stored::<methods::ImportsStage>(external, params, |stores, params| {
                    self.imports_stage(stores, &params)
                })
            }
            MethodId::ImportsRun => {
                self.run_stored::<methods::ImportsRun>(external, params, |stores, params| {
                    self.imports_run(stores, session, &params, show_paths)
                })
            }
            MethodId::ImportsGet => {
                self.run_stored::<methods::ImportsGet>(external, params, |stores, params| {
                    self.imports_get(stores, &params)
                })
            }
            MethodId::ImportsList => {
                self.run_stored::<methods::ImportsList>(external, params, |stores, _| {
                    self.imports_list(stores)
                })
            }
            MethodId::LastfmReportCall => {
                self.run_stored::<methods::LastfmReportCall>(external, params, |stores, params| {
                    self.lastfm_report(stores, &params)
                })
            }
            MethodId::OpsDbCall => {
                self.run_stored::<methods::OpsDbCall>(external, params, |stores, _| {
                    self.inspect_db(stores)
                })
            }
            MethodId::OpsTable => {
                self.run_stored::<methods::OpsTable>(external, params, |stores, params| {
                    self.inspect_table(stores, &params, show_paths)
                })
            }
            MethodId::OpsEntity => {
                self.run_stored::<methods::OpsEntity>(external, params, |stores, params| {
                    self.inspect_entity(stores, &params, show_paths)
                })
            }
            MethodId::OpsPlay => {
                self.run_stored::<methods::OpsPlay>(external, params, |stores, params| {
                    self.inspect_play(stores, &params)
                })
            }
            MethodId::OpsConflicts => {
                self.run_stored::<methods::OpsConflicts>(external, params, |stores, params| {
                    self.inspect_conflicts(stores, &params, show_paths)
                })
            }
            MethodId::OpsRevisions => {
                self.run_stored::<methods::OpsRevisions>(external, params, |stores, params| {
                    self.library_revisions(stores, &params)
                })
            }
        }
    }

    /// Clones active store handles inside an existing `Core.stores` read lock
    /// without keeping `Core.topology` locked.
    pub(super) fn store_handles_in(&self, stores: &Stores) -> StoreHandles {
        StoreHandles {
            server: Arc::clone(&stores.server),
            library: self.library_in(stores),
        }
    }

    /// Clones active store handles without keeping `Core.stores` or
    /// `Core.topology` locked.
    pub(super) fn store_handles(&self) -> Option<StoreHandles> {
        self.with_stores(|stores| self.store_handles_in(stores))
    }

    /// Resolves store handles and target player slot under a brief read lock,
    /// releasing `Core.stores` and `Core.topology` before any player action.
    pub(super) fn player_target(
        &self,
        external: Option<Id>,
    ) -> Result<(StoreHandles, Arc<Slot>), RpcError> {
        self.with_stores(|stores| {
            let slot = match external {
                Some(id) => self.external_player(stores, id)?,
                None => Arc::clone(&self.own),
            };
            Ok((self.store_handles_in(stores), slot))
        })
        .ok_or_else(external::stopping)?
    }

    fn run_player<M: Method>(
        &self,
        external: Option<Id>,
        params: Option<Value>,
        work: impl FnOnce(&Self, &StoreHandles, &Slot, &M::Params) -> Result<M::Result, RpcError>,
    ) -> Result<Value, RpcError> {
        if self.store_handles().is_none() {
            return Err(external::stopping());
        }
        if let Some(answer) = external.and_then(|id| self.read_unused(id, M::NAME, params.as_ref()))
        {
            return answer;
        }
        run::<M>(params, |params| {
            let (handles, slot) = self.player_target(external)?;
            work(self, &handles, &slot, &params)
        })
    }

    /// Clones active store handles under a brief read lock, releasing
    /// `Core.stores` and `Core.topology` before running slow network or disk
    /// work for one typed method.
    fn run_with_handles<M: Method>(
        &self,
        external: Option<Id>,
        params: Option<Value>,
        work: impl FnOnce(&StoreHandles, M::Params) -> Result<M::Result, RpcError>,
    ) -> Result<Value, RpcError> {
        let handles = self
            .store_handles()
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the server is stopping"))?;
        if let Some(id) = external
            && let Some(answer) = self.read_unused(id, M::NAME, params.as_ref())
        {
            return answer;
        }
        run::<M>(params, |params| work(&handles, params))
    }

    /// Acquires the stores lock (which shutdown waits on) and runs `work` for
    /// one typed method.
    fn run_stored<M: Method>(
        &self,
        external: Option<Id>,
        params: Option<Value>,
        work: impl FnOnce(&Stores, M::Params) -> Result<M::Result, RpcError>,
    ) -> Result<Value, RpcError> {
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let stores = stores
            .as_ref()
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the server is stopping"))?;
        if let Some(id) = external
            && let Some(answer) = self.read_unused(id, M::NAME, params.as_ref())
        {
            return answer;
        }
        run::<M>(params, |params| work(stores, params))
    }

    fn run_device(
        &self,
        session: &Session,
        method: DeviceMethod,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let stores = stores
            .as_ref()
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the server is stopping"))?;
        self.devices_call(stores, session, method, params)
    }

    fn run_hello(&self, session: &Session, params: Option<Value>) -> Result<Value, RpcError> {
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        let stores = stores
            .as_ref()
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the server is stopping"))?;
        // Older peers (< v14) omit `minContractVersion`, and peers of a
        // version this one does not speak may send fields it cannot read.
        // Both are told the versions differ, so they report "update this
        // server" instead of a generic parameter parse error.
        if params
            .as_ref()
            .is_some_and(|raw| ContractRange::CURRENT.rejects_hello(raw))
        {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server speaks an incompatible version of the contract",
            )
            .with_detail("contractVersion", CONTRACT_VERSION)
            .with_detail("minContractVersion", MIN_CONTRACT_VERSION));
        }
        run::<methods::ServerHello>(params, |hello| self.hello(stores, session, &hello))
    }

    fn prepare_subscription(
        &self,
        session: &Session,
        params: &ritornel_contract::TopicsParams,
        add: bool,
    ) -> Result<(Option<ritornel_contract::PlayerId>, Vec<Topic>), RpcError> {
        if params.player_id.is_some() && params.topics.iter().any(|t| !t.is_per_player()) {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "a player can be named only for playback, progress and queue topics",
            ));
        }
        if add {
            for topic in &params.topics {
                if !session.has_any(topic.any_permission()) {
                    return Err(RpcError::new(
                        ErrorCode::Forbidden,
                        format!(
                            "subscribing to {} requires a permission this session does not hold",
                            topic.as_str()
                        ),
                    ));
                }
            }
        }
        let player = params.player_id.filter(|p| *p != self.server_id.into());
        let topics = session.change_topics(player.map(Into::into), &params.topics, add)?;
        Ok((player, topics))
    }

    fn finish_subscription(
        &self,
        params: &ritornel_contract::TopicsParams,
        player: Option<ritornel_contract::PlayerId>,
        topics: Vec<Topic>,
        add: bool,
    ) -> ritornel_contract::Subscriptions {
        let server = (add && player.is_none() && topics.contains(&Topic::Servers)).then(|| {
            let mut state = lock(&self.topology);
            state.sync_hub();
            self.servers_event_for(&state)
        });
        ritornel_contract::Subscriptions {
            player_id: params.player_id,
            topics,
            server,
        }
    }

    fn change_subscription_local(
        &self,
        session: &Session,
        params: ritornel_contract::TopicsParams,
        add: bool,
    ) -> Result<ritornel_contract::Subscriptions, RpcError> {
        if self.uplink().is_some() {
            return Err(RpcError::new(
                ErrorCode::Internal,
                "async RPC method requires dispatch_request_async",
            ));
        }
        let (player, topics) = self.prepare_subscription(session, &params, add)?;
        Ok(self.finish_subscription(&params, player, topics, add))
    }

    async fn change_subscription_async(
        &self,
        session: &Session,
        params: ritornel_contract::TopicsParams,
        add: bool,
    ) -> Result<ritornel_contract::Subscriptions, RpcError> {
        let (player, topics) = self.prepare_subscription(session, &params, add)?;
        if let Some(uplink) = self.uplink()
            && let Some(shared) = self.shared(session)
        {
            if add {
                if player.is_some()
                    || params
                        .topics
                        .iter()
                        .any(|t| crate::uplink::HUB_TOPICS.contains(t))
                {
                    uplink
                        .subscribe_async(&shared, player.map(Into::into))
                        .await;
                }
            } else {
                uplink
                    .unsubscribe_async(&shared, player.map(Into::into), &params.topics)
                    .await;
            }
        }
        Ok(self.finish_subscription(&params, player, topics, add))
    }

    fn open_session_arc(&self, session: &Session) -> Result<Arc<Session>, RpcError> {
        self.shared(session)
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the session has closed"))
    }

    fn after_forward(&self, method_id: MethodId) {
        if method_id == MethodId::LibrarySetRating {
            self.own
                .rating_dirty
                .store(true, std::sync::atomic::Ordering::Release);
            self.own.wake.notify_one();
        }
    }

    fn hello(
        &self,
        stores: &Stores,
        session: &Session,
        hello: &HelloParams,
    ) -> Result<Descriptor, RpcError> {
        let peer_range = ContractRange::new(hello.contract_version, hello.min_contract_version);
        if !peer_range.is_valid() {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "minContractVersion must be between 1 and contractVersion",
            )
            .with_detail("field", "minContractVersion"));
        }
        if !ContractRange::CURRENT.overlaps(peer_range) {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server speaks an incompatible version of the contract",
            )
            .with_detail("contractVersion", CONTRACT_VERSION)
            .with_detail("minContractVersion", MIN_CONTRACT_VERSION));
        }
        // A kind this server does not know is held to the same bounds, since
        // it is logged as it came.
        for (field, text) in [
            ("name", hello.name.as_str()),
            ("version", hello.version.as_str()),
            ("kind", hello.kind.as_str()),
        ] {
            if text.is_empty() || text.chars().count() > MAX_CLIENT_TEXT {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    format!("{field} must be 1 to {MAX_CLIENT_TEXT} characters"),
                )
                .with_detail("field", field));
            }
        }
        // A satellite that says hello with a new token keeps it, though it
        // stopped before it could say so. It is not greeted while the ones
        // before cannot be ended: it says hello again, and they are.
        self.link_confirm(stores, session)?;
        if let Some(presence) = &hello.presence {
            self.player_connected(stores, session, hello, presence)?;
        }
        session.speaks(hello.contract_version);
        session.greet();
        if hello.presence.is_none()
            && let Some(peer) = session.peer()
            && hello.kind == ritornel_contract::ClientKind::Server
        {
            self.satellite_named(stores, session, peer, &hello.name);
            self.peer_hello(peer, &hello.name, &hello.version);
        }
        info!(
            session = session.id(),
            client = %LogText(&hello.name),
            client_kind = %LogText(hello.kind.as_str()),
            client_version = %LogText(&hello.version),
            "hello"
        );
        // A person opening an app may want their latest plays: the
        // Last.fm thread decides whether that starts an import.
        if !matches!(
            hello.kind,
            ritornel_contract::ClientKind::Cli | ritornel_contract::ClientKind::Agent
        ) && let Some(lastfm) = self.lastfm()
        {
            lastfm.client_opened();
        }
        let mut state = lock(&self.topology);
        state.sync_hub();
        let server = self.public_descriptor_for(&state, None);
        let hub = state.hub_info.clone();
        drop(state);
        Ok(Descriptor {
            server,
            permissions: session.permissions().to_vec(),
            token_role: session.grant().effective_role(),
            hub_permissions: hub.as_ref().map(|info| info.permissions.clone()),
            hub_contract_version: hub.as_ref().map(|info| info.contract_version),
            hub_min_contract_version: hub.as_ref().map(|info| info.min_contract_version),
            hub_capabilities: hub.map(|info| info.capabilities),
        })
    }

    /// `server.status`. Snapshots the server name and runtime topology under
    /// one brief lock so role, library metadata, and hub status always agree,
    /// then releases the lock before any SQLite or disk reads.
    fn status(
        &self,
        stores: &Stores,
        show_paths: bool,
    ) -> Result<ritornel_contract::ServerStatus, RpcError> {
        let (name, topology) = {
            let state = lock(&self.topology);
            (state.name.clone(), state.topology.clone())
        };
        let role = topology.role();
        let (library_schema, library, hub) = match &topology {
            Topology::Hub(library) => {
                let meta = library.meta().map_err(Error::Library).map_err(failed)?;
                let status = LibraryStatus {
                    library_id: meta.library_id.into(),
                    revision: revision(meta.revision),
                };
                (Some(library.schema_version()), Some(status), None)
            }
            // A satellite reads the hub's library. Its revision is the
            // hub's to say, and is not asked for here: a status must
            // answer at once, whether the hub does or not.
            Topology::Satellite(uplink) => (
                None,
                Some(LibraryStatus {
                    library_id: uplink.library_id().into(),
                    revision: 0,
                }),
                Some(uplink.status()),
            ),
            Topology::Unassigned => (None, None, None),
        };
        drop(topology);
        let watch = self.watch_status(stores);
        let backup = self.backup_status(stores, show_paths);
        let record = self.record_status(stores);
        let advertised_routes = if role == ServerRole::Hub {
            let routes = self.offered_routes();
            (!routes.is_empty()).then_some(routes)
        } else {
            None
        };
        Ok(ritornel_contract::ServerStatus {
            transcode: self.transcode_status(stores)?,
            server_id: self.server_id.into(),
            name,
            role,
            versions: Versions {
                server: env!("RITORNEL_VERSION_DISPLAY").to_owned(),
                contract: CONTRACT_VERSION,
                sqlite: SQLITE_VERSION.to_owned(),
                server_schema: self.schema_version,
                library_schema,
            },
            library,
            free_disk: FreeDisk {
                data_bytes: crate::platform::disk_space(self.dir.root())
                    .map(|(available, _)| available),
            },
            log_path: show_paths.then(|| self.dir.logs().to_string_lossy().into_owned()),
            watch: Some(watch),
            backup: Some(backup),
            record: Some(record),
            hub,
            advertised_routes,
            audio_problem: self.audio_problem(),
        })
    }

    /// `library.create`: makes this server a hub with a library of its own.
    /// See "Server identity and hub role" in docs/internals/linking.md.
    ///
    /// Two files are written, the library first. `library.db` gets the
    /// library, with its hub pointer naming this server and the command's
    /// receipt, in one transaction. Then `server.db` records that this
    /// server is its hub. If that second write fails, the pointer still
    /// names this server, so the library is its own: the same command sent
    /// again finishes it, as does the next start.
    fn create_library(
        &self,
        stores: &Stores,
        session: &Session,
        params: &LibraryCreateParams,
    ) -> Result<LibraryCreated, RpcError> {
        let request = command_write::<LibraryCreate>(params.command_id, params, session)?;
        // Once made, a library stays for the lifetime of this run, so a replay
        // or conflict check needs neither the backup lock nor `role_transition`.
        if let Some(existing) = self.library_in(stores) {
            let written = existing
                .created_by(request)
                .map_err(|error| creation_refused(error, existing.library_id()))?;
            return decode_library_created(&written.result_json);
        }
        // A new library is written to `library.db` and then claimed in
        // `server.db`: a backup waits for both. Acquire `writing_both` before
        // `role_transition` so every paired writer keeps one lock order.
        let (created, started_new) = self.writing_both_stores(|| {
            let _transition = self.lock_role_transition();
            match self.topology_in(stores) {
                // Another concurrent `library.create` won while waiting on locks.
                Topology::Hub(existing) => {
                    drop(_transition);
                    let written = existing
                        .created_by(request)
                        .map_err(|error| creation_refused(error, existing.library_id()))?;
                    Ok((decode_library_created(&written.result_json)?, false))
                }
                // A join committed after routing: refuse before touching `library.db`.
                Topology::Satellite(_) => Err(RpcError::new(
                    ErrorCode::Conflict,
                    "this server joined a hub before it could create a library",
                )
                .with_reason(ErrorReason::LinkChanged)),
                Topology::Unassigned => {
                    let (created_store, created) =
                        self.new_library(stores, request, params.command_id.into())?;
                    info!(
                        library_id = %created_store.library_id(),
                        "created a library: this server is its hub"
                    );
                    lists::hook(&created_store, &self.fanout);
                    {
                        let mut state = lock(&self.topology);
                        let by_suggestion = self.services.suggested_covers;
                        let created = created_store.with_suggested_covers(by_suggestion);
                        state.topology = Topology::Hub(Arc::new(created));
                        state.generation += 1;
                        self.changed(&mut state);
                    }
                    Ok((created, true))
                }
            }
        })?;
        if started_new {
            self.start_discovery();
            self.wake_color_fill();
        }
        Ok(created)
    }

    /// Creates the library in `library.db`, or takes up the one an earlier
    /// try of the same command left there, then records in `server.db` that
    /// this server is its hub.
    fn new_library(
        &self,
        stores: &Stores,
        request: WriteRequest,
        command_id: Id,
    ) -> Result<(LibraryStore, LibraryCreated), RpcError> {
        use ritornel_engine::Error as Engine;
        let check_path = self.dir.library_db();
        let command = request.command.as_ref().ok_or_else(|| {
            RpcError::new(ErrorCode::Invalid, "library.create requires a commandId")
        })?;
        let (library, created) =
            match LibraryStore::check_receipt(&check_path, self.server_id, command) {
                // `server.db` does not claim it, so its creation was cut short.
                // Verify the receipt and its JSON read-only before touching the
                // file, opening a writer, or claiming it in `server.db`.
                Ok((found, Some(written))) => {
                    let created = decode_library_created(&written.result_json)?;
                    let path = self.dir.private_library_db().map_err(failed)?;
                    let (clock, entropy) = (Arc::clone(&self.clock), Arc::clone(&self.entropy));
                    let left = LibraryStore::open(&path, self.server_id, clock, entropy)
                        .map_err(|error| creation_refused(error, found.library_id))?;
                    (left, created)
                }
                Ok((found, None)) => {
                    return Err(creation_refused(Engine::LibraryExists, found.library_id));
                }
                Err(Engine::NotTheHub { .. }) => {
                    return Err(failed(Error::Library(Engine::LibraryExists)));
                }
                Err(Engine::NoLibrary) => {
                    let path = self.dir.private_library_db().map_err(failed)?;
                    let (created_store, written) = self
                        .write_library(stores, &path, request, command_id)
                        .map_err(failed)?;
                    let created = decode_library_created(&written.result_json)?;
                    (created_store, created)
                }
                Err(error) => return Err(failed(Error::Library(error))),
            };
        stores
            .server
            .claim_library(library.library_id())
            .map_err(|error| failed(Error::Store(error)))?;
        Ok((library, created))
    }

    /// Creates the library at `path`, with the command's receipt in it.
    fn write_library(
        &self,
        stores: &Stores,
        path: &Path,
        request: WriteRequest,
        command_id: Id,
    ) -> Result<(LibraryStore, Written), Error> {
        // A core is made from an identity, so there is always one. It is
        // read again here for the name the server has now.
        let identity = stores.server.identity()?.ok_or(Error::Stopped)?;
        let receipt = move |library: &ritornel_engine::LibraryMeta| {
            let created = LibraryCreated {
                receipt: Receipt::done(command_id.into(), Some(revision(library.revision))),
                library_id: library.library_id.into(),
            };
            // Writing these few fields cannot fail. If it did, the result
            // would not read back, and the call would say so.
            serde_json::to_string(&created).unwrap_or_default()
        };
        LibraryStore::create(
            path,
            &identity,
            request,
            receipt,
            Arc::clone(&self.clock),
            Arc::clone(&self.entropy),
        )
        .map_err(Error::Library)
    }
}

fn decode_library_created(result_json: &str) -> Result<LibraryCreated, RpcError> {
    serde_json::from_str(result_json).map_err(|error| {
        RpcError::new(
            ErrorCode::Internal,
            format!(
                "the stored result of {} could not be read: {error}",
                LibraryCreate::NAME
            ),
        )
    })
}

/// What `library.create` is told when `error` refused it where the library
/// `existing` is. A conflict names the library in its way.
fn creation_refused(error: ritornel_engine::Error, existing: Id) -> RpcError {
    let refused = failed(Error::Library(error));
    if refused.kind() == ErrorCode::Conflict {
        refused.with_detail(
            "libraryId",
            ritornel_contract::LibraryId::from(existing).to_string(),
        )
    } else {
        refused
    }
}

/// A library revision as the contract carries it. It counts up from 1.
fn revision(revision: i64) -> u64 {
    u64::try_from(revision).unwrap_or(0)
}

/// What tells a request from another that reuses its idempotency key: the
/// method and the params, as this server writes them from their type. Two
/// requests that differ only in white space or in the order of their fields
/// are then the same request.
fn fingerprint<M: Method>(params: &M::Params) -> Result<Fingerprint, RpcError> {
    let written = serde_json::to_vec(params).map_err(|error| {
        RpcError::new(
            ErrorCode::Internal,
            format!("the params of {} could not be written: {error}", M::NAME),
        )
    })?;
    Ok(Fingerprint::of(M::NAME, &written))
}

/// A write with a receipt: `M`'s command `key`, fingerprinted from `params`,
/// on behalf of `session`'s client.
fn command_write<M: Method>(
    key: CommandId,
    params: &M::Params,
    session: &Session,
) -> Result<WriteRequest, RpcError> {
    Ok(WriteRequest {
        method: M::NAME,
        command: Some(Command {
            id: key.into(),
            fingerprint: fingerprint::<M>(params)?,
        }),
        client: session.client(),
    })
}

/// What a client is told when a command failed in the server.
fn failed(error: Error) -> RpcError {
    use ritornel_engine::Error as Engine;
    match &error {
        // Its own, or one in its data directory that another server holds.
        Error::Library(Engine::LibraryExists) => RpcError::new(
            ErrorCode::Conflict,
            "there is a library on this server already",
        ),
        Error::Library(Engine::CommandMismatch { .. })
        | Error::Store(Engine::CommandMismatch { .. }) => RpcError::new(
            ErrorCode::IdempotencyMismatch,
            "this idempotency key was used before with other params",
        ),
        Error::Library(Engine::SourceExists { source }) => RpcError::new(
            ErrorCode::Conflict,
            "the library has a source of that name on this server already",
        )
        .with_detail(
            "sourceId",
            ritornel_contract::SourceId::from(*source).to_string(),
        ),
        Error::Store(Engine::RootTaken { .. }) => RpcError::new(
            ErrorCode::Conflict,
            "this server has a root of that name at another path",
        ),
        Error::Library(Engine::Invalid(why)) => RpcError::new(ErrorCode::Invalid, *why),
        Error::Library(Engine::HistoryRebuilding) | Error::Store(Engine::HistoryRebuilding) => {
            RpcError::new(ErrorCode::Unavailable, error.to_string())
        }
        _ => RpcError::new(ErrorCode::Internal, error.to_string()),
    }
}

/// Runs one method: reads its params as the type the table gives them,
/// and writes its result. The handler cannot take or return another type.
fn run<M: Method>(
    params: Option<Value>,
    handler: impl FnOnce(M::Params) -> Result<M::Result, RpcError>,
) -> Result<Value, RpcError> {
    serde_json::to_value(handler(read_params::<M>(params)?)?).map_err(|error| {
        RpcError::new(
            ErrorCode::Internal,
            format!("the result of {} could not be written: {error}", M::NAME),
        )
    })
}

enum Routed {
    Forward(Arc<crate::uplink::Uplink>, MethodId, Option<Value>),
    Satellite(Id, &'static str, Option<Value>),
    Player(Id, &'static str, Option<Value>),
    Local(MethodId, Option<Id>, Option<Value>),
}

/// Keeps what a client says it has on screen, for a new connection to the hub.
fn note_focus(
    session: &Session,
    method_id: MethodId,
    params: Option<&Value>,
) -> Result<(), RpcError> {
    if method_id == MethodId::Focus {
        session.note_focus(read_params::<methods::Focus>(params.cloned())?.subject);
    }
    Ok(())
}

async fn run_async<M: Method, Fut>(
    params: Option<Value>,
    handler: impl FnOnce(M::Params) -> Fut,
) -> Result<Value, RpcError>
where
    Fut: std::future::Future<Output = Result<M::Result, RpcError>>,
{
    serde_json::to_value(handler(read_params::<M>(params)?).await?).map_err(|error| {
        RpcError::new(
            ErrorCode::Internal,
            format!("the result of {} could not be written: {error}", M::NAME),
        )
    })
}

fn read_params<M: Method>(params: Option<Value>) -> Result<M::Params, RpcError> {
    // Params are by name. A frame may leave out an empty object.
    let params = match params {
        None => Value::Object(Map::new()),
        Some(params @ Value::Object(_)) => params,
        Some(_) => {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!("the params of {} are an object", M::NAME),
            ));
        }
    };
    let invalid = |why: String| {
        RpcError::new(
            ErrorCode::Invalid,
            format!("the params of {} are wrong: {why}", M::NAME),
        )
    };
    ritornel_contract::request_shape::params(M::NAME, &params).map_err(&invalid)?;
    serde_json::from_value(params).map_err(|error| {
        // Shape errors contain only schema paths. Serde can quote a staged history value.
        let why = if M::NAME == ImportsStage::NAME {
            "a field is unknown or holds a value of another kind".to_owned()
        } else {
            error.to_string()
        };
        invalid(why)
    })
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{CommandId, DeviceId, ImportRunId, ServerId};
    use std::path::Path;
    use std::time::Instant;

    use ritornel_contract::{METHODS, Request, RequestId, TokenRole, Topic};
    use ritornel_engine::{OsEntropy, SystemClock};
    use serde_json::json;

    use super::*;
    use crate::testing::{core, with_player};

    fn hello() -> Value {
        json!({
            "name": "test",
            "kind": "cli",
            "version": "1.2.3",
            "contractVersion": CONTRACT_VERSION,
            "minContractVersion": MIN_CONTRACT_VERSION,
        })
    }

    /// Calls a method and returns its result, or the contract's code and
    /// the details of its error.
    fn call(
        core: &Core,
        session: &Session,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, (ErrorCode, Value)> {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params,
        });
        let Some(Frame::Response(response)) = core.dispatch(session, request) else {
            panic!("a request gets a response");
        };
        assert_eq!(response.id, Some(RequestId::Number(1)));
        response
            .outcome
            .map_err(|error| (error.data.code, Value::Object(error.data.details)))
    }

    fn greeted(core: &Core, grant: SessionGrant) -> Arc<Session> {
        let session = core.open_session(grant).unwrap();
        call(core, &session, "server.hello", Some(hello())).unwrap();
        session
    }

    #[test]
    fn linked_activity_expires_after_sleep_or_a_backward_clock_step() {
        use crate::testing::{SetClock, core_with_clock};

        let at = 3_600_000;
        let clock = Arc::new(SetClock::at(at));
        let (core, _scratch) = core_with_clock(Default::default(), clock.clone());
        let peer = Id::from_bytes([1; 16]);
        let active = || {
            let awake = lock(&core.awake);
            crate::awake::keeps_awake(awake.setting, &awake.activity, core.clock.now_ms())
        };
        core.linked_server_called(peer);
        core.linked_server_pinged(peer, true);
        assert!(active());
        clock.set(at + 10 * 3_600_000);
        assert!(
            !active(),
            "the hub was asleep longer than either activity window"
        );
        clock.set(at - 1);
        assert!(!active(), "both activity timestamps are ahead of the clock");
    }

    #[test]
    fn heavy_reads_change_nothing_and_are_never_about_a_player() {
        let heavy: Vec<_> = ritornel_contract::METHODS
            .iter()
            .filter(|row| is_heavy_read(row.name))
            .collect();
        assert_eq!(heavy.len(), 10);
        for row in heavy {
            assert_eq!(row.kind, MethodKind::Query, "{}", row.name);
            assert_ne!(row.on_satellite, OnSatellite::Local, "{}", row.name);
            assert!(
                !row.player_routed && !is_slow_call(row.name),
                "{}",
                row.name
            );
        }
    }

    #[test]
    fn library_changes_wait_for_reads_and_playback_does_not() {
        for waits in ["library.setRating", "sources.add", "providers.set"] {
            assert!(waits_for_reads(waits), "{waits}");
        }
        for goes in [
            "playback.pause",
            "queue.edit",
            "playback.move",
            "focus",
            "no.such",
        ] {
            assert!(!waits_for_reads(goes), "{goes}");
        }
    }

    #[test]
    fn playback_move_is_a_slow_call() {
        assert!(is_slow_call(PlaybackMove::NAME));
    }

    #[test]
    fn history_rebuild_is_a_slow_call() {
        assert!(is_slow_call(HistoryRebuild::NAME));
    }

    #[test]
    fn slow_calls_include_lastfm_finish_link_manage_and_players_list() {
        assert!(is_slow_call(methods::LastfmSignInFinish::NAME));
        assert!(is_slow_call(methods::LinkManage::NAME));
        assert!(is_slow_call(methods::PlayersListCall::NAME));
    }

    #[test]
    fn link_manage_does_not_hold_stores_read_lock_across_network() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let _entered = rt.enter();
        let scratch = crate::testing::Scratch::new();
        let dir = DataDir::prepare(scratch.path().to_path_buf()).unwrap();
        let store = Arc::new(
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap(),
        );
        let (identity, issued) = store.ensure_identity("Test").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let core = Core::new(
            OpenedStores::new(store, None),
            &identity,
            &dir,
            verifier,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            CoreServices::default(),
        )
        .unwrap();
        let session = greeted(&core, SessionGrant::OWNER);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            let _ = accepted_tx.send(());
            let _ = release_rx.recv();
        });
        let invite = ritornel_contract::InviteLink {
            hub: Id::from_bytes([0x5a; 16]).into(),
            key: [0x22; 32],
            secret: [0x33; 32],
            routes: vec![addr.to_string()],
        }
        .to_string();
        let join_core = Arc::clone(&core);
        let join_session = Arc::clone(&session);
        let join_worker = std::thread::spawn(move || {
            let params = serde_json::to_value(ritornel_contract::LinkManageParams::Join {
                command_id: CommandId::from(Id::from_bytes([0x5b; 16])),
                link: ritornel_contract::SecretUrl::new(invite),
            })
            .unwrap();
            call(
                &join_core,
                &join_session,
                methods::LinkManage::NAME,
                Some(params),
            )
        });
        accepted_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("link.manage did not dial the hub route");
        let write_guard = core.stores.try_write();
        assert!(
            write_guard.is_ok(),
            "Core.stores read lock must not be held while link.manage waits on network I/O"
        );
        drop(write_guard);
        let _ = release_tx.send(());
        let _ = join_worker.join();
        let _ = peer.join();
    }

    #[derive(Debug)]
    struct Gate {
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl Gate {
        fn new() -> (
            Arc<Self>,
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            (
                Arc::new(Self {
                    entered: Mutex::new(Some(entered_tx)),
                    release: Mutex::new(Some(release_rx)),
                }),
                entered_rx,
                release_tx,
            )
        }

        fn wait(&self) {
            if let Some(tx) = lock(&self.entered).take() {
                let _ = tx.send(());
            }
            if let Some(rx) = lock(&self.release).take() {
                let _ = rx.recv();
            }
        }
    }

    #[derive(Debug)]
    struct GatedClock {
        armed: std::sync::atomic::AtomicBool,
        gate: Arc<Gate>,
    }

    impl GatedClock {
        fn new() -> (
            Arc<Self>,
            std::sync::mpsc::Receiver<()>,
            std::sync::mpsc::Sender<()>,
        ) {
            let (gate, entered_rx, release_tx) = Gate::new();
            (
                Arc::new(Self {
                    armed: std::sync::atomic::AtomicBool::new(false),
                    gate,
                }),
                entered_rx,
                release_tx,
            )
        }

        fn arm(&self) {
            self.armed.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    impl Clock for GatedClock {
        fn now_ms(&self) -> i64 {
            if self.armed.swap(false, std::sync::atomic::Ordering::AcqRel) {
                self.gate.wait();
            }
            1_794_780_000_000
        }
    }

    #[test]
    fn server_backup_does_not_hold_stores_read_lock_across_backup_io() {
        let scratch = crate::testing::Scratch::new();
        let data = scratch.path().join("data");
        let backup_dir = scratch.path().join("backups");
        std::fs::create_dir_all(&backup_dir).unwrap();
        let dir = DataDir::prepare(data).unwrap();
        let (clock, entered_rx, release_tx) = GatedClock::new();
        let store = Arc::new(
            ServerStore::open(
                &dir.server_db(),
                Arc::clone(&clock) as Arc<dyn Clock>,
                Arc::new(OsEntropy),
            )
            .unwrap(),
        );
        let (identity, issued) = store.ensure_identity("Test").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let core = Core::new(
            OpenedStores::new(store, None),
            &identity,
            &dir,
            verifier,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(OsEntropy),
            CoreServices {
                backups: Some(crate::backup::Backups::new(Some(backup_dir))),
                ..CoreServices::default()
            },
        )
        .unwrap();
        let session = greeted(&core, SessionGrant::OWNER);
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([0x61; 16])) });
        call(&core, &session, "library.create", Some(create)).unwrap();

        clock.arm();
        let backup_core = Arc::clone(&core);
        let backup_session = Arc::clone(&session);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let params = json!({ "commandId": CommandId::from(Id::from_bytes([0x62; 16])) });
            let result = call(
                &backup_core,
                &backup_session,
                methods::ServerBackup::NAME,
                Some(params),
            );
            let _ = done_tx.send(result);
        });

        entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("server.backup never reached its backup path");
        // Hold the write lock through the entire backup I/O and completion so
        // any read lock held or reacquired during backup would block here.
        let write_guard = core
            .stores
            .try_write()
            .expect("Core.stores read lock must not be held while server.backup runs");
        let _ = release_tx.send(());
        let backed_up = done_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("server.backup blocked on Core.stores write lock during backup I/O")
            .unwrap();
        drop(write_guard);
        worker.join().unwrap();

        let written = std::path::PathBuf::from(backed_up["backup"]["path"].as_str().unwrap());
        assert!(written.join("backup.json").is_file());
        assert!(written.join("server.db").is_file());
        assert!(written.join("library.db").is_file());
    }

    #[test]
    fn history_export_does_not_hold_stores_read_lock_across_export_io() {
        let (clock, entered_rx, release_tx) = GatedClock::new();
        let (core, scratch) = crate::testing::core_with_clock(
            CoreServices::default(),
            Arc::clone(&clock) as Arc<dyn Clock>,
        );
        let session = greeted(&core, SessionGrant::OWNER);
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([0x64; 16])) });
        call(&core, &session, "library.create", Some(create)).unwrap();

        let export_dir = scratch.path().join("exports");
        std::fs::create_dir_all(&export_dir).unwrap();
        clock.arm();

        let export_core = Arc::clone(&core);
        let export_session = Arc::clone(&session);
        let export_path = export_dir.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let params = json!({
                "commandId": CommandId::from(Id::from_bytes([0x65; 16])),
                "folder": export_path,
            });
            let result = call(
                &export_core,
                &export_session,
                methods::HistoryExport::NAME,
                Some(params),
            );
            let _ = done_tx.send(result);
        });

        entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("history.export never reached its export path");
        // Hold the write lock through the entire export I/O and completion so
        // any read lock held or reacquired during export would block here.
        let write_guard = core
            .stores
            .try_write()
            .expect("Core.stores read lock must not be held while history.export runs");
        let _ = release_tx.send(());
        let exported = done_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("history.export blocked on Core.stores write lock during export I/O")
            .unwrap();
        drop(write_guard);
        worker.join().unwrap();

        let written = std::path::PathBuf::from(exported["path"].as_str().unwrap());
        assert!(written.join("manifest.json").is_file());
        assert!(written.join("plays.csv").is_file());
    }

    #[cfg(feature = "portable-sync")]
    mod device_store_lock_tests {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::sync::mpsc::{Receiver, Sender};

        use ritornel_sync::device::{
            Attachment, Authority, Close, Description, DeviceDriver, DeviceError, DeviceSession,
            Expected, InventoryPage, InventoryScope, Marker, MetadataMode, Object, ObjectKey,
            ObjectKeyKind, PlaySource, Probe, Progress, Put, Result as DeviceResult, Signature,
            Storage, Token, Volume, VolumeIdentity,
        };

        use super::*;
        use crate::devices::{DevicesRun, Here, VolumeHost};

        #[derive(Debug)]
        struct TestVolumes {
            volume: Volume,
        }

        impl VolumeHost for TestVolumes {
            fn volumes(&self) -> Vec<Volume> {
                vec![self.volume.clone()]
            }

            fn eject(&self, _volume: &Volume) -> std::io::Result<()> {
                Ok(())
            }

            fn disk(&self, _volume: &Volume) -> std::io::Result<String> {
                Ok("test-disk-1".to_owned())
            }
        }

        #[derive(Clone)]
        struct BlockingDevice(Arc<Gate>);

        impl DeviceSession for BlockingDevice {
            fn probe(&mut self) -> DeviceResult<Probe> {
                Err(DeviceError::Unsupported)
            }
            fn inventory(
                &mut self,
                _: &InventoryScope,
                _: Option<u64>,
                _: &dyn Fn() -> bool,
            ) -> DeviceResult<InventoryPage> {
                Ok(InventoryPage {
                    objects: Vec::new(),
                    next: None,
                })
            }
            fn stat(&mut self, _: &[ObjectKey]) -> DeviceResult<Vec<Option<Object>>> {
                Err(DeviceError::Unsupported)
            }
            fn read_range(&mut self, _: &ObjectKey, _: u64, _: usize) -> DeviceResult<Vec<u8>> {
                Err(DeviceError::Unsupported)
            }
            fn signature(&mut self, _: &ObjectKey) -> DeviceResult<Signature> {
                Err(DeviceError::Unsupported)
            }
            fn whole(&mut self, _: &ObjectKey) -> DeviceResult<Expected> {
                Err(DeviceError::Unsupported)
            }
            fn storage(&mut self) -> DeviceResult<Storage> {
                Err(DeviceError::Unsupported)
            }
            fn read_marker(&mut self, _: Marker) -> DeviceResult<Option<String>> {
                Ok(None)
            }
            fn put(&mut self, _: &Authority, _: Put<'_>, _: &dyn Progress) -> DeviceResult<Object> {
                Err(DeviceError::Unsupported)
            }
            fn delete(&mut self, _: &Authority, _: &ObjectKey, _: Signature) -> DeviceResult<()> {
                Err(DeviceError::Unsupported)
            }
            fn write_marker(&mut self, _: &Authority, _: Marker, _: &str) -> DeviceResult<()> {
                Ok(())
            }
            fn remove_marker(&mut self, _: &Authority, _: Marker) -> DeviceResult<()> {
                self.0.wait();
                Ok(())
            }
            fn clear_partial(&mut self, _: &Authority) -> DeviceResult<()> {
                Ok(())
            }
            fn flush(&mut self) -> DeviceResult<()> {
                Ok(())
            }
            fn close(self: Box<Self>, close: Close) -> DeviceResult<()> {
                if matches!(close, Close::Eject) {
                    self.0.wait();
                }
                Ok(())
            }
        }

        impl DeviceDriver for BlockingDevice {
            fn description(&self) -> Description {
                Description {
                    family: "folder",
                    icon: "folder",
                    metadata_mode: MetadataMode::Embedded,
                    key_kind: ObjectKeyKind::Path,
                    plays: Vec::new(),
                    cover_px: Vec::new(),
                    play_source: PlaySource::None,
                    max_path_bytes: None,
                    write_bps: 10_000_000,
                }
            }

            fn open(&self, _: &Volume) -> DeviceResult<Box<dyn DeviceSession>> {
                Ok(Box::new(self.clone()))
            }
        }

        struct RemovableRig {
            core: Arc<Core>,
            session: Arc<Session>,
            _scratches: (crate::testing::Scratch, crate::testing::Scratch),
            device_id: ritornel_contract::DeviceId,
            entered: Receiver<()>,
            release: Sender<()>,
        }

        fn setup_removable_device() -> RemovableRig {
            let mount_scratch = crate::testing::Scratch::new();
            let mount_root = mount_scratch.path().join("usb");
            let sync_folder = mount_root.join("music");
            std::fs::create_dir_all(&sync_folder).unwrap();
            let volume = Volume {
                root: mount_root,
                filesystem: Some("fat32".to_owned()),
                removable: true,
                identity: VolumeIdentity {
                    serial: Some("SERIAL-700".to_owned()),
                    bytes: Some(1_000_000_000),
                    partition: Some("1".to_owned()),
                },
                usb: None,
            };
            let host = Arc::new(TestVolumes {
                volume: volume.clone(),
            });
            let (gate, entered_rx, release_tx) = Gate::new();
            let driver: Arc<dyn DeviceDriver> = Arc::new(BlockingDevice(gate));
            let services = CoreServices {
                external_start: Some((
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4747),
                    Id::from_bytes([0x66; 16]),
                )),
                devices: DevicesRun {
                    host: Some(host),
                    ..DevicesRun::default()
                },
                ..CoreServices::default()
            };
            let (core, core_scratch) = crate::testing::core_with(services);
            let session = greeted(&core, SessionGrant::OWNER);
            let create = json!({ "commandId": CommandId::from(Id::from_bytes([0x67; 16])) });
            call(&core, &session, "library.create", Some(create)).unwrap();
            let added = call(
                &core,
                &session,
                "devices.addFolder",
                Some(json!({
                    "commandId": CommandId::from(Id::from_bytes([0x68; 16])),
                    "path": sync_folder,
                    "name": "Card",
                    "purpose": "plain_copy",
                })),
            )
            .unwrap();
            let device_id: ritornel_contract::DeviceId =
                serde_json::from_value(added["device"]["deviceId"].clone()).unwrap();
            let device = core.synced().known_still(Id::from(device_id)).unwrap();
            {
                let mut state = device.state();
                state.here = Some(Here {
                    attachment: Attachment::Mounted(volume),
                    driver,
                });
                state.looked = true;
                state.arrivals = 1;
            }
            RemovableRig {
                core,
                session,
                _scratches: (mount_scratch, core_scratch),
                device_id,
                entered: entered_rx,
                release: release_tx,
            }
        }

        #[test]
        fn devices_eject_does_not_hold_stores_read_lock_across_os_eject() {
            let rig = setup_removable_device();
            let eject_core = Arc::clone(&rig.core);
            let eject_session = Arc::clone(&rig.session);
            let device_id = rig.device_id;
            let worker = std::thread::spawn(move || {
                let params = json!({
                    "commandId": CommandId::from(Id::from_bytes([0x69; 16])),
                    "deviceId": device_id,
                });
                call(
                    &eject_core,
                    &eject_session,
                    methods::DevicesEject::NAME,
                    Some(params),
                )
            });

            rig.entered
                .recv_timeout(Duration::from_secs(60))
                .expect("devices.eject never reached OS eject");
            let write_guard = rig.core.stores.try_write();
            assert!(
                write_guard.is_ok(),
                "Core.stores read lock must not be held while devices.eject runs OS eject"
            );
            drop(write_guard);

            // Device claim + disk lock still serialize concurrent mutations on
            // the same device while Core.stores is unlocked.
            let (code, details) = call(
                &rig.core,
                &rig.session,
                methods::DevicesForget::NAME,
                Some(json!({
                    "commandId": CommandId::from(Id::from_bytes([0x6a; 16])),
                    "deviceId": rig.device_id,
                })),
            )
            .unwrap_err();
            assert_eq!(code, ErrorCode::Conflict);
            assert_eq!(details["reason"], "busy");

            let _ = rig.release.send(());
            worker.join().unwrap().unwrap();

            let detail = call(
                &rig.core,
                &rig.session,
                "devices.get",
                Some(json!({ "deviceId": rig.device_id })),
            )
            .unwrap();
            assert_eq!(detail["connection"]["attached"], false);
            assert!(detail["connection"]["ejectedAtMs"].is_i64());
        }

        #[test]
        fn devices_forget_does_not_hold_stores_read_lock_across_marker_removal() {
            let rig = setup_removable_device();
            let target_id = Id::from(rig.device_id);
            let run_id = Id::from_bytes([0x6b; 16]);
            rig.core
                .with_library(|_, library| {
                    library
                        .open_sync_run(ritornel_engine::sync::OpenRun {
                            run: run_id,
                            command: Id::from_bytes([0x6c; 16]),
                            job: Id::from_bytes([0x6d; 16]),
                            target: target_id,
                            host: rig.core.server_id(),
                            plan_revision: 1,
                            begin_again: true,
                            accept_cut: false,
                            skip_retags: false,
                        })
                        .unwrap();
                    library
                        .begin_sync_epoch(run_id, 1, Token([0x6e; 16]))
                        .unwrap();
                })
                .unwrap();

            let forget_core = Arc::clone(&rig.core);
            let forget_session = Arc::clone(&rig.session);
            let device_id = rig.device_id;
            let worker = std::thread::spawn(move || {
                let params = json!({
                    "commandId": CommandId::from(Id::from_bytes([0x6f; 16])),
                    "deviceId": device_id,
                });
                call(
                    &forget_core,
                    &forget_session,
                    methods::DevicesForget::NAME,
                    Some(params),
                )
            });

            rig.entered
                .recv_timeout(Duration::from_secs(60))
                .expect("devices.forget never reached marker removal");
            let write_guard = rig.core.stores.try_write();
            assert!(
                write_guard.is_ok(),
                "Core.stores read lock must not be held while devices.forget removes marker"
            );
            drop(write_guard);

            // Tombstone already hides the forgotten device from concurrent
            // callers while marker removal runs without Core.stores locked.
            let (code, _) = call(
                &rig.core,
                &rig.session,
                "devices.get",
                Some(json!({ "deviceId": rig.device_id })),
            )
            .unwrap_err();
            assert_eq!(code, ErrorCode::NotFound);

            let _ = rig.release.send(());
            worker.join().unwrap().unwrap();
            assert!(rig.core.synced().is_gone(target_id));
        }
    }

    #[test]
    fn players_list_answers_while_the_stores_are_write_locked() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let (send, answer) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let _busy = core.stall();
            scope.spawn(|| {
                let result = call(&core, &session, methods::PlayersListCall::NAME, None);
                let _ = send.send(result);
            });
            let result = answer
                .recv_timeout(Duration::from_secs(60))
                .expect("players.list waited for the stores");
            assert_eq!(result.unwrap(), json!({ "players": [] }));
        });
    }

    #[test]
    fn folders_are_registered_while_the_library_is_asked_for_to_be_written() {
        let (core, scratch) = crate::testing::core_with(CoreServices {
            backups: Some(crate::backup::Backups::new(None)),
            ..Default::default()
        });
        let session = greeted(&core, SessionGrant::OWNER);
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([9; 16])) });
        call(&core, &session, "library.create", Some(create)).unwrap();
        // Two ways to register one, one that writes both files, what takes
        // the library to itself, and a backup, which takes both files: each
        // waits for another, and none for ever.
        let (done, over) = std::sync::mpsc::channel();
        let path = scratch.path().join("invented");
        let path = path.to_str().unwrap().to_owned();
        for (kind, method) in [
            (2_u8, "sources.add"),
            (3, "devices.addFolder"),
            (4, "devices.forget"),
            (1, "library.create"),
        ] {
            let (core, session, done) = (Arc::clone(&core), Arc::clone(&session), done.clone());
            let path = path.clone();
            std::thread::spawn(move || {
                for at in 1..=250 {
                    let mut key = [kind; 16];
                    key[0] = at;
                    let key = Id::from_bytes(key);
                    // A source is added and writes both, and nothing else is
                    // there: no folder, no device, and a library already.
                    let path = match kind {
                        2 => {
                            let path = format!("{path}/{at}");
                            std::fs::create_dir_all(&path).unwrap();
                            path
                        }
                        _ => format!("{path}/gone"),
                    };
                    let params = match kind {
                        1 => json!({ "commandId": CommandId::from(key) }),
                        4 => {
                            json!({
                                "commandId": CommandId::from(key),
                                "deviceId": DeviceId::from(key),
                            })
                        }
                        _ => json!({
                            "commandId": CommandId::from(key), "path": path,
                            "name": format!("invented {at}"),
                        }),
                    };
                    let answer = call(&core, &session, method, Some(params));
                    assert_eq!(answer.is_ok(), kind == 2, "{method}: {answer:?}");
                }
                done.send(method).unwrap();
            });
        }
        std::thread::spawn(move || {
            for _ in 1..=250 {
                drop(core.backups().unwrap().alone());
            }
            done.send("server.backup").unwrap();
        });
        for _ in 0..5 {
            over.recv_timeout(std::time::Duration::from_secs(60))
                .expect("each is answered");
        }
    }

    #[test]
    fn a_call_that_waits_for_a_backup_holds_up_nothing_that_writes_the_library() {
        let (core, scratch) = crate::testing::core_with(CoreServices {
            backups: Some(crate::backup::Backups::new(None)),
            ..Default::default()
        });
        let session = greeted(&core, SessionGrant::OWNER);
        let create = |key: u8| json!({ "commandId": CommandId::from(Id::from_bytes([key; 16])) });
        call(&core, &session, "library.create", Some(create(9))).unwrap();
        for (at, method) in [(1, "devices.addFolder"), (2, "devices.forget")] {
            let backup = core.backups().unwrap().alone();
            let waits = {
                let (core, session) = (Arc::clone(&core), Arc::clone(&session));
                let gone = scratch.path().join("gone");
                std::thread::spawn(move || {
                    let key = Id::from_bytes([at; 16]);
                    let params = match method {
                        "devices.forget" => {
                            json!({
                                "commandId": CommandId::from(key),
                                "deviceId": DeviceId::from(key),
                            })
                        }
                        _ => {
                            json!({
                                "commandId": CommandId::from(key),
                                "path": gone,
                                "name": "invented",
                            })
                        }
                    };
                    assert!(call(&core, &session, method, Some(params)).is_err());
                })
            };
            // Wherever that call has got to, the library may be had.
            let (done, over) = std::sync::mpsc::channel();
            let (core, session) = (Arc::clone(&core), Arc::clone(&session));
            std::thread::spawn(move || {
                for _ in 0..2000 {
                    assert!(call(&core, &session, "library.create", Some(create(8))).is_err());
                    std::thread::yield_now();
                }
                done.send(()).unwrap();
            });
            over.recv_timeout(std::time::Duration::from_secs(60))
                .expect("the library is never had");
            drop(backup);
            waits.join().unwrap();
        }
    }

    /// Runs `work` while a backup is taken, and answers what it did: it
    /// writes both databases, so it waits for the backup.
    fn waiting_for_a_backup<T: Send + 'static>(
        core: &Core,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let backup = core.backups().unwrap().alone();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(work()).unwrap());
        // Given time to, it does not finish while the backup is taken. The
        // wait proves only that, and is far longer than the write takes.
        let early = finished.recv_timeout(std::time::Duration::from_millis(500));
        drop(backup);
        assert!(early.is_err(), "a write to both databases beat a backup");
        finished.recv().unwrap()
    }

    fn backed_up() -> (Arc<Core>, crate::testing::Scratch, Arc<Session>) {
        let (core, scratch) = crate::testing::core_with(CoreServices {
            backups: Some(crate::backup::Backups::new(None)),
            ..Default::default()
        });
        let session = greeted(&core, SessionGrant::OWNER);
        (core, scratch, session)
    }

    #[test]
    fn library_create_waits_for_a_backup() {
        let (core, _scratch, session) = backed_up();
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([9; 16])) });
        let worker = Arc::clone(&core);
        waiting_for_a_backup(&core, move || {
            call(&worker, &session, "library.create", Some(create))
        })
        .unwrap();
        let claimed = core.with_stores(|stores| stores.server().identity().unwrap().unwrap());
        assert_eq!(claimed.unwrap().role, ritornel_engine::Role::Hub);
    }

    /// A satellite's request to join through an invite `core` made.
    fn link_request(core: &Core, session: &Session, seed: u8) -> ritornel_contract::LinkRequest {
        use ritornel_contract::{SecretString, hex, link_request_proof};
        let routes = json!({ "routes": ["127.0.0.1:4747"] });
        let invited = call(core, session, "link.invite", Some(routes)).unwrap();
        let link = ritornel_contract::InviteLink::parse(invited["link"].as_str().unwrap()).unwrap();
        let server_id = Id::from_bytes([seed; 16]);
        let signer = ritornel_engine::Signer::from_seed([seed; 32]);
        ritornel_contract::LinkRequest {
            secret: SecretString::new(hex::encode(&link.secret)),
            server_id: server_id.into(),
            name: format!("sat-{seed}"),
            public_key: hex::encode(&signer.public_key()),
            proof: hex::encode(&signer.sign(&link_request_proof(
                link.hub.into(),
                server_id,
                CONTRACT_VERSION,
                MIN_CONTRACT_VERSION,
                &link.secret,
            ))),
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
        }
    }

    #[test]
    fn link_grant_waits_for_a_backup() {
        let (core, _scratch, session) = backed_up();
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([9; 16])) });
        call(&core, &session, "library.create", Some(create)).unwrap();
        let asked = link_request(&core, &session, 7);
        let worker = Arc::clone(&core);
        assert!(waiting_for_a_backup(&core, move || worker
            .grant_link(&asked)
            .is_ok()));
        let peer = Id::from_bytes([7; 16]);
        let named = core.with_library(|_, library| library.server_name(peer).unwrap());
        assert_eq!(named.flatten().as_deref(), Some("sat-7"));
    }

    #[test]
    fn satellite_renaming_waits_for_a_backup() {
        let (core, _scratch, session) = backed_up();
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([9; 16])) });
        call(&core, &session, "library.create", Some(create)).unwrap();
        core.grant_link(&link_request(&core, &session, 7)).unwrap();
        let peer = Id::from_bytes([7; 16]);
        let worker = Arc::clone(&core);
        waiting_for_a_backup(&core, move || {
            worker.with_stores(|stores| worker.satellite_named(stores, &session, peer, "den"))
        });
        let named = core.with_library(|_, library| library.server_name(peer).unwrap());
        assert_eq!(named.flatten().as_deref(), Some("den"));
    }

    #[test]
    fn failed_source_and_image_root_registration_rolls_back_server_root() {
        let (core, scratch, session) = backed_up();
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([9; 16])) });
        call(&core, &session, "library.create", Some(create)).unwrap();

        let music = scratch.path().join("jazz");
        let pictures = scratch.path().join("portraits");
        let existing_pictures = scratch.path().join("existing-portraits");
        std::fs::create_dir_all(&music).unwrap();
        std::fs::create_dir_all(pictures.join("by-name")).unwrap();
        std::fs::write(pictures.join("index.json"), r#"{"format":1}"#).unwrap();
        std::fs::create_dir_all(existing_pictures.join("by-name")).unwrap();
        std::fs::write(existing_pictures.join("index.json"), r#"{"format":1}"#).unwrap();

        // Register one picture root cleanly first to prove rollback never drops
        // a pre-existing root when a later import fails.
        let keep_params = json!({
            "commandId": CommandId::from(Id::from_bytes([0x60; 16])),
            "name": "kept",
            "path": existing_pictures.to_str().unwrap(),
        });
        call(&core, &session, "images.import", Some(keep_params)).unwrap();

        // Fail `library.db` source inserts after `server.db` records the root.
        let lib_db = rusqlite::Connection::open(core.dir.library_db()).unwrap();
        lib_db
            .execute_batch(
                "CREATE TRIGGER fail_source_insert BEFORE INSERT ON source \
                 BEGIN SELECT RAISE(ABORT, 'injected source failure'); END;",
            )
            .unwrap();

        let add_params = json!({
            "commandId": CommandId::from(Id::from_bytes([0x61; 16])),
            "name": "jazz",
            "path": music.to_str().unwrap(),
        });
        assert!(call(&core, &session, "sources.add", Some(add_params)).is_err());

        let import_params = json!({
            "commandId": CommandId::from(Id::from_bytes([0x62; 16])),
            "name": "portraits",
            "path": pictures.to_str().unwrap(),
        });
        assert!(call(&core, &session, "images.import", Some(import_params)).is_err());

        let roots = core
            .with_stores(|stores| stores.server().roots().unwrap())
            .unwrap();
        assert_eq!(
            roots,
            vec![(
                "kept".to_owned(),
                existing_pictures.to_str().unwrap().to_owned()
            )],
            "failed sources.add/images.import must roll back only newly inserted server roots"
        );

        // Failing a refresh on a pre-existing root must leave that root intact.
        lib_db
            .execute_batch(
                "DROP TRIGGER fail_source_insert;
                 CREATE TRIGGER fail_revision_insert BEFORE INSERT ON library_revision \
                 BEGIN SELECT RAISE(ABORT, 'injected revision failure'); END;",
            )
            .unwrap();
        let refresh_params = json!({
            "commandId": CommandId::from(Id::from_bytes([0x64; 16])),
            "name": "kept",
            "path": existing_pictures.to_str().unwrap(),
        });
        assert!(call(&core, &session, "images.import", Some(refresh_params)).is_err());
        let roots_after = core
            .with_stores(|stores| stores.server().roots().unwrap())
            .unwrap();
        assert_eq!(roots_after, roots);
        lib_db
            .execute_batch("DROP TRIGGER fail_revision_insert;")
            .unwrap();
    }

    #[test]
    fn images_import_waits_for_stores_registering_lock() {
        let (core, scratch, session) = backed_up();
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([9; 16])) });
        call(&core, &session, "library.create", Some(create)).unwrap();
        let pictures = scratch.path().join("portraits");
        std::fs::create_dir_all(pictures.join("by-name")).unwrap();
        std::fs::write(pictures.join("index.json"), r#"{"format":1}"#).unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let holder_core = Arc::clone(&core);
        let holder = std::thread::spawn(move || {
            holder_core.with_stores(|stores| {
                let _registering = lock(&stores.registering);
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv();
            });
        });
        entered_rx.recv().unwrap();

        let caller_core = Arc::clone(&core);
        let caller_session = Arc::clone(&session);
        let params = json!({
            "commandId": CommandId::from(Id::from_bytes([0x63; 16])),
            "name": "portraits",
            "path": pictures.to_str().unwrap(),
        });
        let caller = std::thread::spawn(move || {
            let res = call(&caller_core, &caller_session, "images.import", Some(params));
            done_tx.send(res).unwrap();
        });

        let early = done_rx.recv_timeout(std::time::Duration::from_millis(120));
        let _ = release_tx.send(());
        holder.join().unwrap();
        caller.join().unwrap();
        assert!(
            early.is_err(),
            "images.import must wait for stores.registering lock: {early:?}"
        );
        done_rx.recv().unwrap().unwrap();
    }

    #[test]
    fn history_export_refuses_the_data_directory() {
        let (core, scratch) = crate::testing::core();
        let session = greeted(&core, SessionGrant::OWNER);
        let create = json!({ "commandId": CommandId::from(Id::from_bytes([9; 16])) });
        call(&core, &session, "library.create", Some(create)).unwrap();
        let data = scratch.path().join("data");
        let within = data.join("records");
        std::fs::create_dir_all(&within).unwrap();
        for (key, folder) in [(1_u8, &data), (2, &within)] {
            let params = json!({
                "commandId": CommandId::from(Id::from_bytes([key; 16])),
                "folder": folder.to_str().unwrap(),
            });
            let (code, details) = call(&core, &session, "history.export", Some(params))
                .expect_err("an export into the data directory is refused");
            assert_eq!(code, ErrorCode::Invalid);
            assert_eq!(details["reason"], "export_folder_inside");
            let records = std::fs::read_dir(folder)
                .unwrap()
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_string_lossy().contains("ritornel-record-")
                })
                .count();
            assert_eq!(records, 0, "{}", folder.display());
        }
        // One that is not there is refused for where it is, too.
        let params = json!({
            "commandId": CommandId::from(Id::from_bytes([4; 16])),
            "folder": data.join("not-yet").to_str().unwrap(),
        });
        let (_, details) = call(&core, &session, "history.export", Some(params)).unwrap_err();
        assert_eq!(details["reason"], "export_folder_inside");
        // Beside it, the record is written.
        let beside = scratch.path().join("beside");
        std::fs::create_dir_all(&beside).unwrap();
        let params = json!({
            "commandId": CommandId::from(Id::from_bytes([3; 16])),
            "folder": beside.to_str().unwrap(),
        });
        call(&core, &session, "history.export", Some(params)).unwrap();
    }

    #[cfg(feature = "transcode")]
    #[test]
    fn a_transcode_receipt_replays_after_cancellation_and_rejects_changed_params() {
        use ritornel_contract::TrackId;
        use ritornel_transcode::{TranscodeCache, TranscodePool};
        let scratch = crate::testing::Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store = Arc::new(
            ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap(),
        );
        let (identity, issued) = store.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let config = crate::TranscodeConfig::default();
        let cache =
            TranscodeCache::open(&store, &scratch.path().join("cache"), config.budget).unwrap();
        let service = Arc::new(Transcodes {
            pool: Arc::new(TranscodePool::new(store.inner_arc(), cache, config.workers).unwrap()),
            config,
            origins: Default::default(),
            encoders: vec![],
        });
        let core = Core::new(
            OpenedStores::new(store, None),
            &identity,
            &dir,
            verifier,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            CoreServices {
                bounds: Bounds {
                    max_sessions: 4,
                    ..Bounds::default()
                },
                transcodes: Some(Arc::downgrade(&service)),
                ..Default::default()
            },
        )
        .unwrap();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        call(&core, &session, "server.hello", Some(hello())).unwrap();
        call(
            &core,
            &session,
            "library.create",
            Some(json!({"commandId": CommandId::from(Id::from_bytes([9;16]))})),
        )
        .unwrap();
        let mut params = json!({
            "type": "encode", "commandId": CommandId::from(Id::from_bytes([8; 16])),
            "profile": "passthrough-flac", "trackIds": [TrackId::from(Id::from_bytes([7; 16]))],
        });
        let started = call(&core, &session, "transcode.run", Some(params.clone())).unwrap();
        let id = &started["job"]["jobId"];
        // The kind an encode is stored as: what it does, under `transcode`.
        assert_eq!(started["job"]["kind"], "transcode.encode");
        call(
            &core,
            &session,
            "jobs.cancel",
            Some(json!({"commandId":CommandId::from(Id::from_bytes([4;16])),"jobId":id})),
        )
        .unwrap();
        drop(service);
        let replay = call(&core, &session, "transcode.run", Some(params.clone())).unwrap();
        assert_eq!(&replay["job"]["jobId"], id);
        assert_eq!(replay["job"]["state"], "canceled");
        params["profile"] = json!("missing");
        assert_eq!(
            call(&core, &session, "transcode.run", Some(params))
                .unwrap_err()
                .0,
            ErrorCode::IdempotencyMismatch
        );
    }

    #[cfg(not(feature = "transcode"))]
    #[test]
    fn transcode_off_refuses_fresh_command_as_not_built() {
        use ritornel_contract::TrackId;

        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let fresh = json!({
            "type": "encode",
            "commandId": CommandId::from(Id::from_bytes([1; 16])),
            "profile": "passthrough-flac",
            "trackIds": [TrackId::from(Id::from_bytes([2; 16]))],
        });
        let (code, details) = call(&core, &session, "transcode.run", Some(fresh)).unwrap_err();
        assert_eq!(code, ErrorCode::Unsupported);
        assert_eq!(details["reason"], "not_built");
    }

    #[cfg(not(feature = "transcode"))]
    #[test]
    fn transcode_off_replays_durable_commands() {
        use ritornel_contract::TrackId;
        use ritornel_contract::methods::{Method, TranscodeRun};
        use ritornel_contract::transcode::TranscodeRunParams;

        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let seeded_params = json!({
            "type": "encode",
            "commandId": CommandId::from(Id::from_bytes([8; 16])),
            "profile": "passthrough-flac",
            "trackIds": [TrackId::from(Id::from_bytes([7; 16]))],
        });
        let parsed: TranscodeRunParams = serde_json::from_value(seeded_params.clone()).unwrap();
        let cmd_id = parsed.command_id();
        let cmd = Command {
            id: cmd_id.into(),
            fingerprint: fingerprint::<TranscodeRun>(&parsed).unwrap(),
        };
        let (seeded, _) = core
            .with_stores(|stores| {
                stores
                    .server()
                    .start_job(
                        cmd,
                        TranscodeRun::NAME,
                        ritornel_engine::NewJob {
                            kind: ENCODE_JOB,
                            dedupe_key: Id::from(cmd_id).to_string(),
                            params_json: "{}".to_owned(),
                            target_kind: "server",
                            target: core.server_id,
                            session: session.public_id(),
                        },
                    )
                    .unwrap()
            })
            .unwrap();

        let replay = call(
            &core,
            &session,
            "transcode.run",
            Some(seeded_params.clone()),
        )
        .unwrap();
        assert_eq!(
            replay["job"]["jobId"],
            json!(ritornel_contract::JobId::from(seeded.public_id))
        );

        let mut mismatch = seeded_params;
        mismatch["profile"] = json!("opus-160");
        let (code, _) = call(&core, &session, "transcode.run", Some(mismatch)).unwrap_err();
        assert_eq!(code, ErrorCode::IdempotencyMismatch);
    }

    #[test]
    fn hello_logs_client_text_without_line_breaks_or_terminal_controls() {
        let (core, scratch) = core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let mut params = hello();
        params["name"] = json!("Jo's Mac\r\nforged");
        params["version"] = json!("1\u{1b}[31m\u{2028}\u{202e}");
        let events = crate::logs::tests::events(scratch.path(), || {
            call(&core, &session, "server.hello", Some(params)).unwrap();
        });
        let hello = events
            .iter()
            .find(|event| event["message"] == "hello")
            .unwrap();
        assert_eq!(hello["client"], r"Jo's Mac\r\nforged");
        assert_eq!(hello["client_version"], r"1\u{1b}[31m\u{2028}\u{202e}");
    }

    #[test]
    fn hello_answers_with_the_descriptor_and_the_sessions_permissions() {
        let (core, _scratch) = core();
        let session = core
            .open_session(SessionGrant::for_role(TokenRole::Guest))
            .unwrap();
        let descriptor = call(&core, &session, "server.hello", Some(hello())).unwrap();
        assert_eq!(
            descriptor,
            json!({
                "serverId": ServerId::from(core.server_id()),
                "name": "desk",
                "role": "unassigned",
                "revision": 1,
                "contractVersion": CONTRACT_VERSION,
                "minContractVersion": MIN_CONTRACT_VERSION,
                "capabilities": ["link"],
                "limits": {
                    "maxMessageBytes": 1_048_576,
                    "maxPageRows": 500,
                },
                "lists": serde_json::to_value(ListSupport::all()).unwrap(),
                "imageSizes": IMAGE_SIZES,
                "publicKey": core.public_key(),
                "permissions": ["library:read", "playback:control"],
                "tokenRole": "guest",
            })
        );
        assert!(session.greeted());
    }

    #[test]
    fn every_call_but_hello_is_refused_until_hello_has_succeeded() {
        let (core, _scratch) = core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        for method in METHODS.iter().filter(|row| row.name != "server.hello") {
            assert_eq!(
                call(&core, &session, method.name, None),
                Err((ErrorCode::Invalid, json!({ "reason": "hello_required" }))),
                "{}",
                method.name
            );
        }
        // A hello that is refused does not count.
        let mut wrong = hello();
        wrong["name"] = json!("");
        call(&core, &session, "server.hello", Some(wrong)).unwrap_err();
        call(&core, &session, "servers.list", None).unwrap_err();

        call(&core, &session, "server.hello", Some(hello())).unwrap();
        call(&core, &session, "servers.list", None).unwrap();
        // Saying hello again is answered again.
        call(&core, &session, "server.hello", Some(hello())).unwrap();
    }

    #[test]
    fn contract_12_hello_reports_the_supported_range() {
        let (core, _scratch) = core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let params = json!({
            "name": "legacy", "kind": "cli", "version": "0.1.0", "contractVersion": 12
        });
        assert_eq!(
            call(&core, &session, "server.hello", Some(params)),
            Err((
                ErrorCode::Unsupported,
                json!({
                    "contractVersion": CONTRACT_VERSION,
                    "minContractVersion": MIN_CONTRACT_VERSION
                })
            ))
        );
        assert!(!session.greeted());
    }

    #[test]
    fn hello_accepts_overlapping_contract_range_and_rejects_inverted_range() {
        let (core, _scratch) = core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let mut inverted = hello();
        inverted["minContractVersion"] = json!(CONTRACT_VERSION + 1);
        assert_eq!(
            call(&core, &session, "server.hello", Some(inverted))
                .unwrap_err()
                .0,
            ErrorCode::Invalid
        );
        let mut zero_floor = hello();
        zero_floor["minContractVersion"] = json!(0);
        assert_eq!(
            call(&core, &session, "server.hello", Some(zero_floor))
                .unwrap_err()
                .0,
            ErrorCode::Invalid
        );
        assert!(!session.greeted());

        let mut overlapping = hello();
        overlapping["contractVersion"] = json!(CONTRACT_VERSION + 1);
        overlapping["minContractVersion"] = json!(MIN_CONTRACT_VERSION);
        call(&core, &session, "server.hello", Some(overlapping)).unwrap();
        assert!(session.greeted());
    }

    #[test]
    fn hello_ignores_unknown_fields_across_ranges() {
        let (core, _scratch) = core();
        let ranges = [
            (CONTRACT_VERSION, MIN_CONTRACT_VERSION, true),
            (CONTRACT_VERSION + 1, MIN_CONTRACT_VERSION, true),
            (CONTRACT_VERSION + 2, CONTRACT_VERSION + 1, false),
            (MIN_CONTRACT_VERSION - 1, MIN_CONTRACT_VERSION - 1, false),
        ];
        for (version, floor, shared) in ranges {
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            let mut params = hello();
            params["contractVersion"] = json!(version);
            params["minContractVersion"] = json!(floor);
            params["futureField"] = json!(true);
            let answer = call(&core, &session, "server.hello", Some(params));
            if shared {
                answer.unwrap();
            } else {
                assert_eq!(answer.unwrap_err().0, ErrorCode::Unsupported, "{version}");
            }
            assert_eq!(session.greeted(), shared, "{version}");
        }
    }

    /// A newer client of a kind this server does not know is greeted, and
    /// the kind is logged as it came.
    #[test]
    fn hello_greets_a_client_of_a_kind_this_server_does_not_know() {
        let (core, scratch) = core();
        // One with a terminal's controls in it is greeted too, and logged escaped.
        for (kind, logged) in [("tv", "tv"), ("tv\u{1b}[31m", r"tv\u{1b}[31m")] {
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            let mut params = hello();
            params["kind"] = json!(kind);
            params["contractVersion"] = json!(CONTRACT_VERSION + 1);
            params["minContractVersion"] = json!(MIN_CONTRACT_VERSION);
            let events = crate::logs::tests::events(scratch.path(), || {
                call(&core, &session, "server.hello", Some(params)).unwrap();
            });
            assert!(session.greeted(), "{kind:?}");
            let hello_event = events.iter().rfind(|event| event["message"] == "hello");
            assert_eq!(hello_event.unwrap()["client_kind"], logged);
        }

        // It is held to the bounds a name is.
        for kind in [String::new(), "t".repeat(MAX_CLIENT_TEXT + 1)] {
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            let mut params = hello();
            params["kind"] = json!(kind);
            assert_eq!(
                call(&core, &session, "server.hello", Some(params)),
                Err((ErrorCode::Invalid, json!({ "field": "kind" })))
            );
            assert!(!session.greeted());
        }
    }

    #[test]
    fn a_method_the_server_does_not_have_is_unsupported() {
        let (core, _scratch) = core();
        for session in [
            core.open_session(SessionGrant::OWNER).unwrap(),
            greeted(&core, SessionGrant::OWNER),
        ] {
            assert_eq!(
                call(&core, &session, "weather.get", None),
                Err((ErrorCode::Unsupported, json!({})))
            );
        }
    }

    #[test]
    fn params_of_the_wrong_shape_are_invalid() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        for (method, params) in [
            ("server.hello", None),
            ("server.hello", Some(json!({ "name": "test" }))),
            (
                "server.hello",
                Some(
                    json!({ "name": "test", "kind": "toaster", "version": "1", "contractVersion": 0 }),
                ),
            ),
            ("server.status", Some(json!([]))),
            ("server.status", Some(json!(null))),
            ("servers.list", Some(json!("all"))),
            ("events.subscribe", None),
            ("events.subscribe", Some(json!({ "topics": "servers" }))),
            ("events.subscribe", Some(json!({ "topics": ["weather"] }))),
            ("events.subscribe", Some(json!([["servers"]]))),
            ("events.unsubscribe", Some(json!({}))),
            ("library.create", None),
            ("library.create", Some(json!({}))),
            ("library.create", Some(json!({ "commandId": "again" }))),
            ("library.create", Some(json!({ "commandId": 7 }))),
        ] {
            let refused = call(&core, &session, method, params.clone());
            assert!(
                matches!(refused, Err((ErrorCode::Invalid, _))),
                "{method} {params:?}: {refused:?}"
            );
        }
        // A topic the server does not have subscribes to nothing, even
        // beside one it has.
        call(
            &core,
            &session,
            "events.subscribe",
            Some(json!({ "topics": ["servers", "weather"] })),
        )
        .unwrap_err();
        assert_eq!(session.subscribe(&[]), []);
    }

    #[test]
    fn a_name_or_a_version_that_is_empty_or_too_long_is_invalid() {
        let (core, _scratch) = core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        for (field, text) in [
            ("name", String::new()),
            ("version", String::new()),
            ("name", "n".repeat(MAX_CLIENT_TEXT + 1)),
            ("version", "v".repeat(MAX_CLIENT_TEXT + 1)),
        ] {
            let mut wrong = hello();
            wrong[field] = json!(text);
            assert_eq!(
                call(&core, &session, "server.hello", Some(wrong)),
                Err((ErrorCode::Invalid, json!({ "field": field })))
            );
        }
        let mut longest = hello();
        longest["name"] = json!("\u{e9}".repeat(MAX_CLIENT_TEXT));
        call(&core, &session, "server.hello", Some(longest)).unwrap();
    }

    #[test]
    fn unknown_permission_is_never_granted() {
        let (core, _scratch) = core();
        let unknown = Permission::parse("mixes:write");
        let held = ritornel_contract::PermissionSet::from_slice(&[
            Permission::StatusRead,
            unknown.clone(),
        ]);
        let session = greeted(&core, SessionGrant::custom(None, held));
        assert_eq!(session.permissions().to_vec(), [Permission::StatusRead]);
        assert!(!session.has(&unknown));
        assert!(!session.has_all(std::slice::from_ref(&unknown)));
        assert!(!session.has_any(std::slice::from_ref(&unknown)));
        assert_eq!(
            call(&core, &session, "artists.list", None),
            Err((ErrorCode::Forbidden, json!({})))
        );
        // An owner may not hand on a permission this server does not know.
        let owner = greeted(&core, SessionGrant::for_role(TokenRole::Owner));
        call(&core, &owner, "library.create", Some(key(0xc1))).unwrap();
        let invite = |permissions: &[&str]| {
            let params = json!({ "routes": ["10.0.0.7:7400"], "permissions": permissions });
            call(&core, &owner, "link.invite", Some(params))
        };
        invite(&["library:read", "status:read"]).unwrap();
        let refused = invite(&["library:read", "status:read", "mixes:write"]);
        assert!(
            matches!(refused, Err((ErrorCode::Invalid, _))),
            "{refused:?}"
        );
    }

    #[test]
    fn scoped_sessions_can_only_call_methods_and_topics_within_their_permissions() {
        let (core, scratch) = core();
        let guest = greeted(&core, SessionGrant::for_role(TokenRole::Guest));
        assert_eq!(
            call(&core, &guest, "server.status", None),
            Err((ErrorCode::Forbidden, json!({})))
        );
        // A guest session may change nothing, and it is refused before
        // its params are looked at.
        for params in [None, Some(key(0xc0))] {
            assert_eq!(
                call(&core, &guest, "library.create", params),
                Err((ErrorCode::Forbidden, json!({})))
            );
        }
        assert_eq!(
            call(&core, &guest, "jobs.list", None),
            Err((ErrorCode::Forbidden, json!({})))
        );
        assert_eq!(
            call(
                &core,
                &guest,
                "events.subscribe",
                Some(json!({"topics":["library","jobs"]}))
            ),
            Err((ErrorCode::Forbidden, json!({})))
        );
        assert!(guest.subscribe(&[]).is_empty());
        assert!(!scratch.path().join("data/library.db").exists());
        call(&core, &guest, "servers.list", None).unwrap();
        call(
            &core,
            &guest,
            "events.subscribe",
            Some(json!({ "topics": ["servers"] })),
        )
        .unwrap();

        // A monitor session reads status and jobs, but not library catalog, settings, or paths.
        let monitor = greeted(&core, SessionGrant::for_role(TokenRole::Monitor));
        let status = call(&core, &monitor, "server.status", None).unwrap();
        assert!(status.get("logPath").is_none());
        assert_eq!(
            call(&core, &monitor, "server.settings", None),
            Err((ErrorCode::Forbidden, json!({})))
        );
        // A session with server:manage (without folders:manage) reads settings with backupDir redacted.
        let mgr = greeted(
            &core,
            SessionGrant::custom(
                None,
                ritornel_contract::PermissionSet::from_slice(&[Permission::ServerManage]),
            ),
        );
        let settings = call(&core, &mgr, "server.settings", None).unwrap();
        assert!(settings["backupDir"].get("value").is_none());
        assert_eq!(
            call(&core, &monitor, "artists.list", None),
            Err((ErrorCode::Forbidden, json!({})))
        );
        assert_eq!(
            call(
                &core,
                &monitor,
                "events.subscribe",
                Some(json!({ "topics": ["library"] }))
            ),
            Err((ErrorCode::Forbidden, json!({})))
        );
        call(
            &core,
            &monitor,
            "events.subscribe",
            Some(json!({ "topics": ["servers", "jobs"] })),
        )
        .unwrap();

        // Link-only methods are refused to non-peer sessions, even an owner.
        let owner = greeted(&core, SessionGrant::OWNER);
        for method in [
            "link.tracks",
            "link.copies",
            "link.observation",
            "link.event",
            "link.handoff",
            "link.ping",
        ] {
            assert_eq!(
                call(&core, &owner, method, None),
                Err((ErrorCode::Forbidden, json!({}))),
                "{method}"
            );
        }
    }

    #[test]
    fn the_status_reports_what_exists() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let status = call(&core, &session, "server.status", Some(json!({}))).unwrap();
        let free = status["freeDisk"]["dataBytes"].as_u64().unwrap();
        assert!(free > 0);
        assert_eq!(
            status,
            json!({
                "serverId": ServerId::from(core.server_id()),
                "name": "desk",
                "role": "unassigned",
                "versions": {
                    "server": env!("RITORNEL_VERSION_DISPLAY"),
                    "contract": CONTRACT_VERSION,
                    "sqlite": "3.54.1",
                    "serverSchema": ritornel_engine::SERVER_SCHEMA_VERSION,
                },
                // There is no library, so nothing is said of one.
                "freeDisk": { "dataBytes": free },
                "logPath": scratch.path().join("data").join("logs").to_str().unwrap(),
                "watch": {
                    "on": false,
                    "enabled": true,
                    "off": "this run of the server does not watch",
                    "folders": [],
                },
                // No backup folder is named, so there is no backup.
                "backup": {},
                // Nothing has stopped the record.
                "record": { "problems": [], "notes": [] },
            })
        );
    }

    /// A stored link session that names a permission this server does not
    /// know stops no start, and keeps the permissions it does know.
    #[test]
    fn core_starts_with_unknown_permission_in_link_session() {
        let scratch = crate::testing::Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store = ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
            .unwrap();
        let (identity, issued) = store.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let status_read = ritornel_contract::PermissionSet::from_slice(&[Permission::StatusRead]);
        for peer in [1, 2] {
            store
                .issue_link_session(
                    Id::from_bytes([peer; 16]),
                    [peer; 32],
                    "desk",
                    None,
                    status_read,
                )
                .unwrap();
        }
        let spoil = r#"UPDATE session SET permissions_json = '["status:read","mixes:write"]'
                       WHERE peer_server_uuid = ?1"#;
        let db = rusqlite::Connection::open(dir.server_db()).unwrap();
        assert_eq!(db.execute(spoil, [[1_u8; 16]]).unwrap(), 1);
        let core = Core::new(
            OpenedStores::new(store, None),
            &identity,
            &dir,
            verifier,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            CoreServices::default(),
        )
        .unwrap();
        let held = core
            .with_stores(|stores| stores.server().link_sessions())
            .unwrap()
            .unwrap();
        assert_eq!(held.len(), 2);
        assert!(
            held.iter()
                .all(|session| session.permissions == status_read)
        );
    }

    #[test]
    fn a_backup_that_failed_is_said_until_one_works_and_one_since_removed_is_no_backup() {
        let scratch = crate::testing::Scratch::new();
        let place = scratch.path().join("elsewhere");
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store = ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
            .unwrap();
        let (identity, issued) = store.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let core = Core::new(
            OpenedStores::new(store, None),
            &identity,
            &dir,
            verifier,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            CoreServices {
                bounds: Bounds {
                    max_sessions: 4,
                    ..Bounds::default()
                },
                backups: Some(crate::backup::Backups::new(Some(place.clone()))),
                ..Default::default()
            },
        )
        .unwrap();
        let session = greeted(&core, SessionGrant::OWNER);
        let status = || call(&core, &session, "server.status", Some(json!({}))).unwrap();

        // Its disk is not connected: refused, and said.
        let refused = call(&core, &session, "server.backup", Some(key(0xb1))).unwrap_err();
        assert_eq!(refused.0, ErrorCode::Unavailable);
        let backup = status()["backup"].clone();
        assert!(
            backup["failed"]["message"]
                .as_str()
                .unwrap()
                .contains("is not there"),
            "{backup}"
        );
        assert!(backup.get("last").is_none(), "{backup}");

        // Connected: taken, and the failure is over.
        std::fs::create_dir(&place).unwrap();
        let taken = call(&core, &session, "server.backup", Some(key(0xb2))).unwrap();
        let backup = status()["backup"].clone();
        assert!(backup.get("failed").is_none(), "{backup}");
        assert_eq!(backup["last"]["path"], taken["backup"]["path"]);
        assert_eq!(backup["last"]["present"], true);

        // Removed since: there is no backup.
        std::fs::remove_dir_all(taken["backup"]["path"].as_str().unwrap()).unwrap();
        assert_eq!(status()["backup"]["last"]["present"], false);

        // The folder handed to another data directory: refused, and said.
        std::fs::write(
            place.join(crate::backup::OWNER_FILE),
            format!("{}\n", scratch.path().join("another").display()),
        )
        .unwrap();
        let refused = call(&core, &session, "server.backup", Some(key(0xb3))).unwrap_err();
        assert_eq!(refused.0, ErrorCode::Unavailable);
        assert_eq!(refused.1["reason"], "backup_place_foreign");
        let backup = status()["backup"].clone();
        assert!(
            backup["failed"]["message"]
                .as_str()
                .unwrap()
                .contains("holds the backups of the data directory"),
            "{backup}"
        );

        // A folder whose owner is in doubt: refused, and said.
        std::fs::write(place.join(crate::backup::OWNER_FILE), "relative/data\n").unwrap();
        let refused = call(&core, &session, "server.backup", Some(key(0xb4))).unwrap_err();
        assert_eq!(refused.0, ErrorCode::Unavailable);
        assert_eq!(refused.1["reason"], "backup_place_unclear");
        assert!(
            status()["backup"]["failed"]["message"]
                .as_str()
                .unwrap()
                .contains("cannot tell whose backups"),
        );
    }

    #[test]
    fn dismissing_with_a_library_answers_the_record_and_again_changes_nothing() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        call(&core, &session, "library.create", Some(key(0xc1))).unwrap();
        for _ in 0..2 {
            let dismissed = call(&core, &session, "health.dismiss", Some(key(0xd2))).unwrap();
            assert_eq!(dismissed["record"], json!({ "problems": [], "notes": [] }));
        }
    }

    #[test]
    fn dismissing_with_no_library_changes_nothing_and_answers_the_record() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let dismissed = call(&core, &session, "health.dismiss", Some(key(0xd1))).unwrap();
        assert_eq!(dismissed["record"], json!({ "problems": [], "notes": [] }));
    }

    /// The params of a command with this byte for every byte of its key.
    fn key(byte: u8) -> Value {
        json!({ "commandId": CommandId::from(Id::from_bytes([byte; 16])) })
    }

    #[test]
    fn creating_a_library_makes_this_server_its_hub() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let created = call(&core, &session, "library.create", Some(key(0xc0))).unwrap();
        let library_id = created["libraryId"].as_str().unwrap().to_owned();
        assert_eq!(
            created,
            json!({
                "commandId": "command_c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0",
                "status": "done",
                "libraryRevision": 1,
                "libraryId": library_id,
            })
        );
        assert_eq!(library_id.len(), "library_".len() + 32);

        // The status says what now exists, and the descriptor and the list
        // of servers say the role.
        let status = call(&core, &session, "server.status", None).unwrap();
        assert_eq!(status["role"], "hub");
        assert_eq!(
            status["versions"],
            json!({
                "server": env!("RITORNEL_VERSION_DISPLAY"),
                "contract": CONTRACT_VERSION,
                "sqlite": "3.54.1",
                "serverSchema": ritornel_engine::SERVER_SCHEMA_VERSION,
                "librarySchema": ritornel_engine::LIBRARY_SCHEMA_VERSION,
            })
        );
        assert_eq!(
            status["library"],
            json!({ "libraryId": library_id, "revision": 1 })
        );
        assert_eq!(core.public_descriptor(None).role, ServerRole::Hub);
        let list = call(&core, &session, "servers.list", None).unwrap();
        assert_eq!(list["servers"][0]["role"], "hub");
        assert_eq!(list["servers"][0]["revision"], 2);

        // The library is a file only the OS user can read.
        let library_db = scratch.path().join("data/library.db");
        crate::platform::assert_private_mode(&library_db);
    }

    #[test]
    fn identity_review_reads_the_library() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let refused = call(&core, &session, "ops.identityReview", None).unwrap_err();
        assert_eq!(refused.0, ErrorCode::Unavailable);

        call(&core, &session, "library.create", Some(key(0xc0))).unwrap();
        let review = call(&core, &session, "ops.identityReview", None).unwrap();
        assert_eq!(review["reviews"], json!([]));
    }

    #[test]
    fn a_hub_renamed_while_it_runs_keeps_the_librarys_registry_in_step() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        call(&core, &session, "library.create", Some(key(0xc0))).unwrap();
        let registry = || -> (String, i64) {
            rusqlite::Connection::open(scratch.path().join("data/library.db"))
                .unwrap()
                .query_row(
                    "SELECT name, (SELECT rev FROM library_meta)
                     FROM server WHERE public_uuid = ?1",
                    [core.server_id().as_bytes()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
        };
        assert_eq!(registry(), ("desk".to_owned(), 1));

        core.rename("attic").unwrap();
        assert_eq!(registry(), ("attic".to_owned(), 2));
        // The same name again leaves the library's revision as it was.
        core.rename("attic").unwrap();
        assert_eq!(registry(), ("attic".to_owned(), 2));

        // A registry that cannot be written: the rename says so, and the
        // name is stored and sent all the same. The same name again, once
        // it can be written, catches the registry up.
        let library_db = || rusqlite::Connection::open(scratch.path().join("data/library.db"));
        library_db()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER refuse_rename BEFORE UPDATE ON server
                 BEGIN SELECT RAISE(ABORT, 'refused'); END",
            )
            .unwrap();
        assert!(matches!(core.rename("cellar"), Err(Error::Library(_))));
        let list = call(&core, &session, "servers.list", None).unwrap();
        assert_eq!(list["servers"][0]["name"], "cellar");
        assert_eq!(registry(), ("attic".to_owned(), 2));
        library_db()
            .unwrap()
            .execute_batch("DROP TRIGGER refuse_rename")
            .unwrap();
        core.rename("cellar").unwrap();
        assert_eq!(registry(), ("cellar".to_owned(), 3));
    }

    #[test]
    fn a_command_sent_again_gets_its_first_answer_and_another_is_refused() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let created = call(&core, &session, "library.create", Some(key(0xc0))).unwrap();

        // The same key: the same receipt, from another session too, and
        // nothing is created a second time.
        let other = greeted(&core, SessionGrant::OWNER);
        for session in [&session, &other] {
            assert_eq!(
                call(&core, session, "library.create", Some(key(0xc0))).unwrap(),
                created
            );
        }

        // Another key is another command, and this server has its library.
        assert_eq!(
            call(&core, &session, "library.create", Some(key(0xc1))),
            Err((
                ErrorCode::Conflict,
                json!({ "libraryId": created["libraryId"] })
            ))
        );
        let status = call(&core, &session, "server.status", None).unwrap();
        assert_eq!(status["library"]["libraryId"], created["libraryId"]);
        assert_eq!(status["library"]["revision"], 1);
    }

    /// Leaves what `library.create` under the key `byte` does when it stops
    /// after `library.db` is written and before `server.db` claims it.
    fn interrupt_creation(core: &Core, session: &Session, byte: u8) -> Id {
        let command_id = Id::from_bytes([byte; 16]);
        let params = LibraryCreateParams {
            command_id: command_id.into(),
        };
        let request = command_write::<LibraryCreate>(params.command_id, &params, session).unwrap();
        let path = core.dir.private_library_db().unwrap();
        let (library, _) = core
            .with_stores(|stores| {
                core.write_library(stores, &path, request, command_id)
                    .unwrap()
            })
            .unwrap();
        assert_eq!(stored_library(core), (Role::Unassigned, None));
        library.library_id()
    }

    fn stored_library(core: &Core) -> (Role, Option<Id>) {
        let identity = core
            .with_stores(|stores| stores.server.identity().unwrap().unwrap())
            .unwrap();
        (identity.role, identity.library_id)
    }

    #[test]
    fn interrupted_creation_is_finished_by_its_own_command() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let left = interrupt_creation(&core, &session, 0xc0);
        let before = core.topology_generation();

        let created = call(&core, &session, "library.create", Some(key(0xc0))).unwrap();
        let library_id = ritornel_contract::LibraryId::from(left).to_string();
        assert_eq!(
            created,
            json!({
                "commandId": CommandId::from(Id::from_bytes([0xc0; 16])),
                "status": "done",
                "libraryRevision": 1,
                "libraryId": library_id,
            })
        );
        assert_eq!(stored_library(&core), (Role::Hub, Some(left)));
        assert_eq!(core.public_descriptor(None).role, ServerRole::Hub);
        assert_eq!(core.topology_generation(), before + 1);
        let status = call(&core, &session, "server.status", None).unwrap();
        assert_eq!(status["library"]["libraryId"], library_id);
        assert_eq!(status["library"]["revision"], 1);
        // It is mounted: sent once more, it answers from there.
        assert_eq!(
            call(&core, &session, "library.create", Some(key(0xc0))).unwrap(),
            created
        );
        assert_eq!(core.topology_generation(), before + 1);
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn interrupted_creation_refuses_another_command() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let left = interrupt_creation(&core, &session, 0xc0);
        let library_db = core.dir.library_db();
        let wal_path = core.dir.root().join("library.db-wal");
        let snapshot = || {
            (
                std::fs::read(&library_db).unwrap(),
                std::fs::read(&wal_path).ok(),
                dir_entries(core.dir.root()),
                core.topology_generation(),
            )
        };
        let before = snapshot();

        let library_id = ritornel_contract::LibraryId::from(left).to_string();
        assert_eq!(
            call(&core, &session, "library.create", Some(key(0xc1))),
            Err((ErrorCode::Conflict, json!({ "libraryId": library_id })))
        );
        assert_eq!(stored_library(&core), (Role::Unassigned, None));
        assert_eq!(core.public_descriptor(None).role, ServerRole::Unassigned);
        assert_eq!(snapshot(), before);

        // Even when the unclaimed file is cleanly closed in rollback-journal
        // (`DELETE`) mode, a refused command leaves bytes and directory entries
        // untouched without switching to WAL or creating sidecars.
        {
            let conn = rusqlite::Connection::open(&library_db).unwrap();
            conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
        }
        assert_eq!(&std::fs::read(&library_db).unwrap()[18..20], &[1, 1]);
        let before_delete = snapshot();
        assert!(!wal_path.exists());
        assert!(!core.dir.root().join("library.db-shm").exists());
        assert_eq!(
            call(&core, &session, "library.create", Some(key(0xc2))),
            Err((ErrorCode::Conflict, json!({ "libraryId": library_id })))
        );
        assert_eq!(snapshot(), before_delete);

        // Its own command still finishes it.
        call(&core, &session, "library.create", Some(key(0xc0))).unwrap();
        assert_eq!(stored_library(&core), (Role::Hub, Some(left)));
    }

    #[cfg(unix)]
    #[test]
    fn library_create_handles_double_slash_unix_data_dir() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path().join("data");
        let doubled = std::path::PathBuf::from(format!("/{}", base.display()));
        assert!(doubled.to_str().unwrap().starts_with("//"));
        let dir = crate::data_dir::DataDir::prepare(doubled).unwrap();
        let server =
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap();
        let (identity, issued) = server.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&server, &dir.credential(), issued).unwrap();
        let core = Core::new(
            OpenedStores::new(server, None),
            &identity,
            &dir,
            verifier,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            CoreServices::default(),
        )
        .unwrap();
        let session = greeted(&core, SessionGrant::OWNER);
        let created = call(&core, &session, "library.create", Some(key(0xc0))).unwrap();
        assert_eq!(
            call(&core, &session, "library.create", Some(key(0xc0))).unwrap(),
            created
        );
        let meta = LibraryStore::check(&dir.library_db(), core.server_id()).unwrap();
        assert_eq!(
            ritornel_contract::LibraryId::from(meta.library_id).to_string(),
            created["libraryId"].as_str().unwrap()
        );
    }

    #[test]
    fn adding_a_folder_again_answers_from_its_receipt_and_another_folder_under_its_key_is_refused()
    {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        call(&core, &session, "library.create", Some(key(0xc0))).unwrap();
        let music = scratch.path().join("music");
        std::fs::create_dir(&music).unwrap();
        let add = |name: &str| {
            let mut params = key(0xc1);
            params["name"] = json!(name);
            params["path"] = json!(music.to_str().unwrap());
            call(&core, &session, "sources.add", Some(params))
        };
        let added = add("music").unwrap();

        // Sent again once the disk is gone, as after an answer that was
        // lost: the answer it had.
        std::fs::remove_dir(&music).unwrap();
        assert_eq!(add("music"), Ok(added));

        // The same key for another root is refused as that, and leaves no
        // root behind.
        std::fs::create_dir(&music).unwrap();
        let (code, _) = add("records").unwrap_err();
        assert_eq!(code, ErrorCode::IdempotencyMismatch);
        let roots = core
            .with_stores(|stores| stores.server().roots().unwrap())
            .unwrap();
        assert_eq!(roots.len(), 1, "{roots:?}");
    }

    /// What an app does with the first folder on a server with no library:
    /// refused as having none, with nothing written, it makes the library
    /// and sends the same command again.
    #[test]
    fn a_folder_refused_for_want_of_a_library_is_added_once_there_is_one() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let music = scratch.path().join("music");
        std::fs::create_dir(&music).unwrap();
        let mut params = key(0xc1);
        params["name"] = json!("music");
        params["path"] = json!(music.to_str().unwrap());
        let refused = call(&core, &session, "sources.add", Some(params.clone())).unwrap_err();
        assert_eq!(
            refused,
            (ErrorCode::Unavailable, json!({ "reason": "no_library" }))
        );
        let roots = core
            .with_stores(|stores| stores.server().roots().unwrap())
            .unwrap();
        assert!(roots.is_empty(), "{roots:?}");

        call(&core, &session, "library.create", Some(key(0xc0))).unwrap();
        let added = call(&core, &session, "sources.add", Some(params)).unwrap();
        assert_eq!(added["source"]["name"], "music");
        assert_eq!(added["source"]["path"], music.to_str().unwrap());
        // The library is in the server's data folder, and nothing was
        // written in the music folder, which is only read.
        assert!(scratch.path().join("data/library.db").exists());
        assert_eq!(std::fs::read_dir(&music).unwrap().count(), 0);
    }

    #[test]
    fn becoming_a_hub_is_sent_to_the_sessions_that_subscribed() {
        let (core, _scratch) = core();
        let subscribed = greeted(&core, SessionGrant::OWNER);
        let subscribe = Some(json!({ "topics": ["servers"] }));
        call(&core, &subscribed, "events.subscribe", subscribe).unwrap();

        let creator = greeted(&core, SessionGrant::OWNER);
        call(&core, &creator, "library.create", Some(key(0xc0))).unwrap();
        let Some(Frame::Notification(sent)) = now(subscribed.next()) else {
            panic!("an event was queued");
        };
        let event = sent.params.unwrap();
        assert_eq!(
            (
                &event["topic"],
                &event["server"]["role"],
                &event["server"]["revision"]
            ),
            (&json!("servers"), &json!("hub"), &json!(2))
        );

        // A command that is answered from its receipt changed nothing, so
        // it sends nothing.
        call(&core, &creator, "library.create", Some(key(0xc0))).unwrap();
        subscribed.reply(marker());
        assert_eq!(now(subscribed.next()), Some(marker()));
    }

    #[test]
    fn a_jobs_end_is_not_undone_by_an_older_copy_sent_after_it() {
        let (core, _scratch) = core();
        let subscribed = greeted(&core, SessionGrant::OWNER);
        let subscribe = Some(json!({ "topics": ["jobs"] }));
        call(&core, &subscribed, "events.subscribe", subscribe).unwrap();
        let (queued, running) = core
            .with_stores(|stores| {
                let cmd = Command {
                    id: Id::from_bytes([0xd1; 16]),
                    fingerprint: Fingerprint::of("test.scan", b"{}"),
                };
                let new = ritornel_engine::NewJob {
                    kind: "scan",
                    dedupe_key: "music".into(),
                    target_kind: "source",
                    target: Id::from_bytes([1; 16]),
                    params_json: "{}".into(),
                    session: None,
                };
                let (queued, _) = stores.server.start_job(cmd, "test.scan", new).unwrap();
                let running = stores
                    .server
                    .claim_job(Id::from_bytes([2; 16]))
                    .unwrap()
                    .unwrap();
                (queued, running)
            })
            .unwrap();
        let sent = |session: &Session| {
            let Some(Frame::Notification(sent)) = now(session.next()) else {
                panic!("an event was queued");
            };
            sent.params.unwrap()["job"]["state"].clone()
        };

        core.publish_job(&running);
        core.publish_job(&queued);
        assert_eq!(sent(&subscribed), json!("running"));

        let ended = core
            .with_stores(|stores| {
                stores
                    .server
                    .finish_job(queued.id, ritornel_engine::JobState::Canceled, None)
                    .unwrap()
            })
            .unwrap();
        // A late snapshot is already stale before the worker sends the end.
        core.publish_job(&queued);
        subscribed.reply(marker());
        assert_eq!(now(subscribed.next()), Some(marker()));

        core.publish_job(&ended);
        core.publish_job(&queued);
        assert_eq!(sent(&subscribed), json!("canceled"));
        core.publish_job(&queued);
        subscribed.reply(marker());
        assert_eq!(now(subscribed.next()), Some(marker()));
    }

    #[test]
    fn a_library_file_that_is_another_servers_stops_one_being_created_over_it() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        // A library.db that names some other server as its hub.
        let library_db = scratch.path().join("data/library.db");
        let other = ServerIdentity {
            server_id: Id::from_bytes([0x22; 16]),
            public_key: [0; 32],
            name: "attic".to_owned(),
            role: Role::Hub,
            library_id: None,
            created_at_ms: 0,
        };
        let request = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (theirs, _) = LibraryStore::create(
            &library_db,
            &other,
            request,
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        theirs.close().unwrap();
        // Match a `VACUUM INTO` backup snapshot (rollback journal mode `[1, 1]`).
        {
            let conn = rusqlite::Connection::open(&library_db).unwrap();
            conn.execute_batch("PRAGMA journal_mode = DELETE;").unwrap();
        }
        let before = std::fs::read(&library_db).unwrap();
        assert_eq!(&before[18..20], &[1, 1]);
        let before_entries = dir_entries(core.dir.root());

        assert_eq!(
            call(&core, &session, "library.create", Some(key(0xc0))),
            Err((ErrorCode::Conflict, json!({})))
        );
        assert_eq!(std::fs::read(&library_db).unwrap(), before);
        assert_eq!(dir_entries(core.dir.root()), before_entries);
        let status = call(&core, &session, "server.status", None).unwrap();
        assert_eq!(status["role"], "unassigned");
        assert_eq!(status.get("library"), None);
    }

    #[test]
    fn the_list_of_servers_is_this_server() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        assert_eq!(
            call(&core, &session, "servers.list", None).unwrap(),
            json!({ "servers": [{
                "serverId": ServerId::from(core.server_id()),
                "name": "desk",
                "role": "unassigned",
                "isThisServer": true,
                "reachable": true,
                "revision": 1,
            }] })
        );
    }

    #[tokio::test]
    async fn a_slow_hub_gets_a_fresh_snapshot_when_the_player_feed_overflows() {
        use ritornel_client::Client;
        use ritornel_contract::LinkPlayerEvent;
        use std::time::Duration;
        let (core, _scratch) = core();
        with_player(&core);
        let session = greeted(&core, SessionGrant::OWNER);
        let (out, mut requests) = tokio::sync::mpsc::channel(1);
        let (replies, incoming) = tokio::sync::mpsc::channel(1);
        let client = Client::over_memory(out, incoming);
        let hub = async {
            for (index, topic) in ["playback", "queue", "playback", "queue"]
                .into_iter()
                .enumerate()
            {
                let frame: Value = serde_json::from_str(&requests.recv().await.unwrap()).unwrap();
                assert_eq!(frame["params"]["topic"], topic);
                if index == 0 {
                    let mut change = key(0xc5);
                    change["volume"] = json!(0.29);
                    call(&core, &session, "playback.set", Some(change)).unwrap();
                    // Hold the response until the state change has fallen out of the live buffer.
                    for _ in 0..80 {
                        core.publish_player_event(
                            None,
                            LinkPlayerEvent::Began {
                                track_id: (Id::from_bytes([5; 16])).into(),
                                duration_ms: 1000,
                            },
                        );
                    }
                }
                if index == 2 {
                    assert_eq!(frame["params"]["state"]["volume"], 0.29);
                }
                replies
                    .send(json!({"jsonrpc":"2.0","id":frame["id"],"result":{}}).to_string())
                    .await
                    .unwrap();
            }
        };
        tokio::select! {
            () = hub => (),
            result = crate::uplink::send_player_events(&core,&client, Duration::from_secs(5)) => panic!("feed ended: {result:?}"),
        }
    }

    #[test]
    fn a_server_with_a_player_says_so_and_one_without_refuses_the_players_calls() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::for_role(TokenRole::Guest));
        assert_eq!(
            call(&core, &session, "playback.get", None),
            Err((ErrorCode::Unsupported, json!({"reason":"no_player"})))
        );
        with_player(&core);
        assert_eq!(
            core.public_descriptor(None).capabilities,
            ["link", "playback"]
        );
        // Controlling playback is open to a limited session.
        let state = call(&core, &session, "playback.get", None).unwrap();
        assert_eq!(
            (&state["status"], &state["output"]["name"]),
            (&json!("stopped"), &json!("null"))
        );
        let paused = call(&core, &session, "playback.pause", Some(key(0xc5))).unwrap();
        assert_eq!(paused["commandId"], key(0xc5)["commandId"]);
    }

    /// Gives the core a library of these fixtures, scanned, and a player
    /// playing them. Their entries, in queue order.
    pub(super) fn playing(
        core: &Core,
        session: &Session,
        scratch: &Path,
        files: &[&str],
    ) -> Vec<Id> {
        call(core, session, "library.create", Some(key(0xd0))).unwrap();
        let music = scratch.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let fixtures = Path::new("../../fixtures/audio");
        for file in files {
            std::fs::copy(fixtures.join(file), music.join(file)).unwrap();
        }
        let added = call(
            core,
            session,
            "sources.add",
            Some(json!({
                "commandId": CommandId::from(Id::from_bytes([0xd1; 16])),
                "name": "Music",
                "path": music.display().to_string(),
            })),
        )
        .unwrap();
        let source = added["source"]["sourceId"].as_str().unwrap();
        let scan = json!({
            "commandId": CommandId::from(Id::from_bytes([0xd2; 16])),
            "sourceId": source,
        });
        call(core, session, "library.scan", Some(scan)).unwrap();
        core.with_library(|server, library| {
            let job = server
                .claim_job(Id::from_bytes([0xd3; 16]))
                .unwrap()
                .unwrap();
            let row = job.id;
            ritornel_engine::run_scan(
                job,
                server,
                library,
                ritornel_engine::ScanSettings::default(),
            )
            .unwrap();
            server
                .finish_job(row, ritornel_engine::JobState::Succeeded, None)
                .unwrap();
        });
        with_player(core);
        let path = json!({ "path": music.display().to_string() });
        let found = call(core, session, "sources.items", Some(path)).unwrap();
        let ids: Vec<Value> = found["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|track| track["trackId"].clone())
            .collect();
        assert_eq!(ids.len(), files.len(), "{found}");
        let play = json!({
            "commandId": CommandId::from(Id::from_bytes([0xd4; 16])),
            "source": { "type": "tracks", "trackIds": ids },
        });
        call(core, session, "playback.play", Some(play)).unwrap();
        let window = json!({ "limit": 10 });
        let queue = call(core, session, "queue.window", Some(window)).unwrap();
        queue["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                let entry = entry["entryId"].as_str().unwrap();
                entry
                    .parse::<ritornel_contract::QueueEntryId>()
                    .unwrap()
                    .into()
            })
            .collect()
    }

    /// A next that names the entry it was asked from does nothing once the
    /// player has moved on from it, so a late one cannot skip two.
    #[cfg(feature = "media-session")]
    #[test]
    fn a_media_next_from_an_entry_the_player_has_left_skips_nothing() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let files = ["a.flac", "b.flac", "b.compilation.flac"];
        let entries = playing(&core, &session, scratch.path(), &files);
        let on = || {
            let state = call(&core, &session, "playback.get", None).unwrap();
            let entry = state["entryId"].as_str().unwrap();
            let entry: Id = entry
                .parse::<ritornel_contract::QueueEntryId>()
                .unwrap()
                .into();
            (entry, state["status"].clone())
        };
        assert_eq!(on(), (entries[0], json!("playing")));
        core.media_key(crate::media_session::Key::NextFrom(entries[0]));
        assert_eq!(on(), (entries[1], json!("playing")));
        core.media_key(crate::media_session::Key::NextFrom(entries[0]));
        assert_eq!(on(), (entries[1], json!("playing")));
    }

    /// `playIfEmpty` plays an empty queue, decided as the server adds, and
    /// never replaces one that has anything in it.
    #[test]
    fn an_add_that_plays_if_empty_plays_an_empty_queue_and_adds_to_any_other() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        playing(&core, &session, scratch.path(), &["a.flac", "b.flac"]);
        let queue = call(&core, &session, "queue.window", None).unwrap();
        let tracks: Vec<Value> = queue["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["track"]["trackId"].clone())
            .collect();
        let mut clear = key(0xe0);
        clear["type"] = json!("clear");
        call(&core, &session, "queue.edit", Some(clear)).unwrap();
        let add = |byte: u8, track: &Value| {
            let params = json!({
                "type": "add",
                "commandId": CommandId::from(Id::from_bytes([byte; 16])),
                "source": { "type": "tracks", "trackIds": [track] },
                "place": { "type": "next" },
                "playIfEmpty": true,
            });
            call(&core, &session, "queue.edit", Some(params)).unwrap();
            call(&core, &session, "playback.get", None).unwrap()
        };
        let first = add(0xe1, &tracks[0]);
        assert_eq!(
            (&first["status"], &first["queueLength"]),
            (&json!("playing"), &json!(1))
        );
        let second = add(0xe2, &tracks[1]);
        assert_eq!(
            (
                &second["status"],
                &second["queueLength"],
                &second["entryId"]
            ),
            (&json!("playing"), &json!(2), &first["entryId"])
        );
    }

    /// A tick sends what it did while it still holds the player, so that
    /// a command carried out just after it cannot be sent first and then be
    /// overtaken by the tick's older state.
    #[test]
    fn a_tick_sends_what_it_did_before_a_command_can_change_the_player() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        playing(&core, &session, scratch.path(), &["a.flac"]);
        let topics = json!({ "topics": ["playback", "progress"] });
        call(&core, &session, "events.subscribe", Some(topics)).unwrap();
        // sleep: long enough for the tick to have something to say. Longer
        // on a slow machine only gives it more.
        std::thread::sleep(Duration::from_millis(1_100));

        std::thread::scope(|threads| {
            // Nothing can be sent while this is held: the tick waits to send.
            let sending = lock(&core.sessions);
            let ticking = threads.spawn(|| core.tick_player(&core.own).unwrap());
            let deadline = Instant::now() + Duration::from_secs(60);
            while !core.own.is_held() {
                assert!(Instant::now() < deadline, "the tick never took the player");
                std::thread::yield_now();
            }
            // sleep: a chance for the tick to let go of the player, which it
            // must not take.
            std::thread::sleep(Duration::from_millis(200));
            // It holds the player while it waits, so no command comes between.
            assert!(core.own.is_held());
            let pausing = threads.spawn(|| {
                call(&core, &session, "playback.pause", Some(key(0xd5))).unwrap();
            });
            drop(sending);
            ticking.join().unwrap();
            pausing.join().unwrap();
        });
        // The newest state is the last one sent.
        let newest = call(&core, &session, "playback.get", None).unwrap();
        let last = session
            .drain()
            .into_iter()
            .filter_map(|frame| match frame {
                Frame::Notification(note) => note.params,
                _ => None,
            })
            .rfind(|event| event["topic"] == "playback")
            .unwrap();
        assert_eq!(last["state"], newest);
    }

    /// The states sent to `session` on the `playback` topic since it last
    /// looked.
    fn playback_said(session: &Session) -> Vec<Value> {
        session
            .drain()
            .into_iter()
            .filter_map(|frame| match frame {
                Frame::Notification(note) => note.params,
                _ => None,
            })
            .filter(|event| event["topic"] == "playback")
            .map(|event| event["state"].clone())
            .collect()
    }

    /// A skip that fails after letting go of the track says at once that
    /// the player paused, and a second call that fails loses none of it.
    #[test]
    fn failed_skip_says_paused_at_once() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let entries = playing(&core, &session, scratch.path(), &["a.flac", "b.flac"]);
        // The next song cannot open, and its entry cannot be marked.
        std::fs::remove_file(scratch.path().join("music/b.flac")).unwrap();
        core.with_stores(|stores| {
            stores.server().transact(|transaction, _, _| {
                Ok(transaction.execute_batch(
                    "CREATE TEMP TRIGGER refuse_mark BEFORE UPDATE OF failed_reason
                     ON queue_entry BEGIN SELECT RAISE(ABORT, 'refused'); END",
                )?)
            })
        })
        .unwrap()
        .unwrap();
        let topics = json!({ "topics": ["playback"] });
        call(&core, &session, "events.subscribe", Some(topics)).unwrap();
        let skip = json!({
            "commandId": CommandId::from(Id::from_bytes([0xd6; 16])),
            "fromEntryId": ritornel_contract::QueueEntryId::from(entries[0]),
            "direction": "next",
        });
        assert!(call(&core, &session, "playback.skip", Some(skip)).is_err());
        let said = playback_said(&session);
        let paused = said.last().expect("the pause was never said");
        assert_eq!(paused["status"], json!("paused"));

        let resume = Some(key(0xd7));
        assert!(call(&core, &session, "playback.resume", resume).is_err());
        let state = call(&core, &session, "playback.get", None).unwrap();
        let said = playback_said(&session);
        assert_eq!(said.last().unwrap_or(paused), &state);
    }

    /// Leaving the library stops the player and says so, even when the
    /// player cannot then forget its listener.
    #[test]
    fn failed_leave_library_says_stopped() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        playing(&core, &session, scratch.path(), &["a.flac"]);
        core.with_stores(|stores| {
            stores.server().transact(|transaction, _, _| {
                Ok(transaction.execute_batch(
                    "CREATE TEMP TRIGGER refuse_forget BEFORE UPDATE OF listener_uuid
                     ON playback_session BEGIN SELECT RAISE(ABORT, 'refused'); END",
                )?)
            })
        })
        .unwrap()
        .unwrap();
        let topics = json!({ "topics": ["playback"] });
        call(&core, &session, "events.subscribe", Some(topics)).unwrap();

        let left = core
            .with_stores(|s| core.leave_library(s.server(), Id::from_bytes([1; 16]), || Ok(())));
        assert!(left.unwrap().is_err());

        let said = playback_said(&session);
        let stopped = said.last().expect("the stop was never said");
        assert_eq!(stopped["status"], json!("stopped"));
        let state = call(&core, &session, "playback.get", None).unwrap();
        assert_eq!(&state, stopped);
    }

    /// A resume that finds the output will not open, and then cannot save
    /// where the player waits, says what is wrong with the output.
    #[test]
    fn failed_resume_says_output_problem() {
        use ritornel_playback::{LocalAudioBackend, Output, OutputOpener, RenderError};
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        playing(&core, &session, scratch.path(), &["a.flac"]);
        call(&core, &session, "playback.stop", Some(key(0xd8))).unwrap();
        let refused = OutputOpener::new(|_, _, _| {
            let reason = ritornel_contract::OutputProblemReason::Unreachable;
            Err(RenderError::output(
                reason,
                None,
                "the device does not answer",
            ))
        });
        let output = LocalAudioBackend::new(Output::Null { speed: 1 }).with_opener(Some(refused));
        crate::testing::with_output(&core, output);
        core.with_stores(|stores| {
            stores.server().transact(|transaction, _, _| {
                Ok(transaction.execute_batch(
                    "CREATE TEMP TRIGGER refuse_place BEFORE UPDATE OF position_ms
                     ON playback_session BEGIN SELECT RAISE(ABORT, 'refused'); END",
                )?)
            })
        })
        .unwrap()
        .unwrap();
        let topics = json!({ "topics": ["playback"] });
        call(&core, &session, "events.subscribe", Some(topics)).unwrap();

        assert!(call(&core, &session, "playback.resume", Some(key(0xd9))).is_err());

        let said = playback_said(&session);
        let state = said.last().expect("the output problem was never said");
        assert_eq!(state["status"], json!("paused"));
        assert!(!state["output"]["problem"].is_null(), "{state}");
    }

    /// A call that pauses the player without saying so and then fails is
    /// said to have paused it, as a new revision that clients take.
    #[test]
    fn failed_call_that_paused_says_so() {
        let (core, scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        playing(&core, &session, scratch.path(), &["a.flac"]);
        let before = call(&core, &session, "playback.get", None).unwrap();
        assert_eq!(before["status"], json!("playing"));
        let topics = json!({ "topics": ["playback"] });
        call(&core, &session, "events.subscribe", Some(topics)).unwrap();
        let handles = core.store_handles().unwrap();
        let guard = core.own.lock_player().unwrap();
        // Shutting down pauses where it is and says nothing of it.
        let failed = core.with_player(guard, &handles, &core.own, |player, server, _| {
            player.shutdown(server)?;
            Err::<((), _), _>(ritornel_engine::Error::Invalid("refused after pausing"))
        });
        assert!(failed.is_err());
        let said = playback_said(&session);
        let paused = said.last().expect("the pause was never said");
        assert_eq!(paused["status"], json!("paused"));
        let revision = |state: &Value| state["revision"].as_u64().unwrap();
        assert!(revision(paused) > revision(&before));
    }

    #[tokio::test]
    async fn every_method_in_the_table_has_a_handler() {
        let (core, _scratch) = core();
        with_player(&core);
        let session = greeted(&core, SessionGrant::OWNER);
        for method in METHODS {
            let request = Request {
                id: RequestId::Number(1),
                method: method.name.to_owned(),
                params: None,
            };
            let Frame::Response(response) =
                Core::dispatch_request_async(Arc::clone(&core), Arc::clone(&session), request)
                    .await
            else {
                panic!("a request gets a response");
            };
            let outcome = response.outcome.map_err(|error| {
                (
                    error.data.code,
                    serde_json::to_value(&error.data.details).unwrap(),
                )
            });
            // Answered, with the reason there is nothing to answer with: no
            // devices, or a feature this build left out.
            if matches!(&outcome, Err((ErrorCode::Unsupported, details))
                if details["reason"] == "not_built"
                    || method.name.starts_with("devices.") && details["reason"] == "no_devices")
            {
                continue;
            }
            assert!(
                !matches!(
                    outcome,
                    Err((ErrorCode::Internal | ErrorCode::Unsupported, _))
                ),
                "{}: {outcome:?}",
                method.name
            );
        }
    }

    #[test]
    fn a_server_that_syncs_no_devices_says_so_to_calls_it_can_read() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        let (device, key) = (Id::from_bytes([7; 16]), Id::from_bytes([8; 16]));
        // A build without portable sync has none, and says why.
        let reason = if cfg!(feature = "portable-sync") {
            "no_devices"
        } else {
            "not_built"
        };
        let no_devices = Err((ErrorCode::Unsupported, json!({ "reason": reason })));
        for (method, params) in [
            ("devices.list", json!({})),
            ("devices.get", json!({ "deviceId": DeviceId::from(device) })),
            (
                "devices.music",
                json!({ "deviceId": DeviceId::from(device), "offset": 0, "limit": 50 }),
            ),
            (
                "devices.set",
                json!({
                    "commandId": CommandId::from(key),
                    "deviceId": DeviceId::from(device),
                    "coverPx": null,
                }),
            ),
            (
                "devices.addFolder",
                json!({ "commandId": CommandId::from(key), "path": "/music", "name": "Car" }),
            ),
            (
                "devices.sync",
                json!({
                    "commandId": CommandId::from(key),
                    "deviceId": DeviceId::from(device),
                    "planRevision": 3,
                }),
            ),
            (
                "devices.eject",
                json!({
                    "commandId": CommandId::from(key),
                    "deviceId": DeviceId::from(device),
                }),
            ),
            (
                "devices.forget",
                json!({
                    "commandId": CommandId::from(key),
                    "deviceId": DeviceId::from(device),
                }),
            ),
        ] {
            let answer = call(&core, &session, method, Some(params));
            assert_eq!(answer, no_devices, "{method}");
        }
        // One it cannot read is told so.
        for method in ["devices.get", "devices.eject", "devices.forget"] {
            let wrong = call(&core, &session, method, Some(json!({})));
            assert!(
                matches!(wrong, Err((ErrorCode::Invalid, _))),
                "{method}: {wrong:?}"
            );
        }
        // A client asks the descriptor first, and it says there are none.
        let hello = call(&core, &session, "server.hello", Some(hello())).unwrap();
        assert!(
            !hello["capabilities"]
                .as_array()
                .unwrap()
                .contains(&json!(capability::DEVICES))
        );
    }

    #[test]
    fn a_rename_is_sent_to_the_sessions_that_subscribed_and_to_no_other() {
        let (core, _scratch) = core();
        let subscribed = greeted(&core, SessionGrant::OWNER);
        let other = greeted(&core, SessionGrant::OWNER);
        let subscribe = Some(json!({ "topics": ["servers"] }));
        let sub = call(&core, &subscribed, "events.subscribe", subscribe.clone()).unwrap();
        assert_eq!(sub["topics"], json!(["servers"]));
        assert_eq!(sub["server"]["server"]["revision"], json!(1));

        core.rename("attic").unwrap();
        other.reply(marker());
        let sent = now(subscribed.next()).unwrap();
        assert_eq!(
            sent.encode(),
            Frame::Notification(ritornel_contract::Notification {
                method: "event".to_owned(),
                params: Some(json!({
                    "topic": "servers",
                    "server": {
                        "serverId": ServerId::from(core.server_id()),
                        "name": "attic",
                        "role": "unassigned",
                        "isThisServer": true,
                        "reachable": true,
                        "revision": 2,
                    },
                    "capabilities": [capability::LINK],
                })),
            })
            .encode()
        );
        // The other session's next frame is the marker, not an event.
        assert_eq!(now(other.next()), Some(marker()));

        // What a call reads afterwards agrees with the event.
        let list = call(&core, &other, "servers.list", None).unwrap();
        assert_eq!(list["servers"][0]["name"], "attic");
        assert_eq!(list["servers"][0]["revision"], 2);

        assert_eq!(
            call(&core, &subscribed, "events.unsubscribe", subscribe).unwrap(),
            json!({ "topics": [] })
        );
        core.rename("cellar").unwrap();
        subscribed.reply(marker());
        assert_eq!(now(subscribed.next()), Some(marker()));
        assert_eq!(subscribed.subscribe(&[]), [Topic::Servers; 0]);
    }

    /// A frame to tell the end of what a session was sent by.
    fn marker() -> Frame {
        Frame::Notification(ritornel_contract::Notification {
            method: "marker".to_owned(),
            params: None,
        })
    }

    /// Runs a future that is ready at once.
    fn now<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn text_that_is_not_a_frame_is_answered_with_an_error_and_a_notification_with_nothing() {
        let (core, _scratch) = core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        core.receive(&session, "[]");
        core.receive(&session, r#"{"jsonrpc":"2.0","method":"servers.list"}"#);
        core.receive(&session, r#"{"jsonrpc":"2.0","id":4,"result":{}}"#);
        core.receive(&session, "not json");
        let answers: Vec<_> = (0..2)
            .map(|_| {
                let Some(Frame::Response(response)) = now(session.next()) else {
                    panic!("an answer was queued");
                };
                assert_eq!(response.id, None);
                response.outcome.unwrap_err().code
            })
            .collect();
        assert_eq!(answers, [-32600, -32700]);
    }

    #[test]
    fn no_more_sessions_open_than_the_server_takes_until_one_closes() {
        let (core, _scratch) = core();
        let open: Vec<_> = (0..4)
            .map(|_| core.open_session(SessionGrant::OWNER).unwrap())
            .collect();
        assert!(!core.has_room());
        assert!(core.open_session(SessionGrant::OWNER).is_none());

        core.close_session(&open[0]);
        assert!(core.has_room());
        core.open_session(SessionGrant::for_role(TokenRole::Guest))
            .unwrap();
        assert!(core.open_session(SessionGrant::OWNER).is_none());
    }

    #[test]
    fn checking_a_credential_needs_no_database() {
        let (core, scratch) = core();
        let token = std::fs::read_to_string(scratch.path().join("data/credential")).unwrap();
        let token = SessionToken::new(token.trim());
        assert_eq!(
            core.authenticate(&token),
            Some((core.as_owner(SessionGrant::OWNER), None))
        );
        assert_eq!(core.authenticate(&SessionToken::new("anything")), None);
        assert_eq!(core.authenticate(&SessionToken::new("")), None);

        // With the database busy, and then gone, the answer is the same.
        let busy = core.stall();
        assert_eq!(
            core.authenticate(&token),
            Some((core.as_owner(SessionGrant::OWNER), None))
        );
        drop(busy);
        core.close_store().unwrap();
        assert_eq!(
            core.authenticate(&token),
            Some((core.as_owner(SessionGrant::OWNER), None))
        );
        assert_eq!(core.authenticate(&SessionToken::new("anything")), None);
    }

    #[test]
    fn a_frame_over_the_limit_is_refused_unread_and_one_at_the_limit_is_read() {
        let (core, _scratch) = core();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        // Valid JSON, so only its length can be what refuses it.
        let frame = |bytes: usize| {
            let padding = bytes - r#"{"jsonrpc":"2.0","id":1,"method":""}"#.len();
            format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"{}"}}"#,
                "x".repeat(padding)
            )
        };

        assert_eq!(
            core.receive(&session, &frame(MAX_MESSAGE_BYTES + 1)),
            Received::Refused
        );
        session.reply(marker());
        assert_eq!(now(session.next()), Some(marker()));

        let Received::Request(request) = core.receive(&session, &frame(MAX_MESSAGE_BYTES)) else {
            panic!("a frame at the limit was accepted as a request");
        };
        session.reply(core.dispatch_request(&session, request));
        let Some(Frame::Response(response)) = now(session.next()) else {
            panic!("an answer was queued");
        };
        assert_eq!(response.outcome.unwrap_err().kind(), ErrorCode::Unsupported);
    }

    #[test]
    fn once_the_server_stops_no_session_opens_and_the_database_is_gone() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        core.close_sessions();
        assert_eq!(now(session.next()), None);
        assert!(core.open_session(SessionGrant::OWNER).is_none());

        core.close_session(&session);
        assert_eq!(core.sessions().len(), 0);
        core.close_store().unwrap();
        assert!(matches!(core.rename("too late"), Err(Error::Stopped)));
        assert_eq!(
            call(&core, &session, "library.create", Some(key(0xc0)))
                .unwrap_err()
                .0,
            ErrorCode::Unavailable
        );
        // A call that comes now is told to come back, and not that it was
        // wrong.
        let (code, _) = call(&core, &session, "servers.list", None).unwrap_err();
        assert_eq!(code, ErrorCode::Unavailable);
        // Closing twice is fine.
        core.close_store().unwrap();
    }

    #[test]
    fn turning_watching_off_while_the_server_stops_does_not_hang() {
        use std::sync::mpsc;
        use std::time::Duration;
        // Leaked, so that a call that hangs does not hold the test up.
        let (core, scratch) = core();
        let core: &'static Core = Box::leak(Box::new(core));
        Box::leak(Box::new(scratch));
        let session = greeted(core, SessionGrant::OWNER);
        let (reading, read) = mpsc::channel();
        let (go, gone) = mpsc::channel::<()>();
        let (done, answered) = mpsc::channel();
        std::thread::spawn(move || {
            // A call holds the databases for as long as it runs, as
            // `dispatch` does.
            let stores = core.stores.read().unwrap();
            reading.send(()).unwrap();
            gone.recv().unwrap();
            let params = ritornel_contract::WatchingParams {
                command_id: (Id::from_bytes([0xd0; 16])).into(),
                on: false,
            };
            let set = core.library_set_watching(stores.as_ref().unwrap(), &params);
            done.send(set.is_ok()).unwrap();
        });
        read.recv().unwrap();
        // The server stops while the call is running: closing waits for it,
        // and a new read waits behind the close.
        std::thread::spawn(move || core.close_store());
        let queued = std::time::Instant::now();
        while core.stores.try_read().is_ok() {
            assert!(
                queued.elapsed() < Duration::from_secs(60),
                "the close never waited"
            );
            // sleep: between looks; the deadline bounds them.
            std::thread::sleep(Duration::from_millis(1));
        }
        go.send(()).unwrap();
        assert_eq!(answered.recv_timeout(Duration::from_secs(60)), Ok(true));
        drop(session);
    }

    /// A status asked for while a library is being made: neither waits on
    /// the other, and the status sees a consistent role/library pair.
    #[test]
    fn a_status_and_a_library_made_meanwhile_both_answer() {
        use std::sync::mpsc;
        use std::time::Duration;
        // Leaked, so that a call that hangs does not hold the test up.
        let (core, scratch) = core();
        let core: &'static Core = Box::leak(Box::new(core));
        Box::leak(Box::new(scratch));
        let (status, create) = (
            greeted(core, SessionGrant::OWNER),
            greeted(core, SessionGrant::OWNER),
        );
        let (answered, answers) = mpsc::channel();
        // Hold `role_transition` so `library.create` queues on it while
        // `server.status` reads topology freely without blocking.
        let held = core.lock_role_transition();
        let create_tx = answered.clone();
        std::thread::spawn(move || {
            let created = call(core, &create, "library.create", Some(key(0xc0)));
            create_tx.send(("create", created.is_ok())).unwrap();
        });
        let started = std::time::Instant::now();
        while core
            .role_transition_waiters
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
        {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "library.create never queued on role_transition"
            );
            // sleep: between looks; the deadline bounds them.
            std::thread::sleep(Duration::from_millis(1));
        }
        let status_tx = answered;
        std::thread::spawn(move || {
            let answer = call(core, &status, "server.status", None).unwrap();
            let consistent = match answer["role"].as_str() {
                Some("unassigned") => answer.get("library").is_none(),
                Some("hub") => answer.get("library").is_some(),
                _ => false,
            };
            status_tx.send(("status", consistent)).unwrap();
        });
        // Status answers even while `role_transition` is held.
        assert_eq!(
            answers.recv_timeout(Duration::from_secs(60)),
            Ok(("status", true))
        );
        drop(held);
        assert_eq!(
            answers.recv_timeout(Duration::from_secs(60)),
            Ok(("create", true))
        );
    }

    #[test]
    fn a_staged_stream_of_the_wrong_kind_is_refused_without_its_value() {
        let params = json!({
            "commandId": CommandId::from(Id::from_bytes([1; 16])),
            "importRunId": ImportRunId::from(Id::from_bytes([2; 16])),
            "piece": 0,
            "pieces": 1,
            "reader": "ritornelctl 0.1.0",
            "streams": [{
                "endedAtMs": 1, "playedMs": 1, "trackUri": "spotify:track:1",
                "title": "Low Tide", "artist": "Calla Brandt", "shuffle": "MARKED_VALUE",
            }],
        });
        // The marked value is all that is wrong: the same stream with a
        // boolean is read.
        let mut boolean = params.clone();
        boolean["streams"][0]["shuffle"] = json!(true);
        read_params::<ImportsStage>(Some(boolean.clone())).unwrap();
        let refused = run::<ImportsStage>(Some(params), |_| unreachable!()).unwrap_err();
        assert_eq!(refused.data.code, ErrorCode::Invalid);
        assert!(!refused.message.contains("MARKED"), "{}", refused.message);
        let mut unknown = boolean;
        unknown["archivePath"] = json!("MARKED_PATH");
        let refused = run::<ImportsStage>(Some(unknown), |_| unreachable!()).unwrap_err();
        assert!(!refused.message.contains("MARKED"), "{}", refused.message);
        assert!(
            !refused.message.contains("archivePath"),
            "{}",
            refused.message
        );
    }

    #[tokio::test]
    async fn satellite_descriptor_snapshots_uplink_and_advances_revision() {
        let (core, _scratch) = core();
        let uplink = Arc::new(crate::uplink::wait_tests::uplink());
        lock(&core.topology).topology = Topology::Satellite(Arc::clone(&uplink));

        let greet = || {
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            let value = call(&core, &session, "server.hello", Some(hello())).unwrap();
            serde_json::from_value::<Descriptor>(value).unwrap()
        };

        // Before the hub has answered, the satellite assumes devices until told
        // otherwise and reports no hub metadata at revision 1.
        let before = greet();
        assert_eq!(before.server.revision, 1);
        assert!(
            before
                .server
                .capabilities
                .contains(&capability::DEVICES.to_owned())
        );
        assert!(before.hub_capabilities.is_none());

        // Hub answers without `devices`; even before `hub_changed()` runs, the
        // next hello advances revision and reflects both fields consistently.
        uplink.answered_for_test(crate::uplink::HubInfo {
            permissions: vec![Permission::LibraryRead],
            image_sizes: IMAGE_SIZES.to_vec(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: MIN_CONTRACT_VERSION,
            capabilities: vec![capability::LINK.to_owned()],
        });
        let answered = greet();
        assert_eq!(answered.server.revision, 2);
        assert!(
            !answered
                .server
                .capabilities
                .contains(&capability::DEVICES.to_owned())
        );
        assert_eq!(
            answered.hub_capabilities.as_deref(),
            Some(&[capability::LINK.to_owned()][..])
        );
        assert_eq!(core.public_descriptor(None).revision, 2);

        // A follow-up `hub_changed()` after the read path already synced still
        // advances revision by exactly 1 so subscribers and coalescing see it.
        core.hub_changed();
        assert_eq!(core.public_descriptor(None).revision, 3);

        // Losing the hub clears hub metadata and advances revision immediately,
        // while retaining the last-known absence of `devices`.
        uplink.lost_for_test("down");
        let lost = greet();
        assert_eq!(lost.server.revision, 4);
        assert!(
            !lost
                .server
                .capabilities
                .contains(&capability::DEVICES.to_owned())
        );
        assert!(lost.hub_capabilities.is_none());
    }

    fn commit_join(core: &Core) -> Arc<crate::uplink::Uplink> {
        let link = ritornel_engine::HubLink {
            hub: Id::from_bytes([1; 16]),
            hub_public_key: [2; 32],
            hub_name: "attic".to_owned(),
            library_id: Id::from_bytes([3; 16]),
            hub_epoch: 1,
            routes: Vec::new(),
            token: SessionToken::new("held"),
            linked_at_ms: 0,
        };
        let cmd = Command {
            id: Id::from_bytes([0xaa; 16]),
            fingerprint: Fingerprint::of("link.manage", b"join"),
        };
        let _joined = core
            .with_stores(|s| s.server.link_to_hub(&link, cmd).unwrap())
            .unwrap()
            .unwrap();
        let uplink = Arc::new(crate::uplink::wait_tests::uplink());
        lock(&core.topology).topology = Topology::Satellite(Arc::clone(&uplink));
        uplink
    }

    #[tokio::test(start_paused = true)]
    async fn reconcile_sessions_notifies_only_restored_server_subscribers() {
        let (core, _scratch) = crate::testing::core();
        let uplink = commit_join(&core);
        let waiting = core.open_session(SessionGrant::OWNER).unwrap();
        waiting.subscribe(&[Topic::Jobs, Topic::Servers]);
        let jobs_only = core.open_session(SessionGrant::OWNER).unwrap();
        jobs_only.subscribe(&[Topic::Jobs]);
        let untouched = core.open_session(SessionGrant::OWNER).unwrap();
        untouched.subscribe(&[Topic::Jobs, Topic::Servers]);

        core.reconcile_sessions(&uplink, &[Arc::clone(&waiting), Arc::clone(&jobs_only)]);

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), waiting.next())
            .await
            .expect("restored session should receive reconcile event")
            .expect("session should stay open");
        let Frame::Notification(note) = frame else {
            panic!("expected notification frame, got {frame:?}");
        };
        let event: Event = serde_json::from_value(note.params.unwrap()).unwrap();
        match event {
            Event::Servers(ev) => {
                assert!(ev.server.is_this_server);
                assert_eq!(ev.server.role, ServerRole::Satellite);
            }
            other => panic!("expected Servers event, got {other:?}"),
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), jobs_only.next())
                .await
                .is_err(),
            "session not subscribed to servers should not receive a servers event"
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), untouched.next())
                .await
                .is_err(),
            "untouched session should not receive a reconcile nudge"
        );

        // Once unlinked, a stale uplink must not emit a satellite reconcile event.
        unlink(&core, &greeted(&core, SessionGrant::OWNER));
        let _ = waiting.next().await;
        core.reconcile_sessions(&uplink, &[Arc::clone(&waiting)]);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), waiting.next())
                .await
                .is_err(),
            "stale uplink must not emit reconcile events after unlink"
        );
    }

    fn unlink(core: &Core, session: &Session) {
        let params = ritornel_contract::LinkManageParams::Unlink {
            command_id: Id::from_bytes([0xbb; 16]).into(),
            server_id: None,
        };
        call(
            core,
            session,
            "link.manage",
            Some(serde_json::to_value(params).unwrap()),
        )
        .unwrap();
    }

    /// Start a local create while the caller keeps a join or unlink in progress.
    fn create_waiting_on_link(
        core: &Arc<Core>,
    ) -> std::thread::JoinHandle<Result<Value, (ErrorCode, Value)>> {
        let session = greeted(core, SessionGrant::OWNER);
        let worker = Arc::clone(core);
        let create =
            std::thread::spawn(move || call(&worker, &session, "library.create", Some(key(0xcc))));
        let deadline = Instant::now() + Duration::from_secs(60);
        while core
            .role_transition_waiters
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
        {
            assert!(
                !create.is_finished() && Instant::now() < deadline,
                "library.create never waited on role_transition"
            );
            // sleep: wait for create to reach role_transition after routing.
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !create.is_finished(),
            "library.create finished during a link change"
        );
        create
    }

    #[tokio::test]
    async fn join_prevents_local_creation() {
        let scratch = crate::testing::Scratch::new();
        let data = scratch.path().join("data");
        let start = || {
            crate::Server::start(
                crate::HeldDir::take(data.clone()).unwrap(),
                crate::Listen::on_port(0),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
            )
        };
        let server = start().await.unwrap();
        let id = server.server_id();
        let core = server.core();
        let session = greeted(core, SessionGrant::OWNER);

        // Create has already routed locally when the join commits.
        let create = {
            let _changing = core.lock_role_transition();
            let create = create_waiting_on_link(core);
            commit_join(core);
            create
        };
        let refused = create.join().unwrap().unwrap_err();
        let created = core.dir.library_db().try_exists().unwrap();
        assert_eq!(core.public_descriptor(None).role, ServerRole::Satellite);
        unlink(core, &session);
        assert_eq!(core.public_descriptor(None).role, ServerRole::Unassigned);
        server.stop().await.unwrap();

        let restarted = start().await.unwrap();
        assert_eq!(restarted.server_id(), id);
        let role = restarted.core().public_descriptor(None).role;
        restarted.stop().await.unwrap();
        assert_eq!((created, role), (false, ServerRole::Unassigned));
        assert_eq!(refused.0, ErrorCode::Conflict);
        assert_eq!(refused.1["reason"], "link_changed");
    }

    #[tokio::test]
    async fn concurrent_unlink_cannot_overwrite_library_create_role() {
        let (core, _scratch) = core();
        let uplink = commit_join(&core);

        // Hold `while_linked` so `leave_hub` pauses inside `uplink.end()` after
        // committing `unlink_from_hub` and transitioning `Core.topology`.
        let (in_link_tx, in_link_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let held_uplink = Arc::clone(&uplink);
        let holder = std::thread::spawn(move || {
            held_uplink.while_linked(|| {
                in_link_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
        });
        in_link_rx.recv().unwrap();

        let unlink_core = Arc::clone(&core);
        let unlink_session = greeted(&core, SessionGrant::OWNER);
        let unlink = std::thread::spawn(move || unlink(&unlink_core, &unlink_session));

        // Wait until `leave_hub` has transitioned `Core.topology` to
        // `Unassigned`, so it is now paused in `uplink.end()` while still
        // holding `role_transition`.
        let started = std::time::Instant::now();
        while core.uplink().is_some() || core.public_descriptor(None).role != ServerRole::Unassigned
        {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "leave_hub never detached uplink and published Unassigned"
            );
            // sleep: waiting on the unlink thread to detach uplink and publish role.
            std::thread::sleep(Duration::from_millis(1));
        }

        // Start `library.create` while unlink teardown is paused in `uplink.end()`.
        let create = create_waiting_on_link(&core);
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        unlink.join().unwrap();
        create.join().unwrap().unwrap();

        let stored_role = core
            .with_stores(|s| s.server.identity().unwrap().unwrap().role)
            .unwrap();
        assert_eq!(stored_role, Role::Hub);
        assert_eq!(core.public_descriptor(None).role, ServerRole::Hub);
    }

    #[test]
    fn hub_to_satellite_registry_rows_match_answer_hub_call() {
        let (core, _scratch) = core();
        let session = greeted(&core, SessionGrant::OWNER);
        for row in methods::METHODS {
            let reply = core.answer_hub_call(
                &session,
                Request {
                    id: ritornel_contract::RequestId::Number(1),
                    method: row.name.to_owned(),
                    params: None,
                },
            );
            if row.link_access.allows_hub_to_satellite() {
                if let Err(err) = reply.outcome {
                    assert_ne!(
                        err.kind(),
                        ErrorCode::Forbidden,
                        "hub-to-satellite method rejected by answer_hub_call: {}: {err:?}",
                        row.name
                    );
                }
            } else {
                assert_eq!(
                    reply.outcome.unwrap_err().kind(),
                    ErrorCode::Forbidden,
                    "non-hub-to-satellite method allowed by answer_hub_call: {}",
                    row.name
                );
            }
        }
    }

    #[test]
    fn core_new_rejects_mismatched_topology_states() {
        let scratch = crate::testing::Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store =
            ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let (identity, issued) = store.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let make = |role: Role, library: Option<LibraryStore>| {
            let mut bad_identity = identity.clone();
            bad_identity.role = role;
            let store =
                ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
            let (_, _) = store.ensure_identity("desk").unwrap();
            Core::new(
                OpenedStores::new(store, library),
                &bad_identity,
                &dir,
                verifier.clone(),
                Arc::new(SystemClock),
                Arc::new(OsEntropy),
                CoreServices::default(),
            )
        };

        // Hub without an open library is unrepresentable.
        assert!(matches!(
            make(Role::Hub, None),
            Err(Error::Store(ritornel_engine::Error::Corrupt(_)))
        ));
        // Unassigned with an open library is unrepresentable.
        let (lib, _) = LibraryStore::create(
            &scratch.path().join("extra-library.db"),
            &identity,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| String::new(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        assert!(matches!(
            make(Role::Unassigned, Some(lib)),
            Err(Error::Store(ritornel_engine::Error::Corrupt(_)))
        ));
        // Satellite without a hub_link row is unrepresentable.
        assert!(matches!(
            make(Role::Satellite, None),
            Err(Error::Store(ritornel_engine::Error::Corrupt(_)))
        ));
    }

    #[test]
    fn dispatch_request_async_enforces_unified_admission_and_routing() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (core, _scratch) = core();
            let _uplink = commit_join(&core);
            let session = greeted(&core, SessionGrant::OWNER);
            let ask = |session: &Arc<Session>, method: &str, params: Option<Value>| {
                let core = Arc::clone(&core);
                let session = Arc::clone(session);
                let request = Request {
                    id: ritornel_contract::RequestId::Number(1),
                    method: method.to_owned(),
                    params,
                };
                async move {
                    let Frame::Response(response) =
                        Core::dispatch_request_async(core, session, request).await
                    else {
                        panic!("expected response frame");
                    };
                    response.outcome
                }
            };

            // OnSatellite::Refused returns HubOnly without blocking.
            let refused = ask(&session, "library.create", Some(key(0xe1)))
                .await
                .unwrap_err();
            assert_eq!(refused.kind(), ErrorCode::Unsupported);
            assert_eq!(refused.data.details["reason"], "hub_only");

            // Targeting another server on ops.runtime from a satellite returns HubOnly.
            let other = Id::from_bytes([0xee; 16]);
            let ops = ask(
                &session,
                "ops.runtime",
                Some(json!({ "serverId": ritornel_contract::ServerId::from(other) })),
            )
            .await
            .unwrap_err();
            assert_eq!(ops.kind(), ErrorCode::Unsupported);
            assert_eq!(ops.data.details["reason"], "hub_only");

            // Occupy the runtime's single blocking thread to prove forwarded calls
            // run natively async without touching the blocking pool.
            let (occupied_tx, occupied_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = occupied_tx.send(());
                let _ = release_rx.recv();
            });
            occupied_rx.await.unwrap();

            let forwarded = tokio::time::timeout(
                Duration::from_secs(60),
                ask(&session, "library.stats", Some(json!({}))),
            )
            .await
            .expect("a forwarded call waited for the blocking pool")
            .unwrap_err();
            assert_eq!(forwarded.kind(), ErrorCode::Unavailable);
            assert_eq!(forwarded.data.details["reason"], "hub_unreachable");

            // Foreign playerId on a satellite also routes through native async forward.
            let player_fwd = tokio::time::timeout(
                Duration::from_secs(60),
                ask(
                    &session,
                    "playback.pause",
                    Some(json!({
                        "commandId": ritornel_contract::CommandId::from(
                            Id::from_bytes([0xe2; 16]),
                        ),
                        "playerId": ritornel_contract::PlayerId::from(other),
                    })),
                ),
            )
            .await
            .expect("a forwarded call waited for the blocking pool")
            .unwrap_err();
            assert_eq!(player_fwd.kind(), ErrorCode::Unavailable);
            assert_eq!(player_fwd.data.details["reason"], "hub_unreachable");

            release_tx.send(()).unwrap();
            blocker.await.unwrap();

            // Linked peer sessions are still filtered by `from_a_link`.
            let peer = core
                .open_link(Id::from_bytes([0xef; 16]), SessionGrant::OWNER)
                .unwrap();
            let _ = ask(&peer, "server.hello", Some(hello())).await.unwrap();
            let blocked = ask(&peer, "server.status", Some(json!({})))
                .await
                .unwrap_err();
            assert_eq!(blocked.kind(), ErrorCode::Forbidden);
        });
    }
}
