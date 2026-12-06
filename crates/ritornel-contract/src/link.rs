//! The link between a hub and its satellites: inviting one, joining one,
//! and what each says of the other. See "Hub and satellites" in
//! docs/internals/linking.md.
//!
//! A hub invites a satellite with a one-time link that names the hub, its
//! public key and where it may be reached, and carries a secret. The
//! satellite checks that the server at a route proves it holds that key,
//! trades the secret for a link session at `POST /v1/link`, and from then
//! on dials the hub with that session. The hub never dials a satellite.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{
    AlbumRef, AudioAssetId, BootId, CommandId, LibraryId, ListenerId, RecordingId, ReleaseId,
    ServerId, SourceItemId, TrackId,
};
use crate::{
    Id, Permission, Receipt, SecretString, SecretUrl, ServerRole, TokenRole, TrackSummary, hex,
};

/// The params of `link.invite`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkInviteParams {
    /// Where the satellite may reach the hub, as `host:port`, in the order
    /// to try: an address on a private network or a tailnet, or a name the
    /// satellite resolves at each dial. Left empty, the hub offers its
    /// multicast DNS name and the addresses it finds it has.
    #[serde(default)]
    pub routes: Vec<String>,
    /// The named role to grant the joining satellite. Defaults to `player`
    /// when neither `role` nor `permissions` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub role: Option<TokenRole>,
    /// Explicit permissions to grant the joining satellite. Every requested
    /// permission must be held by the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub permissions: Option<Vec<Permission>>,
}

/// The result of `link.invite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkInvite {
    /// The link to give the satellite: `link.manage` (`join`) takes it. It
    /// holds a secret, and works once.
    pub link: SecretUrl,
    /// When it stops working, as Unix milliseconds.
    pub expires_at_ms: i64,
}

/// The params of `link.manage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum LinkManageParams {
    /// Makes this server, which holds no library, the satellite of the hub
    /// that made `link`. It checks that the hub holds the key the link names
    /// before sending anything. A satellite joins its own hub again, as after
    /// the hub was restored or unlinked it, and its link is replaced in one
    /// step: the link it holds works until the new one is kept and used.
    /// Another hub is refused until this server is unlinked.
    Join {
        /// The command's ID, made by the client.
        command_id: CommandId,
        /// The link `link.invite` gave on the hub.
        link: SecretUrl,
    },
    /// On a hub, ends a satellite's link: its sessions are revoked and its
    /// connections closed, and its listens and its place in the library's
    /// registry stay. On a satellite, ends its own link to its hub, whether or
    /// not the hub answers: it holds no library again, and may join one. The
    /// hub is not told, and takes the satellite's token until it is unlinked
    /// there too.
    Unlink {
        /// The command's ID, made by the client.
        command_id: CommandId,
        /// On a hub, the satellite to unlink. On a satellite, left out or its
        /// hub's ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        server_id: Option<ServerId>,
    },
    /// On a satellite, replaces its link's token with a new one from its hub,
    /// over the link's pinned TLS. The old token ends once the hub has seen
    /// the new one used. Answers `unavailable`, with the reason
    /// `rotation_unconfirmed`, when the new token is kept and the hub has not
    /// yet seen it: it will at the next connection.
    Rotate {
        /// The command's ID, made by the client.
        command_id: CommandId,
    },
}

impl LinkManageParams {
    /// The command's ID.
    pub const fn command_id(&self) -> CommandId {
        match self {
            Self::Join { command_id, .. }
            | Self::Unlink { command_id, .. }
            | Self::Rotate { command_id } => *command_id,
        }
    }
}

/// The result of `link.manage`: the receipt and this server's link status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkManaged {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// This server's link status after the command.
    pub link_status: LinkStatus,
}

/// The result of `link.status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkStatus {
    /// This server's role.
    pub role: ServerRole,
    /// On a satellite, its hub. Left out on any other server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub hub: Option<HubStatus>,
    /// On a hub, the satellites linked to it, oldest first.
    #[serde(default)]
    pub satellites: Vec<SatelliteStatus>,
    /// When this server keeps its machine from sleeping for its linked
    /// servers.
    pub awake: Awake,
    /// Whether it does now.
    pub kept_awake: bool,
}

