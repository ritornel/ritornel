//! Maintains `listener_recording_state`, `album_play_totals`, `track.plays`,
//! and `release.plays` incrementally for affected keys, and from scratch during
//! full history rebuilds.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_domain::history::Play;
use ritornel_store::{HistoryInputs, InvalidationSet};
use rusqlite::Connection;

use crate::Error;

type PlayAgg = (i64, Option<i64>, Option<i64>);
type ExistingRec = (i64, Option<i64>, Option<i64>, Option<i64>, i64);
type ExistingAlbum = (i64, Option<i64>, Option<i64>);

/// Recomputes and diffs `listener_recording_state`, `album_play_totals`,
/// `track.plays`, and `release.plays` from scratch for full rebuilds,
/// returning what changed of what recordings show.
pub(crate) fn sync_all(connection: &Connection, rev: i64) -> Result<InvalidationSet, Error> {
    let listeners = all_listeners(connection)?;
    let active = listeners.first().copied();
    let live_tiles: BTreeSet<i64> = connection
        .prepare_cached("SELECT DISTINCT tile_key FROM release WHERE tile_key IS NOT NULL")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<Result<_, _>>()?;
    let mut changed = InvalidationSet::NONE;
    for listener in listeners {
        changed |= sync_listener_with(
            connection,
            rev,
            listener,
            active == Some(listener),
            None,
            &live_tiles,
        )?;
    }
    let reset = if let Some(active_id) = active {
        connection.execute(
            "UPDATE track SET plays = 0, rev = ?2
             WHERE plays > 0
               AND NOT EXISTS (
                 SELECT 1 FROM listener_recording_state lrs
                 WHERE lrs.listener_id = ?1
                   AND lrs.recording_id = coalesce(
                     (SELECT successor_id FROM entity_successor
                      WHERE entity_id = track.recording_id AND kind = 'recording'),
                     track.recording_id
                   )
                   AND lrs.plays > 0
               )",
            (active_id, rev),
        )?
    } else {
        connection.execute(
            "UPDATE track SET plays = 0, rev = ?1 WHERE plays > 0",
            [rev],
        )?
    };
    if reset > 0 {
        changed |= InvalidationSet::STATS;
    }
    Ok(changed)
}

/// Updates `listener_recording_state`, `album_play_totals`, `track.plays`, and
/// `release.plays` strictly for `recordings` of `listener`.
pub(crate) fn sync_for_recordings(
    connection: &Connection,
    rev: i64,
    listener: i64,
    recordings: &[i64],
) -> Result<(), Error> {
    sync_listener_scope(connection, rev, listener, recordings, &[])?;
    Ok(())
}

