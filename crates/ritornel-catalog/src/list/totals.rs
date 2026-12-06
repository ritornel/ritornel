//! Hub read model for `link.totalsSince`: recording play counts/ratings and
//! album tile play counts updated since a given library revision.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{
    AlbumRef, AlbumTotals, Id, LinkTotalsSince, LinkTotalsSinceParams, RecordingTotals,
};
use rusqlite::{Connection, OptionalExtension};

use super::{for_each_in, open, reached, rows};
use crate::Error;

/// Default and maximum combined `(recordings + albums)` entries per `link.totalsSince`
/// response so every reply stays well under `MAX_MESSAGE_BYTES` (1 MiB).
const DEFAULT_TOTALS_LIMIT: usize = 4_000;
const MAX_TOTALS_LIMIT: usize = 4_000;

enum TotalsCursor {
    Recordings(u64, u64, Id),
    Albums(u64, u64, u8, Id),
}

fn hex_id(id: Id) -> String {
    format!("{:032x}", u128::from_be_bytes(*id.as_bytes()))
}

fn parse_hex_id(hex: &str) -> Result<Id, Error> {
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Invalid("invalid totalsSince cursor"));
    }
    let raw =
        u128::from_str_radix(hex, 16).map_err(|_| Error::Invalid("invalid totalsSince cursor"))?;
    Ok(Id::from_bytes(raw.to_be_bytes()))
}

fn parse_u64_part(s: &str) -> Result<u64, Error> {
    s.parse::<u64>()
        .map_err(|_| Error::Invalid("invalid totalsSince cursor"))
}

fn parse_cursor(raw: &str) -> Result<TotalsCursor, Error> {
    let mut parts = raw.split(':');
    match (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) {
        (Some("r"), Some(rev), Some(since), Some(hex), None, None) => Ok(TotalsCursor::Recordings(
            parse_u64_part(rev)?,
            parse_u64_part(since)?,
            parse_hex_id(hex)?,
        )),
        (Some("a"), Some(rev), Some(since), Some(kind), Some(hex), None) => {
            let kind = match kind {
                "g" => 0_u8,
                "r" => 1_u8,
                _ => return Err(Error::Invalid("invalid totalsSince cursor")),
            };
            Ok(TotalsCursor::Albums(
                parse_u64_part(rev)?,
                parse_u64_part(since)?,
                kind,
                parse_hex_id(hex)?,
            ))
        }
        _ => Err(Error::Invalid("invalid totalsSince cursor")),
    }
}

fn encode_cursor(
    rev: u64,
    since_rev: u64,
    rec: Option<&RecordingTotals>,
    alb: Option<&AlbumTotals>,
) -> String {
    if let Some(a) = alb {
        let kind = match a.album {
            AlbumRef::ReleaseGroup { .. } => 'g',
            AlbumRef::Release { .. } => 'r',
        };
        format!("a:{rev}:{since_rev}:{kind}:{}", hex_id(a.album.id()))
    } else if let Some(r) = rec {
        format!("r:{rev}:{since_rev}:{}", hex_id(Id::from(r.recording_id)))
    } else {
        String::new()
    }
}

#[derive(Default)]
struct Touches {
    recordings: HashMap<i64, u64>,
    retired_recordings: HashMap<i64, u64>,
    groups: HashMap<i64, u64>,
    retired_groups: HashMap<i64, u64>,
    releases: HashMap<i64, u64>,
    retired_releases: HashMap<i64, u64>,
}

impl Touches {
    fn is_empty(&self) -> bool {
        self.recordings.is_empty()
            && self.retired_recordings.is_empty()
            && self.groups.is_empty()
            && self.retired_groups.is_empty()
            && self.releases.is_empty()
            && self.retired_releases.is_empty()
    }
}

