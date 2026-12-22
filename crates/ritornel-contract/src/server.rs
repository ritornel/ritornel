//! The session calls and what they return: the handshake and the
//! descriptor, the status, and the list of servers. See "Session and
//! frames" in docs/internals/contract.md.
//!
//! A field that describes something a server does not have yet is left
//! out. What a server says of its library is in its status.
//! The descriptor carries the library revision, and the public one the
//! library and its hub, when the first client needs them there.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{BootId, CommandId, JobId, LibraryId, PlayerId, ServerId};
use crate::{
    Capability, ListSupport, LogLevel, Method, OnSatellite, Permission, PermissionSet,
    ServersEvent, TokenRole,
};

/// A server's own record of its role. The library's hub pointer decides
/// which server is the hub ("Server identity and hub role" in
/// docs/internals/linking.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ServerRole {
    /// It has no library and is linked to none.
    Unassigned,
    /// It holds the library.
    Hub,
    /// It is linked to a hub.
    Satellite,
}

impl ServerRole {
    /// The role as it is written on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unassigned => "unassigned",
            Self::Hub => "hub",
            Self::Satellite => "satellite",
        }
    }
}

open_enum! {
    /// What sort of program a client is. It is for logs and for display, and
    /// never decides access: the session does.
    ///
    /// The set is open, and in `server.hello`'s params too: a hello is read
    /// before either side knows the other's contract, so a server greets a
    /// newer client of a kind it does not know and takes it for no kind it
    /// knows. The kind is written only to the hello's log line, escaped,
    /// and never to a session or a library record.
    pub enum ClientKind {
        /// The desktop app.
        Desktop = "desktop",
        /// A page in a browser.
        Browser = "browser",
        /// A phone app.
        Phone = "phone",
        /// A command-line program, such as `ritornelctl`.
        Cli = "cli",
        /// The agent adapter.
        Agent = "agent",
        /// Another Ritornel server: a satellite, through its link.
        Server = "server",
    }
}

/// The params of `server.hello`: who is calling.
///
/// The one call whose params take fields they do not know: a hello is read
/// before either side knows the other's contract version, so a peer whose
/// range this build shares is greeted whatever a later contract added, and
/// one whose range it does not share hears `unsupported`, never `invalid`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HelloParams {
    /// The program's name, such as `ritornelctl`. At most
    /// [`MAX_CLIENT_TEXT`] characters, and not empty.
    pub name: String,
    /// What sort of program it is.
    pub kind: ClientKind,
    /// The program's own version. At most [`MAX_CLIENT_TEXT`] characters,
    /// and not empty.
    pub version: String,
    /// The [contract version](crate::CONTRACT_VERSION) the program was
    /// built with.
    pub contract_version: u32,
    /// The minimum [contract version](crate::MIN_CONTRACT_VERSION) the program
    /// accepts.
    pub min_contract_version: u32,
    /// Present only on the satellite server's own link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub presence: Option<PresenceHello>,
}

/// What a satellite announces on its own connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct PresenceHello {
    /// Whether this satellite drives an output.
    pub has_player: bool,
    /// Whether it tells Last.fm what is playing itself.
    pub sends_now_playing: bool,
    /// Initial state when this satellite has a player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player: Option<PlayerSummary>,
    /// Coarse output or audio glitch note on this satellite, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_problem: Option<String>,
}

/// The fields shown for a reachable player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct PlayerSummary {
    /// What the player is doing.
    pub status: crate::PlaybackStatus,
    /// The current track while playing, paused or buffering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The output once opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<crate::OutputInfo>,
}

open_enum! {
    /// What drives a player. It does not depend on which server is asked.
    pub enum PlayerKind {
        /// A Ritornel server, whatever its role, through an output of its own.
        Server = "server",
        /// A network device that a hub drives.
        External = "external",
    }
}

/// One place the library can play.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct PlayerInfo {
    /// Stable ID for this place. Clients use the ID returned by the list.
    pub player_id: PlayerId,
    /// Name of the place as shown to the listener.
    pub name: String,
    /// What drives it.
    pub kind: PlayerKind,
    /// The server driving this output.
    pub server_id: ServerId,
    /// Whether this is the player on the server the client called.
    pub is_local: bool,
    /// Whether the player can be reached.
    pub reachable: bool,
    /// When this reachability was established, in Unix milliseconds.
    pub since_at_ms: i64,
    /// Current status, while reachable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<crate::PlaybackStatus>,
    /// Current title, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Open output, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<crate::OutputInfo>,
    /// Whether its volume cannot be set. Left out when it can.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub fixed_volume: bool,
    /// What the device plays that Ritornel did not send it, as the device
    /// names it. Display text only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_source: Option<String>,
}

/// The result of `players.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PlayersList {
    /// The places this library can play.
    pub players: Vec<PlayerInfo>,
}

/// The longest a client's name or version may be, in characters. Both are
/// text from another program, and both are logged.
pub const MAX_CLIENT_TEXT: usize = 100;

