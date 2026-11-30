//! What a target's rules want, in the order they claim it.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{SyncDeviceRole, SyncDeviceUnit};

use crate::Id;

/// One rule, worked out: the tracks its query names, in its order, each
/// with the record it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// The rule.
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
    /// The rule that claimed it.
    pub rule: Id,
    /// Its appearances, in order.
    pub tracks: Vec<i64>,
}

/// What the rules claim, in claim order: every `always`, then every `in_order`,
/// each in the order the rules are in. An `exclude` takes from them all. An
/// appearance belongs to the first that claims it.
pub fn claim(rules: &[Rule]) -> Vec<Unit> {
    let of = |role: SyncDeviceRole| rules.iter().filter(move |rule| rule.role == role);
    let mut taken: HashSet<i64> = of(SyncDeviceRole::Exclude)
        .flat_map(|rule| rule.rows.iter().flatten())
        .map(|(track, _)| *track)
        .collect();
    let mut units = Vec::new();
    for rule in of(SyncDeviceRole::Always).chain(of(SyncDeviceRole::InOrder)) {
        // An album is one unit wherever in the order its tracks are. A track
        // on none is a unit of its own.
        let mut albums: HashMap<i64, usize> = HashMap::new();
        for (track, release) in rule.rows.iter().flatten().copied() {
            if !taken.insert(track) {
                continue;
            }
            let release = release.filter(|_| rule.unit == SyncDeviceUnit::Albums);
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
                rule: rule.id,
                tracks: vec![track],
            });
        }
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(
        n: u8,
        role: SyncDeviceRole,
        unit: SyncDeviceUnit,
        rows: &[&[(i64, Option<i64>)]],
    ) -> Rule {
        Rule {
            id: Id::from_bytes([n; 16]),
            role,
            unit,
            rows: rows.iter().map(|row| row.to_vec()).collect(),
        }
    }

    fn claimed(rules: &[Rule]) -> Vec<(u8, Vec<i64>)> {
        claim(rules)
            .into_iter()
            .map(|unit| (unit.rule.as_bytes()[0], unit.tracks))
            .collect()
    }

    #[test]
    fn always_comes_first_an_exclude_takes_from_all_and_the_first_to_claim_has_it() {
        use SyncDeviceRole::{Always, Exclude, InOrder};
        use SyncDeviceUnit::{Albums, Tracks};
        let first: &[(i64, Option<i64>)] = &[(1, Some(10)), (2, Some(10))];
        let second: &[(i64, Option<i64>)] = &[(3, Some(20)), (4, Some(20))];
        assert_eq!(
            claimed(&[
                rule(1, InOrder, Albums, &[first, second]),
                rule(2, Exclude, Tracks, &[&[(4, Some(20))]]),
                rule(3, InOrder, Tracks, &[second, &[(5, None)]]),
                rule(4, Always, Tracks, &[&[(2, Some(10))], &[(6, None)]]),
            ]),
            [
                (4, vec![2]),
                (4, vec![6]),
                (1, vec![1]),
                (1, vec![3]),
                (3, vec![5]),
            ]
        );
        assert!(claimed(&[rule(1, Exclude, Albums, &[first])]).is_empty());
    }

    #[test]
    fn a_unit_is_an_album_where_a_rule_says_so() {
        use SyncDeviceRole::InOrder;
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
            claimed(&[rule(1, InOrder, Albums, &rows)]),
            [(1, vec![1, 3]), (1, vec![2]), (1, vec![4]), (1, vec![5])]
        );
        assert_eq!(claimed(&[rule(1, InOrder, Tracks, &rows)]).len(), 5);
    }
}
