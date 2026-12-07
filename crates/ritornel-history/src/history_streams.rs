//! Spotify's streams as derivation reads them: those in force, each
//! track's length as they give it, and, for any import, the streams and
//! scrobbles the stream matcher could join it with, which derivation
//! widens to so that an incremental derive equals a rebuild. See "Spotify
//! streams" in docs/internals/history.md.

use std::collections::{BTreeSet, HashMap};

use ritornel_contract::{LONGEST_STREAM_MS, SpotifyStream};
use ritornel_domain::history::StreamImport;
use ritornel_domain::key::{EndpointKey, ListenerKey, ObservationKey, SourceItemKey};
use ritornel_domain::streams::{
    PARTNER_WITHIN_MS, Stream, WITHIN_MS, events, lengths as track_lengths, name_key,
};
use rusqlite::{Connection, OptionalExtension};

use crate::Error;
use crate::history_store::record_of;
use crate::stream_import::{STORED_STREAM, stored_stream};
use ritornel_store::history_record::ScrobbleRecord;

/// The runs in force: those whose newest ledger entry is `applied`.
macro_rules! runs_in_force {
    () => {
        "SELECT r.id FROM import_run r WHERE r.state = 'applied'"
    };
}
pub(crate) use runs_in_force;

/// The streams in force, as a query: those a run in force held.
pub(crate) const IN_FORCE: &str = concat!(
    "SELECT DISTINCT h.observation_id FROM import_run_stream h WHERE h.run_id IN (",
    runs_in_force!(),
    ")"
);

