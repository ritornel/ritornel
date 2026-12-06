//! Satellite `catalog.db` replica snapshot builder (`ATTACH` + `VACUUM INTO`)
//! and single-transaction `state_writer` play/rating totals sync.

use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, types::Value};

use crate::sqlite::Location;
use crate::{Error, LibraryStore};

/// Exact 16-table + 1-FTS5 schema for a satellite `catalog.db` replica.
pub const REPLICA_SCHEMA: &str = include_str!("../../../schema/replica.sql");

/// One `listener_recording_state` delta applied on a satellite `catalog.db` replica.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaRecordingState {
    pub listener_id: i64,
    pub recording_id: i64,
    pub plays: i64,
    pub last_played_at_ms: Option<i64>,
    pub last_played_date_ymd: Option<i64>,
    pub rating: Option<i64>,
    pub loved_sources: i64,
    pub updated_at_revision: i64,
    pub rev: i64,
}

/// One `album_play_totals` delta applied on a satellite `catalog.db` replica.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaAlbumTotal {
    pub listener_id: i64,
    pub tile_key: i64,
    pub plays: i64,
    pub last_played_at_ms: Option<i64>,
    pub last_played_date_ymd: Option<i64>,
    pub updated_at_revision: i64,
    pub rev: i64,
}

const REPLICA_TABLES: &[(&str, &str)] = &[
    (
        "library_meta",
        "id, library_uuid, hub_server_id, hub_epoch, rev, derived_schema_version, \
         normalizer_version, created_at_ms, history_input_revision, catalog_revision, \
         projected_catalog_revision, history_rebuild_pending",
    ),
    ("entity", "id, kind, public_uuid, rev"),
    ("listener", "id, public_uuid, name"),
    (
        "image",
        "id, public_uuid, content_hash, dominant_color, mime_type, width, height, \
         size_bytes, rev",
    ),
    (
        "artist",
        "id, public_uuid, display_name, display_sort_name, match_name, filed_name, \
         listed, rev",
    ),
    ("artist_image", "id, artist_id, kind, image_id"),
    ("artist_credit", "id, display_text, rev"),
    (
        "artist_credit_name",
        "id, artist_credit_id, position, artist_id, credited_name, join_phrase, rev",
    ),
    (
        "recording",
        "id, public_uuid, display_title, display_artist_credit_id, rev",
    ),
    (
        "release_group",
        "id, public_uuid, presentation, display_release_id, display_primary_type, \
         display_secondary_types_json, display_first_date, display_first_year, rev",
    ),
    (
        "release",
        "id, public_uuid, release_group_id, display_title, display_artist_credit_id, \
         display_date, display_year, display_image_id, tile_key, listed, filed_artist, \
         filed_title, plain_title, sort_year, added_at_ms, plays, rev",
    ),
    (
        "artist_tile_shelf",
        "artist_id, shelf, year, filed_title, tile_key, rev",
    ),
    (
        "track",
        "id, public_uuid, recording_id, release_id, display_title, \
         display_artist_credit_id, display_disc_number, display_track_number, \
         display_duration_ms, display_added_at_ms, listed, filed_title, \
         filed_album_artist, album_year, album_title, plays, rev",
    ),
    ("entity_successor", "entity_id, kind, successor_id, rev"),
    (
        "listener_recording_state",
        "listener_id, recording_id, plays, last_played_at_ms, last_played_date_ymd, \
         rating, loved_sources, updated_at_revision, rev",
    ),
    (
        "album_play_totals",
        "listener_id, tile_key, plays, last_played_at_ms, last_played_date_ymd, \
         updated_at_revision, rev",
    ),
    ("search_text", "rowid, title, artist, album"),
];

