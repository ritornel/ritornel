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
//! with why, and is never sent. Because it is recorded before it
//! is sent, its echo, when the import brings it back, is matched to it
//! exactly (`history_store::echo_candidates`).
//!
//! Eligible to scrobble: counted, dated, a trusted clock, `observed`, not
//! excluded, with no observation from that same account, and recent enough
//! for the service to take it. A listen's clock is trusted when it is dated
//! by its age. A line's is when its time is within what the hub knows, the
//! player's clock did not disagree at the read that brought it in (either no
//! clock was exposed or it agreed), and the player's own scrobbling is on.
//! The rule is its own, pinned to the service's, and equals play rule 1 today
//! because a play counts by that rule.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_store::sql_row::{SelectSpec, scalar};
use ritornel_store::{InvalidationSet, WriteScope, sql_row};
use rusqlite::{Connection, OptionalExtension};

use ritornel_domain::history::{
    ClockBasis, DeviceClockCheck, DeviceReadClock, EvidenceClass, LogClock, PlayRule,
    ScrobbleClockScope, ScrobbleEligibilityInput, ScrobbleIneligibleReason, TimeZonePeriod,
    device_read_clock_check, scrobble_eligibility,
};
use ritornel_domain::key::ListenerKey;
use ritornel_domain::scrobble::{corrected_track, same_track};
use ritornel_source::Span;

use crate::history_store::{rederive_delivery, rederive_delivery_by};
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

/// What a settled delivery's row is set to: its state, typed reason code,
/// the names the service took, its code, its detail and when it is next due.
type Columns<'a> = (
    &'a str,
    Option<&'a str>,
    Option<(&'a str, &'a str)>,
    Option<i64>,
    Option<&'a str>,
    Option<i64>,
);

/// Schema-checked `history_delivery.reason_code` values.
pub(crate) mod reason {
    pub(crate) const SERVICE_ACCEPTED: &str = "service_accepted";
    pub(crate) const ECHO_IMPORTED: &str = "echo_imported";
    pub(crate) const RESTORED: &str = "restored";
    pub(crate) const UNANSWERED: &str = "unanswered";
    pub(crate) const ABANDONED: &str = "abandoned";
    pub(crate) const SEND_AGAIN: &str = "send_again";
    pub(crate) const RESEND_BLOCKED: &str = "resend_blocked";
    pub(crate) const RESTORED_UNMARKED: &str = "restored_unmarked";
    pub(crate) const ALREADY_SCROBBLED: &str = "already_scrobbled";
    pub(crate) const SUPERSEDED: &str = "superseded";
    pub(crate) const INELIGIBLE: &str = "ineligible";
}

/// SQL predicate matching a sibling `history_delivery` row (`other`) that
/// already covers the same play on the same endpoint (active/settled send or
/// external-player withdrawal).
const SIBLING_COVERS_PLAY: &str =
    "(other.state NOT IN ('pending', 'withdrawn') OR other.reason_code = 'already_scrobbled')";

sql_row! {
    struct ScrobbleRow {
        id: i64 = "o.id",
        played_at_ms: i64 = "o.played_at_ms",
        record: String = "o.record",
    }
}

sql_row! {
    struct NearScrobbleRow {
        id: i64 = "o.id",
        played_at_ms: i64 = "o.played_at_ms",
        record: String = "o.record",
        excluded: bool = "EXISTS (\
             SELECT 1 FROM play_event_observation x \
             JOIN play_event pe ON pe.id = x.play_event_id \
             WHERE x.observation_id = o.id AND pe.excluded = 1)",
    }
}

sql_row! {
    struct DeliverySnapshotRow {
        artist: String,
        title: String,
        sent_at_s: i64,
    }
}

sql_row! {
    struct UnknownDeliveryRow {
        delivery: i64 = "id",
        second: i64 = "sent_at_s",
        waiting: bool = "coalesce(reason_code, '') = ?2",
        settled_at_ms: i64 = "updated_at_ms",
    }
}

sql_row! {
    struct DueCandidateRow {
        id: i64,
        again: bool = "state = 'unknown'",
    }
}

sql_row! {
    struct EchoDeliveryRow {
        artist: String = "d.artist",
        title: String = "d.title",
        play_event_id: Option<i64> = "(SELECT mine.play_event_id \
             FROM play_event_observation mine \
             WHERE mine.observation_id = d.observation_id LIMIT 1)",
        sibling_owns_echo: bool = "EXISTS (\
             SELECT 1 FROM play_event_observation mine \
             JOIN play_event_observation y ON y.play_event_id = mine.play_event_id \
             JOIN history_delivery other ON other.observation_id = y.observation_id \
             WHERE mine.observation_id = d.observation_id AND other.id <> d.id \
               AND other.endpoint_id = ?2 AND other.sent_at_s = d.sent_at_s \
               AND other.state IN ('sending', 'accepted'))",
    }
}

sql_row! {
    struct AcceptedDeliveryRow {
        artist: String = "d.artist",
        title: String = "d.title",
        accepted_artist: String = "d.accepted_artist",
        accepted_title: String = "d.accepted_title",
    }
}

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
    /// Human-readable detail when a play is not sent because the account has
    /// it from another player (`reason_code = 'already_scrobbled'`).
    const ALREADY_SCROBBLED: &str = "the account already has this play from another player";
}

test_helper! {
    /// Human-readable detail when an `unknown` delivery waits to be sent again
    /// (`reason_code = 'send_again'`).
    const SEND_AGAIN: &str = "an import found that the service does not have it";
}

/// Human-readable detail when an `unknown` delivery is confirmed by its
/// returning echo (`reason_code = 'echo_imported'`).
const ECHO_IMPORTED: &str = "an import brought it back from the service";

