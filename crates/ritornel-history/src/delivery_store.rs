//! Scrobbling, as the library records it: which plays are eligible to be
//! sent to an account, the row that records each before it is sent, and
//! what became of it. See "Last.fm" in docs/internals/history.md.
//!
//! A delivery is durable and names the play's primary observation, a
//! listen or a line of a player's log, never the derived play. It is written as `pending`, becomes
//! `sending` in its own transaction before the request leaves, and ends as
//! what the service answered: `accepted` or `ignored`, which are final and
//! kept apart, or `refused`. One that may have been sent and got no answer
//! is `unknown`, and is sent again only once an import has shown that the
//! service does not have it ([`crate::History::recheck_unknown_deliveries`]).
//! One whose play is no longer eligible when its turn comes is `withdrawn`,
//! with why, and is never sent. Each import can account for one delivery:
//! a withdrawal before sending, or an echo when it comes back. The row
//! keeps that import's ID independently of how the listens form plays.
//!
//! Eligible to scrobble: counted, dated, a trusted clock, `observed`, not
//! excluded, with no observation from that same account, and recent enough
//! for the service to take it. A listen's clock is trusted when it is dated
//! by its age. A line's is when its time is within what the hub knows, the
//! player's clock did not disagree at the read that brought it in (either no
//! clock was exposed or it agreed), and the player's own scrobbling is on.
//! The rule is its own, pinned to the service's, and equals play rule 1 today
//! because a play counts by that rule.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};

use ritornel_domain::history::{
    ClockBasis, DeviceClockCheck, DeviceReadClock, EvidenceClass, LogClock, PlayRule,
    ScrobbleClockScope, ScrobbleEligibilityInput, ScrobbleIneligibleReason, TimeZonePeriod,
    device_read_clock_check, scrobble_eligibility,
};
use ritornel_domain::key::{ListenerKey, ObservationKey};
use ritornel_domain::scrobble::{corrected_track, same_track};
use ritornel_source::Span;

use crate::history_store::{record_of, rederive_delivery, rederive_delivery_by, trusted_start};
use crate::{Error, Id, WriteRequest};
use ritornel_store::HistorySnapshotToken;
use ritornel_store::history_record::ScrobbleRecord;

/// What a write that records or settles deliveries is called.
pub const DELIVERY_METHOD: &str = "history.deliver";

/// The version of the eligibility rule.
pub const ELIGIBILITY_VERSION: i64 = 2;

/// The oldest a play may be and still be sent. Last.fm ignores a scrobble
/// dated more than about two weeks back and documents no number, so a day
/// is kept in hand.
pub const SEND_WITHIN_MS: i64 = 13 * 24 * 60 * 60 * 1000;

/// How long after a delivery ended `unknown` an import must begin for it to
/// show that the service does not have it: a scrobble the service took
/// without answering may take a while to be listed.
pub const RECHECK_AFTER_MS: i64 = 60 * 60 * 1000;

/// The longest a delivery settled [`Settled::Later`] waits to be sent again:
/// the wait after the service's daily limit, the longest of the sender's.
/// A due time further than this from now was written while the clock ran
/// ahead, and is due.
pub const LONGEST_RETRY_MS: i64 = 60 * 60 * 1000;

/// One delivery whose turn has come, as it is to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    /// The delivery's row.
    pub delivery: i64,
    /// The artist.
    pub artist: String,
    /// The title.
    pub title: String,
    /// The album.
    pub album: Option<String>,
    /// The album's artist, where it is not the track's.
    pub album_artist: Option<String>,
    /// The track's place on the album.
    pub track_number: Option<i64>,
    /// The track's length.
    pub duration_ms: Option<i64>,
    /// When the play started, in seconds.
    pub timestamp_s: i64,
}

/// What became of one delivery that was sent, or was to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// The service recorded it, under these names.
    Accepted {
        /// The artist as the service took it.
        artist: String,
        /// The title as the service took it.
        title: String,
    },
    /// The service did not record it, for this reason.
    Ignored {
        /// The service's code.
        code: i64,
        /// What it said.
        message: String,
    },
    /// Nothing was recorded; it is sent again from `at_ms`.
    Later {
        /// Why.
        detail: String,
        /// When it is next due, at most [`LONGEST_RETRY_MS`] from now.
        at_ms: i64,
    },
    /// The service refused it, and would again.
    Refused(String),
    /// It may have been recorded, and nothing says. It is sent again only
    /// once an import has shown that it was not.
    Unknown(String),
}

/// What a settled delivery's row is set to: its state, the names the
/// service took, its code, its detail and when it is next due.
type Columns<'a> = (
    &'a str,
    Option<(&'a str, &'a str)>,
    Option<i64>,
    Option<&'a str>,
    Option<i64>,
);

fn endpoint_of(connection: &Connection, account: Id) -> Result<(i64, i64), Error> {
    connection
        .query_row(
            "SELECT endpoint_id, listener_id FROM service_account WHERE public_uuid = ?1",
            [account.as_bytes()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("no such service account"))
}

test_helper! {
    /// Why a play is not sent when the account has it from another player.
    const ALREADY_SCROBBLED: &str = "the account already has this play from another player";
}

const NOT_PRIMARY: &str = "this listen is no longer the start of the play";

/// Shared by dispatch, planning and late reconciliation. Even without
/// a unique legacy pairing, an established withdrawal covers its play.
const COVERS_PLAY: &str = "(other.state NOT IN ('pending', 'withdrawn')
    OR other.scrobble_observation_id IS NOT NULL
    OR (other.state = 'withdrawn' AND other.detail = :already_scrobbled))";

test_helper! {
    /// What an `unknown` delivery waiting to be sent again says. It stays
    /// `unknown`, so that its echo still joins its play should one come back
    /// first, and is told from the others by this alone.
    const SEND_AGAIN: &str = "an import found that the service does not have it";
}

/// What an `unknown` delivery recorded as accepted says: the import of its
/// echo was the answer.
const ECHO_IMPORTED: &str = "an import brought it back from the service";

/// The observation whose delivery can claim a match and the snapshot
/// that justifies it. A resumption can have been queued under older names.
#[derive(Clone)]
struct Start {
    observation: i64,
    second: i64,
    artist: String,
    title: String,
}

impl Start {
    fn saved(observation: i64, snapshot: &Snapshot) -> Self {
        Self {
            observation,
            second: snapshot.timestamp_s,
            artist: snapshot.artist.clone(),
            title: snapshot.title.clone(),
        }
    }

    fn of(play: &UnplannedListen) -> Self {
        Self {
            observation: play.observation,
            second: play.at_ms.div_euclid(1000),
            artist: play.artist.clone(),
            title: play.title.clone(),
        }
    }
}

/// Exact names match in the start's whole second and either adjacent second.
fn exact_window_ms(second: i64) -> (i64, i64) {
    let at = second.saturating_mul(1000);
    (at.saturating_sub(1000), at.saturating_add(1999))
}

/// A withdrawal can now name a different start than its own listen's.
/// Keep both the saved snapshots and the trusted starts of the whole chain,
/// including a late primary that never needed a delivery.
fn alternative_starts(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    current: &Start,
) -> Result<Vec<Start>, Error> {
    let mut continuations = connection.prepare_cached(&format!(
        "SELECT x.observation_id, d.sent_at_s, d.artist, d.title, x.joined_by IS 'chain' AS resumed,
                CASE WHEN x.role = 'primary' AND pe.clock_basis = 'hub_age'
                     THEN pe.event_at_ms END AS primary_ms,
                coalesce(ta.display_title, r.display_title) AS current_title,
                ac.display_text AS current_artist
         FROM play_event_observation head
         JOIN play_event_observation x ON x.play_event_id = head.play_event_id
         JOIN play_event pe ON pe.id = x.play_event_id
         LEFT JOIN recording r ON r.id = pe.recording_id
         LEFT JOIN track ta ON ta.id = pe.track_id
         {NAME_JOINS}
         LEFT JOIN history_delivery d
           ON d.observation_id = x.observation_id AND d.endpoint_id = ?2
         WHERE head.observation_id = ?1
           AND (d.id IS NOT NULL OR x.joined_by = 'chain'
                OR (x.role = 'primary' AND x.observation_id <> ?1))
         ORDER BY x.role <> 'primary', d.id IS NULL, d.id, x.observation_id"
    ))?;
    let mut rows = continuations.query((current.observation, endpoint))?;
    let mut starts = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |second, artist, title| {
        if (second, &artist, &title) != (current.second, &current.artist, &current.title)
            && seen.insert((second, artist.clone(), title.clone()))
        {
            starts.push(Start {
                observation: current.observation,
                second,
                artist,
                title,
            });
        }
    };
    while let Some(row) = rows.next()? {
        if let Some(second) = row.get("sent_at_s")? {
            add(second, row.get("artist")?, row.get("title")?);
        }
        let trusted = if row.get("resumed")? {
            trusted_start(connection, whole, row.get("observation_id")?)?
        } else {
            row.get::<_, Option<i64>>("primary_ms")?
                .map(|ms| ms.div_euclid(1000))
        };
        if let (Some(second), Some(title), Some(artist)) = (
            trusted,
            row.get("current_title")?,
            row.get("current_artist")?,
        ) {
            add(second, artist, title);
        }
    }
    Ok(starts)
}

#[derive(Default)]
struct Withdrawals {
    new: BTreeMap<i64, (i64, Start)>,
    moved: Vec<(i64, i64, Option<Start>)>,
}

/// One candidate per play, even if several of its listens were queued.
/// The current primary has first choice of its own import. It can also
/// claim a saved resumption's import or one at a trusted continuation
/// start. When resumptions drain before their primary, the first can
/// claim a sibling's match. A direct match is left for the primary.
fn withdrawals(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    new: &[UnplannedListen],
    queue: &[Checked],
) -> Result<Withdrawals, Error> {
    // A play represented only by resumptions may claim through one of
    // those due rows. A primary being planned or checked takes their place.
    let mut plays = BTreeMap::new();
    for row in queue {
        if let PendingCheck::Resumption(replacement) = &row.check {
            plays
                .entry(replacement.observation)
                .or_insert_with(|| (replacement.clone(), row.observation, None));
        }
    }
    let pending = queue.iter().filter_map(|row| {
        let PendingCheck::Send(snapshot) = &row.check else {
            return None;
        };
        (!row.again).then(|| Start::saved(row.observation, snapshot))
    });
    for start in new.iter().map(Start::of).chain(pending) {
        let primary = start.observation;
        plays.insert(primary, (start, primary, None));
    }

    match_withdrawals(connection, whole, endpoint, plays, &BTreeMap::new())
}

fn match_withdrawals(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    plays: BTreeMap<i64, (Start, i64, Option<i64>)>,
    corrections: &ReconcileMatches<'_>,
) -> Result<Withdrawals, Error> {
    // Start from this batch and follow only claims it can reach. A prior
    // withdrawal has first choice of its own import. It can move to a
    // different one only if that lets another play match as well.
    let mut pending: VecDeque<_> = plays
        .into_values()
        .map(|(start, claimant, preferred)| (start, claimant, preferred, None))
        .collect();
    let mut seen = BTreeSet::new();
    let mut imports = connection.prepare_cached(&format!(
        "SELECT o.id, o.record, d.id AS owner, d.observation_id, d.sent_at_s, d.artist, d.title
         {IMPORTS} AND (d.id IS NULL OR d.state = 'withdrawn') ORDER BY o.played_at_ms, o.id"
    ))?;
    let mut excluded = None;
    let mut candidates = Vec::new();
    while let Some((current, claimant, preferred, prior)) = pending.pop_front() {
        let mut choices = Vec::new();
        if let Some(id) = preferred {
            choices.push((id, current.clone()));
        }
        let mut offer = |start: &Start| -> Result<bool, Error> {
            let (from, to) = exact_window_ms(start.second);
            let mut rows = imports.query((endpoint, from, to))?;
            let before = choices.len();
            while let Some(row) = rows.next()? {
                let id = row.get("id")?;
                if preferred == Some(id) {
                    continue;
                }
                let exclusions = match &excluded {
                    Some(set) => set,
                    None => excluded.insert(excluded_imports(connection)?),
                };
                if exclusions.contains(&ObservationKey::from_raw(id)) {
                    continue;
                }
                let theirs: ScrobbleRecord = record_of(row, 1)?;
                if same_track(&start.artist, &start.title, &theirs.artist, &theirs.title) {
                    if let Some(owner) = row.get::<_, Option<i64>>("owner")?
                        && seen.insert(owner)
                    {
                        let observation = row.get("observation_id")?;
                        let previous = Start {
                            observation,
                            second: row.get("sent_at_s")?,
                            artist: row.get("artist")?,
                            title: row.get("title")?,
                        };
                        pending.push_back((previous, observation, Some(id), Some(owner)));
                    }
                    choices.push((id, start.clone()));
                }
            }
            Ok(choices.len() > before)
        };
        let direct = offer(&current)?;
        for mut other in alternative_starts(connection, whole, endpoint, &current)? {
            other.observation = claimant;
            offer(&other)?;
        }
        if !choices.is_empty() {
            // A shared exact import goes first to a play with no correction.
            let fallback = corrections.contains_key(&current.observation);
            let priority = (prior.is_none(), fallback, preferred.is_none(), !direct);
            // Only a persisted withdrawal has an owner to update on a move.
            let owner = prior.zip(preferred);
            candidates.push((priority, (current.observation, owner), choices));
        }
    }
    candidates.sort_by_key(|(priority, ..)| *priority);
    let (plays, edges): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .map(|(_, primary, choices)| (primary, choices))
        .unzip();
    let mut claims = Withdrawals::default();
    for (index, (import, start)) in maximum_matching(&edges) {
        match plays.get(index) {
            Some((_, Some((delivery, old)))) if *old != import => {
                claims.moved.push((*delivery, import, Some(start)));
            }
            Some((primary, None)) => {
                claims.new.insert(*primary, (import, start));
            }
            _ => {}
        }
    }
    Ok(claims)
}