/// The public descriptor: what a server says about itself to anyone who
/// asks, with no credential, at [`route::DESCRIPTOR`](crate::route). A
/// client reads it to check which server answered before it sends one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct PublicDescriptor {
    /// The server's ID: made on first start and never changed.
    pub server_id: ServerId,
    /// The server's display name. Text from another machine: display only.
    pub name: String,
    /// The server's role.
    pub role: ServerRole,
    /// Monotonic server status revision matching [`ServerInfo::revision`].
    #[serde(default)]
    pub revision: u64,
    /// The [contract version](crate::CONTRACT_VERSION) the server speaks.
    pub contract_version: u32,
    /// The minimum [contract version](crate::MIN_CONTRACT_VERSION) the server
    /// accepts.
    pub min_contract_version: u32,
    /// The capability flags: what this server can do beyond the calls
    /// every server has. A client gates a feature on its flag, never on a
    /// version, and ignores a flag it does not know. See
    /// [`capability`](crate::capability).
    pub capabilities: Vec<String>,
    /// The limits a client must stay within.
    pub limits: Limits,
    /// What each kind of list supports: its orders and the predicates a
    /// filter on it may use. Empty from a server that has no lists.
    #[serde(default)]
    pub lists: Vec<ListSupport>,
    /// The sizes a cover is served at, in pixels on its longer side: what
    /// `{size}` in `GET /v1/images/{imageId}/{size}` may be. Empty from a server
    /// that serves no covers.
    #[serde(default)]
    pub image_sizes: Vec<u32>,
    /// The server's Ed25519 public key, as 64 hex digits: what a client or
    /// a peer pins. Left out by a server that has none to give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_key: Option<String>,
    /// The signature, as 128 hex digits, of [`descriptor_proof`] for the
    /// nonce the caller sent as `?nonce=`: proof that the answer came from
    /// the holder of `public_key`. Left out when no nonce was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<String>,
}

/// The query parameter that carries a nonce to
/// [`route::DESCRIPTOR`](crate::route::DESCRIPTOR): 32 to 128 hex digits.
pub const NONCE_PARAM: &str = "nonce";

/// What a server signs to prove it holds its key: a fixed label, its ID, its
/// advertised contract version and compatibility floor, and the caller's nonce,
/// so a signature made for one question or contract range answers no other.
pub fn descriptor_proof(
    server_id: ServerId,
    contract_version: u32,
    min_contract_version: u32,
    nonce: &[u8],
) -> Vec<u8> {
    const LABEL: &[u8] = b"ritornel descriptor proof v2\0";
    let mut message = Vec::with_capacity(LABEL.len() + 16 + 8 + nonce.len());
    message.extend_from_slice(LABEL);
    message.extend_from_slice(server_id.as_bytes());
    message.extend_from_slice(&contract_version.to_be_bytes());
    message.extend_from_slice(&min_contract_version.to_be_bytes());
    message.extend_from_slice(nonce);
    message
}

impl PublicDescriptor {
    /// Whether the server has this capability flag.
    pub fn has(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|flag| flag == capability)
    }
}

/// The largest frame the server reads, in bytes: 1 MiB, which keeps bulk
/// out of the control channel ("Listener and transport boundaries" in
/// docs/internals/linking.md).
pub const MAX_MESSAGE_BYTES: usize = 1 << 20;

/// The limits a client must stay within.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    /// The largest frame the server reads, in bytes. It closes a socket
    /// that sends a larger one.
    pub max_message_bytes: u64,
    /// The most items one `{artists,albums,tracks}.list` page sends.
    #[serde(default)]
    pub max_page_rows: u32,
}

/// The descriptor: the result of `server.hello`. It is the public
/// descriptor, and what the server says to this session alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Descriptor {
    /// What anyone may know.
    #[serde(flatten)]
    pub server: PublicDescriptor,
    /// The permissions this session holds.
    #[cfg_attr(test, ts(as = "Vec<crate::open::Open<Permission>>"))]
    pub permissions: Vec<Permission>,
    /// The named role this session's permissions match, when unchanged from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<crate::open::Open<TokenRole>>"))]
    pub token_role: Option<TokenRole>,
    /// On a satellite, the permissions its hub link holds when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(as = "Option<Vec<crate::open::Open<Permission>>>"))]
    pub hub_permissions: Option<Vec<Permission>>,
    /// On a satellite, the contract version its hub speaks when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_contract_version: Option<u32>,
    /// On a satellite, the minimum contract version its hub accepts when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_min_contract_version: Option<u32>,
    /// On a satellite, the capability flags its hub advertises when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_capabilities: Option<Vec<String>>,
}

impl Descriptor {
    /// Whether this client build can call `M` on the server described by `self`.
    ///
    /// Checks symmetric contract compatibility, `M::SINCE`, `M::NEEDS`,
    /// `M::REQUIRES_HUB`, `M::REQUIRES_CAPABILITY`, and satellite placement
    /// (including the hub's advertised contract range, permissions, and
    /// capabilities for `Forward` methods). For single-player `playback.*` /
    /// `queue.*` calls (`M::PLAYER_ROUTED`), this checks local playback
    /// capability (`Capability::Playback`); callers targeting a remote player
    /// via `params.playerId` gate on [`can_feature`](Self::can_feature) with
    /// [`Capability::Players`]. `link_only` methods return `false` for ordinary
    /// clients.
    pub fn can<M: Method>(&self) -> bool {
        self.can_for_session::<M>(false)
    }

    /// Like [`can`](Self::can), checking authenticated link-session rules
    /// (`M::LINK_ACCESS`) when `is_link` is `true`.
    pub(crate) fn can_for_session<M: Method>(&self, is_link: bool) -> bool {
        if M::LINK_ONLY && !is_link {
            return false;
        }
        if is_link {
            let allowed = match self.server.role {
                ServerRole::Hub => M::LINK_ACCESS.allows_satellite_to_hub(),
                ServerRole::Satellite => M::LINK_ACCESS.allows_hub_to_satellite(),
                ServerRole::Unassigned => false,
            };
            if !allowed {
                return false;
            }
        }
        if M::REQUIRES_HUB && self.server.role != ServerRole::Hub {
            return false;
        }
        let supports = |version: u32, min_version: u32, permissions: &[Permission]| {
            crate::ContractRange::new(version, min_version).supports_since(M::SINCE)
                && PermissionSet::from_slice(permissions).contains_all(M::NEEDS)
        };
        let required_capability =
            if is_link && self.server.role == ServerRole::Hub && M::PLAYER_ROUTED {
                Some(Capability::Players)
            } else {
                M::REQUIRES_CAPABILITY
            };
        let has_capability = |capabilities: &[String]| {
            required_capability
                .is_none_or(|cap| capabilities.iter().any(|flag| flag == cap.as_str()))
        };
        if !supports(
            self.server.contract_version,
            self.server.min_contract_version,
            &self.permissions,
        ) {
            return false;
        }
        if self.server.role != ServerRole::Satellite {
            return has_capability(&self.server.capabilities);
        }
        match M::ON_SATELLITE {
            OnSatellite::Local => has_capability(&self.server.capabilities),
            OnSatellite::Refused(_) => false,
            OnSatellite::Forward => self
                .hub_contract_version
                .zip(self.hub_min_contract_version)
                .zip(self.hub_permissions.as_deref())
                .zip(self.hub_capabilities.as_deref())
                .is_some_and(|(((version, min_version), permissions), capabilities)| {
                    supports(version, min_version, permissions) && has_capability(capabilities)
                }),
        }
    }

