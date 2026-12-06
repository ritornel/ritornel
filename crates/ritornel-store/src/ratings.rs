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

/// What stands for each recording of `listener` (`None` = all recordings,
/// `Some(ids)` = scoped to those canonical recording IDs), returned as
/// `(rating, loved_sources)` using the canonical Rust fold.
pub fn said_totals(
    connection: &Connection,
    listener: i64,
    recordings: Option<&[i64]>,
) -> Result<HashMap<i64, (Option<i64>, i64)>, Error> {
    if recordings.is_some_and(<[i64]>::is_empty) {
        return Ok(HashMap::new());
    }
    let mut statement = match recordings {
        None => connection.prepare_cached(&RatingRow::select_sql(
            "FROM listener_rating lr
             LEFT JOIN placement a ON a.source_item_id = lr.source_item_id
             LEFT JOIN entity_successor sra ON sra.entity_id = a.recording_id
             LEFT JOIN entity_successor srr ON srr.entity_id = lr.recording_id
             WHERE lr.listener_id = ?1
             ORDER BY lr.id",
        ))?,
        Some(_) => connection.prepare_cached(&RatingRow::select_sql(
            "FROM listener_rating lr
             LEFT JOIN placement a ON a.source_item_id = lr.source_item_id
             LEFT JOIN entity_successor sra ON sra.entity_id = a.recording_id
             LEFT JOIN entity_successor srr ON srr.entity_id = lr.recording_id
             WHERE lr.listener_id = ?1
               AND (lr.recording_id IN (SELECT value FROM json_each(?2))
                 OR lr.recording_id IN (
                   SELECT entity_id FROM entity_successor
                   WHERE successor_id IN (SELECT value FROM json_each(?2))
                 )
                 OR lr.source_item_id IN (
                   SELECT a2.source_item_id FROM placement a2
                   WHERE a2.recording_id IN (SELECT value FROM json_each(?2))
                      OR a2.recording_id IN (
                        SELECT entity_id FROM entity_successor
                        WHERE successor_id IN (SELECT value FROM json_each(?2))
                      )
                 ))
             ORDER BY lr.id",
        ))?,
    };
    let rows = match recordings {
        None => statement.query([listener])?,
        Some(ids) => {
            let json =
                serde_json::to_string(ids).map_err(|_| Error::Invalid("bad recording ids"))?;
            statement.query((listener, json))?
        }
    };
    let wanted: Option<HashSet<i64>> = recordings.map(|ids| ids.iter().copied().collect());
    fold_rating_rows(rows, |rec| wanted.as_ref().is_none_or(|w| w.contains(&rec)))
}

/// What stands for each recording that is wanted.
fn said_where(
    connection: &Connection,
    wanted: impl Fn(i64) -> bool,
) -> Result<HashMap<i64, Said>, Error> {
    let Some(listener) = connection
        .prepare_cached("SELECT min(id) FROM listener")?
        .query_row([], crate::sql_row::scalar::<Option<i64>>)?
    else {
        return Ok(HashMap::new());
    };
    Ok(said_totals(connection, listener, None)?
        .into_iter()
        .filter(|(rec, _)| wanted(*rec))
        .map(|(rec, (rating, loved_sources))| {
            (
                rec,
                Said {
                    rating,
                    loved: loved_sources > 0,
                },
            )
        })
        .collect())
}

fn fold_rating_rows(
    mut rows: rusqlite::Rows<'_>,
    wanted: impl Fn(i64) -> bool,
) -> Result<HashMap<i64, (Option<i64>, i64)>, Error> {
    let mut found: HashMap<i64, (Option<i64>, i64)> = HashMap::new();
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
                found.entry(recording).or_default().0 = rating.value.filter(|_| !rating.cleared);
            }
            "love" => {
                loves.insert((recording, rating.source, rating.subject), rating.cleared);
            }
            _ => {}
        }
    }
    for ((recording, _, _), cleared) in loves {
        if !cleared {
            found.entry(recording).or_default().1 += 1;
        }
    }
    Ok(found)
}
