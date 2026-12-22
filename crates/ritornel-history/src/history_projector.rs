//! The history projector: derives every play again from the observations,
//! off the writer, and commits only what differs from the plays stored,
//! keyed by play ID, a batch at a time. See "Incremental updates and
//! rebuilds" in docs/internals/history.md.
//!
//! One rebuild runs at a time in a process
//! ([`ritornel_store::LibraryStore::rebuilding_history`]). It first marks
//! `library_meta.history_rebuild_pending`, in a write that answers a command
//! carried out before from its receipt instead, so that a reader that
//! decides from plays refuses until it is cleared
//! ([`ritornel_store::HistorySnapshotToken`]). It reads, in one snapshot,
//! the newest observation, `history_input_revision` and the IDs of the plays
//! stored, and derives every play from what that snapshot holds. Each batch
//! then replaces, in a write of its own, the plays stored then whose IDs
//! fall in its range with the derived ones that differ, and links each of
//! them again, so that a link gone astray is mended too. A play stored
//! since, or one an observation stored since joined, is left to the last
//! write. The last write looks at the revision again:
//! when something besides new observations changed what plays derive from,
//! the rebuild begins again from a new snapshot, and the last attempt
//! derives every play inside that write instead. Otherwise it derives the
//! observations stored since the snapshot again, as their ingest did, so
//! that it ends where an incremental derive would. Either way it mends the
//! rows the History lists from, which no play's link would: their names,
//! and those none links to. Then it clears the mark. A rebuild cut off is
//! begun again when the server starts.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::Arc;

use ritornel_domain::history::PlayRule;
use rusqlite::types::Value;
use rusqlite::{Connection, ToSql};

use crate::history_heard::{Linker, mend};
use crate::history_store::{
    PLAY_COLUMNS, PlayRows, Rebuilt, around, derive_all, derive_every_play_conn, derived,
    derived_where, insert_play, link_play, play_rows_of, rederive_around_sync,
};
use crate::library_store::{HistoryProjection, Written};
use crate::{Error, InvalidationSet, WriteRequest};

/// How many plays, derived or stored, one write of a rebuild compares at
/// most.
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
    /// The IDs of the plays stored then.
    stored: BTreeSet<Vec<u8>>,
    /// Every play, by its ID.
    plays: BTreeMap<Vec<u8>, PlayRows>,
}

fn snapshot(connection: &Connection, rule: PlayRule) -> Result<Snapshot, Error> {
    let (revision, last_observation) = connection.query_row(
        "SELECT history_input_revision, (SELECT coalesce(max(id), 0) FROM history_observation)
         FROM library_meta WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let stored = connection
        .prepare("SELECT public_uuid FROM play_event")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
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

/// A play a write changed: its ID in hex, and its line of
/// [`derived_where`] before and after, `None` where there was no play.
type Change = (String, Option<String>, Option<String>);

/// The plays that differ between two sets of lines of [`derived_where`].
fn changes_between(before: Vec<String>, after: Vec<String>) -> Vec<Change> {
    let by_id = |lines: Vec<String>| -> BTreeMap<String, String> {
        lines
            .into_iter()
            .map(|line| (line.split('|').next().unwrap_or_default().to_owned(), line))
            .collect()
    };
    let (mut before, mut after) = (by_id(before), by_id(after));
    let ids: BTreeSet<String> = before.keys().chain(after.keys()).cloned().collect();
    ids.into_iter()
        .filter_map(|id| {
            let (was, now) = (before.remove(&id), after.remove(&id));
            (was != now).then_some((id, was, now))
        })
        .collect()
}

/// Each play a rebuild changed, by its ID in hex: how it was before the
/// rebuild first changed it, and how it is now.
type Changed = BTreeMap<String, (Option<String>, Option<String>)>;

fn note(changed: &mut Changed, changes: Vec<Change>) {
    for (id, was, now) in changes {
        changed.entry(id).or_insert((was, None)).1 = now;
    }
}

/// How many plays a rebuild left other than it found them.
fn count(changed: &Changed) -> i64 {
    changed.values().filter(|(was, now)| was != now).count() as i64
}

/// The stored plays whose IDs are above `after` and at most `upto`, each
/// unbounded when `None`, as a `WHERE` on `pe` that searches the index of
/// `public_uuid`, and its parameters.
pub(crate) fn range<'a>(
    after: Option<&'a [u8]>,
    upto: Option<&'a [u8]>,
) -> (&'static str, Vec<&'a [u8]>) {
    match (after, upto) {
        (None, None) => ("", vec![]),
        (Some(after), None) => ("WHERE pe.public_uuid > ?1", vec![after]),
        (None, Some(upto)) => ("WHERE pe.public_uuid <= ?1", vec![upto]),
        (Some(after), Some(upto)) => (
            "WHERE pe.public_uuid > ?1 AND pe.public_uuid <= ?2",
            vec![after, upto],
        ),
    }
}

/// Where each batch ends, of the IDs of the plays stored and derived: each
/// reaches from the last ID of the one before to its own last, and the last
/// batch to the end, so that every stored play falls in one, and none holds
/// more than [`BATCH`] plays stored or derived.
fn bounds(ids: BTreeSet<&Vec<u8>>) -> Vec<Option<Vec<u8>>> {
    let mut bounds: Vec<Option<Vec<u8>>> = ids
        .into_iter()
        .collect::<Vec<_>>()
        .chunks(BATCH)
        .map(|chunk| chunk.last().map(|id| id.to_vec()))
        .collect();
    match bounds.last_mut() {
        Some(last) => *last = None,
        None => bounds.push(None),
    }
    bounds
}

/// The plays that hold any of the observations in a JSON array.
const HOLDING: &str = "WHERE pe.id IN (
    SELECT play_event_id FROM play_event_observation
    WHERE observation_id IN (SELECT value FROM json_each(?1)))";

