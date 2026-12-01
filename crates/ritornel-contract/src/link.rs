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

use crate::{Id, Permission, ServerRole, TokenRole, TrackSummary, hex};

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
    /// The link to give the satellite: `link.join` takes it. It holds a
    /// secret, and works once.
    pub link: String,
    /// When it stops working, as Unix milliseconds.
    pub expires_at_ms: i64,
}

/// The params of `link.join`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkJoinParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
    /// The link `link.invite` gave on the hub.
    pub link: String,
}

/// The params of `link.unlink`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkUnlinkParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
    /// On a hub, the satellite to unlink. On a satellite, left out or its
    /// hub's ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub server_id: Option<Id>,
}

/// The params of `link.rotate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkRotateParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
}

/// The result of `link.status`, `link.join`, `link.unlink` and
/// `link.rotate`.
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
    pub server_id: Id,
    /// The hub's name. Text from another machine: display only.
    pub name: String,
    /// The library the hub holds.
    pub library_id: Id,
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
    pub server_id: Id,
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

/// The params of `link.tracks`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkTracksParams {
    /// Track appearances, each answered in its place.
    #[serde(default)]
    pub appearances: Vec<Id>,
    /// A release, whose tracks are answered after them, in disc and track
    /// order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub release: Option<Id>,
}

/// The result of `link.tracks`: what a satellite's player reads of the
/// library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkTracks {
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
    pub listener: Option<Id>,
}

/// The params of `link.copies`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkCopiesParams {
    /// The track appearance.
    pub appearance: Id,
}

/// The result of `link.copies`: the masters of a track the hub holds, best
/// first, each fetched from `GET /v1/audio/{appearanceId}/{sourceItemId}/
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
    pub source_item_id: Id,
    /// The revision of it the scan last read.
    pub revision: i64,
    /// The audio asset it plays as.
    pub asset_id: Id,
    /// Its length, as the scan read it. 0 when unknown.
    pub duration_ms: i64,
    /// Its size in bytes.
    pub size_bytes: u64,
    /// The file's extension, in lower case, which a decoder may go by.
    pub extension: String,
}

/// The params of `link.listen`: one listen a satellite's player recorded,
/// as its outbox sends it, with the stamps of this send.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkListenParams {
    /// The listen's ID, which is also its source key at the hub: sent
    /// again, it is taken in once.
    pub idempotency_key: Id,
    /// The listen record, as the playing server staged it.
    pub record: serde_json::Value,
    /// The satellite's wall clock when it sent this.
    pub sent_at_ms: i64,
    /// Its monotonic clock then.
    pub sent_mono_ms: i64,
    /// The boot that clock counts from.
    pub sent_boot: Id,
}

/// What became of a listen a satellite sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ListenTaken {
    /// It is in the record now.
    Stored,
    /// The record had it already: this was a resend.
    Duplicate,
    /// The record has another listen under its ID, and kept that one.
    Conflict,
}

/// The result of `link.listen`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkListened {
    /// What became of it.
    pub taken: ListenTaken,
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
        appearance_id: Id,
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
    /// This attempt's ID, made by the satellite. The hub answers one once:
    /// its token is not kept, so the same attempt again is refused.
    pub attempt: Id,
    /// The signature, as 128 hex digits, of [`link_renew_proof`] with the
    /// key the satellite proved when it joined.
    pub proof: String,
}

/// The result of `link.renew`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkRenewed {
    /// The new link session's token. The one the satellite holds works
    /// until this one is used.
    pub token: String,
}

/// The token is a secret.
impl fmt::Debug for LinkRenewed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkRenewed").finish_non_exhaustive()
    }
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
    pub secret: String,
    /// The satellite's server ID.
    pub server_id: Id,
    /// The satellite's name.
    pub name: String,
    /// The satellite's public key, as 64 hex digits.
    pub public_key: String,
    /// The signature, as 128 hex digits, of [`link_request_proof`] for the
    /// hub, this server, this contract version and this secret: proof that
    /// the satellite holds its key, which also binds what it asks to it.
    pub proof: String,
    /// The [contract version](crate::CONTRACT_VERSION) the satellite
    /// speaks. A hub refuses another.
    pub contract_version: u32,
}

/// What the hub answers a satellite that joined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LinkGranted {
    /// The link session's token, which the satellite presents from now on.
    pub token: String,
    /// The library the hub holds.
    pub library_id: Id,
    /// The hub epoch.
    pub epoch: i64,
}

/// What a satellite signs to prove it holds its key when it joins: a fixed
/// label, the hub's ID, the satellite's own ID, the contract version it
/// speaks and the invite's secret. The signature is good for this hub, this
/// invite and this request alone: whoever reads a join cannot send it again
/// as another server or another release.
pub fn link_request_proof(hub: Id, satellite: Id, contract_version: u32, secret: &[u8]) -> Vec<u8> {
    const LABEL: &[u8] = b"ritornel link request proof v2\0";
    let mut message = Vec::with_capacity(LABEL.len() + 16 + 16 + 4 + secret.len());
    message.extend_from_slice(LABEL);
    message.extend_from_slice(hub.as_bytes());
    message.extend_from_slice(satellite.as_bytes());
    message.extend_from_slice(&contract_version.to_be_bytes());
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
    pub hub: Id,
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
        Some(Self {
            hub: hub.parse().ok()?,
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
        let proof = link_request_proof(hub, satellite, 8, &secret);
        assert!(proof.starts_with(b"ritornel link request proof v2\0"));
        for other in [
            link_request_proof(Id::from_bytes([3; 16]), satellite, 8, &secret),
            link_request_proof(hub, Id::from_bytes([3; 16]), 8, &secret),
            link_request_proof(hub, satellite, 7, &secret),
            link_request_proof(hub, satellite, 8, &[8; 32]),
        ] {
            assert_ne!(proof, other);
        }
        // What a satellite of the release before signed is not this.
        let before = [
            b"ritornel link request proof v1\0".as_slice(),
            hub.as_bytes(),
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
            token: "secret".to_owned(),
        };
        assert!(!format!("{renewed:?}").contains("secret"));
    }

    fn invite() -> InviteLink {
        InviteLink {
            hub: Id::from_bytes([0x11; 16]),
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
        assert!(text.starts_with("ritornel://link/11111111-1111-1111-1111-111111111111?key=2222"));
        assert!(text.contains("&route=192.168.1.20:4747&route=100.101.7.3:4747#3333"));
        assert_eq!(InviteLink::parse(&format!("  {text}\n")), Some(invite()));
        assert!(!format!("{:?}", invite()).contains("3333"));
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
}
