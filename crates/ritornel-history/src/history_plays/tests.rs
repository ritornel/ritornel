//! What dates `history.plays` and `history.sessions` take, and the plays near a
//! day's edge, on invented scrobbles.

use ritornel_contract::{
    HeardListParams, HistoryNeighborsParams, HistoryScope, HistorySearchParams, HistorySpanParams,
    NeighborDirection, SpanGranularity,
};
use ritornel_domain::history::start_of_day_ms;

use super::*;
use crate::testing::{Rig, T0, TODAY};

const HOUR: i64 = 3_600_000;

fn dates(from: &str, to: &str) -> Option<HistoryScope> {
    Some(HistoryScope {
        from_date: Some(from.to_owned()),
        to_date: Some(to.to_owned()),
        ..HistoryScope::default()
    })
}

/// How many plays each History read that takes dates counts within them.
fn counted(rig: &Rig, from: &str, to: &str) -> Vec<(&'static str, Result<u64, Error>)> {
    let (history, listener) = (rig.history(), rig.listener);
    let scope = dates(from, to);
    let list = HeardListParams {
        scope: scope.clone(),
        ..HeardListParams::default()
    };
    let span = HistorySpanParams {
        scope: scope.clone(),
        by: SpanGranularity::Year,
        top: None,
        layers: None,
    };
    let plays = HistoryPlaysParams {
        scope: scope.clone(),
        ..HistoryPlaysParams::default()
    };
    let sessions = HistorySessionsParams {
        scope: scope.clone(),
        ..HistorySessionsParams::default()
    };
    let search = HistorySearchParams {
        query: "driftwood".to_owned(),
        scope: scope.clone(),
        limit: None,
    };
    let neighbors = HistoryNeighborsParams {
        scope: HistoryScope {
            subject: Some(HistorySubject::song_keys(
                "rhea prieto".to_owned(),
                "driftwood".to_owned(),
            )),
            ..scope.unwrap()
        },
        direction: NeighborDirection::Next,
        order: None,
        limit: None,
        offset: None,
    };
    vec![
        (
            "history.span",
            history.history_span(listener, span, TODAY).map(|r| r.plays),
        ),
        (
            "history.artists",
            history
                .heard_artists(listener, list.clone(), TODAY)
                .map(|r| r.artists.iter().map(|row| row.heard.plays).sum()),
        ),
        (
            "history.albums",
            history
                .heard_albums(listener, list.clone(), TODAY)
                .map(|r| r.albums.iter().map(|row| row.heard.plays).sum()),
        ),
        (
            "history.songs",
            history
                .heard_songs(listener, list, TODAY)
                .map(|r| r.songs.iter().map(|row| row.heard.plays).sum()),
        ),
        (
            "history.plays",
            history
                .history_plays(listener, plays, TODAY)
                .map(|r| r.plays.len() as u64),
        ),
        (
            "history.sessions",
            history
                .history_sessions(listener, sessions, TODAY)
                .map(|r| r.sessions.iter().map(|s| s.plays.len() as u64).sum()),
        ),
        (
            "history.search",
            history
                .history_search(listener, search, TODAY)
                .map(|r| r.songs.iter().map(|row| row.heard.plays).sum()),
        ),
        (
            "history.neighbors",
            history
                .history_neighbors(listener, neighbors, TODAY)
                .map(|r| r.total + 1),
        ),
    ]
}

#[test]
fn every_read_takes_every_calendar_date() {
    let rig = Rig::new();
    rig.live_in("Etc/UTC");
    rig.play(&[(T0 - HOUR, "Rhea Prieto", "Low Fog", "Driftwood")]);

    for (from, to) in [
        ("0001-01-01", "9999-12-31"),
        ("2026-11-15", "9999-12-31"),
        ("0001-01-01", "2026-11-15"),
    ] {
        for (read, plays) in counted(&rig, from, to) {
            assert_eq!(plays.unwrap(), 1, "{read} from {from} to {to}");
        }
    }
    for day in ["0001-01-01", "9999-12-31"] {
        for (read, plays) in counted(&rig, day, day) {
            assert!(plays.is_ok(), "{read} on {day}: {plays:?}");
        }
    }
    for (read, plays) in counted(&rig, "2026-02-29", "2026-12-01") {
        let refused = Error::Invalid("that calendar date does not exist");
        assert_eq!(
            plays.unwrap_err().to_string(),
            refused.to_string(),
            "{read}"
        );
    }
}

#[test]
fn day_holds_play_just_after_midnight_in_easternmost_zone() {
    let rig = Rig::new();
    rig.live_in("Pacific/Kiritimati");
    // 00:30 on 1 August at UTC+14 is 10:30 on 31 July in UTC.
    let midnight = start_of_day_ms(20260801, "Pacific/Kiritimati").unwrap();
    assert_eq!(start_of_day_ms(20260801, "UTC"), Some(midnight + 14 * HOUR));
    rig.play(&[(midnight + HOUR / 2, "Rhea Prieto", "Low Fog", "Driftwood")]);

    for (read, plays) in counted(&rig, "2026-08-01", "2026-08-01") {
        assert_eq!(plays.unwrap(), 1, "{read}");
    }
    let empty = dates("2026-07-31", "2026-07-31");
    let day_before = HistoryPlaysParams {
        scope: empty,
        ..HistoryPlaysParams::default()
    };
    let found = rig.history().history_plays(rig.listener, day_before, TODAY);
    assert!(found.unwrap().plays.is_empty());
}
