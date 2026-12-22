//! The listener's whole history as the History tab draws it: the plays of
//! each month, in layers by the year each artist was first heard ("History
//! tab and Lean back" in docs/internals/desktop.md).
//!
//! Each displayed month includes all counted, non-excluded plays with an
//! eligible local date in that month (instant at or before now, via
//! `ritornel_domain::history::classify_play`). Artists come from `heard_artist`
//! links so every river artist carries an addressable reference
//! (`artistRefs`), while each play contributes once to one layer so the layers
//! of a month always sum to that month's total.

use std::collections::{BTreeMap, HashMap};

use ritornel_contract::{ArtistId, HistoryStream, HistorySubject, StreamLayer};
use ritornel_domain::history::{PlayDisposition, classify_play};
use ritornel_domain::normalize::{artist_key, artist_spelling};
use ritornel_store::HistorySnapshotToken;
use rusqlite::{Connection, OptionalExtension};

use crate::history_heard::{
    FastHashMap, IdMap, QueuedCapture, ResolvedHeardArtist, load_heard_artists,
    resolve_queued_track, revision,
};
use crate::{Error, Id, Today};

/// How many artists a layer names for each month.
const NAMED: usize = 3;

/// Sentinel for an unlinked or missing artist index in `IdMap<u32>`.
pub(crate) const NO_ARTIST: u32 = u32::MAX;

/// Every counted, dated play of listener `?1` together with its `play_event_artist`
/// links in one pass: drives `play_event` in `play_event_counted` order (nearly
/// sequential rowid order) and joins `play_event_artist` via its covering unique
/// index `sqlite_autoindex_play_event_artist_1`. Rows for the same `pe.id`
/// arrive consecutively.
pub(crate) const STREAM_PLAYS_WITH_ARTISTS_SQL: &str = "
SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms,
       pa.id AS link_id, pa.heard_artist_id AS ha_id
FROM play_event pe INDEXED BY play_event_counted
LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id
WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0
  AND pe.local_date_ymd IS NOT NULL";

/// Canonical identity of one artist on the river.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum RiverArtistKey {
    Library(i64),
    Named(i64),
    Fallback(String),
    Nobody,
}

/// Stored metadata for one river artist; [`HistorySubject`] is built lazily
/// only for the few artists that actually appear in a month's top 3.
#[derive(Default)]
pub(crate) struct RiverArtistEntry {
    pub(crate) name: String,
    pub(crate) artist_id: Option<ArtistId>,
    pub(crate) key: String,
}

/// Shared artist registration state built in deterministic `heard_artist.id`
/// order, used by both `history.stream` and `history.span(layers: first_played_year)`.
pub(crate) struct RiverArtistRegistry {
    pub(crate) index_by_key: FastHashMap<RiverArtistKey, u32>,
    pub(crate) entries: Vec<RiverArtistEntry>,
    pub(crate) first_month: Vec<i64>,
    pub(crate) ha_to_idx: IdMap<u32>,
    pub(crate) idx_to_hids: Vec<Vec<i64>>,
}

/// Registers every `heard_artist` row in ascending ID order so river indices
/// are deterministic across calls and maps both `ha_id -> idx` and
/// `idx -> Vec<ha_id>`.
pub(crate) fn register_river_artists(
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
) -> RiverArtistRegistry {
    let mut index_by_key: FastHashMap<RiverArtistKey, u32> =
        FastHashMap::with_capacity_and_hasher(heard_artists.len(), Default::default());
    let mut entries: Vec<RiverArtistEntry> = Vec::with_capacity(heard_artists.len());
    let mut first_month: Vec<i64> = Vec::with_capacity(heard_artists.len());
    let mut idx_to_hids: Vec<Vec<i64>> = Vec::with_capacity(heard_artists.len());
    let mut ha_pairs: Vec<(i64, u32)> = Vec::with_capacity(heard_artists.len());
    let mut ordered_heard: Vec<(i64, &ResolvedHeardArtist)> = heard_artists
        .iter()
        .map(|(&ha_id, info)| (ha_id, info))
        .collect();
    ordered_heard.sort_unstable_by_key(|&(ha_id, _)| ha_id);
    for (ha_id, info) in ordered_heard {
        let key = match info.canonical_artist {
            Some(cid) => RiverArtistKey::Library(cid),
            None => RiverArtistKey::Named(ha_id),
        };
        let idx = match index_by_key.get(&key) {
            Some(&idx) => idx,
            None => {
                let idx = u32::try_from(entries.len()).unwrap_or(u32::MAX - 1);
                entries.push(RiverArtistEntry {
                    name: info.name.clone(),
                    artist_id: info.artist_id,
                    key: info.key.clone(),
                });
                first_month.push(i64::MAX);
                idx_to_hids.push(Vec::new());
                index_by_key.insert(key, idx);
                idx
            }
        };
        if let Some(hids) = idx_to_hids.get_mut(idx as usize) {
            hids.push(ha_id);
        }
        ha_pairs.push((ha_id, idx));
    }
    RiverArtistRegistry {
        index_by_key,
        entries,
        first_month,
        ha_to_idx: IdMap::from_pairs(ha_pairs, NO_ARTIST),
        idx_to_hids,
    }
}

