use crate::Today;
use crate::invent::testing::{NOW, library_drawing};
use crate::invent::{PlaysPlan, invent_plays};

const TODAY: Today = Today {
    now_ms: NOW,
    year: 2026,
    month: 11,
    date: 20261115,
};

#[test]
fn the_stream_holds_every_counted_play_in_layers_by_the_year_each_artist_was_found() {
    let invented = library_drawing(30);
    let store = &invented.store;
    let listener = store.history().default_listener().unwrap().unwrap();
    let empty = store.history().history_stream(listener, TODAY).unwrap();
    assert_eq!((empty.from_month, empty.months), (None, 0));

    let plan = PlaysPlan {
        plays: 3_000,
        seed: 5,
        now_ms: NOW,
        years: 6,
        zone_name: "Europe/London".to_owned(),
    };
    invent_plays(store, &plan, |_, _| {}).unwrap();
    let stream = store.history().history_stream(listener, TODAY).unwrap();
    let counted: i64 = store
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM play_event WHERE counts = 1
                   AND excluded = 0 AND local_date_ymd IS NOT NULL",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    // Every counted, dated play is in one month and one layer.
    assert_eq!(stream.days_left_out, 0);
    assert_eq!(
        stream.total.iter().sum::<u64>(),
        u64::try_from(counted).unwrap()
    );
    assert_eq!(stream.total.len(), stream.months as usize);
    for month in 0..stream.months as usize {
        let layered: u64 = stream.layers.iter().map(|layer| layer.plays[month]).sum();
        assert_eq!(layered, stream.total[month], "month {month}");
    }
    // It ends this month and begins with the first play, six years back.
    assert_eq!(
        stream.from_month.as_deref().map(|from| &from[..4]),
        Some("2020")
    );
    assert!(
        stream
            .layers
            .windows(2)
            .all(|pair| pair[0].year < pair[1].year)
    );
    // A layer has no plays before its year, and names who made it up.
    let start: i32 = stream.from_month.as_deref().unwrap()[..4].parse().unwrap();
    let start_month: usize = stream.from_month.as_deref().unwrap()[5..].parse().unwrap();
    for layer in &stream.layers {
        let before = (layer.year - start) as usize * 12;
        let before = before.saturating_sub(start_month - 1);
        assert!(
            layer.plays[..before].iter().all(|&plays| plays == 0),
            "{}",
            layer.year
        );
        for (plays, most) in layer.plays.iter().zip(&layer.most) {
            assert_eq!(*plays == 0, most.is_empty());
            assert!(most.len() <= 3);
            assert!(
                most.iter()
                    .all(|&artist| (artist as usize) < stream.artists.len())
            );
        }
    }
}

#[test]
fn busy_days_count_in_the_stream_and_on_this_day() {
    use super::import_store_tests::{batch, record, rig};
    use crate::{WriteRequest, ZonePeriodRow};

    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    let day = 86_400_000;
    for (end, count) in [(NOW - 31 * day, 300), (NOW, 301)] {
        let records = (0..count)
            .map(|i| record(end - i * 120_000, "Amber Window", "Plain Sight", 0))
            .collect();
        rig.ingest(&batch(records, end - 12 * 3_600_000, end + 1000));
    }
    // Until a zone is known, neither date belongs on the chart.
    assert!(
        history
            .history_stream(listener, TODAY)
            .unwrap()
            .total
            .is_empty()
    );
    history
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: "UTC".into(),
                from_ms: None,
                to_ms: None,
            }],
            |changed| changed.to_string(),
        )
        .unwrap();
    assert_eq!(
        history
            .plays_on_this_day(listener, 1015, TODAY.now_ms)
            .unwrap()
            .len(),
        300
    );
    assert_eq!(
        history
            .plays_on_this_day(listener, 1115, TODAY.now_ms)
            .unwrap()
            .len(),
        301
    );
    let stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(stream.total, [300, 301]);
    assert_eq!(stream.days_left_out, 0);
    assert_eq!(stream.layers.len(), 1);
    assert_eq!(stream.layers[0].plays, stream.total);
    assert_eq!(stream.artists, ["Amber Window"]);
}
