//! Wire types: calls, events, errors and public IDs. The one schema every
//! client uses to talk to a server (docs/internals/contract.md).
//!
//! - [`Frame`] is a JSON-RPC 2.0 request, response or notification.
//! - [`methods`] is the method table: each call's name, params and result,
//!   what kind of call it is, which permissions it needs, and where it is
//!   answered on a satellite.
//! - [`Receipt`] is what a command returns: a call that changes something
//!   lasting, and carries a `commandId`.
//! - [`Event`] is what the server pushes, by [`Topic`].
//! - [`RpcError`] is the error model: a code from the open set
//!   [`ErrorCode`], `retryable`, and `details`.
//! - [`route`] is the HTTP side: the socket, the public descriptor, the
//!   health check, and the [ticket](SocketTicket) a client that sends no
//!   `Origin` may open the socket with.
//! - [`local`] is what a server and the clients on its machine agree on
//!   outside the socket.
//!
//! Fields are camelCase and enum values are snake_case. Instants are Unix
//! milliseconds, durations are milliseconds, and every integer fits in 53
//! bits. An ID is an opaque string in a field named for its kind.
//!
//! `contract/contract.ts` at the repository root is these types and the
//! method table as TypeScript, and `contract/contract.json` is them as JSON
//! Schema. This crate's tests generate both and fail when either is stale;
//! `mise run contract` writes them again.
//!
//! This crate does no I/O and depends on no other crate of the workspace.

#[macro_use]
mod open;
mod album_credits;
mod artwork;
mod command;
mod corrections;
mod coverage;
mod device;
mod disc;
mod error;
mod event;
mod frame;
mod handoff;
pub mod hex;
mod history;
mod id;
mod identification;
mod identity;
mod imports;
mod inspect;
mod lastfm;
mod library;
mod link;
mod list;
pub mod local;
mod media;
pub mod methods;
pub mod transcode;
pub use album_credits::{
    AlbumCredits, CreditEntry, CreditHeading, CreditPage, CreditProvider, CreditRole,
    CreditSection, CreditState, MAX_CREDITS_BYTES, MAX_ENTRY_ROLES, TrackSpan,
};
pub use artwork::{
    ArtworkChoice, ArtworkChooseParams, ArtworkChosen, ArtworkInForce, ArtworkKeyProgress,
    ArtworkKeyState, ArtworkLookParams, ArtworkLookResult, ArtworkOffers, ArtworkOffersParams,
    ArtworkSubject, ArtworkTarget, ArtworkTile, ArtworkTileKind, ArtworkTileSource,
    ArtworkUndoParams,
};
pub use transcode::{
    JobStarted, TranscodeBlocked, TranscodeItem, TranscodeOutcome, TranscodeParams,
    TranscodePruneParams, TranscodeRunParams,
};
mod pages;
mod patch;
mod permissions;
mod platform;
mod providers;
pub use handoff::{
    HandoffEntry, HandoffResult, HandoffSnapshot, LinkHandoffParams, PlaybackMoveParams,
};
#[cfg(test)]
mod json_schema;
mod playback;
mod rating;
pub mod request_shape;
mod search;
mod secret;
mod server;
mod settings;
#[cfg(test)]
#[path = "tests/swift.rs"]
mod swift;
mod sync_device;
mod ticket;
#[cfg(test)]
mod typescript;

