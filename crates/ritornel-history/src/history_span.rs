//! `history.span`: play counts, distinct listening days, date bounds, undated
//! count, and year, month, day, or hour buckets over a period, optionally
//! scoped to an artist, album, or song and optionally carrying each bucket's
//! top subjects.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::{
    DEFAULT_SPAN_TOP, DominantColor, HistorySpan, HistorySpanParams, HistorySubject, ImageId,
    MAX_SPAN_DAY_HOUR_DAYS, MAX_SPAN_DAYS, MAX_SPAN_LAYER_CELLS, MAX_SPAN_SERIES, MAX_SPAN_TOP,
    MAX_SPAN_TOP_BUCKETS, RecordingId, SpanBucket, SpanGranularity, SpanLayerPlays, SpanLayers,
    SpanSeries, SpanTopItem, SpanTopKind, SubjectSummary,
};
use ritornel_domain::history::{PlayDisposition, WhenFilter, classify_play};
use ritornel_store::HistorySnapshotToken;
use rusqlite::{Connection, OptionalExtension};

use crate::answer::{ROOM, wire_bytes};
use crate::history_heard::{
    ARTIST_TALLIES_ALL, CountedFilter, DATED_ARTISTS_RANGE, FastHashMap, FastHashSet,
    PLAY_ARTISTS_LOOKUP, PlayScope, ResolvedAlbum, ResolvedHeardArtist, ResolvedSubject,
    SmallCounts, SongInterner, SongPlaySink, UnboundSongPlay, UnboundSongResolver, best_spelling,
    build_song_albums, calendar_days_between, canonical_recording, cmp_artist_tie, cmp_titled_tie,
    describe_subject, for_each_counted_play, for_each_song_play, format_span_period,
    hydrate_album_art_and_artists, is_unbound_pair_identity, load_artist_images,
    load_bound_songs_meta, load_heard_artists, load_recording_fallback_covers, parse_date_range,
    parse_when, resolve_heard_albums_index, resolve_heard_albums_meta, resolve_subject, revision,
    span_bucket_key, span_needs_hour, unbound_artist_subject, unbound_song_subject,
    unowned_album_artists, validate_subject_shape,
};
use crate::history_pages::date;
use crate::history_plays::{cached_scrobble_title_key, when_masks};
use crate::history_stream::{
    NO_ARTIST, RiverArtistRegistry, STREAM_PLAYS_WITH_ARTISTS_SQL, fallback_unlinked_plays,
    month_of, register_river_artists,
};
use crate::{Error, Id, Today};

/// Lightweight all-time scan for `history.span` (`scope: None`, no `top`,
/// `by != hour`), seeking `play_event_counted` and reading only date and instant.
pub(crate) const SPAN_ALL_PLAYS_SQL: &str = concat!(
    "SELECT pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.utc_offset_minutes AS utc_offset_minutes ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
);

/// Variant of [`SPAN_ALL_PLAYS_SQL`] including `pe.local_hour` for `by: "hour"`.
pub(crate) const SPAN_ALL_PLAYS_HOUR_SQL: &str = concat!(
    "SELECT pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pe.utc_offset_minutes AS utc_offset_minutes ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
);

/// Single-pass all-time scan for `history.span` with `by: "hour"` and
/// `top: { kind: "artists" }`, seeking `play_event_counted` and joining
/// `play_event_artist` via its covering unique index so rows for the same
/// `pe.id` arrive together.
pub(crate) const SPAN_ALL_PLAYS_ARTISTS_HOUR_SQL: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pe.utc_offset_minutes AS utc_offset_minutes, ",
    "pa.heard_artist_id AS ha_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
);

/// Date-bounded all-music scan for `history.span` with `layers:
/// "artist_first_played_year"`, driving `counted_date` into `play_event_artist`'s
/// covering unique index so rows for the same `pe.id` arrive consecutively.
pub(crate) const SPAN_DATED_PLAYS_WITH_ARTISTS_SQL: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_dow AS local_dow, pe.local_hour AS local_hour, ",
    "pe.utc_offset_minutes AS utc_offset_minutes, ",
    "pe.heard_album_id AS heard_album_id, pa.id AS link_id, pa.heard_artist_id AS ha_id ",
    "FROM play_event pe INDEXED BY counted_date ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.local_date_ymd IS NOT NULL ",
    "AND pe.local_date_ymd >= ?2 AND pe.local_date_ymd <= ?3"
);

/// All-time scan for `history.span` with `layers: "artist_first_played_year"`
/// (when neither `fromDate` nor `toDate` is set), preserving undated/zoneless
/// rows for `HistorySpan.plays`/`undated` while computing exact
/// first-played-year cohorts in one pass.
pub(crate) const SPAN_ALL_PLAYS_WITH_ARTISTS_SQL: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_dow AS local_dow, pe.local_hour AS local_hour, ",
    "pe.utc_offset_minutes AS utc_offset_minutes, ",
    "pe.heard_album_id AS heard_album_id, pa.id AS link_id, pa.heard_artist_id AS ha_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
);

/// Single covering-index seek on `play_event_artist_listed` for one
/// `heard_artist_id`'s earliest counted, dated play at or before `now_ms`.
pub(crate) const ARTIST_FIRST_DATED_PLAY_SQL: &str = concat!(
    "SELECT local_date_ymd ",
    "FROM play_event_artist INDEXED BY play_event_artist_listed ",
    "WHERE listener_id = ?1 AND counted = 1 AND heard_artist_id = ?2 ",
    "AND local_date_ymd IS NOT NULL AND event_at_ms <= ?3 ",
    "ORDER BY local_date_ymd ASC ",
    "LIMIT 1"
);

macro_rules! span_adj_date_all_sql {
    ($cmp:literal, $dir:literal) => {
        concat!(
            "SELECT pe.local_date_ymd AS local_date ",
            "FROM play_event pe INDEXED BY counted_date ",
            "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
            "AND pe.local_date_ymd IS NOT NULL AND pe.local_date_ymd ",
            $cmp,
            " ?2 ",
            "AND pe.event_at_ms IS NOT NULL AND pe.event_at_ms <= ?3 ",
            "AND (?4 = 0 OR (pe.local_dow BETWEEN 0 AND 6 AND ((1 << pe.local_dow) & ?4) != 0)) ",
            "AND (?5 = 0 OR (pe.local_hour BETWEEN 0 AND 23 ",
            "AND ((1 << pe.local_hour) & ?5) != 0)) ",
            "ORDER BY pe.local_date_ymd ",
            $dir,
            " LIMIT 1"
        )
    };
}

macro_rules! span_adj_date_artist_sql {
    ($cmp:literal, $dir:literal) => {
        concat!(
            "SELECT pa.local_date_ymd AS local_date ",
            "FROM play_event_artist pa INDEXED BY play_event_artist_listed ",
            "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
            "WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 ",
            "AND pa.local_date_ymd IS NOT NULL AND pa.local_date_ymd ",
            $cmp,
            " ?3 ",
            "AND pa.event_at_ms IS NOT NULL AND pa.event_at_ms <= ?4 ",
            "AND pe.counts = 1 AND pe.excluded = 0 ",
            "AND (?5 = 0 OR (pe.local_dow BETWEEN 0 AND 6 AND ((1 << pe.local_dow) & ?5) != 0)) ",
            "AND (?6 = 0 OR (pe.local_hour BETWEEN 0 AND 23 ",
            "AND ((1 << pe.local_hour) & ?6) != 0)) ",
            "ORDER BY pa.local_date_ymd ",
            $dir,
            " LIMIT 1"
        )
    };
}

macro_rules! span_adj_date_album_sql {
    ($cmp:literal, $dir:literal) => {
        concat!(
            "SELECT pe.local_date_ymd AS local_date ",
            "FROM play_event pe INDEXED BY play_event_album_listed ",
            "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
            "AND pe.heard_album_id = ?2 ",
            "AND pe.local_date_ymd IS NOT NULL AND pe.local_date_ymd ",
            $cmp,
            " ?3 ",
            "AND pe.event_at_ms IS NOT NULL AND pe.event_at_ms <= ?4 ",
            "AND (?5 = 0 OR (pe.local_dow BETWEEN 0 AND 6 AND ((1 << pe.local_dow) & ?5) != 0)) ",
            "AND (?6 = 0 OR (pe.local_hour BETWEEN 0 AND 23 ",
            "AND ((1 << pe.local_hour) & ?6) != 0)) ",
            "ORDER BY pe.local_date_ymd ",
            $dir,
            " LIMIT 1"
        )
    };
}

macro_rules! span_adj_date_unbound_song_sql {
    ($cmp:literal, $dir:literal) => {
        concat!(
            "SELECT pa.play_event_id AS pe_id, pa.local_date_ymd AS local_date, ",
            "pe.source_item_id AS item_id ",
            "FROM play_event_artist pa INDEXED BY play_event_artist_listed ",
            "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
            "WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 ",
            "AND pa.local_date_ymd IS NOT NULL AND pa.local_date_ymd ",
            $cmp,
            " ?3 ",
            "AND pa.event_at_ms IS NOT NULL AND pa.event_at_ms <= ?4 ",
            "AND pe.counts = 1 AND pe.excluded = 0 AND pe.recording_id IS NULL ",
            "AND NOT EXISTS (SELECT 1 FROM play_event_artist earlier ",
            "  WHERE earlier.play_event_id = pa.play_event_id AND earlier.id < pa.id) ",
            "AND (?5 = 0 OR (pe.local_dow BETWEEN 0 AND 6 AND ((1 << pe.local_dow) & ?5) != 0)) ",
            "AND (?6 = 0 OR (pe.local_hour BETWEEN 0 AND 23 ",
            "AND ((1 << pe.local_hour) & ?6) != 0)) ",
            "ORDER BY pa.local_date_ymd ",
            $dir
        )
    };
}

