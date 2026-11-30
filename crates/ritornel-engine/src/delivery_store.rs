//! Scrobbling, as the library records it: which plays are eligible to be
//! sent to an account, the row that records each before it is sent, and
//! what became of it. See "Last.fm" in docs/internals/history.md.
//!
//! A delivery is durable and names the play's primary observation, a
//! listen or a line of a player's log, never the derived play. It is written as `pending`, becomes
//! `sending` in its own transaction before the request leaves, and ends as
//! what the service answered: `accepted` or `ignored`, which are final and
//! kept apart, or `refused`. One that may have been sent and got no answer
//! is `unknown` and is never sent again. One whose play is no longer
//! eligible when its turn comes is `withdrawn`, with why, and is never
//! sent. Because it is recorded before it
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

use rusqlite::{Connection, OptionalExtension};

use ritornel_domain::history::{Binding, PlayRule};
use ritornel_domain::scrobble::{corrected_track, same_track};

use crate::history_store::{rederive_delivery, rederive_delivery_by};
use crate::{Error, Id, LibraryStore, WriteRequest};

/// What a write that records or settles deliveries is called.
pub const DELIVERY_METHOD: &str = "history.deliver";

/// The version of the eligibility rule.
pub const ELIGIBILITY_VERSION: i64 = 2;

/// The oldest a play may be and still be sent. Last.fm ignores a scrobble
/// dated more than about two weeks back and documents no number, so a day
/// is kept in hand.
pub const SEND_WITHIN_MS: i64 = 13 * 24 * 60 * 60 * 1000;

/// The SQL condition that the play `pe`, led by the observation `lead`, is
/// eligible for scrobbling by its source: the hub's own measure of a listen's
/// age, or a player's `device_wall` play for a player that is in use and whose
/// plays are scrobbled. When the play is `device_wall`, callers also run
/// [`device_read_clock_ok`] to withhold plays whose read reported a clock that
/// disagreed with the host. A read that reported no clock passes.
macro_rules! trusted_clock {
    ($lead:literal) => {
        concat!(
            "(pe.clock_basis = 'hub_age' OR (pe.clock_basis = 'device_wall' AND EXISTS (
               SELECT 1 FROM observation_device_log line
               JOIN history_observation lo ON lo.id = line.observation_id
               JOIN sync_target target ON target.endpoint_id = lo.endpoint_id
                AND target.setup = 'ready' AND target.read_plays = 1
                AND target.scrobble_plays = 1
               WHERE line.observation_id = ",
            $lead,
            ")))"
        )
    };
}

/// Whether the read that brought in a `device_log` observation did not fail a
/// clock check: `true` when the device reported no clock at read time, or when
/// its reported clock agreed with the host under the target's `log_clock` and
/// the listener's or host's time zone.
fn device_read_clock_ok(
    connection: &Connection,
    observation: i64,
    listener: i64,
    periods: &[ritornel_domain::history::ZonePeriod],
) -> Result<bool, Error> {
    struct ReadClock {
        device_ms: Option<i64>,
        host_ms: Option<i64>,
        host_zone: Option<String>,
        log_clock: String,
    }
    let found = connection
        .prepare_cached(
            "SELECT r.device_clock_ms, r.host_clock_ms,
                    coalesce(r.host_zone, json_extract(lo.payload_json, '$.hostZone')),
                    target.log_clock
             FROM observation_device_log line
             JOIN device_log_read r ON r.id = line.read_id
             JOIN history_observation lo ON lo.id = line.observation_id
             JOIN sync_target target ON target.endpoint_id = lo.endpoint_id
              AND target.setup = 'ready'
             WHERE line.observation_id = ?1",
        )?
        .query_row([observation], |row| {
            Ok(ReadClock {
                device_ms: row.get(0)?,
                host_ms: row.get(1)?,
                host_zone: row.get(2)?,
                log_clock: row.get(3)?,
            })
        })
        .optional()?;
    let Some(read) = found else {
        return Ok(false);
    };
    let Some((device_ms, host_ms)) = read.device_ms.zip(read.host_ms) else {
        return Ok(true);
    };
    let log_clock = ritornel_domain::history::LogClock::parse(&read.log_clock)
        .unwrap_or(ritornel_domain::history::LogClock::Local);
    Ok(ritornel_domain::history::clock_agrees(
        listener,
        log_clock,
        device_ms,
        host_ms,
        read.host_zone.as_deref(),
        periods,
    ) == Some(true))
}

/// The kinds of observation a play of this library's own is led by: what a
/// scrobble is sent for, and what its echo joins.
const OURS: &str = "('listen', 'device_log')";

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
        /// When it is next due.
        at_ms: i64,
    },
    /// The service refused it, and would again.
    Refused(String),
    /// It may have been recorded, and nothing says. It is never sent again.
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
            "SELECT endpoint_id, listener_id FROM service_account WHERE public_id = ?1",
            [account.as_bytes()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("no such service account"))
}

/// Why a play is not sent when the account has it from another player.
pub(crate) const ALREADY_SCROBBLED: &str = "the account already has this play from another player";

/// Whether the account already has an active scrobble of this track within a
/// second of `seconds` that is not an echo of ours: one another player
/// sent. Matched by normalised artist and title, as an echo is. An import
/// that is excluded (such as a `shifted_read` duplicate) or that is already
/// part of a play some listen here made, as its echo or beside it, says
/// nothing of another play. This is not cross-source grouping by a window of
/// time; it only keeps a play from being scrobbled twice.
///
/// One such scrobble stands for one play: plays already withdrawn as
/// [`ALREADY_SCROBBLED`] claim the scrobbles first, one each, and this play
/// is already scrobbled only if one is left for it. The matching takes in
/// every scrobble and withdrawn play linked to this one by a chain of
/// seconds a second apart, so no claim is missed at its edge.
fn already_scrobbled(
    connection: &Connection,
    endpoint: i64,
    seconds: i64,
    artist: &str,
    title: &str,
) -> Result<bool, Error> {
    scrobbled_besides(connection, endpoint, seconds, artist, title, &[])
}

/// As [`already_scrobbled`], where plays of this track at the seconds
/// `claimed` have claimed a scrobble each too, and no row says so.
fn scrobbled_besides(
    connection: &Connection,
    endpoint: i64,
    seconds: i64,
    artist: &str,
    title: &str,
    claimed: &[i64],
) -> Result<bool, Error> {
    if foreign_scrobbles(
        connection,
        endpoint,
        seconds - 1,
        seconds + 1,
        artist,
        title,
    )?
    .is_empty()
    {
        return Ok(false);
    }
    // The scrobbles and the plays withdrawn for them that this play's
    // claim can reach: each within a second of another, as far as they go.
    let (mut lo, mut hi) = (seconds, seconds);
    let (scrobbled, mut plays) = loop {
        let scrobbled = foreign_scrobbles(connection, endpoint, lo - 1, hi + 1, artist, title)?;
        let mut plays = withdrawn_plays(connection, endpoint, lo - 1, hi + 1, artist, title)?;
        plays.extend(claimed.iter().filter(|at| (lo - 1..=hi + 1).contains(*at)));
        let (wide_lo, wide_hi) = scrobbled
            .iter()
            .chain(&plays)
            .fold((lo, hi), |(lo, hi), at| (lo.min(*at), hi.max(*at)));
        if (wide_lo, wide_hi) == (lo, hi) {
            break (scrobbled, plays);
        }
        (lo, hi) = (wide_lo, wide_hi);
    };
    plays.push(seconds);
    let edges: Vec<Vec<usize>> = plays
        .iter()
        .map(|play| {
            scrobbled
                .iter()
                .enumerate()
                .filter(|(_, at)| at.abs_diff(*play) <= 1)
                .map(|(index, _)| index)
                .collect()
        })
        .collect();
    Ok(last_is_matched(&edges))
}

/// The seconds, from `lo` to `hi`, of the account's active scrobbles of
/// this track that no listen here made, as [`already_scrobbled`] counts
/// them.
fn foreign_scrobbles(
    connection: &Connection,
    endpoint: i64,
    lo: i64,
    hi: i64,
    artist: &str,
    title: &str,
) -> Result<Vec<i64>, Error> {
    let mut statement = connection.prepare_cached(&format!(
        "SELECT i.played_at_utc_ms, i.artist, i.title FROM observation_import i
         JOIN history_observation o ON o.id = i.observation_id
         WHERE o.endpoint_id = ?1 AND i.played_at_utc_ms BETWEEN ?2 AND ?3
           AND NOT EXISTS (
             SELECT 1 FROM play_event_observation x
             JOIN play_event pe ON pe.id = x.play_event_id
             WHERE x.observation_id = i.observation_id
               AND (pe.excluded = 1
                    OR EXISTS (SELECT 1 FROM play_event_observation y
                               JOIN history_observation yo
                                 ON yo.id = y.observation_id AND yo.kind IN {OURS}
                               WHERE y.play_event_id = pe.id))
           )
         ORDER BY i.played_at_utc_ms, o.id"
    ))?;
    let rows = statement.query_map((endpoint, lo * 1000, hi * 1000 + 999), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (at_ms, their_artist, their_title) = row?;
        if same_track(artist, title, &their_artist, &their_title) {
            found.push(at_ms.div_euclid(1000));
        }
    }
    Ok(found)
}

/// The seconds, from `lo` to `hi`, of plays of this track withdrawn as
/// [`ALREADY_SCROBBLED`] to the account.
fn withdrawn_plays(
    connection: &Connection,
    endpoint: i64,
    lo: i64,
    hi: i64,
    artist: &str,
    title: &str,
) -> Result<Vec<i64>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT sent_timestamp_s, artist, title FROM history_delivery
         WHERE endpoint_id = ?1 AND state = 'withdrawn' AND detail = ?2
           AND sent_timestamp_s BETWEEN ?3 AND ?4
         ORDER BY sent_timestamp_s, id",
    )?;
    let rows = statement.query_map((endpoint, ALREADY_SCROBBLED, lo, hi), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (at, their_artist, their_title) = row?;
        if same_track(artist, title, &their_artist, &their_title) {
            found.push(at);
        }
    }
    Ok(found)
}

