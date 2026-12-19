//! Derives effective MusicBrainz lookup targets for albums from the hub's
//! projected catalog and current resident file facts (after corrections).

use std::collections::{BTreeSet, HashMap};

use ritornel_contract::{ArtistId, Id, ReleaseGroupId, ReleaseId};
use ritornel_domain::credits::{AlbumLookupTarget, LocalTrackTarget, normalize_mbid as mbid};
use ritornel_domain::key::{EntityKey, ReleaseKey, TrackKey};
use ritornel_domain::library::follow_merge;
use rusqlite::OptionalExtension;

use crate::resolver_task::{SnapState, watermarks};
use crate::{Catalog, Error};

struct ReleaseRow {
    row_id: i64,
    release_id: ReleaseId,
    release_group_id: ReleaseGroupId,
    title: Option<String>,
    artist_text: Option<String>,
    year: Option<i64>,
}

struct TrackRow {
    row_id: i64,
    release_row_id: i64,
    track_id: ritornel_contract::TrackId,
    recording_id: ritornel_contract::RecordingId,
    disc: Option<i64>,
    track: Option<i64>,
    title: Option<String>,
}

struct TargetSnap {
    releases: Vec<ReleaseRow>,
    tracks_by_release: HashMap<i64, Vec<TrackRow>>,
}