/// When a hub keeps its machine from sleeping for its linked servers: a
/// preference of the server's own, set with `server.setSettings` and kept
/// with it. The display may sleep in every mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Awake {
    /// While a linked server plays, or has made a call within the last
    /// `minutes`: at most [`Awake::MAX_MINUTES`], and none for while one
    /// plays only.
    WhileActive {
        /// How long after a linked server's last call.
        minutes: u32,
    },
    /// For as long as the server runs.
    Always,
    /// Never: the machine sleeps as its own settings say.
    Never,
}

impl Awake {
    /// The longest window: a week.
    pub const MAX_MINUTES: u32 = 7 * 24 * 60;

    /// Whether a server takes this setting.
    pub fn is_valid(self) -> bool {
        !matches!(self, Self::WhileActive { minutes } if minutes > Self::MAX_MINUTES)
    }
}

impl Default for Awake {
    /// While active, for 30 minutes.
    fn default() -> Self {
        Self::WhileActive { minutes: 30 }
    }
}

/// A satellite's hub, as the satellite knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HubStatus {
    /// The hub's server ID.
    pub server_id: ServerId,
    /// The hub's name. Text from another machine: display only.
    pub name: String,
    /// The library the hub holds.
    pub library_id: LibraryId,
    /// The hub epoch the satellite last saw.
    pub epoch: i64,
    /// Where the hub is reached, in the order they are tried.
    pub routes: Vec<String>,
    /// When the satellite joined, as Unix milliseconds.
    pub linked_at_ms: i64,
    /// Whether the hub answered the last time the satellite tried it. Left
    /// out until it has tried, which it does when it is first asked for
    /// something only the hub has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub answers: Option<bool>,
    /// Since when it has, or has not, as Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub since_ms: Option<i64>,
    /// How the satellite last reached it: the route as the link names it,
    /// and the address it resolved to where that differs, such as
    /// `studio-mac.local:4747 (192.168.1.20:4747)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub route: Option<String>,
    /// Why the last try failed, while it does not answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub problem: Option<String>,
}

/// A satellite, as its hub knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SatelliteStatus {
    /// The satellite's server ID.
    pub server_id: ServerId,
    /// Its name when it joined. Text from another machine: display only.
    pub name: String,
    /// When its link session was issued, as Unix milliseconds: when it
    /// joined, or last rotated its token.
    pub linked_at_ms: i64,
    /// The permissions granted to this satellite's link session.
    #[serde(default)]
    pub permissions: Vec<Permission>,
    /// The named role matching its permissions, if unchanged from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub token_role: Option<TokenRole>,
    /// Whether this satellite currently holds an active presence connection to
    /// the hub.
    #[serde(default)]
    pub reachable: bool,
    /// When this satellite was last seen by the hub (handshake, ping, or call),
    /// in Unix milliseconds. Left out if not yet seen in this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_seen_at_ms: Option<i64>,
    /// The satellite's build display version from its most recent `server.hello`,
    /// when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub version: Option<String>,
    /// Coarse output or audio glitch note reported by this satellite's player,
    /// when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub audio_problem: Option<String>,
}

/// The params of `link.snapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkSnapshotParams {
    /// Track appearances, each answered in its place.
    #[serde(default)]
    pub track_ids: Vec<TrackId>,
    /// A release, whose tracks are answered after them, in disc and track
    /// order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub release_id: Option<ReleaseId>,
}

/// The params of `link.totalsSince`: asks the hub for recording and album
/// totals updated after `sinceRevision`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LinkTotalsSinceParams {
    /// Highest library revision already applied on the satellite. `0` returns
    /// all current recording and album totals. Pass the same `sinceRevision`
    /// on every page while following `nextCursor`, and advance the stored
    /// watermark only after receiving the final page (`nextCursor` omitted).
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<u64>"))]
    pub since_revision: u64,
    /// Continuation token returned as `nextCursor` from an earlier page.
    /// Binds both the snapshot `libraryRevision` and `sinceRevision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cursor: Option<String>,
    /// Maximum combined recording and album entries in this response page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
}

/// Current play count, last-played timestamp, and rating/love state for one
/// listener and canonical recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct RecordingTotals {
    /// Listener whose recording state changed.
    pub listener_id: ListenerId,
    /// Canonical recording ID.
    pub recording_id: RecordingId,
    /// Total counting, non-excluded plays across all editions.
    pub play_count: u64,
    /// Timestamp of the most recent dated counting play (Unix milliseconds),
    /// if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_played_at_ms: Option<i64>,
    /// Local calendar date of that play (`YYYYMMDD`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_played_date_ymd: Option<i32>,
    /// Listener star rating (`0..=100`), if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub rating: Option<u32>,
    /// Count of independent sources loving this recording (`loved = lovedSources > 0`).
    pub loved_sources: u32,
    /// Highest library revision touching this recording's totals or rating.
    pub updated_at_revision: u64,
    /// Library revision stamped on the row itself for monotonic tie-breaking.
    pub rev: u64,
}