/// Whether, matching each left vertex in turn to a right one of its own
/// along `edges`, as many as can be, the last is matched. Those before it
/// keep theirs: an augmenting path never unmatches a vertex.
fn last_is_matched(edges: &[Vec<usize>]) -> bool {
    fn augment(
        left: usize,
        edges: &[Vec<usize>],
        seen: &mut BTreeSet<usize>,
        owner: &mut HashMap<usize, usize>,
    ) -> bool {
        for &right in edges.get(left).into_iter().flatten() {
            if !seen.insert(right) {
                continue;
            }
            let free = match owner.get(&right).copied() {
                None => true,
                Some(other) => augment(other, edges, seen, owner),
            };
            if free {
                owner.insert(right, left);
                return true;
            }
        }
        false
    }
    let mut owner = HashMap::new();
    let mut matched = false;
    for left in 0..edges.len() {
        matched = augment(left, edges, &mut BTreeSet::new(), &mut owner);
    }
    matched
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
    /// The account has its play from another player, at this second and
    /// under these names, which a never-tried delivery takes from its play
    /// as it is now: withdraw it under them, so that the scrobble it claims
    /// is known by them ([`already_scrobbled`]), and never send.
    Scrobbled {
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

/// Checks a pending delivery against its play as it is now, its age against
/// what Last.fm takes, and `from_ms`, the time scrobbling was last turned on.
///
/// When metadata changed before any send attempt (`attempts == 0`), the
/// delivery is refreshed in place instead of withdrawn so edits never drop
/// unsent plays; once an attempt has been made (`attempts > 0`), changed
/// track names (`artist`, `title`, `album`, `album_artist`, `track_number`)
/// still withdraw the delivery so a play whose prior attempt may have reached
/// the service is never re-sent under different track metadata.
fn check_pending(
    connection: &Connection,
    delivery: i64,
    endpoint: i64,
    from_ms: i64,
    now_ms: i64,
) -> Result<PendingCheck, Error> {
    struct PlayNow {
        observation: i64,
        listener: i64,
        counts: bool,
        excluded: bool,
        at: Option<i64>,
        trusted: bool,
        from_device: bool,
        evidence: String,
        account_has_it: bool,
        sent_from_another: bool,
        recording_id: Option<i64>,
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        album_artist: Option<String>,
        track_number: Option<i64>,
        duration_ms: Option<i64>,
    }
    let mut play: Option<PlayNow> = connection
        .prepare_cached(&format!(
            "SELECT pe.counts, pe.excluded, pe.event_at_utc_ms, {}, pe.evidence_class,
                    EXISTS (SELECT 1 FROM play_event_observation x
                            JOIN history_observation xo ON xo.id = x.observation_id
                            WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?2),
                    EXISTS (SELECT 1 FROM history_delivery other
                            JOIN play_event_observation y ON y.observation_id = other.observation_id
                            WHERE y.play_event_id = pe.id AND other.endpoint_id = ?2
                              AND other.id <> d.id
                              AND other.state NOT IN ('pending', 'withdrawn')),
                    pe.recording_id, {NAMES}, pe.track_duration_ms,
                    pe.clock_basis = 'device_wall', d.observation_id, pe.listener_id
             FROM history_delivery d
             JOIN play_event_observation peo
               ON peo.observation_id = d.observation_id AND peo.role = 'primary'
             JOIN play_event pe ON pe.id = peo.play_event_id
             LEFT JOIN recording r ON r.id = pe.recording_id
             LEFT JOIN track_appearance ta ON ta.id = pe.appearance_id
             {NAME_JOINS}
             WHERE d.id = ?1",
            trusted_clock!("d.observation_id")
        ))?
        .query_row((delivery, endpoint), |row| {
            Ok(PlayNow {
                counts: row.get(0)?,
                excluded: row.get(1)?,
                at: row.get(2)?,
                trusted: row.get(3)?,
                from_device: row.get(14)?,
                observation: row.get(15)?,
                listener: row.get(16)?,
                evidence: row.get(4)?,
                account_has_it: row.get(5)?,
                sent_from_another: row.get(6)?,
                recording_id: row.get(7)?,
                title: row.get(8)?,
                artist: row.get(9)?,
                album: row.get(10)?,
                album_artist: row.get(11)?,
                track_number: row.get(12)?,
                duration_ms: row.get(13)?,
            })
        })
        .optional()?;
    if let Some(play) = play.as_mut()
        && play.from_device
        && play.trusted
    {
        let periods = crate::history_store::zone_periods(connection)?;
        play.trusted = device_read_clock_ok(connection, play.observation, play.listener, &periods)?;
    }
    struct Queued {
        attempts: i64,
        snapshot: Snapshot,
    }
    let queued = connection
        .prepare_cached(
            "SELECT attempts, sent_timestamp_s, artist, title, album, album_artist,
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
    let (check_seconds, check_artist, check_title) = play
        .as_ref()
        .filter(|_| queued.attempts == 0)
        .and_then(|play| {
            Some((
                play.at?.div_euclid(1000),
                play.artist.as_deref()?,
                play.title.as_deref()?,
            ))
        })
        .unwrap_or((
            queued.snapshot.timestamp_s,
            queued.snapshot.artist.as_str(),
            queued.snapshot.title.as_str(),
        ));
    if already_scrobbled(
        connection,
        endpoint,
        check_seconds,
        check_artist,
        check_title,
    )? {
        return Ok(PendingCheck::Scrobbled {
            timestamp_s: check_seconds,
            artist: check_artist.to_owned(),
            title: check_title.to_owned(),
        });
    }
    let Some(play) = play else {
        return Ok(PendingCheck::Withdraw(
            "its play is no longer derived from this listen",
        ));
    };
    let Some(at) = play.at else {
        return Ok(PendingCheck::Withdraw("its play has no date"));
    };
    if !play.counts {
        return Ok(PendingCheck::Withdraw("its play no longer counts"));
    }
    if play.excluded {
        return Ok(PendingCheck::Withdraw("its play is excluded"));
    }
    if play.from_device && !play.trusted {
        return Ok(PendingCheck::Withdraw(
            "its player's scrobbling is off, or its clock was wrong",
        ));
    }
    if !play.trusted || play.evidence != "observed" {
        return Ok(PendingCheck::Withdraw(
            "its play is not dated by a trusted clock",
        ));
    }
    if play.account_has_it {
        return Ok(PendingCheck::Withdraw("the account already has this play"));
    }
    if play.sent_from_another {
        return Ok(PendingCheck::Withdraw(
            "its play was sent from another of its listens",
        ));
    }
    if play.recording_id.is_none() {
        return Ok(PendingCheck::Withdraw(
            "its play is no longer bound to a recording",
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
            "its play's track changed since it was queued",
        ));
    }
    // What is sent again keeps the second it was first sent at, which a zone
    // set since may have moved its play from: that second is held to the same
    // bounds as its play is.
    let sent_at = if queued.attempts > 0 {
        at.min(queued.snapshot.timestamp_s.saturating_mul(1000))
    } else {
        at
    };
    if sent_at < now_ms - SEND_WITHIN_MS {
        return Ok(PendingCheck::Withdraw(
            "its play is too old for Last.fm to take",
        ));
    }
    if sent_at < from_ms {
        return Ok(PendingCheck::Withdraw(
            "its play is from before scrobbling was turned on",
        ));
    }
    if queued.attempts == 0 {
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
                "its play's track changed since it was queued",
            ));
        };
        if current != queued.snapshot {
            return Ok(PendingCheck::Refresh(current));
        }
    }
    Ok(PendingCheck::Send {
        timestamp_s: queued.snapshot.timestamp_s,
    })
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

/// A line of a player's log that makes no play yet.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LineToSend {
    /// What it is bound to.
    pub(crate) binding: Binding,
    /// Whose play it is.
    pub(crate) listener: i64,
    /// Its instant.
    pub(crate) at_ms: i64,
    /// How far into the track it was.
    pub(crate) position_ms: Option<i64>,
    /// How long the track is.
    pub(crate) length_ms: Option<i64>,
}

/// What lines of one log that are alike are alike by: the recording, the
/// instant, the position and the length.
type Alike = (i64, i64, Option<i64>, Option<i64>);

/// Which of the plays lines of one log would make would be sent to an account,
/// asked of one line after another in the order of their instants. A play
/// there is takes one of them, and a scrobble the account has stands for one.
#[derive(Debug)]
pub(crate) struct WouldSend {
    account: Id,
    /// The endpoint of the log.
    log: i64,
    /// How many of the lines asked of are alike.
    asked: HashMap<Alike, i64>,
    /// The plays that a scrobble stands for already: each's second and names.
    claimed: Vec<(i64, String, String)>,
}

impl WouldSend {
    pub(crate) fn to(account: Id, log: i64) -> Self {
        Self {
            account,
            log,
            asked: HashMap::new(),
            claimed: Vec::new(),
        }
    }

