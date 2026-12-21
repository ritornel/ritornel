//! `history.span`: play counts, distinct listening days, date bounds, undated
//! count, and year, month, day, or hour buckets over a period, optionally
//! scoped to an artist, album, or song and optionally carrying each bucket's
//! top subjects.

use std::collections::{BTreeSet, HashMap};

use ritornel_contract::{
    DEFAULT_SPAN_TOP, DominantColor, HistorySpan, HistorySpanParams, HistorySubject, ImageId,
    MAX_SPAN_TOP, MAX_SPAN_TOP_BUCKETS, RecordingId, SpanBucket, SpanGranularity, SpanLayerPlays,
    SpanSeries, SpanSubject, SpanTopItem, SpanTopKind,
};
use ritornel_domain::history::{PlayDisposition, classify_play};
use ritornel_store::HistorySnapshotToken;
use rusqlite::Connection;

use crate::history_heard::{
    ARTIST_TALLIES_ALL, CountedFilter, DATED_ARTISTS_RANGE, FastHashMap, FastHashSet,
    PLAY_ARTISTS_LOOKUP, PlayScope, ResolvedAlbum, ResolvedHeardArtist, ResolvedSubject,
    SmallCounts, SongInterner, SongPlaySink, UnboundSongPlay, UnboundSongResolver, best_spelling,
    build_song_albums, canonical_recording, describe_subject, for_each_counted_play,
    for_each_song_play, hydrate_album_art_and_artists, load_artist_images, load_bound_songs_meta,
    load_heard_artists, load_recording_fallback_covers, parse_date_range, parse_when,
    resolve_heard_albums_index, resolve_heard_albums_meta, resolve_subject, revision,
};
use crate::history_pages::date;
use crate::{Error, Id, Today};

/// Lightweight all-time scan for `history.span` (`scope: None`, no `topKind`,
/// `by != hour`), seeking `play_event_counted` and reading only date and instant.
pub(crate) const SPAN_ALL_PLAYS_SQL: &str = concat!(
    "SELECT pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
);

/// Variant of [`SPAN_ALL_PLAYS_SQL`] including `pe.local_hour` for `by: "hour"`.
pub(crate) const SPAN_ALL_PLAYS_HOUR_SQL: &str = concat!(
    "SELECT pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
);

/// Single-pass all-time scan for `history.span` with `by: "hour"` and
/// `topKind: "artists"`, seeking `play_event_counted` and joining
/// `play_event_artist` via its covering unique index so rows for the same
/// `pe.id` arrive together.
pub(crate) const SPAN_ALL_PLAYS_ARTISTS_HOUR_SQL: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pa.heard_artist_id AS ha_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LayerKey {
    HeardAlbum(i64),
    Recording(i64),
    UnboundSong(String, String),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum SeriesId {
    LibraryAlbum(i64),
    UnboundAlbum(i64),
    Recording(i64),
    UnboundSong(String, String),
}

/// Distinct-day tracker specialised by [`SpanGranularity`]: zero heap
/// allocations for `Day`, `Month`, and `Year` buckets.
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
            SpanGranularity::Day => Self::Day,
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
    layers: HashMap<LayerKey, u64>,
}

impl BucketAcc {
    #[inline]
    fn new(by: SpanGranularity) -> Self {
        Self {
            plays: 0,
            days: BucketDays::new(by),
            layers: HashMap::new(),
        }
    }
}

#[derive(Default)]
struct SpanAcc {
    plays: u64,
    first: Option<i64>,
    last: Option<i64>,
    /// Populated only for `SpanGranularity::Hour`, where calendar days can
    /// overlap across hour buckets or have `local_hour IS NULL`. For `Year`,
    /// `Month`, and `Day`, buckets partition dated plays cleanly so total days
    /// is the exact sum of bucket days with zero `HashSet` work.
    hour_days: FastHashSet<i32>,
    undated: u64,
    buckets: FastHashMap<i64, BucketAcc>,
    unbound_titles: HashMap<(String, String), HashMap<String, u64>>,
}

#[inline]
fn bucket_key(local_date: i64, local_hour: Option<i64>, by: SpanGranularity) -> Option<i64> {
    match by {
        SpanGranularity::Year => Some(local_date / 10_000),
        SpanGranularity::Month => Some(local_date / 100),
        SpanGranularity::Day => Some(local_date),
        SpanGranularity::Hour => local_hour.filter(|&h| (0..24).contains(&h)),
    }
}