/// Current play count across all tracks of an album tile (a release group
/// or an expanded release) for one listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AlbumTotals {
    /// Listener whose album play totals changed.
    pub listener_id: ListenerId,
    /// The album tile (`release_group` or expanded `release`).
    #[serde(rename = "ref")]
    pub album: AlbumRef,
    /// Total counting, non-excluded plays across the album's tracks.
    pub play_count: u64,
    /// Timestamp of the most recent dated counting play (Unix milliseconds),
    /// if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_played_at_ms: Option<i64>,
    /// Local calendar date of that play (`YYYYMMDD`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_played_date_ymd: Option<i32>,
    /// Highest library revision touching this album's play totals.
    pub updated_at_revision: u64,
    /// Library revision stamped on the row itself for monotonic tie-breaking.
    pub rev: u64,
}

/// The result of `link.totalsSince`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkTotalsSince {
    /// Hub library revision at the snapshot where totals were read.
    pub library_revision: u64,
    /// Recording totals and rating updates since `sinceRevision`.
    pub recordings: Vec<RecordingTotals>,
    /// Album play total updates since `sinceRevision`.
    pub albums: Vec<AlbumTotals>,
    /// Present when more entries remain at `libraryRevision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub next_cursor: Option<String>,
}

/// The result of `link.snapshot`: what a satellite's player reads of the
/// library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkSnapshot {
    /// Each appearance asked for, in order: `null` for one the library
    /// does not have.
    pub tracks: Vec<Option<TrackSummary>>,
    /// The release's tracks, when one was asked for and the library has
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub release: Option<Vec<TrackSummary>>,
    /// The library's first listener: whom a new player plays for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub listener_id: Option<ListenerId>,
}

/// The params of `link.copies`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkCopiesParams {
    /// The track appearance.
    pub track_id: TrackId,
}

/// The result of `link.copies`: the masters of a track the hub holds, best
/// first, each fetched from `GET /v1/audio/{trackId}/{sourceItemId}/
/// {revision}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkCopies {
    /// The copies, best first.
    pub copies: Vec<HubCopy>,
}

/// One master a hub holds of a track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct HubCopy {
    /// The master's source item: what a listen names.
    pub source_item_id: SourceItemId,
    /// The revision of it the scan last read.
    pub revision: i64,
    /// The audio asset it plays as.
    pub audio_asset_id: AudioAssetId,
    /// Its length, as the scan read it. 0 when unknown.
    pub duration_ms: i64,
    /// Its size in bytes.
    pub size_bytes: u64,
    /// The file's extension, in lower case, which a decoder may go by.
    pub extension: String,
}

/// The params of `link.observation`: one listen a satellite's player recorded,
/// as its outbox sends it, with the stamps of this send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkObservationParams {
    /// The listen's ID, which is also its source key at the hub: sent
    /// again, it is taken in once.
    pub command_id: CommandId,
    /// The listen record, as the playing server staged it.
    pub record: serde_json::Value,
    /// The satellite's wall clock when it sent this.
    pub sent_at_ms: i64,
    /// Its monotonic clock then.
    pub sent_mono_ms: i64,
    /// The boot that clock counts from.
    pub sent_boot_id: BootId,
}

/// What became of a listen a satellite sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ObservationTaken {
    /// It is in the record now.
    Stored,
    /// The record had it already: this was a resend.
    Duplicate,
    /// The record has another listen under its ID, and kept that one.
    Conflict,
}

/// The result of `link.observation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkObserved {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// What became of it.
    pub taken: ObservationTaken,
}

/// One live report on a player's presence connection. The hub identifies
/// the player from that connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "topic",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum LinkPlayerEvent {
    /// A complete player state.
    Playback(Box<crate::PlaybackEvent>),
    /// The current entry's position.
    Progress(crate::ProgressEvent),
    /// The queue revision.
    Queue(crate::QueueEvent),
    /// The player started hearing a track, including a new play of the same entry.
    Began {
        /// The appearance being heard.
        track_id: TrackId,
        /// Length of the track in milliseconds.
        duration_ms: u64,
    },
}

