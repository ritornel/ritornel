//! What `history_observation` and `history_observation_raw` hold, shared by
//! the history store and by the import of an older library: the record's
//! version, a scrobble's record, the raw-reply codec, and the token a reader
//! of derived history takes. See "Observation records" in docs/internals/history.md.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use ritornel_contract::{HardwareKind, Id, Platform, PlayedVia};

use crate::{Error, cold};

/// Deterministic 16-byte `history_observation.public_uuid` derived from the
/// observation's immutable `(endpoint_uuid, external_key)` identity.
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

/// The `record_version` of non-listen observation records and migrated history rows.
pub const RECORD_VERSION: i64 = 1;

/// The `record_version` of live `'listen'` observations written with capture-only
/// `deviceKind` and `via` distinctions.
pub const CAPTURE_RECORD_VERSION: i64 = 2;

/// What a correction's record says: why an exclusion was made, if it says.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CorrectionRecord {
    #[serde(default)]
    pub reason: Option<String>,
}

/// What a history service said of one play, as the `record` of an `import`
/// observation. The reply it came in is kept apart, in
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
    /// The identifiers the service attached, which support a match and never
    /// make one alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist_mbid: Option<String>,
    /// See `artist_mbid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_mbid: Option<String>,
    /// See `artist_mbid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_mbid: Option<String>,
}

/// The version of a listen record's shape.
pub const LISTEN_RECORD_VERSION: u32 = 1;

/// One finished listen, as the playing server sends it to the hub: every
/// field `observation_outbox` holds, with public IDs. It is stored verbatim as
/// the observation's payload. See "Recording a listen" in
/// docs/internals/playback.md.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListenRecord {
    /// [`LISTEN_RECORD_VERSION`].
    pub v: u32,
    /// The listen's ID, a UUIDv7: its source key at the playing server's
    /// endpoint.
    pub listen_id: Id,
    /// The listener set on the player.
    pub listener: Id,
    /// The client session that queued the track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_session: Option<Id>,
    /// The server whose player made the sound.
    pub played_on_server: Id,
    /// The player that made it, where it is not that server's own, whose ID
    /// is the server's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player: Option<Id>,
    /// The track appearance that was queued: a hint for display.
    pub appearance: Id,
    /// The asset that played.
    pub asset: Id,
    /// The kind of copy that played.
    pub copy_kind: String,
    /// The hardware the sound came out of, where the player says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_kind: Option<CaptureHardwareKind>,
    /// How that hardware played it, where the player says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<CapturePlayedVia>,
    /// The source item of the master behind the copy.
    pub source_item: Id,
    /// Which of its revisions was heard.
    pub source_revision: i64,
    /// The playing server's wall clock at the first frame heard.
    pub started_at_ms: i64,
    /// The playing server's zone then, by its IANA name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
    /// The playing server's monotonic clock then.
    pub started_mono_ms: i64,
    /// The playing server's boot then.
    pub boot: Id,
    /// Why it began.
    pub start_reason: String,
    /// The previous listen after a restart or a move between players.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<Id>,
    /// Where in the track it began.
    pub start_position_ms: i64,
    /// The track's length.
    pub track_duration_ms: i64,
    /// Audio actually rendered.
    pub ms_played: i64,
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
    /// What it was queued from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_ref: Option<Id>,
    /// Whether it was played in a shuffled order.
    pub shuffle: bool,
    /// The output it played through, as the player names it, where it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_name: Option<String>,
    /// The operating system of the device that played it, where it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
}

impl ListenRecord {
    /// The player that made the sound.
    pub fn played_by(&self) -> Id {
        self.player.unwrap_or(self.played_on_server)
    }
}

/// What a play log's line says, as its observation's record keeps it: the
/// line as it was read, and what was read from it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineRecord {
    pub log: String,
    pub generation: i64,
    pub offset: i64,
    pub line: String,
    pub order: i64,
    /// When the play ended, as the device wrote it, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_length_ms: Option<i64>,
    pub path: String,
    /// A line held before, whose time cannot tell a copy from a second play.
    pub possible_repeat: bool,
}

/// What a counter play's observation record says of when it was.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CounterRecord {
    pub read_id: i64,
    pub snapshot_id: i64,
    pub object_key: String,
    pub play_ordinal: i64,
    pub not_before_ms: i64,
    pub not_after_ms: i64,
}

/// `raw` as `history_observation_raw.raw_zstd` keeps it. More than
/// [`MAX_RAW_BYTES`], which [`unpack_raw`] would refuse, is refused.
pub fn pack_raw(raw: &[u8]) -> Result<Vec<u8>, Error> {
    cold::encode(raw).map_err(Error::Io)
}

/// The most a raw reply unpacks to: far more than any service's reply of
/// one play, and little enough that a damaged one cannot exhaust memory.
pub const MAX_RAW_BYTES: u64 = cold::MAX_BYTES as u64;

/// What [`pack_raw`] packed. Nothing packed, or more than [`MAX_RAW_BYTES`]
/// unpacked, is refused.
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
        let huge = vec![b'a'; usize::try_from(MAX_RAW_BYTES).unwrap() + 1];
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
