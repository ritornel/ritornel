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

use ritornel_contract::{HistoryStream, StreamArtistRef, StreamLayer};
use ritornel_domain::history::{PlayDisposition, classify_play};
use ritornel_domain::normalize::{artist_key, artist_spelling};
use ritornel_store::HistorySnapshotToken;
use rusqlite::{Connection, OptionalExtension};

use crate::history_heard::{
    QueuedCapture, ResolvedHeardArtist, load_heard_artists, resolve_queued_track, revision,
};
use crate::{Error, Id, Today};

/// How many artists a layer names for each month.
const NAMED: usize = 3;

/// Every counted, dated play of listener `?1`, seeking `counted_date`.
pub(crate) const STREAM_PLAYS_SQL: &str = "
SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms
FROM play_event pe
WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0
  AND pe.local_date_ymd IS NOT NULL";

/// Every counted, dated play-to-artist link of listener `?1`, pinned to
/// `play_event_artist_listed` so the planner never falls back to a table scan.
pub(crate) const STREAM_ARTISTS_SQL: &str = "
SELECT pa.play_event_id AS pe_id, pa.heard_artist_id AS ha_id, pa.id AS link_id
FROM play_event_artist pa INDEXED BY play_event_artist_listed
WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.local_date_ymd IS NOT NULL";

/// Canonical identity of one artist on the river.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RiverArtistKey {
    Library(i64),
    Named(i64),
    Fallback(String),
    Nobody,
}

/// Compact per-play credit storage avoiding heap allocation for solo tracks.
enum PlayCredits {
    None,
    One((i64, usize)),
    Many(Vec<(i64, usize)>),
}

impl PlayCredits {
    fn push(&mut self, entry: (i64, usize)) {
        match self {
            Self::None => *self = Self::One(entry),
            Self::One(first) => *self = Self::Many(vec![*first, entry]),
            Self::Many(list) => list.push(entry),
        }
    }

    fn as_slice(&self) -> &[(i64, usize)] {
        match self {
            Self::None => &[],
            Self::One(one) => std::slice::from_ref(one),
            Self::Many(list) => list.as_slice(),
        }
    }
}

/// One layer as it is gathered: its plays in each month, and in each month
/// its artists with their plays.
type Layering = (Vec<u64>, Vec<HashMap<usize, u64>>);

/// A month as a number that counts up by one a month.
fn month_of(date: i64) -> i64 {
    (date / 10_000) * 12 + (date / 100 % 100 - 1)
}

/// Picks which credited artist determines a multi-artist play's river layer so
/// that the layers of a month always sum to that month's total.
///
/// Currently selects the first-credited artist (lowest `play_event_artist.id`).
/// Isolated here so choosing the earliest first-heard year instead is a single
/// localized change.
fn pick_layer_artist(credits: &[(i64, usize)], _first_month: &[i64]) -> Option<usize> {
    credits
        .iter()
        .min_by_key(|(link_id, _)| *link_id)
        .map(|(_, artist)| *artist)
}

