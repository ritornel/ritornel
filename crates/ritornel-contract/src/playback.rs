//! The player's calls and what they carry: what is playing, the transport,
//! and the queue. See "Commands, playback, and jobs" in
//! docs/internals/contract.md.
//!
//! Playback commands are safe to retry by construction: there is no
//! toggle, a position is absolute, and a skip or a seek names the entry it
//! acts on, so one sent late changes nothing once the player has moved on.

use serde::{Deserialize, Serialize};

use crate::{
    ArtistId, CommandId, Filter, ImageId, PlayerId, QueueEntryId, RecordingId, ReleaseId, ServerId,
    SortKey, TrackId,
};
use crate::{Id, Receipt};

/// What the player is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PlaybackStatus {
    /// Nothing is playing.
    Stopped,
    /// The current entry is playing.
    Playing,
    /// The current entry is paused.
    Paused,
    /// Playing, and waiting for audio.
    Buffering,
}

/// What a track shows: one appearance's displayed fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TrackSummary {
    /// The track appearance.
    pub track_id: TrackId,
    /// Its recording.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub recording_id: Option<RecordingId>,
    /// Its release. Left out for a loose file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub release_id: Option<ReleaseId>,
    /// The title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub title: Option<String>,
    /// The artist credit, as one string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist: Option<String>,
    /// The album's title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album: Option<String>,
    /// The disc number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub disc_number: Option<u32>,
    /// The track number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub track_number: Option<u32>,
    /// The length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub duration_ms: Option<u64>,
    /// The cover of its release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub image_id: Option<ImageId>,
    /// The listener's stars for its recording, 0 to 100, ten to the half
    /// star. Left out when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub rating: Option<u32>,
    /// Whether its recording is loved, here or at a service.
    #[serde(default)]
    pub loved: bool,
}

/// The copy the player has open for the current entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct CopyInUse {
    /// The server the copy is on.
    pub server_id: ServerId,
    /// What it is to the track: currently `master`.
    pub role: String,
    /// Its codec.
    pub codec: String,
    /// Its sample rate.
    pub sample_rate_hz: u32,
    /// Its channels.
    pub channels: u32,
    /// Its bit depth, where the codec has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bit_depth: Option<u32>,
}

/// How an output runs. See "Audio pipeline" in docs/internals/playback.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// One stream at the device's rate, shared with other programs; a track
    /// at another rate is resampled.
    Shared,
    /// The device fetches each track's file and renders it itself, so what
    /// reaches it is the file's own format.
    Direct,
}

/// The output the player renders through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OutputInfo {
    /// Its name: the device's, or `null` for the output that makes no
    /// sound.
    pub name: String,
    /// How it runs.
    pub mode: OutputMode,
    /// Its rate.
    pub sample_rate_hz: u32,
    /// Its channels.
    pub channels: u32,
    /// What is wrong with it, while something is: it went away, or cannot
    /// be opened. The player waits, paused where it was, blaming no track,
    /// and Play tries the output again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub problem: Option<OutputProblem>,
}

/// Why an output cannot be played through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OutputProblemReason {
    /// The output went away, or stopped taking sound.
    Lost,
    /// Something other than Ritornel plays on the device now.
    TakenOver,
    /// The device does not answer.
    Unreachable,
}

/// What is wrong with the output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct OutputProblem {
    /// When it first failed, as Unix milliseconds.
    pub began_at_ms: i64,
    /// What it said the last time. Display text only.
    pub detail: String,
    /// Why, where it is one of these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<OutputProblemReason>,
    /// What took the device over, as the device names it. Display text
    /// only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub source: Option<String>,
}

/// Repeat. See "Queue and session" in docs/internals/playback.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Repeat {
    /// The queue plays once.
    Off,
    /// The queue starts again at its end, in a new order when shuffled.
    All,
    /// The entry starts again at its end, as a new listen. Next still
    /// moves on.
    One,
}