pub use command::{CommandResult, LibraryCreateParams, LibraryCreated, Receipt, ReceiptStatus};
pub use corrections::{
    AlbumShape, Answer, AnswerEvidence, AnswerGot, AnswerList, AnswerParams, AnswerVerb,
    AnswerWritten, Answered, AnsweredCandidate, AnsweredLayout, AnsweredReply, AnswersParams,
    ArtistShape, CatalogAlbum, Choice, ConfirmParams, Confirmation, CurationApplyParams,
    CurationList, CurationSummary, DeclineParams, Disc, DiscFile, DiscList, DiscLookup,
    DiscsParams, FileValue, KeepApartParams, LayoutMethod, LookupDone, LookupOutcome, LookupParams,
    MergeParams, PreviewParams, PreviewShown, Proposal, ProposalCandidate, ProposalChange,
    ProposalEvidence, ProposalGetParams, ProposalGot, SplitParams, UndoParams,
};
pub use coverage::{
    Coverage, CoverageCount, CoverageFailure, CoverageMeasure, CoverageOf, CoverageParams,
    CoverageState, CoverageSubject, CoverageSubjects, CoverageSubjectsParams, CoverageUnit,
    DEFAULT_COVERAGE_SUBJECTS, FocusParams, LibrarySubject, MAX_COVERAGE_SUBJECTS,
    ProviderCoverage,
};
pub use device::{HardwareKind, Platform, PlayedVia};
pub use disc::*;
pub use error::{ErrorCode, ErrorData, ErrorReason, RpcError};
pub use event::{
    DiscsEvent, EVENT_METHOD, Event, JobsEvent, LibraryChange, LibraryEvent, ServersEvent,
    Subscriptions, Topic, TopicsParams,
};
pub use frame::{Frame, Malformed, Notification, Request, RequestId, Response};
pub use history::{
    CAME_BACK_GAP_YEARS, DEFAULT_HEARD, DEFAULT_HISTORY_SEARCH, DEFAULT_SESSIONS, DEFAULT_SPAN_TOP,
    Fact, FactKind, GONE_QUIET_YEARS, Heard, HeardAlbum, HeardAlbums, HeardArtist, HeardArtists,
    HeardFilter, HeardListParams, HeardOrder, HeardSong, HeardSongs, HistoryAlbumParams,
    HistoryArtistParams, HistoryExportParams, HistoryExported, HistoryNeighborsParams, HistoryOf,
    HistoryPlay, HistoryPlays, HistoryPlaysParams, HistoryRebuildParams, HistoryRebuilt,
    HistoryRecentParams, HistoryScope, HistorySearchParams, HistorySearchResults,
    HistorySearchTotals, HistorySession, HistorySessionPage, HistorySessionParams,
    HistorySessionPlay, HistorySessions, HistorySessionsParams, HistorySpan, HistorySpanParams,
    HistoryStream, HistorySubject, MAX_HEARD, MAX_HISTORY_SEARCH, MAX_PLAYS, MAX_SERIES_DAYS,
    MAX_SERIES_LIMIT, MAX_SESSION_PLAYS, MAX_SESSION_WALK, MAX_SESSIONS, MAX_SONG_ALBUMS,
    MAX_SONGS, MAX_SPAN_DAY_HOUR_DAYS, MAX_SPAN_DAYS, MAX_SPAN_LAYER_CELLS, MAX_SPAN_SERIES,
    MAX_SPAN_TOP, MAX_SPAN_TOP_BUCKETS, NeighborDirection, NeighborOrder, NeighborSong,
    NeighborSongs, ONLY_THEN_MIN_PLAYS, OnThisDay, OnThisDayParams, PeriodPlays, Phrase, Play,
    PlayCursor, PlayOutcome, PlayedCapture, PlayedTrack, RecentPlays, RecordPlayed,
    RecordingHistory, RecordingHistoryParams, SESSION_MATCH_CONTEXT, SongAlbum, SpanBucket,
    SpanGranularity, SpanLayerPlays, SpanLayers, SpanSeries, SpanTopItem, SpanTopKind,
    SpanTopParams, StreamLayer, SubjectSummary, TimeOfWeek, Weekday, YearPlays, YearSpan,
};
pub use id::{
    ArtistId, AudioAssetId, BootId, CommandId, DecisionId, DeviceId, EndpointId, EntityId,
    HandoffId, Id, IdKind, ImageId, ImportRunId, JobId, LibraryId, ListenerId, NotAnId,
    ObservationId, PlayId, PlayerId, ProposalId, QueueEntryId, RecordingId, ReleaseGroupId,
    ReleaseId, ServerId, ServiceAccountId, ServiceAuthId, SessionId, SourceId, SourceItemId,
    SyncActionId, SyncPlanId, SyncRuleId, SyncRunId, TrackId, kind,
};
pub use identification::{
    AlbumCandidate, AlbumCandidates, ChooseMode, ComparedRow, ComparedTrack, Comparison,
    DEFAULT_IDENTIFICATIONS, ExternalId, Identification, IdentificationChooseParams,
    IdentificationCompareParams, IdentificationEditionsParams, IdentificationList,
    IdentificationListParams, IdentificationOutcome, IdentificationRefuseParams,
    IdentificationSearchParams, IdentificationUndoParams, LibraryRelease, MAX_IDENTIFICATIONS,
    MatchChosen, MatchComparisons, MatchDecision, MatchRefused, MatchState, MatchUndone,
    MatchedRelease, NamedId, RejectedRelease, identification_reason,
};
pub use identity::{FileFacts, Nearest, Penalties, Review, ReviewCause, ReviewList};
pub use imports::{
    AppliedRun, ImportAction, ImportProblem, ImportReport, ImportRun, ImportRuns, ImportYear,
    ImportsGetParams, ImportsJobStarted, ImportsRunParams, ImportsStageParams, ImportsStaged,
    JoinSample, LATEST_STREAM_END, LONGEST_STREAM_MS, MAX_STREAMS_PER_PIECE, SpotifyStream,
    StreamTier, TierJoins, is_track_uri,
};
pub use inspect::{
    ActiveOutputRuntime, ActorKind, AudioRuntime, ColumnSchema, ConflictsReport, DbInspection,
    DbSummary, DecisionOrigin, EntityProvenance, IndexSchema, InspectedAudioAsset,
    InspectedDelivery, InspectedEntity, InspectedIdentifierClaim, InspectedIdentityExclusion,
    InspectedIngestConflict, InspectedMetadataClaim, InspectedObservation, InspectedOutboxItem,
    InspectedPlayAdjustment, InspectedSourceItem, InspectedSourceRevision, LibraryRevisionEntry,
    LibraryRevisionsPage, LinkRuntime, MAX_INSPECT_ROWS, MasterPullSample, MigrationSummary,
    OpsConflictsParams, OpsDb, OpsEntityKind, OpsEntityParams, OpsOrder, OpsPlayParams,
    OpsRevisionsParams, OpsRuntimeParams, OpsTableParams, OutboxDepths, PlayProvenance,
    QueueDepths, RuntimeCounter, RuntimeSnapshot, StorageStatus, TableLayer, TableObjectKind,
    TablePage, TableSchema,
};
pub use lastfm::{
    DeliveryCount, DoubtfulTrack, ImportSchedule, KeyParams, LastImport, LastfmReport,
    LastfmReportParams, LastfmStatus, LastfmSyncParams, LastfmSyncStarted, NearlyMatched,
    ScrobblingParams, ScrobblingSet, SetTimeZonesParams, SignInFinishParams, SignInFinished,
    SignInStarted, SignedOut, SyncSummary, TimeZonePeriod, TimeZonePeriods, TimeZonesSet,
    TrackDetail, TrackGetParams, TrackLove,
};
pub use library::{
    Count, EditMetadataParams, ImageFolder, ImageFolders, ImagesImported, ImportImagesParams, Job,
    JobCancelParams, JobCanceled, JobDetail, JobGetParams, JobItem, JobState, JobTarget, JobsList,
    LibraryStats, MetadataField, MetadataTarget, ScanStartParams, ScanStarted, ScanSummary, Source,
    SourceAdded, SourceKind, SourcesAddParams, SourcesList,
};
pub use link::{
    Awake, HubCopy, HubStatus, InviteLink, LinkCopies, LinkCopiesParams, LinkGranted, LinkInvite,
    LinkInviteParams, LinkManageParams, LinkManaged, LinkObservationParams, LinkObserved,
    LinkPingParams, LinkPinged, LinkPlayerEvent, LinkRenewParams, LinkRenewed, LinkRequest,
    LinkStatus, LinkTracks, LinkTracksParams, ObservationTaken, SatelliteStatus, link_renew_proof,
    link_request_proof,
};
pub use list::{
    AlbumLocateTarget, AlbumRef, AlbumTile, AlbumsLocateParams, ArtistLocateTarget, ArtistRow,
    ArtistsLocateParams, CopyRole, Credit, FILTER_VERSION, Filter, Format, ListKind, ListParams,
    ListSupport, Located, MAX_FILTER_IDS, Page, Predicate, PredicateName, Quality, Query, Section,
    Shelf, Sort, SortKey, TrackCopy, TrackLocateTarget, TrackRow, TracksLocateParams,
};
pub use media::{IMAGE_SIZES, MEDIA_TOKEN_PARAM, MediaToken};
pub use methods::{
    HubOnly, LinkAccess, METHODS, Method, MethodInfo, MethodKind, MethodVisitor, OnSatellite,
    visit_methods,
};
pub use open::{OpenEnum, OpenValue};
pub use pages::{
    AlbumDisc, AlbumGetParams, AlbumPage, AlbumVersion, ArtistAlias, ArtistGetParams, ArtistPage,
    ArtworkSource, CoverSource, DominantColor, RecordType,
};
pub use patch::Patch;
pub use permissions::{Permission, PermissionSet, TokenRole};
pub use playback::{
    ContextKind, CopyInUse, LoadTracksAction, MediaTarget, OutputInfo, OutputMode, OutputProblem,
    OutputProblemReason, PlayContext, PlaySource, PlaybackChanged, PlaybackCommandParams,
    PlaybackEvent, PlaybackGetParams, PlaybackJumpParams, PlaybackPlayParams, PlaybackSeekParams,
    PlaybackSetParams, PlaybackSkipParams, PlaybackState, PlaybackStatus, PlayerLoadTracksParams,
    ProgressEvent, QueryCollection, QueueAddParams, QueueClearParams, QueueEditParams, QueueEntry,
    QueueEvent, QueueMoveParams, QueueOrder, QueuePlace, QueueRemoveParams, QueueWindow,
    QueueWindowParams, Repeat, SetMediaTargetParams, SkipDirection, SourceItems,
    SourcesItemsParams, TrackSummary,
};
pub use providers::{
    CredentialState, Provider, ProviderCapability, ProviderChange, ProviderCredential,
    ProviderList, ProviderOptions, ProviderOptionsChange, ProviderRequest, ProviderWait,
    ProviderWaitCause, ProvidersSet, RequestPriority, SetProvidersParams,
};
pub use rating::{MAX_RATING, RatingSet, RatingSetParams};
pub use search::{MAX_SEARCH_RESULTS, SearchParams, SearchResults, TrackFound};
pub use secret::{SecretString, SecretUrl};
pub use server::{
    Acknowledged, AutoRun, AutoTrigger, BackedUp, BackupFailure, BackupMade, BackupParams,
    BackupReason, BackupStatus, ClientKind, DEFAULT_LOG_LIMIT, Descriptor, DismissParams,
    Dismissed, FreeDisk, HealthProblem, HealthProblemKind, HealthReport, HelloParams,
    LibraryStatus, Limits, LogEntry, MAX_CLIENT_TEXT, MAX_LOG_LIMIT, MAX_MESSAGE_BYTES,
    NONCE_PARAM, NoParams, OpsLogs, OpsLogsParams, PlayerInfo, PlayerKind, PlayerSummary,
    PlayersList, PresenceHello, PublicDescriptor, ServerInfo, ServerRole, ServerStatus,
    ServersList, Versions, WatchState, WatchStatus, WatchedFolder, WatchedKind, WatchingParams,
    WatchingSet, descriptor_proof,
};
pub use settings::{
    ListenNetwork, ListenOn, LogLevel, OptionalSetting, RippingSettings, ServerSettings,
    ServerSettingsSet, SetBy, SetRippingSettingsParams, SetServerSettingsParams, Setting,
};
pub use sync_device::*;
pub use ticket::{SocketTicket, TICKET_PARAM};