/// Reads recording play/rating totals and album tile play totals updated after
/// `params.since_revision` inside one snapshot transaction, bounded by `limit`
/// and resuming from `cursor`.
pub(super) fn read(
    connection: &Connection,
    params: &LinkTotalsSinceParams,
) -> Result<LinkTotalsSince, Error> {
    ritornel_store::HistorySnapshotToken::take(connection)?;
    let library_rev: i64 =
        connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    let library_revision = u64::try_from(library_rev).unwrap_or(0);
    if params.since_revision > library_revision {
        return Err(Error::Invalid(
            "sinceRevision exceeds the hub library revision; fetch a fresh snapshot",
        ));
    }
    let limit = match params.limit {
        Some(0) => return Err(Error::Invalid("limit must be at least 1")),
        Some(n) if n as usize > MAX_TOTALS_LIMIT => {
            return Err(Error::Invalid("limit exceeds maximum totalsSince chunk"));
        }
        Some(n) => n as usize,
        None => DEFAULT_TOTALS_LIMIT,
    };
    let cursor = params.cursor.as_deref().map(parse_cursor).transpose()?;
    if let Some(ref cur) = cursor {
        let (snap_rev, cur_since) = match *cur {
            TotalsCursor::Recordings(rev, s, _) | TotalsCursor::Albums(rev, s, _, _) => (rev, s),
        };
        if snap_rev != library_revision || cur_since != params.since_revision {
            return Err(Error::Invalid(
                "totalsSince cursor no longer matches libraryRevision or sinceRevision",
            ));
        }
    }
    let listener: Option<i64> =
        connection.query_row("SELECT min(id) FROM listener", [], |row| row.get(0))?;
    let Some(listener) = listener else {
        return Ok(LinkTotalsSince {
            library_revision,
            recordings: Vec::new(),
            albums: Vec::new(),
            next_cursor: None,
        });
    };
    let since = i64::try_from(params.since_revision).unwrap_or(i64::MAX);
    let mut touches = Touches::default();

    collect_direct_touches(connection, listener, since, &mut touches.recordings)?;
    collect_merge_touches(connection, listener, since, &mut touches)?;
    collect_ledger_touches(connection, since, &mut touches)?;
    if touches.is_empty() {
        return Ok(LinkTotalsSince {
            library_revision,
            recordings: Vec::new(),
            albums: Vec::new(),
            next_cursor: None,
        });
    }

    let rec_after = match cursor {
        Some(TotalsCursor::Recordings(_, _, after)) => Some(after),
        _ => None,
    };
    let in_albums_cursor = matches!(cursor, Some(TotalsCursor::Albums(..)));

    let mut recordings = Vec::new();
    let mut plays: HashMap<i64, (u64, Option<i64>)> = HashMap::new();
    let mut rec_has_more = false;
    if !in_albums_cursor
        && (!touches.recordings.is_empty() || !touches.retired_recordings.is_empty())
    {
        let (picked, has_more) = pick_recording_page(connection, &touches, rec_after, limit)?;
        rec_has_more = has_more;
        let live_keys: Vec<i64> = picked
            .iter()
            .filter(|&&(_, _, retired)| !retired)
            .map(|&(id, _, _)| id)
            .collect();
        let said = if live_keys.is_empty() {
            HashMap::new()
        } else {
            plays = rows::play_totals(connection, listener, &live_keys)?;
            ritornel_store::ratings::said(connection, &live_keys)?
        };
        for (rec_rowid, public_id, retired) in picked {
            if retired {
                let rev = touches
                    .retired_recordings
                    .get(&rec_rowid)
                    .copied()
                    .unwrap_or(library_revision)
                    .min(library_revision);
                recordings.push(RecordingTotals {
                    recording_id: public_id.into(),
                    play_count: 0,
                    last_played_at_ms: None,
                    rating: None,
                    loved: false,
                    updated_at_revision: rev,
                });
            } else {
                let (play_count, last_played_at_ms) =
                    plays.get(&rec_rowid).copied().unwrap_or((0, None));
                let s = said.get(&rec_rowid).copied().unwrap_or_default();
                recordings.push(RecordingTotals {
                    recording_id: public_id.into(),
                    play_count,
                    last_played_at_ms,
                    rating: s.rating.and_then(|v| u32::try_from(v).ok()),
                    loved: s.loved,
                    updated_at_revision: touches
                        .recordings
                        .get(&rec_rowid)
                        .copied()
                        .unwrap_or(library_revision)
                        .min(library_revision),
                });
            }
        }
    }

    if rec_has_more {
        let next_cursor = Some(encode_cursor(
            library_revision,
            params.since_revision,
            recordings.last(),
            None,
        ));
        return Ok(LinkTotalsSince {
            library_revision,
            recordings,
            albums: Vec::new(),
            next_cursor,
        });
    }

    let alb_after = match cursor {
        Some(TotalsCursor::Albums(_, _, kind, after)) => Some((kind, after)),
        _ => None,
    };
    let alb_limit = limit.saturating_sub(recordings.len());
    let (albums, alb_has_more) = album_totals(
        connection,
        listener,
        &touches,
        &plays,
        library_revision,
        alb_after,
        alb_limit,
    )?;
    let next_cursor = alb_has_more.then(|| {
        encode_cursor(
            library_revision,
            params.since_revision,
            recordings.last(),
            albums.last(),
        )
    });

    Ok(LinkTotalsSince {
        library_revision,
        recordings,
        albums,
        next_cursor,
    })
}

