//! How each release stands with its match, which is decided here alone: for the
//! rows of `identification.list` and for the lists that are filtered by it. See
//! "Match state" in docs/internals/identification.md.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{IdentificationOutcome, MatchState};
use rusqlite::Connection;

use crate::Error;
use crate::identification_store::{DecisionOutcome, decision_about};
use crate::match_decisions::by_hand;
use crate::match_row::{is_refused, outcome_of};
use crate::resolver_task::rows;

/// The state of a release with this outcome. `is_looked_up` says whether the hub
/// would look it up by itself: lookups are on, and it has a file for each of its
/// tracks. Without a decision, that is what the hub is yet to do.
pub(crate) fn state(
    outcome: &IdentificationOutcome,
    is_looked_up: impl FnOnce() -> bool,
) -> MatchState {
    match outcome {
        IdentificationOutcome::Attached | IdentificationOutcome::Chosen => MatchState::Matched,
        IdentificationOutcome::Suggested | IdentificationOutcome::Tie => MatchState::Review,
        IdentificationOutcome::Pending if is_looked_up() => MatchState::Looking,
        IdentificationOutcome::Pending
        | IdentificationOutcome::Nothing
        | IdentificationOutcome::Unrecognized(_) => MatchState::Unmatched,
    }
}

/// The album tiles of which a release is in this state, each with that release: the
/// one that the tile shows by itself, or else the first by the order that it would
/// be chosen in. No basis of a decision is read for it, but where a listener refused
/// something of the release.
pub(crate) fn tiles_in(
    connection: &Connection,
    wanted: &MatchState,
    lookups: bool,
) -> Result<HashMap<i64, i64>, Error> {
    let by_hand = by_hand(connection)?;
    let whole = if lookups {
        whole(connection)?
    } else {
        HashSet::new()
    };
    let releases: Vec<(i64, i64, Option<String>)> = rows(
        connection,
        "SELECT r.id, r.tile_key, i.outcome
         FROM release r JOIN release_group g ON g.id = r.release_group_id
         LEFT JOIN release_identification i ON i.release_id = r.id
         WHERE r.tile_key IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
         ORDER BY r.listed DESC, (r.id IS g.display_release_id) DESC,
                  r.sort_year IS NULL, r.sort_year, r.id",
        |row| Ok((row.get("id")?, row.get("tile_key")?, row.get("outcome")?)),
    )?;
    let mut tiles = HashMap::new();
    for (release, tile, found) in releases {
        let on = by_hand.get(&release);
        let mut found = found.as_deref().and_then(DecisionOutcome::parse);
        if let Some(on) = on.filter(|on| found.is_some() && !on.refusals.is_empty()) {
            let decision = decision_about(connection, release)?;
            let decision = decision.filter(|(decision, _)| !is_refused(decision, on));
            found = decision.map(|(decision, _)| decision.outcome);
        }
        let is_chosen = on.is_some_and(|on| on.chosen.is_some());
        let outcome = outcome_of(found, is_chosen);
        if state(&outcome, || whole.contains(&release)) == *wanted {
            tiles.entry(tile).or_insert(release);
        }
    }
    Ok(tiles)
}

/// The releases that have files, and one that is there for each of their tracks:
/// those that [`Releases::evidence`](crate::identification::Releases::evidence)
/// gives anything for.
fn whole(connection: &Connection) -> Result<HashSet<i64>, Error> {
    let releases: Vec<i64> = rows(
        connection,
        "SELECT release_id FROM (
           SELECT coalesce(s.successor_id, ta.release_id) AS release_id,
                  max(si.missing_since_ms IS NULL) AS is_there
           FROM placement a
           JOIN source_item si ON si.id = a.source_item_id
           JOIN track ta ON ta.id = a.track_id
           LEFT JOIN entity_successor s ON s.entity_id = ta.release_id
           WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL
             AND ta.release_id IS NOT NULL
           GROUP BY ta.id)
         GROUP BY release_id HAVING min(is_there) = 1",
        |row| row.get("release_id"),
    )?;
    Ok(releases.into_iter().collect())
}
