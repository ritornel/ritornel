//! The history projector: derives every play again from the observations,
//! off the writer, and commits only what differs from the plays stored,
//! keyed by play ID, a batch at a time. See "Incremental updates and
//! rebuilds" in docs/internals/history.md.
//!
//! A rebuild first marks `library_meta.history_rebuild_pending`, so that a
//! reader that decides from plays refuses until it is cleared
//! ([`ritornel_store::HistorySnapshotToken`]). It reads, in one snapshot,
//! the newest observation and `history_input_revision`, and derives every
//! play from what that snapshot holds. Each batch then replaces, in a write
//! of its own, the stored plays whose IDs fall in its range with the
//! derived ones that differ. The last write looks at the revision again:
//! when something besides new observations changed what plays derive from,
//! the rebuild begins again from a new snapshot, and the last attempt
//! derives every play inside that write instead. Otherwise it derives the
//! observations stored since the snapshot again, as their ingest did, and
//! clears the mark, so that it ends where an incremental derive would. A
//! rebuild cut off is begun again when the server starts.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use ritornel_domain::history::PlayRule;
use rusqlite::Connection;
use rusqlite::types::Value;

use crate::history_heard::Linker;
use crate::history_store::{
    PLAY_COLUMNS, PlayRows, Rebuilt, count_changed, derive_all, derive_every_play_by, derived,
    insert_play, play_rows_of, rederive_new,
};
use crate::library_store::Write;
use crate::{Error, WriteRequest};

/// How many plays one write of a rebuild compares.
pub(crate) const BATCH: usize = 500;

/// How many times a rebuild derives every play off the writer before it
/// does so in its last write.
const ATTEMPTS: usize = 3;

/// What a rebuild derived from one snapshot.
struct Snapshot {
    /// `history_input_revision` then.
    revision: i64,
    /// The newest observation then.
    last_observation: i64,
    /// The plays stored then.
    stored: i64,
    /// Every play, by its ID.
    plays: BTreeMap<Vec<u8>, PlayRows>,
}

