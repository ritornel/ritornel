//! The method table: every call of the contract, defined once. See "Schema
//! definition and code generation" in docs/internals/contract.md.
//!
//! A method is a type in this module that implements [`Method`], named for
//! its call: [`ServerHello`] is `server.hello`. The server's dispatcher and
//! the Rust client both take the name, the params type and the result type
//! from that one implementation, so they cannot disagree.
//!
//! A generator walks the table two ways. [`METHODS`] lists each method with
//! its types by name, for anything that needs only text. [`visit_methods`]
//! hands a [`MethodVisitor`] each method as a type, and [`Described`] is
//! what a generator may ask of the params and the result. The TypeScript in
//! `contract/contract.ts` and the JSON Schema in `contract/contract.json`
//! are written that way, by this crate's tests.

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{Capability, Permission};

/// What sort of call a method is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodKind {
    /// It changes only the session it is called on: who the client is, and
    /// what it is subscribed to.
    Session,
    /// It reads and changes nothing.
    Query,
    /// It changes something lasting. Its params carry a `commandId` and
    /// its result is a [`Receipt`](crate::Receipt). Sent again with the
    /// same `commandId`, as a client does when it lost the reply, it is not
    /// carried out twice, and never undoes a command that came after it; the
    /// same `commandId` with other params is refused. A method that says otherwise is
    /// carried out again: a backup and an export each write another folder.
    Command,
}

/// Where a call is answered when the server called is a satellite. Every
/// method says, so a new one is placed on purpose. See "Hub and satellites"
/// in docs/internals/linking.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnSatellite {
    /// On the satellite: what is its own, such as its player.
    Local,
    /// At the hub, forwarded unchanged: reading and changing the library.
    Forward,
    /// Nowhere: it is about something on the hub's machine, which a
    /// satellite does not manage. It is made on the hub.
    Refused(HubOnly),
}

/// What on the hub's machine a call refused on a satellite is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubOnly {
    /// The library's folders and the files in them.
    Folders,
    /// The transcode cache.
    Transcodes,
    /// A folder to sync to.
    DeviceFolders,
    /// The hub's CD drive profiles.
    DiscProfiles,
    /// The Last.fm account.
    Lastfm,
}

/// Whether a method may be called on an authenticated hub–satellite link
/// session, and in which direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkAccess {
    /// Ordinary client sessions only.
    None,
    /// Callable by a linked satellite on its hub.
    SatelliteToHub,
    /// Callable by a verified hub on a satellite's presence connection.
    HubToSatellite,
    /// Callable in either direction across the link (with `player` named when
    /// a satellite routes a playback or queue call up to its hub).
    Bidirectional,
}

impl LinkAccess {
    /// The direction as written in generated contract metadata.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SatelliteToHub => "satellite_to_hub",
            Self::HubToSatellite => "hub_to_satellite",
            Self::Bidirectional => "bidirectional",
        }
    }

    /// Whether a satellite's link session may call this method on its hub.
    pub const fn allows_satellite_to_hub(self) -> bool {
        matches!(self, Self::SatelliteToHub | Self::Bidirectional)
    }

    /// Whether a verified hub may call this method on a satellite's presence connection.
    pub const fn allows_hub_to_satellite(self) -> bool {
        matches!(self, Self::HubToSatellite | Self::Bidirectional)
    }
}

/// One call of the contract.
pub trait Method {
    /// The name on the wire, such as `server.hello`.
    const NAME: &'static str;
    /// What sort of call it is.
    const KIND: MethodKind;
    /// Every permission a session must hold to call this method. Empty when
    /// open to any authenticated session (or restricted by [`Self::LINK_ONLY`]).
    const NEEDS: &'static [Permission];
    /// Whether only a linked satellite server's link session may call this
    /// method.
    const LINK_ONLY: bool;
    /// Whether this method is permitted on an authenticated link session, and
    /// in which direction.
    const LINK_ACCESS: LinkAccess;
    /// Whether this call accepts an optional `player` target ID for Play On
    /// remote routing (`playback.*` and `queue.*` single-player methods).
    const PLAYER_ROUTED: bool;
    /// Whether this local call requires the receiving server to be a hub
    /// (for example `link.invite`).
    const REQUIRES_HUB: bool;
    /// Optional capability flag that the serving endpoint must advertise.
    const REQUIRES_CAPABILITY: Option<Capability>;
    /// Where it is answered when the server called is a satellite.
    const ON_SATELLITE: OnSatellite;
    /// The first contract version in which this method existed.
    const SINCE: u32;
    /// The params. A method that takes none has [`NoParams`](crate::NoParams).
    type Params: Serialize + DeserializeOwned + Described;
    /// The result. It is always an object, so that it can grow fields.
    type Result: Serialize + DeserializeOwned + Described;
}

/// What a generator asks of a method's params and result.
///
/// In this crate's tests it is ts-rs's `TS` and schemars' `JsonSchema`: the
/// type can be written as TypeScript and as JSON Schema. A method whose
/// params or result cannot be does not compile there, so it cannot be left
/// out of `contract/contract.ts` or `contract/contract.json` unnoticed. In
/// every other build it asks nothing and every type has it, so no program
/// is built with ts-rs or schemars.
#[cfg(test)]
pub trait Described: ts_rs::TS + schemars::JsonSchema + 'static {}

#[cfg(test)]
impl<T: ts_rs::TS + schemars::JsonSchema + 'static> Described for T {}

/// What a generator asks of a method's params and result. In this build it
/// asks nothing: see the same trait as this crate's tests have it.
#[cfg(not(test))]
pub trait Described {}

#[cfg(not(test))]
impl<T> Described for T {}

/// One row of the method table, as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodInfo {
    /// The name on the wire.
    pub name: &'static str,
    /// What sort of call it is.
    pub kind: MethodKind,
    /// The permissions a session must hold to call this method.
    pub needs: &'static [Permission],
    /// Whether only a linked satellite server's link session may call this
    /// method.
    pub link_only: bool,
    /// Whether this method is permitted on an authenticated link session, and
    /// in which direction.
    pub link_access: LinkAccess,
    /// Whether this call accepts an optional `player` target ID for Play On
    /// remote routing.
    pub player_routed: bool,
    /// Whether this local call requires the receiving server to be a hub.
    pub requires_hub: bool,
    /// Optional capability flag that the serving endpoint must advertise.
    pub requires_capability: Option<Capability>,
    /// Where it is answered when the server called is a satellite.
    pub on_satellite: OnSatellite,
    /// The first contract version in which this method existed.
    pub since: u32,
    /// The name of the params type in this crate.
    pub params: &'static str,
    /// The name of the result type in this crate.
    pub result: &'static str,
}

/// Something that is shown every method in turn, as a type.
pub trait MethodVisitor {
    /// Called once for each method, in the table's order.
    fn visit<M: Method>(&mut self);
}

const fn default_link_access(
    on_satellite: OnSatellite,
    link_only: bool,
    player_routed: bool,
) -> LinkAccess {
    if player_routed {
        LinkAccess::Bidirectional
    } else if link_only || matches!(on_satellite, OnSatellite::Forward) {
        LinkAccess::SatelliteToHub
    } else {
        LinkAccess::None
    }
}

macro_rules! opt_bool {
    () => {
        false
    };
    ($value:literal) => {
        $value
    };
}