/// The plays that hold an observation stored after `last`.
const LIVE: &str = "WHERE pe.id IN (
    SELECT play_event_id FROM play_event_observation WHERE observation_id > ?1)";

/// Makes the stored plays whose IDs are above `after` and at most `upto`
/// the `derived` ones of that range, writing only the plays that differ and
/// linking every one again, and returns the plays it changed. A play stored
/// since the snapshot, neither `known` then nor derived, is left to the last
/// write, as is one holding an observation stored after `last`, the newest
/// then, and a derived play any of whose observations such a play holds.
fn commit_batch(
    connection: &Connection,
    rev: i64,
    after: Option<&[u8]>,
    upto: Option<&[u8]>,
    (known, last): (&BTreeSet<Vec<u8>>, i64),
    derived: &BTreeMap<Vec<u8>, PlayRows>,
) -> Result<Vec<Change>, Error> {
    let (mut live, mut held) = (BTreeSet::new(), BTreeSet::new());
    for row in connection
        .prepare_cached(&format!(
            "SELECT pe.public_uuid, o.observation_id FROM play_event pe
             JOIN play_event_observation o ON o.play_event_id = pe.id {LIVE}"
        ))?
        .query_map([last], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })?
    {
        let (id, observation) = row?;
        live.insert(id);
        held.insert(observation);
    }
    live.extend(
        derived
            .iter()
            .filter(|(_, rows)| rows.observations.iter().any(|(at, ..)| held.contains(at)))
            .map(|(id, _)| id.clone()),
    );
    let (clause, bounds) = range(after, upto);
    let params: Vec<&dyn ToSql> = bounds.iter().map(|bound| bound as &dyn ToSql).collect();
    let before = derived_where(connection, clause, &params)?;
    let stored: Vec<(i64, Vec<u8>)> = connection
        .prepare_cached(&format!(
            "SELECT pe.id, pe.public_uuid FROM play_event pe {clause}"
        ))?
        .query_map(params.as_slice(), |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut dropped = BTreeSet::new();
    let mut kept = BTreeMap::new();
    for (play, id) in stored {
        match derived.get(id.as_slice()) {
            _ if live.contains(&id) => {}
            Some(rows) if same(&stored_rows(connection, play)?, rows) => {
                kept.insert(id, play);
            }
            None if !known.contains(&id) => {}
            _ => {
                dropped.insert(play);
            }
        }
    }
    let mut heard = Linker::new(connection, rev);
    heard.unlink(&dropped.iter().chain(kept.values()).copied().collect())?;
    for play in &dropped {
        connection
            .prepare_cached("DELETE FROM play_event_observation WHERE play_event_id = ?1")?
            .execute([play])?;
        connection
            .prepare_cached("DELETE FROM play_event WHERE id = ?1")?
            .execute([play])?;
    }
    for (id, rows) in derived.iter().filter(|(id, _)| !live.contains(*id)) {
        match kept.get(id) {
            Some(&event) => link_play(rows, event, &mut heard)?,
            None => insert_play(connection, rev, rows, &mut heard)?,
        }
    }
    let _ = heard.finish()?;
    Ok(changes_between(
        before,
        derived_where(connection, clause, &params)?,
    ))
}