/// An import can be displayed on an excluded listen without itself being
/// excluded. Read the active adjustments on the import to tell them apart.
fn excluded_imports(connection: &Connection) -> Result<BTreeSet<ObservationKey>, Error> {
    Ok(ritornel_domain::history::excluded(
        &crate::history_store::corrections(connection)?,
    ))
}

const IMPORTS: &str = "FROM history_observation o
    LEFT JOIN history_delivery d ON d.scrobble_observation_id = o.id
    WHERE o.kind = 'scrobble_import' AND o.endpoint_id = ?1
      AND o.played_at_ms BETWEEN ?2 AND ?3
      AND NOT EXISTS (
        SELECT 1 FROM play_event_observation x
        WHERE x.observation_id = o.id AND x.joined_by = 'pin'
      )";

/// Only new evidence can start a match. An answer can identify an import
/// received while sending, or free the import of a request that failed.
pub(crate) enum EchoChange {
    Imported,
    Restored { since: i64 },
    Accepted(i64),
    Released(i64),
}

struct Echo {
    delivery: i64,
    prior: Option<i64>,
    choices: Vec<i64>,
}

pub(crate) fn claim_echoes(
    write: &crate::library_store::Write<'_>,
    endpoint: i64,
    second: i64,
    change: EchoChange,
) -> Result<(), Error> {
    let echoes = echo_choices(write, endpoint, second, change)?;
    match_exact(write.connection(), echoes, &[], &mut ImportsBySecond::new())?;
    Ok(())
}