impl RiverArtistEntry {
    fn subject(&self) -> Option<HistorySubject> {
        if let Some(id) = self.artist_id {
            Some(HistorySubject::artist_id(id))
        } else if !self.key.is_empty() {
            Some(HistorySubject::artist_key(self.key.clone()))
        } else {
            None
        }
    }
}

/// One layer as it is gathered: its plays in each month, and in each month
/// its artists with their plays.
type Layering = (Vec<u64>, Vec<FastHashMap<u32, u64>>);

/// A month as a number that counts up by one a month.
#[inline]
pub(crate) fn month_of(date: i64) -> i64 {
    (date / 10_000) * 12 + (date / 100 % 100 - 1)
}

/// Registers a canonical river artist (used by the rare unlinked fallback and
/// Nobody paths), returning its index.
fn intern_artist(
    index_by_key: &mut FastHashMap<RiverArtistKey, u32>,
    entries: &mut Vec<RiverArtistEntry>,
    first_month: &mut Vec<i64>,
    key: RiverArtistKey,
    entry: RiverArtistEntry,
    month: i64,
) -> u32 {
    match index_by_key.get(&key) {
        Some(&idx) => {
            if let Some(slot) = first_month.get_mut(idx as usize)
                && month < *slot
            {
                *slot = month;
            }
            idx
        }
        None => {
            let idx = u32::try_from(entries.len()).unwrap_or(u32::MAX - 1);
            entries.push(entry);
            first_month.push(month);
            index_by_key.insert(key, idx);
            idx
        }
    }
}

/// Resolves the credit ID for a recording/track pair, following `entity_successor`.
fn credit_id_for(
    connection: &Connection,
    rec_id: i64,
    track_id: Option<i64>,
) -> Result<Option<i64>, Error> {
    if let Some(track_id) = track_id {
        let track_credit: Option<i64> = connection
            .prepare_cached(
                "SELECT cta.display_artist_credit_id
                 FROM track ta
                 LEFT JOIN entity_successor sta ON sta.entity_id = ta.id
                 JOIN track cta ON cta.id = coalesce(sta.successor_id, ta.id)
                 WHERE ta.id = ?1",
            )?
            .query_row([track_id], |row| row.get(0))
            .optional()?
            .flatten();
        if track_credit.is_some() {
            return Ok(track_credit);
        }
    }
    Ok(connection
        .prepare_cached(
            "SELECT cr.display_artist_credit_id
             FROM recording r
             LEFT JOIN entity_successor sr ON sr.entity_id = r.id
             JOIN recording cr ON cr.id = coalesce(sr.successor_id, r.id)
             WHERE r.id = ?1",
        )?
        .query_row([rec_id], |row| row.get(0))
        .optional()?
        .flatten())
}

