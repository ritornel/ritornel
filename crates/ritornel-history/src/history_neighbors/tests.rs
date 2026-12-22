//! `history.neighbors` at the edge of now, on invented scrobbles.

use ritornel_contract::HistoryScope;

use super::*;
use crate::testing::{Rig, T0, TODAY};

const MINUTE: i64 = 60_000;

#[test]
fn next_song_is_not_one_played_in_future() {
    let rig = Rig::new();
    rig.live_in("Etc/UTC");
    rig.play(&[
        (T0 - 10 * MINUTE, "Rhea Prieto", "Low Fog", "Driftwood"),
        (T0 + 5 * MINUTE, "Rhea Prieto", "Low Fog", "Lanternfish"),
    ]);
    let next = |today| {
        let params = HistoryNeighborsParams {
            scope: HistoryScope {
                subject: Some(HistorySubject::song_keys(
                    "rhea prieto".to_owned(),
                    "driftwood".to_owned(),
                )),
                ..HistoryScope::default()
            },
            direction: NeighborDirection::Next,
            order: None,
            limit: None,
            offset: None,
        };
        let found = rig.history().history_neighbors(rig.listener, params, today);
        found.unwrap().total
    };
    assert_eq!(next(TODAY), 0);
    let later = Today {
        now_ms: T0 + 10 * MINUTE,
        ..TODAY
    };
    assert_eq!(next(later), 1);
}