/// The version of the contract these types are.
///
/// It changes whenever the wire does: a test fails when `contract.ts`
/// changes and this number has not. Peers negotiate compatibility using
/// [`ContractRange::overlaps`] over `(CONTRACT_VERSION, MIN_CONTRACT_VERSION)`.
pub const CONTRACT_VERSION: u32 = 28;

/// The oldest contract version this build accepts from a peer.
///
/// Matches `min_contract_version` in `contract/version.toml`.
pub const MIN_CONTRACT_VERSION: u32 = 25;

/// A peer's advertised contract version and minimum accepted compatibility floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContractRange {
    /// The contract version the peer speaks.
    pub version: u32,
    /// The minimum contract version the peer accepts.
    pub min: u32,
}

impl ContractRange {
    /// This build's own advertised contract range.
    pub const CURRENT: Self = Self {
        version: CONTRACT_VERSION,
        min: MIN_CONTRACT_VERSION,
    };

    /// Constructs a range from a version and minimum accepted floor.
    pub const fn new(version: u32, min: u32) -> Self {
        Self { version, min }
    }

    /// Reads just the advertised range, even when other fields are unknown.
    /// Before peers advertised a floor, their version was their floor.
    pub fn advertised(raw: &serde_json::Value) -> Option<Self> {
        let number = |value: &serde_json::Value| u32::try_from(value.as_u64()?).ok();
        let version = number(raw.get("contractVersion")?)?;
        let min = match raw.get("minContractVersion") {
            Some(min) => number(min)?,
            None => version,
        };
        Some(Self::new(version, min)).filter(|range| range.is_valid())
    }

