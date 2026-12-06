//! Maintains `listener_recording_state`, `album_play_totals`, `track.plays`,
//! and `release.plays` incrementally for affected keys, and from scratch during
//! full history rebuilds.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_domain::history::Play;
use ritornel_store::HistoryInputs;
use rusqlite::{Connection, OptionalExtension};

use crate::Error;

type PlayAgg = (i64, Option<i64>, Option<i64>);
type ExistingRec = (i64, Option<i64>, Option<i64>, Option<i64>, i64);
type ExistingAlbum = (i64, Option<i64>, Option<i64>);

struct RecSync<'a> {
    listener: i64,
    is_active: bool,
    plays: &'a HashMap<i64, PlayAgg>,
    ratings: &'a HashMap<i64, (Option<i64>, i64)>,
    existing: &'a HashMap<i64, ExistingRec>,
}

/// Recomputes and diffs `listener_recording_state`, `album_play_totals`,
/// `track.plays`, and `release.plays` from scratch for full rebuilds.
pub(crate) fn sync_all(connection: &Connection, rev: i64) -> Result<(), Error> {
    let listeners = all_listeners(connection)?;
    let active = listeners.first().copied();
    for listener in listeners {
        let ratings = ritornel_store::ratings::said_totals(connection, listener, None)?;
        let plays = read_recording_plays(connection, listener, None)?;
        let existing = read_existing_recording_state(connection, listener, None)?;
        let mut keys: BTreeSet<i64> = plays.keys().copied().collect();
        keys.extend(ratings.keys().copied());
        keys.extend(existing.keys().copied());
        let state = RecSync {
            listener,
            is_active: active == Some(listener),
            plays: &plays,
            ratings: &ratings,
            existing: &existing,
        };
        apply_recording_rows(connection, rev, &keys, &state)?;

        let albums = read_album_plays(connection, listener, None)?;
        let existing_albums = read_existing_album_totals(connection, listener, None)?;
        let mut tiles: BTreeSet<i64> = albums.keys().copied().collect();
        tiles.extend(existing_albums.keys().copied());
        apply_album_rows(
            connection,
            rev,
            listener,
            active == Some(listener),
            &tiles,
            &albums,
            &existing_albums,
        )?;
    }
    Ok(())
}

/// Updates `listener_recording_state`, `album_play_totals`, `track.plays`, and
/// `release.plays` strictly for `recordings` of `listener`.
pub(crate) fn sync_for_recordings(
    connection: &Connection,
    rev: i64,
    listener: i64,
    recordings: &[i64],
) -> Result<(), Error> {
    sync_listener_scope(connection, rev, listener, recordings, &[])
}

