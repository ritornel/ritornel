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
    if recordings.is_empty() {
        return Ok(HashMap::new());
    }
    let Some(listener) = connection
        .prepare_cached("SELECT min(id) FROM listener")?
        .query_row([], crate::sql_row::scalar::<Option<i64>>)?
    else {
        return Ok(HashMap::new());
    };
    Ok(said_totals(connection, listener, Some(recordings))?
        .into_iter()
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
    let scope = if recordings.is_some() {
        "AND (lr.recording_id IN (SELECT value FROM json_each(?2))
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
           ))"
    } else {
        ""
    };
    let mut statement = connection.prepare_cached(&RatingRow::select_sql(&format!(
        "FROM listener_rating lr
         LEFT JOIN placement a ON a.source_item_id = lr.source_item_id
         LEFT JOIN entity_successor sra ON sra.entity_id = a.recording_id
         LEFT JOIN entity_successor srr ON srr.entity_id = lr.recording_id
         WHERE lr.listener_id = ?1 {scope}
         ORDER BY lr.id"
    )))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FixedClock;

    #[test]
    fn said_scopes_to_requested_recordings_across_direct_successor_and_placement_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::migrate::run(&mut conn, crate::migrate::LIBRARY, &FixedClock::at(0)).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO listener (id, public_uuid, name, rev)
             VALUES (1, randomblob(16), 'L', 1);
             INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             VALUES (20, 'recording', 2, 1),
                    (30, 'recording', 3, 1);
             INSERT INTO placement
               (source_item_id, recording_id, track_id, release_id, release_group_id,
                method, needs_review, across_albums, rev)
             VALUES (103, 30, 1, 1, 1, 'tags_duration', 0, 0, 1),
                    (104, 4, 1, 1, 1, 'tags_duration', 0, 0, 1);
             INSERT INTO listener_rating
               (listener_id, endpoint_id, actor_kind, recording_id, source_item_id, kind, value,
                cleared, rated_at_ms, rev)
             VALUES
               -- Direct recording_id rating on recording 1
               (1, NULL, 'person', 1, NULL, 'rating', 80, 0, 100, 1),
               -- Rating and love on merged recording 20 -> canonical 2
               (1, NULL, 'person', 20, NULL, 'rating', 60, 0, 100, 1),
               (1, NULL, 'person', 20, NULL, 'love', NULL, 0, 100, 1),
               -- External source_item_id love via placement -> merged 30 -> canonical 3
               (1, 5, NULL, NULL, 103, 'love', NULL, 0, 100, 1),
               -- Unrequested recording 4 must not leak into results
               (1, NULL, 'person', 4, NULL, 'rating', 100, 0, 100, 1),
               (1, 5, NULL, NULL, 104, 'love', NULL, 0, 100, 1);",
        )
        .unwrap();

        let got = said(&conn, &[1, 2, 3]).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(
            got[&1],
            Said {
                rating: Some(80),
                loved: false
            }
        );
        assert_eq!(
            got[&2],
            Said {
                rating: Some(60),
                loved: true
            }
        );
        assert_eq!(
            got[&3],
            Said {
                rating: None,
                loved: true
            }
        );
        assert!(!got.contains_key(&4));
        assert!(said(&conn, &[]).unwrap().is_empty());
    }
}
