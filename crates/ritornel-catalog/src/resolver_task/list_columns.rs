//! Materializes denormalized list-index columns on `artist`, `release`,
//! `track`, and `artist_tile_shelf` inside a catalog projection commit.

use std::collections::{BTreeMap, HashMap, HashSet};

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
    /// This commit's `entity_successor` rows, by entity. An artist with one is on no
    /// list: what credits them is their successor's.
    pub(super) successors: &'a BTreeMap<i64, (&'static str, i64)>,
    pub(super) full_sync: bool,
    pub(super) departed_artists: &'a [i64],
    pub(super) departed_releases: &'a [i64],
    pub(super) departed_tracks: &'a [i64],
    pub(super) dirty_artists: &'a HashSet<i64>,
    pub(super) dirty_tracks: &'a HashSet<i64>,
    pub(super) dirty_track_tiles: &'a HashSet<i64>,
    pub(super) dirty_tiles: &'a HashSet<i64>,
}

struct LiveApp<'a> {
    id: i64,
    recording_id: i64,
    release_id: Option<i64>,
    title: &'a str,
}

struct GroupMember<'a> {
    id: i64,
    title: &'a str,
    credit_id: Option<i64>,
    year: Option<i64>,
    added_at_ms: Option<i64>,
}

struct RelTileInfo {
    group_id: i64,
    expanded: bool,
    filed_artist: String,
    plain_title: String,
    sort_year: Option<i64>,
}

#[derive(PartialEq, Eq)]
struct DesiredShelf {
    shelf: i64,
    sort_year: Option<i64>,
    filed_title: String,
}