/// Updates totals for the canonical recordings bound to `items` for `listener`.
pub(crate) fn sync_for_source_items(
    connection: &Connection,
    rev: i64,
    listener: i64,
    items: &[i64],
) -> Result<(), Error> {
    if items.is_empty() {
        return Ok(());
    }
    let json = serde_json::to_string(items)?;
    let mut stmt = connection.prepare_cached(
        "SELECT DISTINCT coalesce(s.successor_id, a.recording_id)
         FROM placement a
         LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
         WHERE a.source_item_id IN (SELECT value FROM json_each(?1))",
    )?;
    let recs: Vec<i64> = stmt
        .query_map([json], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    sync_for_recordings(connection, rev, listener, &recs)
}

/// Updates totals incrementally for plays dropped (`extra_keys`) and written
/// (`plays`).
pub(crate) fn sync_for_plays(
    connection: &Connection,
    rev: i64,
    extra_keys: &[(i64, i64)],
    plays: &[Play],
) -> Result<(), Error> {
    let mut by_listener: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for &(listener, rec) in extra_keys {
        by_listener.entry(listener).or_default().push(rec);
    }
    for play in plays {
        if let Some(rec) = play.recording {
            by_listener
                .entry(play.listener.raw())
                .or_default()
                .push(rec.raw());
        }
    }
    for (listener, recs) in by_listener {
        sync_listener_scope(connection, rev, listener, &recs, &[])?;
    }
    Ok(())
}

/// Updates totals for catalog changes described by `inputs` (and any plays
/// touched by `rebind_items` in `extra_keys`).
pub(crate) fn sync_for_catalog_change(
    connection: &Connection,
    rev: i64,
    extra_keys: &[(i64, i64)],
    inputs: Option<&HistoryInputs>,
) -> Result<(), Error> {
    let Some(inputs) = inputs.filter(|i| !i.everything) else {
        return sync_all(connection, rev);
    };
    let mut shared_recs = BTreeSet::new();
    let mut tiles = BTreeSet::new();
    if !inputs.source_items.is_empty() {
        let json = serde_json::to_string(&inputs.source_items)?;
        let mut stmt = connection.prepare_cached(
            "SELECT DISTINCT coalesce(s.successor_id, a.recording_id)
             FROM placement a
             LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
             WHERE a.source_item_id IN (SELECT value FROM json_each(?1))",
        )?;
        for row in stmt.query_map([json], |r| r.get::<_, i64>(0))? {
            shared_recs.insert(row?);
        }
    }
    if !inputs.entities.is_empty() {
        let json = serde_json::to_string(&inputs.entities)?;
        let mut rec_stmt = connection.prepare_cached(
            "SELECT r.id FROM recording r WHERE r.id IN (SELECT value FROM json_each(?1))
             UNION
             SELECT coalesce(s.successor_id, t.recording_id)
             FROM track t
             LEFT JOIN entity_successor s ON s.entity_id = t.recording_id
             WHERE t.id IN (SELECT value FROM json_each(?1))
                OR t.release_id IN (SELECT value FROM json_each(?1))
             UNION
             SELECT coalesce(s.successor_id, t.recording_id)
             FROM release rel
             JOIN track t ON t.release_id = rel.id
             LEFT JOIN entity_successor s ON s.entity_id = t.recording_id
             WHERE rel.release_group_id IN (SELECT value FROM json_each(?1))",
        )?;
        for row in rec_stmt.query_map([&json], |r| r.get::<_, i64>(0))? {
            shared_recs.insert(row?);
        }
        let mut tile_stmt = connection.prepare_cached(
            "SELECT rel.tile_key, rel.release_group_id, -rel.id
             FROM release rel
             WHERE rel.id IN (SELECT value FROM json_each(?1))
                OR rel.release_group_id IN (SELECT value FROM json_each(?1))",
        )?;
        for row in tile_stmt.query_map([&json], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })? {
            let (tk, gid, neg_id) = row?;
            tiles.extend(tk);
            tiles.insert(gid);
            tiles.insert(neg_id);
        }
        tiles.extend(inputs.entities.iter().copied());
        tiles.extend(inputs.entities.iter().map(|id| -id));
    }
    let mut per_listener: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for &(listener, rec) in extra_keys {
        per_listener.entry(listener).or_default().push(rec);
    }
    let listeners = all_listeners(connection)?;
    let shared_vec: Vec<i64> = shared_recs.into_iter().collect();
    let tile_vec: Vec<i64> = tiles.into_iter().collect();
    for listener in listeners {
        let mut recs = per_listener.remove(&listener).unwrap_or_default();
        recs.extend(shared_vec.iter().copied());
        sync_listener_scope(connection, rev, listener, &recs, &tile_vec)?;
    }
    for (listener, recs) in per_listener {
        sync_listener_scope(connection, rev, listener, &recs, &tile_vec)?;
    }
    Ok(())
}

fn sync_listener_scope(
    connection: &Connection,
    rev: i64,
    listener: i64,
    recordings: &[i64],
    extra_tiles: &[i64],
) -> Result<(), Error> {
    let mut rec_set: BTreeSet<i64> = recordings.iter().copied().collect();
    if rec_set.is_empty() && extra_tiles.is_empty() {
        return Ok(());
    }
    let rec_list: Vec<i64> = rec_set.iter().copied().collect();
    let is_active = active_listener(connection)? == Some(listener);

    let mut tiles: BTreeSet<i64> = extra_tiles.iter().copied().collect();
    if !rec_list.is_empty() {
        let json = serde_json::to_string(&rec_list)?;
        let ratings = ritornel_store::ratings::said_totals(connection, listener, Some(&rec_list))?;
        let plays = read_recording_plays(connection, listener, Some(&json))?;
        let existing = read_existing_recording_state(connection, listener, Some(&json))?;
        rec_set.extend(existing.keys().copied());
        let state = RecSync {
            listener,
            is_active,
            plays: &plays,
            ratings: &ratings,
            existing: &existing,
        };
        apply_recording_rows(connection, rev, &rec_set, &state)?;
        let track_recs = expand_track_recordings(connection, &rec_list)?;
        let track_json = serde_json::to_string(&track_recs)?;
        let mut stmt = connection.prepare_cached(
            "SELECT DISTINCT rel.tile_key
             FROM track ta
             JOIN release rel ON rel.id = ta.release_id
             WHERE ta.filed_title IS NOT NULL AND rel.tile_key IS NOT NULL
               AND ta.recording_id IN (SELECT value FROM json_each(?1))",
        )?;
        for row in stmt.query_map([track_json], |r| r.get::<_, i64>(0))? {
            tiles.insert(row?);
        }
    }

    if !tiles.is_empty() {
        let tile_list: Vec<i64> = tiles.iter().copied().collect();
        let tile_json = serde_json::to_string(&tile_list)?;
        let albums = read_album_plays(connection, listener, Some(&tile_json))?;
        let existing = read_existing_album_totals(connection, listener, Some(&tile_json))?;
        apply_album_rows(
            connection, rev, listener, is_active, &tiles, &albums, &existing,
        )?;
    }
    Ok(())
}