fn source_items_recordings(connection: &Connection, items: &[i64]) -> Result<Vec<i64>, Error> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let json = serde_json::to_string(items)?;
    let mut stmt = connection.prepare_cached(
        "SELECT DISTINCT coalesce(s.successor_id, a.recording_id)
         FROM placement a
         LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
         WHERE a.source_item_id IN (SELECT value FROM json_each(?1))",
    )?;
    Ok(stmt
        .query_map([json], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// Updates totals for the canonical recordings bound to `items` for `listener`.
pub(crate) fn sync_for_source_items(
    connection: &Connection,
    rev: i64,
    listener: i64,
    items: &[i64],
) -> Result<(), Error> {
    let recs = source_items_recordings(connection, items)?;
    sync_for_recordings(connection, rev, listener, &recs)
}

/// Updates totals incrementally for plays dropped (`extra_keys`) and written
/// (`plays`), returning what changed of what recordings show.
pub(crate) fn sync_for_plays(
    connection: &Connection,
    rev: i64,
    extra_keys: &[(i64, i64)],
    plays: &[Play],
) -> Result<InvalidationSet, Error> {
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
    let mut changed = InvalidationSet::NONE;
    for (listener, recs) in by_listener {
        changed |= sync_listener_scope(connection, rev, listener, &recs, &[])?;
    }
    Ok(changed)
}

/// Updates totals for catalog changes described by `inputs`, returning what
/// changed of what recordings show.
pub(crate) fn sync_for_catalog_change(
    connection: &Connection,
    rev: i64,
    inputs: Option<&HistoryInputs>,
) -> Result<InvalidationSet, Error> {
    let Some(inputs) = inputs.filter(|i| !i.everything) else {
        return sync_all(connection, rev);
    };
    let mut shared_recs: BTreeSet<i64> = source_items_recordings(connection, &inputs.source_items)?
        .into_iter()
        .collect();
    let mut tiles = BTreeSet::new();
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
                OR rel.release_group_id IN (SELECT value FROM json_each(?1))
                OR rel.id IN (
                  SELECT t.release_id FROM track t
                  WHERE t.id IN (SELECT value FROM json_each(?1)) AND t.release_id IS NOT NULL
                )",
        )?;
        for row in tile_stmt.query_map([&json], |r| {
            Ok((r.get::<_, Option<i64>>(0)?, r.get(1)?, r.get(2)?))
        })? {
            let (tk, gid, neg_id): (Option<i64>, i64, i64) = row?;
            tiles.extend(tk.into_iter().chain([gid, neg_id]));
        }
    }
    let shared_vec: Vec<i64> = shared_recs.into_iter().collect();
    let tile_vec: Vec<i64> = tiles.into_iter().collect();
    let mut changed = InvalidationSet::NONE;
    for listener in all_listeners(connection)? {
        changed |= sync_listener_scope(connection, rev, listener, &shared_vec, &tile_vec)?;
    }
    Ok(changed)
}

fn sync_listener_scope(
    connection: &Connection,
    rev: i64,
    listener: i64,
    recordings: &[i64],
    extra_tiles: &[i64],
) -> Result<InvalidationSet, Error> {
    let rec_set: BTreeSet<i64> = recordings.iter().copied().collect();
    if rec_set.is_empty() && extra_tiles.is_empty() {
        return Ok(InvalidationSet::NONE);
    }
    let rec_list: Vec<i64> = rec_set.into_iter().collect();
    let active: Option<i64> = connection
        .prepare_cached("SELECT min(id) FROM listener")?
        .query_row([], |r| r.get(0))?;
    let extra: BTreeSet<i64> = extra_tiles.iter().copied().collect();
    sync_listener_with(
        connection,
        rev,
        listener,
        active == Some(listener),
        Some(&rec_list),
        &extra,
    )
}

pub(crate) const AFFECTED_TILES_SQL: &str = "SELECT DISTINCT rel.tile_key
 FROM (
   SELECT value AS rec_id FROM json_each(?1)
   UNION
   SELECT entity_id FROM entity_successor
   WHERE kind = 'recording' AND successor_id IN (SELECT value FROM json_each(?1))
 ) r
 CROSS JOIN track ta ON ta.recording_id = r.rec_id
 CROSS JOIN release rel ON rel.id = ta.release_id
 WHERE ta.filed_title IS NOT NULL AND rel.tile_key IS NOT NULL";

