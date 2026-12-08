//! What `history_observation` and `history_observation_raw` hold, shared by
//! the history store and the playing server's outbox: the record's version,
//! each kind's record, the raw-reply codec, and the token a reader of derived
//! history takes. See "Observation records" in docs/internals/history.md.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use ritornel_contract::{HardwareKind, Id, Platform, PlayedVia};

use crate::{Error, cold};

/// Deterministic 16-byte `history_observation.public_uuid` of an imported or
/// device observation, derived from its immutable `(endpoint_uuid,
/// external_key)` identity. An observation Ritornel mints itself, a capture
/// or a correction, keeps its own UUID, its `external_key`, as its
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
/// row keeps its record's own version, [`ListenRecord::v`].
pub const RECORD_VERSION: i64 = 1;

/// What a correction's record says: why an exclusion was made, if it says.
/// It reads what [`AdjustmentRecord`] writes.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CorrectionRecord {
    #[serde(default)]
    pub reason: Option<String>,
}

/// A correction's record as it is written, by its `verb`. What it does not
/// say is left out rather than written as `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case")]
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
    /// Undoes another correction.
    Revoke {
        /// The correction undone, by its ID.
        target: Id,
        /// See `Exclude::note`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Says which recording, or which appearance of it, plays were of.
    SetRecording {
        /// The recording, or none to unbind.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recording: Option<Id>,
        /// The appearance, where one is named.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        appearance: Option<Id>,
        /// See `Exclude::note`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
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

/// The version of a listen record's shape. A hub reads a word it does not
/// know, in [`CaptureHardwareKind`], [`CapturePlayedVia`] or [`Platform`], as
/// `other`, and stores the record as it read it, so the word would be lost
/// for good: a new word in any of them raises this version, which an older
/// hub refuses until it is updated. The test `capture_context_words` pins
/// the words of each version.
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
    #[serde(deserialize_with = "stored_word")]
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

/// What a counter play's observation record says: the read and snapshot it
/// came from, which play of the object's count it is, what the counters said,
/// and when it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CounterRecord {
    pub read_id: i64,
    pub snapshot_id: i64,
    pub object_key: String,
    pub play_ordinal: i64,
    /// The object's play count the read reported.
    pub play_count: i64,
    /// The object's raw rating the read reported.
    pub rating: i64,
    pub not_before_ms: i64,
    pub not_after_ms: i64,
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
            v: LISTEN_RECORD_VERSION,
            listen_id: id(1),
            listener: id(2),
            actor_session: None,
            played_on_server: id(3),
            player: None,
            appearance: id(4),
            asset: id(5),
            copy_kind: "master".into(),
            device_kind: None,
            via: None,
            source_item: id(6),
            source_revision: 3,
            started_at_ms: 2000,
            zone: None,
            started_mono_ms: 100,
            boot: id(7),
            start_reason: "queued".into(),
            continues: None,
            start_position_ms: 20,
            track_duration_ms: 1000,
            ms_played: 250,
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
            context_kind: "album".into(),
            context_ref: None,
            shuffle: true,
            output_name: None,
            platform: None,
        };
        let mut golden = json!({
            "v": 1,
            "listenId": "01010101-0101-0101-0101-010101010101",
            "listener": "02020202-0202-0202-0202-020202020202",
            "playedOnServer": "03030303-0303-0303-0303-030303030303",
            "appearance": "04040404-0404-0404-0404-040404040404",
            "asset": "05050505-0505-0505-0505-050505050505",
            "copyKind": "master",
            "sourceItem": "06060606-0606-0606-0606-060606060606",
            "sourceRevision": 3, "startedAtMs": 2000, "startedMonoMs": 100,
            "boot": "07070707-0707-0707-0707-070707070707",
            "startReason": "queued", "startPositionMs": 20, "trackDurationMs": 1000,
            "msPlayed": 250, "heardRanges": [[20, 220], [500, 550]], "maxPositionMs": 550,
            "seekCount": 1, "pauseCount": 2, "endPositionMs": 550, "endReason": "stopped",
            "endedAtMs": 2400, "contextKind": "album", "shuffle": true
        });
        assert_stored_record(&listen, golden.clone());

        listen.actor_session = Some(id(8));
        listen.player = Some(id(9));
        listen.device_kind = Some(CaptureHardwareKind::Headphones);
        listen.via = Some(CapturePlayedVia::Bluetooth);
        listen.zone = Some("UTC".into());
        listen.continues = Some(id(10));
        listen.heard_ranges_approximate = true;
        listen.ended_mono_ms = Some(500);
        listen.handoff_mono_ms = Some(480);
        listen.context_ref = Some(id(11));
        listen.output_name = Some("Desk".into());
        listen.platform = Some(Platform::Linux);
        let context = json!({
            "actorSession": "08080808-0808-0808-0808-080808080808",
            "player": "09090909-0909-0909-0909-090909090909",
            "deviceKind": "headphones", "via": "bluetooth", "zone": "UTC",
            "continues": "0a0a0a0a-0a0a-0a0a-0a0a-0a0a0a0a0a0a", "heardRangesApproximate": true,
            "endedMonoMs": 500, "handoffMonoMs": 480,
            "contextRef": "0b0b0b0b-0b0b-0b0b-0b0b-0b0b0b0b0b0b",
            "outputName": "Desk", "platform": "linux"
        });
        golden
            .as_object_mut()
            .unwrap()
            .extend(context.as_object().unwrap().clone());
        assert_stored_record(&listen, golden.clone());
        // A platform a newer server kept reads as `other`.
        golden["platform"] = json!("future");
        listen.platform = Some(Platform::Other);
        assert_eq!(
            serde_json::from_value::<ListenRecord>(golden).unwrap(),
            listen
        );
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
            artist_mbid: None,
            album_mbid: None,
            track_mbid: None,
        };
        assert_stored_record(
            &scrobble,
            json!({
                "playedAtMs": 2000, "artist": "Field Notes", "title": "First Light"
            }),
        );

        scrobble.album = Some("Daybreak".into());
        scrobble.artist_mbid = Some("artist-id".into());
        scrobble.album_mbid = Some("album-id".into());
        scrobble.track_mbid = Some("track-id".into());
        assert_stored_record(
            &scrobble,
            json!({
                "playedAtMs": 2000, "artist": "Field Notes", "album": "Daybreak",
                "title": "First Light",
                "artistMbid": "artist-id", "albumMbid": "album-id", "trackMbid": "track-id"
            }),
        );
    }

    #[test]
    fn counter_record_shape() {
        let counter = CounterRecord {
            read_id: 4,
            snapshot_id: 9,
            object_key: "Music/a.wma".into(),
            play_ordinal: 2,
            play_count: 3,
            rating: 8,
            not_before_ms: 1000,
            not_after_ms: 2000,
        };
        assert_stored_record(
            &counter,
            json!({
                "readId": 4, "snapshotId": 9, "objectKey": "Music/a.wma", "playOrdinal": 2,
                "playCount": 3, "rating": 8, "notBeforeMs": 1000, "notAfterMs": 2000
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
                json!({ "verb": "exclude" }),
            ),
            (
                AdjustmentRecord::Revoke {
                    target: id(1),
                    note: None,
                },
                json!({ "verb": "revoke", "target": "01010101-0101-0101-0101-010101010101" }),
            ),
            (
                AdjustmentRecord::SetRecording {
                    recording: None,
                    appearance: None,
                    note: None,
                },
                json!({ "verb": "set_recording" }),
            ),
        ];
        for (record, golden) in bare {
            assert_stored_record(&record, golden);
        }
        let exclude = AdjustmentRecord::Exclude {
            reason: Some("shifted_read".into()),
            note: Some("a copy".into()),
        };
        let golden = json!({ "verb": "exclude", "reason": "shifted_read", "note": "a copy" });
        assert_stored_record(&exclude, golden.clone());
        let read: CorrectionRecord = serde_json::from_value(golden).unwrap();
        assert_eq!(read.reason.as_deref(), Some("shifted_read"));
        assert_stored_record(
            &AdjustmentRecord::SetRecording {
                recording: Some(id(2)),
                appearance: Some(id(3)),
                note: Some("fixed".into()),
            },
            json!({
                "verb": "set_recording",
                "recording": "02020202-0202-0202-0202-020202020202",
                "appearance": "03030303-0303-0303-0303-030303030303",
                "note": "fixed"
            }),
        );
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