macro_rules! opt_since {
    () => {
        crate::MIN_CONTRACT_VERSION
    };
    ($value:literal) => {
        $value
    };
}

macro_rules! opt_capability {
    () => {
        None
    };
    ($cap:ident) => {
        Some(Capability::$cap)
    };
}

macro_rules! opt_link_access {
    ($on_sat:expr, $link_only:expr, $player_routed:expr $(,)?) => {
        default_link_access($on_sat, $link_only, $player_routed)
    };
    ($on_sat:expr, $link_only:expr, $player_routed:expr, $access:ident) => {
        LinkAccess::$access
    };
}

macro_rules! resolve_ty {
    ($name:ident) => {
        crate::$name
    };
    ($outer:ident < $inner:ident >) => {
        crate::$outer<crate::$inner>
    };
}

macro_rules! ty_name {
    ($name:ident) => {
        stringify!($name)
    };
    ($outer:ident < $inner:ident >) => {
        concat!(stringify!($outer), "<", stringify!($inner), ">")
    };
}

macro_rules! check_kind_result {
    (Command, $outer:ident $(< $inner:ident >)?) => {
        const _: fn(&resolve_ty!($outer $(< $inner >)?)) -> &crate::Receipt =
            <resolve_ty!($outer $(< $inner >)?) as crate::CommandResult>::receipt;
    };
    (Session, $outer:ident $(< $inner:ident >)?) => {};
    (Query, $outer:ident $(< $inner:ident >)?) => {};
}

/// Defines the table: a type for each method, [`METHODS`] and
/// [`visit_methods`].
macro_rules! methods {
    ($(
        $(#[$doc:meta])*
        $marker:ident: $name:literal, $kind:ident, needs: [$($perm:ident),* $(,)?],
        $params:ident => $result:ident $(<$arg:ident>)?,
        on_satellite: $place:ident $(($hub_only:ident))?
        $(, since: $since:literal)?
        $(, link_only: $link_only:literal)?
        $(, link_access: $link_access:ident)?
        $(, player_routed: $player_routed:literal)?
        $(, requires_hub: $requires_hub:literal)?
        $(, capability: $capability:ident)?;
    )*) => {
        $(
            $(#[$doc])*
            #[derive(Debug, Clone, Copy)]
            pub struct $marker;

            check_kind_result!($kind, $result $(<$arg>)?);

            impl Method for $marker {
                const NAME: &'static str = $name;
                const KIND: MethodKind = MethodKind::$kind;
                const NEEDS: &'static [Permission] = &[$(Permission::$perm),*];
                const LINK_ONLY: bool = opt_bool!($($link_only)?);
                const PLAYER_ROUTED: bool = opt_bool!($($player_routed)?);
                const REQUIRES_HUB: bool = opt_bool!($($requires_hub)?);
                const REQUIRES_CAPABILITY: Option<Capability> = opt_capability!($($capability)?);
                const ON_SATELLITE: OnSatellite =
                    OnSatellite::$place $((HubOnly::$hub_only))?;
                const LINK_ACCESS: LinkAccess = opt_link_access!(
                    Self::ON_SATELLITE,
                    Self::LINK_ONLY,
                    Self::PLAYER_ROUTED
                    $(, $link_access)?
                );
                const SINCE: u32 = opt_since!($($since)?);
                type Params = crate::$params;
                type Result = resolve_ty!($result $(<$arg>)?);
            }

            impl $marker {
                const INFO: MethodInfo = MethodInfo {
                    name: <Self as Method>::NAME,
                    kind: <Self as Method>::KIND,
                    needs: <Self as Method>::NEEDS,
                    link_only: <Self as Method>::LINK_ONLY,
                    link_access: <Self as Method>::LINK_ACCESS,
                    player_routed: <Self as Method>::PLAYER_ROUTED,
                    requires_hub: <Self as Method>::REQUIRES_HUB,
                    requires_capability: <Self as Method>::REQUIRES_CAPABILITY,
                    on_satellite: <Self as Method>::ON_SATELLITE,
                    since: <Self as Method>::SINCE,
                    params: stringify!($params),
                    result: ty_name!($result $(<$arg>)?),
                };
            }
        )*

        /// Every method of the contract. See "Method summary" in
        /// docs/internals/contract.md.
        pub const METHODS: &[MethodInfo] = &[$(
            $marker::INFO,
        )*];

        /// Exhaustive discriminant for every method in [`METHODS`].
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum MethodId {
            $($marker,)*
        }

        impl MethodId {
            /// Looks up a method by its wire name.
            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($name => Some(Self::$marker),)*
                    _ => None,
                }
            }

            /// The static metadata row for this method.
            pub const fn info(self) -> &'static MethodInfo {
                match self {
                    $(Self::$marker => &$marker::INFO,)*
                }
            }
        }

        /// Shows `visitor` every method, in [`METHODS`]' order.
        pub fn visit_methods<V: MethodVisitor>(visitor: &mut V) {
            $(visitor.visit::<$marker>();)*
        }
    };
}