/// Finishes a rebuild from a snapshot at `(revision, last)`, the input
/// revision and newest observation then, in its last write, and returns how
/// many plays it changed, `changed` before. When something besides new
/// observations changed what plays derive from since, it derives every play
/// here if this is the `last_attempt`, and refuses as stale if not.
fn finish(
    projection: &HistoryProjection<'_>,
    (revision, last): (i64, i64),
    rule: PlayRule,
    mut changed: Changed,
    last_attempt: bool,
) -> Result<i64, Error> {
    let connection = projection.connection();
    let rev = projection.rev();
    let now: i64 = connection.query_row(
        "SELECT history_input_revision FROM library_meta WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    if now == revision {
        // What was stored since the snapshot, as its ingest did, and the
        // plays holding it, which the batches left.
        let since: BTreeSet<i64> = connection
            .prepare(
                "SELECT id FROM history_observation
                 WHERE id > ?1 AND kind <> 'adjustment'",
            )?
            .query_map([last], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        // Compared over every play the derive drops or makes, which may
        // hold none of them, such as one a continuation forked off.
        if !since.is_empty() {
            let around = around(connection, &since)?;
            let held = serde_json::to_string(&around)?;
            let was = derived_where(connection, HOLDING, &[&held])?;
            let _ = rederive_around_sync(connection, rev, &around, rule, false)?;
            let now = derived_where(connection, HOLDING, &[&held])?;
            note(&mut changed, changes_between(was, now));
        }
    } else if last_attempt {
        let was = derived(connection)?;
        derive_every_play_conn(connection, rev, rule, false)?;
        note(&mut changed, changes_between(was, derived(connection)?));
    } else {
        return Err(Error::PlanStale);
    }
    // A row the History lists that no play's link mends.
    mend(connection, rev)?;
    // Totals put right can mend a love or a rating as well as plays.
    projection.touch(crate::totals::sync_all(connection, rev)?);
    Ok(count(&changed))
}

/// Where in an attempt a rebuild runs a test's `between`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Phase {
    /// After its snapshot, before its batches.
    AfterSnapshot,
    /// After its batches, before its last write.
    AfterBatches,
}

