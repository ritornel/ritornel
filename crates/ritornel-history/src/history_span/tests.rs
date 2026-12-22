//! What a layered `history.span` keeps when not all of it fits one answer, on
//! invented scrobbles.

use ritornel_contract::HistoryScope;
use ritornel_domain::normalize::album_key;
use ritornel_store::{InvalidationSet, WriteScope};

use super::*;
use crate::testing::{Rig, T0, TODAY, request};

const SERIES: usize = MAX_SPAN_SERIES as usize;
const ENTRIES: usize = MAX_SPAN_LAYER_CELLS as usize;
const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;

fn fit(ranked: &[(usize, usize)], room: usize) -> usize {
    series_that_fit(ranked.iter().copied(), room)
}

#[test]
fn series_fit_up_to_each_bound_and_no_further() {
    assert_eq!(fit(&vec![(1, 1); SERIES], usize::MAX), SERIES);
    assert_eq!(fit(&vec![(1, 1); SERIES + 1], usize::MAX), SERIES);
    assert_eq!(fit(&[(ENTRIES - 1, 1), (1, 1)], usize::MAX), 2);
    assert_eq!(fit(&[(ENTRIES - 1, 1), (2, 1)], usize::MAX), 1);
    assert_eq!(fit(&[(1, 60), (1, 40)], 100), 2);
    assert_eq!(fit(&[(1, 60), (1, 41)], 100), 1);
    assert_eq!(fit(&[(ENTRIES + 1, 1)], usize::MAX), 0);
}

#[test]
fn first_series_that_does_not_fit_ends_selection() {
    // The last would fit by itself, but has fewer plays than the one left out.
    assert_eq!(fit(&[(ENTRIES - 1, 1), (2, 1), (1, 1)], usize::MAX), 1);
    assert_eq!(fit(&[(1, 60), (1, 41), (1, 1)], 100), 1);
}

/// Keeps plays by one artist, of the album named by each index into `names`. The
/// rows are written as an import would derive them, which takes far longer.
fn played(names: &[String], plays: impl Iterator<Item = (i64, usize)>) -> Rig {
    let rig = Rig::new();
    let albums: Vec<_> = names.iter().map(|name| (album_key(name), name)).collect();
    let albums = serde_json::to_string(&albums).unwrap();
    let plays = serde_json::to_string(&plays.collect::<Vec<_>>()).unwrap();
    let scoped = request("test.plays").scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
    rig.library
        .write(scoped, move |write| {
            let connection = write.connection();
            connection.execute_batch(
                "INSERT INTO heard_artist (id, name_key, name, rev)
                 VALUES (1, 'rhea prieto', 'Rhea Prieto', 1)",
            )?;
            connection.execute(
                "INSERT INTO heard_album (id, heard_artist_id, name_key, name, rev)
                 SELECT key + 1, 1, value ->> 0, value ->> 1, 1 FROM json_each(?1)",
                [albums],
            )?;
            connection.execute(
                "INSERT INTO play_event
                   (id, public_uuid, listener_id, heard_album_id, event_at_ms, time_anchor,
                    clock_basis, zone_name, zone_basis, utc_offset_minutes, local_date_ymd,
                    month_day, local_hour, local_dow, calendar_basis, evidence_class, outcome,
                    counts, count_basis, play_rule_version, grouper_version, is_ours, rev)
                 SELECT key + 1, randomblob(16), (SELECT id FROM listener), album + 1, at_ms,
                        'start', 'source_utc', 'Etc/UTC', 'assumed', 0,
                        CAST(strftime('%Y%m%d', at_ms / 1000, 'unixepoch') AS INTEGER),
                        CAST(strftime('%m%d', at_ms / 1000, 'unixepoch') AS INTEGER),
                        CAST(strftime('%H', at_ms / 1000, 'unixepoch') AS INTEGER),
                        CAST(strftime('%w', at_ms / 1000, 'unixepoch') AS INTEGER),
                        'zone', 'observed', 'listened', 1, 'source_verdict', 2, 7, 0, 1
                 FROM (SELECT key, value ->> 0 AS at_ms, value ->> 1 AS album
                       FROM json_each(?1))",
                [plays],
            )?;
            connection.execute_batch(
                "INSERT INTO play_event_artist
                   (heard_artist_id, play_event_id, listener_id, counted, local_date_ymd,
                    event_at_ms, spelling, rev)
                 SELECT 1, id, listener_id, 1, local_date_ymd, event_at_ms, 'Rhea Prieto', 1
                 FROM play_event",
            )?;
            Ok(String::new())
        })
        .unwrap();
    rig
}

fn read(rig: &Rig, by: SpanGranularity, layers: Option<SpanLayers>) -> HistorySpan {
    let year = |from: &str| (by == SpanGranularity::Day).then(|| from.to_owned());
    let params = HistorySpanParams {
        scope: Some(HistoryScope {
            subject: Some(HistorySubject::artist_key("rhea prieto".to_owned())),
            from_date: year("2025-11-15"),
            to_date: year("2026-11-15"),
            ..HistoryScope::default()
        }),
        by,
        top: None,
        layers,
    };
    let span = rig.history().history_span(rig.listener, params, TODAY);
    span.unwrap()
}

/// The span by album, with all that holds of any of them checked: it differs
/// from the one without layers in its layers alone, holds each series whole and
/// keeps the bounds.
fn by_album(rig: &Rig, by: SpanGranularity) -> HistorySpan {
    let span = read(rig, by, Some(SpanLayers::Albums));
    let mut bare = span.clone();
    bare.series.clear();
    for bucket in &mut bare.buckets {
        bucket.layers.clear();
    }
    assert_eq!(bare, read(rig, by, None));

    let mut held = vec![0; span.series.len()];
    for layer in span.buckets.iter().flat_map(|bucket| &bucket.layers) {
        held[layer.series as usize] += layer.plays;
    }
    let plays: Vec<u64> = span.series.iter().map(|series| series.plays).collect();
    assert_eq!(held, plays, "a series is cut part-way");
    assert!(plays.is_sorted_by(|a, b| a >= b));

    assert!(span.series.len() <= SERIES);
    assert!(entries(&span) <= ENTRIES);
    let bytes = wire_bytes(&span).unwrap();
    assert!(bytes <= ROOM, "{bytes} bytes");
    span
}