methods! {
    /// `server.hello`: the handshake. The client says who it is and the
    /// server answers with its descriptor. It is the first call on a
    /// socket, and every other call is refused until it has succeeded.
    ServerHello: "server.hello", Session, needs: [],
    HelloParams => Descriptor, on_satellite: Local, link_access: SatelliteToHub;

    /// `server.status`: the health of the server, for a person or an agent
    /// explaining a failure. Filesystem paths are omitted unless the session
    /// also holds `folders:manage`.
    ServerStatus: "server.status", Query, needs: [StatusRead],
    NoParams => ServerStatus, on_satellite: Local;

    /// `servers.list`: every server this one knows, itself included. A
    /// client joins the copies of a track against it.
    ServersList: "servers.list", Query, needs: [],
    NoParams => ServersList, on_satellite: Local;

    /// `players.list`: the places this library can play.
    PlayersListCall: "players.list", Query, needs: [],
    NoParams => PlayersList, on_satellite: Local, link_access: SatelliteToHub;

    /// `events.subscribe`: adds topics to what this session is sent. Each
    /// topic checks its own permission requirement.
    EventsSubscribe: "events.subscribe", Session, needs: [],
    TopicsParams => Subscriptions, on_satellite: Local, link_access: SatelliteToHub;

    /// `events.unsubscribe`: removes topics from what this session is sent.
    /// No event on those topics follows the response.
    EventsUnsubscribe: "events.unsubscribe", Session, needs: [],
    TopicsParams => Subscriptions, on_satellite: Local, link_access: SatelliteToHub;

    /// `library.create`: creates a library on this server and makes the
    /// server its hub. A server that has a library already refuses with
    /// `conflict`.
    LibraryCreate: "library.create", Command, needs: [ServerManage],
    LibraryCreateParams => LibraryCreated, on_satellite: Refused(Folders);

    /// `sources.list`: every folder the library scans. Paths are omitted
    /// unless the session also holds `folders:manage`.
    SourcesList: "sources.list", Query, needs: [LibraryRead],
    NoParams => SourcesList, on_satellite: Forward;

    /// `sources.add`: adds a folder on this server as a named root. The
    /// server only ever reads it. A name the library has already is
    /// refused with `conflict`. A server that holds no library refuses with
    /// `unavailable` and the detail `reason: "no_library"`, having written
    /// nothing: a client that means to make one calls `library.create` and
    /// sends the same command again.
    SourcesAdd: "sources.add", Command, needs: [FoldersManage],
    SourcesAddParams => SourceAdded, on_satellite: Refused(Folders);

    /// `library.scan`: starts a scan of a source as a job, and returns the
    /// job. A source that is being scanned returns the job that is running.
    LibraryScan: "library.scan", Command, needs: [LibraryWrite],
    ScanStartParams => ScanStarted, on_satellite: Forward;

    /// Starts a transcode job: encodes tracks to a profile, or prunes the
    /// cache to its budget.
    TranscodeRun: "transcode.run", Command, needs: [ServerManage],
    TranscodeRunParams => JobStarted, on_satellite: Refused(Transcodes);

    /// `jobs.list`: the newest jobs, newest first.
    JobsList: "jobs.list", Query, needs: [StatusRead],
    NoParams => JobsList, on_satellite: Forward;

    /// `jobs.get`: one job, with the first of its items that failed.
    JobsGet: "jobs.get", Query, needs: [StatusRead],
    JobGetParams => JobDetail, on_satellite: Forward;

    /// `jobs.cancel`: asks a job to stop. It stops after the step in
    /// flight, and what it has committed stays.
    JobsCancel: "jobs.cancel", Command, needs: [LibraryWrite],
    JobCancelParams => JobCanceled, on_satellite: Forward;

    /// `library.stats`: what the library holds and what the scans made of
    /// it.
    LibraryStats: "library.stats", Query, needs: [LibraryRead],
    NoParams => LibraryStats, on_satellite: Forward;

    /// `ops.identityReview`: every binding marked for review, with the
    /// candidate it nearly matched and why it did not bind. It names files
    /// by path, so it needs `folders:manage`.
    OpsIdentityReview: "ops.identityReview", Query, needs: [FoldersManage],
    NoParams => ReviewList, on_satellite: Refused(Folders);

    // Stateless list/locate RPCs keep `Forward` until satellite local-replica reads land.
    /// `artists.list`: stateless page of artists matching a query.
    ArtistsList: "artists.list", Query, needs: [LibraryRead],
    ListParams => Page<ArtistRow>, on_satellite: Forward;

    /// `albums.list`: stateless page of albums matching a query.
    AlbumsList: "albums.list", Query, needs: [LibraryRead],
    ListParams => Page<AlbumTile>, on_satellite: Forward;

    /// `tracks.list`: stateless page of tracks matching a query.
    TracksList: "tracks.list", Query, needs: [LibraryRead],
    ListParams => Page<TrackRow>, on_satellite: Forward;

    /// `artists.locate`: locates an artist by ID or prefix in `artists.list` order.
    ArtistsLocate: "artists.locate", Query, needs: [LibraryRead],
    ArtistsLocateParams => Located, on_satellite: Forward;

    /// `albums.locate`: locates an album by ref or prefix in `albums.list` order.
    AlbumsLocate: "albums.locate", Query, needs: [LibraryRead],
    AlbumsLocateParams => Located, on_satellite: Forward;

    /// `tracks.locate`: locates a track by ID or prefix in `tracks.list` order.
    TracksLocate: "tracks.locate", Query, needs: [LibraryRead],
    TracksLocateParams => Located, on_satellite: Forward;

    /// `library.search`: the few artists, records and songs whose names
    /// match what was typed, best first, for the results under the search
    /// field.
    LibrarySearch: "library.search", Query, needs: [LibraryRead],
    SearchParams => SearchResults, on_satellite: Forward;

    /// `albums.get`: one release, with its tracks in disc and track order
    /// and the other versions of its group. Given a release group, the
    /// release the group is set to show.
    AlbumsGet: "albums.get", Query, needs: [LibraryRead],
    AlbumGetParams => AlbumPage, on_satellite: Forward;

    /// `albums.credits`: who made one album, as the services say that its
    /// release was asked about. It waits for none of them. Given a release
    /// group, the release the group is set to show.
    AlbumsCredits: "albums.credits", Query, needs: [LibraryRead],
    AlbumGetParams => AlbumCredits, on_satellite: Forward, since: 21;

    /// `artists.get`: one artist, as the Artists list has them, and the
    /// colour of their picture.
    ArtistsGet: "artists.get", Query, needs: [LibraryRead],
    ArtistGetParams => ArtistPage, on_satellite: Forward;

    /// `media.token`: the token a page puts in the query string of a media
    /// URL. It is the same for the life of the session.
    MediaTokenCall: "media.token", Session, needs: [LibraryRead],
    NoParams => MediaToken, on_satellite: Local;

    /// `playback.get`: the player's state, whole.
    PlaybackGet: "playback.get", Query, needs: [PlaybackControl],
    PlaybackGetParams => PlaybackState, on_satellite: Local, player_routed: true, capability: Playback;

    /// `playback.move`: pauses a place, loads its queue on another and releases the source.
    PlaybackMove: "playback.move", Command, needs: [PlaybackControl],
    PlaybackMoveParams => Receipt, on_satellite: Forward, capability: Players;

    /// `playback.setMediaTarget`: which player this machine's media keys
    /// control and its system shows as playing. Kept in memory, and always
    /// about the server called: it is never forwarded.
    PlaybackSetMediaTarget: "playback.setMediaTarget", Session, needs: [PlaybackControl],
    SetMediaTargetParams => MediaTarget, on_satellite: Local;

    /// `playback.play`: replaces the queue with what it names and plays it.
    PlaybackPlay: "playback.play", Command, needs: [PlaybackControl],
    PlaybackPlayParams => PlaybackChanged, on_satellite: Local, player_routed: true, capability: Playback;

    /// `playback.pause`: pauses. Paused already, it changes nothing.
    PlaybackPause: "playback.pause", Command, needs: [PlaybackControl],
    PlaybackCommandParams => PlaybackChanged, on_satellite: Local, player_routed: true, capability: Playback;

    /// `playback.resume`: plays on from where the player is: after a pause,
    /// a stop or a restart.
    PlaybackResume: "playback.resume", Command, needs: [PlaybackControl],
    PlaybackCommandParams => PlaybackChanged, on_satellite: Local, player_routed: true, capability: Playback;

    /// `playback.stop`: stops, and the entry starts again from its
    /// beginning.
    PlaybackStop: "playback.stop", Command, needs: [PlaybackControl],
    PlaybackCommandParams => PlaybackChanged, on_satellite: Local, player_routed: true, capability: Playback;

    /// `playback.seek`: moves the entry it names to a position.
    PlaybackSeek: "playback.seek", Command, needs: [PlaybackControl],
    PlaybackSeekParams => PlaybackChanged, on_satellite: Local, player_routed: true, capability: Playback;

    /// `playback.skip`: skips from the entry it names, forward or back.
    PlaybackSkip: "playback.skip", Command, needs: [PlaybackControl],
    PlaybackSkipParams => PlaybackChanged, on_satellite: Local, player_routed: true, capability: Playback;

    /// `playback.jump`: plays the entry it names now, from its beginning.
    PlaybackJump: "playback.jump", Command, needs: [PlaybackControl],
    PlaybackJumpParams => PlaybackChanged, on_satellite: Local, player_routed: true, capability: Playback;

    /// `playback.set`: the player's settings, as absolute values: the
    /// volume, whether it is muted, shuffle and repeat.
    PlaybackSet: "playback.set", Command, needs: [PlaybackControl],
    PlaybackSetParams => PlaybackChanged, on_satellite: Local, player_routed: true, capability: Playback;

    /// `queue.window`: a window of the queue, in queue order, in play
    /// order or from the entry after the current one, with its revision.
    QueueWindow: "queue.window", Query, needs: [PlaybackControl],
    QueueWindowParams => QueueWindow, on_satellite: Local, player_routed: true, capability: Playback;

    /// Changes the queue: adds to it, removes from it, moves within it, or
    /// clears it.
    QueueEdit: "queue.edit", Command, needs: [PlaybackControl],
    QueueEditParams => PlaybackChanged, on_satellite: Local, player_routed: true,
    capability: Playback;

    /// `player.loadTracks`: hub-resolved track list for remote play or queue
    /// addition on a linked satellite player.
    PlayerLoadTracks: "player.loadTracks", Command, needs: [PlaybackControl],
    PlayerLoadTracksParams => PlaybackChanged, on_satellite: Local, link_only: true,
    link_access: HubToSatellite, capability: Playback;

    /// `sources.items`: the tracks of the files in a folder of one of this
    /// server's roots, in the order they are played. It takes a path, so
    /// it needs `folders:manage`.
    SourcesItems: "sources.items", Query, needs: [FoldersManage],
    SourcesItemsParams => SourceItems, on_satellite: Refused(Folders);

    /// `history.recent`: the newest plays, newest first. For unpaginated
    /// recent listening, this is how history is read.
    HistoryRecent: "history.recent", Query, needs: [LibraryRead],
    HistoryRecentParams => RecentPlays, on_satellite: Forward;

    /// `history.onThisDay`: the plays that count on one day of the year,
    /// in every year.
    HistoryOnThisDay: "history.onThisDay", Query, needs: [LibraryRead],
    OnThisDayParams => OnThisDay, on_satellite: Forward;

    /// `history.artist`: what an artist's page says of the listener's
    /// history with them: the sentence, the plays by year and the records
    /// played most.
    HistoryArtist: "history.artist", Query, needs: [LibraryRead],
    HistoryArtistParams => HistoryOf, on_satellite: Forward;

    /// `history.album`: what an album's page says of the listener's history
    /// with it, across every version of it: the sentence and the plays by
    /// year.
    HistoryAlbum: "history.album", Query, needs: [LibraryRead],
    HistoryAlbumParams => HistoryOf, on_satellite: Forward;

    /// `history.artists`: every artist heard, with files or not, by their
    /// plays or when they were first or last heard.
    HistoryArtists: "history.artists", Query, needs: [LibraryRead],
    HeardListParams => HeardArtists, on_satellite: Forward;

    /// `history.albums`: every album heard, with files or not, by its plays
    /// or when it was first or last heard.
    HistoryAlbums: "history.albums", Query, needs: [LibraryRead],
    HeardListParams => HeardAlbums, on_satellite: Forward;

    /// `history.recording`: what Lean back says about a song and its record,
    /// one fact at a time.
    HistoryRecording: "history.recording", Query, needs: [LibraryRead],
    RecordingHistoryParams => RecordingHistory, on_satellite: Forward;

    /// `history.stream`: the listener's whole history by month, in layers by
    /// the year each artist was first heard, with the artists that lead each
    /// layer. Legacy: it stays for clients before contract 20 ("Compatibility"
    /// in docs/internals/contract.md).
    HistoryStreamCall: "history.stream", Query, needs: [LibraryRead],
    NoParams => HistoryStream, on_satellite: Forward;

    /// `history.span`: the totals of a scope and its plays in buckets by year,
    /// month, day, hour of each day, or hour of the day, optionally in layers,
    /// with each bucket's top subjects and a description of the scope's
    /// subject.
    HistorySpanCall: "history.span", Query, needs: [LibraryRead],
    HistorySpanParams => HistorySpan, on_satellite: Forward, since: 20;

    /// `history.songs`: every song heard in a scope, ranked, with the albums
    /// it was heard from.
    HistorySongs: "history.songs", Query, needs: [LibraryRead],
    HeardListParams => HeardSongs, on_satellite: Forward, since: 20;

    /// `history.plays`: the plays in a scope or around one play, in the order
    /// they were played, with where each listening session begins.
    HistoryPlaysCall: "history.plays", Query, needs: [LibraryRead],
    HistoryPlaysParams => HistoryPlays, on_satellite: Forward, since: 20;

    /// `history.sessions`: the listening sessions in a scope, each with its
    /// plays, or with the plays around each play of a subject and a count of
    /// those left out between.
    HistorySessionsCall: "history.sessions", Query, needs: [LibraryRead],
    HistorySessionsParams => HistorySessions, on_satellite: Forward, since: 20;

    /// `history.session`: one listening session, opened from any play in it
    /// and read a page at a time to either end.
    HistorySessionCall: "history.session", Query, needs: [LibraryRead],
    HistorySessionParams => HistorySessionPage, on_satellite: Forward, since: 20;

    /// `history.neighbors`: the songs played next after one song, or just
    /// before it, in the same listening session
    /// ([`HistoryNeighborsParams`](crate::HistoryNeighborsParams) has the
    /// rule).
    HistoryNeighbors: "history.neighbors", Query, needs: [LibraryRead],
    HistoryNeighborsParams => NeighborSongs, on_satellite: Forward, since: 20;

    /// `history.search`: the artists, albums and songs heard in a scope whose
    /// names match a text.
    HistorySearch: "history.search", Query, needs: [LibraryRead],
    HistorySearchParams => HistorySearchResults, on_satellite: Forward, since: 20;

    /// `history.rebuild`: derives every play again from what the sources
    /// reported and writes those that differ, a batch at a time, or says what
    /// that would change.
    HistoryRebuild: "history.rebuild", Command, needs: [LibraryWrite],
    HistoryRebuildParams => HistoryRebuilt, on_satellite: Forward;

    /// `history.timeZones`: the zones the listener was in, by date, which date
    /// a play whose source gave no zone.
    HistoryTimeZones: "history.timeZones", Query, needs: [LibraryRead],
    NoParams => TimeZonePeriods, on_satellite: Forward;

    /// `history.setTimeZones`: replaces the zones the listener was in, and
    /// derives the plays again with them.
    HistorySetTimeZones: "history.setTimeZones", Command, needs: [LibraryWrite],
    SetTimeZonesParams => TimeZonesSet, on_satellite: Forward;

    /// `tracks.get`: one track, with its plays and the loves that reach it.
    TracksGet: "tracks.get", Query, needs: [LibraryRead],
    TrackGetParams => TrackDetail, on_satellite: Forward;

    /// `library.setRating`: the listener's stars for a recording, or none.
    LibrarySetRating: "library.setRating", Command, needs: [LibraryWrite],
    RatingSetParams => RatingSet, on_satellite: Forward;

    /// `lastfm.status`: whether this server has Last.fm, the account it is
    /// signed in to, and whether it scrobbles.
    LastfmStatusCall: "lastfm.status", Query, needs: [StatusRead],
    NoParams => LastfmStatus, on_satellite: Forward;

    /// `lastfm.signInStart`: asks Last.fm for a sign-in, and answers with
    /// the address where the listener approves it. The sign-in is this
    /// session's.
    LastfmSignInStart: "lastfm.signInStart", Session, needs: [ServicesConnect],
    NoParams => SignInStarted, on_satellite: Refused(Lastfm), capability: Lastfm;

    /// `lastfm.signInFinish`: once the listener has approved the sign-in,
    /// exchanges it for a session and keeps it. Before that it answers
    /// `accepted`, and is called again. The sign-in it names, not its key,
    /// is what makes sending it again safe: once finished, it answers with
    /// the same account, and its receipt is made and not stored.
    LastfmSignInFinish: "lastfm.signInFinish", Command, needs: [ServicesConnect],
    SignInFinishParams => SignInFinished, on_satellite: Refused(Lastfm), capability: Lastfm;

    /// `lastfm.signOut`: forgets the session. What was imported stays.
    LastfmSignOut: "lastfm.signOut", Command, needs: [ServicesConnect],
    KeyParams => SignedOut, on_satellite: Refused(Lastfm), capability: Lastfm;

    /// `lastfm.sync`: starts the import of what is new in the account's
    /// history, and of its loved tracks, as a job.
    LastfmSync: "lastfm.sync", Command, needs: [LibraryWrite],
    LastfmSyncParams => LastfmSyncStarted, on_satellite: Forward, capability: Lastfm;

    /// `lastfm.setScrobbling`: sends the plays that count to Last.fm from
    /// now on, or stops.
    LastfmSetScrobbling: "lastfm.setScrobbling", Command, needs: [ServicesConnect],
    ScrobblingParams => ScrobblingSet, on_satellite: Refused(Lastfm), capability: Lastfm;

    /// `lastfm.report`: how much of the imported history matched the
    /// library, and the tracks the matcher was not sure of.
    LastfmReportCall: "lastfm.report", Query, needs: [LibraryRead],
    LastfmReportParams => LastfmReport, on_satellite: Forward, capability: Lastfm;

    /// `imports.stage`: keeps one piece of a run of streams read from an
    /// archive on the hub, for a dry run. The library is not written.
    ImportsStage: "imports.stage", Command, needs: [LibraryWrite],
    ImportsStageParams => ImportsStaged, on_satellite: Forward;

    /// Starts a job that tries a staged run without writing, applies it, or
    /// undoes an applied one.
    ImportsRun: "imports.run", Command, needs: [LibraryWrite],
    ImportsRunParams => ImportsJobStarted, on_satellite: Forward;

    /// `imports.get`: a staged run, with its last report and, once applied,
    /// the run as the library holds it.
    ImportsGet: "imports.get", Query, needs: [LibraryRead],
    ImportsGetParams => ImportRun, on_satellite: Forward;

    /// `imports.list`: every run the library holds, newest first.
    ImportsList: "imports.list", Query, needs: [LibraryRead],
    NoParams => ImportRuns, on_satellite: Forward;

    /// `images.import`: adds a picture folder on this server as a
    /// named root, if it is not one, and takes each artist's portrait from
    /// it, dropping those it no longer chooses. The server only ever reads
    /// it.
    ImagesImport: "images.import", Command, needs: [FoldersManage],
    ImportImagesParams => ImagesImported, on_satellite: Refused(Folders);

    /// `images.folders`: the picture folders, with where each is on
    /// this server, and what the last import did. It names paths, so it
    /// needs `folders:manage`.
    ImagesFolders: "images.folders", Query, needs: [FoldersManage],
    NoParams => ImageFolders, on_satellite: Refused(Folders);

    /// `sources.setWatching`: turns watching the library's folders for
    /// changes on or off for this machine, and keeps it so. It answers with
    /// watching as the status then says it.
    SourcesSetWatching: "sources.setWatching", Command, needs: [FoldersManage],
    WatchingParams => WatchingSet, on_satellite: Refused(Folders);

    /// `library.settings`: the library's settings, each with what gave it.
    /// A satellite answers with its hub's.
    LibrarySettingsCall: "library.settings", Query, needs: [LibraryRead],
    NoParams => LibrarySettings, on_satellite: Forward;

    /// `library.setSettings`: changes the library's settings, and keeps
    /// them with it. A satellite's call is its hub's to answer.
    LibrarySetSettings: "library.setSettings", Command, needs: [LibraryWrite],
    SetLibrarySettingsParams => LibrarySettingsSet, on_satellite: Forward;

    /// Sets or clears the library's own value for fields of a release's,
    /// recording's or track's metadata, which wins over its files' tags.
    LibraryEditMetadata: "library.editMetadata", Command, needs: [LibraryWrite],
    EditMetadataParams => Receipt, on_satellite: Forward;

    /// `server.backup`: copies this server's databases into a new folder in
    /// the place its backups go, and answers when the copy is whole. It
    /// fails with `invalid` when no place is named, and with `unavailable`
    /// when the place cannot be written to now. Sent again, even with the
    /// same key, it takes another backup: the receipt is made and not
    /// stored.
    ServerBackup: "server.backup", Command, needs: [ServerManage],
    BackupParams => BackedUp, on_satellite: Local;

    /// `history.export`: writes the record into a new folder of its own in
    /// the folder named, readable without Ritornel: every observation,
    /// every rating and what became of every play sent to a service, as
    /// JSON Lines, and the plays derived from them as a table. Which plays
    /// there are, what makes each and whether it counts can be derived
    /// again from the other files alone, by the rule the manifest names. It
    /// answers when the folder is whole. Sent again, even
    /// with the same key, it writes another: the receipt is made and not
    /// stored.
    HistoryExport: "history.export", Command, needs: [FoldersManage],
    HistoryExportParams => HistoryExported, on_satellite: Refused(Folders);

    /// `health.dismiss`: sets aside the scrobbles that ended unknown,
    /// withdrawn or refused until now, so that the status stops saying the record has
    /// stopped for them. A new one says it again. What else stops the
    /// record ends only when it is put right.
    HealthDismiss: "health.dismiss", Command, needs: [LibraryWrite],
    DismissParams => Dismissed, on_satellite: Forward;

    /// `link.invite`: on a hub listening on the private network, makes a
    /// one-time link, good for ten minutes, that another server joins with
    /// to become this hub's satellite.
    LinkInvite: "link.invite", Session, needs: [AccessManage],
    LinkInviteParams => LinkInvite, on_satellite: Local, requires_hub: true;

    /// `link.manage`: joins a hub (`join`), unlinks a satellite or this
    /// server (`unlink`), or rotates a satellite's link token (`rotate`).
    LinkManage: "link.manage", Command, needs: [AccessManage],
    LinkManageParams => LinkManaged, on_satellite: Local;

    /// `link.status`: this server's hub, if it is a satellite, or its
    /// satellites, if it is a hub.
    LinkStatusCall: "link.status", Query, needs: [StatusRead],
    NoParams => LinkStatus, on_satellite: Local;

    /// `link.tracks`: on a hub, what a satellite's player reads of the
    /// library: what tracks show, a release's tracks in order, and whom a
    /// player plays for.
    LinkTracksCall: "link.tracks", Query, needs: [LibraryRead],
    LinkTracksParams => LinkTracks, on_satellite: Local, link_only: true;

    /// `link.copies`: on a hub, the masters of a track, best first, for a
    /// satellite to fetch and play.
    LinkCopiesCall: "link.copies", Query, needs: [LibraryRead],
    LinkCopiesParams => LinkCopies, on_satellite: Local, link_only: true;

    /// `link.observation`: on a hub, takes in one listen a satellite's player
    /// recorded, from the satellite's link session alone and only for its
    /// own player. Keyed on the listen's ID, so sent again it changes
    /// nothing. A listen whose `observationId` another observation already
    /// holds is refused as `idempotency_mismatch`.
    LinkObservation: "link.observation", Command, needs: [LibraryRead, StatusRead],
    LinkObservationParams => LinkObserved, on_satellite: Local, link_only: true;

    /// `link.event`: a live player event from a satellite's presence connection.
    LinkEvent: "link.event", Session, needs: [LibraryRead, StatusRead],
    LinkPlayerEvent => Acknowledged, on_satellite: Local, link_only: true;

    /// `link.handoff`: one step of a move, accepted only from the player's hub.
    LinkHandoff: "link.handoff", Session, needs: [PlaybackControl],
    LinkHandoffParams => HandoffResult, on_satellite: Local, link_only: true, link_access: HubToSatellite, capability: Playback;

    /// `link.ping`: on a hub, a satellite's word, every few seconds, that
    /// it is there and whether it plays. A satellite that plays keeps the
    /// hub's machine awake; the ping alone does not.
    LinkPing: "link.ping", Session, needs: [StatusRead],
    LinkPingParams => LinkPinged, on_satellite: Local, link_only: true;

    /// `link.renew`: on a hub, issues a satellite another link session in
    /// place of the one it calls on, which holds until the new one is
    /// used. The satellite proves it holds its key, so a token alone does
    /// not renew itself, and each attempt is answered once.
    LinkRenew: "link.renew", Session, needs: [],
    LinkRenewParams => LinkRenewed, on_satellite: Local, link_only: true;

    /// `link.confirm`: on a hub, a satellite's word, on its new link
    /// session, that it keeps the new token: the sessions issued to it
    /// before are revoked and their connections closed. `server.hello` on
    /// the new session does the same, so a satellite that stopped in
    /// between confirms as it reconnects.
    LinkConfirm: "link.confirm", Session, needs: [],
    NoParams => Acknowledged, on_satellite: Local, link_only: true;

    /// `server.settings`: the settings of the server called, each with
    /// what gave it. A satellite answers with its own. Paths are omitted
    /// unless the session also holds `folders:manage`.
    ServerSettingsCall: "server.settings", Query, needs: [ServerManage],
    NoParams => ServerSettings, on_satellite: Local;

    /// `server.setSettings`: changes the settings of the server called
    /// that a call may change, and keeps them with it. A satellite changes
    /// its own.
    ServerSetSettings: "server.setSettings", Command, needs: [ServerManage],
    SetServerSettingsParams => ServerSettingsSet, on_satellite: Local;

    /// `curation.discs`: each disc layout the library's sidecars give:
    /// every one, or one folder's with the file at each position. It names
    /// paths, so it needs `folders:manage`.
    CurationDiscs: "curation.discs", Query, needs: [FoldersManage],
    DiscsParams => DiscList, on_satellite: Refused(Folders);

    /// `curation.lookup`: asks MusicBrainz about the discs of one album,
    /// a release or a folder, and keeps each reply. A disc with a reply is
    /// not asked about again unless `again` says to. It is refused as
    /// `unavailable` with the reason `lookups_off` until
    /// `library.setSettings` allows it, and as `unsupported` with the reason
    /// `not_built` on a server built without MusicBrainz.
    CurationLookup: "curation.lookup", Command, needs: [LibraryWrite],
    LookupParams => LookupDone, on_satellite: Forward, capability: CurationLookup;

    /// What the curation of the library stands at, and its open proposals.
    CurationListCall: "curation.list", Query, needs: [LibraryRead],
    NoParams => CurationList, on_satellite: Forward;

    /// `curation.get`: one proposal whole: its files, what it rests on,
    /// and the values a yes to each candidate would put on the files.
    CurationGet: "curation.get", Query, needs: [LibraryRead],
    ProposalGetParams => ProposalGot, on_satellite: Forward;

    /// `curation.preview`: what proposals, each with a candidate, would
    /// change, as one: the albums now and after. It writes nothing.
    CurationPreview: "curation.preview", Query, needs: [LibraryRead],
    PreviewParams => PreviewShown, on_satellite: Forward;

    /// Answers curation proposals: confirms, declines, keeps releases apart,
    /// or undoes earlier answers.
    CurationApply: "curation.apply", Command, needs: [LibraryWrite],
    CurationApplyParams => Answered, on_satellite: Forward;

    /// `curation.answers`: the ledger of answers, newest first, a page
    /// at a time.
    CurationAnswers: "curation.answers", Query, needs: [LibraryRead],
    AnswersParams => AnswerList, on_satellite: Forward;

    /// `curation.answer`: one answer, with what it rested on and said
    /// as it was kept when it was given.
    CurationAnswer: "curation.answer", Query, needs: [LibraryRead],
    AnswerParams => AnswerGot, on_satellite: Forward;

    /// `identification.list`: what was decided about which album at an online
    /// service each release is, a page at a time, and whether the hub looks
    /// albums up by itself.
    IdentificationListCall: "identification.list", Query, needs: [LibraryRead],
    IdentificationListParams => IdentificationList, on_satellite: Forward, since: 21;

    /// `identification.choose`: a release is this album, as it is listed or as
    /// the listener names it, which the hub looks up. It looks for no other
    /// from then on.
    IdentificationChoose: "identification.choose", Command, needs: [LibraryWrite],
    IdentificationChooseParams => MatchChosen, on_satellite: Forward, since: 21;

    /// `identification.refuse`: a release is not the album that is listed for
    /// it, which the hub never finds for its files again.
    IdentificationRefuse: "identification.refuse", Command, needs: [LibraryWrite],
    IdentificationRefuseParams => MatchRefused, on_satellite: Forward, since: 21;

    /// `identification.undo`: takes a choice or a refusal back, and has the hub
    /// look for the album again.
    IdentificationUndo: "identification.undo", Command, needs: [LibraryWrite],
    IdentificationUndoParams => MatchUndone, on_satellite: Forward, since: 21;

    /// `lookups.status`: how far the hub's online lookups are, which services
    /// it asks, and what is in the way of any. It starts no lookup.
    LookupsStatusCall: "lookups.status", Query, needs: [LibraryRead],
    NoParams => LookupsStatus, on_satellite: Forward, since: 22;

    /// `ops.db`: read-only summary of `server.db` and (on a hub)
    /// `library.db`—file/WAL sizes, migration checksums, tables grouped by
    /// durability layer with columns, indexes, triggers, row counts, and
    /// queue depths.
    OpsDbCall: "ops.db", Query, needs: [StatusRead, ServerManage],
    NoParams => DbInspection, on_satellite: Local;

    /// `ops.table`: paged read-only view of one allowlisted table in
    /// `library.db` or `server.db`, excluding secret/session tables and
    /// redacting host paths when the caller lacks `folders:manage`.
    OpsTable: "ops.table", Query, needs: [ServerManage, LibraryRead],
    OpsTableParams => TablePage, on_satellite: Local;

    /// `ops.entity`: full provenance chain for a recording, track, release,
    /// source item, or audio asset across source items, revisions, audio
    /// assets, claims, and exclusions.
    /// Absolute paths are included only when the caller holds `folders:manage`.
    OpsEntity: "ops.entity", Query, needs: [LibraryRead],
    OpsEntityParams => EntityProvenance, on_satellite: Forward;

    /// `ops.play`: derived `play_event` together with its raw
    /// `history_observation` rows, join/dedupe reasons, `history_delivery`
    /// rows, and the corrections that target it.
    OpsPlay: "ops.play", Query, needs: [LibraryRead],
    OpsPlayParams => PlayProvenance, on_satellite: Forward;

    /// `ops.conflicts`: paged `history_ingest_conflict` rows alongside
    /// stuck/refused/unknown `history_delivery` rows and waiting `outbox`
    /// items.
    OpsConflicts: "ops.conflicts", Query, needs: [StatusRead, LibraryRead],
    OpsConflictsParams => ConflictsReport, on_satellite: Forward;

    /// `ops.revisions`: paged `library_revision` write log, newest first.
    OpsRevisions: "ops.revisions", Query, needs: [StatusRead],
    OpsRevisionsParams => LibraryRevisionsPage, on_satellite: Forward;

    /// `ops.runtime`: on-demand process, audio pipeline, satellite link,
    /// and outbox telemetry. Routable to a linked satellite through the hub
    /// via `serverId`.
    OpsRuntime: "ops.runtime", Query, needs: [StatusRead, ServerManage],
    OpsRuntimeParams => RuntimeSnapshot, on_satellite: Local, link_access: HubToSatellite;

    /// `ops.logs`: bounded tail of structured JSONL log entries in
    /// chronological order. Routable to a linked satellite through the hub
    /// via `serverId`. Requires `folders:manage` because log lines can carry
    /// host paths.
    OpsLogsCall: "ops.logs", Query, needs: [StatusRead, ServerManage, FoldersManage],
    OpsLogsParams => OpsLogs, on_satellite: Local, link_access: HubToSatellite;

    /// `devices.list`: every portable player and synced folder that is not
    /// forgotten. A satellite answers with its hub's, as it does every
    /// `devices.*` call but `devices.addFolder`.
    DevicesList: "devices.list", Query, needs: [LibraryRead],
    NoParams => DeviceList, on_satellite: Forward, capability: Devices;

    /// `devices.get`: one device whole: what is known of it, its room, its
    /// settings and rules, what the next sync would do, and the run under
    /// way or the last.
    DevicesGet: "devices.get", Query, needs: [LibraryRead],
    DeviceParams => DeviceDetail, on_satellite: Forward, capability: Devices;

    /// `devices.formats`: each format the hub can make and the device
    /// plays, with what the device's rules come to in it.
    DevicesFormats: "devices.formats", Query, needs: [LibraryRead],
    DeviceParams => DeviceFormats, on_satellite: Forward, capability: Devices;

    /// `devices.actions`: a page of what a plan would do, or of what a run
    /// did, flat or grouped. A plan that is no longer the device's is
    /// refused as `plan_stale`.
    DevicesActions: "devices.actions", Query, needs: [LibraryRead],
    SyncActionsParams => SyncActions, on_satellite: Forward, capability: Devices;

    /// `devices.music`: a page of the tracks Ritornel wrote that are on a
    /// device, flat or grouped, with what is still to be done to each by the
    /// run under way, or by the plan when none is.
    DevicesMusic: "devices.music", Query, needs: [LibraryRead],
    DeviceMusicParams => DeviceMusic, on_satellite: Forward, capability: Devices;

    /// `devices.unmanaged`: a page of the files in the music root that
    /// Ritornel did not write.
    DevicesUnmanaged: "devices.unmanaged", Query, needs: [LibraryRead],
    DevicePageParams => DeviceUnmanaged, on_satellite: Forward, capability: Devices;

    /// `devices.plays`: a page of the plays read from a device, newest
    /// first, with what became of sending each.
    DevicesPlays: "devices.plays", Query, needs: [LibraryRead],
    DevicePageParams => DevicePlays, on_satellite: Forward, capability: Devices;

    /// `devices.set`: a device's name, picture, rules, format and every
    /// other setting. A device that is new takes them before it is set up.
    DevicesSet: "devices.set", Command, needs: [LibraryWrite],
    SetDeviceParams => DeviceUpdated, on_satellite: Forward, capability: Devices;

    /// `devices.addFolder`: makes a folder on the server called a device.
    /// It takes a path, so it needs `folders:manage`, and no satellite
    /// forwards it. A folder that is, holds or is inside one of the
    /// library's, the data directory or another device's is refused.
    DevicesAddFolder: "devices.addFolder", Command, needs: [LibraryWrite, FoldersManage],
    AddDeviceFolderParams => DeviceUpdated, on_satellite: Refused(DeviceFolders),
    capability: Devices;

    /// `devices.resolve`: a choice on one conflict or on every one of a
    /// plan. A choice is on the file the person was shown, by its
    /// signature, and on no other.
    DevicesResolve: "devices.resolve", Command, needs: [LibraryWrite],
    ResolveDeviceParams => DeviceUpdated, on_satellite: Forward, capability: Devices;

    /// `devices.sync`: starts a run of the plan that was shown, as a job
    /// that `jobs.cancel` stops. With `beginAgain` it sets up a device that
    /// is new, or begins a fresh epoch with one whose record was lost. A
    /// second run of a device is refused as `conflict` with the reason
    /// `busy`.
    DevicesSync: "devices.sync", Command, needs: [LibraryWrite],
    DeviceSyncParams => DeviceStarted, on_satellite: Forward, capability: Devices;

    /// `devices.eject`: answers once the device is safe to unplug. It is
    /// refused as `conflict` with the reason `busy` while a run is open.
    DevicesEject: "devices.eject", Command, needs: [LibraryWrite],
    DeviceCommandParams => Receipt, on_satellite: Forward, capability: Devices;

    /// `devices.forget`: ends a device. What it played, and the record of
    /// what was synced to it, stay. It is refused as `conflict` with the
    /// reason `busy` while a run is open.
    DevicesForget: "devices.forget", Command, needs: [LibraryWrite],
    DeviceCommandParams => Receipt, on_satellite: Forward, capability: Devices;

    /// `discs.list`: the hub's drives and one page of recoverable rips.
    DiscsList: "discs.list", Query, needs: [LibraryRead],
    DiscListParams => DiscDrives, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.get`: one drive or rip, with tracks and one page of editions.
    DiscsGet: "discs.get", Query, needs: [LibraryRead],
    DiscGetParams => DiscDriveDetail, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.cover`: the front cover of a disc, edition or rip.
    DiscsCover: "discs.cover", Query, needs: [LibraryRead],
    DiscCoverParams => DiscCover, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.log`: one page of a rip's log and its integrity check.
    DiscsLog: "discs.log", Query, needs: [LibraryRead],
    DiscLogParams => DiscLogPage, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.lookup`: looks up the disc or a particular release.
    /// Read `discs.get` when the job finishes.
    DiscsLookup: "discs.lookup", Command, needs: [LibraryWrite],
    DiscLookupParams => DiscJobStarted, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.rip`: starts a rip or retries uncertain tracks of a held rip.
    DiscsRip: "discs.rip", Command, needs: [LibraryWrite],
    DiscRipParams => DiscJobStarted, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.keep`: publishes a held rip or retries a saved rip's import.
    DiscsKeep: "discs.keep", Command, needs: [LibraryWrite],
    DiscKeepParams => DiscJobStarted, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.discard`: gives up a held rip.
    DiscsDiscard: "discs.discard", Command, needs: [LibraryWrite],
    DiscDiscardParams => Receipt, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.eject`: ejects the disc shown in a drive.
    DiscsEject: "discs.eject", Command, needs: [LibraryWrite],
    DiscEjectParams => Receipt, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.calibrate`: checks the drive with the disc in it.
    DiscsCalibrate: "discs.calibrate", Command, needs: [LibraryWrite],
    DiscCalibrateParams => DiscJobStarted, on_satellite: Forward, since: 23, capability: Discs;

    /// `discs.setProfile`: changes a drive's overrides on the hub.
    DiscsSetProfile: "discs.setProfile", Command, needs: [ServerManage],
    DiscSetProfileParams => DiscProfileSet, on_satellite: Refused(DiscProfiles),
    since: 23, capability: Discs;

    /// `discs.verify`: checks a saved rip or a release already in the library.
    DiscsVerify: "discs.verify", Command, needs: [LibraryWrite],
    DiscVerifyParams => DiscJobStarted, on_satellite: Forward, since: 23, capability: Discs;
}

/// The row of the table for the method named `name`, if there is one.
pub fn method(name: &str) -> Option<&'static MethodInfo> {
    MethodId::from_name(name).map(MethodId::info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PermissionSet, TokenRole};

    #[test]
    fn the_table_is_the_m0_call_list_and_the_calls_added_since() {
        let names: Vec<_> = METHODS.iter().map(|method| method.name).collect();
        assert_eq!(
            names,
            [
                "server.hello",
                "server.status",
                "servers.list",
                "players.list",
                "events.subscribe",
                "events.unsubscribe",
                "library.create",
                "sources.list",
                "sources.add",
                "library.scan",
                "transcode.run",
                "jobs.list",
                "jobs.get",
                "jobs.cancel",
                "library.stats",
                "ops.identityReview",
                "artists.list",
                "albums.list",
                "tracks.list",
                "artists.locate",
                "albums.locate",
                "tracks.locate",
                "library.search",
                "albums.get",
                "albums.credits",
                "artists.get",
                "media.token",
                "playback.get",
                "playback.move",
                "playback.setMediaTarget",
                "playback.play",
                "playback.pause",
                "playback.resume",
                "playback.stop",
                "playback.seek",
                "playback.skip",
                "playback.jump",
                "playback.set",
                "queue.window",
                "queue.edit",
                "player.loadTracks",
                "sources.items",
                "history.recent",
                "history.onThisDay",
                "history.artist",
                "history.album",
                "history.artists",
                "history.albums",
                "history.recording",
                "history.stream",
                "history.span",
                "history.songs",
                "history.plays",
                "history.sessions",
                "history.session",
                "history.neighbors",
                "history.search",
                "history.rebuild",
                "history.timeZones",
                "history.setTimeZones",
                "tracks.get",
                "library.setRating",
                "lastfm.status",
                "lastfm.signInStart",
                "lastfm.signInFinish",
                "lastfm.signOut",
                "lastfm.sync",
                "lastfm.setScrobbling",
                "lastfm.report",
                "imports.stage",
                "imports.run",
                "imports.get",
                "imports.list",
                "images.import",
                "images.folders",
                "sources.setWatching",
                "library.settings",
                "library.setSettings",
                "library.editMetadata",
                "server.backup",
                "history.export",
                "health.dismiss",
                "link.invite",
                "link.manage",
                "link.status",
                "link.tracks",
                "link.copies",
                "link.observation",
                "link.event",
                "link.handoff",
                "link.ping",
                "link.renew",
                "link.confirm",
                "server.settings",
                "server.setSettings",
                "curation.discs",
                "curation.lookup",
                "curation.list",
                "curation.get",
                "curation.preview",
                "curation.apply",
                "curation.answers",
                "curation.answer",
                "identification.list",
                "identification.choose",
                "identification.refuse",
                "identification.undo",
                "lookups.status",
                "ops.db",
                "ops.table",
                "ops.entity",
                "ops.play",
                "ops.conflicts",
                "ops.revisions",
                "ops.runtime",
                "ops.logs",
                "devices.list",
                "devices.get",
                "devices.formats",
                "devices.actions",
                "devices.music",
                "devices.unmanaged",
                "devices.plays",
                "devices.set",
                "devices.addFolder",
                "devices.resolve",
                "devices.sync",
                "devices.eject",
                "devices.forget",
                "discs.list",
                "discs.get",
                "discs.cover",
                "discs.log",
                "discs.lookup",
                "discs.rip",
                "discs.keep",
                "discs.discard",
                "discs.eject",
                "discs.calibrate",
                "discs.setProfile",
                "discs.verify",
            ]
        );
        assert_eq!(method("server.status").unwrap().result, "ServerStatus");
        assert_eq!(method("server.statu"), None);
    }

    #[test]
    fn every_command_requires_a_scoped_permission_or_link_session() {
        let guest = PermissionSet::for_role(&TokenRole::Guest);
        let monitor = PermissionSet::for_role(&TokenRole::Monitor);
        for method in METHODS {
            // Every command must be guarded by at least one permission or be link-only.
            if method.kind == MethodKind::Command {
                assert!(
                    !method.needs.is_empty() || method.link_only,
                    "{} is an unguarded command",
                    method.name
                );
            }
            // A Guest token can only run playback/queue commands, never library/server mutations.
            if method.kind == MethodKind::Command
                && !method.link_only
                && guest.contains_all(method.needs)
            {
                assert!(
                    method.name.starts_with("playback.") || method.name.starts_with("queue."),
                    "guest should not run command {}",
                    method.name
                );
            }
            // A Monitor token can never run any command.
            if method.kind == MethodKind::Command && !method.link_only {
                assert!(
                    !monitor.contains_all(method.needs),
                    "monitor should not run command {}",
                    method.name
                );
            }
        }
    }

    #[test]
    fn a_visitor_sees_every_row_as_a_type() {
        #[derive(Default)]
        struct Rows(Vec<MethodInfo>);

        fn short_type(name: &str) -> String {
            match name.split_once('<') {
                Some((outer, inner)) => {
                    let outer = outer.rsplit("::").next().unwrap();
                    let inner = inner.strip_suffix('>').unwrap_or(inner);
                    format!("{outer}<{}>", short_type(inner))
                }
                None => name.rsplit("::").next().unwrap().to_owned(),
            }
        }

        impl MethodVisitor for Rows {
            fn visit<M: Method>(&mut self) {
                self.0.push(MethodInfo {
                    name: M::NAME,
                    kind: M::KIND,
                    needs: M::NEEDS,
                    link_only: M::LINK_ONLY,
                    link_access: M::LINK_ACCESS,
                    player_routed: M::PLAYER_ROUTED,
                    requires_hub: M::REQUIRES_HUB,
                    requires_capability: M::REQUIRES_CAPABILITY,
                    on_satellite: M::ON_SATELLITE,
                    since: M::SINCE,
                    params: Box::leak(
                        short_type(std::any::type_name::<M::Params>()).into_boxed_str(),
                    ),
                    result: Box::leak(
                        short_type(std::any::type_name::<M::Result>()).into_boxed_str(),
                    ),
                });
            }
        }

        let mut rows = Rows::default();
        visit_methods(&mut rows);
        assert_eq!(rows.0, METHODS);
    }
}