impl crate::History<'_> {
    /// Derives every play again by `rule`, in batches, and finishes in a
    /// write made for `request`, whose result `receipt` makes. A command
    /// carried out before is answered from its receipt. `between` runs at
    /// each [`Phase`] of each attempt: a test changes there what plays derive
    /// from.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn project_history(
        &self,
        request: WriteRequest,
        rule: PlayRule,
        receipt: impl Fn(Rebuilt) -> String + Send + Sync + 'static,
        between: impl Fn(&Self, usize, Phase) -> Result<(), Error>,
    ) -> Result<String, Error> {
        self.project_history_with_progress(request, rule, receipt, between, |_, _| {})
    }

    /// As [`project_history`](Self::project_history), calling `on_progress(done,
    /// total)` once the snapshot total is known and after each committed batch.
    pub(crate) fn project_history_with_progress(
        &self,
        request: WriteRequest,
        rule: PlayRule,
        receipt: impl Fn(Rebuilt) -> String + Send + Sync + 'static,
        between: impl Fn(&Self, usize, Phase) -> Result<(), Error>,
        mut on_progress: impl FnMut(u64, u64),
    ) -> Result<String, Error> {
        let _rebuilding = self.rebuilding_history()?;
        let command = request.command;
        let quiet = WriteRequest {
            command: None,
            ..request
        };
        let marked = self.start_history_rebuild(quiet, command);
        if let (Err(Error::Unchanged), Some(command)) = (&marked, &command) {
            let written = self
                .replay(command)?
                .ok_or(Error::Corrupt("a rebuild's receipt that went"))?;
            return Ok(written.result_json);
        }
        marked?;
        let receipt = Arc::new(receipt);
        let mut before = None;
        let mut changed = Changed::new();
        // Progress is attempt-scoped: if a concurrent write causes `PlanStale`
        // to retry, the new attempt starts from `(0, total)` for its snapshot.
        for attempt in 1..=ATTEMPTS {
            let snapshot = self.read_snapshot(move |connection| snapshot(connection, rule))?;
            between(self, attempt, Phase::AfterSnapshot)?;
            before = before.or(Some(snapshot.stored.len() as i64));
            let (revision, last) = (snapshot.revision, snapshot.last_observation);
            let ids: BTreeSet<&Vec<u8>> = snapshot
                .stored
                .iter()
                .chain(snapshot.plays.keys())
                .collect();
            let total = ids.len() as u64;
            if total > 0 {
                on_progress(0, total);
            }
            let bounds = bounds(ids);
            let mut plays = snapshot.plays;
            let mut after: Option<Vec<u8>> = None;
            for (batch_idx, upto) in bounds.into_iter().enumerate() {
                let rest = match &upto {
                    Some(upto) => {
                        let mut rest = plays.split_off(upto);
                        if let Some((id, rows)) = rest.remove_entry(upto) {
                            plays.insert(id, rows);
                        }
                        rest
                    }
                    None => BTreeMap::new(),
                };
                let batch = std::mem::replace(&mut plays, rest);
                let known: BTreeSet<Vec<u8>> = snapshot
                    .stored
                    .range::<Vec<u8>, _>((
                        after.as_ref().map_or(Bound::Unbounded, Bound::Excluded),
                        upto.as_ref().map_or(Bound::Unbounded, Bound::Included),
                    ))
                    .cloned()
                    .collect();
                let (from, to) = (after.clone(), upto.clone());
                // A batch that changes nothing is rolled back, and takes no
                // revision.
                let written = self.commit_history_projection(
                    quiet,
                    false,
                    InvalidationSet::NONE,
                    move |projection| {
                        let changes = commit_batch(
                            projection.connection(),
                            projection.rev(),
                            from.as_deref(),
                            to.as_deref(),
                            (&known, last),
                            &batch,
                        )?;
                        if changes.is_empty() {
                            return Err(Error::Unchanged);
                        }
                        Ok(serde_json::to_string(&changes)?)
                    },
                );
                match written {
                    Ok(written) => note(&mut changed, serde_json::from_str(&written.result_json)?),
                    Err(Error::Unchanged) => {}
                    Err(error) => return Err(error),
                }
                after = upto;
                if total > 0 {
                    let done = ((batch_idx + 1) * BATCH).min(total as usize) as u64;
                    on_progress(done, total);
                }
            }
            between(self, attempt, Phase::AfterBatches)?;
            let (so_far, last_attempt) = (changed.clone(), attempt == ATTEMPTS);
            let receipt = Arc::clone(&receipt);
            let finished = self.commit_history_projection(
                request,
                true,
                InvalidationSet::STATS,
                move |projection| {
                    let changed = finish(projection, (revision, last), rule, so_far, last_attempt)?;
                    let after: i64 = projection.connection().query_row(
                        "SELECT count(*) FROM play_event",
                        [],
                        |row| row.get(0),
                    )?;
                    Ok(receipt(Rebuilt {
                        before: before.unwrap_or_default(),
                        after,
                        changed,
                        revision: Some(projection.rev()),
                    }))
                },
            );
            match finished {
                Err(Error::PlanStale) => continue,
                // Another command took the key since the mark, so the last
                // write never ran: finish in one of its own, and answer as
                // the key does.
                Err(Error::CommandMismatch { .. }) | Ok(Written { replayed: true, .. }) => {
                    self.commit_history_projection(
                        quiet,
                        true,
                        InvalidationSet::STATS,
                        move |projection| {
                            finish(projection, (revision, last), rule, Changed::new(), true)?;
                            Ok(String::new())
                        },
                    )?;
                    return Ok(finished?.result_json);
                }
                finished => return Ok(finished?.result_json),
            }
        }
        Err(Error::Corrupt("a rebuild that never finished"))
    }
}

#[cfg(test)]
mod tests;
