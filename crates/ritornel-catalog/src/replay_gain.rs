//! The ReplayGain of each file, read from the tags its scan kept, so that
//! nothing that only asks what a file's tags would be opens the file. See
//! "ReplayGain" in docs/internals/transcoding.md.

use ritornel_domain::payload::{Payload, Tag};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension, Row};

use crate::{Catalog, Error, Id, WriteRequest};
use ritornel_audio::gain::{GainTag, GainTags, of_tags};

/// The method the one-time pass over files scanned before this is stored
/// under.
const METHOD: &str = "scan.replayGain";

/// How many revisions one write of the pass reads: few enough that another
/// write waits only a moment.
const REVISIONS_PER_WRITE: i64 = 2_000;

/// What tells the files whose ReplayGain has not been read.
const NOT_READ: &str = "FROM source_item si
     JOIN source_item_revision sr ON sr.id = si.current_revision_id
     WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL AND sr.audio_asset_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM source_item_facts rg WHERE rg.revision_id = sr.id
                       AND rg.gain_read)";

/// The backfill deserializes only the tags and codec from each stored payload.
#[derive(serde::Deserialize)]
struct StoredTags {
    #[serde(default)]
    tags: Vec<Tag>,
    audio: Option<StoredCodec>,
}

#[derive(serde::Deserialize)]
struct StoredCodec {
    codec: String,
}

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
    /// How many files have ReplayGain that has not been read. It is 0 once
    /// the pass over files scanned before has been made, and no device is
    /// set up until it is.
    pub fn replay_gain_unread(&self) -> Result<u64, Error> {
        self.read(|connection| {
            let count: i64 =
                connection
                    .query_row(&format!("SELECT count(*) {NOT_READ}"), [], |row| row.get(0))?;
            Ok(u64::try_from(count).unwrap_or(0))
        })
    }

    /// Reads the ReplayGain of every file scanned before it was kept, from
    /// the tags each scan stored: no file is opened, so one that is away now
    /// is read too. It returns how many it read. Each write is whole, and
    /// the next call takes up what a stop left.
    pub fn read_replay_gain(&self) -> Result<u64, Error> {
        self.read_replay_gain_with_progress(|| {}, |_, _| {})
    }

    /// As [`read_replay_gain`](Self::read_replay_gain), invoking `on_begin`
    /// only when work is pending and calling `on_progress(done, total)`
    /// initially and after each committed batch.
    pub fn read_replay_gain_with_progress(
        &self,
        on_begin: impl FnOnce(),
        mut on_progress: impl FnMut(u64, u64),
    ) -> Result<u64, Error> {
        let total: u64 = self.read(|connection| {
            let count: i64 = connection.query_row(
                &format!("SELECT count(DISTINCT sr.id) {NOT_READ}"),
                [],
                |row| row.get(0),
            )?;
            Ok(u64::try_from(count).unwrap_or(0))
        })?;
        if total == 0 {
            return Ok(0);
        }
        on_begin();
        on_progress(0, total);
        let mut read = 0;
        loop {
            let revisions: Vec<i64> = self.read(|connection| {
                let mut statement =
                    connection.prepare(&format!("SELECT DISTINCT sr.id {NOT_READ} LIMIT ?1"))?;
                let rows = statement.query_map([REVISIONS_PER_WRITE], |row| row.get(0))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })?;
            if revisions.is_empty() {
                return Ok(read);
            }
            let batch_len = revisions.len() as u64;
            let request = WriteRequest {
                method: METHOD,
                command: None,
                client: None,
            };
            let scoped = request
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
                .search_when_marked();
            self.write(scoped, move |write| {
                let mut gains = write.connection().prepare_cached(KEEP)?;
                let mut payload = write.connection().prepare(
                    "SELECT CAST(zstd_decompress(payload_zstd) AS TEXT)
                     FROM source_item_revision WHERE id = ?1",
                )?;
                for revision in revisions {
                    let json: String = payload.query_row([revision], |row| row.get(0))?;
                    let stored: StoredTags = serde_json::from_str(&json)?;
                    let opus = stored.audio.is_some_and(|audio| audio.codec == "opus");
                    keep(
                        &mut gains,
                        revision,
                        of_tags(&stored.tags, opus),
                        write.rev(),
                    )?;
                }
                Ok(String::new())
            })?;
            read += batch_len;
            on_progress(read.min(total), total);
        }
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