/// Fallback for dated plays with no `play_event_artist` rows yet (such as
/// pre-upgrade unbound captures or display-text-only bound credits before a
/// rebuild runs), preserving artist attribution without requiring a migration.
pub(crate) fn fallback_unlinked_plays(
    connection: &Connection,
    unlinked: &[(i64, i64)],
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    index_by_key: &mut FastHashMap<RiverArtistKey, u32>,
    entries: &mut Vec<RiverArtistEntry>,
    first_month: &mut Vec<i64>,
) -> Result<Vec<(i64, u32)>, Error> {
    let ids: Vec<i64> = unlinked.iter().map(|&(pe_id, _)| pe_id).collect();
    let json = serde_json::to_string(&ids)?;
    let mut statement = connection.prepare_cached(
        "SELECT pe.id AS pe_id, pe.recording_id AS rec_id, pe.track_id AS track_id,
                o.kind AS kind, o.record AS record
         FROM play_event pe
         LEFT JOIN play_event_observation peo
           ON peo.play_event_id = pe.id AND peo.role = 'primary'
         LEFT JOIN history_observation o ON o.id = peo.observation_id
         WHERE pe.id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut credit_artists = connection.prepare_cached(
        "SELECT coalesce(sa.successor_id, acn.artist_id) AS cid,
                ca.public_uuid AS cuuid,
                ca.display_name AS cname
         FROM artist_credit_name acn
         LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
         JOIN artist ca ON ca.id = coalesce(sa.successor_id, acn.artist_id)
         WHERE acn.artist_credit_id = ?1
         GROUP BY cid
         ORDER BY min(acn.position)",
    )?;
    let mut credit_text =
        connection.prepare_cached("SELECT display_text FROM artist_credit WHERE id = ?1")?;

    let month_by_pe: FastHashMap<i64, i64> = unlinked.iter().copied().collect();
    let mut resolved: FastHashMap<i64, u32> = FastHashMap::default();

    let mut rows = statement.query([json])?;
    while let Some(row) = rows.next()? {
        let pe_id: i64 = row.get("pe_id")?;
        let Some(&month) = month_by_pe.get(&pe_id) else {
            continue;
        };
        let rec_id: Option<i64> = row.get("rec_id")?;
        let track_id: Option<i64> = row.get("track_id")?;
        let kind: Option<String> = row.get("kind")?;
        let record: Option<String> = row.get("record")?;
        let credit_id = match (rec_id, kind.as_deref(), record.as_deref()) {
            (Some(rec_id), _, _) => credit_id_for(connection, rec_id, track_id)?,
            (None, Some("capture"), Some(raw)) => {
                let QueuedCapture { track_id } = serde_json::from_str(raw)?;
                match track_id
                    .map(|tid| resolve_queued_track(connection, tid))
                    .transpose()?
                    .flatten()
                {
                    Some((track_id, rec_id)) => credit_id_for(connection, rec_id, Some(track_id))?,
                    None => None,
                }
            }
            _ => None,
        };
        let Some(credit_id) = credit_id else {
            continue;
        };
        let library_artists: Vec<(i64, [u8; 16], String)> = credit_artists
            .query_map([credit_id], |r| {
                Ok((
                    r.get("cid")?,
                    r.get("cuuid")?,
                    r.get::<_, Option<String>>("cname")?.unwrap_or_default(),
                ))
            })?
            .collect::<Result<_, _>>()?;
        if !library_artists.is_empty() {
            let mut chosen = None;
            for (cid, cuuid, name) in library_artists {
                let idx = intern_artist(
                    index_by_key,
                    entries,
                    first_month,
                    RiverArtistKey::Library(cid),
                    RiverArtistEntry {
                        name,
                        artist_id: Some(Id::from_bytes(cuuid).into()),
                        key: String::new(),
                    },
                    month,
                );
                if chosen.is_none() {
                    chosen = Some(idx);
                }
            }
            if let Some(idx) = chosen {
                resolved.insert(pe_id, idx);
            }
            continue;
        }
        let text: Option<String> = credit_text
            .query_row([credit_id], |r| r.get("display_text"))
            .optional()?
            .flatten();
        if let Some(text) = text {
            let key = artist_key(&text);
            let spelling = artist_spelling(&text);
            if key.is_empty() {
                continue;
            }
            let existing: Option<i64> = connection
                .prepare_cached("SELECT id FROM heard_artist WHERE name_key = ?1")?
                .query_row([&key], |r| r.get(0))
                .optional()?;
            let (artist_key_id, entry) = match existing
                .and_then(|ha_id| heard_artists.get(&ha_id).map(|info| (ha_id, info)))
            {
                Some((ha_id, info)) => {
                    let key_id = match info.canonical_artist {
                        Some(cid) => RiverArtistKey::Library(cid),
                        None => RiverArtistKey::Named(ha_id),
                    };
                    (
                        key_id,
                        RiverArtistEntry {
                            name: info.name.clone(),
                            artist_id: info.artist_id,
                            key: info.key.clone(),
                        },
                    )
                }
                None => (
                    RiverArtistKey::Fallback(key.clone()),
                    RiverArtistEntry {
                        name: spelling,
                        artist_id: None,
                        key,
                    },
                ),
            };
            let idx = intern_artist(
                index_by_key,
                entries,
                first_month,
                artist_key_id,
                entry,
                month,
            );
            resolved.insert(pe_id, idx);
        }
    }
    let mut out = Vec::with_capacity(unlinked.len());
    for &(pe_id, month) in unlinked {
        let idx = match resolved.get(&pe_id) {
            Some(&idx) => idx,
            None => intern_artist(
                index_by_key,
                entries,
                first_month,
                RiverArtistKey::Nobody,
                RiverArtistEntry::default(),
                month,
            ),
        };
        out.push((month, idx));
    }
    Ok(out)
}

fn stream(connection: &Connection, listener: Id, today: Today) -> Result<HistoryStream, Error> {
    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;

    let heard_artists = load_heard_artists(connection)?;
    let RiverArtistRegistry {
        mut index_by_key,
        mut entries,
        mut first_month,
        ha_to_idx,
        idx_to_hids: _,
    } = register_river_artists(&heard_artists);

    let mut played: Vec<(i64, u32)> = Vec::new();
    let mut unlinked: Vec<(i64, i64)> = Vec::new();
    let mut start: Option<i64> = None;
    let mut latest: Option<i64> = None;
    {
        let mut statement = connection.prepare_cached(STREAM_PLAYS_WITH_ARTISTS_SQL)?;
        let c_pe = statement.column_index("pe_id")?;
        let c_date = statement.column_index("local_date")?;
        let c_at = statement.column_index("at_ms")?;
        let c_link = statement.column_index("link_id")?;
        let c_ha = statement.column_index("ha_id")?;
        let mut rows = statement.query([listener])?;
        let mut cur_pe: i64 = i64::MIN;
        let mut cur_month: i64 = i64::MIN;
        let mut cur_eligible = false;
        let mut best_link: i64 = i64::MAX;
        let mut best_artist: u32 = NO_ARTIST;

        while let Some(row) = rows.next()? {
            let pe_id: i64 = row.get(c_pe)?;
            if pe_id != cur_pe {
                if cur_eligible {
                    if best_artist != NO_ARTIST {
                        played.push((cur_month, best_artist));
                    } else {
                        unlinked.push((cur_pe, cur_month));
                    }
                }
                cur_pe = pe_id;
                best_link = i64::MAX;
                best_artist = NO_ARTIST;
                let local_date: Option<i64> = row.get(c_date)?;
                let at_ms: Option<i64> = row.get(c_at)?;
                if let PlayDisposition::Dated { local_date, .. } =
                    classify_play(true, false, at_ms, local_date, today.now_ms)
                {
                    let month = month_of(local_date);
                    start = Some(start.map_or(month, |s| s.min(month)));
                    latest = Some(latest.map_or(month, |l| l.max(month)));
                    cur_month = month;
                    cur_eligible = true;
                } else {
                    cur_eligible = false;
                }
            }
            if !cur_eligible {
                continue;
            }
            if let (Some(link_id), Some(ha_id)) = (
                row.get::<_, Option<i64>>(c_link)?,
                row.get::<_, Option<i64>>(c_ha)?,
            ) && let Some(artist_idx) = ha_to_idx.get(ha_id, NO_ARTIST)
            {
                if let Some(slot) = first_month.get_mut(artist_idx as usize)
                    && cur_month < *slot
                {
                    *slot = cur_month;
                }
                if link_id < best_link {
                    best_link = link_id;
                    best_artist = artist_idx;
                }
            }
        }
        if cur_eligible {
            if best_artist != NO_ARTIST {
                played.push((cur_month, best_artist));
            } else {
                unlinked.push((cur_pe, cur_month));
            }
        }
    }

    let Some(start) = start else {
        return Ok(HistoryStream {
            from_month: None,
            months: 0,
            total: Vec::new(),
            layers: Vec::new(),
            artists: Vec::new(),
            artist_refs: Some(Vec::new()),
            days_left_out: 0,
            library_revision,
        });
    };

    if !unlinked.is_empty() {
        let extra = fallback_unlinked_plays(
            connection,
            &unlinked,
            &heard_artists,
            &mut index_by_key,
            &mut entries,
            &mut first_month,
        )?;
        played.extend(extra);
    }

    let end =
        (i64::from(today.year) * 12 + i64::from(today.month) - 1).max(latest.unwrap_or(start));
    let months = usize::try_from(end - start + 1).unwrap_or(0);
    let at = |month: i64| {
        usize::try_from(month - start)
            .ok()
            .filter(|&at| at < months)
    };

    let mut total = vec![0_u64; months];
    let mut layers: BTreeMap<i64, Layering> = BTreeMap::new();
    for (month, artist) in played {
        let Some(slot) = at(month) else {
            continue;
        };
        let Some(&found) = first_month.get(artist as usize) else {
            continue;
        };
        if found == i64::MAX {
            continue;
        }
        let (sums, most) = layers
            .entry(found.div_euclid(12))
            .or_insert_with(|| (vec![0; months], vec![FastHashMap::default(); months]));
        if let (Some(sum), Some(month_total), Some(month_artists)) =
            (sums.get_mut(slot), total.get_mut(slot), most.get_mut(slot))
        {
            *sum += 1;
            *month_total += 1;
            *month_artists.entry(artist).or_default() += 1;
        }
    }

    // Only the artists a layer names are sent, each once, with parallel refs.
    let mut sent: FastHashMap<u32, u32> = FastHashMap::default();
    let mut artists: Vec<String> = Vec::new();
    let mut artist_refs: Vec<Option<HistorySubject>> = Vec::new();
    let layers = layers
        .into_iter()
        .map(|(year, (plays, most))| StreamLayer {
            year: i32::try_from(year).unwrap_or(0),
            plays,
            most: most
                .into_iter()
                .map(|month| {
                    let mut ranked: Vec<(u64, u32)> =
                        month.into_iter().map(|(artist, n)| (n, artist)).collect();
                    ranked.sort_unstable_by(|a, b| {
                        b.0.cmp(&a.0)
                            .then_with(|| {
                                entries
                                    .get(a.1 as usize)
                                    .map(|e| e.name.as_str())
                                    .cmp(&entries.get(b.1 as usize).map(|e| e.name.as_str()))
                            })
                            .then(a.1.cmp(&b.1))
                    });
                    ranked
                        .into_iter()
                        .take(NAMED)
                        .map(|(_, artist)| {
                            *sent.entry(artist).or_insert_with(|| {
                                let (name, artist_ref) = entries
                                    .get(artist as usize)
                                    .map(|e| (e.name.clone(), e.subject()))
                                    .unwrap_or_default();
                                artists.push(name);
                                artist_refs.push(artist_ref);
                                u32::try_from(artists.len() - 1).unwrap_or(0)
                            })
                        })
                        .collect()
                })
                .collect(),
        })
        .collect();

    Ok(HistoryStream {
        from_month: Some(format!(
            "{:04}-{:02}",
            start.div_euclid(12),
            start.rem_euclid(12) + 1
        )),
        months: u32::try_from(months).unwrap_or(0),
        total,
        layers,
        artists,
        artist_refs: Some(artist_refs),
        days_left_out: 0,
        library_revision,
    })
}

impl crate::History<'_> {
    /// `listener`'s whole history as the History tab draws it, up to the
    /// month of `today`.
    pub fn history_stream(&self, listener: Id, today: Today) -> Result<HistoryStream, Error> {
        self.read_snapshot(move |connection| stream(connection, listener, today))
    }
}
