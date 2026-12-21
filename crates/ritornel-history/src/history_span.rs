//! `history.span`: play counts, distinct listening days, date bounds, undated
//! count, and month or day buckets over a period, optionally scoped to an
//! artist, album, or song.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::{
    DominantColor, HistorySpan, HistorySpanParams, HistorySubject, ImageId, RecordingId,
    SpanBucket, SpanGranularity, SpanLayerPlays, SpanSeries,
};
use ritornel_domain::history::PlayDisposition;
use ritornel_store::HistorySnapshotToken;
use rusqlite::Connection;

use crate::history_heard::{
    CountedFilter, PlayScope, ResolvedSubject, SmallDays, Tally, UnboundSongResolver,
    best_spelling, canonical_recording, for_each_counted_play, load_recording_fallback_covers,
    parse_date_range, parse_when, resolve_heard_albums_meta, resolve_subject, revision,
};
use crate::history_pages::date;
use crate::{Error, Id, Today};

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

#[derive(Default)]
struct BucketAcc {
    plays: u64,
    days: SmallDays,
    layers: HashMap<LayerKey, u64>,
}

#[derive(Default)]
struct SpanAcc {
    tally: Tally,
    undated: u64,
    buckets: BTreeMap<i64, BucketAcc>,
    unbound_titles: HashMap<(String, String), HashMap<String, u64>>,
}

impl SpanAcc {
    fn add(
        &mut self,
        disposition: PlayDisposition,
        local_hour: Option<i64>,
        by: SpanGranularity,
        layer: Option<LayerKey>,
    ) {
        match disposition {
            PlayDisposition::Uncounted => {}
            PlayDisposition::Undated => {
                self.tally.add_undated();
                self.undated += 1;
            }
            PlayDisposition::Dated { local_date, .. } => {
                self.tally.add_dated(local_date);
                let key = match by {
                    SpanGranularity::Year => Some(local_date / 10_000),
                    SpanGranularity::Month => Some(local_date / 100),
                    SpanGranularity::Day => Some(local_date),
                    SpanGranularity::Hour => local_hour.filter(|&h| (0..24).contains(&h)),
                };
                if let Some(key) = key {
                    let bucket = self.buckets.entry(key).or_default();
                    bucket.plays += 1;
                    bucket.days.insert(local_date);
                    if let Some(layer) = layer {
                        *bucket.layers.entry(layer).or_default() += 1;
                    }
                }
            }
        }
    }
}

fn format_period(key: i64, by: SpanGranularity) -> String {
    match by {
        SpanGranularity::Year => format!("{key:04}"),
        SpanGranularity::Month => format!("{:04}-{:02}", key / 100, key % 100),
        SpanGranularity::Day => date(key),
        SpanGranularity::Hour => format!("{key:02}"),
    }
}

fn finalize_series(
    connection: &Connection,
    acc: SpanAcc,
    by: SpanGranularity,
    scoped_album_art: Option<(ImageId, Option<DominantColor>)>,
    library_revision: u64,
) -> Result<HistorySpan, Error> {
    let mut album_ids = BTreeSet::new();
    let mut rec_ids = BTreeSet::new();
    for bucket in acc.buckets.values() {
        for layer in bucket.layers.keys() {
            match layer {
                LayerKey::HeardAlbum(id) => {
                    album_ids.insert(*id);
                }
                LayerKey::Recording(id) => {
                    rec_ids.insert(*id);
                }
                LayerKey::UnboundSong(..) => {}
            }
        }
    }

    let album_meta = resolve_heard_albums_meta(connection, &album_ids)?;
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

    let mut totals: HashMap<SeriesId, SpanSeries> = HashMap::new();
    let mut merged_buckets = Vec::with_capacity(acc.buckets.len());
    for (period_key, bucket) in &acc.buckets {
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
        merged_buckets.push((*period_key, bucket.plays, bucket.days.len() as u64, merged));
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
            SpanBucket {
                period: format_period(period_key, by),
                plays,
                days,
                layers,
            }
        })
        .collect();

    Ok(HistorySpan {
        plays: acc.tally.plays,
        days: acc.tally.days.len() as u64,
        first_played_date: acc.tally.first.map(date),
        last_played_date: acc.tally.last.map(date),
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
    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;
    let scope = params.scope.as_ref();
    let (from, to) = parse_date_range(
        scope.and_then(|s| s.from_date.as_deref()),
        scope.and_then(|s| s.to_date.as_deref()),
    )?;
    let when = parse_when(scope.and_then(|s| s.when.as_ref()))?;
    let filter = CountedFilter {
        from,
        to,
        when,
        today,
    };
    let by = params.by;
    let mut acc = SpanAcc::default();
    let mut scoped_album_art = None;

    match scope
        .and_then(|s| s.subject.as_ref())
        .map(|s| resolve_subject(connection, s))
        .transpose()?
    {
        None => {
            for_each_counted_play(connection, listener, PlayScope::All, filter, |play| {
                acc.add(play.disposition, play.local_hour, by, None);
                Ok(())
            })?;
        }
        Some(ResolvedSubject::Artists(ha_ids)) => {
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Artists(&ha_ids),
                filter,
                |play| {
                    acc.add(
                        play.disposition,
                        play.local_hour,
                        by,
                        play.heard_album_id.map(LayerKey::HeardAlbum),
                    );
                    Ok(())
                },
            )?;
        }
        Some(ResolvedSubject::Albums(ha_ids)) => {
            let album_set: BTreeSet<i64> = ha_ids.iter().copied().collect();
            let meta = resolve_heard_albums_meta(connection, &album_set)?;
            scoped_album_art = meta
                .values()
                .find_map(|info| info.image_id.map(|img| (img, info.dominant_color)));
            let mut rec_cache: HashMap<i64, i64> = HashMap::new();
            let mut unbound = UnboundSongResolver::default();
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Albums(&ha_ids),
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
                    } else if let Some(info) = unbound.resolve(connection, play.id)? {
                        *acc.unbound_titles
                            .entry((info.artist_key.clone(), info.title_key.clone()))
                            .or_default()
                            .entry(info.raw_title)
                            .or_default() += 1;
                        Some(LayerKey::UnboundSong(info.artist_key, info.title_key))
                    } else {
                        None
                    };
                    acc.add(play.disposition, play.local_hour, by, layer);
                    Ok(())
                },
            )?;
        }
        Some(ResolvedSubject::Recording(cid)) => {
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Recording(cid),
                filter,
                |play| {
                    acc.add(play.disposition, play.local_hour, by, None);
                    Ok(())
                },
            )?;
        }
        Some(ResolvedSubject::UnboundSong { artists, title_key }) => {
            let mut unbound = UnboundSongResolver::default();
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Artists(&artists),
                filter,
                |play| {
                    if play.recording_id.is_some() {
                        return Ok(());
                    }
                    if unbound.matches_subject(connection, play.id, &artists, &title_key)? {
                        acc.add(play.disposition, play.local_hour, by, None);
                    }
                    Ok(())
                },
            )?;
        }
    }
    finalize_series(connection, acc, by, scoped_album_art, library_revision)
}

impl crate::History<'_> {
    /// `history.span`: play counts, distinct listening days, date bounds,
    /// undated count, and month or day buckets over a period.
    pub fn history_span(
        &self,
        listener: Id,
        params: HistorySpanParams,
        today: Today,
    ) -> Result<HistorySpan, Error> {
        self.read_snapshot(move |connection| read_span(connection, listener, &params, today))
    }
}