    /// Whether a raw hello advertises a valid range disjoint from this one.
    pub fn rejects_hello(self, raw: &serde_json::Value) -> bool {
        Self::advertised(raw).is_some_and(|peer| !self.overlaps(peer))
    }

    /// Whether this range is well-formed (`1 <= min <= version`).
    pub const fn is_valid(self) -> bool {
        self.min > 0 && self.min <= self.version
    }

    /// Whether `self` and `other` are both valid and overlap.
    pub const fn overlaps(self, other: Self) -> bool {
        self.is_valid()
            && other.is_valid()
            && self.version >= other.min
            && other.version >= self.min
    }

    /// Whether `self` overlaps [`Self::CURRENT`] and speaks at least `since`.
    pub const fn supports_since(self, since: u32) -> bool {
        Self::CURRENT.overlaps(self) && self.version >= since
    }
}

/// Typed capability flags advertised in a server descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Capability {
    /// Linking (`link.invite`, `link.manage`, `link.status`).
    Link,
    /// Local audio output (`playback.*` / `queue.*`).
    Playback,
    /// `players.list`.
    Players,
    /// Portable device and folder sync (`devices.*`).
    Devices,
    /// MusicBrainz disc lookup (`curation.lookup`).
    CurationLookup,
    /// Last.fm scrobbling, import, and sign-in (`lastfm.*`).
    Lastfm,
    /// CD drives and ripping (`discs.*`).
    Discs,
}

