//! Materializes denormalized list-index columns on `artist`, `release`,
//! `track`, and `artist_tile_shelf` inside a catalog projection commit.

use std::collections::{HashMap, HashSet};

use ritornel_domain::key::EntityKey;
use ritornel_domain::library::{Kind, Ref, Resolution};
use ritornel_store::CatalogProjection;

use super::resident::EntityMembers;
use crate::Error;
use crate::list::{discography, fold};

pub(super) struct ProjectedRows<'a> {
    pub(super) artists: &'a [i64],
    pub(super) credits: &'a [i64],
    pub(super) recordings: &'a [i64],
    pub(super) groups: &'a [i64],
    pub(super) releases: &'a [i64],
    pub(super) appearances: &'a [i64],
    pub(super) full_sync: bool,
    pub(super) departed_releases: &'a [i64],
    pub(super) departed_tracks: &'a [i64],
    pub(super) dirty_tiles: &'a HashSet<i64>,
}

struct LiveRel<'a> {
    id: i64,
    title: &'a str,
    credit_id: Option<i64>,
    year: Option<i64>,
    added_at_ms: Option<i64>,
}

struct LiveApp<'a> {
    id: i64,
    recording_id: i64,
    release_id: Option<i64>,
    title: &'a str,
}

struct RelTileInfo {
    group_id: i64,
    expanded: bool,
    filed_artist: String,
    plain_title: String,
    sort_year: Option<i64>,
}