    /// Whether the play of `line` would be sent, as far as the library says:
    /// it is the account's listener's, it has the names a scrobble takes, it
    /// would join no play there is, and the account has no scrobble of it.
    ///
    /// When `rebound` is `Some((new_clock, periods, overrides))` (previewing a
    /// re-adoption whose `log_clock` differs from the forgotten target's),
    /// existing plays of `self.log` are projected under `new_clock` so spare
    /// plays on other endpoints match what ingest will see after re-derivation.
    pub(crate) fn sends(
        &mut self,
        connection: &Connection,
        line: &LineToSend,
        rebound: Option<(
            ritornel_domain::history::LogClock,
            &[ritornel_domain::history::ZonePeriod],
            &ritornel_domain::history::RecordingOverrides,
        )>,
    ) -> Result<bool, Error> {
        let (endpoint, listener) = endpoint_of(connection, self.account)?;
        if line.listener != listener {
            return Ok(false);
        }
        // Lines alike in two logs are joined one to one: this log's next to
        // a play that none of its own is of. A possible repeat joins none.
        let spare: i64 = if let Some((new_clock, periods, overrides)) = rebound {
            let other_plays: i64 = connection
                .prepare_cached(
                    "SELECT count(DISTINCT pe.id)
                     FROM play_event pe
                     JOIN play_event_observation peo ON peo.play_event_id = pe.id
                     JOIN history_observation o ON o.id = peo.observation_id
                     JOIN observation_device_log d ON d.observation_id = o.id
                                                  AND d.possible_repeat = 0
                     WHERE pe.listener_id = ?1 AND pe.recording_id = ?2 AND pe.event_at_utc_ms = ?3
                       AND d.position_ms IS ?4 AND d.track_length_ms IS ?5
                       AND o.endpoint_id <> ?6",
                )?
                .query_row(
                    (
                        line.listener,
                        line.binding.recording,
                        line.at_ms,
                        line.position_ms,
                        line.length_ms,
                        self.log,
                    ),
                    |row| row.get(0),
                )?;
            let mut stmt = connection.prepare_cached(
                "SELECT o.id, o.source_item_id, d.device_ended_at,
                        held.written_at_ms,
                        max(held.written_at_ms,
                            min(r.read_at_ms, coalesce(held.ended_at_ms - 1, r.read_at_ms))),
                        coalesce(r.host_zone, json_extract(o.payload_json, '$.hostZone')),
                        rec.canonical_id
                 FROM history_observation o
                 JOIN observation_device_log d ON d.observation_id = o.id
                                              AND d.possible_repeat = 0
                 JOIN device_log_read r ON r.id = d.read_id
                 JOIN sync_object held ON held.id = d.sync_object_id
                 LEFT JOIN assignment a
                   ON a.source_item_id = o.source_item_id AND a.superseded_at_ms IS NULL
                 LEFT JOIN recording rec ON rec.id = a.recording_id
                 WHERE o.endpoint_id = ?1 AND o.kind = 'device_log'
                   AND o.listener_id = ?2 AND d.position_ms IS ?3 AND d.track_length_ms IS ?4",
            )?;
            let mut mine_after: i64 = 0;
            let mut rows =
                stmt.query((self.log, line.listener, line.position_ms, line.length_ms))?;
            while let Some(row) = rows.next()? {
                let obs_id: i64 = row.get(0)?;
                let item_id: i64 = row.get(1)?;
                let wall_s: Option<i64> = row.get(2)?;
                let written_at_ms: i64 = row.get(3)?;
                let read_at_ms: i64 = row.get(4)?;
                let host_zone: Option<String> = row.get(5)?;
                let assigned_rec: Option<i64> = row.get(6)?;
                let Some(wall_s) = wall_s else {
                    continue;
                };
                let Some((end_ms, _)) = ritornel_domain::history::device_instant(
                    line.listener,
                    new_clock,
                    wall_s,
                    host_zone.as_deref(),
                    periods,
                ) else {
                    continue;
                };
                if end_ms < written_at_ms || end_ms > read_at_ms {
                    continue;
                }
                let start_ms = ritornel_domain::history::device_start_ms(
                    end_ms,
                    line.position_ms,
                    line.length_ms,
                );
                if start_ms != line.at_ms {
                    continue;
                }
                let rec = match overrides.for_observation(obs_id, self.log, item_id, Some(start_ms))
                {
                    Some((_, chosen)) => chosen.binding.map(|binding| binding.recording),
                    None => assigned_rec,
                };
                if rec == Some(line.binding.recording) {
                    mine_after += 1;
                }
            }
            other_plays - mine_after
        } else {
            connection
                .prepare_cached(
                    "SELECT count(DISTINCT pe.id) - count(DISTINCT CASE WHEN o.endpoint_id = ?6
                                                                  THEN o.id END)
                     FROM play_event pe
                     JOIN play_event_observation peo ON peo.play_event_id = pe.id
                     JOIN history_observation o ON o.id = peo.observation_id
                     JOIN observation_device_log d ON d.observation_id = o.id
                                                  AND d.possible_repeat = 0
                     WHERE pe.listener_id = ?1 AND pe.recording_id = ?2 AND pe.event_at_utc_ms = ?3
                       AND d.position_ms IS ?4 AND d.track_length_ms IS ?5",
                )?
                .query_row(
                    (
                        line.listener,
                        line.binding.recording,
                        line.at_ms,
                        line.position_ms,
                        line.length_ms,
                        self.log,
                    ),
                    |row| row.get(0),
                )?
        };
        let alike = (
            line.binding.recording,
            line.at_ms,
            line.position_ms,
            line.length_ms,
        );
        let before = self.asked.entry(alike).or_default();
        *before += 1;
        if *before <= spare {
            return Ok(false);
        }
        let (title, artist) = connection
            .prepare_cached(&format!(
                "SELECT {NAMES} FROM recording r
                 LEFT JOIN track_appearance ta ON ta.id = ?2
                 {NAME_JOINS}
                 WHERE r.id = ?1"
            ))?
            .query_row((line.binding.recording, line.binding.appearance), |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })?;
        let (Some(title), Some(artist)) = (title, artist) else {
            return Ok(false);
        };
        let seconds = line.at_ms.div_euclid(1000);
        let claimed: Vec<i64> = self
            .claimed
            .iter()
            .filter(|(_, by, of)| same_track(&artist, &title, by, of))
            .map(|(at, ..)| *at)
            .collect();
        if scrobbled_besides(connection, endpoint, seconds, &artist, &title, &claimed)? {
            self.claimed.push((seconds, artist, title));
            return Ok(false);
        }
        Ok(true)
    }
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

/// Which clock bases `unplanned_listens` accepts.
#[derive(Clone, Copy)]
enum ClockScope {
    /// Normal planning for outward sends: plays dated by a trusted clock.
    Trusted,
    /// Post-restore reconciliation: also include `server_wall` plays because
    /// a staged/outbox listen closed after a reboot falls back to `server_wall`
    /// even though the pre-restore server may have dated it `hub_age` and sent
    /// it, and every play dated by a player's clock, whatever its read and its
    /// player's settings are now: one that was sent before is known by its
    /// second and its names.
    OrWall,
}

/// The plays eligible to be sent to the account's endpoint that have no
/// delivery there yet, played from `from_ms` on. A play that comes to be
/// led by another of its listens, such as a resumed listen's predecessor
/// arriving late, has a delivery already if any of its listens was sent,
/// or answered, or refused. One only waiting or withdrawn does not count:
/// it is withdrawn when its turn comes, as its listen no longer leads the
/// play, and the play is sent once, from the listen that does.
fn eligible(
    connection: &Connection,
    endpoint: i64,
    listener: i64,
    from_ms: i64,
) -> Result<Vec<UnplannedListen>, Error> {
    unplanned_listens(connection, endpoint, listener, from_ms, ClockScope::Trusted)
}

fn unplanned_listens(
    connection: &Connection,
    endpoint: i64,
    listener: i64,
    from_ms: i64,
    scope: ClockScope,
) -> Result<Vec<UnplannedListen>, Error> {
    let clock_clause = match scope {
        ClockScope::Trusted => trusted_clock!("peo.observation_id"),
        ClockScope::OrWall => "pe.clock_basis IN ('hub_age', 'server_wall', 'device_wall')",
    };
    let mut statement = connection.prepare(&format!(
        "SELECT peo.observation_id, pe.event_at_utc_ms, pe.clock_basis, pe.time_precision_ms,
                {NAMES}, pe.track_duration_ms
         FROM play_event pe
         JOIN play_event_observation peo ON peo.play_event_id = pe.id AND peo.role = 'primary'
         JOIN history_observation o ON o.id = peo.observation_id AND o.kind IN {OURS}
         JOIN recording r ON r.id = pe.recording_id
         LEFT JOIN track_appearance ta ON ta.id = pe.appearance_id
         {NAME_JOINS}
         WHERE pe.listener_id = ?1 AND pe.event_at_utc_ms >= ?3
           AND pe.counts = 1 AND pe.excluded = 0 AND pe.evidence_class = 'observed'
           AND {clock_clause}
           AND NOT EXISTS (SELECT 1 FROM play_event_observation x
                           JOIN history_observation xo ON xo.id = x.observation_id
                           WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?2)
           AND NOT EXISTS (SELECT 1 FROM history_delivery d
                           JOIN play_event_observation y ON y.observation_id = d.observation_id
                           WHERE y.play_event_id = pe.id AND d.endpoint_id = ?2
                             AND (d.observation_id = peo.observation_id
                                  OR d.state NOT IN ('pending', 'withdrawn')))
         ORDER BY pe.event_at_utc_ms, peo.observation_id"
    ))?;
    struct RowData {
        observation: i64,
        at_ms: i64,
        clock_basis: String,
        time_precision_ms: i64,
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        album_artist: Option<String>,
        track_number: Option<i64>,
        duration_ms: Option<i64>,
    }
    let rows = statement.query_map((listener, endpoint, from_ms), |row| {
        Ok(RowData {
            observation: row.get(0)?,
            at_ms: row.get(1)?,
            clock_basis: row.get(2)?,
            time_precision_ms: row.get(3)?,
            title: row.get(4)?,
            artist: row.get(5)?,
            album: row.get(6)?,
            album_artist: row.get(7)?,
            track_number: row.get(8)?,
            duration_ms: row.get(9)?,
        })
    })?;
    let mut found = Vec::new();
    let mut periods = None;
    for row in rows {
        let row = row?;
        // A play whose track shows no artist or no title cannot be sent.
        let (Some(title), Some(artist)) = (row.title, row.artist) else {
            continue;
        };
        if matches!(scope, ClockScope::Trusted) && row.clock_basis == "device_wall" {
            let periods = match periods.as_ref() {
                Some(periods) => periods,
                None => periods.insert(crate::history_store::zone_periods(connection)?),
            };
            if !device_read_clock_ok(connection, row.observation, listener, periods)? {
                continue;
            }
        }
        found.push(UnplannedListen {
            observation: row.observation,
            at_ms: row.at_ms,
            clock_basis: row.clock_basis,
            time_precision_ms: row.time_precision_ms,
            artist,
            title,
            album: row.album,
            album_artist: row.album_artist,
            track_number: row.track_number,
            duration_ms: row.duration_ms,
        });
    }
    Ok(found)
}