fn expand_track_recordings(connection: &Connection, recordings: &[i64]) -> Result<Vec<i64>, Error> {
    let json = serde_json::to_string(recordings)?;
    let mut set: BTreeSet<i64> = recordings.iter().copied().collect();
    let mut stmt = connection.prepare_cached(
        "SELECT entity_id FROM entity_successor
         WHERE kind = 'recording' AND successor_id IN (SELECT value FROM json_each(?1))",
    )?;
    for row in stmt.query_map([json], |r| r.get::<_, i64>(0))? {
        set.insert(row?);
    }
    Ok(set.into_iter().collect())
}

fn all_listeners(connection: &Connection) -> Result<Vec<i64>, Error> {
    let mut stmt = connection.prepare_cached(
        "SELECT id FROM listener
         UNION SELECT DISTINCT listener_id FROM play_event
         UNION SELECT DISTINCT listener_id FROM listener_recording_state
         UNION SELECT DISTINCT listener_id FROM album_play_totals
         ORDER BY 1",
    )?;
    Ok(stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

fn active_listener(connection: &Connection) -> Result<Option<i64>, Error> {
    Ok(connection
        .prepare_cached("SELECT min(id) FROM listener")?
        .query_row([], |r| r.get(0))
        .optional()?
        .flatten())
}

fn read_recording_plays(
    connection: &Connection,
    listener: i64,
    rec_json: Option<&str>,
) -> Result<HashMap<i64, PlayAgg>, Error> {
    let sql = if rec_json.is_some() {
        "SELECT pe.recording_id, count(*), max(pe.event_at_ms),
                (SELECT p2.local_date_ymd FROM play_event p2
                 WHERE p2.listener_id = ?1 AND p2.recording_id = pe.recording_id
                   AND p2.counts = 1 AND p2.excluded = 0 AND p2.event_at_ms IS NOT NULL
                 ORDER BY p2.event_at_ms DESC, p2.local_date_ymd IS NULL, p2.id DESC
                 LIMIT 1)
         FROM play_event pe
         WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0
           AND pe.recording_id IN (SELECT value FROM json_each(?2))
         GROUP BY pe.recording_id"
    } else {
        "SELECT pe.recording_id, count(*), max(pe.event_at_ms),
                (SELECT p2.local_date_ymd FROM play_event p2
                 WHERE p2.listener_id = ?1 AND p2.recording_id = pe.recording_id
                   AND p2.counts = 1 AND p2.excluded = 0 AND p2.event_at_ms IS NOT NULL
                 ORDER BY p2.event_at_ms DESC, p2.local_date_ymd IS NULL, p2.id DESC
                 LIMIT 1)
         FROM play_event pe
         WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0
           AND pe.recording_id IS NOT NULL
         GROUP BY pe.recording_id"
    };
    let mut stmt = connection.prepare_cached(sql)?;
    let map_row = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)));
    if let Some(json) = rec_json {
        Ok(stmt
            .query_map((listener, json), map_row)?
            .collect::<Result<_, _>>()?)
    } else {
        Ok(stmt
            .query_map([listener], map_row)?
            .collect::<Result<_, _>>()?)
    }
}

