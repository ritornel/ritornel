//! What `history_observation` and `history_observation_raw` hold, shared by
//! the history store and the playing server's outbox: the record's version,
//! each kind's record, the raw-reply codec, and the token a reader of derived
//! history takes. See "Observation records" in docs/internals/history.md.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use ritornel_contract::{
    ArtistId, AudioAssetId, BootId, HardwareKind, Id, ListenerId, ObservationId, Platform,
    PlayedVia, PlayerId, RecordingId, ReleaseId, ServerId, SessionId, SourceItemId, TrackId,
};

use crate::{Error, cold};

/// Deterministic 16-byte `history_observation.public_uuid` of an imported or
/// device observation, derived from its immutable `(endpoint_uuid,
/// external_key)` identity. An observation Ritornel mints itself, a capture
/// or an adjustment, keeps its own UUID, its `external_key`, as its
/// `public_uuid` instead.
pub fn observation_uuid(endpoint_uuid: [u8; 16], external_key: &[u8]) -> [u8; 16] {
    let mut hash = Sha256::new();
    hash.update(b"ritornel:observation\0");
    hash.update(endpoint_uuid);
    hash.update(external_key);
    let digest = hash.finalize();
    let mut uuid = [0_u8; 16];
    for (dst, src) in uuid.iter_mut().zip(digest.iter()) {
        *dst = *src;
    }
    uuid
}

/// A word of what a listen or a stream played on, as kept: one a newer
/// server kept that this one does not know reads as `other`, never refused,
/// though the wire refuses it.
pub fn stored_word<'de, D, W>(deserializer: D) -> Result<Option<W>, D::Error>
where
    D: serde::Deserializer<'de>,
    W: for<'a> From<&'a str>,
{
    Ok(Option::<String>::deserialize(deserializer)?.map(|word| W::from(&word)))
}