fn snapshot(connection: &Connection, rule: PlayRule) -> Result<Snapshot, Error> {
    let (revision, last_observation, stored) = connection.query_row(
        "SELECT history_input_revision,
                (SELECT coalesce(max(id), 0) FROM history_observation),
                (SELECT count(*) FROM play_event)
         FROM library_meta WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let mut plays = BTreeMap::new();
    for play in derive_all(connection, rule)? {
        if play.observations.is_empty() {
            continue;
        }
        let rows = play_rows_of(connection, &play)?;
        plays.insert(rows.id().unwrap_or_default().to_vec(), rows);
    }
    Ok(Snapshot {
        revision,
        last_observation,
        stored,
        plays,
    })
}

/// The rows a stored play is written as, by its row.
fn stored_rows(connection: &Connection, play: i64) -> Result<PlayRows, Error> {
    let columns = PLAY_COLUMNS.split(',').count();
    let values = connection
        .prepare_cached(&format!(
            "SELECT {PLAY_COLUMNS} FROM play_event WHERE id = ?1"
        ))?
        .query_row([play], |row| {
            (0..columns).map(|at| row.get::<_, Value>(at)).collect()
        })?;
    let observations = connection
        .prepare_cached(
            "SELECT observation_id, role, joined_by FROM play_event_observation
             WHERE play_event_id = ?1",
        )?
        .query_map([play], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<Result<_, _>>()?;
    Ok(PlayRows {
        values,
        observations,
    })
}

/// Whether two plays' rows are the same play, whatever order their
/// observations are listed in.
fn same(stored: &PlayRows, derived: &PlayRows) -> bool {
    let sorted = |rows: &PlayRows| -> BTreeSet<(i64, String, Option<String>)> {
        rows.observations.iter().cloned().collect()
    };
    stored.values == derived.values && sorted(stored) == sorted(derived)
}

/// Makes the stored plays whose IDs are above `after` and at most `upto`
/// the `derived` ones of that range, writing only those that differ, and
/// returns the IDs it changed.
fn commit_batch(
    write: &Write<'_>,
    after: Option<&[u8]>,
    upto: Option<&[u8]>,
    derived: &BTreeMap<Vec<u8>, PlayRows>,
) -> Result<BTreeSet<Vec<u8>>, Error> {
    let connection = write.connection();
    let stored: Vec<(i64, Vec<u8>)> = connection
        .prepare_cached(
            "SELECT id, public_id FROM play_event
             WHERE (?1 IS NULL OR public_id > ?1) AND (?2 IS NULL OR public_id <= ?2)",
        )?
        .query_map((after, upto), |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut changed = BTreeSet::new();
    let mut dropped = BTreeSet::new();
    let mut kept = BTreeSet::new();
    for (play, id) in stored {
        match derived.get(id.as_slice()) {
            Some(rows) if same(&stored_rows(connection, play)?, rows) => {
                kept.insert(id);
            }
            _ => {
                dropped.insert(play);
                changed.insert(id);
            }
        }
    }
    let mut heard = Linker::new(connection, write.rev());
    heard.unlink(&dropped)?;
    for play in &dropped {
        connection
            .prepare_cached("DELETE FROM play_event_observation WHERE play_event_id = ?1")?
            .execute([play])?;
        connection
            .prepare_cached("DELETE FROM play_event WHERE id = ?1")?
            .execute([play])?;
    }
    for (id, rows) in derived {
        if !kept.contains(id) {
            insert_play(write, rows, &mut heard)?;
            changed.insert(id.clone());
        }
    }
    heard.finish()?;
    Ok(changed)
}

/// Marks or clears that a rebuild is under way.
fn mark(write: &Write<'_>, pending: bool) -> Result<(), Error> {
    write.connection().execute(
        "UPDATE library_meta SET history_rebuild_pending = ?1 WHERE id = 1",
        [pending],
    )?;
    Ok(())
}

impl crate::History<'_> {
    /// Derives every play again by `rule`, in batches, and finishes in a
    /// write made for `request`, whose result `receipt` makes. A command
    /// carried out before is answered from its receipt.
    pub(crate) fn project_history(
        &self,
        request: WriteRequest,
        rule: PlayRule,
        receipt: impl Fn(Rebuilt) -> String + Send + Sync + 'static,
    ) -> Result<String, Error> {
        if let Some(command) = &request.command
            && let Some(written) = self.replay(command)?
        {
            return Ok(written.result_json);
        }
        let quiet = WriteRequest {
            command: None,
            ..request
        };
        self.write(quiet, |write| {
            write.mark_non_catalog();
            mark(write, true)?;
            Ok(String::new())
        })?;
        let receipt = Arc::new(receipt);
        let mut before = None;
        let mut changed = BTreeSet::new();
        for attempt in 1..=ATTEMPTS {
            let snapshot = self.read_snapshot(move |connection| snapshot(connection, rule))?;
            before = before.or(Some(snapshot.stored));
            // Each batch reaches from the last ID of the one before to its
            // own last, and the last batch to the end, so that every stored
            // play falls in one.
            let mut bounds: Vec<Option<Vec<u8>>> = snapshot
                .plays
                .keys()
                .collect::<Vec<_>>()
                .chunks(BATCH)
                .map(|chunk| chunk.last().map(|id| id.to_vec()))
                .collect();
            match bounds.last_mut() {
                Some(last) => *last = None,
                None => bounds.push(None),
            }
            let mut after: Option<Vec<u8>> = None;
            for upto in bounds {
                let range = (
                    after.clone().map_or(Bound::Unbounded, Bound::Excluded),
                    upto.clone().map_or(Bound::Unbounded, Bound::Included),
                );
                let derived: BTreeMap<Vec<u8>, PlayRows> = snapshot
                    .plays
                    .range(range)
                    .map(|(id, rows)| (id.clone(), rows.clone()))
                    .collect();
                let (from, to) = (after.clone(), upto.clone());
                // A batch that changes nothing is rolled back, and takes no
                // revision.
                let written = self.write(quiet, move |write| {
                    write.mark_non_catalog();
                    let changed = commit_batch(write, from.as_deref(), to.as_deref(), &derived)?;
                    if changed.is_empty() {
                        return Err(Error::Unchanged);
                    }
                    Ok(serde_json::to_string(&changed)?)
                });
                match written {
                    Ok(written) => {
                        changed.extend(serde_json::from_str::<Vec<Vec<u8>>>(&written.result_json)?)
                    }
                    Err(Error::Unchanged) => {}
                    Err(error) => return Err(error),
                }
                after = upto;
            }
            let (revision, last) = (snapshot.revision, snapshot.last_observation);
            let (receipt, changed_so_far) = (Arc::clone(&receipt), changed.len() as i64);
            let finished = self.write(request, move |write| {
                write.mark_non_catalog();
                let connection = write.connection();
                let now: i64 = connection.query_row(
                    "SELECT history_input_revision FROM library_meta WHERE id = 1",
                    [],
                    |row| row.get(0),
                )?;
                if now != revision && attempt < ATTEMPTS {
                    return Err(Error::PlanStale);
                }
                let mut changed = changed_so_far;
                if now == revision {
                    // What was stored since the snapshot, as its ingest did.
                    let since: BTreeSet<i64> = connection
                        .prepare(
                            "SELECT id FROM history_observation
                             WHERE id > ?1 AND kind <> 'correction'",
                        )?
                        .query_map([last], |row| row.get(0))?
                        .collect::<Result<_, _>>()?;
                    rederive_new(write, &since, rule)?;
                } else {
                    let before = derived(connection)?;
                    derive_every_play_by(write, rule)?;
                    changed += count_changed(&before, &derived(connection)?);
                }
                mark(write, false)?;
                let after: i64 =
                    connection
                        .query_row("SELECT count(*) FROM play_event", [], |row| row.get(0))?;
                Ok(receipt(Rebuilt {
                    before: before.unwrap_or_default(),
                    after,
                    changed,
                    revision: Some(write.rev()),
                }))
            });
            match finished {
                Err(Error::PlanStale) => continue,
                finished => return Ok(finished?.result_json),
            }
        }
        Err(Error::Corrupt("a rebuild that never finished"))
    }
}
