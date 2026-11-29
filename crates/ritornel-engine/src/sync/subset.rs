//! What a target's sources want, in the order they claim it.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{SyncDeviceRole, SyncDeviceUnit};

use crate::Id;

/// One source, worked out: the tracks its query names, in its order, each
/// with the record it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// The source.
    pub id: Id,
    /// What it does.
    pub role: SyncDeviceRole,
    /// What it is cut by.
    pub unit: SyncDeviceUnit,
    /// The rows of its query it takes, already as many as it may: each the
    /// tracks of one, as an appearance and its release.
    pub rows: Vec<Vec<(i64, Option<i64>)>>,
}

/// What is taken or cut whole: an album, or a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// The source that claimed it.
    pub source: Id,
    /// Its appearances, in order.
    pub tracks: Vec<i64>,
}

/// What the sources claim, in claim order: every `always`, then every rule, each in the order
/// the sources are in. A `leave_out` takes from them all. An appearance
/// belongs to the first that claims it.
pub fn claim(sources: &[Source]) -> Vec<Unit> {
    let of = |role: SyncDeviceRole| sources.iter().filter(move |source| source.role == role);
    let mut taken: HashSet<i64> = of(SyncDeviceRole::LeaveOut)
        .flat_map(|source| source.rows.iter().flatten())
        .map(|(track, _)| *track)
        .collect();
    let mut units = Vec::new();
    for source in of(SyncDeviceRole::Always).chain(of(SyncDeviceRole::Rule)) {
        // An album is one unit wherever in the order its tracks are. A track
        // on none is a unit of its own.
        let mut albums: HashMap<i64, usize> = HashMap::new();
        for (track, release) in source.rows.iter().flatten().copied() {
            if !taken.insert(track) {
                continue;
            }
            let release = release.filter(|_| source.unit == SyncDeviceUnit::Albums);
            if let Some(unit) = release
                .and_then(|release| albums.get(&release))
                .and_then(|at| units.get_mut(*at))
            {
                let unit: &mut Unit = unit;
                unit.tracks.push(track);
                continue;
            }
            if let Some(release) = release {
                albums.insert(release, units.len());
            }
            units.push(Unit {
                source: source.id,
                tracks: vec![track],
            });
        }
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(
        n: u8,
        role: SyncDeviceRole,
        unit: SyncDeviceUnit,
        rows: &[&[(i64, Option<i64>)]],
    ) -> Source {
        Source {
            id: Id::from_bytes([n; 16]),
            role,
            unit,
            rows: rows.iter().map(|row| row.to_vec()).collect(),
        }
    }

    fn claimed(sources: &[Source]) -> Vec<(u8, Vec<i64>)> {
        claim(sources)
            .into_iter()
            .map(|unit| (unit.source.as_bytes()[0], unit.tracks))
            .collect()
    }

    #[test]
    fn always_comes_first_a_leave_out_takes_from_all_and_the_first_to_claim_has_it() {
        use SyncDeviceRole::{Always, LeaveOut, Rule};
        use SyncDeviceUnit::{Albums, Tracks};
        let first: &[(i64, Option<i64>)] = &[(1, Some(10)), (2, Some(10))];
        let second: &[(i64, Option<i64>)] = &[(3, Some(20)), (4, Some(20))];
        assert_eq!(
            claimed(&[
                source(1, Rule, Albums, &[first, second]),
                source(2, LeaveOut, Tracks, &[&[(4, Some(20))]]),
                source(3, Rule, Tracks, &[second, &[(5, None)]]),
                source(4, Always, Tracks, &[&[(2, Some(10))], &[(6, None)]]),
            ]),
            [
                (4, vec![2]),
                (4, vec![6]),
                (1, vec![1]),
                (1, vec![3]),
                (3, vec![5]),
            ]
        );
        assert!(claimed(&[source(1, LeaveOut, Albums, &[first])]).is_empty());
    }

    #[test]
    fn a_unit_is_an_album_where_a_source_says_so() {
        use SyncDeviceRole::Rule;
        use SyncDeviceUnit::{Albums, Tracks};
        // Songs, whose records come and go in the order.
        let songs: Vec<[(i64, Option<i64>); 1]> = [
            (1, Some(10)),
            (2, Some(20)),
            (3, Some(10)),
            (4, None),
            (5, None),
        ]
        .into_iter()
        .map(|song| [song])
        .collect();
        let rows: Vec<&[(i64, Option<i64>)]> = songs.iter().map(|row| &row[..]).collect();
        assert_eq!(
            claimed(&[source(1, Rule, Albums, &rows)]),
            [(1, vec![1, 3]), (1, vec![2]), (1, vec![4]), (1, vec![5])]
        );
        assert_eq!(claimed(&[source(1, Rule, Tracks, &rows)]).len(), 5);
    }
}