/// The player's state, whole: the result of `playback.get` and what a
/// `playback` event carries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PlaybackState {
    /// Counts the changes to this state. A client keeps the copy with the
    /// highest.
    pub revision: u64,
    /// What the player is doing.
    pub status: PlaybackStatus,
    /// The entry it is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub entry_id: Option<QueueEntryId>,
    /// That entry's place in the queue, from 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub index: Option<u32>,
    /// What that entry's track shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub track: Option<TrackSummary>,
    /// The copy open for it, while one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub copy: Option<CopyInUse>,
    /// Where in the track.
    pub position_ms: u64,
    /// How long the track is, when that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub duration_ms: Option<u64>,
    /// The player's own gain, 0 to 1.
    pub volume: f64,
    /// Whether it is muted.
    pub muted: bool,
    /// Whether the queue plays in its stored shuffled order.
    pub shuffle: bool,
    /// Repeat.
    pub repeat: Repeat,
    /// The output.
    pub output: OutputInfo,
    /// The queue's revision.
    pub queue_revision: u64,
    /// How many entries the queue has.
    pub queue_length: u64,
}

/// Why tracks were queued: a kind, and what it refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ContextKind {
    /// By hand.
    Manual,
    /// As an album.
    Album,
    /// From an artist's page.
    Artist,
    /// From a playlist.
    Playlist,
    /// From a list query.
    Query,
    /// By an agent.
    Agent,
}

/// Why tracks were queued, which every listen of them records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum PlayContext {
    /// Picked one by one.
    Manual,
    /// As an album: this release.
    Album {
        /// The release.
        release_id: ReleaseId,
    },
    /// From this artist's page.
    Artist {
        /// The artist.
        artist_id: ArtistId,
    },
    /// From a playlist.
    Playlist,
    /// From a list query.
    Query,
    /// By an agent.
    Agent,
}

pub(crate) fn check_strict_play_context<E: serde::de::Error>(
    val: &serde_json::Value,
) -> Result<(), E> {
    crate::list::check_tagged(
        val,
        "type",
        &[
            ("manual", &["type"]),
            ("playlist", &["type"]),
            ("query", &["type"]),
            ("agent", &["type"]),
            ("album", &["type", "releaseId"]),
            ("artist", &["type", "artistId"]),
        ],
    )
}

fn strict_play_context<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<PlayContext, D::Error> {
    crate::list::strict_with(deserializer, check_strict_play_context)
}

fn strict_play_context_opt<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PlayContext>, D::Error> {
    crate::list::strict_opt_with(deserializer, check_strict_play_context)
}

impl PlayContext {
    /// The context of this kind that refers to `reference`, as a server keeps
    /// it. An album or artist context that refers to nothing is a manual one.
    pub fn of(kind: ContextKind, reference: Option<Id>) -> Self {
        match (kind, reference) {
            (ContextKind::Album, Some(release)) => Self::Album {
                release_id: release.into(),
            },
            (ContextKind::Artist, Some(artist)) => Self::Artist {
                artist_id: artist.into(),
            },
            (ContextKind::Manual | ContextKind::Album | ContextKind::Artist, _) => Self::Manual,
            (ContextKind::Playlist, _) => Self::Playlist,
            (ContextKind::Query, _) => Self::Query,
            (ContextKind::Agent, _) => Self::Agent,
        }
    }

    /// Its kind.
    pub const fn kind(self) -> ContextKind {
        match self {
            Self::Manual => ContextKind::Manual,
            Self::Album { .. } => ContextKind::Album,
            Self::Artist { .. } => ContextKind::Artist,
            Self::Playlist => ContextKind::Playlist,
            Self::Query => ContextKind::Query,
            Self::Agent => ContextKind::Agent,
        }
    }

    /// What it refers to, as a server keeps it.
    pub fn reference(self) -> Option<Id> {
        match self {
            Self::Album { release_id } => Some(release_id.into()),
            Self::Artist { artist_id } => Some(artist_id.into()),
            _ => None,
        }
    }
}

/// Which catalog collection a playback query reads tracks from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueryCollection {
    /// Tracks (`tracks.list`).
    Tracks,
}

/// What `playback.play` plays and `queue.edit` adds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum PlaySource {
    /// These track appearances, in this order.
    Tracks {
        /// The tracks.
        track_ids: Vec<TrackId>,
    },
    /// A release, in disc and track order.
    Release {
        /// The release.
        release_id: ReleaseId,
    },
    /// Every track matched by a stateless list query, in its sort order.
    Query {
        /// The collection queried (`tracks` for track rows).
        collection: QueryCollection,
        /// The sort order. Defaults to the collection's default when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        sort: Option<SortKey>,
        /// Filter narrowing the query.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "crate::list::strict_filter_opt"
        )]
        #[cfg_attr(test, ts(optional))]
        filter: Option<Filter>,
        /// Text search query within the collection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        text: Option<String>,
        /// Track appearance in the resolved list to start playback from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        start_track_id: Option<TrackId>,
    },
}