fn sync_listener_with(
    connection: &Connection,
    rev: i64,
    listener: i64,
    is_active: bool,
    scoped_recs: Option<&[i64]>,
    base_tiles: &BTreeSet<i64>,
) -> Result<InvalidationSet, Error> {
    let mut tiles = base_tiles.clone();
    let mut changed = InvalidationSet::NONE;
    if scoped_recs.is_none_or(|r| !r.is_empty()) {
        let rec_json = scoped_recs.map(serde_json::to_string).transpose()?;
        let ratings = ritornel_store::ratings::said_totals(connection, listener, scoped_recs)?;
        let plays = read_recording_plays(connection, listener, rec_json.as_deref())?;
        let rec_filter = rec_json.as_deref().map_or(
            "",
            |_| "AND recording_id IN (SELECT value FROM json_each(?2))",
        );
        let existing: HashMap<i64, ExistingRec> = query_listener_map(
            connection,
            &format!(
                "SELECT recording_id, plays, last_played_at_ms, last_played_date_ymd,
                        rating, loved_sources
                 FROM listener_recording_state WHERE listener_id = ?1 {rec_filter}"
            ),
            listener,
            rec_json.as_deref(),
            |r| {
                Ok((
                    r.get(0)?,
                    (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
                ))
            },
        )?;
        let mut rec_set: BTreeSet<i64> = scoped_recs
            .map(|r| r.iter().copied().collect())
            .unwrap_or_else(|| plays.keys().chain(ratings.keys()).copied().collect());
        rec_set.extend(existing.keys().copied());
        changed = apply_recording_rows(
            connection,
            rev,
            (listener, is_active),
            &rec_set,
            &plays,
            &ratings,
            &existing,
        )?;
        if let Some(json) = rec_json.as_deref() {
            let mut stmt = connection.prepare_cached(AFFECTED_TILES_SQL)?;
            for row in stmt.query_map([json], |r| r.get::<_, i64>(0))? {
                tiles.insert(row?);
            }
        }
    }

    if scoped_recs.is_none() || !tiles.is_empty() {
        let tile_json = scoped_recs
            .is_some()
            .then(|| serde_json::to_string(&tiles.iter().copied().collect::<Vec<_>>()))
            .transpose()?;
        let albums = read_album_plays(connection, listener, tile_json.as_deref())?;
        let existing: HashMap<i64, ExistingAlbum> = query_listener_map(
            connection,
            &format!(
                "SELECT tile_key, plays, last_played_at_ms, last_played_date_ymd
                 FROM album_play_totals WHERE listener_id = ?1 {}",
                tile_json
                    .as_deref()
                    .map_or("", |_| "AND tile_key IN (SELECT value FROM json_each(?2))")
            ),
            listener,
            tile_json.as_deref(),
            |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))),
        )?;
        if scoped_recs.is_none() {
            tiles.extend(albums.keys().chain(existing.keys()).copied());
        }
        changed |= apply_album_rows(
            connection, rev, listener, is_active, &tiles, &albums, &existing,
        )?;
    }
    Ok(changed)
}