macro_rules! capture_words {
    ($(#[$meta:meta])* $name:ident => $wire:ty {
        $($(#[$variant_meta:meta])* $variant:ident => $word:literal,)*
        @extra
        $($(#[$extra_meta:meta])* $extra:ident => $extra_word:literal,)*
    }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($(#[$variant_meta])* $variant,)*
            $($(#[$extra_meta])* $extra,)*
        }

        impl $name {
            /// Every schema-valid word, in order.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)* $(Self::$extra,)*];

            /// The word, as stored in `observation_outbox` and emitted on the internal JSON record.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $word,)*
                    $(Self::$extra => $extra_word,)*
                }
            }

            /// Strictly parses a stored word, returning `None` if unrecognized.
            #[must_use]
            pub fn parse(word: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|known| known.as_str() == word)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                String::deserialize(deserializer)
                    .map(|word| Self::parse(&word).unwrap_or(Self::Other))
            }
        }

        impl From<$wire> for $name {
            fn from(value: $wire) -> Self {
                match value {
                    $(<$wire>::$variant => Self::$variant,)*
                }
            }
        }
    };
}

// A word added to either, or to `Platform`, raises `LISTEN_RECORD_VERSION`.
capture_words! {
    /// Hardware kind recorded on a staged listen and its durable history observation.
    CaptureHardwareKind => HardwareKind {
        /// A computer.
        Computer => "computer",
        /// A phone.
        Phone => "phone",
        /// A tablet.
        Tablet => "tablet",
        /// A watch.
        Watch => "watch",
        /// A speaker, a smart display or an AV receiver.
        Speaker => "speaker",
        /// A television.
        Tv => "tv",
        /// A car.
        Car => "car",
        /// A games console.
        Console => "console",
        /// Speakers played together as one.
        Group => "group",
        /// Another kind.
        Other => "other",
        @extra
        /// Headphones or earphones.
        Headphones => "headphones",
    }
}

capture_words! {
    /// Play route recorded on a staged listen and its durable history observation.
    CapturePlayedVia => PlayedVia {
        /// An app of its own.
        App => "app",
        /// A web player.
        Web => "web",
        /// Google Cast.
        Cast => "cast",
        /// A Spotify Connect receiver.
        Connect => "connect",
        /// AirPlay.
        Airplay => "airplay",
        /// UPnP AV.
        Upnp => "upnp",
        /// Another way.
        Other => "other",
        @extra
        /// Local system audio output.
        Local => "local",
        /// USB audio output.
        Usb => "usb",
        /// Bluetooth audio output.
        Bluetooth => "bluetooth",
        /// Apple CarPlay.
        Carplay => "carplay",
    }
}

/// The `record_version` of every observation record but a capture's, whose
/// row keeps its record's own version, [`ListenRecord::record_version`].
pub const RECORD_VERSION: i64 = 1;

/// What an adjustment's record says: why an exclusion was made, if it says.
/// It reads what [`AdjustmentRecord`] writes.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CorrectionRecord {
    #[serde(default)]
    pub reason: Option<String>,
}

/// An adjustment's record as it is written, by its `type`. What it does not
/// say is left out rather than written as `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AdjustmentRecord {
    /// Sets an observation aside.
    Exclude {
        /// Why, where the code that made it says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// What the person who made it wrote.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Undoes another adjustment.
    Revoke {
        /// The adjustment undone.
        target_observation_id: ObservationId,
        /// See `Exclude::note`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Says which recording, or which track of it, plays were of.
    SetRecording {
        /// The recording, or none to unbind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recording_id: Option<RecordingId>,
        /// The track, where one is named.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        track_id: Option<TrackId>,
        /// See `Exclude::note`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

/// What a history service said of one play, as the `record` of a
/// `scrobble_import` observation. The reply it came in is kept apart, in
/// `history_observation_raw`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScrobbleRecord {
    /// When the service dates the play, in Unix milliseconds.
    pub played_at_ms: i64,
    /// The artist, as the service spells it.
    pub artist: String,
    /// The album, as the service spells it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// The title, as the service spells it.
    pub title: String,
    /// The MusicBrainz IDs the service attached, kept as it sent them:
    /// Last.fm's own claim, never checked, which supports a match and never
    /// makes one alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_artist_id: Option<String>,
    /// See `mb_artist_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_release_id: Option<String>,
    /// See `mb_artist_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mb_recording_id: Option<String>,
}

/// The version of a listen record's shape. A hub reads a word it does not
/// know, in [`CaptureHardwareKind`], [`CapturePlayedVia`] or [`Platform`], as
/// `other`, and stores the record as it read it, so the word would be lost
/// for good: a new word in any of them raises this version, which an older
/// hub refuses until it is updated. The test `capture_context_words` pins
/// the words of each version.
pub const LISTEN_RECORD_VERSION: u32 = 1;

/// What a listen was queued from, as the entity its context kind names:
///
/// | `contextKind` | entity  | `contextId` prefix |
/// |---------------|---------|--------------------|
/// | `album`       | release | `release_`         |
/// | `artist`      | artist  | `artist_`          |
///
/// `manual`, `playlist`, `query` and `agent` name nothing, so a listen of
/// one carries no `contextId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextId {
    /// The release an `album` context plays.
    Release(ReleaseId),
    /// The artist an `artist` context plays.
    Artist(ArtistId),
}

impl ContextId {
    /// What a context of `kind` names by `id`, or `None` when that kind
    /// names nothing.
    #[must_use]
    pub fn named(kind: &str, id: Id) -> Option<Self> {
        match kind {
            "album" => Some(Self::Release(id.into())),
            "artist" => Some(Self::Artist(id.into())),
            _ => None,
        }
    }

    /// The context kind that names this entity.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::Release(_) => "album",
            Self::Artist(_) => "artist",
        }
    }

    /// The entity's ID, as it is stored.
    #[must_use]
    pub fn id(self) -> Id {
        match self {
            Self::Release(id) => id.into(),
            Self::Artist(id) => id.into(),
        }
    }
}

impl Serialize for ContextId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Release(id) => id.serialize(serializer),
            Self::Artist(id) => id.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ContextId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if let Ok(id) = text.parse() {
            return Ok(Self::Release(id));
        }
        text.parse()
            .map(Self::Artist)
            .map_err(|_| serde::de::Error::custom("a context ID names a release or an artist"))
    }
}