/// Nearest qualifying date strictly before `fromDate` (all music, `counted_date`).
pub(crate) const SPAN_PREV_DATE_ALL: &str = span_adj_date_all_sql!("<", "DESC");
/// Nearest qualifying date strictly after `toDate` (all music, `counted_date`).
pub(crate) const SPAN_NEXT_DATE_ALL: &str = span_adj_date_all_sql!(">", "ASC");
/// Nearest qualifying date strictly before `fromDate` for one `heard_artist_id`.
pub(crate) const SPAN_PREV_DATE_ARTIST: &str = span_adj_date_artist_sql!("<", "DESC");
/// Nearest qualifying date strictly after `toDate` for one `heard_artist_id`.
pub(crate) const SPAN_NEXT_DATE_ARTIST: &str = span_adj_date_artist_sql!(">", "ASC");
/// Nearest qualifying date strictly before `fromDate` for one `heard_album_id`.
pub(crate) const SPAN_PREV_DATE_ALBUM: &str = span_adj_date_album_sql!("<", "DESC");
/// Nearest qualifying date strictly after `toDate` for one `heard_album_id`.
pub(crate) const SPAN_NEXT_DATE_ALBUM: &str = span_adj_date_album_sql!(">", "ASC");
/// Ordered candidate unbound plays strictly before `fromDate` for one primary `heard_artist_id`.
pub(crate) const SPAN_PREV_DATE_UNBOUND_SONG: &str = span_adj_date_unbound_song_sql!("<", "DESC");
/// Ordered candidate unbound plays strictly after `toDate` for one primary `heard_artist_id`.
pub(crate) const SPAN_NEXT_DATE_UNBOUND_SONG: &str = span_adj_date_unbound_song_sql!(">", "ASC");

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LayerKey {
    HeardAlbum(i64),
    Recording(i64),
    UnboundSong(String, String),
    CohortYear(i32),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum SeriesId {
    LibraryAlbum(i64),
    UnboundAlbum(i64),
    Recording(i64),
    UnboundSong(String, String),
    CohortYear(i32),
}

/// Distinct-day tracker specialised by [`SpanGranularity`]: zero heap
/// allocations for `Day`, `DayHour`, `Month`, and `Year` buckets.
enum BucketDays {
    Day,
    Month(u32),
    Year([u32; 12]),
    Hour(FastHashSet<i32>),
}

impl BucketDays {
    #[inline]
    fn new(by: SpanGranularity) -> Self {
        match by {
            SpanGranularity::Day | SpanGranularity::DayHour => Self::Day,
            SpanGranularity::Month => Self::Month(0),
            SpanGranularity::Year => Self::Year([0; 12]),
            SpanGranularity::Hour => Self::Hour(FastHashSet::default()),
        }
    }

    #[inline]
    fn insert(&mut self, local_date: i64) {
        match self {
            Self::Day => {}
            Self::Month(mask) => {
                let day = (local_date % 100).saturating_sub(1);
                if (0..31).contains(&day) {
                    *mask |= 1_u32 << day;
                }
            }
            Self::Year(months) => {
                let month = ((local_date / 100) % 100).saturating_sub(1);
                let day = (local_date % 100).saturating_sub(1);
                if let Ok(m_idx) = usize::try_from(month)
                    && let Some(mask) = months.get_mut(m_idx)
                    && (0..31).contains(&day)
                {
                    *mask |= 1_u32 << day;
                }
            }
            Self::Hour(set) => {
                set.insert(i32::try_from(local_date).unwrap_or(0));
            }
        }
    }

    fn count(&self) -> u64 {
        match self {
            Self::Day => 1,
            Self::Month(mask) => u64::from(mask.count_ones()),
            Self::Year(months) => months.iter().map(|m| u64::from(m.count_ones())).sum(),
            Self::Hour(set) => set.len() as u64,
        }
    }
}

struct BucketAcc {
    plays: u64,
    days: BucketDays,
    first_at_ms: i64,
    first_utc_offset: Option<i32>,
    last_at_ms: i64,
    last_utc_offset: Option<i32>,
    layers: HashMap<LayerKey, u64>,
}

impl BucketAcc {
    #[inline]
    fn new(by: SpanGranularity) -> Self {
        Self {
            plays: 0,
            days: BucketDays::new(by),
            first_at_ms: i64::MAX,
            first_utc_offset: None,
            last_at_ms: i64::MIN,
            last_utc_offset: None,
            layers: HashMap::new(),
        }
    }
}

/// Deterministic tie-break for `firstUtcOffsetMinutes` when two plays in a
/// bucket share the exact same `firstPlayedAtMs`: prefer a recorded offset over
/// `None`, then the smaller offset.
#[inline]
fn prefer_first_offset(cand: Option<i32>, cur: Option<i32>) -> bool {
    match (cand, cur) {
        (Some(_), None) => true,
        (Some(a), Some(b)) => a < b,
        _ => false,
    }
}

/// Deterministic tie-break for `lastUtcOffsetMinutes` when two plays in a
/// bucket share the exact same `lastPlayedAtMs`: prefer a recorded offset over
/// `None`, then the larger offset.
#[inline]
fn prefer_last_offset(cand: Option<i32>, cur: Option<i32>) -> bool {
    match (cand, cur) {
        (Some(_), None) => true,
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

#[derive(Default)]
struct SpanAcc {
    plays: u64,
    first: Option<i64>,
    last: Option<i64>,
    /// Populated for `SpanGranularity::Hour` and `SpanGranularity::DayHour`,
    /// where multiple buckets can share a calendar day (or a dated play may
    /// lack `local_hour`). For `Year`, `Month`, and `Day`, buckets partition
    /// dated plays cleanly so total days is the exact sum of bucket days with
    /// zero `HashSet` work.
    hour_days: FastHashSet<i32>,
    undated: u64,
    buckets: FastHashMap<i64, BucketAcc>,
    unbound_titles: HashMap<(String, String), HashMap<String, u64>>,
}

fn inclusive_calendar_months(from: i64, to: i64) -> i64 {
    let (fy, fm) = (from / 10_000, (from / 100) % 100);
    let (ty, tm) = (to / 10_000, (to / 100) % 100);
    (ty - fy) * 12 + (tm - fm) + 1
}

impl SpanAcc {
    #[inline]
    fn add(
        &mut self,
        disposition: PlayDisposition,
        local_hour: Option<i64>,
        utc_offset_minutes: Option<i32>,
        by: SpanGranularity,
        layer: Option<LayerKey>,
    ) -> Option<i64> {
        match disposition {
            PlayDisposition::Uncounted => None,
            PlayDisposition::Undated => {
                self.plays += 1;
                self.undated += 1;
                None
            }
            PlayDisposition::Dated { at_ms, local_date } => {
                self.plays += 1;
                if self.first.is_none() || self.first.is_some_and(|f| local_date < f) {
                    self.first = Some(local_date);
                }
                if self.last.is_none() || self.last.is_some_and(|l| local_date > l) {
                    self.last = Some(local_date);
                }
                if span_needs_hour(by) {
                    self.hour_days
                        .insert(i32::try_from(local_date).unwrap_or(0));
                }
                // No ingestion or derivation path can store a `play_event` with
                // `local_date_ymd IS NOT NULL` and `local_hour IS NULL` (every
                // path populates both atomically from `Option<LocalTime>`), so
                // on ingested data `day_hour` cells always sum to `day`/`month`.
                let key = span_bucket_key(local_date, local_hour, by)?;
                let bucket = self
                    .buckets
                    .entry(key)
                    .or_insert_with(|| BucketAcc::new(by));
                bucket.plays += 1;
                bucket.days.insert(local_date);
                if at_ms < bucket.first_at_ms
                    || (at_ms == bucket.first_at_ms
                        && prefer_first_offset(utc_offset_minutes, bucket.first_utc_offset))
                {
                    bucket.first_at_ms = at_ms;
                    bucket.first_utc_offset = utc_offset_minutes;
                }
                if at_ms > bucket.last_at_ms
                    || (at_ms == bucket.last_at_ms
                        && prefer_last_offset(utc_offset_minutes, bucket.last_utc_offset))
                {
                    bucket.last_at_ms = at_ms;
                    bucket.last_utc_offset = utc_offset_minutes;
                }
                if let Some(layer) = layer {
                    *bucket.layers.entry(layer).or_default() += 1;
                }
                Some(key)
            }
        }
    }
}

#[derive(Default)]
struct BucketBoundSong {
    plays: u64,
    albums: SmallCounts<i64>,
}

#[derive(Default)]
struct BucketUnboundSong {
    plays: u64,
    albums: SmallCounts<i64>,
    spellings: SmallCounts<usize>,
    artist_row: Option<(bool, i64)>,
}

#[derive(Default)]
struct BucketSongs {
    bound: FastHashMap<i64, BucketBoundSong>,
    unbound: FastHashMap<(usize, usize), BucketUnboundSong>,
}

enum TopAcc {
    None,
    Artists(FastHashMap<i64, FastHashMap<i64, u64>>),
    Albums(FastHashMap<i64, FastHashMap<i64, u64>>),
    Songs {
        interner: Box<SongInterner>,
        buckets: FastHashMap<i64, BucketSongs>,
    },
}

fn tally_play_artists(
    connection: &Connection,
    play_id: i64,
    bucket: &mut FastHashMap<i64, u64>,
) -> Result<(), Error> {
    let mut stmt = connection.prepare_cached(PLAY_ARTISTS_LOOKUP)?;
    let c_row = stmt.column_index("artist_row")?;
    let mut rows = stmt.query([play_id])?;
    while let Some(row) = rows.next()? {
        let ha_id: i64 = row.get(c_row)?;
        *bucket.entry(ha_id).or_default() += 1;
    }
    Ok(())
}

fn resolve_top_artists(
    connection: &Connection,
    bucket_keys: &[i64],
    counts: FastHashMap<i64, FastHashMap<i64, u64>>,
    top_limit: usize,
) -> Result<HashMap<i64, Vec<SpanTopItem>>, Error> {
    let heard = load_heard_artists(connection)?;
    struct Winner {
        canonical: Option<i64>,
        subject: HistorySubject,
        key: String,
        name: String,
        tie: i64,
        plays: u64,
    }
    let mut per_bucket: HashMap<i64, Vec<Winner>> = HashMap::with_capacity(bucket_keys.len());
    let mut winning_cids: BTreeSet<i64> = BTreeSet::new();
    for &period_key in bucket_keys {
        let mut by_canonical: HashMap<i64, Winner> = HashMap::new();
        let mut named: Vec<Winner> = Vec::new();
        if let Some(raw) = counts.get(&period_key) {
            for (&hid, &plays) in raw {
                if plays == 0 {
                    continue;
                }
                let Some(info) = heard.get(&hid) else {
                    continue;
                };
                let Some(subject) = info.subject() else {
                    continue;
                };
                match info.canonical_artist {
                    Some(cid) => {
                        by_canonical
                            .entry(cid)
                            .or_insert_with(|| Winner {
                                canonical: Some(cid),
                                subject,
                                key: info.key.clone(),
                                name: info.name.clone(),
                                tie: cid,
                                plays: 0,
                            })
                            .plays += plays;
                    }
                    None => named.push(Winner {
                        canonical: None,
                        subject,
                        key: info.key.clone(),
                        name: info.name.clone(),
                        tie: -hid,
                        plays,
                    }),
                }
            }
        }
        named.extend(by_canonical.into_values());
        named.sort_by(|a, b| {
            b.plays
                .cmp(&a.plays)
                .then_with(|| cmp_artist_tie(&a.key, a.tie, &b.key, b.tie))
        });
        named.truncate(top_limit);
        for w in &named {
            if let Some(cid) = w.canonical {
                winning_cids.insert(cid);
            }
        }
        per_bucket.insert(period_key, named);
    }
    let cid_list: Vec<i64> = winning_cids.into_iter().collect();
    let images = load_artist_images(connection, &cid_list)?;
    let mut out = HashMap::with_capacity(per_bucket.len());
    for (period_key, winners) in per_bucket {
        let items = winners
            .into_iter()
            .map(|w| {
                let img = w.canonical.and_then(|cid| images.get(&cid));
                SpanTopItem {
                    subject: w.subject,
                    name: w.name,
                    artist_name: None,
                    artist_subject: None,
                    image_id: img.map(|i| i.image_id),
                    portrait: img.map(|i| i.portrait),
                    dominant_color: img.and_then(|i| i.dominant_color),
                    plays: w.plays,
                }
            })
            .collect();
        out.insert(period_key, items);
    }
    Ok(out)
}

fn resolve_top_albums(
    connection: &Connection,
    listener: i64,
    bucket_keys: &[i64],
    counts: &FastHashMap<i64, FastHashMap<i64, u64>>,
    album_index: &HashMap<i64, ResolvedAlbum>,
    top_limit: usize,
) -> Result<HashMap<i64, Vec<SpanTopItem>>, Error> {
    struct Candidate<'a> {
        info: &'a ResolvedAlbum,
        hids: Vec<i64>,
        tie: i64,
        plays: u64,
    }
    let mut per_bucket: Vec<(i64, Vec<Candidate<'_>>)> = Vec::with_capacity(bucket_keys.len());
    let mut winner_groups: HashMap<i64, BTreeSet<i64>> = HashMap::new();
    for &period_key in bucket_keys {
        let mut by_group: HashMap<i64, Candidate<'_>> = HashMap::new();
        let mut items: Vec<Candidate<'_>> = Vec::new();
        if let Some(raw) = counts.get(&period_key) {
            for (&hid, &plays) in raw {
                if plays == 0 {
                    continue;
                }
                let Some(info) = album_index.get(&hid) else {
                    continue;
                };
                match info.canonical_group {
                    Some(gid) => {
                        let entry = by_group.entry(gid).or_insert_with(|| Candidate {
                            info,
                            hids: Vec::new(),
                            tie: gid,
                            plays: 0,
                        });
                        entry.hids.push(hid);
                        entry.plays += plays;
                    }
                    None => items.push(Candidate {
                        info,
                        hids: vec![hid],
                        tie: -hid,
                        plays,
                    }),
                }
            }
        }
        items.extend(by_group.into_values());
        items.sort_by(|a, b| {
            b.plays.cmp(&a.plays).then_with(|| {
                cmp_titled_tie(
                    &a.info.key,
                    &a.info.artist_key,
                    a.tie,
                    &b.info.key,
                    &b.info.artist_key,
                    b.tie,
                )
            })
        });
        items.truncate(top_limit);
        for c in &items {
            if let Some(gid) = c.info.canonical_group {
                winner_groups.entry(gid).or_default().extend(&c.hids);
            }
        }
        per_bucket.push((period_key, items));
    }
    let group_hids: HashMap<i64, Vec<i64>> = winner_groups
        .into_iter()
        .map(|(gid, set)| (gid, set.into_iter().collect()))
        .collect();
    let hydrated = hydrate_album_art_and_artists(connection, listener, &group_hids)?;
    let winners: BTreeMap<i64, &ResolvedAlbum> = per_bucket
        .iter()
        .flat_map(|(_, items)| items)
        .flat_map(|c| c.hids.iter().map(|&hid| (hid, c.info)))
        .collect();
    let unowned = unowned_album_artists(connection, listener, winners)?;
    let mut out = HashMap::with_capacity(per_bucket.len());
    for (period_key, items) in per_bucket {
        let top = items
            .into_iter()
            .map(|c| {
                let (image_id, dominant_color, artist_subject) =
                    match c.info.canonical_group.and_then(|gid| hydrated.get(&gid)) {
                        Some(h) => (h.image_id, h.dominant_color, h.artist_subject.clone()),
                        None => (
                            c.info.image_id,
                            c.info.dominant_color,
                            c.hids.iter().find_map(|hid| unowned.get(hid).cloned()),
                        ),
                    };
                SpanTopItem {
                    subject: c.info.subject(),
                    name: c.info.name.clone(),
                    artist_name: (!c.info.artist_name.is_empty())
                        .then(|| c.info.artist_name.clone()),
                    artist_subject,
                    image_id,
                    portrait: None,
                    dominant_color,
                    plays: c.plays,
                }
            })
            .collect();
        out.insert(period_key, top);
    }
    Ok(out)
}

fn threshold_for_top(plays_iter: impl Iterator<Item = u64>, top_limit: usize) -> u64 {
    let mut counts: Vec<u64> = plays_iter.filter(|&p| p > 0).collect();
    if counts.len() <= top_limit {
        return 1;
    }
    let nth = top_limit - 1;
    counts.select_nth_unstable_by(nth, |a, b| b.cmp(a));
    counts.get(nth).copied().unwrap_or(1)
}

fn resolve_top_songs(
    connection: &Connection,
    bucket_keys: &[i64],
    interner: SongInterner,
    mut buckets: FastHashMap<i64, BucketSongs>,
    scoped_album_art: Option<(ImageId, Option<DominantColor>)>,
    top_limit: usize,
) -> Result<HashMap<i64, Vec<SpanTopItem>>, Error> {
    enum RawSong {
        Bound {
            rid: i64,
            acc: BucketBoundSong,
        },
        Unbound {
            title_key_id: usize,
            acc: BucketUnboundSong,
        },
    }
    let mut kept_per_bucket: Vec<(i64, Vec<RawSong>)> = Vec::with_capacity(bucket_keys.len());
    let mut bound_ids: BTreeSet<i64> = BTreeSet::new();
    for &period_key in bucket_keys {
        let Some(bs) = buckets.remove(&period_key) else {
            kept_per_bucket.push((period_key, Vec::new()));
            continue;
        };
        let threshold = threshold_for_top(
            bs.bound
                .values()
                .map(|b| b.plays)
                .chain(bs.unbound.values().map(|u| u.plays)),
            top_limit,
        );
        let mut kept = Vec::new();
        for (rid, acc) in bs.bound {
            if acc.plays >= threshold {
                bound_ids.insert(rid);
                kept.push(RawSong::Bound { rid, acc });
            }
        }
        for ((_, title_key_id), acc) in bs.unbound {
            if acc.plays >= threshold {
                kept.push(RawSong::Unbound { title_key_id, acc });
            }
        }
        kept_per_bucket.push((period_key, kept));
    }

    let bound_list: Vec<i64> = bound_ids.into_iter().collect();
    let bound_meta = load_bound_songs_meta(connection, &bound_list)?;
    let empty_artist = ResolvedHeardArtist::default();

    struct RankedSong {
        bound_rid: Option<i64>,
        subject: HistorySubject,
        title_key: String,
        artist_key: String,
        name: String,
        artist_name: String,
        artist: Option<HistorySubject>,
        tie: i64,
        plays: u64,
        albums: SmallCounts<i64>,
    }

    let mut ranked_per_bucket: Vec<(i64, Vec<RankedSong>)> =
        Vec::with_capacity(kept_per_bucket.len());
    let mut win_album_ids: BTreeSet<i64> = BTreeSet::new();
    for (period_key, kept) in kept_per_bucket {
        let mut rows = Vec::with_capacity(kept.len());
        for raw in kept {
            match raw {
                RawSong::Bound { rid, acc } => {
                    let Some(meta) = bound_meta.get(&rid) else {
                        continue;
                    };
                    let artist = if let Some(id) = meta.artist_id {
                        Some(HistorySubject::artist_id(id))
                    } else {
                        unbound_artist_subject(&meta.artist_key)
                    };
                    rows.push(RankedSong {
                        bound_rid: Some(rid),
                        subject: HistorySubject::song_recording(meta.recording_id),
                        title_key: meta.title_key.clone(),
                        artist_key: meta.artist_key.clone(),
                        name: meta.title.clone(),
                        artist_name: meta.artist_name.clone(),
                        artist,
                        tie: rid,
                        plays: acc.plays,
                        albums: acc.albums,
                    });
                }
                RawSong::Unbound { title_key_id, acc } => {
                    let artist = acc
                        .artist_row
                        .and_then(|(_, hid)| interner.heard_artists.get(&hid))
                        .unwrap_or(&empty_artist);
                    let tkey = interner
                        .title_keys
                        .get(title_key_id)
                        .cloned()
                        .unwrap_or_default();
                    let Some(subject) = unbound_song_subject(&artist.key, &tkey) else {
                        continue;
                    };
                    rows.push(RankedSong {
                        bound_rid: None,
                        subject,
                        title_key: tkey,
                        artist_key: artist.key.clone(),
                        name: interner.best_spelling(&acc.spellings),
                        artist_name: artist.name.clone(),
                        artist: artist.subject(),
                        tie: -1,
                        plays: acc.plays,
                        albums: acc.albums,
                    });
                }
            }
        }
        rows.sort_by(|a, b| {
            b.plays.cmp(&a.plays).then_with(|| {
                cmp_titled_tie(
                    &a.title_key,
                    &a.artist_key,
                    a.tie,
                    &b.title_key,
                    &b.artist_key,
                    b.tie,
                )
            })
        });
        rows.truncate(top_limit);
        for row in &rows {
            row.albums.for_each(|aid, _| {
                win_album_ids.insert(aid);
            });
        }
        ranked_per_bucket.push((period_key, rows));
    }

    let song_album_meta = resolve_heard_albums_meta(connection, &win_album_ids)?;
    let mut fallback_rids: BTreeSet<i64> = BTreeSet::new();
    struct PartialTopSong {
        bound_rid: Option<i64>,
        item: SpanTopItem,
    }
    let mut partial: Vec<(i64, Vec<PartialTopSong>)> = Vec::with_capacity(ranked_per_bucket.len());
    for (period_key, rows) in ranked_per_bucket {
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let art = build_song_albums(&row.albums, &song_album_meta)
                .cover
                .or(scoped_album_art);
            if art.is_none()
                && let Some(rid) = row.bound_rid
            {
                fallback_rids.insert(rid);
            }
            items.push(PartialTopSong {
                bound_rid: row.bound_rid,
                item: SpanTopItem {
                    subject: row.subject,
                    name: row.name,
                    artist_name: (!row.artist_name.is_empty()).then_some(row.artist_name),
                    artist_subject: row.artist,
                    image_id: art.map(|(img, _)| img),
                    portrait: None,
                    dominant_color: art.and_then(|(_, c)| c),
                    plays: row.plays,
                },
            });
        }
        partial.push((period_key, items));
    }

    let fallback_list: Vec<i64> = fallback_rids.into_iter().collect();
    let fallback_covers = load_recording_fallback_covers(connection, &fallback_list)?;
    let mut out = HashMap::with_capacity(partial.len());
    for (period_key, items) in partial {
        let resolved = items
            .into_iter()
            .map(
                |PartialTopSong {
                     bound_rid,
                     mut item,
                 }| {
                    if item.image_id.is_none()
                        && let Some((img, color)) =
                            bound_rid.and_then(|id| fallback_covers.get(&id))
                    {
                        item.image_id = Some(*img);
                        item.dominant_color = *color;
                    }
                    item
                },
            )
            .collect();
        out.insert(period_key, resolved);
    }
    Ok(out)
}

struct SpanFinish {
    about: Option<SubjectSummary>,
    today_date: String,
    scoped_album_art: Option<(ImageId, Option<DominantColor>)>,
    adjacent: (Option<i64>, Option<i64>),
}

/// How many series fit one answer, of `ranked` ones that each have some entries
/// in the buckets and take some bytes with them. The first that does not fit
/// ends it, so that none is kept with fewer plays than one left out.
fn series_that_fit(ranked: impl IntoIterator<Item = (usize, usize)>, room: usize) -> usize {
    let (mut entries, mut bytes) = (0, 0);
    ranked
        .into_iter()
        .take(MAX_SPAN_SERIES as usize)
        .take_while(|&(its_entries, its_bytes)| {
            entries += its_entries;
            bytes += its_bytes;
            entries <= MAX_SPAN_LAYER_CELLS as usize && bytes <= room
        })
        .count()
}

/// Shortens every bucket's `top` to one length, the longest at which `span`
/// fits one answer, and never below one entry. It is called before the layers
/// are put in: a `top` is a few named rows that a page shows, and the last of
/// up to a thousand series are slivers that a chart can draw as a remainder.
fn shorten_top(span: &mut HistorySpan) -> Result<(), Error> {
    for longest in (1..MAX_SPAN_TOP as usize).rev() {
        if wire_bytes(span)? <= ROOM {
            break;
        }
        for top in span.buckets.iter_mut().filter_map(|b| b.top.as_mut()) {
            top.truncate(longest);
        }
    }
    Ok(())
}

/// Puts into `span` the series with the most plays that fit one answer, and
/// their plays in each bucket (`layered`, bucket by bucket). The plays of the
/// rest stay in the totals.
fn add_layers(
    span: &mut HistorySpan,
    mut ranked: Vec<(SeriesId, SpanSeries)>,
    layered: Vec<HashMap<SeriesId, u64>>,
) -> Result<(), Error> {
    if ranked.is_empty() {
        return Ok(());
    }
    ranked.sort_by(|a, b| {
        b.1.plays
            .cmp(&a.1.plays)
            .then_with(|| a.1.name.cmp(&b.1.name))
            .then_with(|| a.0.cmp(&b.0))
    });
    let room = ROOM.saturating_sub(wire_bytes(span)?);
    let mut sizes: HashMap<&SeriesId, (usize, usize)> = HashMap::new();
    for (sid, item) in ranked.iter().take(MAX_SPAN_SERIES as usize) {
        sizes.insert(sid, (0, wire_bytes(item)? + 1));
    }
    for (sid, &plays) in layered.iter().flatten() {
        if let Some((entries, bytes)) = sizes.get_mut(sid) {
            // No index into the series is longer than their number.
            let series = MAX_SPAN_SERIES;
            *entries += 1;
            *bytes += wire_bytes(&SpanLayerPlays { series, plays })? + 1;
        }
    }
    let ranked_sizes = ranked.iter().map_while(|(sid, _)| sizes.get(sid).copied());
    let kept = series_that_fit(ranked_sizes, room);
    ranked.truncate(kept);
    // Cohorts are shown from the oldest, and the rest by their plays.
    if matches!(ranked.first(), Some((SeriesId::CohortYear(_), _))) {
        ranked.sort_by(|a, b| a.0.cmp(&b.0));
    }

    let mut index_of: HashMap<SeriesId, u32> = HashMap::with_capacity(kept);
    for (index, (sid, item)) in (0..).zip(ranked) {
        index_of.insert(sid, index);
        span.series.push(item);
    }
    for (bucket, plays_of) in span.buckets.iter_mut().zip(layered) {
        bucket.layers = plays_of
            .into_iter()
            .filter_map(|(sid, plays)| {
                let series = *index_of.get(&sid)?;
                Some(SpanLayerPlays { series, plays })
            })
            .collect();
        bucket.layers.sort_unstable_by_key(|layer| layer.series);
    }
    Ok(())
}

fn finalize_span(
    connection: &Connection,
    listener: i64,
    acc: SpanAcc,
    (top, top_limit): (TopAcc, usize),
    by: SpanGranularity,
    SpanFinish {
        about,
        today_date,
        scoped_album_art,
        adjacent,
    }: SpanFinish,
    library_revision: u64,
) -> Result<HistorySpan, Error> {
    let mut series_album_ids = BTreeSet::new();
    let mut rec_ids = BTreeSet::new();
    for bucket in acc.buckets.values() {
        for layer in bucket.layers.keys() {
            match layer {
                LayerKey::HeardAlbum(id) => {
                    series_album_ids.insert(*id);
                }
                LayerKey::Recording(id) => {
                    rec_ids.insert(*id);
                }
                LayerKey::UnboundSong(..) | LayerKey::CohortYear(_) => {}
            }
        }
    }
    let mut top_album_ids = BTreeSet::new();
    if let TopAcc::Albums(ref counts) = top {
        for bucket in counts.values() {
            top_album_ids.extend(bucket.keys().copied());
        }
    }

    let album_meta = resolve_heard_albums_meta(connection, &series_album_ids)?;
    let top_album_index = resolve_heard_albums_index(connection, &top_album_ids)?;
    let rec_list: Vec<i64> = rec_ids.iter().copied().collect();
    let mut rec_meta: HashMap<i64, (RecordingId, String)> = HashMap::new();
    if !rec_list.is_empty() {
        let json = serde_json::to_string(&rec_list)?;
        let mut stmt = connection.prepare_cached(
            "SELECT id AS rid, public_uuid AS ruuid, display_title AS title
             FROM recording WHERE id IN (SELECT value FROM json_each(?1))",
        )?;
        let mut rows = stmt.query([json])?;
        while let Some(row) = rows.next()? {
            let rid: i64 = row.get("rid")?;
            let id = Id::from_bytes(row.get("ruuid")?).into();
            let title = row.get::<_, Option<String>>("title")?.unwrap_or_default();
            rec_meta.insert(rid, (id, title));
        }
    }
    let rec_covers = if scoped_album_art.is_none() && !rec_list.is_empty() {
        load_recording_fallback_covers(connection, &rec_list)?
    } else {
        HashMap::new()
    };

    let mut bucket_keys: Vec<i64> = acc.buckets.keys().copied().collect();
    bucket_keys.sort_unstable();
    let mut top_by_bucket: Option<HashMap<i64, Vec<SpanTopItem>>> = match top {
        TopAcc::None => None,
        TopAcc::Artists(counts) => Some(resolve_top_artists(
            connection,
            &bucket_keys,
            counts,
            top_limit,
        )?),
        TopAcc::Albums(counts) => Some(resolve_top_albums(
            connection,
            listener,
            &bucket_keys,
            &counts,
            &top_album_index,
            top_limit,
        )?),
        TopAcc::Songs { interner, buckets } => Some(resolve_top_songs(
            connection,
            &bucket_keys,
            *interner,
            buckets,
            scoped_album_art,
            top_limit,
        )?),
    };

    let mut totals: HashMap<SeriesId, SpanSeries> = HashMap::new();
    let mut buckets = Vec::with_capacity(bucket_keys.len());
    let mut layered = Vec::with_capacity(bucket_keys.len());
    let mut total_bucket_days = 0u64;
    for period_key in &bucket_keys {
        let Some(bucket) = acc.buckets.get(period_key) else {
            continue;
        };
        let mut merged: HashMap<SeriesId, u64> = HashMap::new();
        for (layer, &count) in &bucket.layers {
            let Some((sid, template)) = (match layer {
                LayerKey::HeardAlbum(hid) => album_meta.get(hid).map(|info| {
                    let sid = info
                        .canonical_group
                        .map_or(SeriesId::UnboundAlbum(*hid), SeriesId::LibraryAlbum);
                    (
                        sid,
                        SpanSeries {
                            subject: Some(info.subject()),
                            name: info.name.clone(),
                            cohort_year: None,
                            image_id: info.image_id,
                            dominant_color: info.dominant_color,
                            plays: 0,
                        },
                    )
                }),
                LayerKey::Recording(rid) => rec_meta.get(rid).map(|(rec_id, title)| {
                    let art = scoped_album_art.or_else(|| rec_covers.get(rid).copied());
                    (
                        SeriesId::Recording(*rid),
                        SpanSeries {
                            subject: Some(HistorySubject::song_recording(*rec_id)),
                            name: title.clone(),
                            cohort_year: None,
                            image_id: art.map(|(img, _)| img),
                            dominant_color: art.and_then(|(_, c)| c),
                            plays: 0,
                        },
                    )
                }),
                LayerKey::UnboundSong(ak, tk) => Some((
                    SeriesId::UnboundSong(ak.clone(), tk.clone()),
                    SpanSeries {
                        subject: Some(HistorySubject::song_keys(ak.clone(), tk.clone())),
                        name: acc
                            .unbound_titles
                            .get(&(ak.clone(), tk.clone()))
                            .map(best_spelling)
                            .unwrap_or_default(),
                        cohort_year: None,
                        image_id: scoped_album_art.map(|(img, _)| img),
                        dominant_color: scoped_album_art.and_then(|(_, c)| c),
                        plays: 0,
                    },
                )),
                LayerKey::CohortYear(year) => Some((
                    SeriesId::CohortYear(*year),
                    SpanSeries {
                        subject: None,
                        name: format!("{year:04}"),
                        cohort_year: Some(*year),
                        image_id: None,
                        dominant_color: None,
                        plays: 0,
                    },
                )),
            }) else {
                continue;
            };
            *merged.entry(sid.clone()).or_default() += count;
            totals.entry(sid).or_insert(template).plays += count;
        }
        let bucket_days = bucket.days.count();
        total_bucket_days += bucket_days;
        let first_at_ms = (bucket.first_at_ms != i64::MAX).then_some(bucket.first_at_ms);
        let first_utc_offset = first_at_ms.and(bucket.first_utc_offset);
        let last_at_ms = (bucket.last_at_ms != i64::MIN).then_some(bucket.last_at_ms);
        let last_utc_offset = last_at_ms.and(bucket.last_utc_offset);
        buckets.push(SpanBucket {
            period: format_span_period(*period_key, by),
            plays: bucket.plays,
            days: bucket_days,
            first_played_at_ms: first_at_ms,
            first_utc_offset_minutes: first_utc_offset,
            last_played_at_ms: last_at_ms,
            last_utc_offset_minutes: last_utc_offset,
            layers: Vec::new(),
            top: top_by_bucket
                .as_mut()
                .map(|top| top.remove(period_key).unwrap_or_default()),
        });
        layered.push(merged);
    }

    let total_days = if span_needs_hour(by) {
        acc.hour_days.len() as u64
    } else {
        total_bucket_days
    };
    let mut span = HistorySpan {
        about,
        today_date,
        plays: acc.plays,
        days: total_days,
        first_played_date: acc.first.map(date),
        last_played_date: acc.last.map(date),
        previous_date: adjacent.0.map(date),
        next_date: adjacent.1.map(date),
        undated: acc.undated,
        buckets,
        series: Vec::new(),
        library_revision,
    };
    shorten_top(&mut span)?;
    add_layers(&mut span, totals.into_iter().collect(), layered)?;
    Ok(span)
}

/// Finds the nearest qualifying local calendar dates strictly before
/// `from_ymd` and strictly after `to_ymd` for the span's `resolved_subject`
/// and `when` filter (counted, non-excluded, dated, non-future plays only).
fn find_adjacent_dates(
    connection: &Connection,
    listener: i64,
    resolved_subject: Option<&ResolvedSubject>,
    from_ymd: i64,
    to_ymd: i64,
    when: Option<WhenFilter>,
    today: Today,
) -> Result<(Option<i64>, Option<i64>), Error> {
    let (dow_mask, hour_mask) = when_masks(when);
    match resolved_subject {
        None => {
            let prev = connection
                .prepare_cached(SPAN_PREV_DATE_ALL)?
                .query_row(
                    (listener, from_ymd, today.now_ms, dow_mask, hour_mask),
                    |r| r.get::<_, i64>("local_date"),
                )
                .optional()?;
            let next = connection
                .prepare_cached(SPAN_NEXT_DATE_ALL)?
                .query_row((listener, to_ymd, today.now_ms, dow_mask, hour_mask), |r| {
                    r.get::<_, i64>("local_date")
                })
                .optional()?;
            Ok((prev, next))
        }
        Some(ResolvedSubject::Empty) => Ok((None, None)),
        Some(ResolvedSubject::Artists(ids)) => {
            let mut prev_stmt = connection.prepare_cached(SPAN_PREV_DATE_ARTIST)?;
            let mut next_stmt = connection.prepare_cached(SPAN_NEXT_DATE_ARTIST)?;
            let mut prev: Option<i64> = None;
            let mut next: Option<i64> = None;
            for &id in ids {
                if let Some(d) = prev_stmt
                    .query_row(
                        (listener, id, from_ymd, today.now_ms, dow_mask, hour_mask),
                        |r| r.get::<_, i64>("local_date"),
                    )
                    .optional()?
                {
                    prev = Some(prev.map_or(d, |cur| cur.max(d)));
                }
                if let Some(d) = next_stmt
                    .query_row(
                        (listener, id, to_ymd, today.now_ms, dow_mask, hour_mask),
                        |r| r.get::<_, i64>("local_date"),
                    )
                    .optional()?
                {
                    next = Some(next.map_or(d, |cur| cur.min(d)));
                }
            }
            Ok((prev, next))
        }
        Some(ResolvedSubject::Albums(ids)) => {
            let mut prev_stmt = connection.prepare_cached(SPAN_PREV_DATE_ALBUM)?;
            let mut next_stmt = connection.prepare_cached(SPAN_NEXT_DATE_ALBUM)?;
            let mut prev: Option<i64> = None;
            let mut next: Option<i64> = None;
            for &id in ids {
                if let Some(d) = prev_stmt
                    .query_row(
                        (listener, id, from_ymd, today.now_ms, dow_mask, hour_mask),
                        |r| r.get::<_, i64>("local_date"),
                    )
                    .optional()?
                {
                    prev = Some(prev.map_or(d, |cur| cur.max(d)));
                }
                if let Some(d) = next_stmt
                    .query_row(
                        (listener, id, to_ymd, today.now_ms, dow_mask, hour_mask),
                        |r| r.get::<_, i64>("local_date"),
                    )
                    .optional()?
                {
                    next = Some(next.map_or(d, |cur| cur.min(d)));
                }
            }
            Ok((prev, next))
        }
        Some(ResolvedSubject::Recording(cid)) => {
            let mut prev: Option<i64> = None;
            let mut next: Option<i64> = None;
            let all_dates = CountedFilter {
                from: None,
                to: None,
                when,
                today,
            };
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Recording(*cid),
                all_dates,
                |play| {
                    if let PlayDisposition::Dated { local_date, .. } = play.disposition {
                        if local_date < from_ymd {
                            prev = Some(prev.map_or(local_date, |cur| cur.max(local_date)));
                        } else if local_date > to_ymd {
                            next = Some(next.map_or(local_date, |cur| cur.min(local_date)));
                        }
                    }
                    Ok(())
                },
            )?;
            Ok((prev, next))
        }
        Some(ResolvedSubject::UnboundSong { artists, title_key }) => {
            let mut item_cache: HashMap<i64, Option<String>> = HashMap::new();
            let mut unbound = UnboundSongResolver::default();
            let mut seek_dir = |sql: &str,
                                bound: i64,
                                is_prev: bool|
             -> Result<Option<i64>, Error> {
                let mut stmt = connection.prepare_cached(sql)?;
                let mut best: Option<i64> = None;
                for &ha_id in artists {
                    let mut rows =
                        stmt.query((listener, ha_id, bound, today.now_ms, dow_mask, hour_mask))?;
                    while let Some(row) = rows.next()? {
                        let d: i64 = row.get("local_date")?;
                        if best.is_some_and(|b| if is_prev { d <= b } else { d >= b }) {
                            break;
                        }
                        let pe_id: i64 = row.get("pe_id")?;
                        let item_id: Option<i64> = row.get("item_id")?;
                        let matched = if let Some(sid) = item_id
                            && let Some(k) =
                                cached_scrobble_title_key(connection, sid, &mut item_cache)?
                        {
                            k == title_key
                        } else {
                            unbound
                                .title(connection, pe_id)?
                                .is_some_and(|(_, k)| k == *title_key)
                        };
                        if matched {
                            best = Some(d);
                            break;
                        }
                    }
                }
                Ok(best)
            };
            let prev = seek_dir(SPAN_PREV_DATE_UNBOUND_SONG, from_ymd, true)?;
            let next = seek_dir(SPAN_NEXT_DATE_UNBOUND_SONG, to_ymd, false)?;
            Ok((prev, next))
        }
    }
}

/// Scans `STREAM_PLAYS_WITH_ARTISTS_SQL` plus `fallback_unlinked_plays` so
/// `reg.first_month` and any unlinked plays match `history.stream` identically.
fn resolve_all_time_cohorts(
    connection: &Connection,
    listener: i64,
    today: Today,
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    reg: &mut RiverArtistRegistry,
) -> Result<FastHashMap<i64, u32>, Error> {
    let mut unlinked: Vec<(i64, i64)> = Vec::new();
    {
        let mut stmt = connection.prepare_cached(STREAM_PLAYS_WITH_ARTISTS_SQL)?;
        let c_pe = stmt.column_index("pe_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_link = stmt.column_index("link_id")?;
        let c_ha = stmt.column_index("ha_id")?;
        let mut rows = stmt.query([listener])?;
        let mut cur_pe = i64::MIN;
        let mut cur_month = i64::MIN;
        let mut cur_eligible = false;
        let mut best_link = i64::MAX;
        let mut best_artist = NO_ARTIST;
        while let Some(row) = rows.next()? {
            let pe_id: i64 = row.get(c_pe)?;
            if pe_id != cur_pe {
                if cur_eligible && best_artist == NO_ARTIST {
                    unlinked.push((cur_pe, cur_month));
                }
                cur_pe = pe_id;
                best_link = i64::MAX;
                best_artist = NO_ARTIST;
                if let PlayDisposition::Dated { local_date, .. } =
                    classify_play(true, false, row.get(c_at)?, row.get(c_date)?, today.now_ms)
                {
                    cur_month = month_of(local_date);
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
            ) && let Some(artist_idx) = reg.ha_to_idx.get(ha_id, NO_ARTIST)
            {
                if let Some(slot) = reg.first_month.get_mut(artist_idx as usize)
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
        if cur_eligible && best_artist == NO_ARTIST {
            unlinked.push((cur_pe, cur_month));
        }
    }
    let mut unlinked_artist = FastHashMap::default();
    if !unlinked.is_empty() {
        let extra = fallback_unlinked_plays(
            connection,
            &unlinked,
            heard_artists,
            &mut reg.index_by_key,
            &mut reg.entries,
            &mut reg.first_month,
        )?;
        for (&(pe_id, _), &(_, artist_idx)) in unlinked.iter().zip(extra.iter()) {
            unlinked_artist.insert(pe_id, artist_idx);
        }
    }
    Ok(unlinked_artist)
}

/// Applies resolved artist first-played-year cohorts onto `acc.buckets`. Every
/// play has one, so that a bucket's layers sum to its plays: a play with no
/// artist is `RiverArtistKey::Nobody`'s, and a dated play is itself a dated
/// play of its artist's.
fn apply_cohort_layers(
    plays: &[(i64, u32, i64)],
    first_month: &[i64],
    unlinked_map: &FastHashMap<i64, u32>,
    acc: &mut SpanAcc,
) {
    for &(key, artist_idx, pe_id) in plays {
        let resolved_idx = if artist_idx != NO_ARTIST {
            Some(artist_idx)
        } else {
            unlinked_map.get(&pe_id).copied()
        };
        let found = resolved_idx
            .and_then(|idx| first_month.get(idx as usize).copied())
            .filter(|&month| month != i64::MAX);
        let bucket = acc.buckets.get_mut(&key);
        debug_assert!(
            found.is_some() && bucket.is_some(),
            "play {pe_id} is in no first-played-year layer"
        );
        let (Some(found), Some(bucket)) = (found, bucket) else {
            continue;
        };
        let year = i32::try_from(found.div_euclid(12)).unwrap_or(0);
        *bucket.layers.entry(LayerKey::CohortYear(year)).or_default() += 1;
    }
}

/// Output accumulators updated by [`populate_all_music_cohorts`].
struct CohortTargets<'a> {
    populate_acc: bool,
    acc: &'a mut SpanAcc,
    top_artists: Option<&'a mut FastHashMap<i64, FastHashMap<i64, u64>>>,
    top_albums: Option<&'a mut FastHashMap<i64, FastHashMap<i64, u64>>>,
}

impl CohortTargets<'_> {
    fn record_play(
        &mut self,
        disp: PlayDisposition,
        hour: Option<i64>,
        utc_offset_minutes: Option<i32>,
        by: SpanGranularity,
        album: Option<i64>,
        ha_ids: &[i64],
    ) -> Option<i64> {
        let key = if self.populate_acc {
            self.acc.add(disp, hour, utc_offset_minutes, by, None)
        } else if let PlayDisposition::Dated { local_date, .. } = disp {
            span_bucket_key(local_date, hour, by)
        } else {
            None
        }?;
        if let (Some(ta), Some(aid)) = (self.top_albums.as_deref_mut(), album) {
            *ta.entry(key).or_default().entry(aid).or_default() += 1;
        }
        if let Some(ta) = self.top_artists.as_deref_mut() {
            let bucket = ta.entry(key).or_default();
            for &ha_id in ha_ids {
                *bucket.entry(ha_id).or_default() += 1;
            }
        }
        Some(key)
    }
}

/// Populates all-music `layers: "artist_first_played_year"` cohorts onto `targets.acc`
/// (and optionally populates `acc`, `top_artists`, and `top_albums` in the
/// same pass when `targets.populate_acc` is `true`).
fn populate_all_music_cohorts(
    connection: &Connection,
    listener: i64,
    filter: CountedFilter,
    by: SpanGranularity,
    targets: &mut CohortTargets<'_>,
) -> Result<(), Error> {
    let heard_artists = load_heard_artists(connection)?;
    let mut reg = register_river_artists(&heard_artists);
    let need_when = filter.when.is_some();
    let need_hour = need_when || span_needs_hour(by);
    let want_top_artists = targets.top_artists.is_some();
    let want_top_albums = targets.top_albums.is_some();
    let populate_acc = targets.populate_acc;

    if filter.from.is_some() || filter.to.is_some() {
        let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
        let mut dated_plays: Vec<(i64, u32, i64)> = Vec::new();
        let mut used_artists = vec![false; reg.entries.len()];
        let mut has_unlinked = false;
        let mut cur_ha_ids: Vec<i64> = Vec::new();

        {
            let mut stmt = connection.prepare_cached(SPAN_DATED_PLAYS_WITH_ARTISTS_SQL)?;
            let c_pe = stmt.column_index("pe_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_dow = stmt.column_index("local_dow")?;
            let c_hour = stmt.column_index("local_hour")?;
            let c_offset = stmt.column_index("utc_offset_minutes")?;
            let c_album = stmt.column_index("heard_album_id")?;
            let c_link = stmt.column_index("link_id")?;
            let c_ha = stmt.column_index("ha_id")?;
            let mut rows = stmt.query((listener, lo, hi))?;

            let mut cur_pe = i64::MIN;
            let mut cur_disp: Option<PlayDisposition> = None;
            let mut cur_hour: Option<i64> = None;
            let mut cur_offset: Option<i32> = None;
            let mut cur_album: Option<i64> = None;
            let mut best_link = i64::MAX;
            let mut best_artist = NO_ARTIST;

            let mut flush_play = |pe_id: i64,
                                  disp: Option<PlayDisposition>,
                                  hour: Option<i64>,
                                  offset: Option<i32>,
                                  album: Option<i64>,
                                  best_artist: u32,
                                  ha_ids: &mut Vec<i64>| {
                if let Some(disp) = disp
                    && let Some(key) = targets.record_play(disp, hour, offset, by, album, ha_ids)
                {
                    if best_artist != NO_ARTIST {
                        if let Some(flag) = used_artists.get_mut(best_artist as usize) {
                            *flag = true;
                        }
                    } else {
                        has_unlinked = true;
                    }
                    dated_plays.push((key, best_artist, pe_id));
                }
                ha_ids.clear();
            };

            while let Some(row) = rows.next()? {
                let pe_id: i64 = row.get(c_pe)?;
                if pe_id != cur_pe {
                    flush_play(
                        cur_pe,
                        cur_disp,
                        cur_hour,
                        cur_offset,
                        cur_album,
                        best_artist,
                        &mut cur_ha_ids,
                    );
                    cur_pe = pe_id;
                    best_link = i64::MAX;
                    best_artist = NO_ARTIST;
                    cur_hour = if need_hour { row.get(c_hour)? } else { None };
                    let dow = if need_when { row.get(c_dow)? } else { None };
                    cur_disp =
                        filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, cur_hour);
                    cur_offset = if cur_disp.is_some() && populate_acc {
                        row.get(c_offset)?
                    } else {
                        None
                    };
                    cur_album = if cur_disp.is_some() && want_top_albums {
                        row.get(c_album)?
                    } else {
                        None
                    };
                }
                if cur_disp.is_none() {
                    continue;
                }
                if let (Some(link_id), Some(ha_id)) = (
                    row.get::<_, Option<i64>>(c_link)?,
                    row.get::<_, Option<i64>>(c_ha)?,
                ) {
                    if want_top_artists {
                        cur_ha_ids.push(ha_id);
                    }
                    if let Some(artist_idx) = reg.ha_to_idx.get(ha_id, NO_ARTIST)
                        && link_id < best_link
                    {
                        best_link = link_id;
                        best_artist = artist_idx;
                    }
                }
            }
            flush_play(
                cur_pe,
                cur_disp,
                cur_hour,
                cur_offset,
                cur_album,
                best_artist,
                &mut cur_ha_ids,
            );
        }

        if dated_plays.is_empty() {
            return Ok(());
        }

        let unlinked_map = if has_unlinked {
            resolve_all_time_cohorts(connection, listener, filter.today, &heard_artists, &mut reg)?
        } else {
            let mut stmt = connection.prepare_cached(ARTIST_FIRST_DATED_PLAY_SQL)?;
            for (artist_idx, &used) in used_artists.iter().enumerate() {
                if !used {
                    continue;
                }
                let mut earliest = i64::MAX;
                if let Some(hids) = reg.idx_to_hids.get(artist_idx) {
                    for &ha_id in hids {
                        if let Some(ymd) = stmt
                            .query_row((listener, ha_id, filter.today.now_ms), |r| {
                                r.get::<_, i64>(0)
                            })
                            .optional()?
                        {
                            let m = month_of(ymd);
                            if m < earliest {
                                earliest = m;
                            }
                        }
                    }
                }
                if let Some(slot) = reg.first_month.get_mut(artist_idx) {
                    *slot = earliest;
                }
            }
            FastHashMap::default()
        };

        apply_cohort_layers(&dated_plays, &reg.first_month, &unlinked_map, targets.acc);
        return Ok(());
    }

    // All-time (no date bounds): single pass over `SPAN_ALL_PLAYS_WITH_ARTISTS_SQL`
    // computes both all-time `first_month` for every artist and scoped bucket plays.
    let mut scoped_plays: Vec<(i64, u32, i64)> = Vec::new();
    let mut all_unlinked: Vec<(i64, i64)> = Vec::new();
    let mut cur_ha_ids: Vec<i64> = Vec::new();
    {
        let mut stmt = connection.prepare_cached(SPAN_ALL_PLAYS_WITH_ARTISTS_SQL)?;
        let c_pe = stmt.column_index("pe_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = stmt.column_index("local_dow")?;
        let c_hour = stmt.column_index("local_hour")?;
        let c_offset = stmt.column_index("utc_offset_minutes")?;
        let c_album = stmt.column_index("heard_album_id")?;
        let c_link = stmt.column_index("link_id")?;
        let c_ha = stmt.column_index("ha_id")?;
        let mut rows = stmt.query([listener])?;

        struct PendingCohortAll {
            pe_id: i64,
            disp: PlayDisposition,
            month: i64,
            hour: Option<i64>,
            offset: Option<i32>,
            album: Option<i64>,
            in_when: bool,
            best_artist: u32,
        }
        let mut cur = PendingCohortAll {
            pe_id: i64::MIN,
            disp: PlayDisposition::Uncounted,
            month: i64::MIN,
            hour: None,
            offset: None,
            album: None,
            in_when: false,
            best_artist: NO_ARTIST,
        };
        let mut best_link = i64::MAX;

        let mut flush_all = |p: &PendingCohortAll, ha_ids: &mut Vec<i64>| {
            match p.disp {
                PlayDisposition::Uncounted => {}
                PlayDisposition::Undated => {
                    if targets.populate_acc && !filter.dated_only() {
                        let _ = targets
                            .acc
                            .add(PlayDisposition::Undated, None, None, by, None);
                    }
                }
                PlayDisposition::Dated { .. } => {
                    if p.best_artist == NO_ARTIST {
                        all_unlinked.push((p.pe_id, p.month));
                    }
                    if p.in_when
                        && let Some(key) =
                            targets.record_play(p.disp, p.hour, p.offset, by, p.album, ha_ids)
                    {
                        scoped_plays.push((key, p.best_artist, p.pe_id));
                    }
                }
            }
            ha_ids.clear();
        };

        while let Some(row) = rows.next()? {
            let pe_id: i64 = row.get(c_pe)?;
            if pe_id != cur.pe_id {
                flush_all(&cur, &mut cur_ha_ids);
                cur.pe_id = pe_id;
                best_link = i64::MAX;
                cur.best_artist = NO_ARTIST;
                cur.disp = classify_play(
                    true,
                    false,
                    row.get(c_at)?,
                    row.get(c_date)?,
                    filter.today.now_ms,
                );
                if let PlayDisposition::Dated { local_date, .. } = cur.disp {
                    cur.month = month_of(local_date);
                    cur.hour = if need_hour { row.get(c_hour)? } else { None };
                    let dow = if need_when { row.get(c_dow)? } else { None };
                    cur.in_when = filter.when.is_none_or(|w| w.matches(dow, cur.hour));
                    cur.offset = if cur.in_when && populate_acc {
                        row.get(c_offset)?
                    } else {
                        None
                    };
                    cur.album = if cur.in_when && want_top_albums {
                        row.get(c_album)?
                    } else {
                        None
                    };
                } else {
                    cur.in_when = false;
                    cur.hour = None;
                    cur.offset = None;
                    cur.album = None;
                }
            }
            if !matches!(cur.disp, PlayDisposition::Dated { .. }) {
                continue;
            }
            if let (Some(link_id), Some(ha_id)) = (
                row.get::<_, Option<i64>>(c_link)?,
                row.get::<_, Option<i64>>(c_ha)?,
            ) {
                if cur.in_when && want_top_artists {
                    cur_ha_ids.push(ha_id);
                }
                if let Some(artist_idx) = reg.ha_to_idx.get(ha_id, NO_ARTIST) {
                    if let Some(slot) = reg.first_month.get_mut(artist_idx as usize)
                        && cur.month < *slot
                    {
                        *slot = cur.month;
                    }
                    if link_id < best_link {
                        best_link = link_id;
                        cur.best_artist = artist_idx;
                    }
                }
            }
        }
        flush_all(&cur, &mut cur_ha_ids);
    }

    let mut unlinked_map = FastHashMap::default();
    if !all_unlinked.is_empty() {
        let extra = fallback_unlinked_plays(
            connection,
            &all_unlinked,
            &heard_artists,
            &mut reg.index_by_key,
            &mut reg.entries,
            &mut reg.first_month,
        )?;
        for (&(pe_id, _), &(_, artist_idx)) in all_unlinked.iter().zip(extra.iter()) {
            unlinked_map.insert(pe_id, artist_idx);
        }
    }

    apply_cohort_layers(&scoped_plays, &reg.first_month, &unlinked_map, targets.acc);
    Ok(())
}

struct ValidatedSpanRequest {
    top_kind: Option<SpanTopKind>,
    top_limit: usize,
    from: Option<i64>,
    to: Option<i64>,
    when: Option<WhenFilter>,
}

/// Pure request-only validation for `history.span`, run before any listener,
/// snapshot, or library read.
fn validate_span_request(params: &HistorySpanParams) -> Result<ValidatedSpanRequest, Error> {
    let top_kind = params.top.map(|t| t.kind);
    let top_limit = match params.top.and_then(|t| t.limit) {
        Some(0) => return Err(Error::Invalid("top.limit must be between 1 and 5")),
        Some(n) if n > MAX_SPAN_TOP => {
            return Err(Error::Invalid("top.limit must be between 1 and 5"));
        }
        Some(n) => n as usize,
        None => DEFAULT_SPAN_TOP as usize,
    };

    let scope = params.scope.as_ref();
    let scope_subject = scope.and_then(|s| s.subject.as_ref());
    match (params.layers, scope_subject) {
        (None, _) => {}
        (Some(SpanLayers::ArtistFirstPlayedYear), None) => {}
        (Some(SpanLayers::ArtistFirstPlayedYear), Some(_)) => {
            return Err(Error::Invalid(
                "layers 'artist_first_played_year' is only valid without scope.subject",
            ));
        }
        (Some(SpanLayers::Albums), Some(HistorySubject::Artist { .. })) => {}
        (Some(SpanLayers::Albums), _) => {
            return Err(Error::Invalid(
                "layers 'albums' requires an artist scope.subject",
            ));
        }
        (Some(SpanLayers::Songs), Some(HistorySubject::Album { .. })) => {}
        (Some(SpanLayers::Songs), _) => {
            return Err(Error::Invalid(
                "layers 'songs' requires an album scope.subject",
            ));
        }
    }
    if let Some(subject) = scope_subject {
        validate_subject_shape(subject)?;
    }
    let (from, to) = parse_date_range(
        scope.and_then(|s| s.from_date.as_deref()),
        scope.and_then(|s| s.to_date.as_deref()),
    )?;
    let when = parse_when(scope.and_then(|s| s.time_of_week.as_ref()))?;
    let by = params.by;

    // Request-only date guard for `day`: requires both date bounds spanning at
    // most 366 inclusive calendar days (matching `MAX_SERIES_DAYS`).
    if by == SpanGranularity::Day {
        let span_ok = match (from, to) {
            (Some(f), Some(t)) => {
                calendar_days_between(f, t).is_some_and(|d| d >= 0 && d < i64::from(MAX_SPAN_DAYS))
            }
            _ => false,
        };
        if !span_ok {
            return Err(Error::Invalid(concat!(
                "by 'day' requires fromDate and toDate ",
                "spanning at most 366 calendar days"
            )));
        }
    }

    // Request-only date guard for `day_hour`: requires both date bounds
    // spanning at most 64 inclusive calendar days (up to 1,536 sparse cells).
    if by == SpanGranularity::DayHour {
        let span_ok = match (from, to) {
            (Some(f), Some(t)) => calendar_days_between(f, t)
                .is_some_and(|d| d >= 0 && d < i64::from(MAX_SPAN_DAY_HOUR_DAYS)),
            _ => false,
        };
        if !span_ok {
            return Err(Error::Invalid(concat!(
                "by 'day_hour' requires fromDate and toDate ",
                "spanning at most 64 calendar days"
            )));
        }
    }

    // Request-only bucket guard for `top`: `day`, `month`, and `day_hour`
    // require date bounds spanning at most 64 calendar buckets; `year` and
    // `hour` always pass, independent of how many days or months have plays.
    if top_kind.is_some() {
        match by {
            SpanGranularity::Day => {
                let span_ok = match (from, to) {
                    (Some(f), Some(t)) => calendar_days_between(f, t)
                        .is_some_and(|d| d >= 0 && d < i64::from(MAX_SPAN_TOP_BUCKETS)),
                    _ => false,
                };
                if !span_ok {
                    return Err(Error::Invalid(concat!(
                        "top on day buckets requires fromDate and toDate ",
                        "spanning at most 64 calendar days"
                    )));
                }
            }
            SpanGranularity::Month => {
                let span_ok = match (from, to) {
                    (Some(f), Some(t)) => {
                        inclusive_calendar_months(f, t) <= i64::from(MAX_SPAN_TOP_BUCKETS)
                    }
                    _ => false,
                };
                if !span_ok {
                    return Err(Error::Invalid(concat!(
                        "top on month buckets requires fromDate and toDate ",
                        "spanning at most 64 calendar months"
                    )));
                }
            }
            SpanGranularity::DayHour => {
                let span_ok = match (from, to) {
                    (Some(f), Some(t)) => calendar_days_between(f, t).is_some_and(|d| {
                        d >= 0 && (d + 1).saturating_mul(24) <= i64::from(MAX_SPAN_TOP_BUCKETS)
                    }),
                    _ => false,
                };
                if !span_ok {
                    return Err(Error::Invalid(concat!(
                        "top on day_hour buckets requires fromDate and toDate ",
                        "spanning at most 2 calendar days (64 buckets)"
                    )));
                }
            }
            SpanGranularity::Year | SpanGranularity::Hour => {}
        }
    }

    Ok(ValidatedSpanRequest {
        top_kind,
        top_limit,
        from,
        to,
        when,
    })
}

/// Pure request-only validation for `history.span`.
pub fn validate_history_span(params: &HistorySpanParams) -> Result<(), Error> {
    validate_span_request(params).map(|_| ())
}

fn read_span(
    connection: &Connection,
    listener: Id,
    params: &HistorySpanParams,
    validated: ValidatedSpanRequest,
    today: Today,
) -> Result<HistorySpan, Error> {
    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;
    let scope = params.scope.as_ref();
    let scope_subject = scope.and_then(|s| s.subject.as_ref());
    let ValidatedSpanRequest {
        top_kind,
        top_limit,
        from,
        to,
        when,
    } = validated;
    let by = params.by;
    let today_date = date(today.date);
    let want_cohorts = params.layers == Some(SpanLayers::ArtistFirstPlayedYear);
    let want_album_layers = params.layers == Some(SpanLayers::Albums);
    let want_song_layers = params.layers == Some(SpanLayers::Songs);

    let filter = CountedFilter {
        from,
        to,
        when,
        today,
    };
    let resolved_subject = scope_subject
        .map(|s| resolve_subject(connection, s))
        .transpose()?;
    let about = match (scope_subject, resolved_subject.as_ref()) {
        (Some(subj), Some(resolved)) => {
            describe_subject(connection, listener, subj, resolved, today)?
        }
        _ => None,
    };
    if matches!(resolved_subject, Some(ResolvedSubject::Empty)) {
        return Ok(HistorySpan {
            about,
            today_date,
            plays: 0,
            days: 0,
            first_played_date: None,
            last_played_date: None,
            previous_date: None,
            next_date: None,
            undated: 0,
            buckets: Vec::new(),
            series: Vec::new(),
            library_revision,
        });
    }

    let adjacent = match (from, to) {
        (Some(f), Some(t)) => find_adjacent_dates(
            connection,
            listener,
            resolved_subject.as_ref(),
            f,
            t,
            when,
            today,
        )?,
        _ => (None, None),
    };

    let mut acc = SpanAcc::default();
    let scoped_album_art = if matches!(resolved_subject, Some(ResolvedSubject::Albums(_))) {
        about
            .as_ref()
            .and_then(|a| a.image_id.map(|img| (img, a.dominant_color)))
    } else {
        None
    };

    if top_kind == Some(SpanTopKind::Songs) {
        let mut interner = SongInterner::new(connection)?;
        let is_artist_subject =
            want_album_layers && matches!(resolved_subject, Some(ResolvedSubject::Artists(_)));
        let is_album_subject =
            want_song_layers && matches!(resolved_subject, Some(ResolvedSubject::Albums(_)));
        struct UnboundLayerHit {
            key: i64,
            artist_row: Option<(bool, i64)>,
            raw_title_id: usize,
            title_key_id: usize,
        }
        struct SpanSongsSink<const NEED_HOUR: bool> {
            acc: SpanAcc,
            buckets: FastHashMap<i64, BucketSongs>,
            unbound_layer_hits: Vec<UnboundLayerHit>,
            by: SpanGranularity,
            is_artist_subject: bool,
            is_album_subject: bool,
        }
        impl<const NEED_HOUR: bool> SongPlaySink for SpanSongsSink<NEED_HOUR> {
            const NEED_HOUR: bool = NEED_HOUR;
            const NEED_OFFSET: bool = true;

            #[inline]
            fn on_bound(
                &mut self,
                disposition: PlayDisposition,
                local_hour: Option<i64>,
                utc_offset_minutes: Option<i32>,
                heard_album_id: Option<i64>,
                cid: i64,
            ) {
                let layer = if !matches!(disposition, PlayDisposition::Dated { .. }) {
                    None
                } else if self.is_artist_subject {
                    heard_album_id.map(LayerKey::HeardAlbum)
                } else if self.is_album_subject {
                    Some(LayerKey::Recording(cid))
                } else {
                    None
                };
                let Some(key) =
                    self.acc
                        .add(disposition, local_hour, utc_offset_minutes, self.by, layer)
                else {
                    return;
                };
                let s = self
                    .buckets
                    .entry(key)
                    .or_default()
                    .bound
                    .entry(cid)
                    .or_default();
                s.plays += 1;
                if let Some(aid) = heard_album_id {
                    s.albums.add(aid);
                }
            }

            #[inline]
            fn on_unbound(
                &mut self,
                disposition: PlayDisposition,
                local_hour: Option<i64>,
                utc_offset_minutes: Option<i32>,
                heard_album_id: Option<i64>,
                song: UnboundSongPlay,
            ) {
                let layer = if matches!(disposition, PlayDisposition::Dated { .. })
                    && self.is_artist_subject
                {
                    heard_album_id.map(LayerKey::HeardAlbum)
                } else {
                    None
                };
                let Some(key) =
                    self.acc
                        .add(disposition, local_hour, utc_offset_minutes, self.by, layer)
                else {
                    return;
                };
                if self.is_album_subject {
                    self.unbound_layer_hits.push(UnboundLayerHit {
                        key,
                        artist_row: song.artist_row,
                        raw_title_id: song.raw_title_id,
                        title_key_id: song.title_key_id,
                    });
                }
                let s = self
                    .buckets
                    .entry(key)
                    .or_default()
                    .unbound
                    .entry((song.artist_slot, song.title_key_id))
                    .or_default();
                s.plays += 1;
                if let Some(ar) = song.artist_row
                    && s.artist_row.is_none_or(|cur| ar < cur)
                {
                    s.artist_row = Some(ar);
                }
                s.spellings.add(song.raw_title_id);
                if let Some(aid) = heard_album_id {
                    s.albums.add(aid);
                }
            }

            #[inline]
            fn on_unresolved(
                &mut self,
                disposition: PlayDisposition,
                local_hour: Option<i64>,
                utc_offset_minutes: Option<i32>,
                heard_album_id: Option<i64>,
            ) {
                let layer = if matches!(disposition, PlayDisposition::Dated { .. })
                    && self.is_artist_subject
                {
                    heard_album_id.map(LayerKey::HeardAlbum)
                } else {
                    None
                };
                let _ = self
                    .acc
                    .add(disposition, local_hour, utc_offset_minutes, self.by, layer);
            }
        }
        let (mut acc, buckets, unbound_layer_hits) = if span_needs_hour(by) {
            let mut sink = SpanSongsSink::<true> {
                acc,
                buckets: FastHashMap::default(),
                unbound_layer_hits: Vec::new(),
                by,
                is_artist_subject,
                is_album_subject,
            };
            for_each_song_play(
                connection,
                listener,
                resolved_subject.as_ref(),
                filter,
                &mut interner,
                &mut sink,
            )?;
            (sink.acc, sink.buckets, sink.unbound_layer_hits)
        } else {
            let mut sink = SpanSongsSink::<false> {
                acc,
                buckets: FastHashMap::default(),
                unbound_layer_hits: Vec::new(),
                by,
                is_artist_subject,
                is_album_subject,
            };
            for_each_song_play(
                connection,
                listener,
                resolved_subject.as_ref(),
                filter,
                &mut interner,
                &mut sink,
            )?;
            (sink.acc, sink.buckets, sink.unbound_layer_hits)
        };
        for hit in unbound_layer_hits {
            let akey = hit
                .artist_row
                .and_then(|(_, hid)| interner.heard_artists.get(&hid))
                .map_or_else(String::new, |a| a.key.clone());
            let tkey = interner
                .title_keys
                .get(hit.title_key_id)
                .cloned()
                .unwrap_or_default();
            if !is_unbound_pair_identity(&akey, &tkey) {
                continue;
            }
            let raw = interner
                .raw_titles
                .get(hit.raw_title_id)
                .cloned()
                .unwrap_or_default();
            *acc.unbound_titles
                .entry((akey.clone(), tkey.clone()))
                .or_default()
                .entry(raw)
                .or_default() += 1;
            if let Some(bucket) = acc.buckets.get_mut(&hit.key) {
                *bucket
                    .layers
                    .entry(LayerKey::UnboundSong(akey, tkey))
                    .or_default() += 1;
            }
        }
        if want_cohorts {
            let mut targets = CohortTargets {
                populate_acc: false,
                acc: &mut acc,
                top_artists: None,
                top_albums: None,
            };
            populate_all_music_cohorts(connection, listener, filter, by, &mut targets)?;
        }
        return finalize_span(
            connection,
            listener,
            acc,
            (
                TopAcc::Songs {
                    interner: Box::new(interner),
                    buckets,
                },
                top_limit,
            ),
            by,
            SpanFinish {
                about,
                today_date,
                scoped_album_art,
                adjacent,
            },
            library_revision,
        );
    }

    let mut top_artists: FastHashMap<i64, FastHashMap<i64, u64>> = FastHashMap::default();
    let mut top_albums: FastHashMap<i64, FastHashMap<i64, u64>> = FastHashMap::default();
    let want_top_artists = top_kind == Some(SpanTopKind::Artists);
    let want_top_albums = top_kind == Some(SpanTopKind::Albums);

    match resolved_subject.as_ref() {
        None if want_cohorts => {
            let mut targets = CohortTargets {
                populate_acc: true,
                acc: &mut acc,
                top_artists: want_top_artists.then_some(&mut top_artists),
                top_albums: want_top_albums.then_some(&mut top_albums),
            };
            populate_all_music_cohorts(connection, listener, filter, by, &mut targets)?;
        }
        None => {
            if !filter.dated_only()
                && !want_top_albums
                && (!want_top_artists || !span_needs_hour(by))
            {
                let need_hour = span_needs_hour(by);
                let sql = if need_hour {
                    SPAN_ALL_PLAYS_HOUR_SQL
                } else {
                    SPAN_ALL_PLAYS_SQL
                };
                let mut stmt = connection.prepare_cached(sql)?;
                let c_date = stmt.column_index("local_date")?;
                let c_at = stmt.column_index("at_ms")?;
                let c_offset = stmt.column_index("utc_offset_minutes")?;
                let c_hour = if need_hour {
                    Some(stmt.column_index("local_hour")?)
                } else {
                    None
                };
                let mut rows = stmt.query([listener])?;
                while let Some(row) = rows.next()? {
                    let disposition =
                        classify_play(true, false, row.get(c_at)?, row.get(c_date)?, today.now_ms);
                    let hour = match c_hour {
                        Some(c) => row.get(c)?,
                        None => None,
                    };
                    let offset: Option<i32> = row.get(c_offset)?;
                    let _ = acc.add(disposition, hour, offset, by, None);
                }
                if want_top_artists {
                    // Covering-index scan on `play_event_artist_listed` avoids
                    // per-play `play_event_artist` B-tree lookups when hour is
                    // not needed.
                    let mut stmt = connection.prepare_cached(ARTIST_TALLIES_ALL)?;
                    let c_key = stmt.column_index("key_id")?;
                    let c_date = stmt.column_index("local_date")?;
                    let c_at = stmt.column_index("at_ms")?;
                    let mut rows = stmt.query([listener])?;
                    while let Some(row) = rows.next()? {
                        let disposition = classify_play(
                            true,
                            false,
                            row.get(c_at)?,
                            row.get(c_date)?,
                            today.now_ms,
                        );
                        if let PlayDisposition::Dated { local_date, .. } = disposition
                            && let Some(key) = span_bucket_key(local_date, None, by)
                        {
                            let ha_id: i64 = row.get(c_key)?;
                            *top_artists
                                .entry(key)
                                .or_default()
                                .entry(ha_id)
                                .or_default() += 1;
                        }
                    }
                }
            } else if !filter.dated_only() && want_top_artists {
                let mut stmt = connection.prepare_cached(SPAN_ALL_PLAYS_ARTISTS_HOUR_SQL)?;
                let c_pe = stmt.column_index("pe_id")?;
                let c_date = stmt.column_index("local_date")?;
                let c_at = stmt.column_index("at_ms")?;
                let c_hour = stmt.column_index("local_hour")?;
                let c_offset = stmt.column_index("utc_offset_minutes")?;
                let c_ha = stmt.column_index("ha_id")?;
                let mut rows = stmt.query([listener])?;
                let mut cur_pe = i64::MIN;
                let mut cur_key: Option<i64> = None;
                while let Some(row) = rows.next()? {
                    let pe_id: i64 = row.get(c_pe)?;
                    if pe_id != cur_pe {
                        cur_pe = pe_id;
                        let disposition = classify_play(
                            true,
                            false,
                            row.get(c_at)?,
                            row.get(c_date)?,
                            today.now_ms,
                        );
                        let hour: Option<i64> = row.get(c_hour)?;
                        let offset: Option<i32> = row.get(c_offset)?;
                        cur_key = acc.add(disposition, hour, offset, by, None);
                    }
                    if let (Some(key), Some(ha_id)) = (cur_key, row.get::<_, Option<i64>>(c_ha)?) {
                        *top_artists
                            .entry(key)
                            .or_default()
                            .entry(ha_id)
                            .or_default() += 1;
                    }
                }
            } else {
                for_each_counted_play(connection, listener, PlayScope::All, filter, |play| {
                    let key = acc.add(
                        play.disposition,
                        play.local_hour,
                        play.utc_offset_minutes,
                        by,
                        None,
                    );
                    if want_top_albums && let (Some(key), Some(aid)) = (key, play.heard_album_id) {
                        *top_albums.entry(key).or_default().entry(aid).or_default() += 1;
                    }
                    Ok(())
                })?;
                if want_top_artists {
                    let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
                    let mut stmt = connection.prepare_cached(DATED_ARTISTS_RANGE)?;
                    let c_key = stmt.column_index("key_id")?;
                    let c_date = stmt.column_index("local_date")?;
                    let c_at = stmt.column_index("at_ms")?;
                    let c_dow = stmt.column_index("local_dow")?;
                    let c_hour = stmt.column_index("local_hour")?;
                    let mut rows = stmt.query((listener, lo, hi))?;
                    let need_when = filter.when.is_some();
                    while let Some(row) = rows.next()? {
                        let hour: Option<i64> = row.get(c_hour)?;
                        let dow: Option<i64> = if need_when { row.get(c_dow)? } else { None };
                        if let Some(PlayDisposition::Dated { local_date, .. }) =
                            filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                            && let Some(key) = span_bucket_key(local_date, hour, by)
                        {
                            let ha_id: i64 = row.get(c_key)?;
                            *top_artists
                                .entry(key)
                                .or_default()
                                .entry(ha_id)
                                .or_default() += 1;
                        }
                    }
                }
            }
        }
        Some(ResolvedSubject::Artists(ha_ids)) => {
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Artists(ha_ids),
                filter,
                |play| {
                    let layer = if want_album_layers {
                        play.heard_album_id.map(LayerKey::HeardAlbum)
                    } else {
                        None
                    };
                    let key = acc.add(
                        play.disposition,
                        play.local_hour,
                        play.utc_offset_minutes,
                        by,
                        layer,
                    );
                    if let Some(key) = key {
                        if want_top_albums && let Some(aid) = play.heard_album_id {
                            *top_albums.entry(key).or_default().entry(aid).or_default() += 1;
                        }
                        if want_top_artists {
                            tally_play_artists(
                                connection,
                                play.id,
                                top_artists.entry(key).or_default(),
                            )?;
                        }
                    }
                    Ok(())
                },
            )?;
        }
        Some(ResolvedSubject::Albums(ha_ids)) => {
            let mut rec_cache: HashMap<i64, i64> = HashMap::new();
            let mut unbound = UnboundSongResolver::default();
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Albums(ha_ids),
                filter,
                |play| {
                    let layer = if !want_song_layers
                        || !matches!(play.disposition, PlayDisposition::Dated { .. })
                    {
                        None
                    } else if let Some(rec) = play.recording_id {
                        Some(LayerKey::Recording(canonical_recording(
                            connection,
                            &mut rec_cache,
                            rec,
                        )?))
                    } else if let Some(info) = unbound.resolve(connection, play.id)?
                        && is_unbound_pair_identity(&info.artist_key, &info.title_key)
                    {
                        *acc.unbound_titles
                            .entry((info.artist_key.clone(), info.title_key.clone()))
                            .or_default()
                            .entry(info.raw_title)
                            .or_default() += 1;
                        Some(LayerKey::UnboundSong(info.artist_key, info.title_key))
                    } else {
                        None
                    };
                    let key = acc.add(
                        play.disposition,
                        play.local_hour,
                        play.utc_offset_minutes,
                        by,
                        layer,
                    );
                    if let Some(key) = key {
                        if want_top_albums && let Some(aid) = play.heard_album_id {
                            *top_albums.entry(key).or_default().entry(aid).or_default() += 1;
                        }
                        if want_top_artists {
                            tally_play_artists(
                                connection,
                                play.id,
                                top_artists.entry(key).or_default(),
                            )?;
                        }
                    }
                    Ok(())
                },
            )?;
        }
        Some(ResolvedSubject::Recording(cid)) => {
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Recording(*cid),
                filter,
                |play| {
                    let key = acc.add(
                        play.disposition,
                        play.local_hour,
                        play.utc_offset_minutes,
                        by,
                        None,
                    );
                    if let Some(key) = key {
                        if want_top_albums && let Some(aid) = play.heard_album_id {
                            *top_albums.entry(key).or_default().entry(aid).or_default() += 1;
                        }
                        if want_top_artists {
                            tally_play_artists(
                                connection,
                                play.id,
                                top_artists.entry(key).or_default(),
                            )?;
                        }
                    }
                    Ok(())
                },
            )?;
        }
        Some(ResolvedSubject::UnboundSong { artists, title_key }) => {
            let mut unbound = UnboundSongResolver::default();
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Artists(artists),
                filter,
                |play| {
                    if play.recording_id.is_some() {
                        return Ok(());
                    }
                    if unbound.matches_subject(connection, play.id, artists, title_key)? {
                        let key = acc.add(
                            play.disposition,
                            play.local_hour,
                            play.utc_offset_minutes,
                            by,
                            None,
                        );
                        if let Some(key) = key {
                            if want_top_albums && let Some(aid) = play.heard_album_id {
                                *top_albums.entry(key).or_default().entry(aid).or_default() += 1;
                            }
                            if want_top_artists {
                                tally_play_artists(
                                    connection,
                                    play.id,
                                    top_artists.entry(key).or_default(),
                                )?;
                            }
                        }
                    }
                    Ok(())
                },
            )?;
        }
        Some(ResolvedSubject::Empty) => unreachable!(),
    }

    let top = match top_kind {
        None => TopAcc::None,
        Some(SpanTopKind::Artists) => TopAcc::Artists(top_artists),
        Some(SpanTopKind::Albums) => TopAcc::Albums(top_albums),
        Some(SpanTopKind::Songs) => unreachable!(),
    };
    finalize_span(
        connection,
        listener,
        acc,
        (top, top_limit),
        by,
        SpanFinish {
            about,
            today_date,
            scoped_album_art,
            adjacent,
        },
        library_revision,
    )
}

impl crate::History<'_> {
    /// `history.span`: play counts, distinct listening days, date bounds,
    /// undated count, and year, month, day, or hour buckets over a period.
    pub fn history_span(
        &self,
        listener: Id,
        params: HistorySpanParams,
        today: Today,
    ) -> Result<HistorySpan, Error> {
        let validated = validate_span_request(&params)?;
        self.read_snapshot(move |connection| {
            read_span(connection, listener, &params, validated, today)
        })
    }
}

#[cfg(test)]
mod tests;