/// Prefer the spelling the service accepted. Only an unclaimed echo
/// under that spelling can replace a direct acceptance's current match.
fn echo_choices(
    write: &crate::library_store::Write<'_>,
    endpoint: i64,
    second: i64,
    change: EchoChange,
) -> Result<Vec<Echo>, Error> {
    struct Send {
        id: i64,
        sent: i64,
        artist: String,
        title: String,
        accepted_artist: Option<String>,
        accepted_title: Option<String>,
        claim: Option<i64>,
    }
    let connection = write.connection();
    let mut sent = connection.prepare_cached(
        "SELECT id, send_revision, artist, title, accepted_artist, accepted_title,
                scrobble_observation_id
         FROM history_delivery
         WHERE endpoint_id = ?1 AND sent_at_s = ?2
           AND send_revision IS NOT NULL
           AND ((state = 'accepted' AND detail IS NULL)
                OR (state IN ('sending', 'unknown') AND scrobble_observation_id IS NULL))
         ORDER BY scrobble_observation_id IS NULL, state = 'unknown', observation_id",
    )?;
    let sends = sent
        .query_map((endpoint, second), |row| {
            Ok(Send {
                id: row.get("id")?,
                sent: row.get("send_revision")?,
                artist: row.get("artist")?,
                title: row.get("title")?,
                accepted_artist: row.get("accepted_artist")?,
                accepted_title: row.get("accepted_title")?,
                claim: row.get("scrobble_observation_id")?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if sends.is_empty() {
        return Ok(Vec::new());
    }

    let mut imports = connection.prepare_cached(
        "SELECT o.id, o.ingested_at_revision, o.record, d.id IS NOT NULL AS claimed
         FROM history_observation o
         LEFT JOIN history_delivery d ON d.scrobble_observation_id = o.id
         WHERE o.kind = 'scrobble_import' AND o.endpoint_id = ?1 AND o.played_at_ms = ?2
           AND (d.id IS NULL OR (d.state = 'accepted' AND d.detail IS NULL AND d.sent_at_s = ?3))
         ORDER BY o.id",
    )?;
    let mut rows = imports.query((endpoint, second.saturating_mul(1000), second))?;
    let mut edges = vec![Vec::new(); sends.len()];
    let mut excluded = None;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get("id")?;
        let rev: i64 = row.get("ingested_at_revision")?;
        let claimed: bool = row.get("claimed")?;
        let record: ScrobbleRecord = record_of(row, 2)?;
        if rev != write.rev() && excluded.is_none() {
            excluded = Some(excluded_imports(connection)?);
        }
        let active = !excluded
            .as_ref()
            .is_some_and(|set| set.contains(&ObservationKey::from_raw(id)));
        for (send, choices) in sends.iter().zip(&mut edges) {
            let own = send.claim == Some(id);
            let eligible = claimed
                || match change {
                    EchoChange::Accepted(delivery) => send.id == delivery,
                    EchoChange::Imported => rev == write.rev(),
                    EchoChange::Restored { since } => rev > since,
                    EchoChange::Released(freed) => id == freed,
                };
            if !own && (!active || send.sent >= rev || !eligible) {
                continue;
            }
            let matches = |artist: &str, title: &str| {
                same_track(&record.artist, &record.title, artist, title)
            };
            let accepted = send
                .accepted_artist
                .as_deref()
                .zip(send.accepted_title.as_deref())
                .is_some_and(|(artist, title)| matches(artist, title));
            if send.claim.is_some() && !own && (claimed || !accepted) {
                continue;
            }
            if own || accepted || matches(&send.artist, &send.title) {
                choices.push((id, (!accepted, !own)));
            }
        }
    }
    Ok(sends
        .into_iter()
        .zip(edges)
        .map(|(send, mut choices)| {
            choices.sort_by_key(|(_, priority)| *priority);
            Echo {
                delivery: send.id,
                prior: send.claim,
                choices: choices.into_iter().map(|(id, _)| id).collect(),
            }
        })
        .collect())
}

/// Free moved claims before assigning their replacements in the same
/// transaction. Matching evidence is not a new delivery decision. In
/// particular, the revision of an acceptance still predates later refusals.
fn assign_imports(
    connection: &Connection,
    changes: Vec<(i64, i64, Option<Start>)>,
) -> Result<(), Error> {
    for (delivery, ..) in &changes {
        connection
            .prepare_cached(
                "UPDATE history_delivery SET scrobble_observation_id = NULL
                 WHERE id = ?1 AND scrobble_observation_id IS NOT NULL",
            )?
            .execute([delivery])?;
    }
    for (delivery, id, start) in changes {
        if let Some(start) = start {
            connection
                .prepare_cached(
                    "UPDATE history_delivery SET scrobble_observation_id = ?2,
                        sent_at_s = ?3, artist = ?4, title = ?5 WHERE id = ?1",
                )?
                .execute((delivery, id, start.second, start.artist, start.title))?;
        } else {
            connection
                .prepare_cached(
                    "UPDATE history_delivery SET scrobble_observation_id = ?2 WHERE id = ?1",
                )?
                .execute((delivery, id))?;
        }
    }
    Ok(())
}

/// During a hold the service can return an echo of an earlier send
/// alongside imports of plays sent by the server after the backup.
fn held_echoes(
    write: &crate::library_store::Write<'_>,
    endpoint: i64,
    since: i64,
) -> Result<Vec<Echo>, Error> {
    let connection = write.connection();
    let seconds = connection
        .prepare(
            "SELECT DISTINCT d.sent_at_s FROM history_delivery d
             JOIN history_observation o ON o.endpoint_id = d.endpoint_id
              AND o.played_at_ms = d.sent_at_s * 1000 AND o.kind = 'scrobble_import'
             WHERE d.endpoint_id = ?1 AND o.ingested_at_revision > ?2
               AND d.send_revision IS NOT NULL",
        )?
        .query_map((endpoint, since), |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut echoes = Vec::new();
    for second in seconds {
        echoes.extend(echo_choices(
            write,
            endpoint,
            second,
            EchoChange::Restored { since },
        )?);
    }
    Ok(echoes)
}

/// A play's scrobble metadata snapshot, used when refreshing a never-attempted
/// pending delivery or reconciling one after a backup restore.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    timestamp_s: i64,
    artist: String,
    title: String,
    album: Option<String>,
    album_artist: Option<String>,
    track_number: Option<i64>,
    duration_ms: Option<i64>,
}

/// What checking a pending delivery right before sending comes to.
enum PendingCheck {
    /// Its play is no longer eligible (or its track names changed after an
    /// earlier send attempt): withdraw it and never send.
    Withdraw(&'static str),
    /// An eligible primary has taken over this listen's play.
    Resumption(Start),
    /// Eligible under these names, refreshed only before the first attempt.
    Send(Snapshot),
}

impl PendingCheck {
    fn into_send(self) -> Result<Snapshot, &'static str> {
        match self {
            Self::Withdraw(why) => Err(why),
            Self::Resumption(_) => Err(NOT_PRIMARY),
            Self::Send(snapshot) => Ok(snapshot),
        }
    }
}

const ELIGIBLE_COLS: &str = "pe.is_ours, pe.counts, pe.excluded, pe.event_at_ms,
    pe.clock_basis, pe.evidence_class, pe.listener_id, pe.recording_id IS NOT NULL,
    coalesce(target.setup = 'ready' AND target.read_plays = 1 AND target.scrobble_plays = 1, 0),
    target.setup IS NOT NULL, dr.device_clock_at_ms, dr.host_clock_at_ms,
    coalesce(dr.host_zone, o.host_zone), target.log_clock";
const ELIGIBLE_JOINS: &str =
    "LEFT JOIN device_read dr ON dr.id = o.device_read_id AND dr.kind = 'device_log'
    LEFT JOIN device target ON target.endpoint_id = o.endpoint_id AND target.setup = 'ready'";

struct EligiblePlay {
    is_ours: bool,
    counts: bool,
    excluded: bool,
    at: Option<i64>,
    clock_basis: String,
    evidence: String,
    listener: i64,
    has_recording: bool,
    device_scrobbles: bool,
    target_ready: bool,
    device_clock_at_ms: Option<i64>,
    host_clock_at_ms: Option<i64>,
    host_zone: Option<String>,
    log_clock: Option<String>,
}

impl EligiblePlay {
    fn read(row: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            is_ours: row.get(i)?,
            counts: row.get(i + 1)?,
            excluded: row.get(i + 2)?,
            at: row.get(i + 3)?,
            clock_basis: row.get(i + 4)?,
            evidence: row.get(i + 5)?,
            listener: row.get(i + 6)?,
            has_recording: row.get(i + 7)?,
            device_scrobbles: row.get(i + 8)?,
            target_ready: row.get(i + 9)?,
            device_clock_at_ms: row.get(i + 10)?,
            host_clock_at_ms: row.get(i + 11)?,
            host_zone: row.get(i + 12)?,
            log_clock: row.get(i + 13)?,
        })
    }

    fn check(
        &self,
        connection: &Connection,
        periods: &mut Option<Vec<TimeZonePeriod>>,
        has_artist_and_title: bool,
        scope: ScrobbleClockScope,
    ) -> Result<Result<i64, ScrobbleIneligibleReason>, Error> {
        let clock_basis = ClockBasis::parse(&self.clock_basis).unwrap_or(ClockBasis::None);
        let device_clock = if clock_basis != ClockBasis::DeviceWall
            || !matches!(scope, ScrobbleClockScope::Trusted)
        {
            DeviceClockCheck::Ok
        } else if !self.target_ready {
            DeviceClockCheck::Wrong
        } else if let Some(read_clock) = self.device_clock_at_ms.zip(self.host_clock_at_ms) {
            let periods = match periods {
                Some(periods) => periods,
                None => periods.insert(crate::history_store::zone_periods(connection)?),
            };
            let log_clock = self
                .log_clock
                .as_deref()
                .and_then(LogClock::parse)
                .unwrap_or(LogClock::Local);
            device_read_clock_check(
                DeviceReadClock {
                    listener: ListenerKey::from_raw(self.listener),
                    log_clock,
                    read_clock: Some(read_clock),
                    host_zone: self.host_zone.as_deref(),
                },
                periods,
            )
        } else {
            DeviceClockCheck::Ok
        };
        Ok(scrobble_eligibility(
            &ScrobbleEligibilityInput {
                is_ours: self.is_ours,
                counts: self.counts,
                excluded: self.excluded,
                evidence_class: EvidenceClass::parse(&self.evidence)
                    .unwrap_or(EvidenceClass::Manual),
                has_recording: self.has_recording,
                has_artist_and_title,
                event_at_ms: self.at,
                clock_basis,
                device_scrobbles: self.device_scrobbles,
                device_clock,
            },
            scope,
        ))
    }
}

const DUE: &str = "endpoint_id = ?1 AND scrobble_observation_id IS NULL
    AND (state = 'pending' OR (state = 'unknown' AND detail = ?3))
    AND (next_attempt_at_ms IS NULL OR next_attempt_at_ms <= ?2 OR next_attempt_at_ms > ?4)";

struct Checked {
    delivery: i64,
    observation: i64,
    again: bool,
    check: PendingCheck,
}

/// Check eligibility first so a stale queue entry cannot consume an import.
fn checked_due(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    from_ms: i64,
    now: i64,
    limit: usize,
) -> Result<Vec<Checked>, Error> {
    let mut statement = connection.prepare_cached(&format!(
        "SELECT id, observation_id, state = 'unknown' AS retry
         FROM history_delivery WHERE {DUE} ORDER BY sent_at_s, id LIMIT ?5",
    ))?;
    let mut rows = statement.query((
        endpoint,
        now,
        SEND_AGAIN,
        now.saturating_add(LONGEST_RETRY_MS),
        i64::try_from(limit).unwrap_or(-1),
    ))?;
    let mut queue = Vec::new();
    let mut periods = None;
    while let Some(row) = rows.next()? {
        let delivery = row.get("id")?;
        queue.push(Checked {
            delivery,
            observation: row.get("observation_id")?,
            again: row.get("retry")?,
            check: check_pending(
                connection,
                whole,
                delivery,
                endpoint,
                PendingAt::Dispatch {
                    from_ms,
                    now_ms: now,
                },
                &mut periods,
            )?,
        });
    }
    Ok(queue)
}

enum PendingAt {
    Dispatch { from_ms: i64, now_ms: i64 },
    Restore { taken_at_ms: i64 },
}

/// Checks a pending or unknown delivery against its play as it is now.
/// Dispatch observes the switch and today's age limit. Restore checks age
/// at backup and allows clocks that could have drifted since then.
///
/// When metadata changed before any send attempt (`attempts == 0`), the
/// delivery is refreshed in place instead of withdrawn so edits never drop
/// unsent plays; once an attempt has been made (`attempts > 0`), changed
/// track names (`artist`, `title`, `album`, `album_artist`, `track_number`)
/// still withdraw the delivery so a play whose prior attempt may have reached
/// the service is never re-sent under different track metadata.
fn check_pending(
    connection: &Connection,
    _: &HistorySnapshotToken,
    delivery: i64,
    endpoint: i64,
    when: PendingAt,
    periods: &mut Option<Vec<TimeZonePeriod>>,
) -> Result<PendingCheck, Error> {
    struct PlayNow {
        elig: EligiblePlay,
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        album_artist: Option<String>,
        track_number: Option<i64>,
        duration_ms: Option<i64>,
        account_has_it: bool,
        primary_observation: i64,
        primary: bool,
        unknown: bool,
        covered: bool,
        same_listener: bool,
        primary_withdrawn: bool,
        queued: Option<(i64, Snapshot)>,
    }
    let play: Option<PlayNow> = connection
        .prepare_cached(&format!(
            "SELECT {ELIGIBLE_COLS}, {NAMES}, pe.track_duration_ms,
                    EXISTS (SELECT 1 FROM play_event_observation x
                            JOIN history_observation xo ON xo.id = x.observation_id
                            WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?2
                              AND x.joined_by IS NOT 'echo'),
                    o.id AS primary_observation, peo.role = 'primary' AS is_primary,
                    d.state = 'unknown' AS unanswered,
                    planned.state IS 'withdrawn' AS primary_withdrawn,
                    pe.listener_id = (
                        SELECT listener_id FROM service_account WHERE endpoint_id = ?2
                    ) AS same_listener,
                    EXISTS (
                        SELECT 1 FROM history_delivery other
                        JOIN play_event_observation y ON y.observation_id = other.observation_id
                        WHERE y.play_event_id = pe.id AND other.endpoint_id = ?2
                          AND other.id <> d.id
                          AND {COVERS_PLAY}
                    ) AS covered,
                    planned.attempts, planned.sent_at_s, planned.artist, planned.title,
                    planned.album, planned.album_artist, planned.track_number, planned.duration_ms
             FROM history_delivery d
             JOIN play_event_observation peo ON peo.observation_id = d.observation_id
             JOIN play_event pe ON pe.id = peo.play_event_id
             JOIN play_event_observation lead
               ON lead.play_event_id = pe.id AND lead.role = 'primary'
             JOIN history_observation o ON o.id = lead.observation_id
             LEFT JOIN history_delivery planned
               ON planned.observation_id = o.id AND planned.endpoint_id = ?2
             {ELIGIBLE_JOINS}
             LEFT JOIN recording r ON r.id = pe.recording_id
             LEFT JOIN track ta ON ta.id = pe.track_id
             {NAME_JOINS}
             WHERE d.id = ?1",
        ))?
        .query_row((delivery, endpoint, ALREADY_SCROBBLED), |row| {
            let attempts: Option<i64> = row.get("attempts")?;
            Ok(PlayNow {
                elig: EligiblePlay::read(row, 0)?,
                title: row.get(14)?,
                artist: row.get(15)?,
                album: row.get(16)?,
                album_artist: row.get(17)?,
                track_number: row.get(18)?,
                duration_ms: row.get(19)?,
                account_has_it: row.get(20)?,
                primary_observation: row.get("primary_observation")?,
                primary: row.get("is_primary")?,
                unknown: row.get("unanswered")?,
                covered: row.get("covered")?,
                same_listener: row.get("same_listener")?,
                primary_withdrawn: row.get("primary_withdrawn")?,
                queued: if let Some(attempts) = attempts {
                    Some((attempts, Snapshot::queued(row)?))
                } else {
                    None
                },
            })
        })
        .optional()?;
    // Check the current play before the queued snapshot can claim an import.
    let Some(play) = play else {
        return Ok(PendingCheck::Withdraw(
            "its play is no longer derived from this listen",
        ));
    };
    if !play.primary && play.unknown {
        // This unanswered send itself prevents planning a replacement.
        return Ok(PendingCheck::Withdraw(NOT_PRIMARY));
    }
    if play.covered {
        return Ok(PendingCheck::Withdraw("another delivery covers this play"));
    }
    if play.account_has_it {
        return Ok(PendingCheck::Withdraw("the account already has this play"));
    }
    if !play.same_listener {
        return Ok(PendingCheck::Withdraw(
            "this play belongs to another listener",
        ));
    }
    if play.primary_withdrawn {
        return Ok(PendingCheck::Withdraw("the primary delivery was withdrawn"));
    }

    // The current primary decides whether the play can be sent, even
    // when a queued resumption comes due first. Its own attempt, if
    // any, also pins the names and second for a retry.
    let (scope, now_ms) = match when {
        PendingAt::Dispatch { now_ms, .. } => (ScrobbleClockScope::Trusted, now_ms),
        PendingAt::Restore { taken_at_ms } => (ScrobbleClockScope::OrWall, taken_at_ms),
    };
    let has_names = play.artist.is_some() && play.title.is_some();
    let at = match play.elig.check(connection, periods, has_names, scope)? {
        Ok(at) => at,
        Err(reason) => {
            return Ok(PendingCheck::Withdraw(match reason {
                ScrobbleIneligibleReason::Undated => "its play has no date",
                ScrobbleIneligibleReason::DoesNotCount => "its play no longer counts",
                ScrobbleIneligibleReason::Excluded => "its play is excluded",
                ScrobbleIneligibleReason::DeviceScrobblingOff
                | ScrobbleIneligibleReason::DeviceClockWrong
                | ScrobbleIneligibleReason::DeviceClockUncheckable => {
                    "its player's scrobbling is off, or its clock was wrong"
                }
                ScrobbleIneligibleReason::NotOurs
                | ScrobbleIneligibleReason::UntrustedClock
                | ScrobbleIneligibleReason::NotObserved => {
                    "its play is not dated by a trusted clock"
                }
                ScrobbleIneligibleReason::Unbound => "its play is no longer bound to a recording",
                ScrobbleIneligibleReason::MissingNames => "its play lacks artist or title",
            }));
        }
    };
    let (Some(artist), Some(title)) = (play.artist, play.title) else {
        return Ok(PendingCheck::Withdraw("its play lacks artist or title"));
    };
    let current = Snapshot {
        timestamp_s: at.div_euclid(1000),
        artist,
        title,
        album: play.album,
        album_artist: play.album_artist,
        track_number: play.track_number,
        duration_ms: play.duration_ms,
    };
    let snapshot = match play.queued {
        Some((attempts, queued)) if attempts > 0 => {
            if queued.track_changed(&current) {
                return Ok(PendingCheck::Withdraw(
                    "its play's track changed since it was queued",
                ));
            }
            queued
        }
        _ => current,
    };
    // A time-zone edit can move the play. A retry must still be in
    // bounds at both its original second and the current start.
    let sent_at = if snapshot.timestamp_s != at.div_euclid(1000) {
        at.min(snapshot.timestamp_s.saturating_mul(1000))
    } else {
        at
    };
    if sent_at < now_ms.saturating_sub(SEND_WITHIN_MS) {
        return Ok(PendingCheck::Withdraw(
            "its play is too old for Last.fm to take",
        ));
    }
    if let PendingAt::Dispatch { from_ms, .. } = when
        && sent_at < from_ms
    {
        return Ok(PendingCheck::Withdraw(
            "its play is from before scrobbling was turned on",
        ));
    }

    Ok(if play.primary {
        PendingCheck::Send(snapshot)
    } else {
        PendingCheck::Resumption(Start {
            observation: play.primary_observation,
            second: snapshot.timestamp_s,
            artist: snapshot.artist,
            title: snapshot.title,
        })
    })
}

/// A retry needs stronger evidence than a first send. Even a scrobble
/// claimed by a withdrawal may be the unanswered send. At the very same
/// second the service may have changed both names, even on an import later
/// excluded. An exact match reserved for an accepted or in-flight request
/// over an unanswered one also leaves the latter in doubt.
fn may_have_arrived(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    observation: i64,
    sent: &Snapshot,
    checked_at_ms: i64,
) -> Result<bool, Error> {
    let start = Start::saved(observation, sent);
    if possible_import(connection, endpoint, &start, checked_at_ms)? {
        return Ok(true);
    }
    for other in alternative_starts(connection, whole, endpoint, &start)? {
        if possible_import(connection, endpoint, &other, checked_at_ms)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn possible_import(
    connection: &Connection,
    endpoint: i64,
    sent: &Start,
    checked_at_ms: i64,
) -> Result<bool, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT o.played_at_ms, o.record, o.id
         FROM history_observation o
         LEFT JOIN history_delivery owner ON owner.scrobble_observation_id = o.id
         WHERE o.endpoint_id = ?1 AND o.kind = 'scrobble_import'
           AND o.played_at_ms BETWEEN ?2 AND ?3
           AND (owner.id IS NULL OR owner.state = 'withdrawn'
                OR (o.played_at_ms = ?4 AND (owner.state = 'sending'
                    OR (owner.state IN ('unknown', 'accepted') AND owner.updated_at_ms > ?5)
                    OR (owner.state = 'accepted' AND owner.detail IS NOT ?6))))",
    )?;
    let (from, to) = exact_window_ms(sent.second);
    let mut rows = statement.query((
        endpoint,
        from,
        to,
        sent.second.saturating_mul(1000),
        checked_at_ms.saturating_sub(RECHECK_AFTER_MS),
        ECHO_IMPORTED,
    ))?;
    let mut excluded = None;
    while let Some(row) = rows.next()? {
        let same_second = row.get::<_, i64>("played_at_ms")?.div_euclid(1000) == sent.second;
        if same_second {
            return Ok(true);
        }
        let record: ScrobbleRecord = record_of(row, 1)?;
        if same_track(&sent.artist, &sent.title, &record.artist, &record.title) {
            let set = match &excluded {
                Some(set) => set,
                None => excluded.insert(excluded_imports(connection)?),
            };
            if !set.contains(&ObservationKey::from_raw(row.get("id")?)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

const AMBIGUOUS: &str = "the account has a scrobble that may be this play";

/// What an import comes to for one `unknown` delivery.
enum Rechecked {
    /// The service has it, under these names.
    Accepted { artist: String, title: String },
    /// The service does not have it: it is sent again.
    SendAgain,
    /// It was to be sent again and is not any more, for this reason.
    Kept(&'static str),
}

/// What the import that read `read` whole comes to for the account's
/// `unknown` deliveries, those it changes alone. A delivery with a stored
/// echo has been accepted. One with none is sent again only when the
/// import shows that the service does not have it: `read` covers its second
/// and ends, where the import began, at least
/// [`RECHECK_AFTER_MS`] after it ended unknown, and after `restored_ms`, when
/// the library's last restore was reconciled: the server restored from may
/// have sent it until it went. With no `read` nothing is shown.
fn recheck(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    read: Option<Span>,
    from_ms: Option<i64>,
    restored_ms: Option<i64>,
    now_ms: i64,
) -> Result<Vec<(i64, Rechecked)>, Error> {
    struct Unknown {
        delivery: i64,
        observation: i64,
        second: i64,
        waiting: bool,
        settled_at_ms: i64,
        echo: Option<ScrobbleRecord>,
    }
    let unknown: Vec<Unknown> = connection
        .prepare_cached(
            "SELECT d.id, d.sent_at_s, coalesce(d.detail, '') = ?2,
                    d.updated_at_ms, o.record, d.observation_id
             FROM history_delivery d
             LEFT JOIN history_observation o ON o.id = d.scrobble_observation_id
             WHERE d.endpoint_id = ?1 AND d.state = 'unknown'
             ORDER BY d.sent_at_s, d.id",
        )?
        .query_map((endpoint, SEND_AGAIN), |row| {
            Ok(Unknown {
                observation: row.get("observation_id")?,
                delivery: row.get(0)?,
                second: row.get(1)?,
                waiting: row.get(2)?,
                settled_at_ms: row.get(3)?,
                echo: if matches!(row.get_ref("record")?, rusqlite::types::ValueRef::Null) {
                    None
                } else {
                    Some(record_of(row, 4)?)
                },
            })
        })?
        .collect::<Result<_, _>>()?;
    let mut found = Vec::new();
    let mut periods = None;
    for Unknown {
        observation,
        delivery,
        second,
        waiting,
        settled_at_ms,
        echo,
    } in unknown
    {
        if let Some(ScrobbleRecord { artist, title, .. }) = echo {
            found.push((delivery, Rechecked::Accepted { artist, title }));
            continue;
        }
        let Some(from_ms) = from_ms else {
            if waiting {
                found.push((
                    delivery,
                    Rechecked::Kept("scrobbling was off, or needed a new sign-in"),
                ));
            }
            continue;
        };
        let since = restored_ms.map_or(settled_at_ms, |at| at.max(settled_at_ms));
        let shown = read.is_some_and(|read| {
            (read.from_ms..read.to_ms).contains(&second.saturating_mul(1000))
                && since <= read.to_ms.saturating_sub(RECHECK_AFTER_MS)
        });
        if !waiting && !shown {
            continue;
        }
        let check = check_pending(
            connection,
            whole,
            delivery,
            endpoint,
            PendingAt::Dispatch { from_ms, now_ms },
            &mut periods,
        )?;
        let blocked = match check.into_send() {
            Err(why) => Some(why),
            Ok(sent) => may_have_arrived(
                connection,
                whole,
                endpoint,
                observation,
                &sent,
                read.map_or(now_ms, |span| span.to_ms),
            )?
            .then_some(AMBIGUOUS),
        };
        match blocked {
            Some(why) if waiting => found.push((delivery, Rechecked::Kept(why))),
            None if !waiting => found.push((delivery, Rechecked::SendAgain)),
            Some(_) | None => {}
        }
    }
    Ok(found)
}

/// The names a play is sent under, of a track appearance `ta` and its
/// recording `r`: its title, artist, album, the album's artist where it
/// is not the track's, and its place on the album.
const NAMES: &str = "coalesce(ta.display_title, r.display_title), ac.display_text,
    rel.display_title, nullif(rac.display_text, ac.display_text), ta.display_track_number";

/// What [`NAMES`] reads beside `ta` and `r`.
const NAME_JOINS: &str = "LEFT JOIN artist_credit ac
      ON ac.id = coalesce(ta.display_artist_credit_id, r.display_artist_credit_id)
    LEFT JOIN release rel ON rel.id = ta.release_id
    LEFT JOIN artist_credit rac ON rac.id = rel.display_artist_credit_id";

/// A track as Last.fm's "now playing" shows it: the names its scrobble
/// would carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playing {
    /// The current track appearance after following its redirect.
    pub appearance: Id,
    /// The artist.
    pub artist: String,
    /// The title.
    pub title: String,
    /// The album.
    pub album: Option<String>,
    /// The album's artist, where it is not the track's.
    pub album_artist: Option<String>,
    /// The track's place on the album.
    pub track_number: Option<i64>,
}

/// One unplanned listen play, as it would be sent or reconciled.
struct UnplannedListen {
    observation: i64,
    at_ms: i64,
    clock_basis: String,
    time_precision_ms: i64,
    artist: String,
    title: String,
    album: Option<String>,
    album_artist: Option<String>,
    track_number: Option<i64>,
    duration_ms: Option<i64>,
}

/// The plays eligible to be sent to the account's endpoint that have no
/// delivery there yet, played from `from_ms` on. A play that comes to be
/// led by another of its listens, such as a resumed listen's predecessor
/// arriving late, keeps the earlier listen's send or claim on another
/// player's scrobble. A pending delivery or a withdrawal for another
/// reason on the former primary leaves the new primary free to send.
fn eligible(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    listener: i64,
    from_ms: i64,
) -> Result<Vec<UnplannedListen>, Error> {
    unplanned_listens(
        connection,
        whole,
        endpoint,
        listener,
        from_ms,
        ScrobbleClockScope::Trusted,
    )
}

struct UnplannedRow {
    elig: EligiblePlay,
    observation: i64,
    time_precision_ms: i64,
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
    album_artist: Option<String>,
    track_number: Option<i64>,
    duration_ms: Option<i64>,
}

impl UnplannedRow {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            elig: EligiblePlay::read(row, 0)?,
            observation: row.get(14)?,
            time_precision_ms: row.get(15)?,
            title: row.get(16)?,
            artist: row.get(17)?,
            album: row.get(18)?,
            album_artist: row.get(19)?,
            track_number: row.get(20)?,
            duration_ms: row.get(21)?,
        })
    }

    fn into_listen(
        self,
        connection: &Connection,
        periods: &mut Option<Vec<TimeZonePeriod>>,
        scope: ScrobbleClockScope,
    ) -> Result<Option<UnplannedListen>, Error> {
        let has_names = self.title.is_some() && self.artist.is_some();
        let Ok(at_ms) = self.elig.check(connection, periods, has_names, scope)? else {
            return Ok(None);
        };
        let (Some(title), Some(artist)) = (self.title, self.artist) else {
            return Ok(None);
        };
        Ok(Some(UnplannedListen {
            observation: self.observation,
            at_ms,
            clock_basis: self.elig.clock_basis,
            time_precision_ms: self.time_precision_ms,
            artist,
            title,
            album: self.album,
            album_artist: self.album_artist,
            track_number: self.track_number,
            duration_ms: self.duration_ms,
        }))
    }
}

/// A withdrawal for a scrobble another player sent covers even a new
/// primary, including when a legacy import could not be paired.
fn unplanned_listens(
    connection: &Connection,
    _: &HistorySnapshotToken,
    endpoint: i64,
    listener: i64,
    from_ms: i64,
    scope: ScrobbleClockScope,
) -> Result<Vec<UnplannedListen>, Error> {
    let mut statement = connection.prepare(&format!(
        "SELECT {ELIGIBLE_COLS}, peo.observation_id, pe.time_precision_ms,
                {NAMES}, pe.track_duration_ms
         FROM play_event pe
         JOIN play_event_observation peo ON peo.play_event_id = pe.id AND peo.role = 'primary'
         JOIN history_observation o ON o.id = peo.observation_id
         {ELIGIBLE_JOINS}
         JOIN recording r ON r.id = pe.recording_id
         LEFT JOIN track ta ON ta.id = pe.track_id
         {NAME_JOINS}
         WHERE pe.listener_id = ?1 AND pe.is_ours = 1
           AND NOT EXISTS (SELECT 1 FROM play_event_observation x
                           JOIN history_observation xo ON xo.id = x.observation_id
                           WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?2
                             AND x.joined_by IS NOT 'echo')
           AND NOT EXISTS (SELECT 1 FROM history_delivery other
                           JOIN play_event_observation y ON y.observation_id = other.observation_id
                           WHERE y.play_event_id = pe.id AND other.endpoint_id = ?2
                             AND (y.role = 'primary' OR {COVERS_PLAY}))
           AND pe.event_at_ms >= ?4
         ORDER BY pe.event_at_ms, peo.observation_id"
    ))?;
    let rows = statement.query_map(
        (listener, endpoint, ALREADY_SCROBBLED, from_ms),
        UnplannedRow::read,
    )?;
    let mut found = Vec::new();
    let mut periods = None;
    for row in rows {
        if let Some(listen) = row?.into_listen(connection, &mut periods, scope)? {
            found.push(listen);
        }
    }
    Ok(found)
}

/// Keeps an `unknown` delivery that was to be sent again from being sent,
/// and says why.
fn keep_unknown(
    write: &crate::library_store::Write<'_>,
    delivery: i64,
    why: &str,
) -> Result<(), Error> {
    write
        .connection()
        .prepare_cached(
            "UPDATE history_delivery
             SET detail = ?2, next_attempt_at_ms = NULL, updated_at_ms = ?3, rev = ?4
             WHERE id = ?1",
        )?
        .execute((
            delivery,
            format!("it was not sent again: {why}"),
            write.now_ms(),
            write.rev(),
        ))?;
    Ok(())
}

impl crate::History<'_> {
    /// The names a play of this track appearance would be scrobbled under,
    /// followed through its redirect. `None` for one the library no longer
    /// has, or that shows no artist or no title, which cannot be sent.
    pub fn playing(&self, appearance: Id) -> Result<Option<Playing>, Error> {
        self.read(move |connection| {
            let found = connection
                .query_row(
                    &format!(
                        "SELECT {NAMES}, ta.public_uuid FROM track ta
                         LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
                         JOIN recording r ON r.id = coalesce(sr.successor_id, ta.recording_id)
                         {NAME_JOINS}
                         WHERE ta.id =
                           (SELECT coalesce(s.successor_id, x.id) FROM track x
                            LEFT JOIN entity_successor s ON s.entity_id = x.id
                            WHERE x.public_uuid = ?1)"
                    ),
                    [appearance.as_bytes()],
                    |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            Id::from_bytes(row.get(5)?),
                        ))
                    },
                )
                .optional()?;
            Ok(found.and_then(
                |(title, artist, album, album_artist, track_number, appearance)| {
                    Some(Playing {
                        appearance,
                        artist: artist?,
                        title: title?,
                        album,
                        album_artist,
                        track_number,
                    })
                },
            ))
        })
    }

    /// Records a pending delivery to the account for every play eligible
    /// to be sent there that has none, played from `from_ms` on and within
    /// [`SEND_WITHIN_MS`] of now. Returns how many it recorded; with none
    /// it writes nothing.
    pub fn plan_deliveries(&self, account: Id, from_ms: i64) -> Result<usize, Error> {
        let from_ms = from_ms.max(self.clock_now_ms() - SEND_WITHIN_MS);
        let found = self.read_snapshot(move |connection| {
            let whole = HistorySnapshotToken::take(connection)?;
            let (endpoint, listener) = endpoint_of(connection, account)?;
            eligible(connection, &whole, endpoint, listener, from_ms)
        })?;
        if found.is_empty() {
            return Ok(0);
        }
        let written = self.write(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let connection = write.connection();
                // Never plan from plays a rebuild has half derived.
                let whole = HistorySnapshotToken::take(connection)?;
                let (endpoint, listener) = endpoint_of(connection, account)?;
                // Leave imports during a restore hold for release_hold to reconcile.
                let is_held = held_of(connection, account)?.is_some();
                let from_ms = from_ms.max(write.now_ms() - SEND_WITHIN_MS);
                let found = eligible(connection, &whole, endpoint, listener, from_ms)?;
                let mut claims = if is_held {
                    Withdrawals::default()
                } else {
                    // A new play without a match cannot compete with the backlog.
                    let claims = withdrawals(connection, &whole, endpoint, &found, &[])?;
                    if claims.new.is_empty() {
                        claims
                    } else {
                        let queue = checked_due(
                            connection,
                            &whole,
                            endpoint,
                            from_ms,
                            write.now_ms(),
                            usize::MAX,
                        )?;
                        withdrawals(connection, &whole, endpoint, &found, &queue)?
                    }
                };
                assign_imports(connection, claims.moved)?;
                let mut pending = 0;
                for play in &found {
                    let (state, detail, import, start) =
                        if let Some((id, start)) = claims.new.remove(&play.observation) {
                            ("withdrawn", Some(ALREADY_SCROBBLED), Some(id), start)
                        } else {
                            pending += 1;
                            ("pending", None, None, Start::of(play))
                        };
                    connection
                        .prepare_cached(
                            "INSERT INTO history_delivery
                               (observation_id, endpoint_id, state, sent_at_s, artist, title,
                                album, album_artist, track_number, duration_ms, created_at_ms,
                                updated_at_ms, rev, detail, scrobble_observation_id)
                             VALUES (?1, ?2, ?13, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11,
                                     ?12, ?14)",
                        )?
                        .execute(rusqlite::params![
                            play.observation,
                            endpoint,
                            start.second,
                            start.artist,
                            start.title,
                            play.album,
                            play.album_artist,
                            play.track_number,
                            play.duration_ms,
                            write.now_ms(),
                            write.rev(),
                            detail,
                            state,
                            import,
                        ])?;
                }
                Ok(pending.to_string())
            },
        )?;
        Ok(written.result_json.parse().unwrap_or(0))
    }

    /// Takes up to `limit` deliveries to the account that are due, those
    /// pending and the unknown ones an import showed the service does not
    /// have, oldest first and each of its own second, and marks them
    /// `sending` in the same transaction, before anything is sent. Each is checked
    /// again there against its play as it is now and against `from_ms`,
    /// the time scrobbling was last turned on: a never-attempted delivery
    /// whose metadata changed is refreshed in place, while one that may no
    /// longer be sent (or changed after an earlier attempt) is `withdrawn`,
    /// with why, and is never sent. An unknown one that may no longer be sent
    /// again stays unknown, with why. While the account is held after a
    /// backup restore, or with none due, it writes nothing.
    pub fn take_due_deliveries(
        &self,
        account: Id,
        from_ms: i64,
        limit: usize,
    ) -> Result<Vec<Due>, Error> {
        let now = self.clock_now_ms();
        if limit == 0
            || self.read_snapshot(move |connection| {
                // Never send or withdraw against plays a rebuild has half derived.
                let _whole = HistorySnapshotToken::take(connection)?;
                let (endpoint, _) = endpoint_of(connection, account)?;
                Ok(held_of(connection, account)?.is_some()
                    || !connection.query_row(
                        &format!("SELECT EXISTS (SELECT 1 FROM history_delivery WHERE {DUE})"),
                        (
                            endpoint,
                            now,
                            SEND_AGAIN,
                            now.saturating_add(LONGEST_RETRY_MS),
                        ),
                        |row| row.get::<_, bool>(0),
                    )?)
            })?
        {
            return Ok(Vec::new());
        }
        let hub = self.hub();
        let written = self.write(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let connection = write.connection();
                let whole = HistorySnapshotToken::take(connection)?;
                let (endpoint, _) = endpoint_of(connection, account)?;
                if held_of(connection, account)?.is_some() {
                    return Ok("[]".to_owned());
                }
                let now = write.now_ms();
                // The sender drains even a short batch. Look beyond it
                // only for competing claims or to avoid reporting an
                // empty queue while later entries could still go out.
                let batch = |size| {
                    let queue = checked_due(connection, &whole, endpoint, from_ms, now, size)?;
                    let claims = withdrawals(connection, &whole, endpoint, &[], &queue)?;
                    Ok::<_, Error>((queue, claims))
                };
                let (mut queue, mut claims) = batch(limit)?;
                let can_send = queue
                    .iter()
                    .any(|row| !row.again && matches!(row.check, PendingCheck::Send(_)));
                if queue.len() == limit && (!claims.new.is_empty() || !can_send) {
                    (queue, claims) = batch(usize::MAX)?;
                }
                assign_imports(connection, claims.moved)?;
                let mut seconds = BTreeSet::new();
                let mut taken = Vec::new();
                for Checked {
                    delivery,
                    observation,
                    again,
                    check,
                } in queue
                {
                    let primary = match &check {
                        PendingCheck::Resumption(start) => start.observation,
                        _ => observation,
                    };
                    let claim = claims.new.get(&primary);
                    if let Some((import, start)) = claim
                        && start.observation == observation
                    {
                        connection
                            .prepare_cached(
                                "UPDATE history_delivery
                                 SET state = 'withdrawn', detail = ?2, updated_at_ms = ?3,
                                     rev = ?4, sent_at_s = ?5, artist = ?6, title = ?7,
                                     scrobble_observation_id = ?8
                                 WHERE id = ?1",
                            )?
                            .execute(rusqlite::params![
                                delivery,
                                ALREADY_SCROBBLED,
                                write.now_ms(),
                                write.rev(),
                                start.second,
                                start.artist,
                                start.title,
                                import,
                            ])?;
                        continue;
                    }
                    // Record every selected claim, even when the batch fills
                    // between a resumption and the primary using its snapshot.
                    if taken.len() == limit {
                        continue;
                    }
                    let snapshot = match check.into_send() {
                        Ok(snapshot) => snapshot,
                        Err(why) => {
                            if again {
                                keep_unknown(write, delivery, why)?;
                            } else {
                                connection
                                    .prepare_cached(
                                        "UPDATE history_delivery
                                         SET state = 'withdrawn', detail = ?2, updated_at_ms = ?3,
                                             rev = ?4
                                         WHERE id = ?1",
                                    )?
                                    .execute((delivery, why, write.now_ms(), write.rev()))?;
                            }
                            continue;
                        }
                    };
                    if again
                        && may_have_arrived(
                            connection,
                            &whole,
                            endpoint,
                            observation,
                            &snapshot,
                            now,
                        )?
                    {
                        keep_unknown(write, delivery, AMBIGUOUS)?;
                        continue;
                    }
                    // The service ties an answer to a play by its time alone.
                    if !seconds.insert(snapshot.timestamp_s) {
                        continue;
                    }
                    connection
                        .prepare_cached(
                            "UPDATE history_delivery
                             SET state = 'sending', attempts = attempts + 1,
                                 sent_at_s = ?2, artist = ?3, title = ?4,
                                 album = ?5, album_artist = ?6, track_number = ?7,
                                 duration_ms = ?8, updated_at_ms = ?9, rev = ?10,
                                 send_revision = coalesce(send_revision, ?10),
                                 sent_by_server_id = (SELECT id FROM server
                                                      WHERE public_uuid = ?11)
                             WHERE id = ?1",
                        )?
                        .execute(rusqlite::params![
                            delivery,
                            snapshot.timestamp_s,
                            snapshot.artist,
                            snapshot.title,
                            snapshot.album,
                            snapshot.album_artist,
                            snapshot.track_number,
                            snapshot.duration_ms,
                            write.now_ms(),
                            write.rev(),
                            hub.as_bytes(),
                        ])?;
                    rederive_delivery(write, delivery)?;
                    taken.push(delivery);
                }
                Ok(serde_json::to_string(&taken)?)
            },
        )?;
        let taken: Vec<i64> = serde_json::from_str(&written.result_json)?;
        let rows = self.read(move |connection| due_rows(connection, &taken))?;
        Ok(rows)
    }

    /// Records what became of deliveries that were taken to be sent. One
    /// sent again that is to be sent later is `unknown` and waiting as it
    /// was: its first send may still have arrived.
    pub fn settle_deliveries(&self, settled: Vec<(i64, Settled)>) -> Result<(), Error> {
        if settled.is_empty() {
            return Ok(());
        }
        self.write(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let connection = write.connection();
                for (delivery, outcome) in &settled {
                    let (state, accepted, code, detail, next): Columns<'_> = match outcome {
                        Settled::Accepted { artist, title } => {
                            ("accepted", Some((artist, title)), None, None, None)
                        }
                        Settled::Ignored { code, message } => {
                            ("ignored", None, Some(*code), Some(message), None)
                        }
                        Settled::Later { detail, at_ms } => {
                            ("pending", None, None, Some(detail), Some(*at_ms))
                        }
                        Settled::Refused(detail) => ("refused", None, None, Some(detail), None),
                        Settled::Unknown(detail) => ("unknown", None, None, Some(detail), None),
                    };
                    let Some((endpoint, second, claimed, again)) = connection
                        .prepare_cached(
                            "SELECT endpoint_id, sent_at_s, scrobble_observation_id,
                                    detail IS ?2 AS again
                             FROM history_delivery WHERE id = ?1 AND state = 'sending'",
                        )?
                        .query_row((delivery, SEND_AGAIN), |row| {
                            Ok((
                                row.get("endpoint_id")?,
                                row.get("sent_at_s")?,
                                row.get::<_, Option<i64>>("scrobble_observation_id")?,
                                row.get::<_, bool>("again")?,
                            ))
                        })
                        .optional()?
                    else {
                        // Startup may already have recorded this send as unknown.
                        continue;
                    };
                    // A definitive failure starts the next attempt fresh.
                    // A retry cannot rule out an earlier unanswered request.
                    let retry = state == "pending" && again;
                    connection
                        .prepare_cached(
                            "UPDATE history_delivery
                             SET state = iif(?10, 'unknown', ?2),
                                 send_revision = CASE
                                   WHEN ?2 <> 'pending' OR ?10 THEN send_revision END,
                                 scrobble_observation_id = CASE
                                   WHEN ?2 IN ('accepted', 'unknown') OR ?10
                                   THEN scrobble_observation_id END,
                                 accepted_artist = ?3, accepted_title = ?4, ignored_code = ?5,
                                 detail = iif(?10, detail, ?6),
                                 next_attempt_at_ms = ?7, updated_at_ms = ?8, rev = ?9
                             WHERE id = ?1 AND state = 'sending'",
                        )?
                        .execute(rusqlite::params![
                            delivery,
                            state,
                            accepted.map(|(artist, _)| artist),
                            accepted.map(|(_, title)| title),
                            code,
                            detail,
                            next,
                            write.now_ms(),
                            write.rev(),
                            retry,
                        ])?;
                    let change = match outcome {
                        Settled::Accepted { .. } => Some(EchoChange::Accepted(*delivery)),
                        Settled::Unknown(_) => None,
                        Settled::Later { .. } if retry => None,
                        _ => claimed.map(EchoChange::Released),
                    };
                    if let Some(change) = change {
                        claim_echoes(write, endpoint, second, change)?;
                    }
                    // What an echo is matched on may have changed.
                    rederive_delivery(write, *delivery)?;
                }
                Ok(String::new())
            },
        )?;
        Ok(())
    }

    /// Marks every delivery a run left `sending` as `unknown`: it may have
    /// reached the service, and is sent again only once an import has shown
    /// that it did not. Run at start.
    pub fn abandon_sending(&self) -> Result<usize, Error> {
        let stuck: i64 = self.read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*) FROM history_delivery WHERE state = 'sending'",
                [],
                |row| row.get(0),
            )?)
        })?;
        if stuck == 0 {
            return Ok(0);
        }
        self.write(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            |write| {
                write.connection().execute(
                    "UPDATE history_delivery
                     SET state = 'unknown', detail = 'the server stopped while it was being sent',
                         updated_at_ms = ?1, rev = ?2
                     WHERE state = 'sending'",
                    (write.now_ms(), write.rev()),
                )?;
                Ok(String::new())
            },
        )?;
        Ok(usize::try_from(stuck).unwrap_or(0))
    }

    /// Records what an import of the account that read `read` whole shows of
    /// its `unknown` deliveries: one whose echo came back was accepted, and
    /// one the service does not have is to be sent again, within
    /// [`SEND_WITHIN_MS`] of its play and from `from_ms`, the time
    /// scrobbling was last turned on. With none, scrobbling is off, and one
    /// that was to be sent again is not. Nothing changes what is to be sent
    /// while the account is held after a backup restore. Returns how many are to
    /// be sent again; with nothing to record it writes nothing.
    pub fn recheck_unknown_deliveries(
        &self,
        account: Id,
        read: Option<Span>,
        from_ms: Option<i64>,
        cancel: Option<crate::JobCancel>,
    ) -> Result<usize, Error> {
        let now = self.clock_now_ms();
        let found = move |connection: &Connection| -> Result<Vec<(i64, Rechecked)>, Error> {
            // Never recheck against plays a rebuild has half derived.
            let whole = HistorySnapshotToken::take(connection)?;
            let (endpoint, _) = endpoint_of(connection, account)?;
            if held_of(connection, account)?.is_some() {
                return Ok(Vec::new());
            }
            let restored = restored_at(connection, account)?;
            recheck(connection, &whole, endpoint, read, from_ms, restored, now)
        };
        if self.read_snapshot(move |connection| Ok(found(connection)?.is_empty()))? {
            return Ok(0);
        }
        let written = self.write_guarded(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            cancel,
            move |write| {
                let connection = write.connection();
                let mut again = 0;
                for (delivery, rechecked) in found(connection)? {
                    match rechecked {
                        Rechecked::Accepted { artist, title } => {
                            // Keep the time the request ended. The wait for a
                            // possible twin must neither restart nor disappear
                            // when an import confirms this delivery.
                            connection
                                .prepare_cached(
                                    "UPDATE history_delivery
                                     SET state = 'accepted', accepted_artist = ?2,
                                         accepted_title = ?3, detail = ?4,
                                         next_attempt_at_ms = NULL, rev = ?5
                                     WHERE id = ?1",
                                )?
                                .execute(rusqlite::params![
                                    delivery,
                                    artist,
                                    title,
                                    ECHO_IMPORTED,
                                    write.rev(),
                                ])?;
                            rederive_delivery(write, delivery)?;
                        }
                        Rechecked::SendAgain => {
                            again += 1;
                            connection
                                .prepare_cached(
                                    "UPDATE history_delivery
                                     SET detail = ?2, next_attempt_at_ms = NULL,
                                         updated_at_ms = ?3, rev = ?4
                                     WHERE id = ?1",
                                )?
                                .execute((delivery, SEND_AGAIN, write.now_ms(), write.rev()))?;
                        }
                        Rechecked::Kept(why) => keep_unknown(write, delivery, why)?,
                    }
                }
                Ok(again.to_string())
            },
        )?;
        Ok(written.result_json.parse().unwrap_or(0))
    }

    /// How many deliveries to the account are in each state.
    pub fn delivery_counts(&self, account: Id) -> Result<Vec<(String, i64)>, Error> {
        self.read(move |connection| {
            let (endpoint, _) = endpoint_of(connection, account)?;
            let mut statement = connection.prepare(
                "SELECT state, count(*) FROM history_delivery WHERE endpoint_id = ?1
                 GROUP BY state ORDER BY state",
            )?;
            let rows = statement.query_map([endpoint], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }
}

/// Prefix for account-scoped restore reconciliation holds in
/// `library_setting`: `scrobbling.held_until_import.<account-public-id>`.
const HELD_PREFIX: &str = "scrobbling.held_until_import.";

/// Exclusive upper bound for range queries over [`HELD_PREFIX`] keys
/// (`'/'` immediately follows `'.'` in ASCII, avoiding SQLite `LIKE`
/// wildcard issues on `'_'`).
const HELD_PREFIX_END: &str = "scrobbling.held_until_import/";

/// Prefix for bounded post-restore reconciliation windows in `library_setting`:
/// `scrobbling.restored.<account-public-id>`. Kept for `SEND_WITHIN_MS` after
/// `release_hold` so satellite listens or deferred local outbox listens that
/// arrive after the first sync still reconcile against imported scrobbles.
const RESTORED_PREFIX: &str = "scrobbling.restored.";

/// Exclusive upper bound for range queries over [`RESTORED_PREFIX`] keys.
const RESTORED_PREFIX_END: &str = "scrobbling.restored/";

/// Detail recorded on deliveries reconciled as already present at the
/// service after a backup restore.
const RESTORED_DETAIL: &str = "the service had it already when the library was restored";

fn held_key(account: Id) -> String {
    format!("{HELD_PREFIX}{account}")
}

fn restored_key(account: Id) -> String {
    format!("{RESTORED_PREFIX}{account}")
}

fn service_accounts(connection: &Connection) -> Result<Vec<Id>, Error> {
    let mut statement =
        connection.prepare_cached("SELECT public_uuid FROM service_account ORDER BY id")?;
    let rows = statement.query_map([], |row| Ok(Id::from_bytes(row.get(0)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RestoredWindowSetting {
    taken_at_ms: i64,
    reconciled_at_ms: i64,
}

fn settings_in<T: serde::de::DeserializeOwned>(
    connection: &Connection,
    prefix: &str,
    end: &str,
) -> Result<Vec<(String, T)>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT key, value_json FROM library_setting
         WHERE key >= ?1 AND key < ?2
         ORDER BY key",
    )?;
    let rows = statement.query_map((prefix, end), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (key, raw) = row?;
        found.push((key, serde_json::from_str(&raw)?));
    }
    Ok(found)
}

fn setting<T: serde::de::DeserializeOwned>(
    connection: &Connection,
    key: &str,
) -> Result<Option<T>, Error> {
    let raw: Option<String> = connection
        .prepare_cached("SELECT value_json FROM library_setting WHERE key = ?1")?
        .query_row([key], |row| row.get(0))
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

fn upsert_setting<T: serde::Serialize>(
    connection: &Connection,
    key: &str,
    value: &T,
    rev: i64,
) -> Result<(), Error> {
    connection
        .prepare_cached(
            "INSERT INTO library_setting (key, value_json, rev) VALUES (?1, ?2, ?3)
             ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
        )?
        .execute((key, serde_json::to_string(value)?, rev))?;
    Ok(())
}

pub(crate) fn held_of(connection: &Connection, account: Id) -> Result<Option<Held>, Error> {
    setting(connection, &held_key(account))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct HoldSetting {
    // A second backup during an incomplete import must keep the first
    // backup's boundary, even as each restore stamps the setting anew.
    #[serde(rename = "firstRevision")]
    first_revision: Option<i64>,
    #[serde(flatten)]
    held: Held,
}

impl HoldSetting {
    fn revision(&self, connection: &Connection, key: &str) -> Result<i64, Error> {
        if let Some(rev) = self.first_revision {
            return Ok(rev);
        }
        // Older holds have only the revision of the setting itself.
        Ok(connection.query_row(
            "SELECT rev FROM library_setting WHERE key = ?1",
            [key],
            |row| row.get("rev"),
        )?)
    }
}

fn any_held(connection: &Connection) -> Result<Option<Held>, Error> {
    let rows = settings_in::<Held>(connection, HELD_PREFIX, HELD_PREFIX_END)?;
    Ok(rows.into_iter().map(|(_, held)| held).reduce(|a, b| Held {
        taken_at_ms: a.taken_at_ms.min(b.taken_at_ms),
        // None sorts first while any account still needs a start time.
        since_ms: a.since_ms.min(b.since_ms),
    }))
}

/// Writes per-account restore holds into the library at `connection`, a
/// backup's copy taken at `taken_at_ms`, for every `service_account` present:
/// a library with any account may have pending deliveries, unplanned listens,
/// staged listens in `server.db`, or listens sitting in a satellite's outbox
/// that the service accepts after the backup is taken. With no service
/// accounts, nothing is written. Its revision is the copy's last, since the
/// copy is not a write of the library's own. Returns whether any hold was
/// written.
pub fn hold_sending(connection: &Connection, taken_at_ms: i64) -> Result<bool, Error> {
    // A file the server would not open as a library is copied as it is.
    let is_library: bool = connection.query_row(
        "SELECT count(*) = 3 FROM sqlite_schema
         WHERE type = 'table'
           AND name IN ('library_setting', 'history_delivery', 'service_account')",
        [],
        |row| row.get(0),
    )?;
    if !is_library {
        return Ok(false);
    }
    let accounts = service_accounts(connection)?;
    if accounts.is_empty() {
        return Ok(false);
    }
    let rev: i64 = connection.query_row(
        "SELECT coalesce(max(rev), 0) FROM library_revision",
        [],
        |row| row.get(0),
    )?;
    for account in accounts {
        let key = held_key(account);
        let (first, taken_at_ms) = match setting::<HoldSetting>(connection, &key)? {
            Some(old) => (
                old.revision(connection, &key)?,
                old.held.taken_at_ms.min(taken_at_ms),
            ),
            None => (rev, taken_at_ms),
        };
        // On a fresh backup copy, clear any prior `sinceMs` so the restored
        // server stamps its own start time when opened.
        let hold = HoldSetting {
            first_revision: Some(first),
            held: Held {
                taken_at_ms,
                since_ms: None,
            },
        };
        upsert_setting(connection, &key, &hold, rev)?;
    }
    unmark_restored(connection, None, taken_at_ms, rev)?;
    // Clear any post-restore window from an earlier restore so a restore of
    // this new backup reconciles cleanly after its own import finishes.
    connection.execute(
        "DELETE FROM library_setting WHERE key >= ?1 AND key < ?2",
        (RESTORED_PREFIX, RESTORED_PREFIX_END),
    )?;
    Ok(true)
}

/// Scrobbling held back after a restore, until an import has run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Held {
    /// When the backup restored was taken.
    pub taken_at_ms: i64,
    /// When this server first opened the library restored: since then,
    /// nothing is sent. `None` until it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<i64>,
}

/// An active import available for reconciliation.
struct RestoreImport {
    observation: i64,
    seconds: i64,
    artist: String,
    title: String,
}

/// Include a claimed import only when its owner participates in the
/// same matching and has a possible replacement.
fn reconciliation_imports(
    connection: &Connection,
    _: &HistorySnapshotToken,
    endpoint: i64,
    min_s: i64,
    max_s: i64,
    echoes: &[Echo],
) -> Result<Vec<RestoreImport>, Error> {
    let min_ms = min_s.saturating_mul(1000);
    let max_ms = max_s.saturating_mul(1000);
    let mut statement = connection.prepare_cached(&format!(
        "SELECT o.id, o.played_at_ms, o.record, d.id AS owner
         {IMPORTS} AND o.played_at_ms % 1000 = 0 ORDER BY o.id"
    ))?;
    let movable: BTreeSet<_> = echoes
        .iter()
        .filter(|echo| echo.choices.len() > 1)
        .filter_map(|echo| echo.prior)
        .collect();
    let mut rows = statement.query((endpoint, min_ms, max_ms))?;
    let mut imports = Vec::new();
    while let Some(row) = rows.next()? {
        let observation = row.get("id")?;
        if row.get::<_, Option<i64>>("owner")?.is_some() && !movable.contains(&observation) {
            continue;
        }
        let record: ScrobbleRecord = record_of(row, 2)?;
        imports.push(RestoreImport {
            observation,
            seconds: row.get::<_, i64>("played_at_ms")?.div_euclid(1000),
            artist: record.artist,
            title: record.title,
        });
    }
    if !imports.is_empty() {
        let excluded = excluded_imports(connection)?;
        imports.retain(|import| !excluded.contains(&ObservationKey::from_raw(import.observation)));
    }
    Ok(imports)
}

impl Snapshot {
    fn queued(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            timestamp_s: row.get("sent_at_s")?,
            artist: row.get("artist")?,
            title: row.get("title")?,
            album: row.get("album")?,
            album_artist: row.get("album_artist")?,
            track_number: row.get("track_number")?,
            duration_ms: row.get("duration_ms")?,
        })
    }

    fn track_changed(&self, current: &Self) -> bool {
        self.artist != current.artist
            || self.title != current.title
            || self.album != current.album
            || self.album_artist != current.album_artist
            || self.track_number != current.track_number
    }
}

/// One way the old server could have sent a play. Keep the observation
/// with the snapshot so a match confirms the delivery that carried it.
struct RestoreSend {
    observation: i64,
    snapshot: Snapshot,
    tolerance: i64,
}

impl RestoreSend {
    fn unplanned(listen: UnplannedListen) -> Self {
        Self {
            observation: listen.observation,
            snapshot: Snapshot {
                timestamp_s: listen.at_ms.div_euclid(1000),
                artist: listen.artist,
                title: listen.title,
                album: listen.album,
                album_artist: listen.album_artist,
                track_number: listen.track_number,
                duration_ms: listen.duration_ms,
            },
            tolerance: if listen.clock_basis == "server_wall" {
                (listen.time_precision_ms / 1000).max(0)
            } else {
                0
            },
        }
    }

    fn seconds(&self) -> std::ops::RangeInclusive<i64> {
        let second = self.snapshot.timestamp_s;
        second.saturating_sub(self.tolerance)..=second.saturating_add(self.tolerance)
    }
}

/// One candidate per eligible primary. The old server may have sent a
/// queued resumption before its predecessor arrived from the outbox.
fn restore_candidates(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    listener: i64,
    taken_at_ms: i64,
) -> Result<Vec<Vec<RestoreSend>>, Error> {
    let since = taken_at_ms.saturating_sub(SEND_WITHIN_MS);
    let first_second = since.div_euclid(1000);
    let mut pending = connection.prepare(
        "SELECT d.id, d.observation_id, d.attempts, d.sent_at_s, d.artist, d.title,
                d.album, d.album_artist, d.track_number, d.duration_ms,
                lead.observation_id AS primary_observation
         FROM history_delivery d
         JOIN play_event_observation x ON x.observation_id = d.observation_id
         JOIN play_event_observation lead
           ON lead.play_event_id = x.play_event_id AND lead.role = 'primary'
         WHERE d.endpoint_id = ?1 AND d.state = 'pending' AND d.scrobble_observation_id IS NULL
         ORDER BY d.sent_at_s, d.id",
    )?;
    let mut rows = pending.query([endpoint])?;
    let mut candidates = Vec::new();
    let mut resumes: BTreeMap<i64, Vec<(i64, RestoreSend)>> = BTreeMap::new();
    let mut periods = None;
    while let Some(row) = rows.next()? {
        let primary = row.get("primary_observation")?;
        let queued = RestoreSend {
            observation: row.get("observation_id")?,
            snapshot: Snapshot::queued(row)?,
            tolerance: 0,
        };
        if queued.observation != primary {
            resumes
                .entry(primary)
                .or_default()
                .push((row.get("attempts")?, queued));
            continue;
        }
        let PendingCheck::Send(snapshot) = check_pending(
            connection,
            whole,
            row.get("id")?,
            endpoint,
            PendingAt::Restore { taken_at_ms },
            &mut periods,
        )?
        else {
            continue;
        };
        let mut sends = Vec::new();
        if snapshot != queued.snapshot {
            sends.push(RestoreSend {
                observation: primary,
                snapshot,
                tolerance: 0,
            });
        }
        if queued.snapshot.timestamp_s >= first_second {
            sends.push(queued);
        }
        candidates.push(sends);
    }
    for listen in unplanned_listens(
        connection,
        whole,
        endpoint,
        listener,
        since,
        ScrobbleClockScope::OrWall,
    )? {
        candidates.push(vec![RestoreSend::unplanned(listen)]);
    }
    for sends in &mut candidates {
        if let Some(primary) = sends.first()
            && let Some(mut others) = resumes.remove(&primary.observation)
        {
            others.retain(|(attempts, other)| {
                other.snapshot.timestamp_s >= first_second
                    && (*attempts == 0 || !other.snapshot.track_changed(&primary.snapshot))
            });
            sends.extend(others.into_iter().map(|(_, send)| send));
        }
    }
    Ok(candidates)
}

/// Match as many candidates as possible, in priority order. Try free
/// imports first, in each candidate's preferred order, before moving a
/// match. An earlier candidate can change partners but never lose its match.
fn maximum_matching<K: Ord + Copy, T: Clone>(edges: &[Vec<(K, T)>]) -> BTreeMap<usize, (K, T)> {
    let mut matched_import = BTreeMap::new();

    fn augment<K: Ord + Copy, T: Clone>(
        u: usize,
        edges: &[Vec<(K, T)>],
        seen: &mut BTreeSet<K>,
        matched_import: &mut BTreeMap<K, (usize, T)>,
    ) -> bool {
        let Some(adj) = edges.get(u) else {
            return false;
        };
        for (imp, value) in adj {
            if !matched_import.contains_key(imp) && seen.insert(*imp) {
                matched_import.insert(*imp, (u, value.clone()));
                return true;
            }
        }
        for (imp, value) in adj {
            if !seen.insert(*imp) {
                continue;
            }
            if let Some((prev, _)) = matched_import.get(imp).cloned()
                && augment(prev, edges, seen, matched_import)
            {
                matched_import.insert(*imp, (u, value.clone()));
                return true;
            }
        }
        false
    }

    for u in 0..edges.len() {
        if edges.get(u).is_some_and(|adj| !adj.is_empty()) {
            let mut seen = BTreeSet::new();
            augment(u, edges, &mut seen, &mut matched_import);
        }
    }

    matched_import
        .into_iter()
        .map(|(imp, (u, value))| (u, (imp, value)))
        .collect()
}

fn restore_plays(
    candidates: &[Vec<RestoreSend>],
) -> impl Iterator<Item = (&RestoreSend, &[RestoreSend])> {
    candidates
        .iter()
        .filter_map(|sends| Some((sends.first()?, sends.as_slice())))
}

/// An import and the send it confirms, keyed by the primary observation.
type ReconcileMatches<'a> = BTreeMap<i64, (&'a RestoreImport, &'a RestoreSend)>;

/// Exact matches come before a guess based on just the artist or title.
/// Keep every existing pair covered. Then give plays the old server may
/// have sent first choice over requests that have no paired evidence yet.
fn match_exact<'a>(
    connection: &Connection,
    echoes: Vec<Echo>,
    candidates: &'a [Vec<RestoreSend>],
    by_second: &mut ImportsBySecond<'a>,
) -> Result<ReconcileMatches<'a>, Error> {
    #[derive(Clone, Copy)]
    enum Claim<'a> {
        Echo(i64, Option<i64>),
        Play(i64, &'a RestoreImport, &'a RestoreSend),
    }
    let mut edges = Vec::new();
    let mut unpaired = Vec::new();
    for echo in echoes {
        let claim = Claim::Echo(echo.delivery, echo.prior);
        let choices = echo.choices.into_iter().map(|id| (id, claim)).collect();
        if echo.prior.is_some() {
            edges.push(choices);
        } else {
            unpaired.push(choices);
        }
    }
    for (primary, sends) in restore_plays(candidates) {
        let play = primary.observation;
        let mut choices = Vec::new();
        let mut seen = BTreeSet::new();
        for send in sends {
            let snapshot = &send.snapshot;
            let mut found: Vec<_> = by_second
                .range(send.seconds())
                .flat_map(|(_, rows)| rows.iter().copied())
                .filter(|row| {
                    same_track(&snapshot.artist, &snapshot.title, &row.artist, &row.title)
                })
                .collect();
            found.sort_unstable_by_key(|row| {
                (row.seconds.abs_diff(snapshot.timestamp_s), row.observation)
            });
            for import in found {
                if seen.insert(import.observation) {
                    choices.push((import.observation, Claim::Play(play, import, send)));
                }
            }
        }
        edges.push(choices);
    }
    edges.extend(unpaired);
    // Only imports with no exact claimant may support a correction.
    if !by_second.is_empty() {
        let exact: BTreeSet<_> = edges.iter().flatten().map(|(id, _)| *id).collect();
        by_second.retain(|_, rows| {
            rows.retain(|row| !exact.contains(&row.observation));
            !rows.is_empty()
        });
    }
    let mut matched = BTreeMap::new();
    let mut changes = Vec::new();
    for (id, claim) in maximum_matching(&edges).into_values() {
        match claim {
            Claim::Echo(delivery, prior) => {
                if prior != Some(id) {
                    changes.push((delivery, id, None));
                }
            }
            Claim::Play(play, import, send) => {
                matched.insert(play, (import, send));
            }
        }
    }
    assign_imports(connection, changes)?;
    Ok(matched)
}