/// One finished listen, as the playing server sends it to the hub: every
/// field `observation_outbox` holds, with prefixed IDs. It is stored verbatim
/// as the capture's record. See "Recording a listen" in
/// docs/internals/playback.md.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenRecord {
    /// [`LISTEN_RECORD_VERSION`].
    pub record_version: u32,
    /// The capture's own ID, minted by the playing server as a UUIDv7: its
    /// external key at that server's endpoint.
    pub observation_id: ObservationId,
    /// The listener set on the player.
    pub listener_id: ListenerId,
    /// The client session that queued the track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_session_id: Option<SessionId>,
    /// The server whose player made the sound.
    pub played_on_server_id: ServerId,
    /// The player that made it, where it is not that server's own, whose ID
    /// is the server's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_id: Option<PlayerId>,
    /// The track that was queued: a hint for display.
    pub track_id: TrackId,
    /// The audio asset that played.
    pub audio_asset_id: AudioAssetId,
    /// The kind of copy that played.
    pub copy_kind: String,
    /// The hardware the sound came out of, where the player says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_kind: Option<CaptureHardwareKind>,
    /// How that hardware played it, where the player says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<CapturePlayedVia>,
    /// The source item of the master behind the copy.
    pub source_item_id: SourceItemId,
    /// Which of its revisions was heard.
    pub source_revision_number: i64,
    /// The playing server's wall clock at the first frame heard.
    pub started_at_ms: i64,
    /// The playing server's zone then, by its IANA name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone_name: Option<String>,
    /// The playing server's monotonic clock then.
    pub started_mono_ms: i64,
    /// The playing server's boot then.
    pub boot_id: BootId,
    /// Why it began.
    pub start_reason: String,
    /// The previous capture after a restart or a move between players.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues_observation_id: Option<ObservationId>,
    /// Where in the track it began.
    pub start_position_ms: i64,
    /// The track's length.
    pub track_duration_ms: i64,
    /// Audio actually rendered.
    pub played_ms: i64,
    /// The ranges of the track that were heard, merged.
    pub heard_ranges: Vec<[i64; 2]>,
    /// Whether neighbouring ranges were joined to keep them under the cap.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub heard_ranges_approximate: bool,
    /// The furthest point reached.
    pub max_position_ms: i64,
    /// Seeks made.
    pub seek_count: i64,
    /// Pauses made.
    pub pause_count: i64,
    /// Where in the track it ended.
    pub end_position_ms: i64,
    /// Why it ended.
    pub end_reason: String,
    /// The playing server's wall clock at the end.
    pub ended_at_ms: i64,
    /// Its monotonic clock then, in the same boot as at the start. Left out
    /// only by a listen staged before the clock was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_mono_ms: Option<i64>,
    /// The pause for a handoff whose release had not arrived at shutdown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_mono_ms: Option<i64>,
    /// Why the track was queued.
    pub context_kind: String,
    /// What it was queued from, of the entity [`ContextId`] says
    /// `context_kind` names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_id: Option<ContextId>,
    /// Whether it was played in a shuffled order.
    pub shuffle: bool,
    /// The output it played through, as the player names it, where it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_name: Option<String>,
    /// The operating system of the device that played it, where it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "stored_word")]
    pub platform: Option<Platform>,
}

impl ListenRecord {
    /// The player that made the sound.
    pub fn played_by(&self) -> Id {
        self.player_id
            .map_or_else(|| self.played_on_server_id.into(), Id::from)
    }

    /// Whether its `context_id`, if any, is of the entity its
    /// `context_kind` names, as [`ContextId`] lists them. A record that is
    /// not is malformed, whoever sends it.
    pub fn context_is_named(&self) -> bool {
        self.context_id
            .is_none_or(|id| id.kind() == self.context_kind)
    }
}