fn inclusive_calendar_days(from: i64, to: i64) -> Option<i64> {
    let to_date = |ymd: i64| -> Option<jiff::civil::Date> {
        jiff::civil::Date::new(
            i16::try_from(ymd / 10_000).ok()?,
            i8::try_from((ymd / 100) % 100).ok()?,
            i8::try_from(ymd % 100).ok()?,
        )
        .ok()
    };
    let start = to_date(from)?;
    let end = to_date(to)?;
    Some(i64::from(start.until(end).ok()?.get_days()) + 1)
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
            PlayDisposition::Dated { local_date, .. } => {
                self.plays += 1;
                if self.first.is_none() || self.first.is_some_and(|f| local_date < f) {
                    self.first = Some(local_date);
                }
                if self.last.is_none() || self.last.is_some_and(|l| local_date > l) {
                    self.last = Some(local_date);
                }
                if by == SpanGranularity::Hour {
                    self.hour_days
                        .insert(i32::try_from(local_date).unwrap_or(0));
                }
                let key = bucket_key(local_date, local_hour, by)?;
                let bucket = self
                    .buckets
                    .entry(key)
                    .or_insert_with(|| BucketAcc::new(by));
                bucket.plays += 1;
                bucket.days.insert(local_date);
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

fn format_period(key: i64, by: SpanGranularity) -> String {
    match by {
        SpanGranularity::Year => format!("{key:04}"),
        SpanGranularity::Month => format!("{:04}-{:02}", key / 100, key % 100),
        SpanGranularity::Day => date(key),
        SpanGranularity::Hour => format!("{key:02}"),
    }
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
                                name: info.name.clone(),
                                tie: cid,
                                plays: 0,
                            })
                            .plays += plays;
                    }
                    None => named.push(Winner {
                        canonical: None,
                        subject,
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
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.tie.cmp(&b.tie))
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
            b.plays
                .cmp(&a.plays)
                .then_with(|| a.info.name.cmp(&b.info.name))
                .then_with(|| a.info.artist_name.cmp(&b.info.artist_name))
                .then_with(|| a.tie.cmp(&b.tie))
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
                            c.info.artist_subject.clone(),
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

    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum SongTie {
        Unbound(String, String),
        Bound(i64),
    }

    struct RankedSong {
        bound_rid: Option<i64>,
        subject: HistorySubject,
        name: String,
        artist_name: String,
        artist: Option<HistorySubject>,
        tie: SongTie,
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
                    } else if !meta.artist_key.is_empty() {
                        Some(HistorySubject::artist_key(meta.artist_key.clone()))
                    } else {
                        None
                    };
                    rows.push(RankedSong {
                        bound_rid: Some(rid),
                        subject: HistorySubject::song_recording(meta.recording_id),
                        name: meta.title.clone(),
                        artist_name: meta.artist_name.clone(),
                        artist,
                        tie: SongTie::Bound(rid),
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
                    if artist.key.is_empty() || tkey.is_empty() {
                        continue;
                    }
                    rows.push(RankedSong {
                        bound_rid: None,
                        subject: HistorySubject::song_keys(artist.key.clone(), tkey.clone()),
                        name: interner.best_spelling(&acc.spellings),
                        artist_name: artist.name.clone(),
                        artist: artist.subject(),
                        tie: SongTie::Unbound(artist.key.clone(), tkey),
                        plays: acc.plays,
                        albums: acc.albums,
                    });
                }
            }
        }
        rows.sort_by(|a, b| {
            b.plays
                .cmp(&a.plays)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.artist_name.cmp(&b.artist_name))
                .then_with(|| a.tie.cmp(&b.tie))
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
            let albums = build_song_albums(&row.albums, &song_album_meta);
            let art = albums
                .iter()
                .find_map(|a| a.image_id.map(|img| (img, a.dominant_color)))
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

fn finalize_span(
    connection: &Connection,
    listener: i64,
    acc: SpanAcc,
    (top, top_limit): (TopAcc, usize),
    by: SpanGranularity,
    (about, scoped_album_art): (
        Option<SpanSubject>,
        Option<(ImageId, Option<DominantColor>)>,
    ),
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
                LayerKey::UnboundSong(..) => {}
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
    let mut merged_buckets = Vec::with_capacity(bucket_keys.len());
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
                            subject: info.subject(),
                            name: info.name.clone(),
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
                            subject: HistorySubject::song_recording(*rec_id),
                            name: title.clone(),
                            image_id: art.map(|(img, _)| img),
                            dominant_color: art.and_then(|(_, c)| c),
                            plays: 0,
                        },
                    )
                }),
                LayerKey::UnboundSong(ak, tk) => Some((
                    SeriesId::UnboundSong(ak.clone(), tk.clone()),
                    SpanSeries {
                        subject: HistorySubject::song_keys(ak.clone(), tk.clone()),
                        name: acc
                            .unbound_titles
                            .get(&(ak.clone(), tk.clone()))
                            .map(best_spelling)
                            .unwrap_or_default(),
                        image_id: scoped_album_art.map(|(img, _)| img),
                        dominant_color: scoped_album_art.and_then(|(_, c)| c),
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
        merged_buckets.push((*period_key, bucket.plays, bucket_days, merged));
    }

    let mut ranked: Vec<(SeriesId, SpanSeries)> = totals.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.plays
            .cmp(&a.1.plays)
            .then_with(|| a.1.name.cmp(&b.1.name))
            .then_with(|| a.0.cmp(&b.0))
    });
    let mut index_of: HashMap<SeriesId, u32> = HashMap::with_capacity(ranked.len());
    let mut series = Vec::with_capacity(ranked.len());
    for (idx, (sid, item)) in ranked.into_iter().enumerate() {
        index_of.insert(sid, u32::try_from(idx).unwrap_or(0));
        series.push(item);
    }

    let buckets = merged_buckets
        .into_iter()
        .map(|(period_key, plays, days, merged)| {
            let mut layers: Vec<SpanLayerPlays> = merged
                .into_iter()
                .filter_map(|(sid, plays)| {
                    Some(SpanLayerPlays {
                        series: *index_of.get(&sid)?,
                        plays,
                    })
                })
                .collect();
            layers.sort_unstable_by_key(|l| l.series);
            let top = top_by_bucket
                .as_mut()
                .map(|m| m.remove(&period_key).unwrap_or_default());
            SpanBucket {
                period: format_period(period_key, by),
                plays,
                days,
                layers,
                top,
            }
        })
        .collect();

    let total_days = if by == SpanGranularity::Hour {
        acc.hour_days.len() as u64
    } else {
        total_bucket_days
    };
    Ok(HistorySpan {
        about,
        plays: acc.plays,
        days: total_days,
        first_played_date: acc.first.map(date),
        last_played_date: acc.last.map(date),
        undated: acc.undated,
        buckets,
        series,
        library_revision,
    })
}

