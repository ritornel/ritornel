//! Satellite `catalog.db` replica snapshot builder (`ATTACH` + `VACUUM INTO`)
//! and single-transaction `state_writer` play/rating totals sync.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use ritornel_contract::{
    AlbumRef, AlbumTotals, Id, LinkTotalsSince, LinkTotalsSinceParams, RecordingTotals,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, types::Value};

use crate::sqlite::Location;
use crate::{Error, HistorySnapshotToken, LibraryStore};

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

struct StagedReplicaCleanup<'a>(&'a Path);

impl Drop for StagedReplicaCleanup<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0);
    }
}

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
        "id, public_uuid, content_hash, dominant_color, mime_type, width, height, size_bytes, rev",
    ),
    (
        "artist",
        "id, public_uuid, display_name, display_sort_name, match_name, filed_name, listed, rev",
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
        "id, public_uuid, recording_id, release_id, display_title, display_artist_credit_id, \
         display_disc_number, display_track_number, display_duration_ms, display_added_at_ms, \
         listed, filed_title, filed_album_artist, album_year, album_title, plays, rev",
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
        if to.to_str().is_none() {
            return Err(Error::Invalid(
                "a replica's path must be text that SQLite can be given",
            ));
        }
        if to.try_exists().unwrap_or(true) {
            return Err(Error::Invalid("a replica is never written over a file"));
        }
        let parent = to
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let file_name = to
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("catalog.db");
        let stage_dir = loop {
            let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!(".{file_name}.{}.{seq}.stage", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::Io(e)),
            }
        };
        let cleanup = StagedReplicaCleanup(&stage_dir);
        let staged = stage_dir.join("catalog.db");
        let staged_target = staged.to_str().ok_or(Error::Invalid(
            "a replica's path must be text that SQLite can be given",
        ))?;

        let replica = Connection::open_with_flags(
            ":memory:",
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        replica.pragma_update(None, "foreign_keys", false)?;
        replica.execute_batch(REPLICA_SCHEMA)?;

        match self.location() {
            Location::File(path) => {
                let source = path.to_str().ok_or(Error::Invalid(
                    "the library path must be text that SQLite can be given",
                ))?;
                let uri = readonly_file_uri(source);
                replica.execute("ATTACH DATABASE ?1 AS hub", [uri])?;
                let tx = replica.unchecked_transaction()?;
                ensure_replica_ready(&tx, "hub")?;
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
                self.read_snapshot(|src| {
                    ensure_replica_ready(src, "main")?;
                    copy_from_connection(src, &replica)
                })?;
            }
        }

        replica.pragma_update(None, "foreign_keys", true)?;
        if replica
            .query_row("PRAGMA foreign_key_check", [], |_| Ok(()))
            .optional()?
            .is_some()
        {
            return Err(Error::Corrupt("replica snapshot failed foreign key check"));
        }

        replica.execute("VACUUM INTO ?1", [staged_target])?;
        drop(replica);

        std::fs::OpenOptions::new()
            .write(true)
            .open(&staged)
            .and_then(|file| file.sync_all())
            .map_err(Error::Io)?;
        let written = Location::File(staged.clone()).open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let verdict: String =
            written.query_row("PRAGMA quick_check", [], crate::sql_row::scalar)?;
        drop(written);
        if verdict != "ok" {
            return Err(Error::Corrupt("the replica failed SQLite's quick check"));
        }
        std::fs::hard_link(&staged, to).map_err(Error::Io)?;
        crate::platform::sync_dir(parent)?;
        drop(cleanup);
        Ok(())
    }
}

fn ensure_replica_ready(conn: &Connection, schema: &str) -> Result<(), Error> {
    let sql = format!(
        "SELECT (history_rebuild_pending <> 0 OR derived_schema_version = 0)
         FROM {schema}.library_meta WHERE id = 1"
    );
    if conn.query_row(&sql, [], crate::sql_row::scalar)? {
        return Err(Error::HistoryRebuilding);
    }
    Ok(())
}