pub(super) fn project(
    conn: &CatalogProjection<'_>,
    rev: i64,
    res: &Resolution,
    rows: &ProjectedRows<'_>,
    after_live: &EntityMembers,
) -> Result<(), Error> {
    let artist_sort: HashMap<i64, Option<&str>> = res
        .artists
        .iter()
        .zip(rows.artists)
        .map(|(a, &id)| (id, Some(a.sort_name.as_str())))
        .collect();

    let mut credit_filed: HashMap<i64, String> = HashMap::with_capacity(res.credits.len());
    let mut credit_artists: HashMap<i64, Vec<i64>> = HashMap::with_capacity(res.credits.len());
    for (c, &cid) in res.credits.iter().zip(rows.credits) {
        let mut ids = Vec::with_capacity(c.names.len());
        for &(a_idx, ..) in &c.names {
            if let Some(&aid) = rows.artists.get(a_idx)
                && !ids.contains(&aid)
            {
                ids.push(aid);
            }
        }
        let sort = (c.names.len() == 1)
            .then(|| {
                ids.first()
                    .and_then(|aid| artist_sort.get(aid))
                    .and_then(|s| *s)
            })
            .flatten();
        credit_filed.insert(cid, fold::filed_text(&c.text, sort));
        credit_artists.insert(cid, ids);
    }

    let mut live_apps = Vec::new();
    let mut rel_added: HashMap<i64, i64> = HashMap::new();
    let mut rel_track_artists: HashMap<i64, HashSet<i64>> = HashMap::new();
    for (o, &app_id) in res.appearances.iter().zip(rows.appearances) {
        let live_key = (Kind::TrackAppearance, EntityKey::from_raw(app_id));
        if !after_live.contains_key(&live_key) {
            continue;
        }
        let Some(recording_id) = (match o.recording {
            Ref::Row(r) => Some(r.raw()),
            Ref::New(i) => rows.recordings.get(i).copied(),
        }) else {
            continue;
        };
        let release_id = o.release.and_then(|i| rows.releases.get(i).copied());
        let credit_id = o.credit.and_then(|i| rows.credits.get(i).copied());
        if let Some(rid) = release_id {
            if let Some(at) = o.added_at_ms {
                let slot = rel_added.entry(rid).or_insert(at);
                *slot = (*slot).min(at);
            }
            if let Some(artists) = credit_id.and_then(|cid| credit_artists.get(&cid)) {
                rel_track_artists.entry(rid).or_default().extend(artists);
            }
        }
        live_apps.push(LiveApp {
            id: app_id,
            recording_id,
            release_id,
            title: o.title.as_deref().unwrap_or_default(),
        });
    }

    let mut group_members: HashMap<i64, Vec<LiveRel<'_>>> = HashMap::new();
    for (o, &rel_id) in res.releases.iter().zip(rows.releases) {
        if !after_live.contains_key(&(Kind::Release, EntityKey::from_raw(rel_id))) {
            continue;
        }
        let Some(&group_id) = rows.groups.get(o.group) else {
            continue;
        };
        let credit_id = o.credit.and_then(|i| rows.credits.get(i).copied());
        group_members.entry(group_id).or_default().push(LiveRel {
            id: rel_id,
            title: o.title.as_deref().unwrap_or_default(),
            credit_id,
            year: o.year,
            added_at_ms: rel_added.get(&rel_id).copied(),
        });
    }

    let mut listed_artists: HashSet<i64> = HashSet::new();
    let mut live_rels: HashSet<i64> = HashSet::new();
    let mut rel_tile_info: HashMap<i64, RelTileInfo> = HashMap::new();
    let mut shown_by_group: HashMap<i64, i64> = HashMap::new();
    let mut desired_shelves: HashMap<(i64, i64), (i64, Option<i64>, String)> = HashMap::new();

    let mut update_rel = conn.prepare_cached(
        "UPDATE release
         SET tile_key = ?2, listed = ?3, filed_artist = ?4, filed_title = ?5,
             plain_title = ?6, sort_year = ?7, added_at_ms = ?8, rev = ?9
         WHERE id = ?1
           AND (tile_key IS NOT ?2 OR listed IS NOT ?3 OR filed_artist IS NOT ?4
                OR filed_title IS NOT ?5 OR plain_title IS NOT ?6
                OR sort_year IS NOT ?7 OR added_at_ms IS NOT ?8)",
    )?;

    for (grp, &group_id) in res.groups.iter().zip(rows.groups) {
        let Some(members) = group_members.get(&group_id) else {
            continue;
        };
        let expanded = grp.presentation.as_deref() == Some("expanded");
        let display_rel = grp
            .display_release
            .and_then(|i| rows.releases.get(i).copied());
        let shown_id = if expanded {
            None
        } else {
            let id = display_rel
                .filter(|d| members.iter().any(|m| m.id == *d))
                .or_else(|| {
                    members
                        .iter()
                        .min_by_key(|m| (m.year.is_none(), m.year, m.id))
                        .map(|m| m.id)
                });
            if let Some(id) = id {
                shown_by_group.insert(group_id, id);
            }
            id
        };
        let group_added = members.iter().filter_map(|m| m.added_at_ms).min();
        let mut group_track_artists: HashSet<i64> = HashSet::new();
        if !expanded {
            for m in members {
                if let Some(set) = rel_track_artists.get(&m.id) {
                    group_track_artists.extend(set);
                }
            }
        }
        let primary = discography::record_type(grp.primary_type.as_deref());

        for m in members {
            live_rels.insert(m.id);
            let tile_key = if expanded { -m.id } else { group_id };
            let listed = expanded || shown_id == Some(m.id);
            let sort_year = if expanded {
                m.year
            } else {
                grp.first_year.or(m.year)
            };
            let added_at_ms = if expanded { m.added_at_ms } else { group_added };
            let filed_artist = m
                .credit_id
                .and_then(|cid| credit_filed.get(&cid).cloned())
                .unwrap_or_else(|| "~".to_owned());
            let filed_title = fold::filed_text(m.title, None);
            let plain_title = fold::sort_text(m.title, None);

            update_rel.execute((
                m.id,
                tile_key,
                i64::from(listed),
                &filed_artist,
                &filed_title,
                &plain_title,
                sort_year,
                added_at_ms,
                rev,
            ))?;
            rel_tile_info.insert(
                m.id,
                RelTileInfo {
                    group_id,
                    expanded,
                    filed_artist,
                    plain_title,
                    sort_year,
                },
            );

            if let Some(artists) = m.credit_id.and_then(|cid| credit_artists.get(&cid)) {
                listed_artists.extend(artists);
                if listed {
                    let s = discography::shelf(primary, &grp.secondary_types, true) as i64;
                    for &aid in artists {
                        let key = (aid, tile_key);
                        desired_shelves.insert(key, (s, sort_year, filed_title.clone()));
                    }
                }
            }
            if listed {
                let shown_artists: HashSet<i64> = m
                    .credit_id
                    .and_then(|cid| credit_artists.get(&cid))
                    .map(|v| v.iter().copied().collect())
                    .unwrap_or_default();
                let appears: &HashSet<i64> = if expanded {
                    rel_track_artists.get(&m.id).unwrap_or(&group_track_artists)
                } else {
                    &group_track_artists
                };
                for &aid in appears {
                    if !shown_artists.contains(&aid) {
                        desired_shelves
                            .entry((aid, tile_key))
                            .or_insert_with(|| (4, sort_year, filed_title.clone()));
                    }
                }
            }
        }
    }

    clear_stale_releases(conn, rev, &live_rels, rows)?;

    let mut live_artist_ids: HashSet<i64> = HashSet::with_capacity(res.artists.len());
    let mut update_artist = conn.prepare_cached(
        "UPDATE artist SET listed = ?2, filed_name = ?3, rev = ?4
         WHERE id = ?1 AND (listed IS NOT ?2 OR filed_name IS NOT ?3)",
    )?;
    for (o, &aid) in res.artists.iter().zip(rows.artists) {
        live_artist_ids.insert(aid);
        let listed = i64::from(listed_artists.contains(&aid));
        let filed_name = fold::filed_text(&o.name, Some(&o.sort_name));
        update_artist.execute((aid, listed, &filed_name, rev))?;
    }
    clear_stale_artists(conn, rev, &live_artist_ids)?;

    let mut shown_recordings: HashSet<(i64, i64)> = HashSet::new();
    for app in &live_apps {
        if let Some(rid) = app.release_id
            && let Some(info) = rel_tile_info.get(&rid)
            && !info.expanded
            && shown_by_group.get(&info.group_id) == Some(&rid)
        {
            shown_recordings.insert((info.group_id, app.recording_id));
        }
    }

    let mut live_app_ids: HashSet<i64> = HashSet::with_capacity(live_apps.len());
    let mut update_track = conn.prepare_cached(
        "UPDATE track
         SET listed = ?2, filed_title = ?3, filed_album_artist = ?4,
             album_year = ?5, album_title = ?6, plays = coalesce(plays, 0), rev = ?7
         WHERE id = ?1
           AND (listed IS NOT ?2 OR filed_title IS NOT ?3 OR filed_album_artist IS NOT ?4
                OR album_year IS NOT ?5 OR album_title IS NOT ?6 OR plays IS NULL)",
    )?;
    for app in &live_apps {
        live_app_ids.insert(app.id);
        let filed_title = fold::filed_text(app.title, None);
        let (listed, filed_album_artist, album_year, album_title) = match app
            .release_id
            .and_then(|rid| rel_tile_info.get(&rid).map(|info| (rid, info)))
        {
            Some((rid, info)) => {
                let is_shown = info.expanded || shown_by_group.get(&info.group_id) == Some(&rid);
                let ok = is_shown || !shown_recordings.contains(&(info.group_id, app.recording_id));
                (
                    i64::from(ok),
                    Some(info.filed_artist.as_str()),
                    info.sort_year,
                    Some(info.plain_title.as_str()),
                )
            }
            None => (1, None, None, None),
        };
        update_track.execute((
            app.id,
            listed,
            &filed_title,
            filed_album_artist,
            album_year,
            album_title,
            rev,
        ))?;
    }
    clear_stale_tracks(conn, rev, &live_app_ids, rows)?;
    sync_shelves(conn, rev, &desired_shelves, rows)?;

    Ok(())
}