/// Whether the observation `o` is a stream in force, as a condition that
/// looks it up by its index rather than listing every stream in force.
const HELD: &str = concat!(
    "EXISTS (SELECT 1 FROM import_run_stream h
             WHERE h.observation_id = o.id AND h.run_id IN (",
    runs_in_force!(),
    "))"
);

/// A stream in force as derivation reads it, from [`columns`].
fn stream_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StreamImport> {
    Ok(StreamImport {
        observation: ObservationKey::from_raw(row.get(0)?),
        endpoint: EndpointKey::from_raw(row.get(1)?),
        listener: ListenerKey::from_raw(row.get(2)?),
        source_item: SourceItemKey::from_raw(row.get(3)?),
        key: row.get(4)?,
        record: stored_stream(row, 5)?,
    })
}

/// What [`stream_row`] reads, from the observation `o`.
fn columns() -> String {
    format!("o.id, o.endpoint_id, o.listener_id, o.source_item_id, {STORED_STREAM}")
}

/// The streams in force with these observation IDs, or every one.
pub(crate) fn streams(
    connection: &Connection,
    only: Option<&BTreeSet<i64>>,
) -> Result<Vec<StreamImport>, Error> {
    let columns = columns();
    let Some(only) = only else {
        let mut statement = connection.prepare(&format!(
            "SELECT {columns} FROM ({IN_FORCE}) f
             JOIN history_observation o ON o.id = f.observation_id
             WHERE o.source_item_id IS NOT NULL
             ORDER BY o.id"
        ))?;
        let rows = statement.query_map([], stream_row)?;
        return Ok(rows.collect::<Result<_, _>>()?);
    };
    let mut one = connection.prepare_cached(&format!(
        "SELECT {columns} FROM history_observation o
         WHERE o.id = ?1 AND o.kind = 'stream_import' AND {HELD}"
    ))?;
    let mut found = Vec::new();
    for observation in only {
        if let Some(stream) = one.query_row([observation], stream_row).optional()? {
            found.push(stream);
        }
    }
    Ok(found)
}

/// Each track's length as these streams give it, by track URI.
pub(crate) fn lengths_of(streams: &[StreamImport]) -> HashMap<String, i64> {
    let keyed: Vec<Stream> = streams
        .iter()
        .map(|stream| Stream {
            key: stream.key.clone(),
            record: stream.record.clone(),
        })
        .collect();
    track_lengths(&keyed, &events(&keyed))
}

/// The length of each of these tracks, by their source items, as their
/// streams in force give it, by track URI.
pub(crate) fn lengths(
    connection: &Connection,
    tracks: &BTreeSet<i64>,
) -> Result<HashMap<String, i64>, Error> {
    let mut of_track = connection.prepare_cached(&format!(
        "SELECT {} FROM history_observation o
         WHERE o.source_item_id = ?1 AND o.kind = 'stream_import' AND {HELD}",
        columns()
    ))?;
    let mut found = Vec::new();
    for track in tracks {
        for stream in of_track.query_map([track], stream_row)? {
            found.push(stream?);
        }
    }
    Ok(lengths_of(&found))
}

/// An import as the neighbourhood reads it: a stream in force, or a
/// scrobble of an account, by its time and names.
enum Near {
    Stream(SpotifyStream),
    Scrobble { at_ms: i64, names: (String, String) },
}

fn near(connection: &Connection, observation: i64) -> Result<Option<Near>, Error> {
    if let Some(stream) = streams(connection, Some(&BTreeSet::from([observation])))?.pop() {
        return Ok(Some(Near::Stream(stream.record)));
    }
    let scrobble: Option<ScrobbleRecord> = connection
        .prepare_cached(
            "SELECT o.record FROM history_observation o
             JOIN service_account a ON a.endpoint_id = o.endpoint_id
             WHERE o.id = ?1 AND o.kind = 'scrobble_import'",
        )?
        .query_row([observation], |row| record_of(row, 0))
        .optional()?;
    Ok(scrobble.map(|record| Near::Scrobble {
        at_ms: record.played_at_ms,
        names: (name_key(&record.artist), name_key(&record.title)),
    }))
}

/// Whether a scrobble of these names at `at_ms` could be joined to this
/// stream by any tier, or is a record of its names close enough to decide
/// whether tier C may join something else.
fn could_join(stream: &SpotifyStream, at_ms: i64, names: &(String, String)) -> bool {
    let own = (name_key(&stream.artist), name_key(&stream.title));
    let start = stream.ended_at_ms.saturating_sub(stream.played_ms);
    let apart = (i128::from(at_ms) - i128::from(start)).abs();
    if own == *names {
        // Tier A, a partner that keeps tier C away, or tier B.
        return apart <= i128::from(PARTNER_WITHIN_MS)
            || (at_ms >= start && at_ms <= stream.ended_at_ms.saturating_add(WITHIN_MS));
    }
    // Tier C.
    apart <= i128::from(WITHIN_MS) && (own.0 == names.0 || own.1 == names.1)
}

/// The plays of any endpoint that began between two instants, but one.
/// `CROSS JOIN` keeps the endpoints outside, so that each searches its
/// window by `observation_time` with or without statistics.
pub(crate) const STREAMS_NEAR: &str = "SELECT o.id FROM history_endpoint e
    CROSS JOIN history_observation o
      ON o.kind IN ('scrobble_import', 'stream_import') AND o.endpoint_id = e.id
     AND o.played_at_ms BETWEEN ?1 AND ?2
    WHERE o.id <> ?3";

/// The streams of any endpoint that began between two instants, as
/// [`stored_stream`] reads them from the third column, endpoint by
/// endpoint, as [`STREAMS_NEAR`] reads them.
pub(crate) const STREAM_CANDIDATES: &str =
    "SELECT o.id, o.played_at_ms, o.external_key, o.record FROM history_endpoint e
     CROSS JOIN history_observation o
       ON o.kind = 'stream_import' AND o.endpoint_id = e.id
      AND o.played_at_ms BETWEEN ?1 AND ?2";

/// The streams and scrobbles an import could be joined with by any tier,
/// and a stream's repeats: what deriving it again must derive with it, so
/// that the matcher sees all it would see in a rebuild.
pub(crate) fn neighbours(connection: &Connection, observation: i64) -> Result<Vec<i64>, Error> {
    let Some(this) = near(connection, observation)? else {
        return Ok(Vec::new());
    };
    let around = match &this {
        Near::Stream(record) => {
            let from = record
                .ended_at_ms
                .saturating_sub(record.played_ms)
                .saturating_sub(PARTNER_WITHIN_MS);
            let to = record.ended_at_ms.saturating_add(PARTNER_WITHIN_MS);
            connection
                .prepare_cached(STREAMS_NEAR)?
                .query_map((from, to, observation), |row| row.get(0))?
                .collect::<Result<_, _>>()?
        }
        Near::Scrobble { at_ms, .. } => stream_candidates(connection, *at_ms)?,
    };
    let mut found = Vec::new();
    for other in around {
        let Some(that) = near(connection, other)? else {
            continue;
        };
        let joins = match (&this, &that) {
            (Near::Stream(record), Near::Scrobble { at_ms, names })
            | (Near::Scrobble { at_ms, names }, Near::Stream(record)) => {
                could_join(record, *at_ms, names)
            }
            // A stream's repeats are one event with it.
            (Near::Stream(a), Near::Stream(b)) => {
                (a.ended_at_ms, a.played_ms, &a.track_uri)
                    == (b.ended_at_ms, b.played_ms, &b.track_uri)
            }
            (Near::Scrobble { .. }, Near::Scrobble { .. }) => false,
        };
        if joins {
            found.push(other);
        }
    }
    Ok(found)
}

/// Streams that start within the partner window, plus earlier streams that
/// were still playing close enough to the scrobble for tier B.
fn stream_candidates(connection: &Connection, at_ms: i64) -> Result<Vec<i64>, Error> {
    let from = at_ms.saturating_sub(PARTNER_WITHIN_MS);
    let earliest =
        at_ms.saturating_sub(PARTNER_WITHIN_MS.max(LONGEST_STREAM_MS.saturating_add(WITHIN_MS)));
    let ended_by = at_ms.saturating_sub(WITHIN_MS);
    let mut statement = connection.prepare_cached(STREAM_CANDIDATES)?;
    let mut found = Vec::new();
    let rows = statement.query_map((earliest, at_ms.saturating_add(PARTNER_WITHIN_MS)), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            stored_stream(row, 3)?,
        ))
    })?;
    for row in rows {
        let (stream, started, record) = row?;
        if started >= from || record.ended_at_ms >= ended_by {
            found.push(stream);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrobble_only_batch_reads_no_stream_candidates() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE history_endpoint (id INTEGER PRIMARY KEY);
             CREATE TABLE history_observation (id INTEGER PRIMARY KEY, endpoint_id INTEGER,
               kind TEXT, played_at_ms INTEGER, external_key BLOB, record TEXT);
             INSERT INTO history_endpoint VALUES (1);
             INSERT INTO history_observation VALUES (1, 1, 'scrobble_import', 1000, x'01', '{}'),
               (2, 1, 'scrobble_import', 2000, x'02', '{}'),
               (3, 1, 'scrobble_import', 3000, x'03', '{}');",
        )
        .unwrap();
        for stamp in [1000, 2000, 3000] {
            assert!(stream_candidates(&db, stamp).unwrap().is_empty());
        }
    }
}