impl Catalog {
    /// Resolves a release-group public ID to its displayed release public ID
    /// (following `release_group.display_release_id` or the oldest listed
    /// release in the group).
    pub fn resolve_display_release(
        &self,
        group_id: ReleaseGroupId,
    ) -> Result<Option<ReleaseId>, Error> {
        let group_uuid: Id = group_id.into();
        self.read(|conn| {
            let found: Option<[u8; 16]> = conn
                .prepare_cached(
                    "SELECT coalesce(
                         (SELECT dr.public_uuid FROM release dr WHERE dr.id = rg.display_release_id),
                         (SELECT r.public_uuid FROM release r
                          WHERE r.release_group_id = rg.id
                          ORDER BY r.listed DESC, (r.display_year IS NULL), r.display_year ASC, r.id ASC
                          LIMIT 1)
                     ) AS release_uuid
                     FROM release_group rg
                     WHERE rg.public_uuid = ?1",
                )?
                .query_row([group_uuid.as_bytes()], |r| r.get("release_uuid"))
                .optional()?
                .flatten();
            Ok(found.map(|bytes| Id::from_bytes(bytes).into()))
        })
    }

    /// Derives the effective lookup target for one release, after corrections.
    pub fn album_credit_target(
        &self,
        release_id: ReleaseId,
    ) -> Result<Option<AlbumLookupTarget>, Error> {
        let mut list = self.load_credit_targets(Some(release_id))?;
        Ok(list.pop())
    }

    /// Derives effective lookup targets for every live release in the library,
    /// after corrections.
    pub fn all_album_credit_targets(&self) -> Result<Vec<AlbumLookupTarget>, Error> {
        self.load_credit_targets(None)
    }

    /// Looks up a local artist unambiguously identified by `artist_mbid`
    /// through `artist_key` (following `entity_successor` if merged).
    pub fn local_artist_by_mbid(
        &self,
        artist_mbid: &str,
    ) -> Result<Option<(ArtistId, String)>, Error> {
        let Some(norm) = mbid(artist_mbid) else {
            return Ok(None);
        };
        self.read(|conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT a.public_uuid AS public_uuid, coalesce(a.display_name, '') AS display_name
                 FROM artist_key ak
                 LEFT JOIN entity_successor es ON es.entity_id = ak.artist_id
                 JOIN artist a ON a.id = coalesce(es.successor_id, ak.artist_id)
                 WHERE ak.key_kind = 'mb_artist' AND ak.key_value = ?1",
            )?;
            let mut rows = stmt.query([norm])?;
            let mut found: Option<(ArtistId, String)> = None;
            while let Some(r) = rows.next()? {
                let uuid: [u8; 16] = r.get("public_uuid")?;
                let name: String = r.get("display_name")?;
                let id: ArtistId = Id::from_bytes(uuid).into();
                if let Some((existing, _)) = &found {
                    if *existing != id {
                        return Ok(None);
                    }
                } else {
                    found = Some((id, name));
                }
            }
            Ok(found)
        })
    }

    fn load_credit_targets(
        &self,
        only_release: Option<ReleaseId>,
    ) -> Result<Vec<AlbumLookupTarget>, Error> {
        self.resolver.with_consistent_resident(
            || {
                self.read(|conn| {
                    let wm = watermarks(conn)?;
                    let releases = if let Some(rel_id) = only_release {
                        let uuid: Id = rel_id.into();
                        let row = conn
                            .prepare_cached(
                                "SELECT r.id AS id,
                                        r.public_uuid AS public_uuid,
                                        rg.public_uuid AS group_uuid,
                                        r.display_title AS display_title,
                                        ac.display_text AS artist_text,
                                        r.display_year AS display_year
                                 FROM entity e
                                 LEFT JOIN entity_successor es ON es.entity_id = e.id
                                 JOIN release r ON r.id = coalesce(es.successor_id, e.id)
                                 JOIN release_group rg ON rg.id = r.release_group_id
                                 LEFT JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
                                 WHERE e.public_uuid = ?1 AND e.kind = 'release'",
                            )?
                            .query_row([uuid.as_bytes()], |r| {
                                let pub_uuid: [u8; 16] = r.get("public_uuid")?;
                                let grp_uuid: [u8; 16] = r.get("group_uuid")?;
                                Ok(ReleaseRow {
                                    row_id: r.get("id")?,
                                    release_id: Id::from_bytes(pub_uuid).into(),
                                    release_group_id: Id::from_bytes(grp_uuid).into(),
                                    title: r.get("display_title")?,
                                    artist_text: r.get("artist_text")?,
                                    year: r.get("display_year")?,
                                })
                            })
                            .optional()?;
                        row.into_iter().collect()
                    } else {
                        let mut stmt = conn.prepare_cached(
                            "SELECT r.id AS id,
                                    r.public_uuid AS public_uuid,
                                    rg.public_uuid AS group_uuid,
                                    r.display_title AS display_title,
                                    ac.display_text AS artist_text,
                                    r.display_year AS display_year
                             FROM release r
                             JOIN release_group rg ON rg.id = r.release_group_id
                             LEFT JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
                             WHERE EXISTS (SELECT 1 FROM track t WHERE t.release_id = r.id)
                             ORDER BY r.id ASC",
                        )?;
                        stmt.query_map([], |r| {
                            let pub_uuid: [u8; 16] = r.get("public_uuid")?;
                            let grp_uuid: [u8; 16] = r.get("group_uuid")?;
                            Ok(ReleaseRow {
                                row_id: r.get("id")?,
                                release_id: Id::from_bytes(pub_uuid).into(),
                                release_group_id: Id::from_bytes(grp_uuid).into(),
                                title: r.get("display_title")?,
                                artist_text: r.get("artist_text")?,
                                year: r.get("display_year")?,
                            })
                        })?
                        .collect::<Result<Vec<_>, _>>()?
                    };

                    if releases.is_empty() {
                        return Ok(SnapState::Done(Vec::new()));
                    }

                    let mut tracks_by_release: HashMap<i64, Vec<TrackRow>> = HashMap::new();
                    let mut track_stmt = conn.prepare_cached(
                        "SELECT t.id AS id,
                                t.public_uuid AS public_uuid,
                                t.release_id AS release_id,
                                rec.public_uuid AS recording_uuid,
                                t.display_disc_number AS disc_number,
                                t.display_track_number AS track_number,
                                t.display_title AS display_title
                         FROM track t
                         JOIN recording rec ON rec.id = t.recording_id
                         WHERE t.release_id = ?1
                         ORDER BY (t.display_disc_number IS NULL), t.display_disc_number,
                                  (t.display_track_number IS NULL), t.display_track_number,
                                  t.id",
                    )?;
                    for rel in &releases {
                        let rows = track_stmt
                            .query_map([rel.row_id], |r| {
                                let track_uuid: [u8; 16] = r.get("public_uuid")?;
                                let rec_uuid: [u8; 16] = r.get("recording_uuid")?;
                                Ok(TrackRow {
                                    row_id: r.get("id")?,
                                    release_row_id: r.get("release_id")?,
                                    track_id: Id::from_bytes(track_uuid).into(),
                                    recording_id: Id::from_bytes(rec_uuid).into(),
                                    disc: r.get("disc_number")?,
                                    track: r.get("track_number")?,
                                    title: r.get("display_title")?,
                                })
                            })?
                            .collect::<Result<Vec<_>, _>>()?;
                        tracks_by_release.insert(rel.row_id, rows);
                    }
                    drop(track_stmt);

                    Ok(SnapState::NeedResident {
                        rev: wm.rev,
                        cat_rev: wm.catalog_rev,
                        proj_rev: wm.projected_catalog_rev,
                        snap: TargetSnap {
                            releases,
                            tracks_by_release,
                        },
                    })
                })
            },
            |snap, resident| {
                let mut rel_mbids: HashMap<i64, BTreeSet<String>> = HashMap::new();
                let mut group_mbids: HashMap<i64, BTreeSet<String>> = HashMap::new();
                let mut album_artist_mbids: HashMap<i64, BTreeSet<String>> = HashMap::new();
                let mut track_rec_mbids: HashMap<i64, BTreeSet<String>> = HashMap::new();
                let mut track_artist_mbids: HashMap<i64, BTreeSet<String>> = HashMap::new();

                for item in &resident.library.items {
                    if item.retired {
                        continue;
                    }
                    let Some(cur) = item.current else {
                        continue;
                    };
                    if let Some(rel) = cur.release {
                        let eff_rel = if !resident.shown.successors.is_empty() {
                            ReleaseKey::from_raw(
                                follow_merge(
                                    &resident.shown.successors,
                                    EntityKey::from_raw(rel.raw()),
                                )
                                .raw(),
                            )
                        } else {
                            follow_merge(&resident.library.release_merges, rel)
                        };
                        let raw_rel = eff_rel.raw();
                        if let Some(id) = item.facts.release_mbid.as_deref().and_then(mbid) {
                            rel_mbids.entry(raw_rel).or_default().insert(id);
                        }
                        if let Some(id) = item.facts.release_group_mbid.as_deref().and_then(mbid) {
                            group_mbids.entry(raw_rel).or_default().insert(id);
                        }
                        for artist in &item.facts.album_artist_mbids {
                            if let Some(id) = mbid(artist) {
                                album_artist_mbids.entry(raw_rel).or_default().insert(id);
                            }
                        }
                    }
                    if let Some(app) = cur.appearance {
                        let eff_track = if !resident.shown.successors.is_empty() {
                            TrackKey::from_raw(
                                follow_merge(
                                    &resident.shown.successors,
                                    EntityKey::from_raw(app.raw()),
                                )
                                .raw(),
                            )
                        } else {
                            follow_merge(&resident.library.track_merges, app)
                        };
                        let raw_track = eff_track.raw();
                        if let Some(id) = item.facts.recording_mbid.as_deref().and_then(mbid) {
                            track_rec_mbids.entry(raw_track).or_default().insert(id);
                        }
                        for artist in &item.facts.artist_mbids {
                            if let Some(id) = mbid(artist) {
                                track_artist_mbids.entry(raw_track).or_default().insert(id);
                            }
                        }
                    }
                }

                let mut out = Vec::with_capacity(snap.releases.len());
                for rel in snap.releases {
                    let mb_set = rel_mbids.remove(&rel.row_id).unwrap_or_default();
                    let (release_mbid, release_mbid_conflict) = match mb_set.len() {
                        0 => (None, false),
                        1 => (mb_set.into_iter().next(), false),
                        _ => (None, true),
                    };
                    let rg_set = group_mbids.remove(&rel.row_id).unwrap_or_default();
                    let release_group_mbid = if rg_set.len() == 1 {
                        rg_set.into_iter().next()
                    } else {
                        None
                    };
                    let artists: Vec<String> = album_artist_mbids
                        .remove(&rel.row_id)
                        .unwrap_or_default()
                        .into_iter()
                        .collect();
                    let track_rows = snap
                        .tracks_by_release
                        .get(&rel.row_id)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let tracks = track_rows
                        .iter()
                        .filter(|t| t.release_row_id == rel.row_id)
                        .map(|t| {
                            let rec_set = track_rec_mbids.get(&t.row_id);
                            let recording_mbid = rec_set
                                .filter(|s| s.len() == 1)
                                .and_then(|s| s.iter().next().cloned());
                            let artist_mbids = track_artist_mbids
                                .get(&t.row_id)
                                .map(|s| s.iter().cloned().collect())
                                .unwrap_or_default();
                            LocalTrackTarget {
                                track_id: t.track_id,
                                recording_id: t.recording_id,
                                disc: t.disc,
                                track: t.track,
                                title: t.title.clone(),
                                recording_mbid,
                                artist_mbids,
                            }
                        })
                        .collect();
                    out.push(AlbumLookupTarget {
                        release_id: rel.release_id,
                        release_group_id: rel.release_group_id,
                        title: rel.title,
                        artist_text: rel.artist_text,
                        year: rel.year,
                        release_mbid,
                        release_mbid_conflict,
                        release_group_mbid,
                        album_artist_mbids: artists,
                        tracks,
                    });
                }
                Ok(out)
            },
        )
    }
}