type ImportsBySecond<'a> = BTreeMap<i64, Vec<&'a RestoreImport>>;

/// Leave every exact match available to the sender. Even a covered
/// play can need a resumption's import if its first claim moves.
fn reserve_exact_names(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    (endpoint, listener): (i64, i64),
    choices: &mut ImportsBySecond<'_>,
) -> Result<(), Error> {
    let (Some(&first), Some(&last)) = (choices.keys().next(), choices.keys().next_back()) else {
        return Ok(());
    };
    let from = exact_window_ms(first).0;
    let to = exact_window_ms(last).1;
    let mut reserve = |second: i64, artist: &str, title: &str| {
        let (lo, hi) = exact_window_ms(second);
        for (_, rows) in choices.range_mut(lo.div_euclid(1000)..=hi.div_euclid(1000)) {
            rows.retain(|row| !same_track(artist, title, &row.artist, &row.title));
        }
    };
    // The hub dates a trusted resumption by its age at receipt. Its
    // device wall clock and the primary's start can both be far away.
    // Drive the joins from the time and continuation indexes, even on
    // a restored database without planner statistics.
    let mut played = connection.prepare_cached(&format!(
        "WITH starts(play, resumed) AS (
           SELECT id, NULL FROM play_event WHERE event_at_ms BETWEEN ?2 AND ?3
           UNION ALL
           SELECT x.play_event_id, o.id FROM history_observation o
           CROSS JOIN play_event_observation x ON x.observation_id = o.id
           WHERE o.continues_observation_uuid IS NOT NULL AND o.received_at_ms >= ?2
             AND x.joined_by = 'chain')
         SELECT resumed, pe.event_at_ms, ac.display_text AS artist,
                coalesce(ta.display_title, r.display_title) AS title
         FROM starts CROSS JOIN play_event pe ON pe.id = starts.play
         JOIN recording r ON r.id = pe.recording_id
         LEFT JOIN track ta ON ta.id = pe.track_id
         {NAME_JOINS}
         WHERE (pe.listener_id = ?1 AND pe.is_ours = 1 AND pe.counts = 1 AND pe.excluded = 0)
            OR EXISTS (SELECT 1 FROM play_event_observation part
                       CROSS JOIN history_delivery d ON d.observation_id = part.observation_id
                       WHERE part.play_event_id = pe.id AND d.endpoint_id = ?4
                         AND d.state = 'withdrawn' AND d.scrobble_observation_id IS NOT NULL)"
    ))?;
    let mut rows = played.query((listener, from, to, endpoint))?;
    while let Some(row) = rows.next()? {
        let second = match row.get("resumed")? {
            Some(id) => trusted_start(connection, whole, id)?,
            None => Some(row.get::<_, i64>("event_at_ms")?.div_euclid(1000)),
        };
        if let (Some(at), Some(artist), Some(title)) = (
            second,
            row.get::<_, Option<String>>("artist")?,
            row.get::<_, Option<String>>("title")?,
        ) {
            reserve(at, &artist, &title);
        }
    }
    let mut saved = connection.prepare_cached(
        "SELECT sent_at_s, artist, title FROM history_delivery
         WHERE endpoint_id = ?1 AND sent_at_s BETWEEN ?2 AND ?3
         UNION ALL
         SELECT sent_at_s, accepted_artist, accepted_title FROM history_delivery
         WHERE endpoint_id = ?1 AND sent_at_s BETWEEN ?2 AND ?3 AND state = 'accepted'",
    )?;
    let mut rows = saved.query((endpoint, from.div_euclid(1000), to.div_euclid(1000)))?;
    while let Some(row) = rows.next()? {
        reserve(
            row.get("sent_at_s")?,
            &row.get::<_, String>("artist")?,
            &row.get::<_, String>("title")?,
        );
    }
    Ok(())
}