impl Capability {
    /// Every capability flag in registry order.
    pub const ALL: &[Self] = &[
        Self::Link,
        Self::Playback,
        Self::Players,
        Self::Devices,
        Self::CurationLookup,
        Self::Lastfm,
        Self::Discs,
    ];

    /// The wire string written in `PublicDescriptor.capabilities` and `CAPABILITIES`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Link => capability::LINK,
            Self::Playback => capability::PLAYBACK,
            Self::Players => capability::PLAYERS,
            Self::Devices => capability::DEVICES,
            Self::CurationLookup => capability::CURATION_LOOKUP,
            Self::Lastfm => capability::LASTFM,
            Self::Discs => capability::DISCS,
        }
    }

    /// The first contract version in which this capability flag existed.
    pub const fn since(self) -> u32 {
        match self {
            Self::Discs => 28,
            _ => MIN_CONTRACT_VERSION,
        }
    }

    /// Whether a satellite relies on its hub's advertised capability for this feature.
    pub const fn is_forwarded(self) -> bool {
        matches!(
            self,
            Self::Devices | Self::CurationLookup | Self::Lastfm | Self::Discs
        )
    }
}

/// The capability flags a server may list in its descriptor.
pub mod capability {
    /// The server can be linked to another: `link.invite` on a hub,
    /// `link.manage` on a server with no library, and `link.status`.
    pub const LINK: &str = "link";
    /// The hub lists the places this library can play.
    pub const PLAYERS: &str = "players";
    /// The server has a player: the `playback.*` and `queue.*` calls and
    /// the `playback`, `progress` and `queue` topics. A server with no
    /// audio output has none, and refuses those calls as `unsupported`
    /// ("Audio pipeline" in docs/internals/playback.md).
    pub const PLAYBACK: &str = "playback";

    /// The server syncs portable players and folders: the `devices.*` calls
    /// and the `devices` topic. A server without it refuses those calls as
    /// `unsupported`.
    pub const DEVICES: &str = "devices";

    /// The server can ask MusicBrainz about the library:
    /// `curation.lookup`. A server built without the catalogue refuses
    /// it as `unsupported` with the reason `not_built` ("MusicBrainz lookups" in
    /// docs/internals/corrections.md).
    pub const CURATION_LOOKUP: &str = "curation.lookup";

    /// The server was built with Last.fm scrobbling and history import
    /// (`lastfm.*`). A server built without it answers `lastfm.status` with
    /// `available: false` and refuses the other `lastfm.*` calls with
    /// `reason: "not_built"`.
    pub const LASTFM: &str = "lastfm";
    /// The server can read the CD drives of its machine: the `discs.*`
    /// calls.
    pub const DISCS: &str = "discs";
}

/// The HTTP routes. Each is a `GET` but [`TICKET`](route::TICKET) and
/// [`LINK`](route::LINK), which are `POST`s.
pub mod route {
    /// The socket that carries calls and events. It needs a credential: in
    /// an `Authorization` header, or as a [ticket](crate::SocketTicket) in
    /// the query string. It refuses an `Origin` the server does not know.
    pub const WS: &str = "/v1/ws";