fn read_existing_recording_state(
    connection: &Connection,
    listener: i64,
    rec_json: Option<&str>,
) -> Result<HashMap<i64, ExistingRec>, Error> {
    let sql = if rec_json.is_some() {
        "SELECT recording_id, plays, last_played_at_ms, last_played_date_ymd,
                rating, loved_sources
         FROM listener_recording_state
         WHERE listener_id = ?1 AND recording_id IN (SELECT value FROM json_each(?2))"
    } else {
        "SELECT recording_id, plays, last_played_at_ms, last_played_date_ymd,
                rating, loved_sources
         FROM listener_recording_state WHERE listener_id = ?1"
    };
    let mut stmt = connection.prepare_cached(sql)?;
    let map_row = |r: &rusqlite::Row<'_>| {
        Ok((
            r.get(0)?,
            (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
        ))
    };
    if let Some(json) = rec_json {
        Ok(stmt
            .query_map((listener, json), map_row)?
            .collect::<Result<_, _>>()?)
    } else {
        Ok(stmt
            .query_map([listener], map_row)?
            .collect::<Result<_, _>>()?)
    }
}

fn apply_recording_rows(
    connection: &Connection,
    rev: i64,
    keys: &BTreeSet<i64>,
    state: &RecSync<'_>,
) -> Result<(), Error> {
    let mut upsert = connection.prepare_cached(
        "INSERT INTO listener_recording_state
           (listener_id, recording_id, plays, last_played_at_ms, last_played_date_ymd,
            rating, loved_sources, updated_at_revision, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
         ON CONFLICT (listener_id, recording_id) DO UPDATE SET
           plays = excluded.plays,
           last_played_at_ms = excluded.last_played_at_ms,
           last_played_date_ymd = excluded.last_played_date_ymd,
           rating = excluded.rating,
           loved_sources = excluded.loved_sources,
           updated_at_revision = excluded.updated_at_revision,
           rev = excluded.rev",
    )?;
    let mut upd_track = connection.prepare_cached(
        "UPDATE track SET plays = ?2
         WHERE plays IS NOT ?2
           AND (recording_id = ?1
             OR recording_id IN (
               SELECT entity_id FROM entity_successor
               WHERE kind = 'recording' AND successor_id = ?1
             ))",
    )?;
    for &rec in keys {
        let (count, last_at, last_date) = state.plays.get(&rec).copied().unwrap_or((0, None, None));
        let (rating, loved_sources) = state.ratings.get(&rec).copied().unwrap_or((None, 0));
        let desired = (count, last_at, last_date, rating, loved_sources);
        let prev = state.existing.get(&rec).copied();
        if prev.is_none() && desired == (0, None, None, None, 0) {
            continue;
        }
        if prev != Some(desired) {
            upsert.execute((
                state.listener,
                rec,
                count,
                last_at,
                last_date,
                rating,
                loved_sources,
                rev,
            ))?;
        }
        if state.is_active {
            upd_track.execute((rec, count))?;
        }
    }
    Ok(())
}

fn read_album_plays(
    connection: &Connection,
    listener: i64,
    tile_json: Option<&str>,
) -> Result<HashMap<i64, PlayAgg>, Error> {
    let sql = if tile_json.is_some() {
        "WITH tile_plays AS (
           SELECT DISTINCT rel.tile_key, pe.id AS play_id, pe.event_at_ms, pe.local_date_ymd
           FROM release rel
           JOIN track ta ON ta.release_id = rel.id AND ta.filed_title IS NOT NULL
           LEFT JOIN entity_successor sr
             ON sr.entity_id = ta.recording_id AND sr.kind = 'recording'
           JOIN play_event pe ON pe.listener_id = ?1
             AND pe.recording_id = coalesce(sr.successor_id, ta.recording_id)
             AND pe.counts = 1 AND pe.excluded = 0
           WHERE rel.tile_key IN (SELECT value FROM json_each(?2))
         ),
         ranked AS (
           SELECT tile_key, event_at_ms, local_date_ymd,
                  row_number() OVER (
                    PARTITION BY tile_key
                    ORDER BY event_at_ms IS NULL, event_at_ms DESC,
                             local_date_ymd IS NULL, play_id DESC
                  ) AS rn
           FROM tile_plays
         ),
         agg AS (
           SELECT tile_key, count(*) AS plays, max(event_at_ms) AS last_at
           FROM tile_plays GROUP BY tile_key
         )
         SELECT a.tile_key, a.plays, a.last_at, r.local_date_ymd
         FROM agg a
         LEFT JOIN ranked r
           ON r.tile_key = a.tile_key AND r.rn = 1 AND r.event_at_ms IS NOT NULL"
    } else {
        "WITH tile_plays AS (
           SELECT DISTINCT rel.tile_key, pe.id AS play_id, pe.event_at_ms, pe.local_date_ymd
           FROM play_event pe
           JOIN track ta ON ta.filed_title IS NOT NULL
             AND (ta.recording_id = pe.recording_id
               OR ta.recording_id IN (
                 SELECT entity_id FROM entity_successor
                 WHERE kind = 'recording' AND successor_id = pe.recording_id
               ))
           JOIN release rel ON rel.id = ta.release_id AND rel.tile_key IS NOT NULL
           WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0
             AND pe.recording_id IS NOT NULL
         ),
         ranked AS (
           SELECT tile_key, event_at_ms, local_date_ymd,
                  row_number() OVER (
                    PARTITION BY tile_key
                    ORDER BY event_at_ms IS NULL, event_at_ms DESC,
                             local_date_ymd IS NULL, play_id DESC
                  ) AS rn
           FROM tile_plays
         ),
         agg AS (
           SELECT tile_key, count(*) AS plays, max(event_at_ms) AS last_at
           FROM tile_plays GROUP BY tile_key
         )
         SELECT a.tile_key, a.plays, a.last_at, r.local_date_ymd
         FROM agg a
         LEFT JOIN ranked r
           ON r.tile_key = a.tile_key AND r.rn = 1 AND r.event_at_ms IS NOT NULL"
    };
    let mut stmt = connection.prepare_cached(sql)?;
    let map_row = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)));
    if let Some(json) = tile_json {
        Ok(stmt
            .query_map((listener, json), map_row)?
            .collect::<Result<_, _>>()?)
    } else {
        Ok(stmt
            .query_map([listener], map_row)?
            .collect::<Result<_, _>>()?)
    }
}