/// A tentative restore match gets first choice of its import, but it
/// can yield to another start to keep two plays covered. Only the
/// current batch can commit a match. Other plays still count for ties.
fn match_corrected<'a>(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    candidates: &'a [Vec<RestoreSend>],
    mut by_second: ImportsBySecond<'a>,
    matched: &mut ReconcileMatches<'a>,
    account: (i64, i64),
    affected: Option<&BTreeSet<i64>>,
) -> Result<(), Error> {
    matched.retain(|id, _| affected.is_none_or(|batch| batch.contains(id)));
    let mut claims: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    let mut starts = BTreeMap::new();
    for (primary, sends) in restore_plays(candidates) {
        let id = primary.observation;
        let preferred = matched.get(&id).map(|(row, _)| row.observation);
        // A known play can still need an import at dispatch even if
        // only a different play arrived in this batch.
        if primary.tolerance == 0 || affected.is_none_or(|batch| batch.contains(&id)) {
            starts.insert(id, (Start::saved(id, &primary.snapshot), id, preferred));
        }
        for second in sends.iter().flat_map(RestoreSend::seconds) {
            claims.entry(second).or_default().insert(id);
        }
    }
    by_second.retain(|second, _| claims.get(second).map(BTreeSet::len) == Some(1));
    if starts.len() == matched.len() || (matched.is_empty() && by_second.is_empty()) {
        return Ok(());
    }

    let mut corrections = BTreeMap::new();
    reserve_exact_names(connection, whole, account, &mut by_second)?;
    let mut unanswered = connection.prepare_cached(
        "SELECT 1 FROM history_delivery WHERE endpoint_id = ?1 AND sent_at_s = ?2
         AND state IN ('sending', 'unknown') AND scrobble_observation_id IS NULL",
    )?;
    for (primary, sends) in restore_plays(candidates) {
        let id = primary.observation;
        if affected.is_some_and(|batch| !batch.contains(&id)) {
            continue;
        }
        for send in sends {
            let snapshot = &send.snapshot;
            let second = snapshot.timestamp_s;
            let Some(&[found]) = by_second.get(&second).map(Vec::as_slice) else {
                continue;
            };
            if send.tolerance == 0
                && !unanswered.exists((account.0, second))?
                && corrected_track(
                    &snapshot.artist,
                    &snapshot.title,
                    &found.artist,
                    &found.title,
                )
            {
                corrections.insert(id, (found, send));
                break;
            }
        }
    }
    // An exact match anywhere on the play takes precedence. A play
    // yielding its only match can still use its correction.
    let exact = match_withdrawals(connection, whole, account.0, starts, &corrections)?.new;
    corrections.retain(|id, _| !exact.contains_key(id));
    matched.extend(corrections);
    matched.retain(|id, (row, _)| {
        exact
            .get(id)
            .is_none_or(|(used, _)| *used == row.observation)
    });
    Ok(())
}