fn readonly_file_uri(path: &str) -> String {
    let mut uri = String::with_capacity(path.len() + 16);
    uri.push_str("file:");
    for byte in path.bytes() {
        if matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/'
        ) {
            uri.push(byte as char);
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?mode=ro");
    uri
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
/// monotonically by `updated_at_revision`, upserting `listener_recording_state`
/// and `album_play_totals` (including zero/tombstone rows), refreshing
/// `track.plays` and `release.plays` for the replica's active listener
/// (`SELECT min(id) FROM listener`), and advancing the replica's local
/// `library_meta.rev` sync watermark.
pub fn sync_replica_totals(
    replica: &mut Connection,
    through_revision: i64,
    recordings: &[ReplicaRecordingState],
    albums: &[ReplicaAlbumTotal],
) -> Result<(), Error> {
    if recordings
        .iter()
        .any(|r| r.updated_at_revision > through_revision)
        || albums
            .iter()
            .any(|a| a.updated_at_revision > through_revision)
    {
        return Err(Error::Invalid(
            "totals delta revision exceeds batch through_revision",
        ));
    }
    let tx = replica.transaction()?;
    let active_listener_id: Option<i64> =
        tx.query_row("SELECT min(id) FROM listener", [], crate::sql_row::scalar)?;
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
           rev = excluded.rev
         WHERE excluded.updated_at_revision > listener_recording_state.updated_at_revision
            OR (excluded.updated_at_revision = listener_recording_state.updated_at_revision
                AND excluded.rev >= listener_recording_state.rev)",
    )?;
    let mut update_track = tx.prepare_cached(
        "UPDATE track SET plays = ?1, rev = max(rev, ?3)
         WHERE plays IS NOT ?1
           AND NOT EXISTS (
             SELECT 1 FROM entity_successor
             WHERE kind = 'recording' AND entity_id = ?2
           )
           AND (recording_id = ?2
             OR recording_id IN (
               SELECT entity_id FROM entity_successor
               WHERE kind = 'recording' AND successor_id = ?2
             ))",
    )?;
    for r in recordings {
        let params = (
            r.listener_id,
            r.recording_id,
            r.plays,
            r.last_played_at_ms,
            r.last_played_date_ymd,
            r.rating,
            r.loved_sources,
            r.updated_at_revision,
            r.rev,
        );
        if upsert_rec.execute(params)? > 0 && Some(r.listener_id) == active_listener_id {
            update_track.execute((r.plays, r.recording_id, r.rev))?;
        }
    }
    drop((upsert_rec, update_track));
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
           rev = excluded.rev
         WHERE excluded.updated_at_revision > album_play_totals.updated_at_revision
            OR (excluded.updated_at_revision = album_play_totals.updated_at_revision
                AND excluded.rev >= album_play_totals.rev)",
    )?;
    let mut update_release = tx.prepare_cached(
        "UPDATE release SET plays = ?1, rev = max(rev, ?3) WHERE tile_key = ?2 AND plays IS NOT ?1",
    )?;
    for a in albums {
        let p = (
            a.listener_id,
            a.tile_key,
            a.plays,
            a.last_played_at_ms,
            a.last_played_date_ymd,
            a.updated_at_revision,
            a.rev,
        );
        if upsert_album.execute(p)? > 0 && Some(a.listener_id) == active_listener_id {
            update_release.execute((a.plays, a.tile_key, a.rev))?;
        }
    }
    drop((upsert_album, update_release));
    tx.execute(
        "UPDATE library_meta SET rev = max(rev, ?1) WHERE id = 1",
        [through_revision],
    )?;
    tx.commit()?;
    Ok(())
}

/// Maximum combined entries per `link.totalsSince` page, keeping worst-case
/// JSON payloads (~805 KiB) safely under `1 MiB` `MAX_MESSAGE_BYTES`.
pub const TOTALS_SINCE_MAX_LIMIT: usize = 3_000;

fn parse_totals_cursor(
    c: &str,
    current_rev: u64,
    since_rev: u64,
    since_i64: i64,
) -> Result<(u64, bool, Option<Keyset>), Error> {
    let bad = || Error::Invalid("malformed totalsSince cursor");
    let parts: Vec<&str> = c.split(':').collect();
    let [cs, ci, tok, tail @ ..] = parts.as_slice() else {
        return Err(bad());
    };
    let (snap_rev, cur_since): (u64, u64) = (
        cs.parse().map_err(|_| bad())?,
        ci.parse().map_err(|_| bad())?,
    );
    if cur_since != since_rev {
        return Err(Error::Invalid(
            "totalsSince cursor does not match sinceRevision",
        ));
    }
    if snap_rev < since_rev || snap_rev > current_rev {
        return Err(bad());
    }
    let snap_i64 = snap_rev as i64;
    let key = |u: &str, l: &str, id: &str| -> Result<Keyset, Error> {
        let u = u.parse().map_err(|_| bad())?;
        if u <= since_i64 || u > snap_i64 {
            return Err(bad());
        }
        Ok((
            u,
            l.parse().map_err(|_| bad())?,
            id.parse().map_err(|_| bad())?,
        ))
    };
    let (in_recs, after) = match (*tok, tail) {
        ("r", [u, l, r]) => (true, Some(key(u, l, r)?)),
        ("a", []) => (false, None),
        ("a", [u, l, t]) => (false, Some(key(u, l, t)?)),
        _ => return Err(bad()),
    };
    Ok((snap_rev, in_recs, after))
}