fn bump_u64(map: &mut HashMap<i64, u64>, key: i64, rev: u64) {
    map.entry(key)
        .and_modify(|cur| *cur = (*cur).max(rev))
        .or_insert(rev);
}

fn load_public_ids(
    connection: &Connection,
    sql: &str,
    ids: &[i64],
) -> Result<HashMap<i64, Id>, Error> {
    let mut out = HashMap::new();
    for_each_in(connection, sql, ids, |row| {
        out.insert(row.get(0)?, Id::from_bytes(row.get(1)?));
        Ok(())
    })?;
    Ok(out)
}

fn bump(map: &mut HashMap<i64, u64>, key: i64, rev: i64) {
    bump_u64(map, key, u64::try_from(rev).unwrap_or(0));
}

fn collect_direct_touches(
    connection: &Connection,
    listener: i64,
    since: i64,
    touched_rev: &mut HashMap<i64, u64>,
) -> Result<(), Error> {
    // Recordings touched by plays (counting or excluded) after `since`.
    let mut stmt = connection.prepare(
        "SELECT coalesce(sr.successor_id, pe.recording_id) AS rec, max(pe.rev)
         FROM play_event pe
         LEFT JOIN entity_successor sr ON sr.entity_id = pe.recording_id
         WHERE pe.listener_id = ?1
           AND pe.recording_id IS NOT NULL
           AND (?2 = 0 OR pe.rev > ?2)
         GROUP BY rec",
    )?;
    let mut rows = stmt.query([listener, since])?;
    while let Some(row) = rows.next()? {
        bump(touched_rev, row.get(0)?, row.get(1)?);
    }

    // Recordings touched by listener ratings or loves after `since`.
    let mut stmt = connection.prepare(
        "SELECT coalesce(sra.successor_id, a.recording_id, srr.successor_id, lr.recording_id)
                AS rec,
                max(lr.rev)
         FROM listener_rating lr
         LEFT JOIN placement a ON a.source_item_id = lr.source_item_id
         LEFT JOIN entity_successor sra ON sra.entity_id = a.recording_id
         LEFT JOIN entity_successor srr ON srr.entity_id = lr.recording_id
         WHERE lr.listener_id = ?1
           AND (?2 = 0 OR lr.rev > ?2)
           AND coalesce(sra.successor_id, a.recording_id, srr.successor_id, lr.recording_id)
               IS NOT NULL
         GROUP BY rec",
    )?;
    let mut rows = stmt.query([listener, since])?;
    while let Some(row) = rows.next()? {
        bump(touched_rev, row.get(0)?, row.get(1)?);
    }
    Ok(())
}