/// What a satellite tells its hub every few seconds with `link.ping`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkPingParams {
    /// Whether the satellite's player is playing.
    pub playing: bool,
    /// Current playback status, track title and output, from the presence connection alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player: Option<crate::PlayerSummary>,
    /// Coarse output or audio glitch note on this satellite, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub audio_problem: Option<String>,
}

/// The result of `link.ping`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkPinged {
    /// Whether the hub keeps its machine from sleeping for its linked
    /// servers now.
    pub kept_awake: bool,
}

/// The params of `link.renew`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkRenewParams {
    /// This attempt's ID, made by the satellite: the command the hub
    /// answers once. Its token is not kept, so the same attempt again is
    /// refused.
    pub attempt: CommandId,
    /// The signature, as 128 hex digits, of [`link_renew_proof`] with the
    /// key the satellite proved when it joined.
    pub proof: String,
}

/// The result of `link.renew`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkRenewed {
    /// The new link session's token. The one the satellite holds works
    /// until this one is used.
    pub token: SecretString,
}

/// What a satellite signs to renew its link session: a fixed label, the
/// hub's ID, its own, the SHA-256 of the token it holds, and the attempt's
/// ID. The signature is good for replacing that token, once.
pub fn link_renew_proof(hub: Id, satellite: Id, token_hash: &[u8; 32], attempt: Id) -> Vec<u8> {
    const LABEL: &[u8] = b"ritornel link renew proof v1\0";
    let mut message = Vec::with_capacity(LABEL.len() + 16 + 16 + 32 + 16);
    message.extend_from_slice(LABEL);
    message.extend_from_slice(hub.as_bytes());
    message.extend_from_slice(satellite.as_bytes());
    message.extend_from_slice(token_hash);
    message.extend_from_slice(attempt.as_bytes());
    message
}

/// What a satellite sends to `POST /v1/link` to join: the invite's secret
/// and who it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkRequest {
    /// The invite's secret, as hex.
    pub secret: SecretString,
    /// The satellite's server ID.
    pub server_id: ServerId,
    /// The satellite's name.
    pub name: String,
    /// The satellite's public key, as 64 hex digits.
    pub public_key: String,
    /// The signature, as 128 hex digits, of [`link_request_proof`] for the
    /// hub, this server, its contract range, and this secret: proof that
    /// the satellite holds its key, which also binds what it asks to it.
    pub proof: String,
    /// The [contract version](crate::CONTRACT_VERSION) the satellite speaks.
    pub contract_version: u32,
    /// The minimum [contract version](crate::MIN_CONTRACT_VERSION) the
    /// satellite accepts.
    pub min_contract_version: u32,
}

/// What the hub answers a satellite that joined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkGranted {
    /// The link session's token, which the satellite presents from now on.
    pub token: SecretString,
    /// The library the hub holds.
    pub library_id: LibraryId,
    /// The hub epoch.
    pub epoch: i64,
}

/// What a satellite signs to prove it holds its key when it joins: a fixed
/// label, the hub's ID, the satellite's own ID, its contract version and
/// compatibility floor, and the invite's secret. The signature is good for
/// this hub, this invite and this request alone: whoever reads a join cannot
/// send it again as another server or another contract range.
pub fn link_request_proof(
    hub: Id,
    satellite: Id,
    contract_version: u32,
    min_contract_version: u32,
    secret: &[u8],
) -> Vec<u8> {
    const LABEL: &[u8] = b"ritornel link request proof v3\0";
    let mut message = Vec::with_capacity(LABEL.len() + 16 + 16 + 4 + 4 + secret.len());
    message.extend_from_slice(LABEL);
    message.extend_from_slice(hub.as_bytes());
    message.extend_from_slice(satellite.as_bytes());
    message.extend_from_slice(&contract_version.to_be_bytes());
    message.extend_from_slice(&min_contract_version.to_be_bytes());
    message.extend_from_slice(secret);
    message
}

/// The scheme of an invite link.
const SCHEME: &str = "ritornel://link/";

/// An invite, as its link writes it:
/// `ritornel://link/<hub ID>?key=<public key>&route=<host:port>…#<secret>`.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteLink {
    /// The hub's server ID.
    pub hub: ServerId,
    /// The hub's public key.
    pub key: [u8; 32],
    /// Where the hub may be reached, in order.
    pub routes: Vec<String>,
    /// The secret that is traded for a link session.
    pub secret: [u8; 32],
}