type Keyset = (i64, i64, i64);

fn nonneg<T: TryFrom<i64>>(v: i64) -> Result<T, Error> {
    T::try_from(v).map_err(|_| Error::Corrupt("negative totals value"))
}

const SQL_TOTALS_RECORDINGS: &str = "SELECT l.public_uuid, r.public_uuid, lrs.plays, \
     lrs.last_played_at_ms, lrs.last_played_date_ymd, lrs.rating, lrs.loved_sources, \
     lrs.updated_at_revision, lrs.rev, lrs.listener_id, lrs.recording_id
     FROM listener_recording_state lrs
     JOIN listener l ON l.id = lrs.listener_id
     JOIN recording r ON r.id = lrs.recording_id
     WHERE (lrs.updated_at_revision, lrs.listener_id, lrs.recording_id) > (?1, ?2, ?3)
       AND lrs.updated_at_revision <= ?4
     ORDER BY lrs.updated_at_revision ASC, lrs.listener_id ASC, lrs.recording_id ASC
     LIMIT ?5";

const SQL_TOTALS_ALBUMS: &str = "SELECT l.public_uuid, apt.tile_key, rg.public_uuid, \
     rel.public_uuid, apt.plays, apt.last_played_at_ms, apt.last_played_date_ymd, \
     apt.updated_at_revision, apt.rev, apt.listener_id
     FROM album_play_totals apt
     JOIN listener l ON l.id = apt.listener_id
     LEFT JOIN release_group rg ON apt.tile_key > 0 AND rg.id = apt.tile_key
     LEFT JOIN release rel ON apt.tile_key < 0 AND rel.id = -apt.tile_key
     WHERE (apt.updated_at_revision, apt.listener_id, apt.tile_key) > (?1, ?2, ?3)
       AND apt.updated_at_revision <= ?4
     ORDER BY apt.updated_at_revision ASC, apt.listener_id ASC, apt.tile_key ASC
     LIMIT ?5";

/// Returns the production recording and album `link.totalsSince` SQL queries.
#[cfg(feature = "test-helpers")]
pub fn totals_since_sql() -> [String; 2] {
    [SQL_TOTALS_RECORDINGS.into(), SQL_TOTALS_ALBUMS.into()]
}

fn collect_keyset<T>(
    conn: &Connection,
    sql: &str,
    (since, snapshot): (i64, i64),
    after: Option<Keyset>,
    limit: usize,
    cols: usize,
    mut decode: impl FnMut(&mut crate::sql_row::RowCursor<'_, '_>) -> Result<(T, Keyset), Error>,
) -> Result<(Vec<T>, Option<Keyset>), Error> {
    let (u, l, k) = after.unwrap_or((since, i64::MAX, i64::MAX));
    let mut stmt = conn.prepare_cached(sql)?;
    let mut rows = stmt.query((
        u,
        l,
        k,
        snapshot,
        i64::try_from(limit + 1).unwrap_or(i64::MAX),
    ))?;
    let (mut items, mut last) = (Vec::new(), None);
    while let Some(row) = rows.next()? {
        if items.len() == limit {
            return Ok((items, Some(last.ok_or(Error::Corrupt("missing keyset"))?)));
        }
        let (item, key) = decode(&mut crate::sql_row::RowCursor::new(row, cols)?)?;
        last = Some(key);
        items.push(item);
    }
    Ok((items, None))
}