fn collect_merge_touches(
    connection: &Connection,
    listener: i64,
    since: i64,
    touches: &mut Touches,
) -> Result<(), Error> {
    let mut stmt = connection.prepare(
        "SELECT es.entity_id, es.kind, coalesce(s2.successor_id, es.successor_id), es.rev
         FROM entity_successor es
         LEFT JOIN entity_successor s2 ON s2.entity_id = es.successor_id
         WHERE es.rev > ?1",
    )?;
    let mut rows = stmt.query([since])?;
    while let Some(row) = rows.next()? {
        let entity_id: i64 = row.get(0)?;
        let kind: String = row.get(1)?;
        let successor_id: i64 = row.get(2)?;
        let rev: i64 = row.get(3)?;
        match kind.as_str() {
            "recording" => {
                bump(&mut touches.retired_recordings, entity_id, rev);
                bump(&mut touches.recordings, successor_id, rev);
            }
            "release_group" => {
                bump(&mut touches.retired_groups, entity_id, rev);
                bump(&mut touches.groups, successor_id, rev);
            }
            "release" => {
                bump(&mut touches.retired_releases, entity_id, rev);
                bump(&mut touches.releases, successor_id, rev);
                if let Some((old_group, pres)) = connection
                    .prepare_cached(
                        "SELECT coalesce(sr_g.successor_id, r.release_group_id), rg.presentation
                         FROM release r
                         LEFT JOIN entity_successor sr_g ON sr_g.entity_id = r.release_group_id
                         JOIN release_group rg
                           ON rg.id = coalesce(sr_g.successor_id, r.release_group_id)
                         WHERE r.id = ?1",
                    )?
                    .query_row([entity_id], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .optional()?
                    && pres.as_deref() != Some("expanded")
                {
                    bump(&mut touches.groups, old_group, rev);
                    bump(&mut touches.retired_groups, old_group, rev);
                }
            }
            "track" => {
                let mut track_stmt = connection.prepare_cached(
                    "SELECT coalesce(sr_rec.successor_id, ta.recording_id), ta.release_id
                     FROM track ta
                     LEFT JOIN entity_successor sr_rec ON sr_rec.entity_id = ta.recording_id
                     WHERE ta.id IN (?1, ?2)",
                )?;
                let mut track_rows = track_stmt.query([entity_id, successor_id])?;
                let mut rec_rels: Vec<(i64, Option<i64>)> = Vec::new();
                while let Some(r) = track_rows.next()? {
                    rec_rels.push((r.get(0)?, r.get(1)?));
                }
                drop(track_rows);
                drop(track_stmt);
                for (rec, maybe_rel) in rec_rels {
                    bump(&mut touches.recordings, rec, rev);
                    if let Some(rel) = maybe_rel {
                        bump_release_and_group(connection, rel, rev, touches)?;
                    }
                }
            }
            _ => {}
        }
    }

    // Placements changed after `since` (rebinding or moving plays/ratings).
    let any_changed: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM placement WHERE rev > ?1)",
        [since],
        |row| row.get(0),
    )?;
    if any_changed {
        let mut stmt = connection.prepare(
            "WITH
               rated_items AS MATERIALIZED (
                 SELECT DISTINCT source_item_id FROM listener_rating
                 WHERE listener_id = ?2 AND source_item_id IS NOT NULL
               ),
               played_recs AS MATERIALIZED (
                 SELECT DISTINCT recording_id FROM play_event
                 WHERE listener_id = ?2 AND recording_id IS NOT NULL
               ),
               played_items AS MATERIALIZED (
                 SELECT DISTINCT source_item_id FROM play_event
                 WHERE listener_id = ?2 AND source_item_id IS NOT NULL
               )
             SELECT coalesce(sr.successor_id, p.recording_id), p.rev
             FROM placement p
             LEFT JOIN entity_successor sr ON sr.entity_id = p.recording_id
             WHERE p.rev > ?1
               AND (
                 p.source_item_id IN (SELECT source_item_id FROM rated_items)
                 OR p.source_item_id IN (SELECT source_item_id FROM played_items)
                 OR p.recording_id IN (SELECT recording_id FROM played_recs)
                 OR sr.successor_id IN (SELECT recording_id FROM played_recs)
               )",
        )?;
        let mut rows = stmt.query([since, listener])?;
        while let Some(row) = rows.next()? {
            bump(&mut touches.recordings, row.get(0)?, row.get(1)?);
        }
    }
    Ok(())
}