/// Returns the observation ID of an unpaired, active `scrobble_import` of this
/// track on `endpoint` within a second of `seconds` that is not an echo of a
/// play recorded here.
///
/// Matched by normalized artist and title, as an echo is. An import that is
/// excluded (such as a `shifted_read` duplicate), already paired to any
/// `history_delivery` row, or already part of a play recorded here says
/// nothing of another play. Under Ritornel's single-listener Last.fm usage
/// model, this is a plain deterministic lookup (closest second first) rather
/// than a twin-splitting bipartite matcher.
fn already_scrobbled(
    connection: &Connection,
    _: &HistorySnapshotToken,
    endpoint: i64,
    seconds: i64,
    artist: &str,
    title: &str,
) -> Result<Option<i64>, Error> {
    let lo_ms = seconds.saturating_sub(1).saturating_mul(1000);
    let hi_ms = seconds
        .saturating_add(1)
        .saturating_mul(1000)
        .saturating_add(999);
    let target_ms = seconds.saturating_mul(1000);
    let rows = ScrobbleRow::query_all(
        connection,
        "FROM history_observation o
         WHERE o.kind = 'scrobble_import' AND o.endpoint_id = ?1
           AND o.played_at_ms BETWEEN ?2 AND ?3
           AND NOT EXISTS (
             SELECT 1 FROM history_delivery paired
             WHERE paired.scrobble_observation_id = o.id
           )
           AND NOT EXISTS (
             SELECT 1 FROM play_event_observation x
             JOIN play_event pe ON pe.id = x.play_event_id
             WHERE x.observation_id = o.id
               AND (pe.excluded = 1 OR pe.is_ours = 1)
           )
         ORDER BY abs(o.played_at_ms - ?4), o.played_at_ms, o.id",
        (endpoint, lo_ms, hi_ms, target_ms),
    )?;
    for row in rows {
        let theirs: ScrobbleRecord = serde_json::from_str(&row.record)?;
        if same_track(artist, title, &theirs.artist, &theirs.title) {
            return Ok(Some(row.id));
        }
    }
    Ok(None)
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
    /// earlier send attempt): withdraw it with `(reason_code, detail)` and
    /// never send.
    Withdraw(&'static str, &'static str),
    /// The account already has its play from another player, paired to
    /// `scrobble_observation_id`, under the checked `(timestamp_s, artist, title)`
    /// (current play metadata when `attempts == 0`, stored snapshot otherwise).
    Scrobbled {
        scrobble_observation_id: i64,
        timestamp_s: i64,
        artist: String,
        title: String,
    },
    /// Eligible to send at `timestamp_s` with the queued snapshot as stored.
    Send { timestamp_s: i64 },
    /// Eligible to send after refreshing the never-attempted delivery's stored
    /// snapshot in place.
    Refresh(Snapshot),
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

/// Checks a delivery about to be sent, a pending one or an unknown one, against
/// its play as it is now, its age against what Last.fm takes, and `from_ms`,
/// the time scrobbling was last turned on.
///
/// When metadata changed before any send attempt (`attempts == 0`), the
/// delivery is refreshed in place instead of withdrawn so edits never drop
/// unsent plays; once an attempt has been made (`attempts > 0`), changed
/// track names (`artist`, `title`, `album`, `album_artist`, `track_number`)
/// still withdraw the delivery so a play whose prior attempt may have reached
/// the service is never re-sent under different track metadata.
fn check_pending(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    delivery: i64,
    endpoint: i64,
    from_ms: i64,
    now_ms: i64,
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
        sent_from_another: bool,
    }
    let play: Option<PlayNow> = connection
        .prepare_cached(&format!(
            "SELECT {ELIGIBLE_COLS}, {NAMES}, pe.track_duration_ms,
                    EXISTS (SELECT 1 FROM play_event_observation x
                            JOIN history_observation xo ON xo.id = x.observation_id
                            WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?2),
                    EXISTS (SELECT 1 FROM history_delivery other
                            JOIN play_event_observation y ON y.observation_id = other.observation_id
                            WHERE y.play_event_id = pe.id AND other.endpoint_id = ?2
                              AND other.id <> d.id
                              AND {SIBLING_COVERS_PLAY})
             FROM history_delivery d
             JOIN play_event_observation peo
               ON peo.observation_id = d.observation_id AND peo.role = 'primary'
             JOIN play_event pe ON pe.id = peo.play_event_id
             JOIN history_observation o ON o.id = d.observation_id
             {ELIGIBLE_JOINS}
             LEFT JOIN recording r ON r.id = pe.recording_id
             LEFT JOIN track ta ON ta.id = pe.track_id
             {NAME_JOINS}
             WHERE d.id = ?1",
        ))?
        .query_row((delivery, endpoint), |row| {
            Ok(PlayNow {
                elig: EligiblePlay::read(row, 0)?,
                title: row.get(14)?,
                artist: row.get(15)?,
                album: row.get(16)?,
                album_artist: row.get(17)?,
                track_number: row.get(18)?,
                duration_ms: row.get(19)?,
                account_has_it: row.get(20)?,
                sent_from_another: row.get(21)?,
            })
        })
        .optional()?;
    struct Queued {
        attempts: i64,
        snapshot: Snapshot,
    }
    let queued = connection
        .prepare_cached(
            "SELECT attempts, sent_at_s, artist, title, album, album_artist,
                    track_number, duration_ms
             FROM history_delivery WHERE id = ?1",
        )?
        .query_row([delivery], |row| {
            Ok(Queued {
                attempts: row.get(0)?,
                snapshot: Snapshot {
                    timestamp_s: row.get(1)?,
                    artist: row.get(2)?,
                    title: row.get(3)?,
                    album: row.get(4)?,
                    album_artist: row.get(5)?,
                    track_number: row.get(6)?,
                    duration_ms: row.get(7)?,
                },
            })
        })?;
    let Some(play) = play else {
        let in_play: bool = connection
            .prepare_cached(
                "SELECT EXISTS (
                   SELECT 1 FROM play_event_observation peo
                   JOIN history_delivery d ON d.observation_id = peo.observation_id
                   WHERE d.id = ?1
                 )",
            )?
            .query_row([delivery], scalar)?;
        let code = if in_play {
            reason::SUPERSEDED
        } else {
            reason::INELIGIBLE
        };
        return Ok(PendingCheck::Withdraw(
            code,
            "its play is no longer derived from this listen",
        ));
    };
    let mut periods = None;
    let has_names = play.artist.is_some() && play.title.is_some();
    let at = match play.elig.check(
        connection,
        &mut periods,
        has_names,
        ScrobbleClockScope::Trusted,
    )? {
        Ok(at) => at,
        Err(reason_err) => {
            return Ok(PendingCheck::Withdraw(
                reason::INELIGIBLE,
                match reason_err {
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
                    ScrobbleIneligibleReason::Unbound => {
                        "its play is no longer bound to a recording"
                    }
                    ScrobbleIneligibleReason::MissingNames => "its play lacks artist or title",
                },
            ));
        }
    };
    if play.account_has_it {
        return Ok(PendingCheck::Withdraw(
            reason::SUPERSEDED,
            "the account already has this play",
        ));
    }
    if play.sent_from_another {
        return Ok(PendingCheck::Withdraw(
            reason::SUPERSEDED,
            "its play was sent from another of its listens",
        ));
    }
    let play_seconds = at.div_euclid(1000);
    let names_changed = play.artist.as_deref() != Some(queued.snapshot.artist.as_str())
        || play.title.as_deref() != Some(queued.snapshot.title.as_str())
        || play.album != queued.snapshot.album
        || play.album_artist != queued.snapshot.album_artist
        || play.track_number != queued.snapshot.track_number;
    if queued.attempts > 0 && names_changed {
        return Ok(PendingCheck::Withdraw(
            reason::INELIGIBLE,
            "its play's track changed since it was queued",
        ));
    }
    // What is sent again keeps the second it was first sent at, which a zone
    // set since may have moved its play from: that second is then held to the
    // same bounds as its play is. A play still in that second says when in it.
    let sent_at = if queued.attempts > 0 && queued.snapshot.timestamp_s != play_seconds {
        at.min(queued.snapshot.timestamp_s.saturating_mul(1000))
    } else {
        at
    };
    if sent_at < now_ms - SEND_WITHIN_MS {
        return Ok(PendingCheck::Withdraw(
            reason::INELIGIBLE,
            "its play is too old for Last.fm to take",
        ));
    }
    if sent_at < from_ms {
        return Ok(PendingCheck::Withdraw(
            reason::INELIGIBLE,
            "its play is from before scrobbling was turned on",
        ));
    }
    let current = if queued.attempts == 0 {
        let Some(current) = (match (play.artist, play.title) {
            (Some(artist), Some(title)) => Some(Snapshot {
                timestamp_s: play_seconds,
                artist,
                title,
                album: play.album,
                album_artist: play.album_artist,
                track_number: play.track_number,
                duration_ms: play.duration_ms,
            }),
            _ => None,
        }) else {
            return Ok(PendingCheck::Withdraw(
                reason::INELIGIBLE,
                "its play's track changed since it was queued",
            ));
        };
        Some(current)
    } else {
        None
    };
    // Only a play still eligible to send can claim another player's scrobble.
    let check = current.as_ref().unwrap_or(&queued.snapshot);
    if let Some(scrobble_observation_id) = already_scrobbled(
        connection,
        whole,
        endpoint,
        check.timestamp_s,
        &check.artist,
        &check.title,
    )? {
        return Ok(PendingCheck::Scrobbled {
            scrobble_observation_id,
            timestamp_s: check.timestamp_s,
            artist: check.artist.clone(),
            title: check.title.clone(),
        });
    }
    if let Some(current) = current
        && current != queued.snapshot
    {
        return Ok(PendingCheck::Refresh(current));
    }
    Ok(PendingCheck::Send {
        timestamp_s: queued.snapshot.timestamp_s,
    })
}

/// Why an `unknown` delivery is not sent again, or `None` when it may be: its
/// play is still one to send, and no scrobble of the account's can be it.
/// Stricter than what a first send asks, as it may have arrived: an import
/// in its second that is not owned by an accepted delivery, under whatever
/// names, may be it with the names the service corrected, and one of its
/// track a second either side may be it too, even one paired to a withdrawn
/// play.
fn not_sent_again(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    delivery: i64,
    endpoint: i64,
    from_ms: i64,
    now_ms: i64,
    claimed: &BTreeSet<i64>,
) -> Result<Option<&'static str>, Error> {
    if let PendingCheck::Withdraw(_, detail) =
        check_pending(connection, whole, delivery, endpoint, from_ms, now_ms)?
    {
        return Ok(Some(detail));
    }
    let DeliverySnapshotRow {
        artist,
        title,
        sent_at_s: seconds,
    } = DeliverySnapshotRow::query_one(
        connection,
        "FROM history_delivery WHERE id = ?1",
        [delivery],
    )?;
    let exact_lo = seconds.saturating_mul(1000);
    let exact_hi = exact_lo.saturating_add(999);
    let near_lo = seconds.saturating_sub(1).saturating_mul(1000);
    let near_hi = seconds
        .saturating_add(1)
        .saturating_mul(1000)
        .saturating_add(999);
    let rows = NearScrobbleRow::query_all(
        connection,
        "FROM history_observation o
         WHERE o.kind = 'scrobble_import' AND o.endpoint_id = ?1
           AND o.played_at_ms BETWEEN ?2 AND ?3
           AND NOT EXISTS (
             SELECT 1 FROM history_delivery paired
             WHERE paired.scrobble_observation_id = o.id
               AND paired.state = 'accepted'
           )
           AND (
             EXISTS (
               SELECT 1 FROM history_delivery paired
               WHERE paired.scrobble_observation_id = o.id
                 AND paired.state = 'withdrawn'
             )
             OR NOT EXISTS (
               SELECT 1 FROM play_event_observation x
               JOIN play_event pe ON pe.id = x.play_event_id
               WHERE x.observation_id = o.id AND pe.is_ours = 1
             )
           )
         ORDER BY o.played_at_ms, o.id",
        (endpoint, near_lo, near_hi),
    )?;
    for row in rows {
        if claimed.contains(&row.id) {
            continue;
        }
        if (exact_lo..=exact_hi).contains(&row.played_at_ms) {
            return Ok(Some("the account has a scrobble that may be this play"));
        }
        if !row.excluded {
            let theirs: ScrobbleRecord = serde_json::from_str(&row.record)?;
            if same_track(&artist, &title, &theirs.artist, &theirs.title) {
                return Ok(Some("the account has a scrobble that may be this play"));
            }
        }
    }
    Ok(None)
}