/// What `player.loadTracks` asks a satellite player to do with hub-resolved
/// tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum LoadTracksAction {
    /// Replace the queue and begin playback.
    Play {
        /// Zero-based index into `trackIds` to start from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        start: Option<u32>,
        /// Shuffle on or off from now. Left out, the player's setting stays.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        shuffle: Option<bool>,
    },
    /// Insert the resolved tracks into the queue.
    Add {
        /// Where in the queue to place them.
        #[serde(deserialize_with = "strict_queue_place")]
        place: QueuePlace,
        /// The queue revision the edit was decided on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        expected_revision: Option<u64>,
        /// Whether to play if the queue was empty when added.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        play_if_empty: Option<bool>,
    },
}

/// The params of `player.loadTracks`: hub-resolved tracks sent by the hub to
/// a linked satellite player for remote `playback.play` or `queue.edit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlayerLoadTracksParams {
    /// The command's ID, made by the originating controller.
    pub command_id: CommandId,
    /// The resolved track appearances in order.
    pub track_ids: Vec<TrackId>,
    /// Why they are played or queued, resolved by the hub.
    #[serde(deserialize_with = "strict_play_context")]
    pub context: PlayContext,
    /// Whether to replace the queue and play or insert into the queue.
    pub action: LoadTracksAction,
    /// Lowercase hex SHA-256 fingerprint of the controller command rewritten
    /// into this call, preserving receipt identity across hub cache eviction.
    pub command_fingerprint: String,
}

/// The params of `playback.get`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaybackGetParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
}

/// The params of `playback.setMediaTarget`: the player the machine's media
/// keys are to control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SetMediaTargetParams {
    /// A player from `players.list`. Left out for the server's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
}

/// The result of `playback.setMediaTarget`: the player the machine's media
/// keys control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct MediaTarget {
    /// What the call came to: left out for the server's own, and by a
    /// server that holds no media session, whatever was asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
}

/// The params of `playback.play`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaybackPlayParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// What to play. It replaces the queue.
    pub source: PlaySource,
    /// The track to start at, from 0. The default is the first, or with
    /// shuffle on, any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub start: Option<u32>,
    /// Why it is played. With none, a release is played as an album and
    /// tracks by hand.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_context_opt"
    )]
    #[cfg_attr(test, ts(optional))]
    pub context: Option<PlayContext>,
    /// Shuffle on or off from now: on plays the start first and the rest
    /// in a new random order. Left out, the player's setting stays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub shuffle: Option<bool>,
}

/// The params of `playback.jump`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaybackJumpParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The entry to play now, from its beginning.
    pub entry_id: QueueEntryId,
}

/// The params of `playback.pause`, `playback.resume` and `playback.stop`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaybackCommandParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
}

/// The params of `playback.seek`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaybackSeekParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The entry to seek in. If the player has left it, nothing changes.
    pub entry_id: QueueEntryId,
    /// Where to.
    pub position_ms: u64,
}

/// Which way a skip goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SkipDirection {
    /// To the next entry.
    Next,
    /// To the previous entry, or to the start of this one when it is more
    /// than three seconds in.
    Previous,
}

/// The params of `playback.skip`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaybackSkipParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The entry to skip from. If the player has left it, nothing changes,
    /// so a skip sent again cannot skip twice.
    pub from_entry_id: QueueEntryId,
    /// Which way.
    pub direction: SkipDirection,
}

/// The params of `playback.set`: the player's settings, as absolute values.
/// One left out stays as it is.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PlaybackSetParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The player's own gain, 0 to 1. It is not the system's volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub volume: Option<f64>,
    /// Whether it is muted. The volume is kept while it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub muted: Option<bool>,
    /// Shuffle. On writes a new random order with the current entry first;
    /// off goes back to queue order at the current entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub shuffle: Option<bool>,
    /// Repeat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub repeat: Option<Repeat>,
}

/// What a playback command returns: the receipt, and where the command put
/// the player. The whole state is read with `playback.get` or sent on the
/// `playback` topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PlaybackChanged {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The queue's revision after the command.
    pub queue_revision: u64,
    /// The entry the command put the player on. One that cannot be played
    /// is moved past at once, so the player may already be on a later
    /// entry: `playback.get` and the `playback` topic say where it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub entry_id: Option<QueueEntryId>,
}