fn collect_ledger_touches(
    connection: &Connection,
    since: i64,
    touches: &mut Touches,
) -> Result<(), Error> {
    let mut stmt = connection.prepare(
        "SELECT kind, entity_id, max(rev)
         FROM totals_invalidation
         WHERE rev > ?1
           AND kind <> 'reachability'
         GROUP BY kind, entity_id",
    )?;
    let mut rows = stmt.query([since])?;
    let mut entries: Vec<(String, i64, i64)> = Vec::new();
    while let Some(row) = rows.next()? {
        entries.push((row.get(0)?, row.get(1)?, row.get(2)?));
    }
    drop(rows);
    drop(stmt);

    for (kind, entity_id, rev) in entries {
        match kind.as_str() {
            "recording" => {
                let canon: i64 = connection
                    .prepare_cached(
                        "SELECT coalesce(
                           (SELECT successor_id FROM entity_successor WHERE entity_id = ?1),
                           ?1
                         )",
                    )?
                    .query_row([entity_id], |r| r.get(0))?;
                bump(&mut touches.recordings, canon, rev);
            }
            "release" => {
                bump_release_and_group(connection, entity_id, rev, touches)?;
            }
            "release_group" => {
                let info: Option<(i64, Option<String>)> = connection
                    .prepare_cached(
                        "SELECT rg_canon.id, rg_canon.presentation
                         FROM release_group rg
                         LEFT JOIN entity_successor sr ON sr.entity_id = rg.id
                         JOIN release_group rg_canon
                           ON rg_canon.id = coalesce(sr.successor_id, rg.id)
                         WHERE rg.id = ?1",
                    )?
                    .query_row([entity_id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                let Some((canon_group, presentation)) = info else {
                    continue;
                };
                bump(&mut touches.groups, canon_group, rev);
                bump(&mut touches.retired_groups, canon_group, rev);
                if presentation.as_deref() != Some("expanded") {
                    let mut rel_stmt = connection.prepare_cached(
                        "SELECT id FROM release
                         WHERE release_group_id = ?1
                           AND NOT EXISTS (
                             SELECT 1 FROM entity_successor WHERE entity_id = release.id
                           )",
                    )?;
                    let mut rel_rows = rel_stmt.query([canon_group])?;
                    while let Some(rel_row) = rel_rows.next()? {
                        bump(&mut touches.retired_releases, rel_row.get(0)?, rev);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn bump_release_and_group(
    connection: &Connection,
    release_id: i64,
    rev: i64,
    touches: &mut Touches,
) -> Result<(), Error> {
    let info: Option<(i64, i64, Option<String>)> = connection
        .prepare_cached(
            "SELECT rel.id, rg.id, rg.presentation
             FROM release r
             LEFT JOIN entity_successor sr_r ON sr_r.entity_id = r.id
             JOIN release rel ON rel.id = coalesce(sr_r.successor_id, r.id)
             LEFT JOIN entity_successor sr_g ON sr_g.entity_id = rel.release_group_id
             JOIN release_group rg
               ON rg.id = coalesce(sr_g.successor_id, rel.release_group_id)
             WHERE r.id = ?1",
        )?
        .query_row([release_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()?;
    if let Some((canon_rel, canon_group, presentation)) = info {
        bump(&mut touches.releases, canon_rel, rev);
        if presentation.as_deref() == Some("expanded") {
            bump(&mut touches.retired_releases, canon_rel, rev);
        } else {
            bump(&mut touches.groups, canon_group, rev);
            bump(&mut touches.retired_groups, canon_group, rev);
        }
    }
    Ok(())
}

type PickedPage = (Vec<(i64, Id, bool)>, bool);

fn pick_recording_page(
    connection: &Connection,
    touches: &Touches,
    after: Option<Id>,
    limit: usize,
) -> Result<PickedPage, Error> {
    let total = touches.recordings.len() + touches.retired_recordings.len();
    let mut picked: Vec<(i64, Id, bool)> = Vec::new();
    if total <= MAX_TOTALS_LIMIT * 2 {
        let mut keys: Vec<i64> = touches
            .recordings
            .keys()
            .chain(touches.retired_recordings.keys())
            .copied()
            .collect();
        keys.sort_unstable();
        keys.dedup();
        for_each_in(
            connection,
            "SELECT r.id, r.public_id,
                    EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
             FROM recording r WHERE r.id IN ({})",
            &keys,
            |row| {
                let id: i64 = row.get(0)?;
                let public_id = Id::from_bytes(row.get(1)?);
                let retired: bool = row.get(2)?;
                if after.is_some_and(|a| public_id <= a) {
                    return Ok(());
                }
                let keep = if retired {
                    touches.retired_recordings.contains_key(&id)
                } else {
                    touches.recordings.contains_key(&id)
                };
                if keep {
                    picked.push((id, public_id, retired));
                }
                Ok(())
            },
        )?;
        picked.sort_by_key(|&(_, public_id, _)| public_id);
        let has_more = picked.len() > limit;
        picked.truncate(limit);
        return Ok((picked, has_more));
    }

    let sql = if after.is_some() {
        "SELECT r.id, r.public_id,
                EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
         FROM recording r
         WHERE r.public_id > ?1
         ORDER BY r.public_id ASC"
    } else {
        "SELECT r.id, r.public_id,
                EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
         FROM recording r
         ORDER BY r.public_id ASC"
    };
    let mut stmt = connection.prepare(sql)?;
    let mut rows = if let Some(a) = after {
        stmt.query([a.as_bytes()])?
    } else {
        stmt.query([])?
    };
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let retired: bool = row.get(2)?;
        let keep = if retired {
            touches.retired_recordings.contains_key(&id)
        } else {
            touches.recordings.contains_key(&id)
        };
        if keep {
            picked.push((id, Id::from_bytes(row.get(1)?), retired));
            if picked.len() > limit {
                break;
            }
        }
    }
    let has_more = picked.len() > limit;
    picked.truncate(limit);
    Ok((picked, has_more))
}

fn album_totals(
    connection: &Connection,
    listener: i64,
    touches: &Touches,
    known_plays: &HashMap<i64, (u64, Option<i64>)>,
    library_revision: u64,
    after: Option<(u8, Id)>,
    limit: usize,
) -> Result<(Vec<AlbumTotals>, bool), Error> {
    if touches.recordings.is_empty()
        && touches.groups.is_empty()
        && touches.retired_groups.is_empty()
        && touches.releases.is_empty()
        && touches.retired_releases.is_empty()
    {
        return Ok((Vec::new(), false));
    }

    let releases = open::releases(connection, None)?;
    let tiles = open::tiles(&releases);

    let mut stands_for: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
    for release in &releases {
        let key = if release.expanded {
            -release.id
        } else {
            release.group
        };
        stands_for
            .entry(key)
            .or_default()
            .push((release.id, release.group));
    }

    let mut release_rec_touch: HashMap<i64, u64> = HashMap::new();
    if !touches.recordings.is_empty() {
        let mut stmt = connection.prepare(concat!(
            "SELECT ta.release_id, coalesce(sr.successor_id, ta.recording_id)
             FROM track ta
             LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
             WHERE ta.release_id IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id) AND ",
            reached!("ta")
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if let Some(&rev) = touches.recordings.get(&row.get(1)?) {
                bump_u64(&mut release_rec_touch, row.get(0)?, rev);
            }
        }
    }

    let mut affected_map: HashMap<i64, u64> = HashMap::new();
    for tile in tiles {
        let rels = stands_for.get(&tile.key);
        let max_touch = rels
            .into_iter()
            .flatten()
            .flat_map(|(rel, group)| {
                [
                    release_rec_touch.get(rel).copied(),
                    touches.releases.get(rel).copied(),
                    touches.groups.get(group).copied(),
                ]
            })
            .flatten()
            .max();
        if let Some(rev) = max_touch {
            affected_map.insert(tile.key, rev.min(library_revision));
        }
    }

    let groups: Vec<i64> = affected_map
        .keys()
        .copied()
        .filter(|k| *k > 0)
        .chain(touches.retired_groups.keys().copied())
        .collect();
    let expanded: Vec<i64> = affected_map
        .keys()
        .copied()
        .filter(|k| *k < 0)
        .map(|k| -k)
        .chain(touches.retired_releases.keys().copied())
        .collect();

    let group_ids = load_public_ids(
        connection,
        "SELECT id, public_id FROM release_group WHERE id IN ({})",
        &groups,
    )?;
    let release_ids = load_public_ids(
        connection,
        "SELECT id, public_id FROM release WHERE id IN ({})",
        &expanded,
    )?;

    // Collect candidate tuples `(tag, public_id, tile_key, is_live, rev)` strictly past `after`.
    let mut candidates: Vec<(u8, Id, i64, bool, u64)> = Vec::new();
    for (&key, &rev) in &affected_map {
        let (tag, public_id) = if key < 0 {
            let Some(&id) = release_ids.get(&-key) else {
                continue;
            };
            (1_u8, id)
        } else {
            let Some(&id) = group_ids.get(&key) else {
                continue;
            };
            (0_u8, id)
        };
        if after.is_none_or(|a| (tag, public_id) > a) {
            candidates.push((tag, public_id, key, true, rev));
        }
    }
    for (&group_id, &rev) in &touches.retired_groups {
        if affected_map.contains_key(&group_id) {
            continue;
        }
        if let Some(&id) = group_ids.get(&group_id)
            && after.is_none_or(|a| (0_u8, id) > a)
        {
            candidates.push((0_u8, id, group_id, false, rev.min(library_revision)));
        }
    }
    for (&release_id, &rev) in &touches.retired_releases {
        if affected_map.contains_key(&-release_id) {
            continue;
        }
        if let Some(&id) = release_ids.get(&release_id)
            && after.is_none_or(|a| (1_u8, id) > a)
        {
            candidates.push((1_u8, id, -release_id, false, rev.min(library_revision)));
        }
    }

    if limit == 0 {
        return Ok((Vec::new(), !candidates.is_empty()));
    }
    candidates.sort_by_key(|&(tag, id, _, _, _)| (tag, id));
    let has_more = candidates.len() > limit;
    candidates.truncate(limit);

    let mut win_releases: Vec<i64> = Vec::new();
    for &(_, _, key, live, _) in &candidates {
        if live && let Some(rels) = stands_for.get(&key) {
            for &(rel, _) in rels {
                win_releases.push(rel);
            }
        }
    }
    win_releases.sort_unstable();
    win_releases.dedup();

    let mut release_recordings: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut missing_recordings: HashSet<i64> = HashSet::new();
    for_each_in(
        connection,
        concat!(
            "SELECT ta.release_id, coalesce(sr.successor_id, ta.recording_id)
             FROM track ta
             LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
             WHERE ta.release_id IN ({})
               AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id) AND ",
            reached!("ta")
        ),
        &win_releases,
        |row| {
            let rel: i64 = row.get(0)?;
            let rec: i64 = row.get(1)?;
            if !known_plays.contains_key(&rec) {
                missing_recordings.insert(rec);
            }
            release_recordings.entry(rel).or_default().push(rec);
            Ok(())
        },
    )?;

    let extra_keys: Vec<i64> = missing_recordings.into_iter().collect();
    let extra_plays = if extra_keys.is_empty() {
        HashMap::new()
    } else {
        rows::play_totals(connection, listener, &extra_keys)?
    };

    let albums = candidates
        .into_iter()
        .map(|(tag, id, key, live, rev)| {
            let album = if tag == 0 {
                AlbumRef::ReleaseGroup { id: id.into() }
            } else {
                AlbumRef::Release { id: id.into() }
            };
            let play_count = if live {
                let recs: HashSet<i64> = stands_for
                    .get(&key)
                    .into_iter()
                    .flatten()
                    .filter_map(|(rel, _)| release_recordings.get(rel))
                    .flatten()
                    .copied()
                    .collect();
                recs.into_iter()
                    .map(|rec| {
                        known_plays
                            .get(&rec)
                            .or_else(|| extra_plays.get(&rec))
                            .map_or(0, |(count, _)| *count)
                    })
                    .sum()
            } else {
                0
            };
            AlbumTotals {
                album,
                play_count,
                updated_at_revision: rev,
            }
        })
        .collect();
    Ok((albums, has_more))
}