/// Reads one paginated `link.totalsSince` snapshot directly from
/// `listener_recording_state` and `album_play_totals` using keyset indexes.
pub fn read_totals_since(
    connection: &Connection,
    params: &LinkTotalsSinceParams,
) -> Result<LinkTotalsSince, Error> {
    HistorySnapshotToken::take(connection)?;
    let current_rev: u64 = nonneg(connection.query_row(
        "SELECT rev FROM library_meta WHERE id = 1",
        [],
        crate::sql_row::scalar,
    )?)?;
    if params.since_revision > current_rev {
        return Err(Error::Invalid("sinceRevision exceeds hub libraryRevision"));
    }
    if params.limit == Some(0) {
        return Err(Error::Invalid("limit must be at least 1"));
    }
    let limit = params
        .limit
        .map_or(TOTALS_SINCE_MAX_LIMIT, |n| {
            usize::try_from(n).unwrap_or(TOTALS_SINCE_MAX_LIMIT)
        })
        .clamp(1, TOTALS_SINCE_MAX_LIMIT);
    let since_i64 = params.since_revision as i64;
    let cursor = params
        .cursor
        .as_deref()
        .map(|c| parse_totals_cursor(c, current_rev, params.since_revision, since_i64))
        .transpose()?;
    let library_revision = cursor.map_or(current_rev, |c| c.0);
    let snapshot_i64 = library_revision as i64;
    let in_recs = cursor.is_none_or(|c| c.1);
    let since = params.since_revision;
    let mk_cursor =
        |tag: &str, (u, l, k): Keyset| format!("{library_revision}:{since}:{tag}:{u}:{l}:{k}");
    let recordings = if in_recs {
        let (recs, cut) = collect_keyset(
            connection,
            SQL_TOTALS_RECORDINGS,
            (since_i64, snapshot_i64),
            cursor.and_then(|c| c.2),
            limit,
            11,
            |c| {
                let mut row = RecordingTotals {
                    listener_id: Id::from_bytes(c.next_col()?).into(),
                    recording_id: Id::from_bytes(c.next_col()?).into(),
                    play_count: nonneg(c.next_col()?)?,
                    last_played_at_ms: c.next_col()?,
                    last_played_date_ymd: c.next_col::<Option<i64>>()?.map(nonneg).transpose()?,
                    rating: c.next_col::<Option<i64>>()?.map(nonneg).transpose()?,
                    loved_sources: nonneg(c.next_col()?)?,
                    updated_at_revision: 0,
                    rev: 0,
                };
                let u_rev: i64 = c.next_col()?;
                row.updated_at_revision = nonneg(u_rev)?;
                row.rev = nonneg(c.next_col()?)?;
                Ok((row, (u_rev, c.next_col()?, c.next_col()?)))
            },
        )?;
        if let Some(key) = cut {
            return Ok(LinkTotalsSince {
                library_revision,
                recordings: recs,
                albums: Vec::new(),
                next_cursor: Some(mk_cursor("r", key)),
            });
        }
        recs
    } else {
        Vec::new()
    };
    let album_limit = limit.saturating_sub(recordings.len());
    if album_limit == 0 {
        let has_albums: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM album_play_totals
             WHERE updated_at_revision > ?1 AND updated_at_revision <= ?2)",
            [since_i64, snapshot_i64],
            crate::sql_row::scalar,
        )?;
        return Ok(LinkTotalsSince {
            library_revision,
            recordings,
            albums: Vec::new(),
            next_cursor: has_albums
                .then(|| format!("{library_revision}:{}:a", params.since_revision)),
        });
    }
    let after = cursor.filter(|c| !c.1).and_then(|c| c.2);
    let (albums, cut) = collect_keyset(
        connection,
        SQL_TOTALS_ALBUMS,
        (since_i64, snapshot_i64),
        after,
        album_limit,
        10,
        |c| {
            let listener_id = Id::from_bytes(c.next_col()?).into();
            let tile_key: i64 = c.next_col()?;
            let album = match (
                tile_key > 0,
                c.next_col::<Option<[u8; 16]>>()?,
                c.next_col::<Option<[u8; 16]>>()?,
            ) {
                (true, Some(u), _) => AlbumRef::ReleaseGroup {
                    id: Id::from_bytes(u).into(),
                },
                (false, _, Some(u)) if tile_key < 0 => AlbumRef::Release {
                    id: Id::from_bytes(u).into(),
                },
                _ => return Err(Error::Corrupt("album_play_totals missing entity")),
            };
            let mut item = AlbumTotals {
                listener_id,
                album,
                play_count: nonneg(c.next_col()?)?,
                last_played_at_ms: c.next_col()?,
                last_played_date_ymd: c.next_col::<Option<i64>>()?.map(nonneg).transpose()?,
                updated_at_revision: 0,
                rev: 0,
            };
            let u_rev: i64 = c.next_col()?;
            item.updated_at_revision = nonneg(u_rev)?;
            item.rev = nonneg(c.next_col()?)?;
            Ok((item, (u_rev, c.next_col()?, tile_key)))
        },
    )?;
    Ok(LinkTotalsSince {
        library_revision,
        recordings,
        albums,
        next_cursor: cut.map(|key| mk_cursor("a", key)),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::testing::{CountingEntropy, FixedClock};
    use crate::{InvalidationSet, Role, ServerIdentity, WriteRequest};

    #[test]
    fn sync_replica_totals_applies_deltas() {
        let mut replica = Connection::open_in_memory().unwrap();
        replica.execute_batch(REPLICA_SCHEMA).unwrap();
        replica
            .execute_batch(
                "INSERT INTO listener (id, public_uuid, name) VALUES (1, randomblob(16), 'me');
                 INSERT INTO library_meta
                   (id, library_uuid, hub_server_id, hub_epoch, rev, derived_schema_version,
                    normalizer_version, created_at_ms, history_input_revision, catalog_revision,
                    projected_catalog_revision, history_rebuild_pending)
                 VALUES (1, randomblob(16), 1, 1, 10, 1, 3, 100, 10, 1, 1, 0);
                 INSERT INTO entity (id, kind, public_uuid, rev)
                 VALUES (10, 'recording', randomblob(16), 1),
                        (11, 'recording', randomblob(16), 1),
                        (20, 'release_group', randomblob(16), 1),
                        (21, 'release', randomblob(16), 1),
                        (30, 'track', randomblob(16), 1),
                        (31, 'track', randomblob(16), 1);
                 INSERT INTO recording (id, public_uuid, rev)
                 VALUES (10, randomblob(16), 1), (11, randomblob(16), 1);
                 INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (11, 'recording', 10, 1);
                 INSERT INTO release_group (id, public_uuid, rev) VALUES (20, randomblob(16), 1);
                 INSERT INTO release
                   (id, public_uuid, release_group_id, tile_key, listed, plays, rev)
                 VALUES (21, randomblob(16), 20, 20, 1, 0, 1);
                 INSERT INTO track
                   (id, public_uuid, recording_id, release_id, listed, plays, rev)
                 VALUES (30, randomblob(16), 10, 21, 1, 0, 1),
                        (31, randomblob(16), 11, 21, 1, 0, 1);",
            )
            .unwrap();

        let rec20 = ReplicaRecordingState {
            listener_id: 1,
            recording_id: 10,
            plays: 0,
            last_played_at_ms: None,
            last_played_date_ymd: None,
            rating: Some(80),
            loved_sources: 0,
            updated_at_revision: 20,
            rev: 20,
        };
        let alb20 = ReplicaAlbumTotal {
            listener_id: 1,
            tile_key: 20,
            plays: 0,
            last_played_at_ms: None,
            last_played_date_ymd: None,
            updated_at_revision: 20,
            rev: 20,
        };
        sync_replica_totals(&mut replica, 20, &[rec20], &[alb20]).unwrap();

        let rec19 = ReplicaRecordingState {
            plays: 1,
            rating: None,
            updated_at_revision: 19,
            rev: 19,
            ..rec20
        };
        let alb19 = ReplicaAlbumTotal {
            plays: 1,
            updated_at_revision: 19,
            rev: 19,
            ..alb20
        };
        sync_replica_totals(&mut replica, 19, &[rec19], &[alb19]).unwrap();

        let pair = |r: &rusqlite::Row<'_>| {
            let mut cur = crate::sql_row::RowCursor::new(r, 2)?;
            Ok((cur.next_col::<i64>()?, cur.next_col::<i64>()?))
        };
        let (rec_plays, rec_rev) = replica
            .query_row(
                "SELECT plays, updated_at_revision FROM listener_recording_state
                 WHERE listener_id = 1 AND recording_id = 10",
                [],
                pair,
            )
            .unwrap();
        assert_eq!((rec_plays, rec_rev), (0, 20));
        let (alb_plays, alb_rev) = replica
            .query_row(
                "SELECT plays, updated_at_revision FROM album_play_totals
                 WHERE listener_id = 1 AND tile_key = 20",
                [],
                pair,
            )
            .unwrap();
        assert_eq!((alb_plays, alb_rev), (0, 20));
        let track_plays: i64 = replica
            .query_row(
                "SELECT plays FROM track WHERE id = 30",
                [],
                crate::sql_row::scalar,
            )
            .unwrap();
        let rel_plays: i64 = replica
            .query_row(
                "SELECT plays FROM release WHERE id = 21",
                [],
                crate::sql_row::scalar,
            )
            .unwrap();
        let meta_rev: i64 = replica
            .query_row(
                "SELECT rev FROM library_meta WHERE id = 1",
                [],
                crate::sql_row::scalar,
            )
            .unwrap();
        assert_eq!((track_plays, rel_plays, meta_rev), (0, 0, 20));

        // Reject rows newer than through_revision without moving watermark.
        let future = ReplicaRecordingState {
            updated_at_revision: 40,
            rev: 40,
            plays: 5,
            ..rec20
        };
        assert!(matches!(
            sync_replica_totals(&mut replica, 22, &[future], &[]),
            Err(Error::Invalid(_))
        ));
        let rev_after_err: i64 = replica
            .query_row(
                "SELECT rev FROM library_meta WHERE id = 1",
                [],
                crate::sql_row::scalar,
            )
            .unwrap();
        assert_eq!(rev_after_err, 20);

        // Merged predecessor recording track (31 -> recording 11 -> successor 10) updates too.
        let rec25 = ReplicaRecordingState {
            updated_at_revision: 25,
            rev: 25,
            plays: 4,
            ..rec20
        };
        let alb25 = ReplicaAlbumTotal {
            updated_at_revision: 25,
            rev: 25,
            plays: 4,
            ..alb20
        };
        sync_replica_totals(&mut replica, 25, &[rec25], &[alb25]).unwrap();
        let tombstone_merged = ReplicaRecordingState {
            recording_id: 11,
            plays: 0,
            updated_at_revision: 26,
            rev: 26,
            ..rec20
        };
        sync_replica_totals(&mut replica, 26, &[tombstone_merged], &[]).unwrap();
        let track30 = replica
            .query_row("SELECT plays, rev FROM track WHERE id = 30", [], pair)
            .unwrap();
        let track31 = replica
            .query_row("SELECT plays, rev FROM track WHERE id = 31", [], pair)
            .unwrap();
        let release21 = replica
            .query_row("SELECT plays, rev FROM release WHERE id = 21", [], pair)
            .unwrap();
        assert_eq!(track30, (4, 25));
        assert_eq!(track31, (4, 25));
        assert_eq!(release21, (4, 25));

        // Newer track/release rev is never regressed when a smaller-rev totals delta arrives.
        replica
            .execute_batch(
                "UPDATE track SET rev = 30 WHERE id IN (30, 31);
                 UPDATE release SET rev = 30 WHERE id = 21;",
            )
            .unwrap();
        let rec27 = ReplicaRecordingState {
            updated_at_revision: 27,
            rev: 27,
            plays: 5,
            ..rec20
        };
        let alb27 = ReplicaAlbumTotal {
            updated_at_revision: 27,
            rev: 27,
            plays: 5,
            ..alb20
        };
        sync_replica_totals(&mut replica, 27, &[rec27], &[alb27]).unwrap();
        assert_eq!(
            replica
                .query_row("SELECT plays, rev FROM track WHERE id = 31", [], pair)
                .unwrap(),
            (5, 30)
        );
        assert_eq!(
            replica
                .query_row("SELECT plays, rev FROM release WHERE id = 21", [], pair)
                .unwrap(),
            (5, 30)
        );
    }

    #[test]
    fn export_catalog_replica_refuses_mid_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let server = ServerIdentity {
            server_id: crate::Id::from_bytes([1; 16]),
            public_key: [0; 32],
            name: "hub".to_owned(),
            role: Role::Unassigned,
            library_id: None,
            created_at_ms: 1_000,
        };
        let req = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (store, _) = LibraryStore::create(
            &db_path,
            &server,
            req,
            |_| "{}".to_owned(),
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        store
            .start_history_rebuild(
                WriteRequest {
                    method: "history.rebuild.start",
                    command: None,
                    client: None,
                },
                None,
            )
            .unwrap();

        let out_dir = tempfile::tempdir().unwrap();
        let replica_path = out_dir.path().join("catalog.db");
        let err = store.export_catalog_replica(&replica_path).unwrap_err();
        assert!(matches!(err, Error::HistoryRebuilding), "{err:?}");
        assert!(!replica_path.exists());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 0);

        store
            .commit_history_projection(
                WriteRequest {
                    method: "history.rebuild.finish",
                    command: None,
                    client: None,
                },
                true,
                InvalidationSet::STATS,
                |_| Ok("{}".to_owned()),
            )
            .unwrap();
        store.export_catalog_replica(&replica_path).unwrap();
        assert!(replica_path.exists());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 1);
        assert!(store.export_catalog_replica(&replica_path).is_err());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn export_catalog_replica_refuses_unprojected_library() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let server = ServerIdentity {
            server_id: crate::Id::from_bytes([1; 16]),
            public_key: [0; 32],
            name: "hub".to_owned(),
            role: Role::Unassigned,
            library_id: None,
            created_at_ms: 1_000,
        };
        let req = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (store, _) = LibraryStore::create(
            &db_path,
            &server,
            req,
            |_| "{}".to_owned(),
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        store.close().unwrap();

        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE library_meta SET derived_schema_version = 0 WHERE id = 1",
            [],
        )
        .unwrap();
        drop(conn);

        let reopened = LibraryStore::open(
            &db_path,
            server.server_id,
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        let out_dir = tempfile::tempdir().unwrap();
        let replica_path = out_dir.path().join("catalog.db");
        let err = reopened.export_catalog_replica(&replica_path).unwrap_err();
        assert!(matches!(err, Error::HistoryRebuilding), "{err:?}");
        assert!(!replica_path.exists());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 0);

        let (mem_store, _) = LibraryStore::create_in_memory(
            &server,
            WriteRequest {
                method: "library.create",
                command: None,
                client: None,
            },
            |_| "{}".to_owned(),
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();
        mem_store.exec_for_test("UPDATE library_meta SET derived_schema_version = 0 WHERE id = 1");
        let mem_replica = out_dir.path().join("mem-catalog.db");
        let mem_err = mem_store.export_catalog_replica(&mem_replica).unwrap_err();
        assert!(matches!(mem_err, Error::HistoryRebuilding), "{mem_err:?}");
        assert!(!mem_replica.exists());
        assert_eq!(std::fs::read_dir(out_dir.path()).unwrap().count(), 0);
    }

    fn seed_totals_store() -> (tempfile::TempDir, LibraryStore, i64) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("library.db");
        let server = ServerIdentity {
            server_id: Id::from_bytes([1; 16]),
            public_key: [0; 32],
            name: "hub".to_owned(),
            role: Role::Unassigned,
            library_id: None,
            created_at_ms: 1_000,
        };
        let req = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (store, _) = LibraryStore::create(
            &db_path,
            &server,
            req,
            |_| "{}".to_owned(),
            Arc::new(FixedClock::at(1_000)),
            Arc::new(CountingEntropy::default()),
        )
        .unwrap();

        store
            .write(
                WriteRequest {
                    method: "test.seed",
                    command: None,
                    client: None,
                },
                |write| {
                    write.connection().execute_batch(
                        "INSERT INTO artist_credit (id, display_text, rev)
                           VALUES (1, 'Artist', 1);
                         INSERT INTO entity (id, kind, public_uuid, rev) VALUES
                           (10, 'recording', X'11111111111111111111111111111111', 1),
                           (11, 'recording', X'12121212121212121212121212121212', 1),
                           (20, 'release_group', X'21212121212121212121212121212121', 1),
                           (21, 'release', X'22222222222222222222222222222222', 1),
                           (22, 'release', X'23232323232323232323232323232323', 1),
                           (30, 'track', X'31313131313131313131313131313131', 1),
                           (31, 'track', X'32323232323232323232323232323232', 1);
                         INSERT INTO recording (id, public_uuid, display_title,
                           display_artist_credit_id, rev) VALUES
                           (10, X'11111111111111111111111111111111', 'One', 1, 1),
                           (11, X'12121212121212121212121212121212', 'Two', 1, 1);
                         INSERT INTO release_group (id, public_uuid, rev)
                           VALUES (20, X'21212121212121212121212121212121', 1);
                         INSERT INTO release (id, public_uuid, release_group_id, display_title,
                           display_artist_credit_id, tile_key, listed, rev) VALUES
                           (21, X'22222222222222222222222222222222', 20, 'Rel 1', 1, 20, 1, 1),
                           (22, X'23232323232323232323232323232323', 20, 'Rel 2', 1, -22, 1, 1);
                         INSERT INTO track (id, public_uuid, recording_id, release_id,
                           display_title, display_artist_credit_id, listed, rev) VALUES
                           (30, X'31313131313131313131313131313131', 10, 21, 'One', 1, 1, 1),
                           (31, X'32323232323232323232323232323232', 11, 22, 'Two', 1, 1, 1);",
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();

        let r1 = store
            .commit_history_projection(
                WriteRequest {
                    method: "history.totals",
                    command: None,
                    client: None,
                },
                false,
                InvalidationSet::STATS,
                move |proj| {
                    let conn = proj.connection();
                    let rev = proj.rev();
                    conn.execute(
                        "INSERT INTO listener_recording_state
                           (listener_id, recording_id, plays, last_played_at_ms,
                            last_played_date_ymd, rating, loved_sources, updated_at_revision, rev)
                         VALUES
                           (1, 10, 3, 2000, 20260101, 80, 1, ?1, ?1),
                           (1, 11, 1, 1500, 20260101, NULL, 0, ?1, ?1)",
                        [rev],
                    )?;
                    conn.execute(
                        "INSERT INTO album_play_totals
                           (listener_id, tile_key, plays, last_played_at_ms,
                            last_played_date_ymd, updated_at_revision, rev)
                         VALUES
                           (1, 20, 3, 2000, 20260101, ?1, ?1),
                           (1, -22, 1, 1500, 20260101, ?1, ?1)",
                        [rev],
                    )?;
                    conn.execute(
                        "UPDATE track SET plays = CASE id WHEN 30 THEN 3 ELSE 1 END, rev = ?1",
                        [rev],
                    )?;
                    conn.execute(
                        "UPDATE release SET plays = CASE id WHEN 21 THEN 3 ELSE 1 END, rev = ?1",
                        [rev],
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
        (dir, store, r1.revision)
    }

    #[test]
    fn read_totals_since_rejects_invalid_bounds_and_cursors() {
        let (_dir, store, r1) = seed_totals_store();
        let baseline_rev = u64::try_from(r1).unwrap();
        for params in [
            LinkTotalsSinceParams {
                since_revision: 0,
                cursor: None,
                limit: Some(0),
            },
            LinkTotalsSinceParams {
                since_revision: baseline_rev + 1,
                cursor: None,
                limit: None,
            },
            LinkTotalsSinceParams {
                since_revision: 0,
                cursor: Some("bad".to_owned()),
                limit: Some(1),
            },
            LinkTotalsSinceParams {
                since_revision: 0,
                cursor: Some(format!("{}:0:r:999:1:10", baseline_rev + 1)),
                limit: Some(1),
            },
        ] {
            assert!(matches!(
                store.read(|c| read_totals_since(c, &params)),
                Err(Error::Invalid(_))
            ));
        }

        let p1 = store
            .read_snapshot(|c| {
                read_totals_since(
                    c,
                    &LinkTotalsSinceParams {
                        since_revision: 0,
                        cursor: None,
                        limit: Some(1),
                    },
                )
            })
            .unwrap();
        assert!(matches!(
            store.read(|c| read_totals_since(
                c,
                &LinkTotalsSinceParams {
                    since_revision: 1,
                    cursor: p1.next_cursor,
                    limit: Some(1),
                },
            )),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn read_totals_since_pins_first_page_revision_across_concurrent_writes() {
        let (_dir, store, r1) = seed_totals_store();
        let r1_u64 = u64::try_from(r1).unwrap();

        let p1 = store
            .read_snapshot(|c| {
                read_totals_since(
                    c,
                    &LinkTotalsSinceParams {
                        since_revision: 0,
                        cursor: None,
                        limit: Some(1),
                    },
                )
            })
            .unwrap();
        assert_eq!(p1.library_revision, r1_u64);
        assert_eq!(p1.recordings.len(), 1);
        assert!(p1.albums.is_empty());

        // Concurrent write bumps recording 11 above R1 mid-pagination: remaining
        // pages stay pinned to R1 (`p1.library_revision`), and recording 11's
        // post-R1 update arrives cleanly on the next sync starting from R1.
        let r2 = store
            .commit_history_projection(
                WriteRequest {
                    method: "history.totals",
                    command: None,
                    client: None,
                },
                false,
                InvalidationSet::STATS,
                move |proj| {
                    let conn = proj.connection();
                    let rev = proj.rev();
                    conn.execute(
                        "UPDATE listener_recording_state
                         SET plays = 9, updated_at_revision = ?1, rev = ?1
                         WHERE listener_id = 1 AND recording_id = 11",
                        [rev],
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
        let r2_u64 = u64::try_from(r2.revision).unwrap();
        assert!(r2_u64 > r1_u64);

        let mut cursor = p1.next_cursor;
        let mut all_recs = p1.recordings;
        let mut all_albums = p1.albums;
        let mut page_count = 1;
        while let Some(cur) = cursor.take() {
            let page = store
                .read_snapshot(|c| {
                    read_totals_since(
                        c,
                        &LinkTotalsSinceParams {
                            since_revision: 0,
                            cursor: Some(cur),
                            limit: Some(1),
                        },
                    )
                })
                .unwrap();
            assert_eq!(page.library_revision, r1_u64);
            assert!(page.recordings.len() + page.albums.len() <= 1);
            all_recs.extend(page.recordings);
            all_albums.extend(page.albums);
            cursor = page.next_cursor;
            page_count += 1;
        }
        assert_eq!(all_recs.len(), 1);
        assert_eq!(all_albums.len(), 2);
        assert_eq!(page_count, 3);

        // Next sync from R1 picks up the post-R1 update at R2 cleanly.
        let follow_up = store
            .read_snapshot(|c| {
                read_totals_since(
                    c,
                    &LinkTotalsSinceParams {
                        since_revision: r1_u64,
                        cursor: None,
                        limit: None,
                    },
                )
            })
            .unwrap();
        assert_eq!(follow_up.library_revision, r2_u64);
        assert_eq!(follow_up.recordings.len(), 1);
        assert_eq!(follow_up.recordings[0].play_count, 9);
        assert_eq!(follow_up.recordings[0].updated_at_revision, r2_u64);
        assert!(follow_up.albums.is_empty());
        assert!(follow_up.next_cursor.is_none());
    }
}