pub(super) fn project(
    conn: &CatalogProjection<'_>,
    rev: i64,
    res: &Resolution,
    rows: &ProjectedRows<'_>,
    after_live: &EntityMembers,
    progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
) -> Result<(), Error> {
    let survivor = |id: i64| rows.successors.get(&id).map_or(id, |&(_, to)| to);
    let artist_filed: HashMap<i64, String> = res
        .artists
        .iter()
        .zip(rows.artists)
        .map(|(a, &id)| (id, fold::filed_text(&a.name, Some(&a.sort_name))))
        .collect();

    let mut credit_filed: HashMap<i64, String> = HashMap::with_capacity(res.credits.len());
    let mut credit_artists: HashMap<i64, Vec<i64>> = HashMap::with_capacity(res.credits.len());
    for (c, &cid) in res.credits.iter().zip(rows.credits) {
        let mut ids = Vec::with_capacity(c.names.len());
        for &(a_idx, ..) in &c.names {
            if let Some(aid) = rows.artists.get(a_idx).map(|&id| survivor(id))
                && !ids.contains(&aid)
            {
                ids.push(aid);
            }
        }
        // What one artist is credited on is filed where they are.
        let filed = match ids.as_slice() {
            [one] if c.names.len() == 1 => artist_filed.get(one).cloned(),
            _ => None,
        };
        credit_filed.insert(
            cid,
            filed.unwrap_or_else(|| fold::filed_text(&c.text, None)),
        );
        credit_artists.insert(cid, ids);
    }

    let mut live_apps: Vec<LiveApp<'_>> = Vec::new();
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

    let mut group_members: HashMap<i64, Vec<GroupMember<'_>>> = HashMap::new();
    for (o, &rel_id) in res.releases.iter().zip(rows.releases) {
        if !after_live.contains_key(&(Kind::Release, EntityKey::from_raw(rel_id))) {
            continue;
        }
        let Some(&group_id) = rows.groups.get(o.group) else {
            continue;
        };
        let credit_id = o.credit.and_then(|i| rows.credits.get(i).copied());
        group_members
            .entry(group_id)
            .or_default()
            .push(GroupMember {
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
    let mut desired_shelves: HashMap<(i64, i64), DesiredShelf> = HashMap::new();

    let track_info_rels: HashSet<i64> = if rows.full_sync {
        HashSet::new()
    } else {
        live_apps
            .iter()
            .filter(|a| rows.dirty_tracks.contains(&a.id))
            .filter_map(|a| a.release_id)
            .collect()
    };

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
            display_rel
                .filter(|d| members.iter().any(|m| m.id == *d))
                .or_else(|| {
                    members
                        .iter()
                        .min_by_key(|m| (m.year.is_none(), m.year, m.id))
                        .map(|m| m.id)
                })
        };
        if let Some(id) = shown_id {
            shown_by_group.insert(group_id, id);
        }
        let group_added = members.iter().filter_map(|m| m.added_at_ms).min();
        let group_dirty = rows.full_sync || rows.dirty_tiles.contains(&group_id);
        let need_info = group_dirty || members.iter().any(|m| track_info_rels.contains(&m.id));
        let mut group_track_artists: HashSet<i64> = HashSet::new();
        if group_dirty && !expanded {
            for m in members {
                group_track_artists.extend(rel_track_artists.get(&m.id).into_iter().flatten());
            }
        }
        let primary = discography::record_type(grp.primary_type.as_deref());

        for member in members {
            live_rels.insert(member.id);
            let rel_artists = member.credit_id.and_then(|cid| credit_artists.get(&cid));
            if let Some(artists) = rel_artists {
                listed_artists.extend(artists);
            }
            let rel_dirty = group_dirty || rows.dirty_tiles.contains(&-member.id);
            if !rel_dirty && !need_info {
                continue;
            }
            let sort_year = if expanded {
                member.year
            } else {
                grp.first_year.or(member.year)
            };
            let filed_artist = member
                .credit_id
                .and_then(|cid| credit_filed.get(&cid).cloned())
                .unwrap_or_else(|| "~".to_owned());
            let plain_title = fold::sort_text(member.title, None);
            if rel_dirty {
                let tile_key = if expanded { -member.id } else { group_id };
                let listed = expanded || shown_id == Some(member.id);
                let added_at_ms = if expanded {
                    member.added_at_ms
                } else {
                    group_added
                };
                let filed_title = fold::filed_text(member.title, None);
                update_rel.execute((
                    member.id,
                    tile_key,
                    i64::from(listed),
                    &filed_artist,
                    &filed_title,
                    &plain_title,
                    sort_year,
                    added_at_ms,
                    rev,
                ))?;
                if listed {
                    let shelf_kind =
                        discography::rank(&discography::shelf(primary, &grp.secondary_types, true))
                            .ok_or(Error::Invalid(
                                "a record is filed on a shelf this server knows",
                            ))?;
                    let appears = expanded
                        .then(|| rel_track_artists.get(&member.id))
                        .flatten()
                        .unwrap_or(&group_track_artists);
                    for (artist_id, shelf) in rel_artists
                        .into_iter()
                        .flatten()
                        .map(|&aid| (aid, shelf_kind))
                        .chain(appears.iter().map(|&aid| (aid, discography::APPEARS_ON)))
                    {
                        desired_shelves
                            .entry((artist_id, tile_key))
                            .or_insert_with(|| DesiredShelf {
                                shelf,
                                sort_year,
                                filed_title: filed_title.clone(),
                            });
                    }
                }
            }
            rel_tile_info.insert(
                member.id,
                RelTileInfo {
                    group_id,
                    expanded,
                    filed_artist,
                    plain_title,
                    sort_year,
                },
            );
        }
    }

    let mut dirty_artists: HashSet<i64> =
        rows.dirty_artists.iter().map(|&id| survivor(id)).collect();
    if !rows.full_sync && !rows.departed_releases.is_empty() {
        let json = serde_json::to_string(rows.departed_releases)?;
        let mut credited = conn.prepare_cached(
            "SELECT DISTINCT acn.artist_id FROM release r
             JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
             WHERE r.id IN (SELECT value FROM json_each(?1))",
        )?;
        for id in credited.query_map([json], |r| r.get(0))? {
            dirty_artists.insert(survivor(id?));
        }
    }

    clear_stale(
        conn,
        rev,
        rows.full_sync,
        "SELECT id FROM release WHERE listed <> 0 OR tile_key IS NOT NULL",
        rows.departed_releases,
        &live_rels,
        "UPDATE release SET tile_key = NULL, listed = 0, filed_artist = NULL, filed_title = NULL,
           plain_title = NULL, sort_year = NULL, added_at_ms = NULL, rev = ?2 WHERE id = ?1",
    )?;

    let mut live_artist_ids: HashSet<i64> = HashSet::with_capacity(res.artists.len());
    let mut update_artist = conn.prepare_cached(
        "UPDATE artist SET listed = ?2, filed_name = ?3, rev = ?4
         WHERE id = ?1 AND (listed IS NOT ?2 OR filed_name IS NOT ?3)",
    )?;
    for (&aid, filed_name) in &artist_filed {
        if survivor(aid) != aid {
            continue;
        }
        live_artist_ids.insert(aid);
        if !rows.full_sync && !dirty_artists.contains(&aid) {
            continue;
        }
        let listed = i64::from(listed_artists.contains(&aid));
        update_artist.execute((aid, listed, filed_name, rev))?;
    }
    clear_stale(
        conn,
        rev,
        rows.full_sync,
        "SELECT id FROM artist WHERE listed <> 0 OR filed_name IS NOT NULL",
        rows.departed_artists,
        &live_artist_ids,
        "UPDATE artist SET listed = 0, filed_name = NULL, rev = ?2
         WHERE id = ?1 AND (listed <> 0 OR filed_name IS NOT NULL)",
    )?;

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
    let live_total = live_apps.len() as u64;
    if rows.full_sync
        && live_total > 0
        && let Some(report) = progress
    {
        report(0, live_total);
    }
    for (idx, app) in live_apps.iter().enumerate() {
        live_app_ids.insert(app.id);
        let tile_info = app
            .release_id
            .and_then(|rid| rel_tile_info.get(&rid).map(|info| (rid, info)));
        let is_dirty = rows.full_sync
            || rows.dirty_tracks.contains(&app.id)
            || tile_info.is_some_and(|(rid, info)| {
                rows.dirty_track_tiles.contains(&info.group_id)
                    || rows.dirty_track_tiles.contains(&-rid)
            });
        if !is_dirty {
            continue;
        }
        let filed_title = fold::filed_text(app.title, None);
        let (listed, filed_album_artist, album_year, album_title) =
            tile_info.map_or((1, None, None, None), |(rid, info)| {
                let is_shown = info.expanded || shown_by_group.get(&info.group_id) == Some(&rid);
                let is_listed =
                    is_shown || !shown_recordings.contains(&(info.group_id, app.recording_id));
                (
                    i64::from(is_listed),
                    Some(info.filed_artist.as_str()),
                    info.sort_year,
                    Some(info.plain_title.as_str()),
                )
            });
        update_track.execute((
            app.id,
            listed,
            &filed_title,
            filed_album_artist,
            album_year,
            album_title,
            rev,
        ))?;
        if rows.full_sync
            && ((idx + 1) & 127 == 0 || idx + 1 == live_apps.len())
            && let Some(report) = progress
        {
            report((idx + 1) as u64, live_total);
        }
    }
    clear_stale(
        conn,
        rev,
        rows.full_sync,
        "SELECT id FROM track WHERE listed <> 0 OR filed_title IS NOT NULL",
        rows.departed_tracks,
        &live_app_ids,
        "UPDATE track SET listed = 0, filed_title = NULL, filed_album_artist = NULL,
           album_year = NULL, album_title = NULL, rev = ?2 WHERE id = ?1",
    )?;
    sync_shelves(conn, rev, &desired_shelves, rows)?;

    Ok(())
}

fn clear_stale(
    conn: &CatalogProjection<'_>,
    rev: i64,
    full_sync: bool,
    scan_sql: &str,
    departed: &[i64],
    live: &HashSet<i64>,
    clear_sql: &str,
) -> Result<(), Error> {
    let mut clear = conn.prepare_cached(clear_sql)?;
    if full_sync {
        let ids: Vec<i64> = conn
            .prepare_cached(scan_sql)?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for id in ids.into_iter().filter(|id| !live.contains(id)) {
            clear.execute((id, rev))?;
        }
    } else {
        for &id in departed.iter().filter(|id| !live.contains(id)) {
            clear.execute((id, rev))?;
        }
    }
    Ok(())
}

fn sync_shelves(
    conn: &CatalogProjection<'_>,
    rev: i64,
    desired: &HashMap<(i64, i64), DesiredShelf>,
    rows: &ProjectedRows<'_>,
) -> Result<(), Error> {
    if !rows.full_sync && rows.dirty_tiles.is_empty() {
        return Ok(());
    }
    let decode = |r: &rusqlite::Row<'_>| -> rusqlite::Result<((i64, i64), DesiredShelf)> {
        let shelf = DesiredShelf {
            shelf: r.get(2)?,
            sort_year: r.get(3)?,
            filed_title: r.get(4)?,
        };
        Ok(((r.get(0)?, r.get(1)?), shelf))
    };
    let existing: HashMap<(i64, i64), DesiredShelf> = if rows.full_sync {
        conn.prepare_cached(
            "SELECT artist_id, tile_key, shelf, year, filed_title FROM artist_tile_shelf",
        )?
        .query_map([], decode)?
        .collect::<Result<_, _>>()?
    } else {
        let tiles: Vec<i64> = rows.dirty_tiles.iter().copied().collect();
        conn.prepare_cached(
            "SELECT artist_id, tile_key, shelf, year, filed_title FROM artist_tile_shelf
             WHERE tile_key IN (SELECT value FROM json_each(?1))",
        )?
        .query_map([serde_json::to_string(&tiles)?], decode)?
        .collect::<Result<_, _>>()?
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
            upsert.execute((aid, val.shelf, val.sort_year, &val.filed_title, tk, rev))?;
        }
    }
    Ok(())
}