fn entries(span: &HistorySpan) -> usize {
    span.buckets.iter().map(|bucket| bucket.layers.len()).sum()
}

fn unlayered(span: &HistorySpan) -> u64 {
    let kept: u64 = span.series.iter().map(|series| series.plays).sum();
    span.plays - kept
}

fn numbered(count: usize) -> Vec<String> {
    (0..count).map(|n| format!("Volume {n:05}")).collect()
}

#[test]
fn albums_tied_at_cut_are_kept_by_name_in_any_buckets() {
    let names = numbered(SERIES + 1);
    for albums in [SERIES, SERIES + 1] {
        // Neither first nor last by name is first or last by time.
        let shuffled = (0..albums).map(|n| (T0 - n as i64 * 6 * 60 * MINUTE, n * 389 % albums));
        let rig = played(&names, shuffled);
        for by in [
            SpanGranularity::Year,
            SpanGranularity::Month,
            SpanGranularity::Hour,
        ] {
            let span = by_album(&rig, by);
            let kept = span.series.iter().map(|series| &series.name);
            assert!(kept.eq(&names[..SERIES]), "{albums} albums by {by:?}");
            assert_eq!(unlayered(&span), (albums - SERIES) as u64);
        }
    }
}

#[test]
fn album_that_fits_by_count_but_not_by_entries_is_left_out() {
    // 45 albums on 364 days each and one on 4 days are 16,384 entries.
    let names = numbered(47);
    let days = |album: usize, days: i64| {
        (1..=days).map(move |day| (T0 - day * DAY - album as i64 * MINUTE, album))
    };
    let full = || {
        (0..45)
            .flat_map(|album| days(album, 364))
            .chain(days(45, 4))
    };

    let exact = by_album(&played(&names, full()), SpanGranularity::Day);
    assert_eq!((exact.series.len(), entries(&exact)), (46, ENTRIES));
    assert_eq!(unlayered(&exact), 0);

    let rig = played(&names, full().chain(days(46, 1)));
    let over = by_album(&rig, SpanGranularity::Day);
    assert_eq!(over.series, exact.series);
    assert_eq!(entries(&over), ENTRIES);
    assert_eq!(unlayered(&over), 1);
}

#[test]
fn artist_of_125000_plays_fits_one_message() {
    const PLAYS: usize = 125_000;
    // Some albums are played far more than others, over ten years.
    let names = numbered(20_000);
    let plays = (0..PLAYS).map(|n| {
        let album = if n % 3 == 0 {
            n % 1_500
        } else {
            n * 7_919 % names.len()
        };
        (T0 - n as i64 * 42 * MINUTE, album)
    });
    let rig = played(&names, plays);
    let span = by_album(&rig, SpanGranularity::Month);
    assert_eq!(span.plays, PLAYS as u64);
    let in_buckets: u64 = span.buckets.iter().map(|bucket| bucket.plays).sum();
    assert_eq!(in_buckets, PLAYS as u64);
    assert!(!span.series.is_empty() && unlayered(&span) > 0);
}

#[test]
fn long_names_leave_out_what_does_not_fit_in_bytes() {
    // Each name is escaped on the wire, and is in its series and its subject.
    let names: Vec<String> = (0..400)
        .map(|n| format!("{n:03} {}", "\"a\\ ".repeat(1_000)))
        .collect();
    let rig = played(
        &names,
        (0..names.len()).map(|n| (T0 - n as i64 * MINUTE, n)),
    );
    let span = by_album(&rig, SpanGranularity::Month);
    assert!((1..names.len()).contains(&span.series.len()));
    let kept = span.series.iter().map(|series| &series.name);
    assert!(kept.eq(&names[..span.series.len()]));
}

#[test]
fn cohorts_keep_most_played_and_stay_in_order_of_year() {
    // One cohort too many, each played once more than the one before it.
    let years = 1_000..=1_000 + SERIES as i32;
    let plays_of = |year: i32| year.abs_diff(999).into();
    let cohort = |year: i32| {
        let series = SpanSeries {
            subject: None,
            name: format!("{year:04}"),
            cohort_year: Some(year),
            image_id: None,
            dominant_color: None,
            plays: plays_of(year),
        };
        (SeriesId::CohortYear(year), series)
    };
    let layers = years
        .clone()
        .map(|year| (SeriesId::CohortYear(year), plays_of(year)));
    let mut span = read(
        &played(&[], std::iter::empty()),
        SpanGranularity::Year,
        None,
    );
    span.buckets.push(SpanBucket {
        period: "2026".to_owned(),
        plays: years.clone().map(plays_of).sum(),
        days: 1,
        first_played_at_ms: None,
        first_utc_offset_minutes: None,
        last_played_at_ms: None,
        last_utc_offset_minutes: None,
        layers: Vec::new(),
        top: None,
    });
    let layered = vec![layers.collect()];
    add_layers(&mut span, years.clone().map(cohort).collect(), layered).unwrap();

    let kept = span.series.iter().filter_map(|series| series.cohort_year);
    assert!(kept.eq(years.skip(1)));
    let layered: u64 = span.buckets[0].layers.iter().map(|layer| layer.plays).sum();
    assert_eq!(span.buckets[0].plays - layered, 1);
}