impl InviteLink {
    /// Reads a link. `None` if it is not one.
    pub fn parse(text: &str) -> Option<Self> {
        let rest = text.trim().strip_prefix(SCHEME)?;
        let (rest, secret) = rest.split_once('#')?;
        let (hub, query) = rest.split_once('?')?;
        let mut key = None;
        let mut routes = Vec::new();
        for pair in query.split('&') {
            match pair.split_once('=')? {
                ("key", value) => key = Some(hex::decode_array(value)?),
                ("route", value) if !value.is_empty() => routes.push(value.to_owned()),
                _ => return None,
            }
        }
        if routes.is_empty() {
            return None;
        }
        // An invite from a hub before contract 15 names it by a bare UUID.
        // It is still read, so that the hub can be asked and the satellite
        // told which of the two to update.
        let hub = hub
            .parse::<ServerId>()
            .or_else(|_| hub.parse::<Id>().map(ServerId::from))
            .ok()?;
        Some(Self {
            hub,
            key: key?,
            routes,
            secret: hex::decode_array(secret)?,
        })
    }
}

/// The link itself, secret and all: it is what a person copies to the
/// satellite.
impl fmt::Display for InviteLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{SCHEME}{}?key={}", self.hub, hex::encode(&self.key))?;
        for route in &self.routes {
            write!(f, "&route={route}")?;
        }
        write!(f, "#{}", hex::encode(&self.secret))
    }
}