/// Which order `queue.window` reads the queue in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum QueueOrder {
    /// The order the entries were put in.
    Queue,
    /// The order they play in: the stored shuffled order while shuffle is
    /// on, queue order otherwise.
    Play,
    /// What plays after the current entry, in play order: Up next. The
    /// current entry is not among them.
    UpNext,
}

/// The params of `queue.window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueWindowParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The first entry, from 0.
    #[serde(default)]
    pub offset: u32,
    /// How many entries, at most 500. The default is 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
    /// The order. The default is queue order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub order: Option<QueueOrder>,
}

/// Where a `queue.edit` that adds puts what it adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum QueuePlace {
    /// Straight after the current entry, in queue order and in play order.
    Next,
    /// At the end of the queue, and while shuffled at a random place among
    /// the entries still to play.
    End,
    /// Straight after this entry, in both orders.
    After {
        /// The entry.
        #[serde(rename = "entryId")]
        entry_id: QueueEntryId,
    },
}

fn strict_queue_place<'de, D: serde::Deserializer<'de>>(d: D) -> Result<QueuePlace, D::Error> {
    crate::list::strict_with(d, |val| {
        crate::list::check_tagged(
            val,
            "type",
            &[
                ("next", &["type"]),
                ("end", &["type"]),
                ("after", &["type", "entryId"]),
            ],
        )
    })
}

/// The params of a `queue.edit` that adds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueAddParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// What to add.
    pub source: PlaySource,
    /// Where.
    #[serde(deserialize_with = "strict_queue_place")]
    pub place: QueuePlace,
    /// Why it is queued. With none, a release is queued as an album and
    /// tracks by hand.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_play_context_opt"
    )]
    #[cfg_attr(test, ts(optional))]
    pub context: Option<PlayContext>,
    /// The queue revision the edit was decided on. If the queue has moved
    /// past it, the edit is refused with `conflict` and changes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub expected_revision: Option<u64>,
    /// Whether to play what was added, from the entry that plays first,
    /// if the queue was empty when the server made the edit. Left out, or
    /// with anything in the queue, the player stays as it is, and with
    /// nothing current waits, stopped, on that entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub play_if_empty: Option<bool>,
}

/// The params of a `queue.edit` that removes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueRemoveParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The entries. One the queue no longer has is passed over. Taking out
    /// the current entry moves the player to the next.
    pub entry_ids: Vec<QueueEntryId>,
    /// As for an add.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub expected_revision: Option<u64>,
}

/// The params of a `queue.edit` that moves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueMoveParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The entries, in the order they are to have.
    pub entry_ids: Vec<QueueEntryId>,
    /// Where they go: straight after the current entry, straight after
    /// another, or last, in both orders.
    #[serde(deserialize_with = "strict_queue_place")]
    pub place: QueuePlace,
    /// As for an add.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub expected_revision: Option<u64>,
}

/// The params of a `queue.edit` that clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueueClearParams {
    /// Target from `players.list`. Omit to use this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// As for an add.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub expected_revision: Option<u64>,
}

/// The params of `queue.edit`: the change to make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum QueueEditParams {
    /// Adds tracks.
    Add(QueueAddParams),
    /// Removes entries.
    Remove(QueueRemoveParams),
    /// Moves entries.
    Move(QueueMoveParams),
    /// Removes every entry.
    Clear(QueueClearParams),
}

impl QueueEditParams {
    /// The player it changes the queue of, where one is named.
    pub const fn player_id(&self) -> Option<PlayerId> {
        match self {
            Self::Add(params) => params.player_id,
            Self::Remove(params) => params.player_id,
            Self::Move(params) => params.player_id,
            Self::Clear(params) => params.player_id,
        }
    }

    /// The command's ID.
    pub const fn command_id(&self) -> CommandId {
        match self {
            Self::Add(params) => params.command_id,
            Self::Remove(params) => params.command_id,
            Self::Move(params) => params.command_id,
            Self::Clear(params) => params.command_id,
        }
    }
}

/// One entry of the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QueueEntry {
    /// The entry.
    pub entry_id: QueueEntryId,
    /// Its track. Its display fields are left out when the library no
    /// longer has the appearance.
    pub track: TrackSummary,
    /// Why it could not be played, once it could not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub failed_reason: Option<String>,
}

