//! `history.span`: play counts, distinct listening days, date bounds, undated
//! count, and month or day buckets over a period, optionally scoped to an
//! artist, album, or song.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::{
    HistorySpan, HistorySpanParams, RecordingId, SpanBucket, SpanGranularity, SpanLayerPlays,
    SpanSeries,
};
use ritornel_domain::history::PlayDisposition;
use ritornel_store::HistorySnapshotToken;
use rusqlite::Connection;

use crate::history_heard::{
    CountedFilter, PlayScope, ResolvedSubject, Tally, UnboundSongResolver, best_spelling,
    canonical_recording, for_each_counted_play, parse_date_range, parse_when,
    resolve_heard_albums_meta, resolve_subject, revision,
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
    fn add(&mut self, disposition: PlayDisposition, by: SpanGranularity, layer: Option<LayerKey>) {
        match disposition {
            PlayDisposition::Uncounted => {}
            PlayDisposition::Undated => {
                self.tally.add_undated();
                self.undated += 1;
            }
            PlayDisposition::Dated { local_date, .. } => {
                self.tally.add_dated(local_date);
                let key = match by {
                    SpanGranularity::Month => local_date / 100,
                    SpanGranularity::Day => local_date,
                };
                let bucket = self.buckets.entry(key).or_default();
                bucket.plays += 1;
                if let Some(layer) = layer {
                    *bucket.layers.entry(layer).or_default() += 1;
                }
            }
        }
    }
}

fn format_period(key: i64, by: SpanGranularity) -> String {
    match by {
        SpanGranularity::Month => format!("{:04}-{:02}", key / 100, key % 100),
        SpanGranularity::Day => date(key),
    }
}

fn finalize_series(
    connection: &Connection,
    acc: SpanAcc,
    by: SpanGranularity,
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
    let mut rec_meta: HashMap<i64, (RecordingId, String)> = HashMap::new();
    if !rec_ids.is_empty() {
        let json = serde_json::to_string(&rec_ids.iter().copied().collect::<Vec<_>>())?;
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
                            name: info.name.clone(),
                            plays: 0,
                            release_group_id: info.release_group_id,
                            recording_id: None,
                            artist_key: Some(info.artist_key.clone()),
                            key: Some(info.key.clone()),
                        },
                    )
                }),
                LayerKey::Recording(rid) => rec_meta.get(rid).map(|(rec_id, title)| {
                    (
                        SeriesId::Recording(*rid),
                        SpanSeries {
                            name: title.clone(),
                            plays: 0,
                            release_group_id: None,
                            recording_id: Some(*rec_id),
                            artist_key: None,
                            key: None,
                        },
                    )
                }),
                LayerKey::UnboundSong(ak, tk) => Some((
                    SeriesId::UnboundSong(ak.clone(), tk.clone()),
                    SpanSeries {
                        name: acc
                            .unbound_titles
                            .get(&(ak.clone(), tk.clone()))
                            .map(best_spelling)
                            .unwrap_or_default(),
                        plays: 0,
                        release_group_id: None,
                        recording_id: None,
                        artist_key: Some(ak.clone()),
                        key: Some(tk.clone()),
                    },
                )),
            }) else {
                continue;
            };
            *merged.entry(sid.clone()).or_default() += count;
            totals.entry(sid).or_insert(template).plays += count;
        }
        merged_buckets.push((*period_key, bucket.plays, merged));
    }

    let mut ranked: Vec<(SeriesId, SpanSeries)> = totals.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.plays
            .cmp(&a.1.plays)
            .then_with(|| a.1.name.cmp(&b.1.name))
            .then_with(|| a.1.key.cmp(&b.1.key))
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
        .map(|(period_key, plays, merged)| {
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
    let (from, to) = parse_date_range(params.from_date.as_deref(), params.to_date.as_deref())?;
    let when = parse_when(params.when.as_ref())?;
    let filter = CountedFilter {
        from,
        to,
        when,
        today,
    };
    let by = params.by;
    let mut acc = SpanAcc::default();

    match params
        .subject
        .as_ref()
        .map(|s| resolve_subject(connection, s))
        .transpose()?
    {
        None => {
            for_each_counted_play(connection, listener, PlayScope::All, filter, |play| {
                acc.add(play.disposition, by, None);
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
                        by,
                        play.heard_album_id.map(LayerKey::HeardAlbum),
                    );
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
                    acc.add(play.disposition, by, layer);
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
                    acc.add(play.disposition, by, None);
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
                        acc.add(play.disposition, by, None);
                    }
                    Ok(())
                },
            )?;
        }
    }
    finalize_series(connection, acc, by, library_revision)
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