    /// Trades the credential for a [ticket](crate::SocketTicket) that
    /// opens one socket. It is a `POST`, it needs the credential in an
    /// `Authorization` header, and it answers no request that names an
    /// `Origin`: a page never calls it.
    pub const TICKET: &str = "/v1/ticket";

    /// The [public descriptor](crate::PublicDescriptor). It is the one
    /// route that needs no credential.
    pub const DESCRIPTOR: &str = "/v1/descriptor";

    /// Where a satellite joins a hub: a `POST` of a
    /// [`LinkRequest`](crate::LinkRequest), answered with a
    /// [`LinkGranted`](crate::LinkGranted). Like the descriptor it needs no
    /// credential: the invite's secret is the credential.
    pub const LINK: &str = "/v1/link";

    /// A master, for a satellite to play: `GET /v1/audio/{trackId}/
    /// {sourceItemId}/{revision}` under this prefix, as `link.copies` names
    /// it. Only a link session reads it, with its token in the header.
    pub const AUDIO: &str = "/v1/audio";

    /// An encoded audio derivative, addressed by key and read with a link session.
    pub const CACHE_DERIVATIVE: &str = "/v1/cache/derivative";

    /// Whether the server is up: a [`Health`]. It needs a credential.
    pub const HEALTH: &str = "/v1/health";

    /// Covers: `GET /v1/images/{imageId}/{size}` under this prefix. It takes the
    /// credential in a header, or a [media token](crate::MediaToken) in the
    /// query string, and nothing else takes a media token.
    pub const IMAGES: &str = "/v1/images";

    /// The body of [`HEALTH`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
    #[serde(rename_all = "camelCase")]
    pub struct Health {
        /// Always `ok`: a server that is not answers nothing.
        pub status: HealthStatus,
    }

    /// What a health check reports.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    #[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
    #[serde(rename_all = "snake_case")]
    pub enum HealthStatus {
        /// The server is taking calls.
        Ok,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_range_checks_symmetric_overlapping_ranges() {
        let overlaps = |a_ver, a_min, b_ver, b_min| {
            ContractRange::new(a_ver, a_min).overlaps(ContractRange::new(b_ver, b_min))
        };
        assert!(overlaps(14, 14, 14, 14));
        assert!(overlaps(15, 14, 14, 14));
        assert!(overlaps(14, 14, 15, 14));
        assert!(overlaps(16, 14, 15, 13));
        assert!(!overlaps(14, 14, 13, 13));
        assert!(!overlaps(13, 13, 14, 14));
        assert!(!overlaps(16, 15, 14, 14));
        // Zero floor or inverted range is always rejected.
        assert!(!overlaps(14, 0, 14, 14));
        assert!(!overlaps(14, 14, 14, 0));
        assert!(!overlaps(14, 15, 14, 14));
        assert!(!overlaps(14, 14, 14, 15));
    }

    #[test]
    fn raw_hello_rejects_only_valid_disjoint_ranges() {
        use serde_json::json;

        let own = ContractRange::new(18, 17);
        let legacy = json!({ "contractVersion": 12 });
        assert_eq!(
            ContractRange::advertised(&legacy),
            Some(ContractRange::new(12, 12))
        );
        assert!(own.rejects_hello(&legacy));
        for min in [0, 19] {
            let invalid = json!({ "contractVersion": 18, "minContractVersion": min });
            assert_eq!(ContractRange::advertised(&invalid), None);
            assert!(!own.rejects_hello(&invalid));
        }
        for (version, min, disjoint) in [(16, 15, true), (20, 19, true), (19, 18, false)] {
            let raw = json!({ "contractVersion": version, "minContractVersion": min, "extra": 1 });
            assert_eq!(
                ContractRange::advertised(&raw),
                Some(ContractRange::new(version, min))
            );
            assert_eq!(own.rejects_hello(&raw), disjoint);
        }
    }

    #[test]
    fn min_contract_version_matches_version_policy_toml() {
        let policy: toml::Table = include_str!("../../../contract/version.toml")
            .parse()
            .unwrap();
        let expected = u32::try_from(policy["min_contract_version"].as_integer().unwrap()).unwrap();
        assert_eq!(MIN_CONTRACT_VERSION, expected);
        const {
            assert!(MIN_CONTRACT_VERSION > 0 && MIN_CONTRACT_VERSION <= CONTRACT_VERSION);
        }
    }
}