fn all_listeners(connection: &Connection) -> Result<Vec<i64>, Error> {
    let sql = "SELECT id FROM listener UNION SELECT DISTINCT listener_id FROM play_event
               UNION SELECT DISTINCT listener_id FROM listener_recording_state
               UNION SELECT DISTINCT listener_id FROM album_play_totals ORDER BY 1";
    Ok(connection
        .prepare_cached(sql)?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

fn query_listener_map<V>(
    connection: &Connection,
    sql: &str,
    listener: i64,
    scope_json: Option<&str>,
    mut map_row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<(i64, V)>,
) -> Result<HashMap<i64, V>, Error> {
    let mut stmt = connection.prepare_cached(sql)?;
    if let Some(json) = scope_json {
        return Ok(stmt
            .query_map((listener, json), &mut map_row)?
            .collect::<Result<_, _>>()?);
    }
    Ok(stmt
        .query_map([listener], &mut map_row)?
        .collect::<Result<_, _>>()?)
}

fn read_recording_plays(
    connection: &Connection,
    listener: i64,
    rec_json: Option<&str>,
) -> Result<HashMap<i64, PlayAgg>, Error> {
    let filter = if rec_json.is_some() {
        "AND pe.recording_id IN (SELECT value FROM json_each(?2))"
    } else {
        "AND pe.recording_id IS NOT NULL"
    };
    let sql = format!(
        "SELECT pe.recording_id, count(*), max(pe.event_at_ms),
                (SELECT p2.local_date_ymd FROM play_event p2
                 WHERE p2.listener_id = ?1 AND p2.recording_id = pe.recording_id
                   AND p2.counts = 1 AND p2.excluded = 0 AND p2.event_at_ms IS NOT NULL
                 ORDER BY p2.event_at_ms DESC, p2.local_date_ymd IS NULL, p2.id DESC
                 LIMIT 1)
         FROM play_event pe
         WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 {filter}
         GROUP BY pe.recording_id"
    );
    query_listener_map(connection, &sql, listener, rec_json, |r| {
        Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
    })
}

fn apply_recording_rows(
    connection: &Connection,
    rev: i64,
    (listener, is_active): (i64, bool),
    keys: &BTreeSet<i64>,
    plays: &HashMap<i64, PlayAgg>,
    ratings: &HashMap<i64, (Option<i64>, i64)>,
    existing: &HashMap<i64, ExistingRec>,
) -> Result<InvalidationSet, Error> {
    let mut changed = InvalidationSet::NONE;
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
        "UPDATE track SET plays = ?2, rev = ?3
         WHERE plays IS NOT ?2
           AND NOT EXISTS (
             SELECT 1 FROM entity_successor
             WHERE kind = 'recording' AND entity_id = ?1
           )
           AND (recording_id = ?1
             OR recording_id IN (
               SELECT entity_id FROM entity_successor
               WHERE kind = 'recording' AND successor_id = ?1
             ))",
    )?;
    for &rec in keys {
        let (count, last_at, last_date) = plays.get(&rec).copied().unwrap_or((0, None, None));
        let (rating, loved_sources) = ratings.get(&rec).copied().unwrap_or((None, 0));
        let desired = (count, last_at, last_date, rating, loved_sources);
        let prev = existing.get(&rec).copied();
        if prev.is_none() && desired == (0, None, None, None, 0) {
            continue;
        }
        let (was_played, was_said) = prev.map_or(((0, None, None), (None, 0)), |p| {
            ((p.0, p.1, p.2), (p.3, p.4))
        });
        if was_played != (count, last_at, last_date) {
            changed |= InvalidationSet::STATS;
        }
        if was_said != (rating, loved_sources) {
            changed |= InvalidationSet::RATINGS;
        }
        if prev != Some(desired) {
            upsert.execute((
                listener,
                rec,
                count,
                last_at,
                last_date,
                rating,
                loved_sources,
                rev,
            ))?;
        }
        if is_active && upd_track.execute((rec, count, rev))? > 0 {
            changed |= InvalidationSet::STATS;
        }
    }
    Ok(changed)
}

pub(crate) fn album_plays_sql(scoped: bool) -> String {
    let tile_plays = if scoped {
        "SELECT DISTINCT rel.tile_key, pe.id AS play_id, pe.event_at_ms, pe.local_date_ymd
         FROM release rel
         JOIN track ta ON ta.release_id = rel.id AND ta.filed_title IS NOT NULL
         LEFT JOIN entity_successor sr
           ON sr.entity_id = ta.recording_id AND sr.kind = 'recording'
         JOIN play_event pe ON pe.listener_id = ?1
           AND pe.recording_id = coalesce(sr.successor_id, ta.recording_id)
           AND pe.counts = 1 AND pe.excluded = 0
         WHERE rel.tile_key IN (SELECT value FROM json_each(?2))"
    } else {
        "SELECT DISTINCT rt.tile_key, pe.id AS play_id, pe.event_at_ms, pe.local_date_ymd
         FROM (
           SELECT DISTINCT coalesce(sr.successor_id, ta.recording_id) AS rec_id, rel.tile_key
           FROM track ta
           JOIN release rel ON rel.id = ta.release_id
           LEFT JOIN entity_successor sr
             ON sr.entity_id = ta.recording_id AND sr.kind = 'recording'
           WHERE ta.filed_title IS NOT NULL AND rel.tile_key IS NOT NULL
         ) rt
         CROSS JOIN play_event pe
           ON pe.listener_id = ?1
          AND pe.recording_id = rt.rec_id
          AND pe.counts = 1
          AND pe.excluded = 0"
    };
    format!(
        "WITH tile_plays AS ({tile_plays}),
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
    )
}

fn read_album_plays(
    connection: &Connection,
    listener: i64,
    tile_json: Option<&str>,
) -> Result<HashMap<i64, PlayAgg>, Error> {
    let sql = album_plays_sql(tile_json.is_some());
    query_listener_map(connection, &sql, listener, tile_json, |r| {
        Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?)))
    })
}