impl LibraryStore {
    /// The names a play of this track appearance would be scrobbled under,
    /// followed through its redirect. `None` for one the library no longer
    /// has, or that shows no artist or no title, which cannot be sent.
    pub fn playing(&self, appearance: Id) -> Result<Option<Playing>, Error> {
        self.read(move |connection| {
            let found = connection
                .query_row(
                    &format!(
                        "SELECT {NAMES}, ta.public_id FROM track_appearance ta
                         JOIN recording r ON r.id = (SELECT canonical_id FROM recording WHERE id = ta.recording_id)
                         {NAME_JOINS}
                         WHERE ta.id =
                           (SELECT canonical_id FROM track_appearance WHERE public_id = ?1)"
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
            Ok(
                found.and_then(|(title, artist, album, album_artist, track_number, appearance)| {
                    Some(Playing {
                        appearance,
                        artist: artist?,
                        title: title?,
                        album,
                        album_artist,
                        track_number,
                    })
                }),
            )
        })
    }

    /// Records a pending delivery to the account for every play eligible
    /// to be sent there that has none, played from `from_ms` on and within
    /// [`SEND_WITHIN_MS`] of now. Returns how many it recorded; with none
    /// it writes nothing.
    pub fn plan_deliveries(&self, account: Id, from_ms: i64) -> Result<usize, Error> {
        let from_ms = from_ms.max(self.clock_now_ms() - SEND_WITHIN_MS);
        let found = self.read(move |connection| {
            let (endpoint, listener) = endpoint_of(connection, account)?;
            eligible(connection, endpoint, listener, from_ms)
        })?;
        if found.is_empty() {
            return Ok(0);
        }
        let written = self.write(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            },
            move |write| {
                let connection = write.connection();
                let (endpoint, listener) = endpoint_of(connection, account)?;
                // While a restore hold is active for this account, defer the
                // `already_scrobbled` withdrawal check until `release_hold`
                // clears the hold: batches committed mid-sync before
                // `release_hold` runs may be echoes of plays the pre-restore
                // server sent after the backup, which `release_hold` reconciles
                // as `accepted` instead of leaving separate from the listen.
                let is_held = held_of(connection, account)?.is_some();
                // Read again inside the transaction: what was eligible a
                // moment ago and is still.
                let found = eligible(connection, endpoint, listener, from_ms)?;
                let mut pending = 0;
                for play in &found {
                    // A play another player already scrobbled to the account
                    // is recorded as withdrawn, so that it is not looked at
                    // again, and is never sent.
                    let seconds = play.at_ms.div_euclid(1000);
                    let (state, detail) = if !is_held
                        && already_scrobbled(
                            connection,
                            endpoint,
                            seconds,
                            &play.artist,
                            &play.title,
                        )? {
                        ("withdrawn", Some(ALREADY_SCROBBLED))
                    } else {
                        pending += 1;
                        ("pending", None)
                    };
                    connection
                        .prepare_cached(
                            "INSERT INTO history_delivery
                               (observation_id, endpoint_id, state, sent_timestamp_s, artist, title,
                                album, album_artist, track_number, duration_ms, created_at_ms,
                                updated_at_ms, rev, detail)
                             VALUES (?1, ?2, ?13, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?11, ?12)",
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
                        ])?;
                }
                Ok(pending.to_string())
            },
        )?;
        Ok(written.result_json.parse().unwrap_or(0))
    }