    /// Whether the server described by `self` (and its hub, for hub-served
    /// capabilities on a satellite) supports `capability`.
    pub fn can_feature(&self, capability: Capability) -> bool {
        let since = capability.since();
        let name = capability.as_str();
        if !crate::ContractRange::new(
            self.server.contract_version,
            self.server.min_contract_version,
        )
        .supports_since(since)
        {
            return false;
        }
        if self.server.role != ServerRole::Satellite || !capability.is_forwarded() {
            return self.server.has(name);
        }
        self.hub_contract_version
            .zip(self.hub_min_contract_version)
            .zip(self.hub_capabilities.as_deref())
            .is_some_and(|((version, min_version), capabilities)| {
                crate::ContractRange::new(version, min_version).supports_since(since)
                    && capabilities.iter().any(|flag| flag == name)
            })
    }

    /// Whether the authoritative hub for this session is known to speak a
    /// contract version newer than this build's [`crate::CONTRACT_VERSION`].
    ///
    /// On a hub (or unassigned server) this compares `server.contract_version`;
    /// on a satellite it compares `hub_contract_version` when present.
    pub fn hub_is_newer(&self) -> bool {
        let hub_version = match self.server.role {
            ServerRole::Satellite => self.hub_contract_version,
            ServerRole::Hub | ServerRole::Unassigned => Some(self.server.contract_version),
        };
        hub_version.is_some_and(|version| version > crate::CONTRACT_VERSION)
    }

    /// Applies a `servers` event for this server, updating its revision, name,
    /// role, capabilities, and satellite hub snapshot in place. Ignores events
    /// for other servers or older revisions.
    pub fn apply_servers_event(&mut self, event: &ServersEvent) {
        if event.server.server_id != self.server.server_id
            || event.server.revision < self.server.revision
        {
            return;
        }
        let previous = self.server.role;
        let old_hub = self.hub_contract_version;
        self.server.revision = event.server.revision;
        self.server.name.clone_from(&event.server.name);
        self.server.role = event.server.role;
        self.server.capabilities.clone_from(&event.capabilities);
        self.hub_permissions.clone_from(&event.hub_permissions);
        self.hub_contract_version = event.hub_contract_version;
        self.hub_min_contract_version = event.hub_min_contract_version;
        self.hub_capabilities.clone_from(&event.hub_capabilities);
        if self.server.contract_version <= crate::CONTRACT_VERSION
            && (previous != self.server.role || old_hub != self.hub_contract_version)
        {
            self.server.lists = ListSupport::for_server(
                self.server.role,
                self.server.contract_version,
                self.hub_contract_version,
            );
        }
    }
}

/// The params of a method that takes none: an empty object, which may also
/// be left out of the frame.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct NoParams {}

/// The result of a call that answers with nothing but that it was done: an
/// empty object, to which a later contract may add fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
pub struct Acknowledged {}

/// The result of `server.status`. See "Configuration and logging" in
/// docs/internals/server.md.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct ServerStatus {
    /// Encoder capabilities, effective profiles and cache usage on this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcode: Option<crate::transcode::TranscodeStatus>,
    /// The server's ID.
    pub server_id: ServerId,
    /// The server's display name.
    pub name: String,
    /// The server's role.
    pub role: ServerRole,
    /// What the server is built from and what its database is at.
    pub versions: Versions,
    /// The library this server holds, as its hub. It is left out when the
    /// server holds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<LibraryStatus>,
    /// The space left where the server keeps what it owns.
    pub free_disk: FreeDisk,
    /// The directory the server writes its logs in, on the server's own
    /// disk. Left out when the session lacks `folders:manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    /// Whether the server watches its folders for changes, and what it last
    /// did on its own. Left out by a server that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<WatchStatus>,
    /// Where this server backs up, and what its backups last did. Left out
    /// by a server that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<BackupStatus>,
    /// Whether the listening record is advancing, and what has stopped it
    /// if not. Left out by a server that does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<HealthReport>,
    /// On a satellite, its hub and whether it answers. Its `library` is
    /// then the hub's. Left out on any other server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub: Option<crate::HubStatus>,
    /// Routes this hub offers for satellite linking and reachability
    /// (`host:port`), when running as a hub listening on the private network.
    /// Left out when not a hub or listening on loopback only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertised_routes: Option<Vec<String>>,
    /// Coarse note when the local player's output is failing or has
    /// experienced recent audio glitches. Left out when healthy or when this
    /// server has no player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_problem: Option<String>,
}

/// Whether the listening record is advancing: each listen saved and taken
/// into history, each scrobble answered, each import done. Music can go on
/// playing while it does not, so this is said wherever the status is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HealthReport {
    /// The warnings: what is wrong now and can be put right, oldest first.
    /// Empty when the record advances.
    pub problems: Vec<HealthProblem>,
    /// The notes: what the person should know and can do nothing about,
    /// oldest first. They do not stop the record.
    #[serde(default)]
    pub notes: Vec<HealthProblem>,
}