/// Lock in the largest set of exact matches before trying service
/// corrections. Every possible send of one play shares a single match.
fn reconcile(
    write: &crate::library_store::Write<'_>,
    whole: &HistorySnapshotToken,
    account: (i64, i64),
    candidates: &[Vec<RestoreSend>],
    echoes: Vec<Echo>,
    affected: Option<&BTreeSet<i64>>,
    rule: PlayRule,
) -> Result<(), Error> {
    let connection = write.connection();
    let (endpoint, _) = account;
    let bounds = candidates
        .iter()
        .flatten()
        .map(|send| send.seconds().into_inner())
        .reduce(|(lo, hi), (start, end)| (lo.min(start), hi.max(end)));
    let imports = match bounds {
        Some((lo, hi)) => reconciliation_imports(connection, whole, endpoint, lo, hi, &echoes)?,
        None => Vec::new(),
    };
    let mut by_second = ImportsBySecond::new();
    for import in &imports {
        by_second.entry(import.seconds).or_default().push(import);
    }
    let mut matched = match_exact(connection, echoes, candidates, &mut by_second)?;
    match_corrected(
        connection,
        whole,
        candidates,
        by_second,
        &mut matched,
        account,
        affected,
    )?;

    let mut touched = Vec::new();
    for (import, send) in matched.into_values() {
        touched.push(accept_restored(write, endpoint, send, import)?);
    }
    for delivery in touched {
        rederive_delivery_by(write, delivery, rule)?;
    }
    Ok(())
}