fn read_span(
    connection: &Connection,
    listener: Id,
    params: &HistorySpanParams,
    today: Today,
) -> Result<HistorySpan, Error> {
    if params.top_limit.is_some() && params.top_kind.is_none() {
        return Err(Error::Invalid("topLimit requires topKind"));
    }
    let top_limit = match params.top_limit {
        Some(0) => return Err(Error::Invalid("topLimit must be between 1 and 5")),
        Some(n) if n > MAX_SPAN_TOP => {
            return Err(Error::Invalid("topLimit must be between 1 and 5"));
        }
        Some(n) => n as usize,
        None => DEFAULT_SPAN_TOP as usize,
    };

    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;
    let scope = params.scope.as_ref();
    let (from, to) = parse_date_range(
        scope.and_then(|s| s.from_date.as_deref()),
        scope.and_then(|s| s.to_date.as_deref()),
    )?;
    let when = parse_when(scope.and_then(|s| s.when.as_ref()))?;
    let by = params.by;

    // Request-only bucket guard for `topKind`: `day` and `month` require date
    // bounds spanning at most 64 calendar buckets; `year` and `hour` always
    // pass, independent of how many days or months have plays.
    if params.top_kind.is_some() {
        match by {
            SpanGranularity::Day => {
                let span_ok = match (from, to) {
                    (Some(f), Some(t)) => inclusive_calendar_days(f, t)
                        .is_some_and(|d| d <= i64::from(MAX_SPAN_TOP_BUCKETS)),
                    _ => false,
                };
                if !span_ok {
                    return Err(Error::Invalid(concat!(
                        "topKind on day buckets requires fromDate and toDate ",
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
                        "topKind on month buckets requires fromDate and toDate ",
                        "spanning at most 64 calendar months"
                    )));
                }
            }
            SpanGranularity::Year | SpanGranularity::Hour => {}
        }
    }

    let filter = CountedFilter {
        from,
        to,
        when,
        today,
    };
    let resolved_subject = scope
        .and_then(|s| s.subject.as_ref())
        .map(|s| resolve_subject(connection, s))
        .transpose()?;
    let about = match (
        scope.and_then(|s| s.subject.as_ref()),
        resolved_subject.as_ref(),
    ) {
        (Some(subj), Some(resolved)) => describe_subject(connection, listener, subj, resolved)?,
        _ => None,
    };
    if matches!(resolved_subject, Some(ResolvedSubject::Empty)) {
        return Ok(HistorySpan {
            about,
            plays: 0,
            days: 0,
            first_played_date: None,
            last_played_date: None,
            undated: 0,
            buckets: Vec::new(),
            series: Vec::new(),
            library_revision,
        });
    }

    let mut acc = SpanAcc::default();
    let scoped_album_art = if matches!(resolved_subject, Some(ResolvedSubject::Albums(_))) {
        about
            .as_ref()
            .and_then(|a| a.image_id.map(|img| (img, a.dominant_color)))
    } else {
        None
    };

    if params.top_kind == Some(SpanTopKind::Songs) {
        let mut interner = SongInterner::new(connection)?;
        let is_artist_subject = matches!(resolved_subject, Some(ResolvedSubject::Artists(_)));
        let is_album_subject = matches!(resolved_subject, Some(ResolvedSubject::Albums(_)));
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

            #[inline]
            fn on_bound(
                &mut self,
                disposition: PlayDisposition,
                local_hour: Option<i64>,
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
                let Some(key) = self.acc.add(disposition, local_hour, self.by, layer) else {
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
                let Some(key) = self.acc.add(disposition, local_hour, self.by, layer) else {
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
            fn on_unresolved(&mut self, disposition: PlayDisposition, local_hour: Option<i64>) {
                let _ = self.acc.add(disposition, local_hour, self.by, None);
            }
        }
        let (mut acc, buckets, unbound_layer_hits) = if by == SpanGranularity::Hour {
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
            if akey.is_empty() || tkey.is_empty() {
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
            (about, scoped_album_art),
            library_revision,
        );
    }

    let mut top_artists: FastHashMap<i64, FastHashMap<i64, u64>> = FastHashMap::default();
    let mut top_albums: FastHashMap<i64, FastHashMap<i64, u64>> = FastHashMap::default();
    let want_top_artists = params.top_kind == Some(SpanTopKind::Artists);
    let want_top_albums = params.top_kind == Some(SpanTopKind::Albums);

    match resolved_subject.as_ref() {
        None => {
            if !filter.dated_only()
                && !want_top_albums
                && (!want_top_artists || by != SpanGranularity::Hour)
            {
                let need_hour = by == SpanGranularity::Hour;
                let sql = if need_hour {
                    SPAN_ALL_PLAYS_HOUR_SQL
                } else {
                    SPAN_ALL_PLAYS_SQL
                };
                let mut stmt = connection.prepare_cached(sql)?;
                let c_date = stmt.column_index("local_date")?;
                let c_at = stmt.column_index("at_ms")?;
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
                    let _ = acc.add(disposition, hour, by, None);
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
                            && let Some(key) = bucket_key(local_date, None, by)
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
                        cur_key = acc.add(disposition, hour, by, None);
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
                    let key = acc.add(play.disposition, play.local_hour, by, None);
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
                            && let Some(key) = bucket_key(local_date, hour, by)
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
                    let key = acc.add(
                        play.disposition,
                        play.local_hour,
                        by,
                        play.heard_album_id.map(LayerKey::HeardAlbum),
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
                    let layer = if !matches!(play.disposition, PlayDisposition::Dated { .. }) {
                        None
                    } else if let Some(rec) = play.recording_id {
                        Some(LayerKey::Recording(canonical_recording(
                            connection,
                            &mut rec_cache,
                            rec,
                        )?))
                    } else if let Some(info) = unbound.resolve(connection, play.id)?
                        && !info.artist_key.is_empty()
                        && !info.title_key.is_empty()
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
                    let key = acc.add(play.disposition, play.local_hour, by, layer);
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
                    let key = acc.add(play.disposition, play.local_hour, by, None);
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
                        let key = acc.add(play.disposition, play.local_hour, by, None);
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

    let top = match params.top_kind {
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
        (about, scoped_album_art),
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
        self.read_snapshot(move |connection| read_span(connection, listener, &params, today))
    }
}
