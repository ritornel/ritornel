//! Shared read model for recording ratings and loves.

use std::collections::{HashMap, HashSet};

use crate::{Error, SelectSpec};
use rusqlite::Connection;

/// What stands for one recording.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Said {
    /// The listener's stars, said here: 0 to 100, ten to the half star.
    pub rating: Option<i64>,
    /// Whether some source's newest love of it stands.
    pub loved: bool,
}

/// What stands for each of `recordings`, by their canonical keys. One
/// nothing is said of is left out.
pub fn said(connection: &Connection, recordings: &[i64]) -> Result<HashMap<i64, Said>, Error> {
    let wanted: HashSet<i64> = recordings.iter().copied().collect();
    if wanted.is_empty() {
        return Ok(HashMap::new());
    }
    said_where(connection, |recording| wanted.contains(&recording))
}

/// The recordings, by their canonical keys, whose stars are at least
/// `rating`.
pub fn rated_at_least(connection: &Connection, rating: i64) -> Result<Vec<i64>, Error> {
    Ok(said_where(connection, |_| true)?
        .into_iter()
        .filter(|(_, said)| said.rating.is_some_and(|stars| stars >= rating))
        .map(|(recording, _)| recording)
        .collect())
}

crate::sql_row! {
    struct RatingRow {
        kind: String = "lr.kind",
        recording: Option<i64> =
            "coalesce(sra.successor_id, a.recording_id, srr.successor_id, lr.recording_id)",
        source: i64 = "coalesce(lr.endpoint_id, -1)",
        subject: i64 = "coalesce(lr.source_item_id, -lr.recording_id)",
        value: Option<i64> = "lr.value",
        cleared: bool = "lr.cleared",
    }
}

/// What stands for each recording that is wanted.
fn said_where(
    connection: &Connection,
    wanted: impl Fn(i64) -> bool,
) -> Result<HashMap<i64, Said>, Error> {
    let mut found: HashMap<i64, Said> = HashMap::new();
    // Every row of the listener's that reaches a recording, in the order
    // they were said, so that the last seen of each source and subject is
    // its answer. The table is small: one row for each thing said.
    let mut statement = connection.prepare_cached(&RatingRow::select_sql(
        "FROM listener_rating lr
         LEFT JOIN assignment a ON a.source_item_id = lr.source_item_id
                               AND a.superseded_at_ms IS NULL
         LEFT JOIN entity_successor sra ON sra.entity_id = a.recording_id
         LEFT JOIN entity_successor srr ON srr.entity_id = lr.recording_id
         WHERE lr.listener_id = (SELECT min(id) FROM listener)
         ORDER BY lr.id",
    ))?;
    let mut rows = statement.query([])?;
    let mut loves: HashMap<(i64, i64, i64), bool> = HashMap::new();
    while let Some(row) = rows.next()? {
        let rating = RatingRow::decode(row)?;
        let Some(recording) = rating.recording else {
            continue;
        };
        if !wanted(recording) {
            continue;
        }
        match rating.kind.as_str() {
            // Stars are said here, of the song: the newest of them, on the
            // recording or on one merged into it, stands.
            "rating" if rating.source < 0 => {
                let value = rating.value;
                found.entry(recording).or_default().rating = value.filter(|_| !rating.cleared);
            }
            "love" => {
                loves.insert((recording, rating.source, rating.subject), rating.cleared);
            }
            _ => {}
        }
    }
    for ((recording, _, _), cleared) in loves {
        if !cleared {
            found.entry(recording).or_default().loved = true;
        }
    }
    Ok(found)
}