/// Never the secret.
impl fmt::Debug for InviteLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InviteLink")
            .field("hub", &self.hub)
            .field("routes", &self.routes)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_join_proof_names_the_hub_the_satellite_and_its_release() {
        let hub = Id::from_bytes([1; 16]);
        let satellite = Id::from_bytes([2; 16]);
        let secret = [9; 32];
        let proof = link_request_proof(hub, satellite, 14, 13, &secret);
        assert!(proof.starts_with(b"ritornel link request proof v3\0"));
        for other in [
            link_request_proof(Id::from_bytes([3; 16]), satellite, 14, 13, &secret),
            link_request_proof(hub, Id::from_bytes([3; 16]), 14, 13, &secret),
            link_request_proof(hub, satellite, 15, 13, &secret),
            link_request_proof(hub, satellite, 14, 14, &secret),
            link_request_proof(hub, satellite, 14, 13, &[8; 32]),
        ] {
            assert_ne!(proof, other);
        }
        // What a satellite of an earlier proof version signed is not this.
        let before = [
            b"ritornel link request proof v2\0".as_slice(),
            hub.as_bytes(),
            satellite.as_bytes(),
            &14u32.to_be_bytes(),
            &secret,
        ]
        .concat();
        assert_ne!(proof, before);
    }

    #[test]
    fn a_renewal_proof_names_the_hub_the_satellite_the_token_it_replaces_and_the_attempt() {
        let hub = Id::from_bytes([1; 16]);
        let satellite = Id::from_bytes([2; 16]);
        let attempt = Id::from_bytes([4; 16]);
        let proof = link_renew_proof(hub, satellite, &[9; 32], attempt);
        assert!(proof.starts_with(b"ritornel link renew proof v1\0"));
        for other in [
            link_renew_proof(satellite, satellite, &[9; 32], attempt),
            link_renew_proof(hub, hub, &[9; 32], attempt),
            link_renew_proof(hub, satellite, &[8; 32], attempt),
            link_renew_proof(hub, satellite, &[9; 32], hub),
        ] {
            assert_ne!(proof, other);
        }
        let renewed = LinkRenewed {
            token: SecretString::new("secret"),
        };
        assert!(!format!("{renewed:?}").contains("secret"));
        let granted = LinkGranted {
            token: SecretString::new("SENTINEL_GRANTED"),
            library_id: hub.into(),
            epoch: 1,
        };
        assert!(!format!("{granted:?}").contains("SENTINEL"));
        let invite_wire = LinkInvite {
            link: SecretUrl::new("ritornel://link/hub#SENTINEL_INVITE"),
            expires_at_ms: 1,
        };
        assert!(!format!("{invite_wire:?}").contains("SENTINEL"));
    }

    #[test]
    fn link_managed_and_listened_round_trip_with_flattened_receipt() {
        let managed = LinkManaged {
            receipt: Receipt::done(Id::from_bytes([7; 16]).into(), None),
            link_status: LinkStatus {
                role: ServerRole::Unassigned,
                hub: None,
                satellites: Vec::new(),
                awake: Awake::Never,
                kept_awake: false,
            },
        };
        let encoded = serde_json::to_value(&managed).unwrap();
        assert_eq!(encoded["status"], "done");
        assert_eq!(encoded["linkStatus"]["role"], "unassigned");
        assert_eq!(
            serde_json::from_value::<LinkManaged>(encoded).unwrap(),
            managed
        );

        let listened = LinkObserved {
            receipt: Receipt::done(Id::from_bytes([8; 16]).into(), None),
            taken: ObservationTaken::Stored,
        };
        let encoded = serde_json::to_value(listened).unwrap();
        assert_eq!(encoded["status"], "done");
        assert_eq!(encoded["taken"], "stored");
        assert_eq!(
            serde_json::from_value::<LinkObserved>(encoded).unwrap(),
            listened
        );
    }

    fn invite() -> InviteLink {
        InviteLink {
            hub: Id::from_bytes([0x11; 16]).into(),
            key: [0x22; 32],
            routes: vec![
                "192.168.1.20:4747".to_owned(),
                "100.101.7.3:4747".to_owned(),
            ],
            secret: [0x33; 32],
        }
    }

    #[test]
    fn a_link_reads_back_as_it_was_written() {
        let text = invite().to_string();
        let hub = "server_11111111111111111111111111111111";
        assert!(text.starts_with(&format!("ritornel://link/{hub}?key=2222")));
        assert!(text.contains("&route=192.168.1.20:4747&route=100.101.7.3:4747#3333"));
        assert_eq!(InviteLink::parse(&format!("  {text}\n")), Some(invite()));
        assert!(!format!("{:?}", invite()).contains("3333"));
    }

    #[test]
    fn earlier_link_naming_hub_bare_reads() {
        let typed = invite().to_string();
        let bare = typed.replace(
            "server_11111111111111111111111111111111",
            "11111111-1111-1111-1111-111111111111",
        );
        assert_eq!(InviteLink::parse(&bare), Some(invite()));
    }

    #[test]
    fn anything_else_is_not_a_link() {
        let text = invite().to_string();
        for wrong in [
            String::new(),
            text.replace("ritornel://link/", "http://"),
            text.replace('#', "&"),
            text.replace("key=22", "key=zz"),
            text.replace("&route=192.168.1.20:4747&route=100.101.7.3:4747", ""),
            text.replace("route=", "other="),
            text.replace("#3333", "#33"),
        ] {
            assert_eq!(InviteLink::parse(&wrong), None, "{wrong}");
        }
    }

    #[test]
    fn totals_since_params_rejects_unknown_fields() {
        let err = serde_json::from_str::<LinkTotalsSinceParams>(
            r#"{"sinceRevision":4,"extraField":true}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("extraField"), "{err}");

        let paged = serde_json::from_str::<LinkTotalsSinceParams>(
            r#"{"sinceRevision":4,"cursor":"r:9:4:abc","limit":100}"#,
        )
        .unwrap();
        assert_eq!(paged.cursor.as_deref(), Some("r:9:4:abc"));
        assert_eq!(paged.limit, Some(100));
    }

    #[test]
    fn totals_since_wire_formats_ms_timestamp() {
        let rec = RecordingTotals {
            listener_id: Id::from_bytes([0x01; 16]).into(),
            recording_id: Id::from_bytes([0x11; 16]).into(),
            play_count: 2,
            last_played_at_ms: Some(1_700_000_000_000),
            last_played_date_ymd: Some(20231114),
            rating: None,
            loved_sources: 0,
            updated_at_revision: 5,
            rev: 5,
        };
        let wire = serde_json::to_value(rec).unwrap();
        assert_eq!(wire["lastPlayedAtMs"], 1_700_000_000_000i64);
        assert_eq!(wire["lastPlayedDateYmd"], 20231114);
        assert!(wire.get("lastPlayedAt").is_none());

        let resp = LinkTotalsSince {
            library_revision: 9,
            recordings: vec![rec],
            albums: Vec::new(),
            next_cursor: Some("v2:9:4:r:5:1:1".to_owned()),
        };
        let resp_wire = serde_json::to_value(resp).unwrap();
        assert_eq!(resp_wire["nextCursor"], "v2:9:4:r:5:1:1");
    }
}