fn apply_album_rows(
    connection: &Connection,
    rev: i64,
    listener: i64,
    is_active: bool,
    tiles: &BTreeSet<i64>,
    albums: &HashMap<i64, PlayAgg>,
    existing: &HashMap<i64, ExistingAlbum>,
) -> Result<InvalidationSet, Error> {
    let mut changed = InvalidationSet::NONE;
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
    let mut upd_release = connection.prepare_cached(
        "UPDATE release SET plays = ?2, rev = ?3 WHERE tile_key = ?1 AND plays IS NOT ?2",
    )?;
    for &tk in tiles {
        let desired = albums.get(&tk).copied().unwrap_or((0, None, None));
        if is_active && upd_release.execute((tk, desired.0, rev))? > 0 {
            changed |= InvalidationSet::STATS;
        }
        let prev = existing.get(&tk).copied();
        if prev.is_none() && desired == (0, None, None) {
            continue;
        }
        if prev != Some(desired) {
            upsert.execute((listener, tk, desired.0, desired.1, desired.2, rev))?;
            changed |= InvalidationSet::STATS;
        }
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FixedClock;

    #[test]
    fn sync_all_ignores_higher_id_merged_recording_tombstone() {
        let mut conn = Connection::open_in_memory().unwrap();
        ritornel_store::migrate::run(
            &mut conn,
            ritornel_store::migrate::LIBRARY,
            &FixedClock::at(0),
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO library_revision (rev, committed_at_ms, method) VALUES (1, 100, 'test');
             INSERT INTO listener (id, public_uuid, name, zone_periods_json, rev)
               VALUES (1, randomblob(16), 'me', '[]', 1);
             INSERT INTO entity (id, kind, public_uuid, rev)
               VALUES (10, 'recording', randomblob(16), 1),
                      (11, 'recording', randomblob(16), 1),
                      (20, 'release_group', randomblob(16), 1),
                      (21, 'release', randomblob(16), 1),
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
               (id, public_uuid, recording_id, release_id, listed, plays, filed_title, rev)
               VALUES (31, randomblob(16), 11, 21, 1, 0, 'song', 1);
             INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
               VALUES (1, randomblob(16), 'import', 'lastfm', 1);
             INSERT INTO play_event
               (id, public_uuid, listener_id, recording_id, event_at_ms, time_anchor, clock_basis,
                zone_basis, calendar_basis, evidence_class, outcome, counts, count_basis,
                play_rule_version, grouper_version, excluded, is_ours, rev)
               VALUES (1, randomblob(16), 1, 10, 1000, 'start', 'source_utc', 'none', 'none',
                       'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 0, 1),
                      (2, randomblob(16), 1, 10, 2000, 'start', 'source_utc', 'none', 'none',
                       'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 0, 1);
             INSERT INTO listener_recording_state
               (listener_id, recording_id, plays, loved_sources, updated_at_revision, rev)
               VALUES (1, 11, 0, 0, 1, 1);",
        )
        .unwrap();
        sync_all(&conn, 2).unwrap();
        let plays: i64 = conn
            .query_row("SELECT plays FROM track WHERE id = 31", [], |r| r.get(0))
            .unwrap();
        assert_eq!(plays, 2);
    }

    #[test]
    fn sync_all_resets_track_plays_when_merge_undone() {
        let mut conn = Connection::open_in_memory().unwrap();
        ritornel_store::migrate::run(
            &mut conn,
            ritornel_store::migrate::LIBRARY,
            &FixedClock::at(0),
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO library_revision (rev, committed_at_ms, method) VALUES (1, 100, 'test');
             INSERT INTO listener (id, public_uuid, name, zone_periods_json, rev)
               VALUES (1, randomblob(16), 'me', '[]', 1);
             INSERT INTO entity (id, kind, public_uuid, rev)
               VALUES (10, 'recording', randomblob(16), 1),
                      (11, 'recording', randomblob(16), 1),
                      (20, 'release_group', randomblob(16), 1),
                      (21, 'release', randomblob(16), 1),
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
               (id, public_uuid, recording_id, release_id, listed, plays, filed_title, rev)
               VALUES (31, randomblob(16), 11, 21, 1, 0, 'song', 1);
             INSERT INTO history_endpoint (id, public_uuid, kind, name, rev)
               VALUES (1, randomblob(16), 'import', 'lastfm', 1);
             INSERT INTO play_event
               (id, public_uuid, listener_id, recording_id, event_at_ms, time_anchor, clock_basis,
                zone_basis, calendar_basis, evidence_class, outcome, counts, count_basis,
                play_rule_version, grouper_version, excluded, is_ours, rev)
               VALUES (1, randomblob(16), 1, 10, 1000, 'start', 'source_utc', 'none', 'none',
                       'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 0, 1),
                      (2, randomblob(16), 1, 10, 2000, 'start', 'source_utc', 'none', 'none',
                       'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 0, 1);",
        )
        .unwrap();
        sync_all(&conn, 2).unwrap();
        let before: i64 = conn
            .query_row("SELECT plays FROM track WHERE id = 31", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, 2);

        conn.execute(
            "DELETE FROM entity_successor WHERE entity_id = 11 AND kind = 'recording'",
            [],
        )
        .unwrap();
        // The recording keeps its plays; the track shown loses them.
        assert_eq!(sync_all(&conn, 3).unwrap(), InvalidationSet::STATS);
        let after: (i64, i64) = conn
            .query_row("SELECT plays, rev FROM track WHERE id = 31", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(after, (0, 3));
        assert_eq!(sync_all(&conn, 4).unwrap(), InvalidationSet::NONE);
    }

    #[test]
    fn sync_for_recordings_advances_track_and_release_rev_when_plays_change() {
        let mut conn = Connection::open_in_memory().unwrap();
        ritornel_store::migrate::run(
            &mut conn,
            ritornel_store::migrate::LIBRARY,
            &FixedClock::at(0),
        )
        .unwrap();
        conn.execute_batch(
            "INSERT INTO library_revision (rev, committed_at_ms, method) VALUES (1, 100, 'test');
             INSERT INTO listener (id, public_uuid, name, zone_periods_json, rev)
               VALUES (1, randomblob(16), 'me', '[]', 1);
             INSERT INTO entity (id, kind, public_uuid, rev)
               VALUES (10, 'recording', randomblob(16), 1),
                      (20, 'release_group', randomblob(16), 1),
                      (21, 'release', randomblob(16), 1),
                      (31, 'track', randomblob(16), 1);
             INSERT INTO recording (id, public_uuid, rev) VALUES (10, randomblob(16), 1);
             INSERT INTO release_group (id, public_uuid, rev) VALUES (20, randomblob(16), 1);
             INSERT INTO release
               (id, public_uuid, release_group_id, tile_key, listed, plays, rev)
               VALUES (21, randomblob(16), 20, 20, 1, 0, 1);
             INSERT INTO track
               (id, public_uuid, recording_id, release_id, listed, plays, filed_title, rev)
               VALUES (31, randomblob(16), 10, 21, 1, 0, 'song', 1);
             INSERT INTO library_revision (rev, committed_at_ms, method) VALUES (2, 200, 'play');
             INSERT INTO play_event
               (id, public_uuid, listener_id, recording_id, event_at_ms, time_anchor, clock_basis,
                zone_basis, calendar_basis, evidence_class, outcome, counts, count_basis,
                play_rule_version, grouper_version, excluded, is_ours, rev)
               VALUES (1, randomblob(16), 1, 10, 1000, 'start', 'source_utc', 'none', 'none',
                       'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 1, 2);",
        )
        .unwrap();
        sync_for_recordings(&conn, 2, 1, &[10]).unwrap();
        let changed_tracks: Vec<i64> = conn
            .prepare("SELECT id FROM track WHERE rev > 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let changed_releases: Vec<i64> = conn
            .prepare("SELECT id FROM release WHERE rev > 1")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(changed_tracks, vec![31]);
        assert_eq!(changed_releases, vec![21]);
        let (track_plays, rel_plays): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT plays FROM track WHERE id = 31),
                        (SELECT plays FROM release WHERE id = 21)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((track_plays, rel_plays), (1, 1));
    }
}