/// Record the matching snapshot, retaining a pending delivery's ID and
/// attempts or creating the delivery if it had never been planned.
fn accept_restored(
    write: &crate::library_store::Write<'_>,
    endpoint: i64,
    send: &RestoreSend,
    import: &RestoreImport,
) -> Result<i64, Error> {
    let snapshot = &send.snapshot;
    Ok(write
        .connection()
        .prepare_cached(
            "INSERT INTO history_delivery
               (observation_id, endpoint_id, state, sent_at_s, artist,
                title, album, album_artist, track_number, duration_ms,
                accepted_artist, accepted_title, created_at_ms, updated_at_ms,
                rev, detail, scrobble_observation_id)
             VALUES (?1, ?2, 'accepted', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                     ?12, ?12, ?13, ?14, ?15)
             ON CONFLICT(observation_id, endpoint_id) DO UPDATE SET
               state = 'accepted', sent_at_s = excluded.sent_at_s, artist = excluded.artist,
               title = excluded.title, album = excluded.album, album_artist = excluded.album_artist,
               track_number = excluded.track_number, duration_ms = excluded.duration_ms,
               accepted_artist = excluded.accepted_artist, accepted_title = excluded.accepted_title,
               updated_at_ms = excluded.updated_at_ms, rev = excluded.rev, detail = excluded.detail,
               scrobble_observation_id = excluded.scrobble_observation_id, next_attempt_at_ms = NULL
             WHERE state = 'pending' AND scrobble_observation_id IS NULL
             RETURNING id",
        )?
        .query_row(
            rusqlite::params![
                send.observation,
                endpoint,
                import.seconds,
                snapshot.artist,
                snapshot.title,
                snapshot.album,
                snapshot.album_artist,
                snapshot.track_number,
                snapshot.duration_ms,
                import.artist,
                import.title,
                write.now_ms(),
                write.rev(),
                RESTORED_DETAIL,
                import.observation,
            ],
            |row| row.get(0),
        )?)
}