fn stale_ids(
    conn: &CatalogProjection<'_>,
    full_sync: bool,
    scan_sql: &str,
    departed: &[i64],
    live: &HashSet<i64>,
) -> Result<Vec<i64>, Error> {
    if full_sync {
        let mut stmt = conn.prepare_cached(scan_sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        Ok(rows
            .filter_map(|r| r.ok().filter(|id| !live.contains(id)))
            .collect())
    } else {
        Ok(departed
            .iter()
            .copied()
            .filter(|id| !live.contains(id))
            .collect())
    }
}

fn clear_stale_releases(
    conn: &CatalogProjection<'_>,
    rev: i64,
    live: &HashSet<i64>,
    rows: &ProjectedRows<'_>,
) -> Result<(), Error> {
    let stale = stale_ids(
        conn,
        rows.full_sync,
        "SELECT id FROM release WHERE listed <> 0 OR tile_key IS NOT NULL",
        rows.departed_releases,
        live,
    )?;
    let mut clear = conn.prepare_cached(
        "UPDATE release
         SET tile_key = NULL, listed = 0, filed_artist = NULL, filed_title = NULL,
             plain_title = NULL, sort_year = NULL, added_at_ms = NULL, rev = ?2
         WHERE id = ?1",
    )?;
    for id in stale {
        clear.execute((id, rev))?;
    }
    Ok(())
}

fn clear_stale_artists(
    conn: &CatalogProjection<'_>,
    rev: i64,
    live: &HashSet<i64>,
) -> Result<(), Error> {
    let stale = stale_ids(
        conn,
        true,
        "SELECT id FROM artist WHERE listed <> 0 OR filed_name IS NOT NULL",
        &[],
        live,
    )?;
    let mut clear = conn.prepare_cached(
        "UPDATE artist SET listed = 0, filed_name = NULL, rev = ?2 WHERE id = ?1",
    )?;
    for id in stale {
        clear.execute((id, rev))?;
    }
    Ok(())
}

fn clear_stale_tracks(
    conn: &CatalogProjection<'_>,
    rev: i64,
    live: &HashSet<i64>,
    rows: &ProjectedRows<'_>,
) -> Result<(), Error> {
    let stale = stale_ids(
        conn,
        rows.full_sync,
        "SELECT id FROM track WHERE listed <> 0 OR filed_title IS NOT NULL",
        rows.departed_tracks,
        live,
    )?;
    let mut clear = conn.prepare_cached(
        "UPDATE track
         SET listed = 0, filed_title = NULL, filed_album_artist = NULL,
             album_year = NULL, album_title = NULL, rev = ?2
         WHERE id = ?1",
    )?;
    for id in stale {
        clear.execute((id, rev))?;
    }
    Ok(())
}

fn sync_shelves(
    conn: &CatalogProjection<'_>,
    rev: i64,
    desired: &HashMap<(i64, i64), (i64, Option<i64>, String)>,
    rows: &ProjectedRows<'_>,
) -> Result<(), Error> {
    if !rows.full_sync && rows.dirty_tiles.is_empty() {
        return Ok(());
    }
    let existing: HashMap<(i64, i64), (i64, Option<i64>, String)> = if rows.full_sync {
        let mut stmt = conn.prepare_cached(
            "SELECT artist_id, tile_key, shelf, year, filed_title FROM artist_tile_shelf",
        )?;
        let found = stmt.query_map([], |r| {
            Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?, r.get(4)?)))
        })?;
        found.collect::<Result<_, _>>()?
    } else {
        let tiles: Vec<i64> = rows.dirty_tiles.iter().copied().collect();
        let json = serde_json::to_string(&tiles)?;
        let mut stmt = conn.prepare_cached(
            "SELECT artist_id, tile_key, shelf, year, filed_title
             FROM artist_tile_shelf
             WHERE tile_key IN (SELECT value FROM json_each(?1))",
        )?;
        let found = stmt.query_map([json], |r| {
            Ok(((r.get(0)?, r.get(1)?), (r.get(2)?, r.get(3)?, r.get(4)?)))
        })?;
        found.collect::<Result<_, _>>()?
    };
    let mut del = conn
        .prepare_cached("DELETE FROM artist_tile_shelf WHERE artist_id = ?1 AND tile_key = ?2")?;
    for &(aid, tk) in existing.keys() {
        if !desired.contains_key(&(aid, tk)) {
            del.execute((aid, tk))?;
        }
    }
    let mut upsert = conn.prepare_cached(
        "INSERT INTO artist_tile_shelf (artist_id, shelf, year, filed_title, tile_key, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (artist_id, tile_key) DO UPDATE SET
           shelf = excluded.shelf,
           year = excluded.year,
           filed_title = excluded.filed_title,
           rev = excluded.rev",
    )?;
    for (&(aid, tk), val) in desired {
        if !rows.full_sync && !rows.dirty_tiles.contains(&tk) {
            continue;
        }
        if existing.get(&(aid, tk)) != Some(val) {
            upsert.execute((aid, val.0, val.1, &val.2, tk, rev))?;
        }
    }
    Ok(())
}