/// What a play log's line says, as its observation's record keeps it: the
/// line as it was read, and what was read from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineRecord {
    pub log_name: String,
    pub generation: i64,
    pub byte_offset: i64,
    pub line: String,
    pub order: i64,
    /// When the play ended, as the device's wall clock wrote it, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_ended_at_s: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_duration_ms: Option<i64>,
    pub path: String,
    /// A line held before, whose time cannot tell a copy from a second play.
    pub possible_repeat: bool,
}

/// What a counter play's observation record says: the read and snapshot it
/// came from, which play of the object's count it is, what the counters said,
/// and when it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CounterRecord {
    pub device_read_id: i64,
    pub device_counter_snapshot_id: i64,
    pub object_key: String,
    pub play_ordinal: i64,
    /// The object's play count the read reported.
    pub play_count: i64,
    /// The object's rating as the device keeps it, which the read reported.
    pub raw_device_rating: i64,
    pub not_before_at_ms: i64,
    pub not_after_at_ms: i64,
}

/// `raw` as `history_observation_raw.raw_zstd` keeps it. More than
/// [`unpack_raw`] would unpack is refused.
pub fn pack_raw(raw: &[u8]) -> Result<Vec<u8>, Error> {
    cold::encode(raw).map_err(Error::Io)
}

/// What [`pack_raw`] packed. Nothing packed is refused, and so is more
/// than a raw reply may unpack to: far more than any service's reply of one
/// play, and little enough that a damaged one cannot exhaust memory.
pub fn unpack_raw(packed: &[u8]) -> Result<Vec<u8>, Error> {
    cold::decode(packed).map_err(Error::Io)
}

/// Proof that derived history, in the snapshot it was taken in, is whole:
/// no rebuild of it is under way. A reader that decides from plays takes one
/// in the same snapshot first, and so refuses, rather than decide from a
/// rebuild half done.
#[derive(Debug)]
pub struct HistorySnapshotToken(());