/// What an import comes to for one `unknown` delivery.
enum Rechecked {
    /// The service has it, under this paired import and names.
    Accepted {
        scrobble_observation_id: i64,
        artist: String,
        title: String,
    },
    /// The service does not have it: it is sent again.
    SendAgain,
    /// It was to be sent again and is not any more, for this reason.
    Kept(&'static str),
}

/// Whether an account's plays are sent now.
#[derive(Clone, Copy)]
enum Sends {
    /// Not until an import has run, after a backup restore.
    Held,
    /// No: scrobbling is off, the session was refused, or the account is not
    /// the one signed in.
    Off,
    /// Those played from then on.
    From(i64),
}

/// What the import that read `read` whole comes to for the account's
/// `unknown` deliveries, those it changes alone. One with its echo in its
/// play has been accepted, one echo standing for one delivery. One with none
/// is to be sent again when the import shows that the service does not have
/// it: `read` covers its second and ends, where the import began, at least
/// [`RECHECK_AFTER_MS`] after it ended unknown, and after `restored_ms`, when
/// the library's last restore was reconciled: the server restored from may
/// have sent it until it went. With no `read` nothing is shown.
fn recheck(
    connection: &Connection,
    whole: &HistorySnapshotToken,
    endpoint: i64,
    read: Option<Span>,
    sends: Sends,
    restored_ms: Option<i64>,
    now_ms: i64,
) -> Result<Vec<(i64, Rechecked)>, Error> {
    let unknown = UnknownDeliveryRow::query_all(
        connection,
        "FROM history_delivery WHERE endpoint_id = ?1 AND state = 'unknown'
         ORDER BY sent_at_s, id",
        (endpoint, reason::SEND_AGAIN),
    )?;
    let mut claimed = BTreeSet::new();
    let mut found = Vec::new();
    for UnknownDeliveryRow {
        delivery,
        second,
        waiting,
        settled_at_ms,
    } in unknown
    {
        if let Some((import, artist, title)) =
            echo_of(connection, whole, delivery, endpoint, second, &claimed)?
        {
            claimed.insert(import);
            found.push((
                delivery,
                Rechecked::Accepted {
                    scrobble_observation_id: import,
                    artist,
                    title,
                },
            ));
            continue;
        }
        let from_ms = match sends {
            Sends::From(from_ms) => from_ms,
            Sends::Off if waiting => {
                found.push((
                    delivery,
                    Rechecked::Kept("scrobbling was off, or needed a new sign-in"),
                ));
                continue;
            }
            Sends::Off | Sends::Held => continue,
        };
        let since = restored_ms.map_or(settled_at_ms, |at| at.max(settled_at_ms));
        let shown = read.is_some_and(|read| {
            (read.from_ms..read.to_ms).contains(&second.saturating_mul(1000))
                && since <= read.to_ms.saturating_sub(RECHECK_AFTER_MS)
        });
        if !waiting && !shown {
            continue;
        }
        match not_sent_again(
            connection, whole, delivery, endpoint, from_ms, now_ms, &claimed,
        )? {
            Some(why) if waiting => found.push((delivery, Rechecked::Kept(why))),
            None if !waiting => found.push((delivery, Rechecked::SendAgain)),
            Some(_) | None => {}
        }
    }
    Ok(found)
}

/// The unpaired, active import of `second` on `endpoint` matching `delivery`'s
/// track and not in `claimed`, and the names it has: none when another
/// delivery of that play, sent at that second, may own the echo, or when an
/// unpaired `accepted` delivery on another play at that second still lacks an
/// echo of its own.
fn echo_of(
    connection: &Connection,
    _: &HistorySnapshotToken,
    delivery: i64,
    endpoint: i64,
    second: i64,
    claimed: &BTreeSet<i64>,
) -> Result<Option<(i64, String, String)>, Error> {
    let Some(info) = EchoDeliveryRow::query_optional(
        connection,
        "FROM history_delivery d WHERE d.id = ?1",
        (delivery, endpoint),
    )?
    else {
        return Ok(None);
    };
    let Some(play_event_id) = info.play_event_id else {
        return Ok(None);
    };
    if info.sibling_owns_echo {
        return Ok(None);
    }
    let at_ms = second.saturating_mul(1000);
    let rows = ScrobbleRow::query_all(
        connection,
        "FROM history_observation o
         WHERE o.kind = 'scrobble_import' AND o.endpoint_id = ?1
           AND o.played_at_ms = ?2
           AND NOT EXISTS (
             SELECT 1 FROM history_delivery paired
             WHERE paired.scrobble_observation_id = o.id
           )
           AND NOT EXISTS (
             SELECT 1 FROM play_event_observation x
             JOIN play_event pe ON pe.id = x.play_event_id
             WHERE x.observation_id = o.id
               AND ((pe.is_ours = 1 AND x.play_event_id <> ?3)
                    OR (pe.is_ours = 0 AND pe.excluded = 1))
           )
         ORDER BY CASE
           WHEN EXISTS (
             SELECT 1 FROM play_event_observation x
             WHERE x.observation_id = o.id AND x.play_event_id = ?3
           ) THEN 0 ELSE 1
         END, o.id",
        (endpoint, at_ms, play_event_id),
    )?;
    let mut matching = Vec::new();
    for row in rows {
        if claimed.contains(&row.id) {
            continue;
        }
        let record: ScrobbleRecord = serde_json::from_str(&row.record)?;
        if same_track(&info.artist, &info.title, &record.artist, &record.title)
            && !contested_by_legacy_withdrawal(
                connection,
                endpoint,
                second,
                &record.artist,
                &record.title,
            )?
        {
            matching.push((row.id, record.artist, record.title));
        }
    }
    if matching.is_empty() {
        return Ok(None);
    }
    // Fail safe if any other unpaired accepted delivery of the same track
    // exists in this exact second without its own echo.
    let contested_by_accepted = AcceptedDeliveryRow::query_all(
        connection,
        "FROM history_delivery d
         WHERE d.endpoint_id = ?1 AND d.sent_at_s = ?2
           AND d.state = 'accepted' AND d.scrobble_observation_id IS NULL
           AND d.id <> ?3
           AND NOT EXISTS (
             SELECT 1 FROM play_event_observation mine
             WHERE mine.observation_id = d.observation_id
               AND mine.play_event_id = ?4
           )
           AND NOT EXISTS (
             SELECT 1 FROM play_event_observation mine
             JOIN play_event_observation theirs ON theirs.play_event_id = mine.play_event_id
             JOIN history_observation o ON o.id = theirs.observation_id
             WHERE mine.observation_id = d.observation_id
               AND o.kind = 'scrobble_import' AND o.endpoint_id = ?1
               AND o.played_at_ms = ?5
           )",
        (endpoint, second, delivery, play_event_id, at_ms),
    )?
    .into_iter()
    .any(|other| {
        same_track(&info.artist, &info.title, &other.artist, &other.title)
            || same_track(
                &info.artist,
                &info.title,
                &other.accepted_artist,
                &other.accepted_title,
            )
    });
    if contested_by_accepted {
        return Ok(None);
    }
    Ok(matching.into_iter().next())
}

/// Whether an unpaired legacy `already_scrobbled` withdrawal (left with
/// `scrobble_observation_id IS NULL` by migration) for the same track sits
/// within 1 second of `seconds`. Such an import stays ambiguous rather than
/// confirming or accepting another delivery.
fn contested_by_legacy_withdrawal(
    connection: &Connection,
    endpoint: i64,
    seconds: i64,
    artist: &str,
    title: &str,
) -> Result<bool, Error> {
    let rows = DeliverySnapshotRow::query_all(
        connection,
        "FROM history_delivery
         WHERE endpoint_id = ?1 AND state = 'withdrawn'
           AND reason_code = ?2 AND scrobble_observation_id IS NULL
           AND sent_at_s BETWEEN ?3 AND ?4",
        (
            endpoint,
            reason::ALREADY_SCROBBLED,
            seconds - 1,
            seconds + 1,
        ),
    )?;
    Ok(rows
        .iter()
        .any(|row| same_track(artist, title, &row.artist, &row.title)))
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
    play_event_id: i64,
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
/// arriving late, has a delivery already if any of its listens was sent,
/// answered, refused, or withdrawn as already scrobbled by another player.
/// One only waiting or withdrawn for another reason does not count: it is
/// withdrawn when its turn comes, as its listen no longer leads the play,
/// and the play is sent once, from the listen that does.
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
    play_event_id: i64,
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
            play_event_id: row.get("play_event_id")?,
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
            play_event_id: self.play_event_id,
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

/// Shared query for [`eligible`] and
/// [`History::release_hold_with`](crate::History::release_hold_with), selecting
/// plays under `scope` that are not yet planned on `endpoint`.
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
                {NAMES}, pe.track_duration_ms, pe.id AS play_event_id
         FROM play_event pe
         JOIN play_event_observation peo ON peo.play_event_id = pe.id AND peo.role = 'primary'
         JOIN history_observation o ON o.id = peo.observation_id
         {ELIGIBLE_JOINS}
         JOIN recording r ON r.id = pe.recording_id
         LEFT JOIN track ta ON ta.id = pe.track_id
         {NAME_JOINS}
         WHERE pe.listener_id = ?1 AND pe.event_at_ms >= ?3 AND pe.is_ours = 1
           AND NOT EXISTS (SELECT 1 FROM play_event_observation x
                           JOIN history_observation xo ON xo.id = x.observation_id
                           WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?2)
           AND NOT EXISTS (SELECT 1 FROM history_delivery other
                           JOIN play_event_observation y ON y.observation_id = other.observation_id
                           WHERE y.play_event_id = pe.id AND other.endpoint_id = ?2
                             AND (other.observation_id = peo.observation_id
                                  OR {SIBLING_COVERS_PLAY}))
         ORDER BY pe.event_at_ms, peo.observation_id"
    ))?;
    let rows = statement.query_map((listener, endpoint, from_ms), UnplannedRow::read)?;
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
             SET reason_code = ?2, detail = ?3, next_attempt_at_ms = NULL,
                 updated_at_ms = ?4, rev = ?5
             WHERE id = ?1",
        )?
        .execute((
            delivery,
            reason::RESEND_BLOCKED,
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
        let read_from_ms = from_ms.max(self.clock_now_ms() - SEND_WITHIN_MS);
        let found = self.read_snapshot(move |connection| {
            let whole = HistorySnapshotToken::take(connection)?;
            let (endpoint, listener) = endpoint_of(connection, account)?;
            eligible(connection, &whole, endpoint, listener, read_from_ms)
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
                // While a restore hold is active for this account, defer the
                // `already_scrobbled` withdrawal check until `release_hold`
                // clears the hold: batches committed mid-sync before
                // `release_hold` runs may be echoes of plays the pre-restore
                // server sent after the backup, which `release_hold` reconciles
                // as `accepted` instead of leaving separate from the listen.
                let is_held = held_of(connection, account)?.is_some();
                let from_ms = from_ms.max(write.now_ms() - SEND_WITHIN_MS);
                // Read again inside the transaction: what was eligible a
                // moment ago and is still.
                let found = eligible(connection, &whole, endpoint, listener, from_ms)?;
                let mut pending = 0;
                for play in &found {
                    // A play another player already scrobbled to the account
                    // is recorded as withdrawn, so that it is not looked at
                    // again, and is never sent.
                    let seconds = play.at_ms.div_euclid(1000);
                    let paired = if !is_held {
                        already_scrobbled(
                            connection,
                            &whole,
                            endpoint,
                            seconds,
                            &play.artist,
                            &play.title,
                        )?
                    } else {
                        None
                    };
                    let (state, reason_code, detail, scrobble_observation_id) =
                        if let Some(import_id) = paired {
                            (
                                "withdrawn",
                                Some(reason::ALREADY_SCROBBLED),
                                Some(ALREADY_SCROBBLED),
                                Some(import_id),
                            )
                        } else {
                            pending += 1;
                            ("pending", None, None, None)
                        };
                    connection
                        .prepare_cached(
                            "INSERT INTO history_delivery
                               (observation_id, endpoint_id, state, sent_at_s, artist, title,
                                album, album_artist, track_number, duration_ms, created_at_ms,
                                updated_at_ms, rev, detail, reason_code, scrobble_observation_id)
                             VALUES (?1, ?2, ?13, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12,
                                     ?14, ?15)",
                        )?
                        .execute(rusqlite::params![
                            play.observation,
                            endpoint,
                            seconds,
                            play.artist,
                            play.title,
                            play.album,
                            play.album_artist,
                            play.track_number,
                            play.duration_ms,
                            write.now_ms(),
                            write.rev(),
                            detail,
                            state,
                            reason_code,
                            scrobble_observation_id,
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
        let read_now = self.clock_now_ms();
        let due = move |connection: &Connection,
                        _: &HistorySnapshotToken,
                        now: i64|
              -> Result<Vec<(i64, bool)>, Error> {
            let latest_due_ms = now.saturating_add(LONGEST_RETRY_MS);
            let (endpoint, _) = endpoint_of(connection, account)?;
            if held_of(connection, account)?.is_some() {
                return Ok(Vec::new());
            }
            let rows = DueCandidateRow::query_all(
                connection,
                "FROM history_delivery
                 WHERE endpoint_id = ?1
                   AND (state = 'pending' OR (state = 'unknown' AND reason_code = ?3))
                   AND (next_attempt_at_ms IS NULL OR next_attempt_at_ms <= ?2
                        OR next_attempt_at_ms > ?4)
                 ORDER BY sent_at_s, id",
                (endpoint, now, reason::SEND_AGAIN, latest_due_ms),
            )?;
            Ok(rows.into_iter().map(|r| (r.id, r.again)).collect())
        };
        if self.read_snapshot(move |connection| {
            // Never send or withdraw against plays a rebuild has half derived.
            let whole = HistorySnapshotToken::take(connection)?;
            Ok(due(connection, &whole, read_now)?.is_empty())
        })? {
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
                let now = write.now_ms();
                let mut seconds = std::collections::BTreeSet::new();
                let mut taken = Vec::new();
                let no_claimed = BTreeSet::new();
                for (delivery, again) in due(connection, &whole, now)? {
                    if taken.len() == limit {
                        break;
                    }
                    if again
                        && let Some(why) = not_sent_again(
                            connection,
                            &whole,
                            delivery,
                            endpoint,
                            from_ms,
                            now,
                            &no_claimed,
                        )?
                    {
                        keep_unknown(write, delivery, why)?;
                        continue;
                    }
                    let (timestamp_s, refresh) = match check_pending(
                        connection, &whole, delivery, endpoint, from_ms, now,
                    )? {
                        PendingCheck::Withdraw(reason_code, detail) => {
                            connection
                                .prepare_cached(
                                    "UPDATE history_delivery
                                     SET state = 'withdrawn', reason_code = ?2, detail = ?3,
                                         updated_at_ms = ?4, rev = ?5
                                     WHERE id = ?1",
                                )?
                                .execute((
                                    delivery,
                                    reason_code,
                                    detail,
                                    write.now_ms(),
                                    write.rev(),
                                ))?;
                            continue;
                        }
                        PendingCheck::Scrobbled {
                            scrobble_observation_id,
                            timestamp_s,
                            artist,
                            title,
                        } => {
                            connection
                                .prepare_cached(
                                    "UPDATE history_delivery
                                     SET state = 'withdrawn', reason_code = ?2, detail = ?3,
                                         scrobble_observation_id = ?4, updated_at_ms = ?5,
                                         rev = ?6, sent_at_s = ?7, artist = ?8, title = ?9
                                     WHERE id = ?1",
                                )?
                                .execute(rusqlite::params![
                                    delivery,
                                    reason::ALREADY_SCROBBLED,
                                    ALREADY_SCROBBLED,
                                    scrobble_observation_id,
                                    write.now_ms(),
                                    write.rev(),
                                    timestamp_s,
                                    artist,
                                    title,
                                ])?;
                            continue;
                        }
                        PendingCheck::Send { timestamp_s } => (timestamp_s, None),
                        PendingCheck::Refresh(snapshot) => (snapshot.timestamp_s, Some(snapshot)),
                    };
                    // The service ties an answer to a play by its time alone.
                    if !seconds.insert(timestamp_s) {
                        continue;
                    }
                    // Sent by this server, the hub: the row says so, for the
                    // day a satellite may send one itself. Preserve `send_again`
                    // on retries of `unknown` rows so `Settled::Later` returns
                    // them to `unknown`.
                    let sending_reason = again.then_some(reason::SEND_AGAIN);
                    if let Some(snapshot) = refresh {
                        connection
                            .prepare_cached(
                                "UPDATE history_delivery
                                 SET state = 'sending', reason_code = ?12, attempts = attempts + 1,
                                     sent_at_s = ?2, artist = ?3, title = ?4,
                                     album = ?5, album_artist = ?6, track_number = ?7,
                                     duration_ms = ?8, updated_at_ms = ?9, rev = ?10,
                                     send_revision = ?10,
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
                                sending_reason,
                            ])?;
                    } else {
                        connection
                            .prepare_cached(
                                "UPDATE history_delivery
                                 SET state = 'sending', reason_code = ?5, attempts = attempts + 1,
                                     updated_at_ms = ?2, rev = ?3, send_revision = ?3,
                                     sent_by_server_id = (SELECT id FROM server
                                                          WHERE public_uuid = ?4)
                                 WHERE id = ?1",
                            )?
                            .execute(rusqlite::params![
                                delivery,
                                write.now_ms(),
                                write.rev(),
                                hub.as_bytes(),
                                sending_reason,
                            ])?;
                    }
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
                    let (state, reason_code, accepted, code, detail, next): Columns<'_> =
                        match outcome {
                            Settled::Accepted { artist, title } => (
                                "accepted",
                                Some(reason::SERVICE_ACCEPTED),
                                Some((artist, title)),
                                None,
                                None,
                                None,
                            ),
                            Settled::Ignored { code, message } => {
                                ("ignored", None, None, Some(*code), Some(message), None)
                            }
                            Settled::Later { detail, at_ms } => {
                                ("pending", None, None, None, Some(detail), Some(*at_ms))
                            }
                            Settled::Refused(detail) => {
                                ("refused", None, None, None, Some(detail), None)
                            }
                            Settled::Unknown(detail) => (
                                "unknown",
                                Some(reason::UNANSWERED),
                                None,
                                None,
                                Some(detail),
                                None,
                            ),
                        };
                    let changed = connection
                        .prepare_cached(
                            "UPDATE history_delivery
                             SET state = iif(?2 = 'pending' AND reason_code = ?11, 'unknown', ?2),
                                 reason_code = iif(?2 = 'pending' AND reason_code = ?11,
                                                   reason_code, ?3),
                                 accepted_artist = ?4, accepted_title = ?5, ignored_code = ?6,
                                 detail = iif(?2 = 'pending' AND reason_code = ?11, detail, ?7),
                                 next_attempt_at_ms = ?8, updated_at_ms = ?9, rev = ?10
                             WHERE id = ?1 AND state = 'sending'",
                        )?
                        .execute(rusqlite::params![
                            delivery,
                            state,
                            reason_code,
                            accepted.map(|(artist, _)| artist),
                            accepted.map(|(_, title)| title),
                            code,
                            detail,
                            next,
                            write.now_ms(),
                            write.rev(),
                            reason::SEND_AGAIN,
                        ])?;
                    // One no longer sending, as a start marks one an earlier
                    // run left, keeps what it was found to be.
                    if changed == 0 {
                        continue;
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
                     SET state = 'unknown', reason_code = ?3,
                         detail = 'the server stopped while it was being sent',
                         updated_at_ms = ?1, rev = ?2
                     WHERE state = 'sending'",
                    (write.now_ms(), write.rev(), reason::ABANDONED),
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
            let sends = match (held_of(connection, account)?, from_ms) {
                (Some(_), _) => Sends::Held,
                (None, None) => Sends::Off,
                (None, Some(from_ms)) => Sends::From(from_ms),
            };
            let restored = restored_at(connection, account)?;
            recheck(connection, &whole, endpoint, read, sends, restored, now)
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
                        Rechecked::Accepted {
                            scrobble_observation_id,
                            artist,
                            title,
                        } => {
                            connection
                                .prepare_cached(
                                    "UPDATE history_delivery
                                     SET state = 'accepted', reason_code = ?2,
                                         scrobble_observation_id = ?3, accepted_artist = ?4,
                                         accepted_title = ?5, detail = ?6,
                                         next_attempt_at_ms = NULL, updated_at_ms = ?7, rev = ?8
                                     WHERE id = ?1",
                                )?
                                .execute(rusqlite::params![
                                    delivery,
                                    reason::ECHO_IMPORTED,
                                    scrobble_observation_id,
                                    artist,
                                    title,
                                    ECHO_IMPORTED,
                                    write.now_ms(),
                                    write.rev(),
                                ])?;
                            rederive_delivery(write, delivery)?;
                        }
                        Rechecked::SendAgain => {
                            again += 1;
                            connection
                                .prepare_cached(
                                    "UPDATE history_delivery
                                     SET reason_code = ?2, detail = ?3, next_attempt_at_ms = NULL,
                                         updated_at_ms = ?4, rev = ?5
                                     WHERE id = ?1",
                                )?
                                .execute((
                                    delivery,
                                    reason::SEND_AGAIN,
                                    SEND_AGAIN,
                                    write.now_ms(),
                                    write.rev(),
                                ))?;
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

fn held_of(connection: &Connection, account: Id) -> Result<Option<Held>, Error> {
    setting(connection, &held_key(account))
}

fn any_held(connection: &Connection) -> Result<Option<Held>, Error> {
    let rows = settings_in::<Held>(connection, HELD_PREFIX, HELD_PREFIX_END)?;
    let Some(taken_at_ms) = rows.iter().map(|(_, h)| h.taken_at_ms).min() else {
        return Ok(None);
    };
    let since_ms = rows
        .iter()
        .map(|(_, h)| h.since_ms)
        .try_fold(None, |acc: Option<i64>, s| {
            let s = s?;
            Some(Some(acc.map_or(s, |a| a.min(s))))
        })
        .flatten();
    Ok(Some(Held {
        taken_at_ms,
        since_ms,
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
        let existing_taken = setting::<Held>(connection, &key)?.map(|h| h.taken_at_ms);
        let effective_taken =
            existing_taken.map_or(taken_at_ms, |existing| existing.min(taken_at_ms));
        // On a fresh backup copy, clear any prior `sinceMs` so the restored
        // server stamps its own start time when opened.
        upsert_setting(
            connection,
            &key,
            &Held {
                taken_at_ms: effective_taken,
                since_ms: None,
            },
            rev,
        )?;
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

/// An active, non-excluded import observation not yet corroborating any listen.
#[derive(Clone)]
struct UnmatchedImport {
    observation: i64,
    seconds: i64,
    artist: String,
    title: String,
}

/// Active, non-excluded whole-second imports on `endpoint` within
/// `[min_s, max_s]` that are neither paired to any delivery nor already
/// corroborating a play recorded here.
fn unmatched_imports_in(
    connection: &Connection,
    _: &HistorySnapshotToken,
    endpoint: i64,
    min_s: i64,
    max_s: i64,
) -> Result<Vec<UnmatchedImport>, Error> {
    let min_ms = min_s.saturating_mul(1000);
    let max_ms = max_s.saturating_mul(1000);
    let rows = ScrobbleRow::query_all(
        connection,
        "FROM history_observation o
         WHERE o.kind = 'scrobble_import' AND o.endpoint_id = ?1
           AND o.played_at_ms BETWEEN ?2 AND ?3
           AND o.played_at_ms % 1000 = 0
           AND NOT EXISTS (
             SELECT 1 FROM history_delivery paired
             WHERE paired.scrobble_observation_id = o.id
           )
           AND NOT EXISTS (
             SELECT 1 FROM play_event_observation x
             JOIN play_event pe ON pe.id = x.play_event_id
             WHERE x.observation_id = o.id
               AND (pe.excluded = 1 OR pe.is_ours = 1)
           )
         ORDER BY o.id",
        (endpoint, min_ms, max_ms),
    )?;
    let mut found = Vec::with_capacity(rows.len());
    for row in rows {
        let record: ScrobbleRecord = serde_json::from_str(&row.record)?;
        let seconds = row.played_at_ms.div_euclid(1000);
        if contested_by_legacy_withdrawal(
            connection,
            endpoint,
            seconds,
            &record.artist,
            &record.title,
        )? {
            continue;
        }
        found.push(UnmatchedImport {
            observation: row.id,
            seconds,
            artist: record.artist,
            title: record.title,
        });
    }
    Ok(found)
}

/// The current track snapshot of a delivery's play, when that delivery's
/// listen is still its play's primary observation and the play is counted,
/// non-excluded, bound, and dated.
fn current_play_snapshot(
    connection: &Connection,
    _: &HistorySnapshotToken,
    delivery: i64,
) -> Result<Option<Snapshot>, Error> {
    let found = connection
        .prepare_cached(&format!(
            "SELECT pe.event_at_ms, {NAMES}, pe.track_duration_ms
             FROM history_delivery d
             JOIN play_event_observation peo
               ON peo.observation_id = d.observation_id AND peo.role = 'primary'
             JOIN play_event pe ON pe.id = peo.play_event_id
             JOIN recording r ON r.id = pe.recording_id
             LEFT JOIN track ta ON ta.id = pe.track_id
             {NAME_JOINS}
             WHERE d.id = ?1 AND pe.counts = 1 AND pe.excluded = 0
               AND pe.event_at_ms IS NOT NULL"
        ))?
        .query_row([delivery], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, Option<i64>>(6)?,
            ))
        })
        .optional()?;
    Ok(found.and_then(
        |(at, title, artist, album, album_artist, track_number, duration_ms)| {
            Some(Snapshot {
                timestamp_s: at.div_euclid(1000),
                artist: artist?,
                title: title?,
                album,
                album_artist,
                track_number,
                duration_ms,
            })
        },
    ))
}

/// One candidate play to reconcile during `release_hold` or late ingest.
enum ReconcileCandidate {
    Pending {
        delivery: i64,
        queued_s: i64,
        queued_artist: String,
        queued_title: String,
        refresh: Option<Snapshot>,
    },
    Unplanned {
        listen: UnplannedListen,
    },
}

/// One matched edge for a logical play: `(entry_idx, import_idx, refresh)`.
type ReconcileMatch = (usize, usize, Option<Snapshot>);

/// Matched restore plays keyed by play index -> `(entry_idx, import_idx, refresh)`.
type ReconcileMatches = BTreeMap<usize, ReconcileMatch>;

/// Deterministic maximum bipartite matching between restore plays and
/// unmatched imports. Maximizes total matched plays first, breaking ties by
/// each play's ordered edge preference (primary over non-primary continuation;
/// refreshed metadata over queued metadata; closer timestamp over farther;
/// earlier import observation first).
fn match_reconcile_candidates(edges: &[Vec<ReconcileMatch>]) -> ReconcileMatches {
    let mut matched_import: HashMap<usize, (usize, usize, Option<Snapshot>)> = HashMap::new();

    fn augment(
        u: usize,
        edges: &[Vec<ReconcileMatch>],
        seen: &mut BTreeSet<usize>,
        matched_import: &mut HashMap<usize, (usize, usize, Option<Snapshot>)>,
    ) -> bool {
        let Some(adj) = edges.get(u) else {
            return false;
        };
        for (entry, imp, refresh) in adj {
            if !matched_import.contains_key(imp) && seen.insert(*imp) {
                matched_import.insert(*imp, (u, *entry, refresh.clone()));
                return true;
            }
        }
        for (entry, imp, refresh) in adj {
            if !seen.insert(*imp) {
                continue;
            }
            if let Some((prev, _, _)) = matched_import.get(imp).cloned()
                && augment(prev, edges, seen, matched_import)
            {
                matched_import.insert(*imp, (u, *entry, refresh.clone()));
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
        .map(|(imp, (u, entry, refresh))| (u, (entry, imp, refresh)))
        .collect()
}

/// A second a restore candidate may have been sent at, with the names it
/// would have been sent under.
struct SentAt<'a> {
    second: i64,
    /// How far either side its clock may have put it.
    tolerance: i64,
    artist: &'a str,
    title: &'a str,
    /// The play's names now, when they are what it would have been sent
    /// under.
    refresh: Option<&'a Snapshot>,
}

/// Where a restore candidate may have been sent: a delivery at its own
/// second and names, and at its play's as they are now if it was never
/// tried; an unplanned listen at its second, within its clock's tolerance.
fn sent_at(candidate: &ReconcileCandidate) -> Vec<SentAt<'_>> {
    match candidate {
        ReconcileCandidate::Pending {
            queued_s,
            queued_artist,
            queued_title,
            refresh,
            ..
        } => {
            let mut found = vec![SentAt {
                second: *queued_s,
                tolerance: 0,
                artist: queued_artist,
                title: queued_title,
                refresh: None,
            }];
            if let Some(current) = refresh {
                found.push(SentAt {
                    second: current.timestamp_s,
                    tolerance: 0,
                    artist: &current.artist,
                    title: &current.title,
                    refresh: Some(current),
                });
            }
            found
        }
        ReconcileCandidate::Unplanned { listen, .. } => vec![SentAt {
            second: listen.at_ms.div_euclid(1000),
            tolerance: restore_tolerance_s(&listen.clock_basis, listen.time_precision_ms),
            artist: &listen.artist,
            title: &listen.title,
            refresh: None,
        }],
    }
}

/// The second tier of restore matching, for what the first left: a play
/// and a scrobble that are alone in one exact second, whose names may be
/// one track the service corrected ([`corrected_track`]), as when Last.fm
/// corrected a title after the backup was taken and before its echo was
/// imported. Plays are grouped by logical `play_event_id` so multiple
/// observations of one play (such as a resumed listen and its late
/// predecessor) never collide with each other, while any second that holds
/// another play, by its time or within its clock's tolerance, or another
/// unmatched scrobble, is passed over.
fn match_corrected(
    plays: &[Vec<ReconcileCandidate>],
    imports: &[UnmatchedImport],
    matched: &mut ReconcileMatches,
) {
    let taken: BTreeSet<usize> = matched.values().map(|(_, import, _)| *import).collect();
    let mut claims: BTreeMap<i64, BTreeSet<usize>> = BTreeMap::new();
    for (play_idx, entries) in plays.iter().enumerate() {
        for candidate in entries {
            for at in sent_at(candidate) {
                for near in
                    at.second.saturating_sub(at.tolerance)..=at.second.saturating_add(at.tolerance)
                {
                    claims.entry(near).or_default().insert(play_idx);
                }
            }
        }
    }
    let mut at_second: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (index, import) in imports.iter().enumerate() {
        at_second.entry(import.seconds).or_default().push(index);
    }
    for (play_idx, entries) in plays.iter().enumerate() {
        if matched.contains_key(&play_idx) {
            continue;
        }
        'play: for (entry_idx, candidate) in entries.iter().enumerate() {
            for at in sent_at(candidate) {
                if at.tolerance != 0 || claims.get(&at.second).map(BTreeSet::len) != Some(1) {
                    continue;
                }
                let Some(&[import]) = at_second.get(&at.second).map(Vec::as_slice) else {
                    continue;
                };
                let Some(found) = imports.get(import) else {
                    continue;
                };
                if !taken.contains(&import)
                    && corrected_track(at.artist, at.title, &found.artist, &found.title)
                {
                    matched.insert(play_idx, (entry_idx, import, at.refresh.cloned()));
                    break 'play;
                }
            }
        }
    }
}

/// Tolerance in whole seconds for matching an unplanned listen during restore
/// reconciliation: exact second for `hub_age` and `device_wall`, bounded by
/// `time_precision_ms` (5 seconds) for `server_wall` listens whose dating can
/// shift after a reboot.
fn restore_tolerance_s(clock_basis: &str, time_precision_ms: i64) -> i64 {
    if clock_basis == "server_wall" {
        (time_precision_ms / 1000).max(0)
    } else {
        0
    }
}

/// Ordered candidate names/seconds for a restore candidate (refreshed current
/// metadata first, then queued metadata, or the unplanned listen itself).
fn preferred_sends(candidate: &ReconcileCandidate) -> Vec<SentAt<'_>> {
    let mut sends = sent_at(candidate);
    if matches!(
        candidate,
        ReconcileCandidate::Pending {
            refresh: Some(_),
            ..
        }
    ) {
        sends.reverse();
    }
    sends
}

/// Tier 0 of restore reconciliation: exact second (and `server_wall`
/// tolerance) `same_track` matching across all logical plays.
fn match_exact_tier(
    plays: &[Vec<ReconcileCandidate>],
    imports: &[UnmatchedImport],
    by_second: &BTreeMap<i64, Vec<usize>>,
) -> ReconcileMatches {
    let edges: Vec<Vec<ReconcileMatch>> = plays
        .iter()
        .map(|entries| {
            let mut adj = Vec::new();
            let mut seen_imp = BTreeSet::new();
            for (entry_idx, cand) in entries.iter().enumerate() {
                for at in preferred_sends(cand) {
                    let lo = at.second.saturating_sub(at.tolerance);
                    let hi = at.second.saturating_add(at.tolerance);
                    let mut found: Vec<(u64, i64, usize)> = Vec::new();
                    for (&sec, indices) in by_second.range(lo..=hi) {
                        for &imp_idx in indices {
                            if let Some(imp) = imports.get(imp_idx)
                                && same_track(at.artist, at.title, &imp.artist, &imp.title)
                            {
                                found.push((sec.abs_diff(at.second), imp.observation, imp_idx));
                            }
                        }
                    }
                    found.sort_unstable();
                    for (_, _, imp_idx) in found {
                        if seen_imp.insert(imp_idx) {
                            adj.push((entry_idx, imp_idx, at.refresh.cloned()));
                        }
                    }
                }
            }
            adj
        })
        .collect();
    match_reconcile_candidates(&edges)
}

/// Inserts an `accepted` delivery row for an unplanned listen reconciled
/// against an imported scrobble during or after restore, and returns its row ID.
fn insert_reconciled_delivery(
    write: &crate::library_store::Write<'_>,
    listen: &UnplannedListen,
    endpoint: i64,
    import: &UnmatchedImport,
) -> Result<i64, Error> {
    let connection = write.connection();
    connection
        .prepare_cached(
            "INSERT INTO history_delivery
               (observation_id, endpoint_id, state, sent_at_s, artist,
                title, album, album_artist, track_number, duration_ms,
                accepted_artist, accepted_title, created_at_ms, updated_at_ms,
                rev, detail, reason_code, scrobble_observation_id)
             VALUES (?1, ?2, 'accepted', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                     ?12, ?12, ?13, ?14, ?15, ?16)",
        )?
        .execute(rusqlite::params![
            listen.observation,
            endpoint,
            import.seconds,
            listen.artist,
            listen.title,
            listen.album,
            listen.album_artist,
            listen.track_number,
            listen.duration_ms,
            import.artist,
            import.title,
            write.now_ms(),
            write.rev(),
            RESTORED_DETAIL,
            reason::RESTORED,
            import.observation,
        ])?;
    Ok(connection.last_insert_rowid())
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
    // Pre-migration backups copy a v1 `library.db` before `0002` runs, so
    // `history_delivery.reason_code` may not exist yet on the backup copy.
    let has_reason_code: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('history_delivery') \
         WHERE name = 'reason_code') AS has_col",
        [],
        |row| row.get("has_col"),
    )?;
    if has_reason_code {
        connection.execute(
            "UPDATE history_delivery
             SET reason_code = ?5,
                 detail = 'the library was restored before it was sent again',
                 next_attempt_at_ms = NULL, updated_at_ms = ?2, rev = ?3
             WHERE state = 'unknown' AND reason_code = ?4 AND (?1 IS NULL OR endpoint_id = ?1)",
            (
                endpoint,
                now_ms,
                rev,
                reason::SEND_AGAIN,
                reason::RESTORED_UNMARKED,
            ),
        )?;
    } else {
        connection.execute(
            "UPDATE history_delivery
             SET detail = 'the library was restored before it was sent again',
                 next_attempt_at_ms = NULL, updated_at_ms = ?2, rev = ?3
             WHERE state = 'unknown' AND detail = ?4 AND (?1 IS NULL OR endpoint_id = ?1)",
            (endpoint, now_ms, rev, SEND_AGAIN),
        )?;
    }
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
        let mut seen_primary = BTreeSet::new();
        let mut plays: Vec<Vec<ReconcileCandidate>> = Vec::new();
        let mut periods = None;
        for &observation in observations {
            let row = connection
                .prepare_cached(&format!(
                    "SELECT {ELIGIBLE_COLS}, primary_peo.observation_id, pe.time_precision_ms,
                            {NAMES}, pe.track_duration_ms, pe.id AS play_event_id
                     FROM play_event_observation mine
                     JOIN play_event pe ON pe.id = mine.play_event_id
                     JOIN play_event_observation primary_peo
                       ON primary_peo.play_event_id = pe.id AND primary_peo.role = 'primary'
                     JOIN history_observation o ON o.id = primary_peo.observation_id
                     {ELIGIBLE_JOINS}
                     JOIN recording r ON r.id = pe.recording_id
                     LEFT JOIN track ta ON ta.id = pe.track_id
                     {NAME_JOINS}
                     WHERE mine.observation_id = ?1 AND pe.listener_id = ?2 AND pe.is_ours = 1
                       AND pe.event_at_ms BETWEEN ?4 AND ?5
                       AND NOT EXISTS (SELECT 1 FROM play_event_observation x
                                       JOIN history_observation xo ON xo.id = x.observation_id
                                       WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?3)
                       AND NOT EXISTS (SELECT 1 FROM history_delivery d
                                       JOIN play_event_observation y
                                         ON y.observation_id = d.observation_id
                                       WHERE y.play_event_id = pe.id AND d.endpoint_id = ?3)"
                ))?
                .query_row(
                    (observation, listener, endpoint, min_at_ms, reconciled_at_ms),
                    UnplannedRow::read,
                )
                .optional()?;
            let Some(row) = row else {
                continue;
            };
            let Some(listen) =
                row.into_listen(connection, &mut periods, ScrobbleClockScope::OrWall)?
            else {
                continue;
            };
            if !seen_primary.insert(listen.observation) {
                continue;
            }
            plays.push(vec![ReconcileCandidate::Unplanned { listen }]);
        }
        if plays.is_empty() {
            continue;
        }
        let mut bounds: Option<(i64, i64)> = None;
        let mut widen = |lo: i64, hi: i64| {
            bounds = Some(match bounds {
                Some((cur_lo, cur_hi)) => (cur_lo.min(lo), cur_hi.max(hi)),
                None => (lo, hi),
            });
        };
        for entries in &plays {
            for candidate in entries {
                if let ReconcileCandidate::Unplanned { listen } = candidate {
                    let play_s = listen.at_ms.div_euclid(1000);
                    let tol = restore_tolerance_s(&listen.clock_basis, listen.time_precision_ms);
                    widen(play_s.saturating_sub(tol), play_s.saturating_add(tol));
                }
            }
        }
        let Some((min_s, max_s)) = bounds else {
            continue;
        };
        let imports = unmatched_imports_in(connection, &whole, endpoint, min_s, max_s)?;
        if imports.is_empty() {
            continue;
        }
        let mut by_second: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
        for (idx, imp) in imports.iter().enumerate() {
            by_second.entry(imp.seconds).or_default().push(idx);
        }

        // Tier 0: exact `same_track` (and `server_wall` tolerance).
        let mut matched = match_exact_tier(&plays, &imports, &by_second);

        // Tier 1: exact-second service-corrected names where both the play and
        // the unmatched import are alone in that second.
        let mut taken: BTreeSet<usize> = matched.values().map(|(_, imp, _)| *imp).collect();
        for (play_idx, entries) in plays.iter().enumerate() {
            if matched.contains_key(&play_idx) {
                continue;
            }
            let Some(ReconcileCandidate::Unplanned { listen }) = entries.first() else {
                continue;
            };
            let play_s = listen.at_ms.div_euclid(1000);
            if restore_tolerance_s(&listen.clock_basis, listen.time_precision_ms) != 0 {
                continue;
            }
            let Some(&[imp_idx]) = by_second.get(&play_s).map(Vec::as_slice) else {
                continue;
            };
            if taken.contains(&imp_idx) {
                continue;
            }
            let Some(only) = imports.get(imp_idx) else {
                continue;
            };
            if !corrected_track(&listen.artist, &listen.title, &only.artist, &only.title) {
                continue;
            }
            let plays_in_sec: i64 = connection
                .prepare_cached(
                    "SELECT count(*) FROM play_event pe
                     WHERE pe.listener_id = ?1 AND pe.is_ours = 1
                       AND pe.event_at_ms BETWEEN ?2 AND ?3
                       AND pe.counts = 1 AND pe.excluded = 0",
                )?
                .query_row((listener, play_s * 1000, play_s * 1000 + 999), |row| {
                    row.get(0)
                })?;
            if plays_in_sec == 1 {
                taken.insert(imp_idx);
                matched.insert(play_idx, (0, imp_idx, None));
            }
        }

        let mut touched = Vec::new();
        for (play_idx, (entry_idx, imp_idx, _)) in matched {
            if let (Some(ReconcileCandidate::Unplanned { listen }), Some(import)) = (
                plays.get(play_idx).and_then(|e| e.get(entry_idx)),
                imports.get(imp_idx),
            ) {
                let delivery = insert_reconciled_delivery(write, listen, endpoint, import)?;
                touched.push(delivery);
            }
        }
        for delivery in touched {
            rederive_delivery_by(write, delivery, rule)?;
        }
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
        let needs_write = self.read(|connection| {
            Ok(
                settings_in::<Held>(connection, HELD_PREFIX, HELD_PREFIX_END)?
                    .into_iter()
                    .any(|(_, held)| held.since_ms.is_none()),
            )
        })?;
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
                    let mut update = connection.prepare_cached(
                        "UPDATE library_setting SET value_json = ?2, rev = ?3 WHERE key = ?1",
                    )?;
                    let now = write.now_ms();
                    let rev = write.rev();
                    for (key, mut held) in
                        settings_in::<Held>(connection, HELD_PREFIX, HELD_PREFIX_END)?
                    {
                        if held.since_ms.is_none() {
                            held.since_ms = Some(now);
                            update.execute((key, serde_json::to_string(&held)?, rev))?;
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
    /// holds stay untouched). First, pending deliveries and unplanned listens
    /// for `account` within `SEND_WITHIN_MS` of the backup are matched
    /// 1-to-1 against active, non-excluded returning imports so every matched
    /// play is recorded as accepted and joins its echo without being sent
    /// again. A bounded post-restore window is kept so late-arriving satellite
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
                let Some(held) = held_of(connection, account)? else {
                    return Ok("0".to_owned());
                };
                let (endpoint, listener) = endpoint_of(connection, account)?;
                unmark_restored(connection, Some(endpoint), write.now_ms(), write.rev())?;

                // 1. Gather all pending deliveries (on any observation of a
                //    counted, non-excluded play, including continuations whose
                //    primary shifted before hold release) and unplanned counted
                //    listens before mutating any row.
                let waiting: Vec<(i64, bool, i64, i64, i64, String, String)> = connection
                    .prepare(&format!(
                        "SELECT peo.play_event_id AS play_event_id,
                                (peo.role = 'primary') AS is_primary,
                                d.id AS id, d.attempts AS attempts, d.sent_at_s AS sent_at_s,
                                d.artist AS artist, d.title AS title
                         FROM history_delivery d
                         JOIN play_event_observation peo
                           ON peo.observation_id = d.observation_id
                         JOIN play_event pe ON pe.id = peo.play_event_id
                         WHERE d.endpoint_id = ?1 AND d.state = 'pending'
                           AND pe.counts = 1 AND pe.excluded = 0
                           AND NOT EXISTS (
                             SELECT 1 FROM play_event_observation x
                             JOIN history_observation xo ON xo.id = x.observation_id
                             WHERE x.play_event_id = peo.play_event_id
                               AND xo.endpoint_id = ?1
                           )
                           AND NOT EXISTS (
                             SELECT 1 FROM history_delivery other
                             JOIN play_event_observation y
                               ON y.observation_id = other.observation_id
                             WHERE y.play_event_id = peo.play_event_id
                               AND other.endpoint_id = ?1 AND other.id <> d.id
                               AND {SIBLING_COVERS_PLAY}
                           )
                         ORDER BY is_primary DESC, d.sent_at_s, d.id"
                    ))?
                    .query_map([endpoint], |row| {
                        Ok((
                            row.get("play_event_id")?,
                            row.get("is_primary")?,
                            row.get("id")?,
                            row.get("attempts")?,
                            row.get("sent_at_s")?,
                            row.get("artist")?,
                            row.get("title")?,
                        ))
                    })?
                    .collect::<Result<_, _>>()?;

                // Group candidates by logical `play_event_id` with primary
                // entries before non-primary continuation rows so one play
                // claims at most one import and never collides with itself in
                // `match_corrected`.
                let mut by_play: BTreeMap<i64, Vec<ReconcileCandidate>> = BTreeMap::new();
                let mut non_primary_waiting: Vec<(i64, ReconcileCandidate)> = Vec::new();
                for (
                    play_event_id,
                    is_primary,
                    delivery,
                    attempts,
                    queued_s,
                    queued_artist,
                    queued_title,
                ) in waiting
                {
                    let refresh = if is_primary && attempts == 0 {
                        current_play_snapshot(connection, &whole, delivery)?.filter(|current| {
                            current.timestamp_s != queued_s
                                || !same_track(
                                    &current.artist,
                                    &current.title,
                                    &queued_artist,
                                    &queued_title,
                                )
                        })
                    } else {
                        None
                    };
                    let entry = ReconcileCandidate::Pending {
                        delivery,
                        queued_s,
                        queued_artist,
                        queued_title,
                        refresh,
                    };
                    if is_primary {
                        by_play.entry(play_event_id).or_default().push(entry);
                    } else {
                        non_primary_waiting.push((play_event_id, entry));
                    }
                }

                let unplanned = unplanned_listens(
                    connection,
                    &whole,
                    endpoint,
                    listener,
                    held.taken_at_ms.saturating_sub(SEND_WITHIN_MS),
                    ScrobbleClockScope::OrWall,
                )?;
                for listen in unplanned {
                    by_play
                        .entry(listen.play_event_id)
                        .or_default()
                        .push(ReconcileCandidate::Unplanned { listen });
                }
                for (play_event_id, entry) in non_primary_waiting {
                    by_play.entry(play_event_id).or_default().push(entry);
                }
                let plays: Vec<Vec<ReconcileCandidate>> = by_play.into_values().collect();

                // 2. Fetch active, non-excluded unmatched imports covering the
                //    candidate time range and compute exact + corrected matchings.
                let mut bounds: Option<(i64, i64)> = None;
                let mut widen = |lo: i64, hi: i64| {
                    bounds = Some(match bounds {
                        Some((cur_lo, cur_hi)) => (cur_lo.min(lo), cur_hi.max(hi)),
                        None => (lo, hi),
                    });
                };
                for entries in &plays {
                    for candidate in entries {
                        match candidate {
                            ReconcileCandidate::Pending {
                                queued_s, refresh, ..
                            } => {
                                widen(*queued_s, *queued_s);
                                if let Some(snapshot) = refresh {
                                    widen(snapshot.timestamp_s, snapshot.timestamp_s);
                                }
                            }
                            ReconcileCandidate::Unplanned { listen } => {
                                let play_s = listen.at_ms.div_euclid(1000);
                                let tol = restore_tolerance_s(
                                    &listen.clock_basis,
                                    listen.time_precision_ms,
                                );
                                widen(play_s.saturating_sub(tol), play_s.saturating_add(tol));
                            }
                        }
                    }
                }

                let mut touched = Vec::new();
                if let Some((min_s, max_s)) = bounds {
                    let imports = unmatched_imports_in(connection, &whole, endpoint, min_s, max_s)?;
                    let mut by_second: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
                    for (idx, imp) in imports.iter().enumerate() {
                        by_second.entry(imp.seconds).or_default().push(idx);
                    }

                    let mut matched = match_exact_tier(&plays, &imports, &by_second);
                    match_corrected(&plays, &imports, &mut matched);
                    for (play_idx, (entry_idx, imp_idx, chosen_refresh)) in matched {
                        let (Some(candidate), Some(import)) = (
                            plays.get(play_idx).and_then(|e| e.get(entry_idx)),
                            imports.get(imp_idx),
                        ) else {
                            continue;
                        };
                        match candidate {
                            ReconcileCandidate::Pending { delivery, .. } => {
                                if let Some(current) = chosen_refresh {
                                    connection
                                        .prepare_cached(
                                            "UPDATE history_delivery
                                             SET state = 'accepted', reason_code = ?14,
                                                 scrobble_observation_id = ?15, sent_at_s = ?2,
                                                 artist = ?3, title = ?4, album = ?5,
                                                 album_artist = ?6, track_number = ?7,
                                                 duration_ms = ?8, accepted_artist = ?9,
                                                 accepted_title = ?10, detail = ?11,
                                                 next_attempt_at_ms = NULL, updated_at_ms = ?12,
                                                 rev = ?13
                                             WHERE id = ?1",
                                        )?
                                        .execute(rusqlite::params![
                                            delivery,
                                            import.seconds,
                                            current.artist,
                                            current.title,
                                            current.album,
                                            current.album_artist,
                                            current.track_number,
                                            current.duration_ms,
                                            import.artist,
                                            import.title,
                                            RESTORED_DETAIL,
                                            write.now_ms(),
                                            write.rev(),
                                            reason::RESTORED,
                                            import.observation,
                                        ])?;
                                } else {
                                    connection
                                        .prepare_cached(
                                            "UPDATE history_delivery
                                             SET state = 'accepted', reason_code = ?8,
                                                 scrobble_observation_id = ?9, sent_at_s = ?2,
                                                 accepted_artist = ?3, accepted_title = ?4,
                                                 detail = ?5, next_attempt_at_ms = NULL,
                                                 updated_at_ms = ?6, rev = ?7
                                             WHERE id = ?1",
                                        )?
                                        .execute(rusqlite::params![
                                            delivery,
                                            import.seconds,
                                            import.artist,
                                            import.title,
                                            RESTORED_DETAIL,
                                            write.now_ms(),
                                            write.rev(),
                                            reason::RESTORED,
                                            import.observation,
                                        ])?;
                                }
                                touched.push(*delivery);
                            }
                            ReconcileCandidate::Unplanned { listen, .. } => {
                                let delivery =
                                    insert_reconciled_delivery(write, listen, endpoint, import)?;
                                touched.push(delivery);
                            }
                        }
                    }
                }

                for delivery in touched {
                    rederive_delivery(write, delivery)?;
                }

                write.connection().execute(
                    "DELETE FROM library_setting WHERE key = ?1",
                    [held_key(account)],
                )?;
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