/// A warning, one thing that has stopped the record advancing, or a note,
/// one thing that happened that no one can act on; and since when.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HealthProblem {
    pub kind: HealthProblemKind,
    /// When it began, as Unix milliseconds.
    pub began_at_ms: i64,
    /// How many listens, scrobbles or imports.
    pub count: u64,
    /// What the newest said went wrong, as the server or the service put
    /// it. Display text only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
    /// Whether it lasts until `health.dismiss` sets it aside. The others
    /// end when what is wrong is put right.
    pub dismissable: bool,
    /// Whether something failed, said as a failure; otherwise it asks for
    /// attention. A client reads this, not `kind`, to tell the two apart.
    /// Never set on a note.
    pub failed: bool,
}

open_enum! {
    /// What a warning or a note is about.
    pub enum HealthProblemKind {
        /// The player cannot save the capture it is recording.
        CaptureUnsaved = "capture_unsaved",
        /// Captures saved on this server have failed to reach history. They
        /// are tried again.
        CapturesUndelivered = "captures_undelivered",
        /// A note: scrobbles were sent and never answered, and no import has
        /// brought them back since, so the service may not have them. One an
        /// import brings back stops counting here, as does one an import shows
        /// the service does not have, which is sent again while it may be.
        ScrobblesUnknown = "scrobbles_unknown",
        /// A note: scrobbles were never sent, because their plays stopped being
        /// ones to send.
        ScrobblesWithdrawn = "scrobbles_withdrawn",
        /// The service refuses the requests that carry scrobbles, so none is
        /// taken: a key it no longer accepts, or a request it cannot read.
        /// Those refused are not sent again. It ends when one is taken again,
        /// or on `health.dismiss`. A play the service declines alone, in a
        /// request it took, is not this: no one can do anything about that.
        ScrobblesRefused = "scrobbles_refused",
        /// The service no longer accepts this server's sign-in, so nothing is
        /// scrobbled until someone signs in again.
        SignInNeeded = "sign_in_needed",
        /// Importing the service's history failed, and has not worked since.
        ImportFailed = "import_failed",
        /// What would say whether the record advances could not be read, so
        /// that is not known.
        Unreadable = "unreadable",
    }
}

/// The params of `health.dismiss`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DismissParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
}

/// The result of `health.dismiss`: the receipt, and the record as the
/// status now says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Dismissed {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: crate::Receipt,
    pub record: HealthReport,
}

/// Where a server writes its backups, and the last it wrote. A backup is a
/// copy of the server's databases in a folder of its own, written to a
/// place outside the data directory that has to be named: with none named
/// there is no backup. See "Backups and pre-migration snapshots" in
/// docs/internals/server.md.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct BackupStatus {
    /// The folder backups are written to, on the server's own disk. Left
    /// out when none is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// The last backup written. Left out when there has been none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<BackupMade>,
    /// The last backup that could not be written, when none has been
    /// written since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<BackupFailure>,
}

/// A backup that was written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackupMade {
    /// When it was taken, as Unix milliseconds.
    pub made_at_ms: i64,
    /// Its folder, on the server's own disk. Left out when the session lacks
    /// `folders:manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub path: Option<String>,
    /// Why it was taken.
    pub reason: BackupReason,
    /// Whether its folder is still there.
    pub present: bool,
}

open_enum! {
    /// Why a backup was taken.
    pub enum BackupReason {
        /// Someone asked for it, with `server.backup`.
        OnDemand = "on_demand",
        /// The server took it before migrating a database.
        BeforeMigration = "before_migration",
    }
}

/// A backup that could not be written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackupFailure {
    /// When it failed, as Unix milliseconds.
    pub failed_at_ms: i64,
    /// What went wrong, as a person reads it. Left out when the session lacks
    /// `folders:manage`, since OS errors may carry filesystem paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub message: Option<String>,
}

/// The params of `server.backup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BackupParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
}

/// The result of `server.backup`: the receipt, and the backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct BackedUp {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: crate::Receipt,
    /// The backup that was written.
    pub backup: BackupMade,
}

/// How a hub notices changes to its folders: it watches them, rescans a
/// music root or imports a picture folder once changes settle, and rescans
/// on a timer as well. See "Watching" in docs/internals/identity.md.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WatchStatus {
    /// Whether this server is noticing changes on its own now.
    pub on: bool,
    /// Whether watching is turned on for this machine, by
    /// `sources.setWatching`. It is on until turned off. Watching also
    /// needs this server to be the hub, and a run that watches.
    pub enabled: bool,
    /// Why it is not, when it is not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub off: Option<String>,
    /// Each folder it watches, or would.
    pub folders: Vec<WatchedFolder>,
}

/// The params of `sources.setWatching`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WatchingParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// Watch the folders for changes, or stop.
    pub on: bool,
}

/// The result of `sources.setWatching`: the receipt, and watching as the
/// status now says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct WatchingSet {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: crate::Receipt,
    /// Watching, as `server.status` now says it.
    pub watch: WatchStatus,
}

/// A folder a hub watches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct WatchedFolder {
    /// The root's name.
    pub name: String,
    /// What the folder holds.
    pub kind: WatchedKind,
    /// How changes to it are noticed.
    pub state: WatchState,
    /// Why it is rescanned on a timer alone, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// When the oldest change not yet taken in was seen, as Unix
    /// milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_since_at_ms: Option<i64>,
    /// The last rescan or import the server started on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auto: Option<AutoRun>,
}

open_enum! {
    /// What a watched folder holds.
    pub enum WatchedKind {
        /// Music: a source's root, rescanned.
        Music = "music",
        /// Artist pictures, imported again.
        Images = "images",
    }
}

open_enum! {
    /// How changes to a watched folder are noticed.
    pub enum WatchState {
        /// The system tells the server of changes as they happen.
        Watching = "watching",
        /// The system cannot: the folder is looked at again on a timer.
        Polling = "polling",
        /// The folder is not there, as an unmounted disk is not. Nothing in it
        /// is taken to be gone, and it is looked at again when it is back.
        Offline = "offline",
    }
}