/// Registers a canonical river artist, returning its index.
fn intern_artist(
    index_by_key: &mut HashMap<RiverArtistKey, usize>,
    entries: &mut Vec<(String, StreamArtistRef)>,
    first_month: &mut Vec<i64>,
    key: RiverArtistKey,
    name: &str,
    artist_ref: StreamArtistRef,
    month: i64,
) -> usize {
    match index_by_key.get(&key) {
        Some(&idx) => {
            if let Some(slot) = first_month.get_mut(idx)
                && month < *slot
            {
                *slot = month;
            }
            idx
        }
        None => {
            let idx = entries.len();
            entries.push((name.to_owned(), artist_ref));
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
fn fallback_unlinked_plays(
    connection: &Connection,
    unlinked: &[i64],
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    play_months: &mut HashMap<i64, (i64, PlayCredits)>,
    index_by_key: &mut HashMap<RiverArtistKey, usize>,
    entries: &mut Vec<(String, StreamArtistRef)>,
    first_month: &mut Vec<i64>,
) -> Result<(), Error> {
    let json = serde_json::to_string(unlinked)?;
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

    let mut rows = statement.query([json])?;
    while let Some(row) = rows.next()? {
        let pe_id: i64 = row.get("pe_id")?;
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
        let Some((month, credits)) = play_months.get_mut(&pe_id) else {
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
            for (pos, (cid, cuuid, name)) in library_artists.into_iter().enumerate() {
                let artist_ref = StreamArtistRef {
                    artist_id: Some(Id::from_bytes(cuuid).into()),
                    key: Some(artist_key(&name)),
                };
                let idx = intern_artist(
                    index_by_key,
                    entries,
                    first_month,
                    RiverArtistKey::Library(cid),
                    &name,
                    artist_ref,
                    *month,
                );
                credits.push((i64::try_from(pos).unwrap_or(i64::MAX), idx));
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
            let (artist_key_id, shown_name, artist_ref) = match existing
                .and_then(|ha_id| heard_artists.get(&ha_id).map(|info| (ha_id, info)))
            {
                Some((ha_id, info)) => {
                    let key_id = match info.canonical_artist {
                        Some(cid) => RiverArtistKey::Library(cid),
                        None => RiverArtistKey::Named(ha_id),
                    };
                    let artist_ref = StreamArtistRef {
                        artist_id: info.artist_id,
                        key: Some(info.key.clone()),
                    };
                    (key_id, info.name.as_str(), artist_ref)
                }
                None => (
                    RiverArtistKey::Fallback(key.clone()),
                    spelling.as_str(),
                    StreamArtistRef {
                        artist_id: None,
                        key: Some(key),
                    },
                ),
            };
            let idx = intern_artist(
                index_by_key,
                entries,
                first_month,
                artist_key_id,
                shown_name,
                artist_ref,
                *month,
            );
            credits.push((0, idx));
        }
    }
    Ok(())
}

fn stream(connection: &Connection, listener: Id, today: Today) -> Result<HistoryStream, Error> {
    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;

    let mut play_months: HashMap<i64, (i64, PlayCredits)> = HashMap::new();
    let mut start: Option<i64> = None;
    {
        let mut statement = connection.prepare_cached(STREAM_PLAYS_SQL)?;
        let mut rows = statement.query([listener])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get("pe_id")?;
            let local_date: Option<i64> = row.get("local_date")?;
            let at_ms: Option<i64> = row.get("at_ms")?;
            let PlayDisposition::Dated { local_date, .. } =
                classify_play(true, false, at_ms, local_date, today.now_ms)
            else {
                continue;
            };
            let month = month_of(local_date);
            start = Some(start.map_or(month, |s| s.min(month)));
            play_months.insert(id, (month, PlayCredits::None));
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

    let heard_artists = load_heard_artists(connection)?;
    let mut index_by_key: HashMap<RiverArtistKey, usize> = HashMap::new();
    let mut entries: Vec<(String, StreamArtistRef)> = Vec::new();
    let mut first_month: Vec<i64> = Vec::new();

    {
        let mut statement = connection.prepare_cached(STREAM_ARTISTS_SQL)?;
        let mut rows = statement.query([listener])?;
        while let Some(row) = rows.next()? {
            let pe_id: i64 = row.get("pe_id")?;
            let Some((month, credits)) = play_months.get_mut(&pe_id) else {
                continue;
            };
            let ha_id: i64 = row.get("ha_id")?;
            let link_id: i64 = row.get("link_id")?;
            let Some(info) = heard_artists.get(&ha_id) else {
                continue;
            };
            let key = match info.canonical_artist {
                Some(cid) => RiverArtistKey::Library(cid),
                None => RiverArtistKey::Named(ha_id),
            };
            let artist_ref = StreamArtistRef {
                artist_id: info.artist_id,
                key: Some(info.key.clone()),
            };
            let artist_idx = intern_artist(
                &mut index_by_key,
                &mut entries,
                &mut first_month,
                key,
                &info.name,
                artist_ref,
                *month,
            );
            credits.push((link_id, artist_idx));
        }
    }

    let unlinked: Vec<i64> = play_months
        .iter()
        .filter_map(|(&pe_id, (_, credits))| matches!(credits, PlayCredits::None).then_some(pe_id))
        .collect();
    if !unlinked.is_empty() {
        fallback_unlinked_plays(
            connection,
            &unlinked,
            &heard_artists,
            &mut play_months,
            &mut index_by_key,
            &mut entries,
            &mut first_month,
        )?;
    }

    let end = (i64::from(today.year) * 12 + i64::from(today.month) - 1).max(start);
    let months = usize::try_from(end - start + 1).unwrap_or(0);
    let at = |month: i64| {
        usize::try_from(month - start)
            .ok()
            .filter(|&at| at < months)
    };

    // Ensure any still-unattributed play has a Nobody entry with its earliest
    // month before layering.
    for (month, credits) in play_months.values() {
        if matches!(credits, PlayCredits::None) {
            intern_artist(
                &mut index_by_key,
                &mut entries,
                &mut first_month,
                RiverArtistKey::Nobody,
                "",
                StreamArtistRef::default(),
                *month,
            );
        }
    }
    let nobody_idx = index_by_key.get(&RiverArtistKey::Nobody).copied();

    let mut total = vec![0_u64; months];
    let mut layers: BTreeMap<i64, Layering> = BTreeMap::new();
    for (month, credits) in play_months.values() {
        let Some(slot) = at(*month) else {
            continue;
        };
        let chosen = pick_layer_artist(credits.as_slice(), &first_month).or(nobody_idx);
        let Some(artist) = chosen else {
            continue;
        };
        let Some(&found) = first_month.get(artist) else {
            continue;
        };
        let (sums, most) = layers
            .entry(found.div_euclid(12))
            .or_insert_with(|| (vec![0; months], vec![HashMap::new(); months]));
        if let (Some(sum), Some(month_total), Some(month_artists)) =
            (sums.get_mut(slot), total.get_mut(slot), most.get_mut(slot))
        {
            *sum += 1;
            *month_total += 1;
            *month_artists.entry(artist).or_default() += 1;
        }
    }

    // Only the artists a layer names are sent, each once, with parallel refs.
    let mut sent: HashMap<usize, u32> = HashMap::new();
    let mut artists: Vec<String> = Vec::new();
    let mut artist_refs: Vec<StreamArtistRef> = Vec::new();
    let layers = layers
        .into_iter()
        .map(|(year, (plays, most))| StreamLayer {
            year: i32::try_from(year).unwrap_or(0),
            plays,
            most: most
                .into_iter()
                .map(|month| {
                    let mut ranked: Vec<(u64, usize)> =
                        month.into_iter().map(|(artist, n)| (n, artist)).collect();
                    ranked.sort_unstable_by(|a, b| {
                        b.0.cmp(&a.0)
                            .then_with(|| {
                                entries
                                    .get(a.1)
                                    .map(|e| e.0.as_str())
                                    .cmp(&entries.get(b.1).map(|e| e.0.as_str()))
                            })
                            .then(a.1.cmp(&b.1))
                    });
                    ranked
                        .into_iter()
                        .take(NAMED)
                        .map(|(_, artist)| {
                            *sent.entry(artist).or_insert_with(|| {
                                let (name, artist_ref) =
                                    entries.get(artist).cloned().unwrap_or_default();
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