fn read_existing_album_totals(
    connection: &Connection,
    listener: i64,
    tile_json: Option<&str>,
) -> Result<HashMap<i64, ExistingAlbum>, Error> {
    let sql = if tile_json.is_some() {
        "SELECT tile_key, plays, last_played_at_ms, last_played_date_ymd
         FROM album_play_totals
         WHERE listener_id = ?1 AND tile_key IN (SELECT value FROM json_each(?2))"
    } else {
        "SELECT tile_key, plays, last_played_at_ms, last_played_date_ymd
         FROM album_play_totals WHERE listener_id = ?1"
    };
    let mut stmt = connection.prepare_cached(sql)?;
    let map_row = |r: &rusqlite::Row<'_>| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)));
    if let Some(json) = tile_json {
        Ok(stmt
            .query_map((listener, json), map_row)?
            .collect::<Result<_, _>>()?)
    } else {
        Ok(stmt
            .query_map([listener], map_row)?
            .collect::<Result<_, _>>()?)
    }
}

fn apply_album_rows(
    connection: &Connection,
    rev: i64,
    listener: i64,
    is_active: bool,
    tiles: &BTreeSet<i64>,
    albums: &HashMap<i64, PlayAgg>,
    existing: &HashMap<i64, ExistingAlbum>,
) -> Result<(), Error> {
    let mut upsert = connection.prepare_cached(
        "INSERT INTO album_play_totals
           (listener_id, tile_key, plays, last_played_at_ms, last_played_date_ymd,
            updated_at_revision, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT (listener_id, tile_key) DO UPDATE SET
           plays = excluded.plays,
           last_played_at_ms = excluded.last_played_at_ms,
           last_played_date_ymd = excluded.last_played_date_ymd,
           updated_at_revision = excluded.updated_at_revision,
           rev = excluded.rev",
    )?;
    let mut upd_release = connection
        .prepare_cached("UPDATE release SET plays = ?2 WHERE tile_key = ?1 AND plays IS NOT ?2")?;
    for &tk in tiles {
        let desired = albums.get(&tk).copied().unwrap_or((0, None, None));
        let prev = existing.get(&tk).copied();
        if prev.is_none() && desired == (0, None, None) {
            continue;
        }
        if prev != Some(desired) {
            upsert.execute((listener, tk, desired.0, desired.1, desired.2, rev))?;
        }
        if is_active {
            upd_release.execute((tk, desired.0))?;
        }
    }
    Ok(())
}
