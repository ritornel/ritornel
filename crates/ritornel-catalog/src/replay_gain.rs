//! The ReplayGain of each file, read from the tags its scan kept, so that
//! nothing that only asks what a file's tags would be opens the file. See
//! "ReplayGain" in docs/internals/transcoding.md.

use ritornel_domain::payload::Payload;
use rusqlite::{Connection, OptionalExtension, Row};

use crate::{Catalog, Error, Id};
use ritornel_audio::gain::{GainTag, GainTags, of_tags};

/// What tells the files whose ReplayGain has not been read.
const NOT_READ: &str = "FROM source_item si
     JOIN source_item_revision sr ON sr.id = si.current_revision_id
     WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL AND sr.audio_asset_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM source_item_facts rg WHERE rg.revision_id = sr.id
                       AND rg.gain_read)";

pub(crate) fn from_payload(payload: &Payload) -> GainTags {
    let opus = payload
        .audio
        .as_ref()
        .is_some_and(|audio| audio.codec == "opus");
    of_tags(&payload.tags, opus)
}

pub(crate) const KEEP: &str = "INSERT INTO source_item_facts
    (revision_id, track_gain_db, track_peak, album_gain_db, album_peak, rev,
     extractor_version, claims_json, has_mbid, has_original_date_year, gain_read)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, '[]', 0, 0, 1)
    ON CONFLICT (revision_id) DO UPDATE SET
      gain_read = 1, track_gain_db = excluded.track_gain_db, track_peak = excluded.track_peak,
      album_gain_db = excluded.album_gain_db, album_peak = excluded.album_peak
    WHERE NOT gain_read";

/// Keeps a revision's ReplayGain, unless it is kept already.
pub(crate) fn keep(
    statement: &mut rusqlite::Statement<'_>,
    revision: i64,
    tags: GainTags,
    rev: i64,
) -> Result<(), Error> {
    statement.execute((
        revision,
        tags.track.gain_db,
        tags.track.peak,
        tags.album.gain_db,
        tags.album.peak,
        rev,
    ))?;
    Ok(())
}

/// The four columns of `source_item_facts`, from the one at `first`.
pub fn columns(row: &Row<'_>, first: usize) -> rusqlite::Result<GainTags> {
    let number = |at: usize| -> rusqlite::Result<Option<f32>> {
        Ok(row.get::<_, Option<f64>>(first + at)?.map(|n| n as f32))
    };
    Ok(GainTags {
        track: GainTag {
            gain_db: number(0)?,
            peak: number(1)?,
        },
        album: GainTag {
            gain_db: number(2)?,
            peak: number(3)?,
        },
    })
}

/// A revision's ReplayGain. `None` when it has not been read, which is not
/// the same as a file that has none.
pub fn of_revision(
    connection: &Connection,
    item: i64,
    revision_number: i64,
) -> Result<Option<GainTags>, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT rg.track_gain_db, rg.track_peak, rg.album_gain_db, rg.album_peak
             FROM source_item_facts rg
             JOIN source_item_revision sr ON sr.id = rg.revision_id
             WHERE sr.source_item_id = ?1 AND sr.revision_number = ?2 AND rg.gain_read",
        )?
        .query_row((item, revision_number), |row| columns(row, 0))
        .optional()?)
}

impl Catalog {
    /// How many files have ReplayGain that has not been read. A scan reads
    /// it with each revision it records, so it is 0 in a library that scans
    /// filled, and no device is set up unless it is.
    pub fn replay_gain_unread(&self) -> Result<u64, Error> {
        self.read(|connection| {
            let count: i64 =
                connection
                    .query_row(&format!("SELECT count(*) {NOT_READ}"), [], |row| row.get(0))?;
            Ok(u64::try_from(count).unwrap_or(0))
        })
    }

    /// The ReplayGain of one revision of a file, by the item's public ID.
    /// `None` when it has not been read.
    pub fn replay_gain(&self, item: Id, revision_number: i64) -> Result<Option<GainTags>, Error> {
        self.read(|connection| {
            let row: Option<i64> = connection
                .query_row(
                    "SELECT id FROM source_item WHERE public_uuid = ?1",
                    [item.as_bytes()],
                    |row| row.get(0),
                )
                .optional()?;
            match row {
                Some(row) => of_revision(connection, row, revision_number),
                None => Ok(None),
            }
        })
    }
}