impl LibraryStore {
    /// Builds a self-contained satellite `catalog.db` replica at `to`
    /// containing the 16 `replica = true` tables and `search_text` FTS5 index,
    /// without durable-only payloads or host filesystem paths.
    pub fn export_catalog_replica(&self, to: &Path) -> Result<(), Error> {
        let target = to.to_str().ok_or(Error::Invalid(
            "a replica's path must be text that SQLite can be given",
        ))?;
        if to.try_exists().unwrap_or(true) {
            return Err(Error::Invalid("a replica is never written over a file"));
        }
        let replica = Connection::open_in_memory()?;
        replica.pragma_update(None, "foreign_keys", false)?;
        replica.execute_batch(REPLICA_SCHEMA)?;

        match self.location() {
            Location::File(path) => {
                let source = path.to_str().ok_or(Error::Invalid(
                    "the library path must be text that SQLite can be given",
                ))?;
                replica.execute("ATTACH DATABASE ?1 AS hub", [source])?;
                let tx = replica.unchecked_transaction()?;
                for (table, cols) in REPLICA_TABLES {
                    let sql = format!(
                        "INSERT INTO main.\"{table}\" ({cols}) SELECT {cols} FROM hub.\"{table}\""
                    );
                    tx.execute(&sql, [])?;
                }
                tx.commit()?;
                replica.execute("DETACH DATABASE hub", [])?;
            }
            Location::Memory(_) => {
                self.read_snapshot(|src| copy_from_connection(src, &replica))?;
            }
        }

        replica.pragma_update(None, "foreign_keys", true)?;
        let fk_violation: Option<String> = replica
            .prepare("PRAGMA foreign_key_check")?
            .query_row([], |row| crate::sql_row::RowCursor::new(row, 4)?.next_col())
            .optional()?;
        if fk_violation.is_some() {
            return Err(Error::Corrupt("replica snapshot failed foreign key check"));
        }

        replica.execute("VACUUM INTO ?1", [target])?;
        drop(replica);

        std::fs::OpenOptions::new()
            .write(true)
            .open(to)
            .and_then(|file| file.sync_all())
            .map_err(Error::Io)?;
        let written = Location::File(to.to_owned()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let verdict: String =
            written.query_row("PRAGMA quick_check", [], crate::sql_row::scalar)?;
        if verdict == "ok" {
            Ok(())
        } else {
            Err(Error::Corrupt("the replica failed SQLite's quick check"))
        }
    }
}

fn copy_from_connection(src: &Connection, dst: &Connection) -> Result<(), Error> {
    let tx = dst.unchecked_transaction()?;
    for (table, cols) in REPLICA_TABLES {
        let mut sel = src.prepare(&format!("SELECT {cols} FROM main.\"{table}\""))?;
        let col_count = sel.column_count();
        let placeholders = vec!["?"; col_count].join(", ");
        let mut ins = tx.prepare(&format!(
            "INSERT INTO main.\"{table}\" ({cols}) VALUES ({placeholders})"
        ))?;
        let mut rows = sel.query([])?;
        let mut values: Vec<Value> = Vec::with_capacity(col_count);
        while let Some(row) = rows.next()? {
            values.clear();
            let mut cursor = crate::sql_row::RowCursor::new(row, col_count)?;
            for _ in 0..col_count {
                values.push(cursor.next_col::<Value>()?);
            }
            ins.execute(rusqlite::params_from_iter(&values))?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Applies `link.totalsSince` deltas inside a single satellite transaction,
/// upserting `listener_recording_state` and `album_play_totals` (including
/// zero/tombstone rows) and refreshing `track.plays` and `release.plays` for
/// `active_listener_id`.
pub fn sync_replica_totals(
    replica: &mut Connection,
    active_listener_id: i64,
    recordings: &[ReplicaRecordingState],
    albums: &[ReplicaAlbumTotal],
) -> Result<(), Error> {
    let tx = replica.transaction()?;
    {
        let mut upsert_rec = tx.prepare_cached(
            "INSERT INTO listener_recording_state
               (listener_id, recording_id, plays, last_played_at_ms,
                last_played_date_ymd, rating, loved_sources, updated_at_revision, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (listener_id, recording_id) DO UPDATE SET
               plays = excluded.plays,
               last_played_at_ms = excluded.last_played_at_ms,
               last_played_date_ymd = excluded.last_played_date_ymd,
               rating = excluded.rating,
               loved_sources = excluded.loved_sources,
               updated_at_revision = excluded.updated_at_revision,
               rev = excluded.rev",
        )?;
        let mut update_track =
            tx.prepare_cached("UPDATE track SET plays = ?1 WHERE recording_id = ?2")?;
        for row in recordings {
            upsert_rec.execute((
                row.listener_id,
                row.recording_id,
                row.plays,
                row.last_played_at_ms,
                row.last_played_date_ymd,
                row.rating,
                row.loved_sources,
                row.updated_at_revision,
                row.rev,
            ))?;
            if row.listener_id == active_listener_id {
                update_track.execute((row.plays, row.recording_id))?;
            }
        }
    }
    {
        let mut upsert_album = tx.prepare_cached(
            "INSERT INTO album_play_totals
               (listener_id, tile_key, plays, last_played_at_ms,
                last_played_date_ymd, updated_at_revision, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (listener_id, tile_key) DO UPDATE SET
               plays = excluded.plays,
               last_played_at_ms = excluded.last_played_at_ms,
               last_played_date_ymd = excluded.last_played_date_ymd,
               updated_at_revision = excluded.updated_at_revision,
               rev = excluded.rev",
        )?;
        let mut update_release =
            tx.prepare_cached("UPDATE release SET plays = ?1 WHERE tile_key = ?2")?;
        for row in albums {
            upsert_album.execute((
                row.listener_id,
                row.tile_key,
                row.plays,
                row.last_played_at_ms,
                row.last_played_date_ymd,
                row.updated_at_revision,
                row.rev,
            ))?;
            if row.listener_id == active_listener_id {
                update_release.execute((row.plays, row.tile_key))?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}