/// Records a bounded post-restore reconciliation window for `account` so late
/// satellite listens or deferred local outbox listens arriving after
/// `release_hold` still reconcile against already-imported scrobbles, and
/// prunes any expired windows.
fn record_restored_window(
    write: &crate::library_store::Write<'_>,
    account: Id,
    taken_at_ms: i64,
) -> Result<(), Error> {
    let connection = write.connection();
    let now = write.now_ms();
    let key = restored_key(account);
    let existing: Option<RestoredWindowSetting> = setting(connection, &key)?;
    let (taken_at_ms, reconciled_at_ms) = existing.map_or((taken_at_ms, now), |prev| {
        (
            prev.taken_at_ms.min(taken_at_ms),
            prev.reconciled_at_ms.max(now),
        )
    });
    upsert_setting(
        connection,
        &key,
        &RestoredWindowSetting {
            taken_at_ms,
            reconciled_at_ms,
        },
        write.rev(),
    )?;
    prune_expired_restored_windows(connection, now)?;
    Ok(())
}

/// When the account's last backup restore was reconciled, while its window
/// is kept.
fn restored_at(connection: &Connection, account: Id) -> Result<Option<i64>, Error> {
    Ok(
        setting::<RestoredWindowSetting>(connection, &restored_key(account))?
            .map(|w| w.reconciled_at_ms),
    )
}

/// Takes back every mark to send an `unknown` delivery again, to the account
/// of `endpoint` or to all, as of a restore: the server the library is
/// restored from may have sent it since. Another import has to show that it
/// is missing.
fn unmark_restored(
    connection: &Connection,
    endpoint: Option<i64>,
    now_ms: i64,
    rev: i64,
) -> Result<(), Error> {
    connection.execute(
        "UPDATE history_delivery
         SET detail = 'the library was restored before it was sent again',
             next_attempt_at_ms = NULL, updated_at_ms = ?2, rev = ?3
         WHERE state = 'unknown' AND detail = ?4 AND (?1 IS NULL OR endpoint_id = ?1)",
        (endpoint, now_ms, rev, SEND_AGAIN),
    )?;
    Ok(())
}

fn prune_expired_restored_windows(connection: &Connection, now_ms: i64) -> Result<(), Error> {
    let cutoff = now_ms.saturating_sub(SEND_WITHIN_MS);
    let mut del = connection.prepare_cached("DELETE FROM library_setting WHERE key = ?1")?;
    for (key, parsed) in
        settings_in::<RestoredWindowSetting>(connection, RESTORED_PREFIX, RESTORED_PREFIX_END)?
    {
        if parsed.reconciled_at_ms < cutoff {
            del.execute([&key])?;
        }
    }
    Ok(())
}

/// Reconciles one newly ingested listen against any active post-restore window.
pub(crate) fn reconcile_late_listen(
    write: &crate::library_store::Write<'_>,
    observation: i64,
    rule: PlayRule,
) -> Result<(), Error> {
    reconcile_late_listens(write, &[observation], rule)
}

/// Reconciles a batch of newly ingested listens or lines of a player's log
/// against any active post-restore window (for satellites reconnecting,
/// deferred local outbox rows, or a device log read after `release_hold`).
/// Runs inside the ingest transaction before `plan_deliveries` can observe the
/// plays, matching via exact second (with `server_wall` tolerance) and
/// exact-second service-corrected names.
pub(crate) fn reconcile_late_listens(
    write: &crate::library_store::Write<'_>,
    observations: &[i64],
    rule: PlayRule,
) -> Result<(), Error> {
    if observations.is_empty() {
        return Ok(());
    }
    reconcile_windows(write, Late::Read(observations), rule)
}

/// A restore can roll back the switch that allowed the old server to
/// scrobble. Check the player's log as a batch when it becomes enabled.
#[cfg(feature = "portable-sync")]
pub fn reconcile_enabled_player(
    write: &crate::library_store::Write<'_>,
    device: i64,
) -> Result<(), Error> {
    reconcile_windows(write, Late::Enabled(device), PlayRule::CURRENT)
}

enum Late<'a> {
    Read(&'a [i64]),
    #[cfg(feature = "portable-sync")]
    Enabled(i64),
}

fn reconcile_windows(
    write: &crate::library_store::Write<'_>,
    batch: Late<'_>,
    rule: PlayRule,
) -> Result<(), Error> {
    let connection = write.connection();
    let windows =
        settings_in::<RestoredWindowSetting>(connection, RESTORED_PREFIX, RESTORED_PREFIX_END)?;
    if windows.is_empty() {
        return Ok(());
    }
    let now = write.now_ms();
    let cutoff = now.saturating_sub(SEND_WITHIN_MS);
    let mut had_expired = false;
    for (key, window) in windows {
        let (taken_at_ms, reconciled_at_ms) = (window.taken_at_ms, window.reconciled_at_ms);
        if reconciled_at_ms < cutoff {
            had_expired = true;
            continue;
        }
        let Some(suffix) = key.strip_prefix(RESTORED_PREFIX) else {
            continue;
        };
        let Ok(account) = suffix.parse::<Id>() else {
            continue;
        };
        // If a newer backup hold is active for this account, wait for its
        // `release_hold` instead of reconciling prematurely.
        if held_of(connection, account)?.is_some() {
            continue;
        }
        let Ok((endpoint, listener)) = endpoint_of(connection, account) else {
            continue;
        };
        // Never reconcile against plays a rebuild has half derived.
        let whole = HistorySnapshotToken::take(connection)?;
        let min_at_ms = taken_at_ms.saturating_sub(SEND_WITHIN_MS);
        let mut affected = BTreeSet::new();
        let primaries = "SELECT p.observation_id FROM play_event pe
                         JOIN play_event_observation p
                           ON p.play_event_id = pe.id AND p.role = 'primary'
                         WHERE pe.listener_id = ?1 AND pe.event_at_ms BETWEEN ?2 AND ?3";
        match batch {
            Late::Read(observations) => {
                let mut statement = connection.prepare_cached(&format!(
                    "{primaries} AND pe.id IN (SELECT play_event_id FROM play_event_observation
                                               WHERE observation_id = ?4)"
                ))?;
                for observation in observations {
                    if let Some(primary) = statement
                        .query_row(
                            (listener, min_at_ms, reconciled_at_ms, observation),
                            |row| row.get(0),
                        )
                        .optional()?
                    {
                        affected.insert(primary);
                    }
                }
            }
            #[cfg(feature = "portable-sync")]
            Late::Enabled(device) => {
                let mut statement = connection.prepare_cached(&format!(
                    "{primaries} AND p.observation_id IN
                        (SELECT o.id FROM history_observation o
                         JOIN device t ON t.endpoint_id = o.endpoint_id WHERE t.id = ?4)"
                ))?;
                affected = statement
                    .query_map((listener, min_at_ms, reconciled_at_ms, device), |row| {
                        row.get(0)
                    })?
                    .collect::<Result<_, _>>()?;
            }
        }
        if affected.is_empty() {
            continue;
        }
        let candidates = restore_candidates(connection, &whole, endpoint, listener, taken_at_ms)?;
        reconcile(
            write,
            &whole,
            (endpoint, listener),
            &candidates,
            Vec::new(),
            Some(&affected),
            rule,
        )?;
    }
    if had_expired {
        prune_expired_restored_windows(connection, now)?;
    }
    Ok(())
}

impl crate::History<'_> {
    /// Whether scrobbling for `account` is held back until an import has run
    /// for that account, as it is in a library restored from a backup.
    pub fn held_for_import(&self, account: Id) -> Result<Option<Held>, Error> {
        self.read(move |connection| held_of(connection, account))
    }

    /// Whether any account's scrobbling is held back until an import has run.
    pub fn any_held_for_import(&self) -> Result<Option<Held>, Error> {
        self.read(any_held)
    }

    /// At start: every account held in a library restored from a backup is
    /// stamped as held from now on, if it was not already.
    ///
    /// Returns the hold relevant to this startup: if `active_account` is
    /// `Some`, that account's hold (if still active); if `active_account` is
    /// `None`, the earliest hold only when this open newly stamped a hold.
    /// That keeps dormant holds on unused accounts persisted without
    /// reporting a restore on every subsequent start.
    pub fn opened_restored(&self, active_account: Option<Id>) -> Result<Option<Held>, Error> {
        let needs_write = self
            .any_held_for_import()?
            .is_some_and(|held| held.since_ms.is_none());
        if needs_write {
            self.write(
                WriteRequest {
                    method: DELIVERY_METHOD,
                    command: None,
                    client: None,
                }
                .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
                |write| {
                    let connection = write.connection();
                    let now = write.now_ms();
                    for (key, mut hold) in
                        settings_in::<HoldSetting>(connection, HELD_PREFIX, HELD_PREFIX_END)?
                    {
                        if hold.held.since_ms.is_none() {
                            hold.first_revision = Some(hold.revision(connection, &key)?);
                            hold.held.since_ms = Some(now);
                            upsert_setting(connection, &key, &hold, write.rev())?;
                        }
                    }
                    Ok(String::new())
                },
            )?;
        }
        match active_account {
            Some(account) => self.held_for_import(account),
            None if needs_write => self.any_held_for_import(),
            None => Ok(None),
        }
    }

    /// An import from `account` has run and brought back what the service
    /// has: scrobbling for `account` is held back no longer (other accounts'
    /// holds stay untouched). Pending and unplanned plays within `SEND_WITHIN_MS`
    /// of the backup compete with returning echoes for the same imports.
    /// Only after all exact matches do we consider a possible name correction.
    /// A bounded post-restore window is kept so late-arriving satellite
    /// or deferred outbox listens still reconcile on ingest. Returns whether
    /// `account` was held.
    pub fn release_hold(&self, account: Id) -> Result<bool, Error> {
        self.release_hold_with(account, None)
    }

    /// As [`release_hold`](Self::release_hold), checking `cancel` inside
    /// `BEGIN IMMEDIATE` before any mutation.
    pub fn release_hold_guarded(
        &self,
        account: Id,
        cancel: crate::JobCancel,
    ) -> Result<bool, Error> {
        self.release_hold_with(account, Some(cancel))
    }

    fn release_hold_with(
        &self,
        account: Id,
        cancel: Option<crate::JobCancel>,
    ) -> Result<bool, Error> {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        if self.held_for_import(account)?.is_none() {
            return Ok(false);
        }
        let written = self.write_guarded(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            cancel,
            move |write| {
                // Never reconcile against plays a rebuild has half derived:
                // the hold stays until it can.
                let whole = HistorySnapshotToken::take(write.connection())?;
                let connection = write.connection();
                let key = held_key(account);
                let Some(hold) = setting::<HoldSetting>(connection, &key)? else {
                    return Ok("0".to_owned());
                };
                let since = hold.revision(connection, &key)?;
                let held = hold.held;
                let (endpoint, listener) = endpoint_of(connection, account)?;
                unmark_restored(connection, Some(endpoint), write.now_ms(), write.rev())?;

                let candidates =
                    restore_candidates(connection, &whole, endpoint, listener, held.taken_at_ms)?;
                reconcile(
                    write,
                    &whole,
                    (endpoint, listener),
                    &candidates,
                    held_echoes(write, endpoint, since)?,
                    None,
                    PlayRule::CURRENT,
                )?;

                connection.execute("DELETE FROM library_setting WHERE key = ?1", [key])?;
                record_restored_window(write, account, held.taken_at_ms)?;
                Ok("1".to_owned())
            },
        )?;
        Ok(written.result_json == "1")
    }
}

fn due_rows(connection: &Connection, rows: &[i64]) -> Result<Vec<Due>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT id, artist, title, album, album_artist, track_number, duration_ms,
                sent_at_s
         FROM history_delivery WHERE id = ?1",
    )?;
    rows.iter()
        .map(|row| {
            Ok(statement.query_row([row], |row| {
                Ok(Due {
                    delivery: row.get(0)?,
                    artist: row.get(1)?,
                    title: row.get(2)?,
                    album: row.get(3)?,
                    album_artist: row.get(4)?,
                    track_number: row.get(5)?,
                    duration_ms: row.get(6)?,
                    timestamp_s: row.get(7)?,
                })
            })?)
        })
        .collect()
}