impl HistorySnapshotToken {
    /// The token, or [`Error::HistoryRebuilding`] while a rebuild is under
    /// way.
    pub fn take(connection: &Connection) -> Result<Self, Error> {
        let pending: bool = connection.query_row(
            "SELECT history_rebuild_pending FROM library_meta WHERE id = 1",
            [],
            crate::sql_row::scalar,
        )?;
        if pending {
            return Err(Error::HistoryRebuilding);
        }
        Ok(Self(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::{Value, json};

    // These records are persisted as JSON values. Object key order is incidental.
    fn assert_stored_record<T>(expected: &T, golden: Value)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        assert_eq!(serde_json::to_value(expected).unwrap(), golden);
        assert_eq!(
            &serde_json::from_value::<T>(golden.clone()).unwrap(),
            expected
        );
        let mut future = golden;
        future["futureField"] = json!(123);
        assert_eq!(&serde_json::from_value::<T>(future).unwrap(), expected);
    }

    #[test]
    fn listen_record_shape() {
        let id = |byte| Id::from_bytes([byte; 16]);
        let mut listen = ListenRecord {
            record_version: LISTEN_RECORD_VERSION,
            observation_id: id(1).into(),
            listener_id: id(2).into(),
            actor_session_id: None,
            played_on_server_id: id(3).into(),
            player_id: None,
            track_id: id(4).into(),
            audio_asset_id: id(5).into(),
            copy_kind: "master".into(),
            hardware_kind: None,
            via: None,
            source_item_id: id(6).into(),
            source_revision_number: 3,
            started_at_ms: 2000,
            zone_name: None,
            started_mono_ms: 100,
            boot_id: id(7).into(),
            start_reason: "queued".into(),
            continues_observation_id: None,
            start_position_ms: 20,
            track_duration_ms: 1000,
            played_ms: 250,
            heard_ranges: vec![[20, 220], [500, 550]],
            heard_ranges_approximate: false,
            max_position_ms: 550,
            seek_count: 1,
            pause_count: 2,
            end_position_ms: 550,
            end_reason: "stopped".into(),
            ended_at_ms: 2400,
            ended_mono_ms: None,
            handoff_mono_ms: None,
            context_kind: "manual".into(),
            context_id: None,
            shuffle: true,
            output_name: None,
            platform: None,
        };
        let mut golden = json!({
            "recordVersion": 1,
            "observationId": "observation_01010101010101010101010101010101",
            "listenerId": "listener_02020202020202020202020202020202",
            "playedOnServerId": "server_03030303030303030303030303030303",
            "trackId": "track_04040404040404040404040404040404",
            "audioAssetId": "audioasset_05050505050505050505050505050505",
            "copyKind": "master",
            "sourceItemId": "sourceitem_06060606060606060606060606060606",
            "sourceRevisionNumber": 3, "startedAtMs": 2000, "startedMonoMs": 100,
            "bootId": "boot_07070707070707070707070707070707",
            "startReason": "queued", "startPositionMs": 20, "trackDurationMs": 1000,
            "playedMs": 250, "heardRanges": [[20, 220], [500, 550]], "maxPositionMs": 550,
            "seekCount": 1, "pauseCount": 2, "endPositionMs": 550, "endReason": "stopped",
            "endedAtMs": 2400, "contextKind": "manual", "shuffle": true
        });
        assert_stored_record(&listen, golden.clone());
        assert!(listen.context_is_named());

        listen.actor_session_id = Some(id(8).into());
        listen.player_id = Some(id(9).into());
        listen.hardware_kind = Some(CaptureHardwareKind::Headphones);
        listen.via = Some(CapturePlayedVia::Bluetooth);
        listen.zone_name = Some("UTC".into());
        listen.continues_observation_id = Some(id(10).into());
        listen.heard_ranges_approximate = true;
        listen.ended_mono_ms = Some(500);
        listen.handoff_mono_ms = Some(480);
        listen.context_kind = "album".into();
        listen.context_id = ContextId::named("album", id(11));
        listen.output_name = Some("Desk".into());
        listen.platform = Some(Platform::Linux);
        let context = json!({
            "actorSessionId": "session_08080808080808080808080808080808",
            "playerId": "player_09090909090909090909090909090909",
            "hardwareKind": "headphones", "via": "bluetooth", "zoneName": "UTC",
            "continuesObservationId": "observation_0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a",
            "heardRangesApproximate": true, "endedMonoMs": 500, "handoffMonoMs": 480,
            "contextKind": "album",
            "contextId": "release_0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
            "outputName": "Desk", "platform": "linux"
        });
        golden
            .as_object_mut()
            .unwrap()
            .extend(context.as_object().unwrap().clone());
        assert_stored_record(&listen, golden.clone());
        assert!(listen.context_is_named());
        // A platform a newer server kept reads as `other`.
        golden["platform"] = json!("future");
        listen.platform = Some(Platform::Other);
        assert_eq!(
            serde_json::from_value::<ListenRecord>(golden.clone()).unwrap(),
            listen
        );
        // An ID of another kind than its field's does not read.
        golden["trackId"] = json!("recording_04040404040404040404040404040404");
        assert!(serde_json::from_value::<ListenRecord>(golden.clone()).is_err());
        golden["trackId"] = json!("04040404-0404-0404-0404-040404040404");
        assert!(serde_json::from_value::<ListenRecord>(golden).is_err());
    }

    #[test]
    fn context_id_is_of_the_entity_its_kind_names() {
        let id = Id::from_bytes([0x0b; 16]);
        assert_eq!(
            ContextId::named("album", id),
            Some(ContextId::Release(id.into()))
        );
        assert_eq!(
            ContextId::named("artist", id),
            Some(ContextId::Artist(id.into()))
        );
        for kind in ["manual", "playlist", "query", "agent"] {
            assert_eq!(ContextId::named(kind, id), None, "{kind}");
        }
        let artist = json!("artist_0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
        let read: ContextId = serde_json::from_value(artist.clone()).unwrap();
        assert_eq!(
            (read, serde_json::to_value(read).unwrap()),
            (ContextId::Artist(id.into()), artist)
        );
        // Only a release or an artist is a context.
        for other in [
            "track_0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b",
            "0b0b0b0b-0b0b-0b0b-0b0b-0b0b0b0b0b0b",
        ] {
            assert!(
                serde_json::from_value::<ContextId>(json!(other)).is_err(),
                "{other}"
            );
        }
    }

    #[test]
    fn context_id_of_another_kind_is_not_named() {
        let id = Id::from_bytes([0x0b; 16]);
        let named = |kind: &str, context_id| {
            let golden = json!({
                "recordVersion": 1,
                "observationId": "observation_01010101010101010101010101010101",
                "listenerId": "listener_02020202020202020202020202020202",
                "playedOnServerId": "server_03030303030303030303030303030303",
                "trackId": "track_04040404040404040404040404040404",
                "audioAssetId": "audioasset_05050505050505050505050505050505",
                "copyKind": "master",
                "sourceItemId": "sourceitem_06060606060606060606060606060606",
                "sourceRevisionNumber": 3, "startedAtMs": 2000, "startedMonoMs": 100,
                "bootId": "boot_07070707070707070707070707070707",
                "startReason": "queued", "startPositionMs": 0, "trackDurationMs": 1000,
                "playedMs": 250, "heardRanges": [], "maxPositionMs": 0, "seekCount": 0,
                "pauseCount": 0, "endPositionMs": 0, "endReason": "stopped",
                "endedAtMs": 2400, "contextKind": kind, "shuffle": false,
                "contextId": context_id,
            });
            serde_json::from_value::<ListenRecord>(golden)
                .unwrap()
                .context_is_named()
        };
        let release = ContextId::Release(id.into());
        let artist = ContextId::Artist(id.into());
        assert!(named("album", release));
        assert!(named("artist", artist));
        assert!(!named("album", artist));
        assert!(!named("artist", release));
        for kind in ["manual", "playlist", "query", "agent", "later"] {
            assert!(!named(kind, release), "{kind}");
        }
    }

    #[test]
    fn capture_context_words() {
        fn assert_words<T>(variants: &[T], words: Value)
        where
            T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
        {
            assert_eq!(serde_json::to_value(variants).unwrap(), words);
            assert_eq!(serde_json::from_value::<Vec<T>>(words).unwrap(), variants);
        }

        // An older hub keeps a capture or platform word it does not know as
        // `other`, so the words are pinned to the listen record's version: a
        // new word raises `LISTEN_RECORD_VERSION` and is pinned under it.
        let (hardware, via, platform) = match LISTEN_RECORD_VERSION {
            1 => (
                json!([
                    "computer",
                    "phone",
                    "tablet",
                    "watch",
                    "speaker",
                    "tv",
                    "car",
                    "console",
                    "group",
                    "other",
                    "headphones"
                ]),
                json!([
                    "app",
                    "web",
                    "cast",
                    "connect",
                    "airplay",
                    "upnp",
                    "other",
                    "local",
                    "usb",
                    "bluetooth",
                    "carplay"
                ]),
                json!(["ios", "android", "mac", "windows", "linux", "other"]),
            ),
            v => panic!("pin the capture words of listen record version {v}"),
        };
        assert_words(CaptureHardwareKind::ALL, hardware);
        assert_words(CapturePlayedVia::ALL, via);
        assert_words(Platform::ALL, platform);
    }

    #[test]
    fn scrobble_record_shape() {
        let mut scrobble = ScrobbleRecord {
            played_at_ms: 2000,
            artist: "Field Notes".into(),
            album: None,
            title: "First Light".into(),
            mb_artist_id: None,
            mb_release_id: None,
            mb_recording_id: None,
        };
        assert_stored_record(
            &scrobble,
            json!({
                "playedAtMs": 2000, "artist": "Field Notes", "title": "First Light"
            }),
        );

        scrobble.album = Some("Daybreak".into());
        scrobble.mb_artist_id = Some("artist-id".into());
        scrobble.mb_release_id = Some("release-id".into());
        scrobble.mb_recording_id = Some("recording-id".into());
        assert_stored_record(
            &scrobble,
            json!({
                "playedAtMs": 2000, "artist": "Field Notes", "album": "Daybreak",
                "title": "First Light", "mbArtistId": "artist-id",
                "mbReleaseId": "release-id", "mbRecordingId": "recording-id"
            }),
        );
    }

    #[test]
    fn stream_record_shape() {
        use ritornel_contract::SpotifyStream;
        let mut stream = SpotifyStream {
            ended_at_ms: 1_700_000_000_000,
            played_ms: 180_000,
            track_uri: "spotify:track:0000000000000000000001".into(),
            title: "First Light".into(),
            artist: "Field Notes".into(),
            album: None,
            reason_start: None,
            reason_end: None,
            shuffle: None,
            skipped: None,
            offline: None,
            offline_timestamp: None,
            incognito: None,
            platform: None,
            hardware_kind: None,
            via: None,
        };
        let bare = json!({
            "endedAtMs": 1_700_000_000_000_i64, "playedMs": 180_000,
            "trackUri": "spotify:track:0000000000000000000001",
            "title": "First Light", "artist": "Field Notes"
        });
        assert_eq!(serde_json::to_value(&stream).unwrap(), bare);
        stream.album = Some("Daybreak".into());
        stream.reason_start = Some("clickrow".into());
        stream.reason_end = Some("trackdone".into());
        stream.shuffle = Some(false);
        stream.skipped = Some(false);
        stream.offline = Some(true);
        stream.offline_timestamp = Some(1_699_999_000);
        stream.incognito = Some(false);
        stream.platform = Some(Platform::Ios);
        stream.hardware_kind = Some(HardwareKind::Phone);
        stream.via = Some(PlayedVia::App);
        assert_eq!(
            serde_json::to_value(&stream).unwrap(),
            json!({
                "endedAtMs": 1_700_000_000_000_i64, "playedMs": 180_000,
                "trackUri": "spotify:track:0000000000000000000001",
                "title": "First Light", "artist": "Field Notes", "album": "Daybreak",
                "reasonStart": "clickrow", "reasonEnd": "trackdone", "shuffle": false,
                "skipped": false, "offline": true, "offlineTimestamp": 1_699_999_000,
                "incognito": false, "platform": "ios", "hardwareKind": "phone", "via": "app"
            })
        );
    }

    #[test]
    fn line_record_shape() {
        let mut line = LineRecord {
            log_name: "playback.log".into(),
            generation: 2,
            byte_offset: 40,
            line: "A;B".into(),
            order: 3,
            device_ended_at_s: None,
            position_ms: None,
            track_duration_ms: None,
            path: "/Music/a.flac".into(),
            possible_repeat: false,
        };
        assert_stored_record(
            &line,
            json!({
                "logName": "playback.log", "generation": 2, "byteOffset": 40, "line": "A;B",
                "order": 3, "path": "/Music/a.flac", "possibleRepeat": false
            }),
        );
        line.device_ended_at_s = Some(1_700_000_000);
        line.position_ms = Some(9000);
        line.track_duration_ms = Some(10_000);
        line.possible_repeat = true;
        assert_stored_record(
            &line,
            json!({
                "logName": "playback.log", "generation": 2, "byteOffset": 40, "line": "A;B",
                "order": 3, "deviceEndedAtS": 1_700_000_000_i64, "positionMs": 9000,
                "trackDurationMs": 10_000, "path": "/Music/a.flac", "possibleRepeat": true
            }),
        );
    }

    #[test]
    fn counter_record_shape() {
        let counter = CounterRecord {
            device_read_id: 4,
            device_counter_snapshot_id: 9,
            object_key: "Music/a.wma".into(),
            play_ordinal: 2,
            play_count: 3,
            raw_device_rating: 8,
            not_before_at_ms: 1000,
            not_after_at_ms: 2000,
        };
        assert_stored_record(
            &counter,
            json!({
                "deviceReadId": 4, "deviceCounterSnapshotId": 9, "objectKey": "Music/a.wma",
                "playOrdinal": 2, "playCount": 3, "rawDeviceRating": 8,
                "notBeforeAtMs": 1000, "notAfterAtMs": 2000
            }),
        );
    }

    #[test]
    fn adjustment_record_shape() {
        let id = |byte| Id::from_bytes([byte; 16]);
        let bare = [
            (
                AdjustmentRecord::Exclude {
                    reason: None,
                    note: None,
                },
                json!({ "type": "exclude" }),
            ),
            (
                AdjustmentRecord::Revoke {
                    target_observation_id: id(1).into(),
                    note: None,
                },
                json!({
                    "type": "revoke",
                    "targetObservationId": "observation_01010101010101010101010101010101"
                }),
            ),
            (
                AdjustmentRecord::SetRecording {
                    recording_id: None,
                    track_id: None,
                    note: None,
                },
                json!({ "type": "set_recording" }),
            ),
        ];
        for (record, golden) in bare {
            assert_stored_record(&record, golden);
        }
        let exclude = AdjustmentRecord::Exclude {
            reason: Some("shifted_read".into()),
            note: Some("a copy".into()),
        };
        let golden = json!({ "type": "exclude", "reason": "shifted_read", "note": "a copy" });
        assert_stored_record(&exclude, golden.clone());
        let read: CorrectionRecord = serde_json::from_value(golden).unwrap();
        assert_eq!(read.reason.as_deref(), Some("shifted_read"));
        assert_stored_record(
            &AdjustmentRecord::SetRecording {
                recording_id: Some(id(2).into()),
                track_id: Some(id(3).into()),
                note: Some("fixed".into()),
            },
            json!({
                "type": "set_recording",
                "recordingId": "recording_02020202020202020202020202020202",
                "trackId": "track_03030303030303030303030303030303",
                "note": "fixed"
            }),
        );
        // A bare UUID, or another entity's ID, does not read as a target.
        for target in [
            "01010101-0101-0101-0101-010101010101",
            "recording_01010101010101010101010101010101",
        ] {
            let record = json!({ "type": "revoke", "targetObservationId": target });
            assert!(
                serde_json::from_value::<AdjustmentRecord>(record).is_err(),
                "{target}"
            );
        }
    }

    #[test]
    fn raw_reply_round_trips_smaller() {
        let raw = br##"{"artist":{"#text":"A"},"name":"T"}"##.repeat(40);
        let packed = pack_raw(&raw).unwrap();
        assert!(packed.len() < raw.len());
        assert_eq!(unpack_raw(&packed).unwrap(), raw);
    }

    #[test]
    fn raw_reply_with_trailing_data_is_refused() {
        let mut packed = pack_raw(b"reply").unwrap();
        packed.push(0);
        assert!(matches!(unpack_raw(&packed), Err(Error::Io(e)) if
            e.kind() == std::io::ErrorKind::InvalidData));
    }

    #[test]
    fn raw_reply_too_large_or_empty_is_refused() {
        let huge = vec![b'a'; cold::MAX_BYTES + 1];
        assert!(pack_raw(&huge).is_err());
        let packed = zstd::bulk::compress(&huge, 3).unwrap();
        assert!(unpack_raw(&packed).is_err());
        assert!(unpack_raw(&[]).is_err());
    }

    #[test]
    fn capture_words_deserialize_unknown_to_other() {
        let hw: CaptureHardwareKind = serde_json::from_str(r#""vinyl_deck""#).unwrap();
        let via: CapturePlayedVia = serde_json::from_str(r#""carrier_pigeon""#).unwrap();
        assert_eq!(hw, CaptureHardwareKind::Other);
        assert_eq!(via, CapturePlayedVia::Other);
    }
}