/// The result of `queue.window`. A `queueRevision` other than the one a
/// client read before means it reads again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QueueWindow {
    /// The queue's revision.
    pub queue_revision: u64,
    /// How many entries there are in the order asked for.
    pub total: u64,
    /// The place of the entry the player is on, in the order asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub current_index: Option<u32>,
    /// The entries asked for, in queue order.
    pub entries: Vec<QueueEntry>,
}

/// What an event on the `playback` topic carries: the state, whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct PlaybackEvent {
    /// The selected player. Omitted for this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The state.
    pub state: PlaybackState,
}

/// What an event on the `progress` topic carries: where the playing entry
/// is, about once a second and at once on a change. The client carries
/// the position on from when the event arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ProgressEvent {
    /// The selected player. Omitted for this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The entry.
    pub entry_id: QueueEntryId,
    /// Where in it.
    pub position_ms: u64,
    /// Whether it is playing.
    pub playing: bool,
}

/// What an event on the `queue` topic carries: a hint to read the queue
/// again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct QueueEvent {
    /// The selected player. Omitted for this server's own player.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub player_id: Option<PlayerId>,
    /// The queue's revision after the change.
    pub queue_revision: u64,
}

/// The params of `sources.items`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SourcesItemsParams {
    /// An absolute path on the server: a folder in one of its roots, or a
    /// file.
    pub path: String,
}