/// A rescan or an import the server started on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AutoRun {
    /// What started it.
    pub trigger: AutoTrigger,
    /// When it started, or was queued, as Unix milliseconds.
    pub started_at_ms: i64,
    /// When it ended, once it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<i64>,
    /// Where it is. An import that found nothing to change succeeded.
    pub state: crate::JobState,
    /// The rescan's job. An import is no job, and has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<JobId>,
}

open_enum! {
    /// What starts a rescan or an import on its own.
    pub enum AutoTrigger {
        /// Files changed, and the changes settled.
        Change = "change",
        /// The system lost track of changes, so all of them are looked at.
        Lost = "lost",
        /// A folder that was offline is back.
        Returned = "returned",
        /// The hub started, and the folder was last looked at too long ago.
        Start = "start",
        /// The timer: the folder was last looked at too long ago.
        Timer = "timer",
    }
}

/// The library a server holds, as a status reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LibraryStatus {
    /// The library's ID: made when the library was created and never
    /// changed.
    pub library_id: LibraryId,
    /// The library revision: it counts the writes to the library, and a
    /// client that holds what it read at this revision may keep it. On a
    /// satellite it is 0: the library is its hub's, and a status answers
    /// without waiting on the hub.
    pub revision: u64,
}

/// The versions a status reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct Versions {
    /// The server program.
    pub server: String,
    /// The [contract version](crate::CONTRACT_VERSION) it speaks.
    pub contract: u32,
    /// The SQLite it is built with.
    pub sqlite: String,
    /// The newest migration `server.db` has had applied.
    pub server_schema: i64,
    /// The newest migration `library.db` has had applied. It is left out
    /// when the server holds no library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub library_schema: Option<i64>,
}

/// Free disk space, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct FreeDisk {
    /// What this server may still write on the disk that holds its data
    /// directory. It is left out when the system would not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub data_bytes: Option<u64>,
}

/// The result of `servers.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServersList {
    /// Every server this one knows, itself included.
    pub servers: Vec<ServerInfo>,
}

/// One server's full status: a row of `servers.list`, and what an event on
/// the `servers` topic carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    /// The server's ID.
    pub server_id: ServerId,
    /// The server's display name.
    pub name: String,
    /// The server's role.
    pub role: ServerRole,
    /// Whether this is the server the client is connected to.
    pub is_this_server: bool,
    /// Whether the server can be reached now.
    pub reachable: bool,
    /// Counts the changes to this status. A client keeps the copy with the
    /// higher revision and drops the other. It counts from when the
    /// answering server started, which is enough: a client that connects
    /// again reads everything again ("Events and subscriptions" in
    /// docs/internals/contract.md).
    pub revision: u64,
}

/// Default number of log entries returned by `ops.logs`.
pub const DEFAULT_LOG_LIMIT: u32 = 100;

/// Maximum number of log entries returned by `ops.logs`.
pub const MAX_LOG_LIMIT: u32 = 500;

/// The params of `ops.logs`: bounded tail of structured server logs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct OpsLogsParams {
    /// Target satellite server ID when asking a hub for a linked satellite's
    /// logs. Omitting it (or naming this server) reads this server's logs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<ServerId>,
    /// Maximum entries to return (1..=[`MAX_LOG_LIMIT`], defaults to
    /// [`DEFAULT_LOG_LIMIT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Minimum severity level to include (`error`, `warn`, `info`, `debug`,
    /// `trace`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_level: Option<LogLevel>,
    /// Only include entries whose timestamp is at or after this Unix
    /// millisecond instant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_at_ms: Option<i64>,
}

/// One structured JSONL log entry returned by `ops.logs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct LogEntry {
    /// When the line was logged, in Unix milliseconds.
    pub logged_at_ms: i64,
    /// Severity level.
    pub level: LogLevel,
    /// The boot ID of the server run that wrote the line, when present and
    /// readable as one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<BootId>,
    /// Rust logging target, when present on the line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Human-readable log message.
    pub message: String,
    /// Additional structured fields carried on the log line.
    #[serde(default)]
    pub fields: BTreeMap<String, Value>,
}