    /// Takes up to `limit` pending deliveries to the account that are due,
    /// oldest first and each of its own second, and marks them `sending`
    /// in the same transaction, before anything is sent. Each is checked
    /// again there against its play as it is now and against `from_ms`,
    /// the time scrobbling was last turned on: a never-attempted delivery
    /// whose metadata changed is refreshed in place, while one that may no
    /// longer be sent (or changed after an earlier attempt) is `withdrawn`,
    /// with why, and is never sent. While the account is held after a backup
    /// restore, or with none due, it writes nothing.
    pub fn take_due_deliveries(
        &self,
        account: Id,
        from_ms: i64,
        limit: usize,
    ) -> Result<Vec<Due>, Error> {
        let now = self.clock_now_ms();
        let due = move |connection: &Connection| -> Result<Vec<i64>, Error> {
            let (endpoint, _) = endpoint_of(connection, account)?;
            if held_of(connection, account)?.is_some() {
                return Ok(Vec::new());
            }
            let mut statement = connection.prepare_cached(
                "SELECT id
                 FROM history_delivery
                 WHERE endpoint_id = ?1 AND state = 'pending'
                   AND (next_attempt_at_ms IS NULL OR next_attempt_at_ms <= ?2)
                 ORDER BY sent_timestamp_s, id",
            )?;
            let rows = statement.query_map((endpoint, now), |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        if self.read(due)?.is_empty() {
            return Ok(Vec::new());
        }
        let hub = self.hub();
        let written = self.write(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            },
            move |write| {
                let connection = write.connection();
                let (endpoint, _) = endpoint_of(connection, account)?;
                let mut seconds = std::collections::BTreeSet::new();
                let mut taken = Vec::new();
                for delivery in due(connection)? {
                    if taken.len() == limit {
                        break;
                    }
                    let (timestamp_s, refresh) =
                        match check_pending(connection, delivery, endpoint, from_ms, now)? {
                            PendingCheck::Withdraw(why) => {
                                connection
                                    .prepare_cached(
                                        "UPDATE history_delivery
                                         SET state = 'withdrawn', detail = ?2, updated_at_ms = ?3,
                                             rev = ?4
                                         WHERE id = ?1",
                                    )?
                                    .execute((delivery, why, write.now_ms(), write.rev()))?;
                                continue;
                            }
                            PendingCheck::Scrobbled {
                                timestamp_s,
                                artist,
                                title,
                            } => {
                                connection
                                    .prepare_cached(
                                        "UPDATE history_delivery
                                         SET state = 'withdrawn', detail = ?2, updated_at_ms = ?3,
                                             rev = ?4, sent_timestamp_s = ?5, artist = ?6,
                                             title = ?7
                                         WHERE id = ?1",
                                    )?
                                    .execute(rusqlite::params![
                                        delivery,
                                        ALREADY_SCROBBLED,
                                        write.now_ms(),
                                        write.rev(),
                                        timestamp_s,
                                        artist,
                                        title,
                                    ])?;
                                continue;
                            }
                            PendingCheck::Send { timestamp_s } => (timestamp_s, None),
                            PendingCheck::Refresh(snapshot) => {
                                (snapshot.timestamp_s, Some(snapshot))
                            }
                        };
                    // The service ties an answer to a play by its time alone.
                    if !seconds.insert(timestamp_s) {
                        continue;
                    }
                    // Sent by this server, the hub: the row says so, for the
                    // day a satellite may send one itself.
                    if let Some(snapshot) = refresh {
                        connection
                            .prepare_cached(
                                "UPDATE history_delivery
                                 SET state = 'sending', attempts = attempts + 1,
                                     sent_timestamp_s = ?2, artist = ?3, title = ?4,
                                     album = ?5, album_artist = ?6, track_number = ?7,
                                     duration_ms = ?8, updated_at_ms = ?9, rev = ?10,
                                     sent_by_server_id = (SELECT id FROM server WHERE public_id = ?11)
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
                    } else {
                        connection
                            .prepare_cached(
                                "UPDATE history_delivery
                                 SET state = 'sending', attempts = attempts + 1, updated_at_ms = ?2,
                                     rev = ?3,
                                     sent_by_server_id = (SELECT id FROM server WHERE public_id = ?4)
                                 WHERE id = ?1",
                            )?
                            .execute((delivery, write.now_ms(), write.rev(), hub.as_bytes()))?;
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

    /// Records what became of deliveries that were taken to be sent.
    pub fn settle_deliveries(&self, settled: Vec<(i64, Settled)>) -> Result<(), Error> {
        if settled.is_empty() {
            return Ok(());
        }
        self.write(
            WriteRequest {
                method: DELIVERY_METHOD,
                command: None,
                client: None,
            },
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
                    let changed = connection
                        .prepare_cached(
                            "UPDATE history_delivery
                             SET state = ?2, accepted_artist = ?3, accepted_title = ?4,
                                 ignored_code = ?5, detail = ?6, next_attempt_at_ms = ?7,
                                 updated_at_ms = ?8, rev = ?9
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
    /// reached the service, and it is never sent again. Run at start.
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
            },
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

/// The legacy global setting key written by older backups before restore
/// holds were scoped per account. Retained for reading and expanding older
/// backups cleanly on open or release.
pub(crate) const HELD_SETTING: &str = "scrobbling.held_until_import";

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
        connection.prepare_cached("SELECT public_id FROM service_account ORDER BY id")?;
    let rows = statement.query_map([], |row| Ok(Id::from_bytes(row.get(0)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn held_row(connection: &Connection, key: &str) -> Result<Option<Held>, Error> {
    Ok(connection
        .query_row(
            "SELECT json_extract(value_json, '$.takenAtMs'),
                    json_extract(value_json, '$.sinceMs')
             FROM library_setting WHERE key = ?1",
            [key],
            |row| {
                Ok(Held {
                    taken_at_ms: row.get(0)?,
                    since_ms: row.get(1)?,
                })
            },
        )
        .optional()?)
}

fn held_of(connection: &Connection, account: Id) -> Result<Option<Held>, Error> {
    if let Some(held) = held_row(connection, &held_key(account))? {
        return Ok(Some(held));
    }
    held_row(connection, HELD_SETTING)
}

fn any_held(connection: &Connection) -> Result<Option<Held>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT json_extract(value_json, '$.takenAtMs'),
                json_extract(value_json, '$.sinceMs')
         FROM library_setting
         WHERE key = ?1 OR (key >= ?2 AND key < ?3)
         ORDER BY key",
    )?;
    let rows: Vec<Held> = statement
        .query_map((HELD_SETTING, HELD_PREFIX, HELD_PREFIX_END), |row| {
            Ok(Held {
                taken_at_ms: row.get(0)?,
                since_ms: row.get(1)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let Some(first) = rows.first().copied() else {
        return Ok(None);
    };
    let taken_at_ms = rows
        .iter()
        .map(|held| held.taken_at_ms)
        .min()
        .unwrap_or(first.taken_at_ms);
    let since_ms = if rows.iter().any(|held| held.since_ms.is_none()) {
        None
    } else {
        rows.iter().filter_map(|held| held.since_ms).min()
    };
    Ok(Some(Held {
        taken_at_ms,
        since_ms,
    }))
}

/// Upserts a per-account hold row at `key`, keeping the earliest `takenAtMs`
/// and earliest `sinceMs` across any existing row and the incoming values.
fn upsert_hold(
    connection: &Connection,
    key: &str,
    taken_at_ms: i64,
    since_ms: Option<i64>,
    rev: i64,
) -> Result<(), Error> {
    let existing = held_row(connection, key)?;
    let taken = existing.map_or(taken_at_ms, |held| held.taken_at_ms.min(taken_at_ms));
    let since = match (existing.and_then(|held| held.since_ms), since_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };
    let value = match since {
        Some(since_ms) => serde_json::json!({ "takenAtMs": taken, "sinceMs": since_ms }),
        None => serde_json::json!({ "takenAtMs": taken }),
    };
    connection
        .prepare_cached(
            "INSERT INTO library_setting (key, value_json, rev)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
        )?
        .execute((key, value.to_string(), rev))?;
    Ok(())
}

/// Expands a legacy global [`HELD_SETTING`] row into per-account holds for
/// every `service_account`, preserving the earliest `takenAtMs` and any
/// `sinceMs`, then deletes the global key.
fn expand_legacy_hold(write: &crate::library_store::Write<'_>) -> Result<(), Error> {
    let connection = write.connection();
    let Some(legacy) = held_row(connection, HELD_SETTING)? else {
        return Ok(());
    };
    let accounts = service_accounts(connection)?;
    if accounts.is_empty() {
        return Ok(());
    }
    for account in accounts {
        upsert_hold(
            connection,
            &held_key(account),
            legacy.taken_at_ms,
            legacy.since_ms,
            write.rev(),
        )?;
    }
    connection.execute("DELETE FROM library_setting WHERE key = ?1", [HELD_SETTING])?;
    Ok(())
}

/// Writes per-account restore holds into the library at `connection`, a
/// backup's copy taken at `taken_at_ms`, for every `service_account` present:
/// a library with any account may have pending deliveries, unplanned listens,
/// staged listens in `server.db`, or listens sitting in a satellite's outbox
/// that the service accepts after the backup is taken. With no service
/// accounts, nothing is written. Its revision is the copy's last, since the
/// copy is not a write of the library's own. Returns whether any hold was
/// written.
pub(crate) fn hold_sending(connection: &Connection, taken_at_ms: i64) -> Result<bool, Error> {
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
    let legacy_taken = held_row(connection, HELD_SETTING)?.map(|held| held.taken_at_ms);
    let base_taken = legacy_taken.map_or(taken_at_ms, |legacy| legacy.min(taken_at_ms));
    let mut earliest_taken = base_taken;
    for account in accounts {
        let key = held_key(account);
        let existing_taken = held_row(connection, &key)?.map(|held| held.taken_at_ms);
        let effective_taken =
            existing_taken.map_or(base_taken, |existing| existing.min(base_taken));
        earliest_taken = earliest_taken.min(effective_taken);
        // On a fresh backup copy, clear any prior `sinceMs` so the restored
        // server stamps its own start time when opened.
        connection
            .prepare_cached(
                "INSERT INTO library_setting (key, value_json, rev)
                 VALUES (?1, json_object('takenAtMs', ?2), ?3)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
            )?
            .execute((&key, effective_taken, rev))?;
    }
    // Also write the legacy global hold key so older binaries (or a revert)
    // still hold scrobbling on restore; newer binaries expand and remove it
    // on first open (`opened_restored` / `release_hold`).
    connection
        .prepare_cached(
            "INSERT INTO library_setting (key, value_json, rev)
             VALUES (?1, json_object('takenAtMs', ?2), ?3)
             ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
        )?
        .execute((HELD_SETTING, earliest_taken, rev))?;
    // Clear any post-restore window from an earlier restore so a restore of
    // this new backup reconciles cleanly after its own import finishes.
    connection.execute(
        "DELETE FROM library_setting WHERE key >= ?1 AND key < ?2",
        (RESTORED_PREFIX, RESTORED_PREFIX_END),
    )?;
    Ok(true)
}

/// Scrobbling held back after a restore, until an import has run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    /// When the backup restored was taken.
    pub taken_at_ms: i64,
    /// When this server first opened the library restored: since then,
    /// nothing is sent. `None` until it has.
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
/// `[min_s, max_s]` that do not already corroborate any listen play.
fn unmatched_imports_in(
    connection: &Connection,
    endpoint: i64,
    min_s: i64,
    max_s: i64,
) -> Result<Vec<UnmatchedImport>, Error> {
    let min_ms = min_s.saturating_mul(1000);
    let max_ms = max_s.saturating_mul(1000);
    let mut statement = connection.prepare_cached(&format!(
        "SELECT o.id, i.played_at_utc_ms, i.artist, i.title
         FROM observation_import i
         JOIN history_observation o ON o.id = i.observation_id
         WHERE o.endpoint_id = ?1
           AND i.played_at_utc_ms BETWEEN ?2 AND ?3
           AND i.played_at_utc_ms % 1000 = 0
           AND NOT EXISTS (
             SELECT 1 FROM play_event_observation x
             JOIN play_event pe ON pe.id = x.play_event_id
             WHERE x.observation_id = i.observation_id
               AND (pe.excluded = 1
                    OR EXISTS (SELECT 1 FROM play_event_observation y
                               JOIN history_observation yo
                                 ON yo.id = y.observation_id AND yo.kind IN {OURS}
                               WHERE y.play_event_id = pe.id))
           )
         ORDER BY o.id"
    ))?;
    let rows = statement.query_map((endpoint, min_ms, max_ms), |row| {
        let at_ms: i64 = row.get(1)?;
        Ok(UnmatchedImport {
            observation: row.get(0)?,
            seconds: at_ms.div_euclid(1000),
            artist: row.get(2)?,
            title: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The current track snapshot of a delivery's play, when that delivery's
/// listen still leads a counted, non-excluded, bound, dated play.
fn current_play_snapshot(
    connection: &Connection,
    delivery: i64,
) -> Result<Option<Snapshot>, Error> {
    let found = connection
        .prepare_cached(&format!(
            "SELECT pe.event_at_utc_ms, {NAMES}, pe.track_duration_ms
             FROM history_delivery d
             JOIN play_event_observation peo
               ON peo.observation_id = d.observation_id AND peo.role = 'primary'
             JOIN play_event pe ON pe.id = peo.play_event_id
             JOIN recording r ON r.id = pe.recording_id
             LEFT JOIN track_appearance ta ON ta.id = pe.appearance_id
             {NAME_JOINS}
             WHERE d.id = ?1 AND pe.counts = 1 AND pe.excluded = 0
               AND pe.event_at_utc_ms IS NOT NULL"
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

/// Derived information for a `device_wall` candidate used during post-restore
/// shifted matching: its opposite-`log_clock` start second (if interpretable)
/// and the file-lifetime bounds (`written_at_ms`, `max_end_ms`, `elapsed_ms`)
/// that any shifted play end must satisfy.
#[derive(Debug, Clone, Copy)]
struct DeviceShift {
    alt_play_s: Option<i64>,
    written_at_ms: i64,
    max_end_ms: i64,
    elapsed_ms: i64,
}

impl DeviceShift {
    /// Whether an import at `import_s` implies a whole-second play end instant
    /// inside this file's lifetime on the device (and no later than
    /// `max_at_ms`, if given).
    ///
    /// A device log records whole-second ends (`end_s * 1000`), and the
    /// scrobbled start second is `(end_s * 1000 - elapsed_ms).div_euclid(1000)`,
    /// which inverts uniquely to `end_s = import_s + ceil(elapsed_ms / 1000)`.
    fn allows_import(&self, import_s: i64, max_at_ms: Option<i64>) -> bool {
        let elapsed_s = self.elapsed_ms.max(0).saturating_add(999).div_euclid(1000);
        let Some(end_ms) = import_s
            .checked_add(elapsed_s)
            .and_then(|s| s.checked_mul(1000))
        else {
            return false;
        };
        let upper = max_at_ms.map_or(self.max_end_ms, |cap| self.max_end_ms.min(cap));
        end_ms >= self.written_at_ms && end_ms <= upper
    }
}

/// One candidate play to reconcile during `release_hold` or late ingest.
enum ReconcileCandidate {
    Pending {
        delivery: i64,
        attempted: bool,
        queued_s: i64,
        queued_artist: String,
        queued_title: String,
        refresh: Option<Snapshot>,
        device_shift: Option<DeviceShift>,
    },
    Unplanned {
        listen: UnplannedListen,
        device_shift: Option<DeviceShift>,
    },
}

impl ReconcileCandidate {
    /// Shift info when this candidate may match a time-shifted import under the
    /// opposite `log_clock` or a quarter-hour zone offset during restore
    /// reconciliation. Attempted pending deliveries keep their queued second on
    /// every retry, so they never carry shift info.
    fn device_shift(&self) -> Option<DeviceShift> {
        match self {
            Self::Pending {
                attempted,
                device_shift,
                ..
            } => (!*attempted).then_some(*device_shift).flatten(),
            Self::Unplanned { device_shift, .. } => *device_shift,
        }
    }

    fn observation(&self) -> Option<i64> {
        match self {
            Self::Pending { .. } => None,
            Self::Unplanned { listen, .. } => Some(listen.observation),
        }
    }
}

/// Deterministic maximum bipartite matching between restore candidates and
/// unmatched imports. Maximizes total matched plays first, breaking ties by
/// each candidate's ordered edge preference (refreshed metadata over queued
/// metadata; closer timestamp over farther; earlier import observation first).
fn match_reconcile_candidates(
    edges: &[Vec<(usize, Option<Snapshot>)>],
) -> BTreeMap<usize, (usize, Option<Snapshot>)> {
    let mut matched_import: HashMap<usize, (usize, Option<Snapshot>)> = HashMap::new();

    fn augment(
        u: usize,
        edges: &[Vec<(usize, Option<Snapshot>)>],
        seen: &mut BTreeSet<usize>,
        matched_import: &mut HashMap<usize, (usize, Option<Snapshot>)>,
    ) -> bool {
        let Some(adj) = edges.get(u) else {
            return false;
        };
        for (imp, refresh) in adj {
            if !matched_import.contains_key(imp) && seen.insert(*imp) {
                matched_import.insert(*imp, (u, refresh.clone()));
                return true;
            }
        }
        for (imp, refresh) in adj {
            if !seen.insert(*imp) {
                continue;
            }
            if let Some((prev, _)) = matched_import.get(imp).cloned()
                && augment(prev, edges, seen, matched_import)
            {
                matched_import.insert(*imp, (u, refresh.clone()));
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
        .map(|(imp, (u, refresh))| (u, (imp, refresh)))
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
/// imported. A second that holds another candidate, by its time or within
/// its clock's tolerance, or another unmatched scrobble, is passed over, so
/// that a scrobble another player sent beside ours is never taken for it.
fn match_corrected(
    candidates: &[ReconcileCandidate],
    imports: &[UnmatchedImport],
    matched: &mut BTreeMap<usize, (usize, Option<Snapshot>)>,
) {
    let taken: BTreeSet<usize> = matched.values().map(|(import, _)| *import).collect();
    let mut claims: BTreeMap<i64, BTreeSet<usize>> = BTreeMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        for at in sent_at(candidate) {
            for near in
                at.second.saturating_sub(at.tolerance)..=at.second.saturating_add(at.tolerance)
            {
                claims.entry(near).or_default().insert(index);
            }
        }
    }
    let mut at_second: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
    for (index, import) in imports.iter().enumerate() {
        at_second.entry(import.seconds).or_default().push(index);
    }
    for (index, candidate) in candidates.iter().enumerate() {
        if matched.contains_key(&index) {
            continue;
        }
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
                matched.insert(index, (import, at.refresh.cloned()));
                break;
            }
        }
    }
}

/// Maximum offset between any two IANA time zones (UTC-12 to UTC+14), used
/// conservatively during post-restore reconciliation for `device_wall` plays so
/// a `log_clock` flip or zone change between backup and restore still matches
/// the scrobble that was already sent.
const DEVICE_CLOCK_SHIFT_S: i64 = 26 * 3600;
const DEVICE_CLOCK_SHIFT_MS: i64 = DEVICE_CLOCK_SHIFT_S * 1000;
/// All modern IANA zone offsets are multiples of 15 minutes.
const QUARTER_HOUR_S: i64 = 15 * 60;

/// Tolerance in whole seconds for matching an unplanned listen during restore
/// reconciliation: exact second for `hub_age`, bounded by `time_precision_ms`
/// (5 seconds) for `server_wall` listens whose dating can shift after a reboot.
fn restore_tolerance_s(clock_basis: &str, time_precision_ms: i64) -> i64 {
    if clock_basis == "server_wall" {
        (time_precision_ms / 1000).max(0)
    } else {
        0
    }
}

/// Opposite-`log_clock` start second and file-lifetime bounds for a
/// `device_log` observation, used conservatively during post-restore
/// reconciliation.
fn device_shift_info(
    connection: &Connection,
    observation: i64,
    periods: &[ritornel_domain::history::ZonePeriod],
) -> Result<Option<DeviceShift>, Error> {
    let found = connection
        .prepare_cached(concat!(
            "SELECT o.listener_id, d.device_ended_at, d.position_ms, d.track_length_ms,
                    coalesce(r.host_zone, json_extract(o.payload_json, '$.hostZone')), ",
            crate::history_store::endpoint_log_clock_sql!("o.endpoint_id"),
            ", held.written_at_ms,
                    max(held.written_at_ms,
                        min(r.read_at_ms, coalesce(held.ended_at_ms - 1, r.read_at_ms)))
             FROM history_observation o
             JOIN observation_device_log d ON d.observation_id = o.id
             JOIN device_log_read r ON r.id = d.read_id
             JOIN sync_object held ON held.id = d.sync_object_id
             WHERE o.id = ?1"
        ))?
        .query_row([observation], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })
        .optional()?;
    let Some((
        listener,
        wall_s,
        position_ms,
        length_ms,
        host_zone,
        log_clock,
        written_at_ms,
        max_end_ms,
    )) = found
    else {
        return Ok(None);
    };
    let elapsed_ms =
        i64::MAX - ritornel_domain::history::device_start_ms(i64::MAX, position_ms, length_ms);
    let current = ritornel_domain::history::LogClock::parse(&log_clock)
        .unwrap_or(ritornel_domain::history::LogClock::Local);
    let alt_play_s = wall_s
        .and_then(|wall_s| {
            ritornel_domain::history::device_instant(
                listener,
                current.other(),
                wall_s,
                host_zone.as_deref(),
                periods,
            )
        })
        .map(|(alt_end_ms, _)| {
            ritornel_domain::history::device_start_ms(alt_end_ms, position_ms, length_ms)
                .div_euclid(1000)
        });
    Ok(Some(DeviceShift {
        alt_play_s,
        written_at_ms,
        max_end_ms,
        elapsed_ms,
    }))
}

/// Matched restore candidates keyed by candidate index -> `(import_idx, refresh)`.
type ReconcileMatches = BTreeMap<usize, (usize, Option<Snapshot>)>;

/// Runs one locked matching tier over currently unmatched candidates and
/// untaken imports, committing the tier's pairs before later tiers run so a
/// shifted tier can never reroute or steal an exact match.
fn match_tier(
    candidates: &[ReconcileCandidate],
    matched: &mut ReconcileMatches,
    taken: &mut BTreeSet<usize>,
    mut edges_for: impl FnMut(
        usize,
        &ReconcileCandidate,
        &ReconcileMatches,
        &BTreeSet<usize>,
    ) -> Vec<(usize, Option<Snapshot>)>,
) {
    let edges: Vec<Vec<(usize, Option<Snapshot>)>> = candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| {
            if matched.contains_key(&idx) {
                Vec::new()
            } else {
                edges_for(idx, cand, matched, taken)
            }
        })
        .collect();
    for (cand_idx, (imp_idx, chosen)) in match_reconcile_candidates(&edges) {
        taken.insert(imp_idx);
        matched.insert(cand_idx, (imp_idx, chosen));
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
/// tolerance) `same_track` matching across all candidates.
fn match_exact_tier(
    candidates: &[ReconcileCandidate],
    imports: &[UnmatchedImport],
    by_second: &BTreeMap<i64, Vec<usize>>,
) -> ReconcileMatches {
    let mut matched = BTreeMap::new();
    let mut taken = BTreeSet::new();
    match_tier(
        candidates,
        &mut matched,
        &mut taken,
        |_idx, cand, _matched, taken| {
            let mut adj = Vec::new();
            let mut seen_imp = BTreeSet::new();
            for at in preferred_sends(cand) {
                let lo = at.second.saturating_sub(at.tolerance);
                let hi = at.second.saturating_add(at.tolerance);
                let mut found: Vec<(u64, i64, usize)> = Vec::new();
                for (&sec, indices) in by_second.range(lo..=hi) {
                    for &imp_idx in indices {
                        if taken.contains(&imp_idx) {
                            continue;
                        }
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
                        adj.push((imp_idx, at.refresh.cloned()));
                    }
                }
            }
            adj
        },
    );
    matched
}

/// Shifted restore tiers for eligible `device_wall` candidates, run only after
/// both exact `same_track` and exact-second `corrected_track` matches are
/// locked:
/// 1. Opposite `log_clock` (`alt_play_s`), within the file's lifetime bounds.
/// 2. Quarter-hour zone shift within 26 hours, within the file's lifetime bounds.
///
/// Never takes an import whose second is the exact second of another still-
/// unmatched candidate of the same (or service-corrected) track, or where
/// `import_claimed_exact` reports another unmatched play in `play_event`.
fn match_shifted_tiers(
    candidates: &[ReconcileCandidate],
    imports: &[UnmatchedImport],
    by_second: &BTreeMap<i64, Vec<usize>>,
    matched: &mut ReconcileMatches,
    max_end_ms: Option<i64>,
    import_claimed_exact: &dyn Fn(usize, &UnmatchedImport, &ReconcileMatches) -> bool,
) {
    let mut taken: BTreeSet<usize> = matched.values().map(|(imp, _)| *imp).collect();
    let reserved = |cand_idx: usize, imp: &UnmatchedImport, matched: &ReconcileMatches| -> bool {
        if import_claimed_exact(cand_idx, imp, matched) {
            return true;
        }
        candidates.iter().enumerate().any(|(other_idx, other)| {
            other_idx != cand_idx
                && !matched.contains_key(&other_idx)
                && sent_at(other).into_iter().any(|at| {
                    at.second == imp.seconds
                        && (same_track(at.artist, at.title, &imp.artist, &imp.title)
                            || corrected_track(at.artist, at.title, &imp.artist, &imp.title))
                })
        })
    };

    // Opposite `log_clock` (`alt_play_s`).
    match_tier(
        candidates,
        matched,
        &mut taken,
        |idx, cand, matched, taken| {
            let Some(shift) = cand.device_shift() else {
                return Vec::new();
            };
            let Some(alt_s) = shift.alt_play_s else {
                return Vec::new();
            };
            if !shift.allows_import(alt_s, max_end_ms) {
                return Vec::new();
            }
            let Some(indices) = by_second.get(&alt_s) else {
                return Vec::new();
            };
            let mut adj = Vec::new();
            let mut seen_imp = BTreeSet::new();
            for at in preferred_sends(cand) {
                for &imp_idx in indices {
                    if taken.contains(&imp_idx) {
                        continue;
                    }
                    if let Some(imp) = imports.get(imp_idx)
                        && same_track(at.artist, at.title, &imp.artist, &imp.title)
                        && !reserved(idx, imp, matched)
                        && seen_imp.insert(imp_idx)
                    {
                        adj.push((imp_idx, at.refresh.cloned()));
                    }
                }
            }
            adj
        },
    );

    // Quarter-hour time-zone shift within 26 hours.
    match_tier(
        candidates,
        matched,
        &mut taken,
        |idx, cand, matched, taken| {
            let Some(shift) = cand.device_shift() else {
                return Vec::new();
            };
            let mut adj = Vec::new();
            let mut seen_imp = BTreeSet::new();
            for at in preferred_sends(cand) {
                let lo = at.second.saturating_sub(DEVICE_CLOCK_SHIFT_S);
                let hi = at.second.saturating_add(DEVICE_CLOCK_SHIFT_S);
                let mut found: Vec<(u64, i64, usize)> = Vec::new();
                for (&sec, indices) in by_second.range(lo..=hi) {
                    let diff = sec.abs_diff(at.second);
                    if diff == 0
                        || diff > DEVICE_CLOCK_SHIFT_S as u64
                        || (sec - at.second).rem_euclid(QUARTER_HOUR_S) != 0
                        || !shift.allows_import(sec, max_end_ms)
                    {
                        continue;
                    }
                    for &imp_idx in indices {
                        if taken.contains(&imp_idx) {
                            continue;
                        }
                        if let Some(imp) = imports.get(imp_idx)
                            && same_track(at.artist, at.title, &imp.artist, &imp.title)
                            && !reserved(idx, imp, matched)
                        {
                            found.push((diff, imp.observation, imp_idx));
                        }
                    }
                }
                found.sort_unstable();
                for (_, _, imp_idx) in found {
                    if seen_imp.insert(imp_idx) {
                        adj.push((imp_idx, at.refresh.cloned()));
                    }
                }
            }
            adj
        },
    );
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
               (observation_id, endpoint_id, state, sent_timestamp_s, artist,
                title, album, album_artist, track_number, duration_ms,
                accepted_artist, accepted_title, created_at_ms, updated_at_ms,
                rev, detail)
             VALUES (?1, ?2, 'accepted', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                     ?12, ?12, ?13, ?14)",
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
    let existing: Option<(i64, i64)> = connection
        .query_row(
            "SELECT json_extract(value_json, '$.takenAtMs'),
                    json_extract(value_json, '$.reconciledAtMs')
             FROM library_setting WHERE key = ?1",
            [&key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (taken, reconciled) = existing.map_or((taken_at_ms, now), |(prev_taken, prev_rec)| {
        (prev_taken.min(taken_at_ms), prev_rec.max(now))
    });
    let value = serde_json::json!({
        "takenAtMs": taken,
        "reconciledAtMs": reconciled,
    });
    connection.execute(
        "INSERT INTO library_setting (key, value_json, rev)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
        (&key, value.to_string(), write.rev()),
    )?;
    prune_expired_restored_windows(connection, now)?;
    Ok(())
}

fn prune_expired_restored_windows(connection: &Connection, now_ms: i64) -> Result<(), Error> {
    let cutoff = now_ms.saturating_sub(SEND_WITHIN_MS);
    connection.execute(
        "DELETE FROM library_setting
         WHERE key >= ?1 AND key < ?2
           AND json_extract(value_json, '$.reconciledAtMs') < ?3",
        (RESTORED_PREFIX, RESTORED_PREFIX_END, cutoff),
    )?;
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
/// plays, using the same locked tiered matching as `release_hold` so exact
/// matches across the whole batch (and existing plays) always win before any
/// time-shifted `device_wall` match.
pub(crate) fn reconcile_late_listens(
    write: &crate::library_store::Write<'_>,
    observations: &[i64],
    rule: PlayRule,
) -> Result<(), Error> {
    if observations.is_empty() {
        return Ok(());
    }
    let connection = write.connection();
    let windows: Vec<(String, i64, i64)> = connection
        .prepare_cached(
            "SELECT key,
                    json_extract(value_json, '$.takenAtMs'),
                    json_extract(value_json, '$.reconciledAtMs')
             FROM library_setting
             WHERE key >= ?1 AND key < ?2
             ORDER BY key",
        )?
        .query_map((RESTORED_PREFIX, RESTORED_PREFIX_END), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    if windows.is_empty() {
        return Ok(());
    }
    let periods = crate::history_store::zone_periods(connection)?;
    let now = write.now_ms();
    let cutoff = now.saturating_sub(SEND_WITHIN_MS);
    let mut had_expired = false;
    for (key, taken_at_ms, reconciled_at_ms) in windows {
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
        let min_at_ms = taken_at_ms.saturating_sub(SEND_WITHIN_MS);
        let max_device_at_ms = reconciled_at_ms.saturating_add(DEVICE_CLOCK_SHIFT_MS);
        let mut seen_primary = BTreeSet::new();
        let mut candidates: Vec<ReconcileCandidate> = Vec::new();
        for &observation in observations {
            let listen = connection
                .prepare_cached(&format!(
                    "SELECT primary_peo.observation_id, pe.event_at_utc_ms, pe.clock_basis,
                            pe.time_precision_ms, {NAMES}, pe.track_duration_ms
                     FROM play_event_observation mine
                     JOIN play_event pe ON pe.id = mine.play_event_id
                     JOIN play_event_observation primary_peo
                       ON primary_peo.play_event_id = pe.id AND primary_peo.role = 'primary'
                     JOIN history_observation o
                       ON o.id = primary_peo.observation_id AND o.kind IN {OURS}
                     JOIN recording r ON r.id = pe.recording_id
                     LEFT JOIN track_appearance ta ON ta.id = pe.appearance_id
                     {NAME_JOINS}
                     WHERE mine.observation_id = ?1
                       AND pe.listener_id = ?2
                       AND pe.event_at_utc_ms BETWEEN ?4
                           AND CASE WHEN pe.clock_basis = 'device_wall' THEN ?6 ELSE ?5 END
                       AND pe.counts = 1 AND pe.excluded = 0 AND pe.evidence_class = 'observed'
                       AND pe.clock_basis IN ('hub_age', 'server_wall', 'device_wall')
                       AND NOT EXISTS (SELECT 1 FROM play_event_observation x
                                       JOIN history_observation xo ON xo.id = x.observation_id
                                       WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?3)
                       AND NOT EXISTS (SELECT 1 FROM history_delivery d
                                       JOIN play_event_observation y
                                         ON y.observation_id = d.observation_id
                                       WHERE y.play_event_id = pe.id AND d.endpoint_id = ?3)"
                ))?
                .query_row(
                    (
                        observation,
                        listener,
                        endpoint,
                        min_at_ms,
                        reconciled_at_ms,
                        max_device_at_ms,
                    ),
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, Option<String>>(5)?,
                            row.get::<_, Option<String>>(6)?,
                            row.get::<_, Option<String>>(7)?,
                            row.get::<_, Option<i64>>(8)?,
                            row.get::<_, Option<i64>>(9)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                primary_obs,
                at_ms,
                clock_basis,
                time_precision_ms,
                Some(title),
                Some(artist),
                album,
                album_artist,
                track_number,
                duration_ms,
            )) = listen
            else {
                continue;
            };
            if !seen_primary.insert(primary_obs) {
                continue;
            }
            let device_shift = if clock_basis == "device_wall" {
                device_shift_info(connection, primary_obs, &periods)?
            } else {
                None
            };
            candidates.push(ReconcileCandidate::Unplanned {
                listen: UnplannedListen {
                    observation: primary_obs,
                    at_ms,
                    clock_basis,
                    time_precision_ms,
                    artist,
                    title,
                    album,
                    album_artist,
                    track_number,
                    duration_ms,
                },
                device_shift,
            });
        }
        if candidates.is_empty() {
            continue;
        }
        let mut bounds: Option<(i64, i64)> = None;
        let mut widen = |lo: i64, hi: i64| {
            bounds = Some(match bounds {
                Some((cur_lo, cur_hi)) => (cur_lo.min(lo), cur_hi.max(hi)),
                None => (lo, hi),
            });
        };
        let reconciled_s = reconciled_at_ms.div_euclid(1000);
        for candidate in &candidates {
            if let ReconcileCandidate::Unplanned { listen, .. } = candidate {
                let play_s = listen.at_ms.div_euclid(1000);
                if candidate.device_shift().is_some() {
                    widen(
                        play_s.saturating_sub(DEVICE_CLOCK_SHIFT_S),
                        play_s
                            .saturating_add(DEVICE_CLOCK_SHIFT_S)
                            .min(reconciled_s),
                    );
                } else {
                    let tol = restore_tolerance_s(&listen.clock_basis, listen.time_precision_ms);
                    widen(play_s.saturating_sub(tol), play_s.saturating_add(tol));
                }
            }
        }
        let Some((min_s, max_s)) = bounds else {
            continue;
        };
        let imports = unmatched_imports_in(connection, endpoint, min_s, max_s)?;
        if imports.is_empty() {
            continue;
        }
        let mut by_second: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
        for (idx, imp) in imports.iter().enumerate() {
            by_second.entry(imp.seconds).or_default().push(idx);
        }
        // Gather counted plays of this listener at each import second: total
        // count preserves the exact-second uniqueness rule for corrected names,
        // while unmatched matching-track plays prevent a shifted match from
        // stealing an existing play's exact echo without letting unrelated or
        // already-echoed plays block a genuine shifted match.
        struct ExistingPlay {
            primary: i64,
            unmatched: bool,
            title: Option<String>,
            artist: Option<String>,
        }
        let mut existing_at_second: HashMap<i64, Vec<ExistingPlay>> = HashMap::new();
        for &sec in by_second.keys() {
            let mut stmt = connection.prepare_cached(&format!(
                "SELECT peo.observation_id,
                        NOT EXISTS (SELECT 1 FROM play_event_observation x
                                    JOIN history_observation xo ON xo.id = x.observation_id
                                    WHERE x.play_event_id = pe.id AND xo.endpoint_id = ?4)
                        AND NOT EXISTS (SELECT 1 FROM history_delivery d
                                        JOIN play_event_observation y
                                          ON y.observation_id = d.observation_id
                                        WHERE y.play_event_id = pe.id AND d.endpoint_id = ?4),
                        {NAMES}
                 FROM play_event pe
                 JOIN play_event_observation peo
                   ON peo.play_event_id = pe.id AND peo.role = 'primary'
                 JOIN history_observation o ON o.id = peo.observation_id AND o.kind IN {OURS}
                 LEFT JOIN recording r ON r.id = pe.recording_id
                 LEFT JOIN track_appearance ta ON ta.id = pe.appearance_id
                 {NAME_JOINS}
                 WHERE pe.listener_id = ?1 AND pe.event_at_utc_ms BETWEEN ?2 AND ?3
                   AND pe.counts = 1 AND pe.excluded = 0"
            ))?;
            let rows: Vec<ExistingPlay> = stmt
                .query_map((listener, sec * 1000, sec * 1000 + 999, endpoint), |row| {
                    Ok(ExistingPlay {
                        primary: row.get(0)?,
                        unmatched: row.get(1)?,
                        title: row.get(2)?,
                        artist: row.get(3)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            if !rows.is_empty() {
                existing_at_second.insert(sec, rows);
            }
        }

        // Tier 0: exact `same_track` (and `server_wall` tolerance).
        let mut matched = match_exact_tier(&candidates, &imports, &by_second);

        // Tier 1: exact-second service-corrected names before any speculative shift.
        let mut taken: BTreeSet<usize> = matched.values().map(|(imp, _)| *imp).collect();
        for (cand_idx, candidate) in candidates.iter().enumerate() {
            if matched.contains_key(&cand_idx) {
                continue;
            }
            let ReconcileCandidate::Unplanned { listen, .. } = candidate else {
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
            let plays = existing_at_second.get(&play_s).map_or(0, Vec::len);
            if plays == 1 {
                taken.insert(imp_idx);
                matched.insert(cand_idx, (imp_idx, None));
            }
        }

        // Tiers 2–3: opposite `log_clock` and quarter-hour shifts, bounded by
        // each file's lifetime on the device and `reconciled_at_ms`.
        match_shifted_tiers(
            &candidates,
            &imports,
            &by_second,
            &mut matched,
            Some(reconciled_at_ms),
            &|cand_idx, imp, matched| {
                let mine = candidates
                    .get(cand_idx)
                    .and_then(ReconcileCandidate::observation);
                existing_at_second.get(&imp.seconds).is_some_and(|plays| {
                    plays.iter().any(|play| {
                        Some(play.primary) != mine
                            && play.unmatched
                            && !matched.keys().any(|&other_idx| {
                                candidates
                                    .get(other_idx)
                                    .and_then(ReconcileCandidate::observation)
                                    == Some(play.primary)
                            })
                            && play
                                .artist
                                .as_deref()
                                .zip(play.title.as_deref())
                                .is_some_and(|(artist, title)| {
                                    same_track(artist, title, &imp.artist, &imp.title)
                                        || corrected_track(artist, title, &imp.artist, &imp.title)
                                })
                    })
                })
            },
        );

        let mut touched = Vec::new();
        for (cand_idx, (imp_idx, _)) in matched {
            if let (Some(ReconcileCandidate::Unplanned { listen, .. }), Some(import)) =
                (candidates.get(cand_idx), imports.get(imp_idx))
            {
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

impl LibraryStore {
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
    /// stamped as held from now on, if it was not already (and any legacy
    /// global hold is expanded to per-account holds).
    ///
    /// Returns the hold relevant to this startup: if `active_account` is
    /// `Some`, that account's hold (if still active); if `active_account` is
    /// `None`, the earliest hold only when this open newly stamped or expanded
    /// a hold. That keeps dormant holds on unused accounts persisted without
    /// reporting a restore on every subsequent start.
    pub fn opened_restored(&self, active_account: Option<Id>) -> Result<Option<Held>, Error> {
        let needs_write = self.read(|connection| {
            let has_legacy_to_expand = held_row(connection, HELD_SETTING)?.is_some()
                && !service_accounts(connection)?.is_empty();
            let has_unstamped: bool = connection.query_row(
                "SELECT EXISTS (
                   SELECT 1 FROM library_setting
                   WHERE (key = ?1 OR (key >= ?2 AND key < ?3))
                     AND json_extract(value_json, '$.sinceMs') IS NULL
                 )",
                (HELD_SETTING, HELD_PREFIX, HELD_PREFIX_END),
                |row| row.get(0),
            )?;
            Ok(has_legacy_to_expand || has_unstamped)
        })?;
        if needs_write {
            self.write(
                WriteRequest {
                    method: DELIVERY_METHOD,
                    command: None,
                    client: None,
                },
                |write| {
                    expand_legacy_hold(write)?;
                    write.connection().execute(
                        "UPDATE library_setting
                         SET value_json = json_set(value_json, '$.sinceMs', ?4), rev = ?5
                         WHERE (key = ?1 OR (key >= ?2 AND key < ?3))
                           AND json_extract(value_json, '$.sinceMs') IS NULL",
                        (
                            HELD_SETTING,
                            HELD_PREFIX,
                            HELD_PREFIX_END,
                            write.now_ms(),
                            write.rev(),
                        ),
                    )?;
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
            },
            cancel,
            move |write| {
                expand_legacy_hold(write)?;
                let connection = write.connection();
                let Some(held) = held_of(connection, account)? else {
                    return Ok("0".to_owned());
                };
                let (endpoint, listener) = endpoint_of(connection, account)?;

                // 1. Gather all pending deliveries (on primary listens) and
                //    unplanned counted listens before mutating any row so
                //    equal-second and edited-metadata plays match globally.
                let periods = crate::history_store::zone_periods(connection)?;
                let waiting: Vec<(i64, i64, i64, String, String, String, i64)> = connection
                    .prepare(
                        "SELECT d.id, d.attempts, d.sent_timestamp_s, d.artist, d.title,
                                pe.clock_basis, d.observation_id
                         FROM history_delivery d
                         JOIN play_event_observation peo
                           ON peo.observation_id = d.observation_id AND peo.role = 'primary'
                         JOIN play_event pe ON pe.id = peo.play_event_id
                         WHERE d.endpoint_id = ?1 AND d.state = 'pending'
                           AND NOT EXISTS (
                             SELECT 1 FROM play_event_observation x
                             JOIN history_observation xo ON xo.id = x.observation_id
                             WHERE x.play_event_id = peo.play_event_id
                               AND xo.endpoint_id = ?1
                           )
                         ORDER BY d.sent_timestamp_s, d.id",
                    )?
                    .query_map([endpoint], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    })?
                    .collect::<Result<_, _>>()?;

                let mut candidates = Vec::with_capacity(waiting.len());
                for (
                    delivery,
                    attempts,
                    queued_s,
                    queued_artist,
                    queued_title,
                    clock_basis,
                    observation_id,
                ) in waiting
                {
                    let attempted = attempts > 0;
                    let refresh = if !attempted {
                        current_play_snapshot(connection, delivery)?.filter(|current| {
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
                    let device_shift = if !attempted && clock_basis == "device_wall" {
                        device_shift_info(connection, observation_id, &periods)?
                    } else {
                        None
                    };
                    candidates.push(ReconcileCandidate::Pending {
                        delivery,
                        attempted,
                        queued_s,
                        queued_artist,
                        queued_title,
                        refresh,
                        device_shift,
                    });
                }

                let unplanned = unplanned_listens(
                    connection,
                    endpoint,
                    listener,
                    held.taken_at_ms.saturating_sub(SEND_WITHIN_MS),
                    ClockScope::OrWall,
                )?;
                for listen in unplanned {
                    let device_shift = if listen.clock_basis == "device_wall" {
                        device_shift_info(connection, listen.observation, &periods)?
                    } else {
                        None
                    };
                    candidates.push(ReconcileCandidate::Unplanned {
                        listen,
                        device_shift,
                    });
                }

                // 2. Fetch active, non-excluded unmatched imports covering the
                //    candidate time range and compute locked tiered matchings.
                let mut bounds: Option<(i64, i64)> = None;
                let mut widen = |lo: i64, hi: i64| {
                    bounds = Some(match bounds {
                        Some((cur_lo, cur_hi)) => (cur_lo.min(lo), cur_hi.max(hi)),
                        None => (lo, hi),
                    });
                };
                for candidate in &candidates {
                    match candidate {
                        ReconcileCandidate::Pending {
                            queued_s, refresh, ..
                        } => {
                            let shift = if candidate.device_shift().is_some() {
                                DEVICE_CLOCK_SHIFT_S
                            } else {
                                0
                            };
                            widen(
                                queued_s.saturating_sub(shift),
                                queued_s.saturating_add(shift),
                            );
                            if let Some(snapshot) = refresh {
                                widen(
                                    snapshot.timestamp_s.saturating_sub(shift),
                                    snapshot.timestamp_s.saturating_add(shift),
                                );
                            }
                        }
                        ReconcileCandidate::Unplanned { listen, .. } => {
                            let play_s = listen.at_ms.div_euclid(1000);
                            let tol = if candidate.device_shift().is_some() {
                                DEVICE_CLOCK_SHIFT_S
                            } else {
                                restore_tolerance_s(&listen.clock_basis, listen.time_precision_ms)
                            };
                            widen(play_s.saturating_sub(tol), play_s.saturating_add(tol));
                        }
                    }
                }

                let mut touched = Vec::new();
                if let Some((min_s, max_s)) = bounds {
                    let imports = unmatched_imports_in(connection, endpoint, min_s, max_s)?;
                    let mut by_second: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
                    for (idx, imp) in imports.iter().enumerate() {
                        by_second.entry(imp.seconds).or_default().push(idx);
                    }

                    let mut matched = match_exact_tier(&candidates, &imports, &by_second);
                    match_corrected(&candidates, &imports, &mut matched);
                    match_shifted_tiers(
                        &candidates,
                        &imports,
                        &by_second,
                        &mut matched,
                        None,
                        &|_, _, _| false,
                    );
                    for (cand_idx, (imp_idx, chosen_refresh)) in matched {
                        let (Some(candidate), Some(import)) =
                            (candidates.get(cand_idx), imports.get(imp_idx))
                        else {
                            continue;
                        };
                        match candidate {
                            ReconcileCandidate::Pending { delivery, .. } => {
                                if let Some(current) = chosen_refresh {
                                    connection
                                        .prepare_cached(
                                            "UPDATE history_delivery
                                             SET state = 'accepted', sent_timestamp_s = ?2,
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
                                        ])?;
                                } else {
                                    connection
                                        .prepare_cached(
                                            "UPDATE history_delivery
                                             SET state = 'accepted', sent_timestamp_s = ?2,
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
                sent_timestamp_s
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
