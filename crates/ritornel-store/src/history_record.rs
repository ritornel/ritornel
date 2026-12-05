//! What `history_observation` and `history_observation_raw` hold, shared by
//! the history store and by the import of an older library: the record's
//! version, a scrobble's record, the raw-reply codec, and the token a reader
//! of derived history takes. See "Observation records" in docs/internals/history.md.

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::Error;

/// The `record_version` of every record this program writes.
pub const RECORD_VERSION: i64 = 1;

/// The zstd level raw replies are kept at.
const RAW_LEVEL: i32 = 3;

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

/// `raw` as `history_observation_raw.raw_zstd` keeps it.
pub fn pack_raw(raw: &[u8]) -> Result<Vec<u8>, Error> {
    zstd::bulk::compress(raw, RAW_LEVEL).map_err(Error::Io)
}

/// What [`pack_raw`] packed.
pub fn unpack_raw(packed: &[u8]) -> Result<Vec<u8>, Error> {
    zstd::stream::decode_all(packed).map_err(Error::Io)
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
}