/// The result of `sources.items`: the tracks of the files there, in the
/// order they are played: album by album, each in disc and track order. A
/// file the library has not bound to a track yet is left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SourceItems {
    /// The tracks.
    pub tracks: Vec<TrackSummary>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_output_says_how_it_runs_and_why_it_does_not() {
        for (mode, word) in [
            (OutputMode::Shared, "shared"),
            (OutputMode::Direct, "direct"),
        ] {
            assert_eq!(serde_json::to_value(mode).unwrap(), json!(word));
        }
        let mut problem = OutputProblem {
            began_at_ms: 1,
            detail: "no device is there".to_owned(),
            reason: None,
            source: None,
        };
        let plain = json!({ "beganAtMs": 1, "detail": "no device is there" });
        assert_eq!(serde_json::to_value(&problem).unwrap(), plain);
        assert_eq!(
            serde_json::from_value::<OutputProblem>(plain).unwrap(),
            problem
        );
        problem.source = Some("Evening Radio".to_owned());
        for (reason, word) in [
            (OutputProblemReason::Lost, "lost"),
            (OutputProblemReason::TakenOver, "taken_over"),
            (OutputProblemReason::Unreachable, "unreachable"),
        ] {
            problem.reason = Some(reason);
            let wire = json!({
                "beganAtMs": 1,
                "detail": "no device is there",
                "reason": word,
                "source": "Evening Radio",
            });
            assert_eq!(serde_json::to_value(&problem).unwrap(), wire);
            assert_eq!(
                serde_json::from_value::<OutputProblem>(wire).unwrap(),
                problem
            );
        }
    }

    #[test]
    fn a_source_is_tagged_and_a_context_names_what_it_refers_to_as_ref() {
        let params = PlaybackPlayParams {
            player_id: None,
            command_id: (Id::from_bytes([0xc0; 16])).into(),
            source: PlaySource::Release {
                release_id: Id::from_bytes([0x7e; 16]).into(),
            },
            start: Some(2),
            context: Some(PlayContext::Artist {
                artist_id: Id::from_bytes([0x5e; 16]).into(),
            }),
            shuffle: None,
        };
        let wire = json!({
            "commandId": "command_c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0",
            "source": {
                "type": "release",
                "releaseId": "release_7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e7e",
            },
            "start": 2,
            "context": { "type": "artist", "artistId": "artist_5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e" },
        });
        assert_eq!(serde_json::to_value(&params).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<PlaybackPlayParams>(wire).unwrap(),
            params
        );
    }

    #[test]
    fn a_playback_command_returns_its_receipt_and_where_the_player_is() {
        let changed = PlaybackChanged {
            receipt: Receipt::done((Id::from_bytes([0xc1; 16])).into(), None),
            queue_revision: 4,
            entry_id: None,
        };
        assert_eq!(
            serde_json::to_value(changed).unwrap(),
            json!({
                "commandId": "command_c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1",
                "status": "done",
                "queueRevision": 4,
            })
        );
    }

    #[test]
    fn media_target_params_refuse_unknown_fields_and_its_result_reads_them() {
        let player = PlayerId::from(Id::from_bytes([0xd3; 16]));
        let sent = json!({ "playerId": player, "futureField": true });
        let err = serde_json::from_value::<SetMediaTargetParams>(sent.clone()).unwrap_err();
        assert!(err.to_string().contains("futureField"), "{err}");
        let read = serde_json::from_value::<MediaTarget>(sent).unwrap();
        assert_eq!(read.player_id, Some(player));
    }

    #[test]
    fn load_tracks_params_rejects_unknown_fields() {
        let track_id = TrackId::from(Id::from_bytes([0xd1; 16]));
        let command_id = CommandId::from(Id::from_bytes([0xd2; 16]));
        let fp = "00".repeat(32);
        let err = serde_json::from_value::<PlayerLoadTracksParams>(json!({
            "commandId": command_id,
            "trackIds": [track_id],
            "context": { "type": "manual" },
            "action": { "type": "play" },
            "commandFingerprint": fp,
            "unexpectedField": true,
        }))
        .unwrap_err();
        assert!(err.to_string().contains("unexpectedField"), "{err}");

        let action_err = serde_json::from_value::<PlayerLoadTracksParams>(json!({
            "commandId": command_id,
            "trackIds": [track_id],
            "context": { "type": "manual" },
            "action": { "type": "play", "bogusActionFlag": true },
            "commandFingerprint": fp,
        }))
        .unwrap_err();
        assert!(
            action_err.to_string().contains("bogusActionFlag"),
            "{action_err}"
        );

        let query_err = serde_json::from_value::<PlaySource>(json!({
            "type": "query",
            "collection": "tracks",
            "filters": { "version": 1, "where": { "type": "no_record" } },
        }))
        .unwrap_err();
        assert!(query_err.to_string().contains("filters"), "{query_err}");

        // `PlayContext` remains tolerant when decoded directly (responses), while
        // request params (`PlaybackPlayParams`, `QueueAddParams`, `PlayerLoadTracksParams`)
        // strictly reject unknown fields on `PlayContext`.
        let release_id = ReleaseId::from(Id::from_bytes([0xd3; 16]));
        assert!(
            serde_json::from_value::<PlayContext>(json!({
                "type": "album",
                "releaseId": release_id,
                "futureHint": "v17",
            }))
            .is_ok()
        );
        assert!(
            serde_json::from_value::<PlayContext>(json!({
                "type": "query",
                "futureHint": "v17",
            }))
            .is_ok()
        );

        let ctx_err = serde_json::from_value::<PlaybackPlayParams>(json!({
            "commandId": command_id,
            "source": { "type": "release", "releaseId": release_id },
            "context": {
                "type": "album",
                "releaseId": release_id,
                "unexpectedContextFlag": true,
            },
        }))
        .unwrap_err();
        assert!(
            ctx_err.to_string().contains("unexpectedContextFlag"),
            "{ctx_err}"
        );

        let unit_ctx_err = serde_json::from_value::<PlayerLoadTracksParams>(json!({
            "commandId": command_id,
            "trackIds": [track_id],
            "context": { "type": "query", "bogus": true },
            "action": { "type": "play" },
            "commandFingerprint": fp,
        }))
        .unwrap_err();
        assert!(unit_ctx_err.to_string().contains("bogus"), "{unit_ctx_err}");

        let place_err = serde_json::from_value::<QueueAddParams>(json!({
            "commandId": command_id,
            "source": { "type": "release", "releaseId": release_id },
            "place": { "type": "next", "bogus": true },
        }))
        .unwrap_err();
        assert!(place_err.to_string().contains("bogus"), "{place_err}");

        let play_err = serde_json::from_value::<PlaybackPlayParams>(json!({
            "commandId": command_id,
            "source": { "type": "release", "releaseId": release_id },
            "shufle": true,
        }))
        .unwrap_err();
        assert!(play_err.to_string().contains("shufle"), "{play_err}");

        let add_err = serde_json::from_value::<QueueAddParams>(json!({
            "commandId": command_id,
            "source": { "type": "release", "releaseId": release_id },
            "place": { "type": "next" },
            "context": { "type": "manual", "extraCtx": 1 },
        }))
        .unwrap_err();
        assert!(add_err.to_string().contains("extraCtx"), "{add_err}");
    }
}