/// The result of `ops.logs`: bounded tail of structured log entries in
/// chronological order (oldest first, ending with the most recent match).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OpsLogs {
    /// Server ID of the server whose logs were read.
    pub server_id: ServerId,
    /// Display name of the server whose logs were read.
    pub name: String,
    /// Matching log entries in chronological order (oldest to newest).
    pub entries: Vec<LogEntry>,
    /// Whether entries were omitted because reading hit the entry limit, disk
    /// scan byte cap, response byte budget, skipped an oversized entry, or
    /// encountered unreadable log files or I/O errors.
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_record_from_a_server_that_gives_no_notes_has_none() {
        let record: super::HealthReport = serde_json::from_str(r#"{"problems":[]}"#).unwrap();
        assert!(record.notes.is_empty());
    }

    use serde_json::json;

    use super::*;
    use crate::Id;
    use crate::capability;

    #[test]
    fn a_player_says_what_drives_it_and_leaves_out_what_is_not_so() {
        let mut player = PlayerInfo {
            player_id: (Id::from_bytes([0xe5; 16])).into(),
            name: "Kitchen".to_owned(),
            kind: PlayerKind::External,
            server_id: (Id::from_bytes([0x11; 16])).into(),
            is_local: false,
            reachable: true,
            since_at_ms: 1,
            status: None,
            title: None,
            output: None,
            fixed_volume: false,
            external_source: None,
        };
        let mut wire = json!({
            "playerId": "player_e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5",
            "name": "Kitchen",
            "kind": "external",
            "serverId": "server_11111111111111111111111111111111",
            "isLocal": false,
            "reachable": true,
            "sinceAtMs": 1,
        });
        assert_eq!(serde_json::to_value(&player).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<PlayerInfo>(wire.clone()).unwrap(),
            player
        );
        player.fixed_volume = true;
        player.external_source = Some("Evening Radio".to_owned());
        wire["fixedVolume"] = json!(true);
        wire["externalSource"] = json!("Evening Radio");
        assert_eq!(serde_json::to_value(&player).unwrap(), wire);
        assert_eq!(serde_json::from_value::<PlayerInfo>(wire).unwrap(), player);
        assert_eq!(
            serde_json::to_value(PlayerKind::Server).unwrap(),
            json!("server")
        );
    }

    fn public() -> PublicDescriptor {
        PublicDescriptor {
            server_id: (Id::from_bytes([0x11; 16])).into(),
            name: "desk".to_owned(),
            role: ServerRole::Unassigned,
            revision: 1,
            contract_version: 14,
            min_contract_version: 14,
            capabilities: vec![capability::LINK.to_owned()],
            limits: Limits {
                max_message_bytes: 1_048_576,
                max_page_rows: 500,
            },
            lists: Vec::new(),
            image_sizes: vec![64, 128],
            public_key: None,
            proof: None,
        }
    }

    #[test]
    fn fields_are_camel_case_and_enum_values_snake_case() {
        let hello = HelloParams {
            presence: None,
            name: "ritornelctl".to_owned(),
            kind: ClientKind::Cli,
            version: "0.1.0".to_owned(),
            contract_version: 14,
            min_contract_version: 14,
        };
        let wire = json!({
            "name": "ritornelctl",
            "kind": "cli",
            "version": "0.1.0",
            "contractVersion": 14,
            "minContractVersion": 14,
        });
        assert_eq!(serde_json::to_value(&hello).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<HelloParams>(wire.clone()).unwrap(),
            hello
        );
        // A hello is read before the versions are compared, so it takes a
        // field a later contract adds.
        let mut later = wire;
        later["futureField"] = json!(true);
        assert_eq!(serde_json::from_value::<HelloParams>(later).unwrap(), hello);

        for role in [
            ServerRole::Unassigned,
            ServerRole::Hub,
            ServerRole::Satellite,
        ] {
            assert_eq!(serde_json::to_value(role).unwrap(), role.as_str());
        }
        for kind in ClientKind::ALL {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
        }
    }

    #[test]
    fn the_descriptor_is_the_public_one_and_the_sessions_permissions_in_one_object() {
        let descriptor = Descriptor {
            server: public(),
            permissions: Permission::ALL.to_vec(),
            token_role: Some(TokenRole::Owner),
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        };
        let wire = json!({
            "serverId": "server_11111111111111111111111111111111",
            "name": "desk",
            "role": "unassigned",
            "revision": 1,
            "contractVersion": 14,
            "minContractVersion": 14,
            "capabilities": ["link"],
            "limits": {
                "maxMessageBytes": 1_048_576,
                "maxPageRows": 500,
            },
            "lists": [],
            "imageSizes": [64, 128],
            "permissions": [
                "library:read",
                "library:write",
                "playback:control",
                "status:read",
                "folders:manage",
                "server:manage",
                "services:connect",
                "access:manage",
            ],
            "tokenRole": "owner",
        });
        assert_eq!(serde_json::to_value(&descriptor).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<Descriptor>(wire.clone()).unwrap(),
            descriptor
        );
        // The public descriptor is the same object without the session.
        assert_eq!(
            serde_json::from_value::<PublicDescriptor>(wire).unwrap(),
            public()
        );
        assert!(public().has(capability::LINK));
        assert!(!public().has("albums.collapse"));
    }

    /// A newer server's descriptor, of a contract this side shares, names a
    /// role this side does not know: it is read, and written back as it came.
    #[test]
    fn a_descriptor_naming_an_unknown_role_is_read_and_kept() {
        let wire = json!({
            "serverId": "server_11111111111111111111111111111111",
            "name": "desk",
            "role": "hub",
            "revision": 1,
            "contractVersion": 19,
            "minContractVersion": 18,
            "capabilities": [],
            "limits": { "maxMessageBytes": 1_048_576, "maxPageRows": 500 },
            "lists": [],
            "imageSizes": [64],
            "permissions": ["library:read"],
            "tokenRole": "curator",
        });
        let read: Descriptor = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(read.token_role, Some(TokenRole::parse("curator")));
        assert!(!read.token_role.as_ref().unwrap().is_known());
        assert_eq!(serde_json::to_value(&read).unwrap(), wire);
    }

    #[test]
    fn a_field_this_program_does_not_know_is_ignored() {
        let newer = json!({
            "serverId": "server_11111111111111111111111111111111",
            "name": "desk",
            "role": "unassigned",
            "contractVersion": 14,
            "minContractVersion": 14,
            "capabilities": ["link", "from.the.future"],
            "limits": {
                "maxMessageBytes": 1_048_576,
                "maxPageRows": 500,
                "maxIds": 1000,
            },
            "lists": [],
            "imageSizes": [64, 128],
            "libraryRevision": 4711,
        });
        let read = serde_json::from_value::<PublicDescriptor>(newer).unwrap();
        assert_eq!(read.limits, public().limits);
        assert!(read.has("from.the.future"));
    }

    #[test]
    fn descriptor_proof_v2_binds_contract_version_and_floor() {
        let server_id = Id::from_bytes([0x11; 16]);
        let nonce = [0x22; 16];
        let base = descriptor_proof(server_id.into(), 14, 14, &nonce);
        assert!(base.starts_with(b"ritornel descriptor proof v2\0"));
        assert_ne!(base, descriptor_proof(server_id.into(), 15, 14, &nonce));
        assert_ne!(base, descriptor_proof(server_id.into(), 14, 13, &nonce));
        assert_ne!(
            base,
            descriptor_proof((Id::from_bytes([0x12; 16])).into(), 14, 14, &nonce)
        );
        assert_ne!(
            base,
            descriptor_proof(server_id.into(), 14, 14, &[0x23; 16])
        );
    }

    #[test]
    fn list_predicates_follow_the_linked_hub() {
        let mut descriptor = Descriptor {
            server: PublicDescriptor {
                contract_version: 19,
                min_contract_version: 18,
                lists: ListSupport::all(),
                ..public()
            },
            permissions: vec![],
            token_role: None,
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        };
        for version in [None, Some(18), Some(19), None] {
            descriptor.apply_servers_event(&ServersEvent {
                server: ServerInfo {
                    server_id: descriptor.server.server_id,
                    name: "Player".to_owned(),
                    role: ServerRole::Satellite,
                    is_this_server: true,
                    reachable: true,
                    revision: descriptor.server.revision + 1,
                },
                capabilities: vec![],
                hub_permissions: None,
                hub_contract_version: version,
                hub_min_contract_version: version.map(|_| 18),
                hub_capabilities: None,
            });
            assert_eq!(
                descriptor.server.lists,
                ListSupport::for_version(version.unwrap_or(18))
            );
        }
    }

    #[test]
    fn descriptor_can_and_can_feature_gate_hub_and_satellite_calls() {
        use crate::methods::{
            AlbumsList, CurationLookup, LastfmReportCall, LastfmSignInStart, LastfmStatusCall,
            LibraryStats, LinkHandoff, LinkInvite, LinkTracksCall, PlaybackGet, ServerStatus,
            SourcesAdd,
        };

        let mut sat = Descriptor {
            server: PublicDescriptor {
                role: ServerRole::Satellite,
                contract_version: crate::CONTRACT_VERSION,
                min_contract_version: crate::MIN_CONTRACT_VERSION,
                capabilities: vec![capability::PLAYBACK.to_owned()],
                ..public()
            },
            permissions: Permission::ALL.to_vec(),
            token_role: Some(TokenRole::Owner),
            hub_permissions: Some(vec![
                Permission::LibraryRead,
                Permission::LibraryWrite,
                Permission::StatusRead,
            ]),
            hub_contract_version: Some(crate::CONTRACT_VERSION),
            hub_min_contract_version: Some(crate::MIN_CONTRACT_VERSION),
            hub_capabilities: Some(vec![capability::CURATION_LOOKUP.to_owned()]),
        };

        assert!(sat.can::<ServerStatus>());
        assert!(sat.can::<LibraryStats>());
        assert!(sat.can::<AlbumsList>());
        assert!(sat.can_feature(Capability::CurationLookup));
        assert!(sat.can::<CurationLookup>());
        assert!(sat.can::<PlaybackGet>());
        assert!(sat.can::<LastfmStatusCall>());
        assert!(!sat.can::<LastfmReportCall>()); // hub lacks LASTFM capability.
        assert!(!sat.can::<SourcesAdd>()); // Refused on satellite.
        assert!(!sat.can::<LinkInvite>()); // requires_hub.
        assert!(!sat.can::<LinkTracksCall>()); // link_only.
        assert!(!sat.can_for_session::<LinkTracksCall>(true)); // satellite-to-hub only.
        assert!(!sat.can::<LinkHandoff>()); // link_only + HubToSatellite.
        assert!(sat.can_for_session::<LinkHandoff>(true));
        let mut headless_sat = sat.clone();
        headless_sat
            .server
            .capabilities
            .retain(|c| c != capability::PLAYBACK);
        assert!(!headless_sat.can_for_session::<LinkHandoff>(true));
        // Local capability on satellite.
        assert!(sat.can_feature(Capability::Playback));
        // Forwarded capability present only on hub, not locally compiled into satellite.
        assert!(sat.can_feature(Capability::CurationLookup));
        assert!(!sat.can_feature(Capability::Lastfm));

        // On a hub, link_access, requires_hub, and capability gates match dispatch.
        let mut hub = Descriptor {
            server: PublicDescriptor {
                role: ServerRole::Hub,
                contract_version: crate::CONTRACT_VERSION,
                min_contract_version: crate::MIN_CONTRACT_VERSION,
                capabilities: vec![capability::LINK.to_owned(), capability::PLAYERS.to_owned()],
                ..public()
            },
            permissions: Permission::ALL.to_vec(),
            token_role: Some(TokenRole::Owner),
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        };
        assert!(hub.can::<LinkInvite>());
        assert!(!hub.can::<PlaybackGet>()); // headless hub has no local playback.
        assert!(hub.can_for_session::<PlaybackGet>(true)); // Play On link routing uses `players`.
        assert!(!hub.can_for_session::<ServerStatus>(true)); // not in hub link allowlist.
        assert!(hub.can_for_session::<LinkTracksCall>(true));
        assert!(!hub.can_for_session::<LinkHandoff>(true));
        assert!(hub.can::<LastfmStatusCall>());
        assert!(!hub.can::<LastfmSignInStart>());
        hub.server.capabilities.push(capability::LASTFM.to_owned());
        assert!(hub.can::<LastfmSignInStart>());

        // Unassigned servers cannot invite satellites, play without a player, or open links.
        let unassigned = Descriptor {
            server: public(),
            permissions: Permission::ALL.to_vec(),
            token_role: Some(TokenRole::Owner),
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        };
        assert!(!unassigned.can::<LinkInvite>());
        assert!(!unassigned.can::<PlaybackGet>());
        assert!(!unassigned.can_for_session::<LinkTracksCall>(true));

        // Unknown/disconnected hub blocks forwarded calls and forwarded features.
        sat.hub_contract_version = None;
        assert!(!sat.can::<LibraryStats>());
        assert!(!sat.can::<AlbumsList>());
        assert!(!sat.can_feature(Capability::Devices));
        assert!(!sat.can_feature(Capability::CurationLookup));

        // Monotonic revision check: older `servers` events cannot clobber newer state.
        sat.server.revision = 5;
        sat.apply_servers_event(&ServersEvent {
            server: ServerInfo {
                server_id: sat.server.server_id,
                name: "stale".to_owned(),
                role: ServerRole::Hub,
                is_this_server: true,
                reachable: true,
                revision: 4,
            },
            capabilities: vec![capability::LASTFM.to_owned()],
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        });
        assert_eq!(sat.server.revision, 5);
        assert_eq!(sat.server.role, ServerRole::Satellite);

        // Hub whose min exceeds our version blocks forwarded calls.
        sat.hub_contract_version = Some(crate::CONTRACT_VERSION + 2);
        sat.hub_min_contract_version = Some(crate::CONTRACT_VERSION + 1);
        assert!(!sat.can::<LibraryStats>());

        // Malformed range (min > version) is rejected.
        sat.hub_contract_version = Some(crate::CONTRACT_VERSION);
        sat.hub_min_contract_version = Some(crate::CONTRACT_VERSION + 1);
        assert!(!sat.can::<LibraryStats>());
    }

    #[test]
    fn hub_is_newer_tracks_authoritative_hub_version() {
        let mut hub = Descriptor {
            server: PublicDescriptor {
                server_id: (Id::from_bytes([0x41; 16])).into(),
                name: "hub".to_owned(),
                role: ServerRole::Hub,
                revision: 1,
                contract_version: crate::CONTRACT_VERSION,
                min_contract_version: crate::MIN_CONTRACT_VERSION,
                capabilities: Vec::new(),
                limits: Limits {
                    max_message_bytes: 1_048_576,
                    max_page_rows: 200,
                },
                lists: Vec::new(),
                image_sizes: Vec::new(),
                public_key: None,
                proof: None,
            },
            permissions: Vec::new(),
            token_role: None,
            hub_permissions: None,
            hub_contract_version: None,
            hub_min_contract_version: None,
            hub_capabilities: None,
        };
        assert!(!hub.hub_is_newer());
        hub.server.contract_version = crate::MIN_CONTRACT_VERSION;
        assert!(!hub.hub_is_newer());
        hub.server.contract_version = crate::CONTRACT_VERSION + 1;
        assert!(hub.hub_is_newer());
        hub.server.role = ServerRole::Unassigned;
        assert!(hub.hub_is_newer());

        // On a satellite, the linked hub's contract version decides, not the satellite's.
        let mut sat = Descriptor {
            server: PublicDescriptor {
                role: ServerRole::Satellite,
                contract_version: crate::CONTRACT_VERSION + 1,
                ..hub.server.clone()
            },
            hub_contract_version: Some(crate::CONTRACT_VERSION),
            hub_min_contract_version: Some(crate::MIN_CONTRACT_VERSION),
            ..hub
        };
        assert!(!sat.hub_is_newer());
        sat.hub_contract_version = Some(crate::MIN_CONTRACT_VERSION);
        assert!(!sat.hub_is_newer());
        sat.hub_contract_version = None;
        assert!(!sat.hub_is_newer());

        sat.server.contract_version = crate::CONTRACT_VERSION;
        sat.apply_servers_event(&ServersEvent {
            server: ServerInfo {
                server_id: sat.server.server_id,
                name: "sat".to_owned(),
                role: ServerRole::Satellite,
                is_this_server: true,
                reachable: true,
                revision: 2,
            },
            capabilities: Vec::new(),
            hub_permissions: None,
            hub_contract_version: Some(crate::CONTRACT_VERSION + 1),
            hub_min_contract_version: Some(crate::MIN_CONTRACT_VERSION),
            hub_capabilities: None,
        });
        assert!(sat.hub_is_newer());
    }

    #[test]
    fn a_status_leaves_out_what_the_system_would_not_say() {
        let mut status = ServerStatus {
            transcode: None,
            server_id: (Id::from_bytes([0x11; 16])).into(),
            name: "desk".to_owned(),
            role: ServerRole::Hub,
            versions: Versions {
                server: "0.1.0".to_owned(),
                contract: 0,
                sqlite: "3.54.1".to_owned(),
                server_schema: 2,
                library_schema: Some(1),
            },
            library: Some(LibraryStatus {
                library_id: (Id::from_bytes([0x1b; 16])).into(),
                revision: 58,
            }),
            free_disk: FreeDisk {
                data_bytes: Some(1_000),
            },
            log_path: Some("/srv/ritornel/logs".to_owned()),
            watch: None,
            backup: None,
            record: None,
            hub: None,
            advertised_routes: None,
            audio_problem: None,
        };
        let mut wire = json!({
            "serverId": "server_11111111111111111111111111111111",
            "name": "desk",
            "role": "hub",
            "versions": {
                "server": "0.1.0",
                "contract": 0,
                "sqlite": "3.54.1",
                "serverSchema": 2,
                "librarySchema": 1,
            },
            "library": { "libraryId": "library_1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b", "revision": 58 },
            "freeDisk": { "dataBytes": 1_000 },
            "logPath": "/srv/ritornel/logs",
        });
        assert_eq!(serde_json::to_value(&status).unwrap(), wire);

        // A server with no library says nothing of one.
        status.role = ServerRole::Unassigned;
        status.versions.library_schema = None;
        status.library = None;
        wire["role"] = json!("unassigned");
        wire["versions"]
            .as_object_mut()
            .unwrap()
            .remove("librarySchema");
        wire.as_object_mut().unwrap().remove("library");
        assert_eq!(serde_json::to_value(&status).unwrap(), wire);

        status.free_disk.data_bytes = None;
        wire["freeDisk"] = json!({});
        assert_eq!(serde_json::to_value(&status).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<ServerStatus>(wire).unwrap(),
            status
        );
    }

    #[test]
    fn no_params_is_an_empty_object() {
        assert_eq!(serde_json::to_value(NoParams {}).unwrap(), json!({}));
        serde_json::from_value::<NoParams>(json!({})).unwrap();
        assert!(serde_json::from_value::<NoParams>(json!({ "later": true })).is_err());
        assert!(serde_json::from_value::<NoParams>(json!(null)).is_err());
        serde_json::from_value::<Acknowledged>(json!({ "later": true })).unwrap();
    }
}
