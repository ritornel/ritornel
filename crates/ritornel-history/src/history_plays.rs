//! `history.plays`, `history.sessions`, and `history.session`: chronological
//! play logs, collapsed subject-scoped listening sessions with exact gap
//! counts, and full session paging with 30-minute end-to-start boundaries.

use std::collections::{BTreeSet, HashMap, HashSet};

use ritornel_contract::{
    DEFAULT_SESSIONS, HistoryPlays, HistoryPlaysParams, HistorySessionPage, HistorySessionParams,
    HistorySessions, HistorySessionsParams, HistorySubject, MAX_PLAYS, MAX_SESSION_PLAYS,
    MAX_SESSION_WALK as CONTRACT_MAX_SESSION_WALK, MAX_SESSIONS, SESSION_MATCH_CONTEXT, TrackId,
};
use ritornel_domain::history::{
    PlayDisposition, SessionPlay, WhenFilter, classify_play, starts_session,
};
use ritornel_domain::normalize::{artist_key, title_key};
use ritornel_store::HistorySnapshotToken;
use rusqlite::{Connection, OptionalExtension};

use crate::answer::{outward, page_that_fits};
use crate::history_heard::{
    HEARD_ARTISTS_BY_KEYS_BATCH, ResolvedSubject, UnboundSongResolver, calendar_days_between,
    load_heard_artist_ids_for_canonical, parse_date_range, parse_when, primary_artist_row,
    recording_family, resolve_subject, revision, scrobble_subject_title_key, unbound_play_title,
    validate_subject_shape,
};
use crate::history_store::{ListenRecord, PlayCursor, PlayRow, hydrate_plays};
use crate::{Error, Id, Today};

const DEFAULT_PLAYS: u32 = 50;
/// Backstop for walking along a session to find its edges.
const MAX_SESSION_WALK: usize = CONTRACT_MAX_SESSION_WALK as usize;
/// Margin beyond UTC midnight covering every historical IANA offset (UTC±15h).
const ZONE_MARGIN_MS: i64 = 15 * 3_600_000;
const DAY_MS: i64 = 86_400_000;

macro_rules! plays_dated_sql {
    ($cond:literal, $dir:literal) => {
        concat!(
            "SELECT pe.id AS pe_id, pe.event_at_ms AS at_ms, pe.public_uuid AS uuid, ",
            "pe.local_date_ymd AS local_date, pe.local_dow AS local_dow, ",
            "pe.local_hour AS local_hour FROM play_event pe ",
            "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NOT NULL AND ",
            $cond,
            " ORDER BY pe.event_at_ms ",
            $dir,
            ", pe.public_uuid ",
            $dir
        )
    };
}

macro_rules! plays_undated_sql {
    ($cond:literal, $dir:literal) => {
        concat!(
            "SELECT pe.id AS pe_id, pe.public_uuid AS uuid FROM play_event pe ",
            "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NULL",
            $cond,
            " ORDER BY pe.public_uuid ",
            $dir
        )
    };
}

macro_rules! subject_plays_sql {
    ($extra_col:literal, $body:literal) => {
        concat!(
            "SELECT pe.id AS pe_id, pe.event_at_ms AS at_ms, pe.public_uuid AS uuid, ",
            "pe.local_date_ymd AS local_date, pe.local_dow AS local_dow, ",
            "pe.local_hour AS local_hour",
            $extra_col,
            " ",
            $body
        )
    };
}

/// Look up one play by `PlayId` (`sqlite_autoindex_play_event_1`).
pub(crate) const PLAY_BY_UUID: &str = "SELECT pe.id AS pe_id, pe.event_at_ms AS at_ms, \
    pe.public_uuid AS uuid, pe.local_date_ymd AS local_date, pe.local_dow AS local_dow, \
    pe.local_hour AS local_hour \
    FROM play_event pe WHERE pe.public_uuid = ?1 AND pe.listener_id = ?2";

pub(crate) const PLAYS_DATED_DESC: &str = plays_dated_sql!("pe.event_at_ms <= ?2", "DESC");
pub(crate) const PLAYS_DATED_BEFORE: &str =
    plays_dated_sql!("(pe.event_at_ms, pe.public_uuid) < (?2, ?3)", "DESC");
pub(crate) const PLAYS_DATED_ASC: &str = plays_dated_sql!("pe.event_at_ms >= ?2", "ASC");
pub(crate) const PLAYS_DATED_AFTER: &str =
    plays_dated_sql!("(pe.event_at_ms, pe.public_uuid) > (?2, ?3)", "ASC");

macro_rules! plays_dated_when_sql {
    ($dir:literal) => {
        concat!(
            "SELECT pe.id AS pe_id, pe.event_at_ms AS at_ms, pe.public_uuid AS uuid ",
            "FROM play_event pe ",
            "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NOT NULL ",
            "AND pe.event_at_ms >= ?2 AND pe.event_at_ms <= ?3 ",
            "AND pe.local_date_ymd IS NOT NULL ",
            "AND pe.local_date_ymd >= ?4 AND pe.local_date_ymd <= ?5 ",
            "AND (?6 = 0 OR (pe.local_dow BETWEEN 0 AND 6 AND ((1 << pe.local_dow) & ?6) != 0)) ",
            "AND (?7 = 0 OR (pe.local_hour BETWEEN 0 AND 23 ",
            "AND ((1 << pe.local_hour) & ?7) != 0)) ",
            "ORDER BY pe.event_at_ms ",
            $dir,
            ", pe.public_uuid ",
            $dir,
            " LIMIT ?8"
        )
    };
}

/// Cursorless `when`-filtered dated scan pushing weekday/hour bitmasks into
/// SQLite on `play_event_recent` so unmatched `when` probes avoid per-row FFI.
pub(crate) const PLAYS_DATED_WHEN_DESC: &str = plays_dated_when_sql!("DESC");
pub(crate) const PLAYS_DATED_WHEN_ASC: &str = plays_dated_when_sql!("ASC");

pub(crate) const PLAYS_UNDATED_DESC: &str = plays_undated_sql!("", "DESC");
pub(crate) const PLAYS_UNDATED_BEFORE: &str =
    plays_undated_sql!(" AND pe.public_uuid < ?2", "DESC");
pub(crate) const PLAYS_UNDATED_ASC: &str = plays_undated_sql!("", "ASC");
pub(crate) const PLAYS_UNDATED_AFTER: &str = plays_undated_sql!(" AND pe.public_uuid > ?2", "ASC");

macro_rules! session_row_select_sql {
    ($where:literal) => {
        concat!(
            "SELECT pe.id AS pe_id, pe.public_uuid AS uuid, pe.event_at_ms AS at_ms, ",
            "pe.local_date_ymd AS local_date, pe.utc_offset_minutes AS utc_offset_minutes, ",
            "pe.played_ms AS played_ms, ",
            "coalesce(pe.track_duration_ms, shown.display_duration_ms) AS duration_ms, ",
            "pe.track_id AS track_id, pe.recording_id AS recording_id, pe.is_ours AS is_ours ",
            "FROM play_event pe ",
            "LEFT JOIN track shown ON shown.id = pe.track_id ",
            $where
        )
    };
}

/// Fallback duration lookup for an unbound `is_ours = 1` play whose
/// `played_ms` and `track_duration_ms` are both absent (`play_members`).
pub(crate) const PLAY_SESSION_FALLBACK_DURATION: &str = concat!(
    "SELECT po.kind AS obs_kind, po.record AS obs_record, ",
    "held_track.display_duration_ms AS held_duration_ms ",
    "FROM play_event_observation peo ",
    "JOIN history_observation po ON po.id = peo.observation_id ",
    "LEFT JOIN device_object held ON held.id = po.device_object_id ",
    "LEFT JOIN track held_track ON held_track.id = held.track_id ",
    "WHERE peo.play_event_id = ?1 AND peo.role = 'primary' LIMIT 1"
);

/// Single-row session metadata lookup by `play_event.id` (`INTEGER PRIMARY KEY`).
pub(crate) const PLAY_SESSION_ROW: &str = session_row_select_sql!("WHERE pe.id = ?1");

/// Batched preceding dated plays before `(?2, ?3)` for session boundary and
/// `sessionStartPlayId` resolution via `play_event_recent`.
pub(crate) const PLAYS_PREV_SESSION_BATCH: &str = session_row_select_sql!(
    "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NOT NULL \
     AND (pe.event_at_ms, pe.public_uuid) < (?2, ?3) \
     ORDER BY pe.event_at_ms DESC, pe.public_uuid DESC LIMIT ?4"
);

/// Batched following dated plays after `(?2, ?3)` for whole-session expansion
/// via `play_event_recent`.
pub(crate) const PLAYS_NEXT_SESSION_BATCH: &str = session_row_select_sql!(
    "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NOT NULL \
     AND (pe.event_at_ms, pe.public_uuid) > (?2, ?3) \
     ORDER BY pe.event_at_ms ASC, pe.public_uuid ASC LIMIT ?4"
);

/// Batched primary-artist lookup for eligible plays on a `history.plays` page
/// (`sqlite_autoindex_play_event_artist_1`).
pub(crate) const PLAY_PRIMARY_ARTIST_KEYS_BATCH: &str = concat!(
    "SELECT pa.play_event_id AS pe_id, pa.id AS pa_id, pa.heard_artist_id AS ha_id, ",
    "coalesce(sa.successor_id, ha.artist_id, ha.library_artist_id) AS canonical_artist, ",
    "ca.display_name AS artist_name, ha.name_key AS name_key ",
    "FROM play_event_artist pa ",
    "CROSS JOIN heard_artist ha ON ha.id = pa.heard_artist_id ",
    "LEFT JOIN entity_successor sa ",
    "  ON sa.entity_id = coalesce(ha.artist_id, ha.library_artist_id) ",
    "LEFT JOIN artist ca ",
    "  ON ca.id = coalesce(sa.successor_id, ha.artist_id, ha.library_artist_id) ",
    "WHERE pa.play_event_id IN (SELECT value FROM json_each(?1))"
);

/// Batched canonical recording ID lookup for eligible bound plays on a page.
pub(crate) const PLAY_CANONICAL_RECORDINGS_BATCH: &str = concat!(
    "SELECT pe.id AS pe_id, coalesce(sr.successor_id, pe.recording_id) AS cid ",
    "FROM play_event pe ",
    "LEFT JOIN entity_successor sr ON sr.entity_id = pe.recording_id ",
    "WHERE pe.id IN (SELECT value FROM json_each(?1)) AND pe.recording_id IS NOT NULL"
);

/// Earliest dated counted plays on which `heard_artist_id` is the primary
/// (first-credited) artist, seeking `play_event_artist_listed` in ascending
/// `(local_date_ymd, event_at_ms)` order.
pub(crate) const FIRST_ARTIST_DATED_PLAY: &str = concat!(
    "SELECT pa.local_date_ymd AS local_date, pa.event_at_ms AS at_ms, ",
    "pe.public_uuid AS uuid ",
    "FROM play_event_artist pa ",
    "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 ",
    "AND pa.local_date_ymd IS NOT NULL ",
    "AND NOT EXISTS (SELECT 1 FROM play_event_artist earlier ",
    "  WHERE earlier.play_event_id = pa.play_event_id AND earlier.id < pa.id) ",
    "ORDER BY pa.local_date_ymd ASC, pa.event_at_ms ASC"
);

/// Undated or zoneless counted plays on which `heard_artist_id` is the primary
/// (first-credited) artist, seeking the `local_date_ymd IS NULL` prefix of
/// `play_event_artist_listed`.
pub(crate) const FIRST_ARTIST_UNDATED_PLAY: &str = concat!(
    "SELECT pe.event_at_ms AS at_ms, pe.public_uuid AS uuid, ",
    "pe.not_before_ms AS not_before_ms ",
    "FROM play_event_artist pa ",
    "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 ",
    "AND pa.local_date_ymd IS NULL ",
    "AND NOT EXISTS (SELECT 1 FROM play_event_artist earlier ",
    "  WHERE earlier.play_event_id = pa.play_event_id AND earlier.id < pa.id)"
);

/// Earliest timed counted plays of one `recording_id`, walking
/// `play_event_counted` backward from the smallest `event_at_ms`.
pub(crate) const FIRST_RECORDING_TIMED_PLAY: &str = concat!(
    "SELECT pe.event_at_ms AS at_ms, pe.public_uuid AS uuid ",
    "FROM play_event pe ",
    "WHERE pe.listener_id = ?1 AND pe.recording_id = ?2 ",
    "AND pe.counts = 1 AND pe.excluded = 0 AND pe.event_at_ms IS NOT NULL ",
    "ORDER BY pe.event_at_ms ASC"
);

/// Undated counted plays of one `recording_id`, seeking the
/// `event_at_ms IS NULL` prefix of `play_event_counted`.
pub(crate) const FIRST_RECORDING_UNDATED_PLAY: &str = concat!(
    "SELECT pe.not_before_ms AS not_before_ms ",
    "FROM play_event pe ",
    "WHERE pe.listener_id = ?1 AND pe.recording_id = ?2 ",
    "AND pe.counts = 1 AND pe.excluded = 0 AND pe.event_at_ms IS NULL"
);

/// Batched earliest dated counted primary-artist instant per `heard_artist_id`
/// (`play_event_artist_listed`, no `play_event` join). When `< target_at`,
/// proves `firstArtistPlay` is `false` without per-artist queries.
pub(crate) const FIRST_ARTIST_MIN_AT_BATCH: &str = concat!(
    "SELECT json_each.value AS ha_id, (",
    "  SELECT pa.event_at_ms FROM play_event_artist pa ",
    "  WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = json_each.value ",
    "  AND pa.local_date_ymd IS NOT NULL ",
    "  AND pa.event_at_ms IS NOT NULL AND pa.event_at_ms <= ?3 ",
    "  AND NOT EXISTS (SELECT 1 FROM play_event_artist earlier ",
    "    WHERE earlier.play_event_id = pa.play_event_id AND earlier.id < pa.id) ",
    "  ORDER BY pa.local_date_ymd ASC, pa.event_at_ms ASC LIMIT 1",
    ") AS first_at ",
    "FROM json_each(?2)"
);

/// Batched predecessor lookup for canonical recording IDs on a page
/// (`entity_successor_successor`).
pub(crate) const RECORDING_PREDECESSORS_BATCH: &str = concat!(
    "SELECT entity_id, successor_id FROM entity_successor ",
    "WHERE successor_id IN (SELECT value FROM json_each(?1))"
);

/// Batched earliest timed counted instant per `recording_id` using covering
/// index `play_event_counted`. When `< target_at`, proves `firstSongPlay` is
/// `false` without per-recording queries.
pub(crate) const FIRST_RECORDING_MIN_AT_BATCH: &str = concat!(
    "SELECT json_each.value AS rid, (",
    "  SELECT pe.event_at_ms FROM play_event pe ",
    "  WHERE pe.listener_id = ?1 AND pe.recording_id = json_each.value ",
    "  AND pe.counts = 1 AND pe.excluded = 0 AND pe.event_at_ms IS NOT NULL ",
    "  ORDER BY pe.event_at_ms ASC LIMIT 1",
    ") AS first_at ",
    "FROM json_each(?2)"
);

/// Single-row `source_item` lookup by `INTEGER PRIMARY KEY` for caching
/// `scrobble_subject` title keys across unbound first-song checks.
pub(crate) const SOURCE_ITEM_KIND_KEY: &str =
    "SELECT item_kind, provider_key FROM source_item WHERE id = ?1";

/// Dated counted unbound plays of one `heard_artist_id` up to `?3` (`YYYYMMDD`)
/// and `?4` (`max_target_at`), walking backward on `play_event_artist_listed`
/// so recently-repeated songs short-circuit immediately.
pub(crate) const FIRST_UNBOUND_SONG_DATED: &str = concat!(
    "SELECT pe.id AS pe_id, pe.event_at_ms AS at_ms, pe.public_uuid AS uuid, ",
    "pe.source_item_id AS item_id ",
    "FROM play_event_artist pa ",
    "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 ",
    "AND pa.local_date_ymd IS NOT NULL AND pa.local_date_ymd <= ?3 ",
    "AND pa.event_at_ms IS NOT NULL AND pa.event_at_ms <= ?4 ",
    "AND pe.recording_id IS NULL ",
    "ORDER BY pa.local_date_ymd DESC, pa.event_at_ms DESC"
);

/// Undated or zoneless counted unbound plays of one `heard_artist_id` for
/// checking whether an unbound song had an earlier undated/zoneless play.
pub(crate) const FIRST_UNBOUND_SONG_UNDATED: &str = concat!(
    "SELECT pe.id AS pe_id, pe.event_at_ms AS at_ms, pe.public_uuid AS uuid, ",
    "pe.not_before_ms AS not_before_ms, pe.source_item_id AS item_id ",
    "FROM play_event_artist pa ",
    "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 ",
    "AND pa.local_date_ymd IS NULL AND pe.recording_id IS NULL"
);

pub(crate) const SUBJECT_ARTIST_PLAYS: &str = subject_plays_sql!(
    ", pe.recording_id AS recording_id",
    "FROM play_event_artist pa INDEXED BY play_event_artist_heard \
     CROSS JOIN play_event pe ON pe.id = pa.play_event_id \
     WHERE pa.heard_artist_id = ?1 AND pa.listener_id = ?2"
);

pub(crate) const SUBJECT_UNBOUND_SONG_PLAYS: &str = subject_plays_sql!(
    ", pe.recording_id AS recording_id, si.item_kind AS item_kind, \
     si.provider_key AS provider_key",
    "FROM play_event_artist pa INDEXED BY play_event_artist_heard \
     CROSS JOIN play_event pe ON pe.id = pa.play_event_id \
     LEFT JOIN source_item si ON si.id = pe.source_item_id \
     WHERE pa.heard_artist_id = ?1 AND pa.listener_id = ?2"
);

pub(crate) const SUBJECT_ALBUM_PLAYS: &str = subject_plays_sql!(
    "",
    "FROM play_event pe INDEXED BY play_event_heard_album \
     WHERE pe.heard_album_id IS NOT NULL AND pe.heard_album_id = ?1 AND pe.listener_id = ?2"
);

pub(crate) const SUBJECT_RECORDING_COUNTED: &str = subject_plays_sql!(
    "",
    "FROM play_event pe \
     WHERE pe.listener_id = ?1 AND pe.recording_id = ?2 AND pe.counts = 1 AND pe.excluded = 0"
);

pub(crate) const SUBJECT_RECORDING_UNCOUNTED_PLACEMENT: &str = subject_plays_sql!(
    "",
    "FROM placement p \
     CROSS JOIN history_observation o ON o.source_item_id = p.source_item_id \
     CROSS JOIN play_event_observation peo ON peo.observation_id = o.id \
     CROSS JOIN play_event pe ON pe.id = peo.play_event_id \
     WHERE p.recording_id = ?2 AND pe.listener_id = ?1 AND pe.recording_id = ?2 \
       AND (pe.counts = 0 OR pe.excluded = 1)"
);

pub(crate) const SUBJECT_RECORDING_UNCOUNTED_ARTIST: &str = subject_plays_sql!(
    "",
    "FROM play_event_artist pa INDEXED BY play_event_artist_heard \
     CROSS JOIN play_event pe ON pe.id = pa.play_event_id \
     WHERE pa.heard_artist_id = ?3 AND pa.counted = 0 \
       AND pa.listener_id = ?1 AND pe.recording_id = ?2"
);

/// Page-scoped artist membership lookup for `history.session` subject
/// matching (`sqlite_autoindex_play_event_artist_1`).
pub(crate) const PLAY_ARTISTS_IN_BATCH: &str = concat!(
    "SELECT pa.play_event_id AS pe_id, pa.heard_artist_id AS ha_id, pa.id AS pa_id ",
    "FROM play_event_artist pa ",
    "WHERE pa.play_event_id IN (SELECT value FROM json_each(?1))"
);

/// Page-scoped album and canonical recording lookup for `history.session`
/// subject matching (`INTEGER PRIMARY KEY`).
pub(crate) const PLAY_SUBJECT_COLS_BATCH: &str = concat!(
    "SELECT pe.id AS pe_id, pe.heard_album_id AS album_id, ",
    "coalesce(sr.successor_id, pe.recording_id) AS canonical_rec ",
    "FROM play_event pe ",
    "LEFT JOIN entity_successor sr ON sr.entity_id = pe.recording_id ",
    "WHERE pe.id IN (SELECT value FROM json_each(?1))"
);

/// One play in [`HistoryPlaysPage`] with its session identity and first-ever
/// marks.
#[derive(Debug, Clone)]
pub struct HistoryPlayEntry {
    /// Hydrated play row.
    pub play: PlayRow,
    /// Whether this play starts a new listening session.
    pub session_start: bool,
    /// `play_id` of the play that started this play's listening session, when
    /// within `MAX_SESSION_WALK` (4,096) plays; `None` beyond that bound.
    pub session_start_play_id: Option<Id>,
    /// Whether this is the listener's earliest counted, dated play of its song.
    pub first_song_play: bool,
    /// Whether this is the listener's earliest counted, dated play of its
    /// primary (first-credited) artist.
    pub first_artist_play: bool,
}

/// Result of [`crate::History::history_plays`].
#[derive(Debug, Clone)]
pub struct HistoryPlaysPage {
    /// Plays in chronological order (oldest first).
    pub plays: Vec<HistoryPlayEntry>,
    /// Cursor to pass as `before` to fetch older plays, when more exist.
    pub older: Option<PlayCursor>,
    /// Cursor to pass as `after` to fetch newer plays, when more exist.
    pub newer: Option<PlayCursor>,
    /// Library revision at the read snapshot.
    pub library_revision: u64,
}

/// One play inside a listening session returned by [`HistorySessionsResult`]
/// or [`HistorySessionResult`].
#[derive(Debug, Clone)]
pub struct HistorySessionPlayEntry {
    /// Hydrated play with its session identity and first-ever marks.
    pub play: HistoryPlayEntry,
    /// Informational zero-based index inside the listening session, when the
    /// session start lies within `MAX_SESSION_WALK` plays.
    pub position: Option<u64>,
    /// Exact count of plays in this session omitted between the previous
    /// returned match window and this play (never set on the first row).
    pub omitted_before: Option<u64>,
    /// Whether this play is of the requested `subject` (`None` when no
    /// `subject` was given).
    pub matched: Option<bool>,
}

/// One listening session in [`HistorySessionsResult`].
#[derive(Debug, Clone)]
pub struct HistorySessionEntry {
    /// Start play ID when within `MAX_SESSION_WALK` plays.
    pub session_start_play_id: Option<Id>,
    /// Total plays in the session when not truncated by `MAX_SESSION_WALK`.
    pub play_count: Option<u64>,
    /// Total plays of `scope.subject` in this session when `scope.subject` was
    /// given and not truncated.
    pub matched_count: Option<u64>,
    /// Start instant of the session when known.
    pub started_at_ms: Option<i64>,
    /// Local calendar date (`YYYY-MM-DD`) of the session's first play when
    /// known and dated.
    pub started_date: Option<String>,
    /// UTC offset in minutes of the session's first play when known and zoned.
    pub started_utc_offset_minutes: Option<i32>,
    /// Estimated end instant of the session when known.
    pub ended_at_ms: Option<i64>,
    /// Exact count of plays omitted before the first returned play, present
    /// whenever known (including `0`); `None` when truncated by
    /// `MAX_SESSION_WALK`.
    pub omitted_before: Option<u64>,
    /// Exact count of plays omitted after the last returned play, present
    /// whenever known (including `0`); `None` when truncated by
    /// `MAX_SESSION_WALK`.
    pub omitted_after: Option<u64>,
    /// Returned plays of this session in chronological order (oldest first).
    pub plays: Vec<HistorySessionPlayEntry>,
}

/// Result of [`crate::History::history_sessions`].
#[derive(Debug, Clone)]
pub struct HistorySessionsResult {
    /// Listening sessions in chronological order (oldest first).
    pub sessions: Vec<HistorySessionEntry>,
    /// Cursor to pass as `before` (without date bounds) to load older sessions.
    pub older: Option<PlayCursor>,
    /// Cursor to pass as `after` (without date bounds) to load newer sessions.
    pub newer: Option<PlayCursor>,
    /// Library revision at the read snapshot.
    pub library_revision: u64,
}

/// Result of [`crate::History::history_session`].
#[derive(Debug, Clone)]
pub struct HistorySessionResult {
    /// Start play ID when within `MAX_SESSION_WALK` plays.
    pub session_start_play_id: Option<Id>,
    /// Total plays in the session on the initial open when not truncated.
    pub play_count: Option<u64>,
    /// Total plays of `subject` in the session on the initial open when
    /// `subject` was given and not truncated.
    pub matched_count: Option<u64>,
    /// Start instant of the session when known.
    pub started_at_ms: Option<i64>,
    /// Local calendar date (`YYYY-MM-DD`) of the session's first play when
    /// known and dated.
    pub started_date: Option<String>,
    /// UTC offset in minutes of the session's first play when known and zoned.
    pub started_utc_offset_minutes: Option<i32>,
    /// Estimated end instant of the session when known.
    pub ended_at_ms: Option<i64>,
    /// Exact count of plays remaining before `plays[0]` in the requested span,
    /// present whenever known (including `0`).
    pub omitted_before: Option<u64>,
    /// Exact count of plays remaining after `plays[last]` in the requested
    /// span, present whenever known (including `0`).
    pub omitted_after: Option<u64>,
    /// Plays on this page in chronological order (oldest first).
    pub plays: Vec<HistorySessionPlayEntry>,
    /// Play ID to pass as `beforePlayId` to load earlier plays in the
    /// requested span.
    pub older_play_id: Option<Id>,
    /// Play ID to pass as `afterPlayId` to load later plays in the requested
    /// span.
    pub newer_play_id: Option<Id>,
    /// Library revision at the read snapshot.
    pub library_revision: u64,
}

#[derive(Clone, Copy)]
struct PlayKey {
    id: i64,
    at_ms: Option<i64>,
    uuid: [u8; 16],
}

impl PlayKey {
    fn cursor(self) -> PlayCursor {
        PlayCursor {
            at_ms: self.at_ms,
            play_id: Id::from_bytes(self.uuid),
        }
    }

    fn sort_key(self) -> (bool, Option<i64>, [u8; 16]) {
        (self.at_ms.is_some(), self.at_ms, self.uuid)
    }
}

#[derive(Clone, Copy)]
struct FilterBounds {
    from: Option<i64>,
    to: Option<i64>,
    when: Option<WhenFilter>,
    min_ms: i64,
    max_ms: i64,
    dated_only: bool,
}

impl FilterBounds {
    fn matches_dated(self, at_ms: i64, row: &rusqlite::Row<'_>) -> rusqlite::Result<bool> {
        if !self.dated_only {
            return Ok(true);
        }
        if at_ms > self.max_ms {
            return Ok(false);
        }
        let Some(date): Option<i64> = row.get("local_date")? else {
            return Ok(false);
        };
        if self.from.is_some_and(|f| date < f) || self.to.is_some_and(|t| date > t) {
            return Ok(false);
        }
        if let Some(when) = self.when
            && !when.matches(row.get("local_dow")?, row.get("local_hour")?)
        {
            return Ok(false);
        }
        Ok(true)
    }
}

/// Splits `limit - 1` surrounding slots evenly before and after a center play,
/// reassigning any unused slots on one side to the other.
fn around_split(avail_before: usize, avail_after: usize, limit: usize) -> (usize, usize) {
    let want_before = (limit - 1) / 2;
    let want_after = limit - 1 - want_before;
    let mut take_before = want_before.min(avail_before);
    let mut take_after = want_after.min(avail_after);
    let spare = limit - 1 - take_before - take_after;
    if spare > 0 {
        let extra_after = (avail_after - take_after).min(spare);
        take_after += extra_after;
        take_before += (avail_before - take_before).min(spare - extra_after);
    }
    (take_before, take_after)
}

pub(crate) fn when_masks(when: Option<WhenFilter>) -> (i64, i64) {
    let Some(w) = when else {
        return (0, 0);
    };
    let dow = i64::from(w.weekday_mask);
    let hour = match w.hours {
        None => 0,
        Some((from, to)) => {
            let mut mask = 0_i64;
            for h in 0..24u8 {
                let ok = if from <= to {
                    (from..=to).contains(&h)
                } else {
                    h >= from || h <= to
                };
                if ok {
                    mask |= 1_i64 << h;
                }
            }
            mask
        }
    };
    (dow, hour)
}

fn collect_dated(
    connection: &Connection,
    listener: i64,
    asc: bool,
    cursor: Option<(i64, [u8; 16])>,
    bounds: FilterBounds,
    want: usize,
) -> Result<Vec<PlayKey>, Error> {
    let mut out = Vec::with_capacity(want);
    if want == 0 {
        return Ok(out);
    }
    if cursor.is_none() && bounds.when.is_some() {
        let sql = if asc {
            PLAYS_DATED_WHEN_ASC
        } else {
            PLAYS_DATED_WHEN_DESC
        };
        let (dow_mask, hour_mask) = when_masks(bounds.when);
        let lo_date = bounds.from.unwrap_or(0);
        let hi_date = bounds.to.unwrap_or(99_999_999);
        let lim = i64::try_from(want).unwrap_or(i64::MAX);
        let mut stmt = connection.prepare_cached(sql)?;
        let mut rows = stmt.query((
            listener,
            bounds.min_ms,
            bounds.max_ms,
            lo_date,
            hi_date,
            dow_mask,
            hour_mask,
            lim,
        ))?;
        while let Some(row) = rows.next()? {
            out.push(PlayKey {
                id: row.get("pe_id")?,
                at_ms: Some(row.get("at_ms")?),
                uuid: row.get("uuid")?,
            });
        }
        return Ok(out);
    }
    let sql = match (asc, cursor.is_some()) {
        (true, false) => PLAYS_DATED_ASC,
        (true, true) => PLAYS_DATED_AFTER,
        (false, false) => PLAYS_DATED_DESC,
        (false, true) => PLAYS_DATED_BEFORE,
    };
    let mut stmt = connection.prepare_cached(sql)?;
    let mut rows = match cursor {
        Some((at, uuid)) => stmt.query((listener, at, uuid))?,
        None => stmt.query((listener, if asc { bounds.min_ms } else { bounds.max_ms }))?,
    };
    while let Some(row) = rows.next()? {
        let at_ms: i64 = row.get("at_ms")?;
        if (asc && at_ms > bounds.max_ms) || (!asc && at_ms < bounds.min_ms) {
            break;
        }
        if (asc && at_ms < bounds.min_ms) || (!asc && at_ms > bounds.max_ms) {
            continue;
        }
        if !bounds.matches_dated(at_ms, row)? {
            continue;
        }
        out.push(PlayKey {
            id: row.get("pe_id")?,
            at_ms: Some(at_ms),
            uuid: row.get("uuid")?,
        });
        if out.len() == want {
            break;
        }
    }
    Ok(out)
}

fn collect_undated(
    connection: &Connection,
    listener: i64,
    asc: bool,
    cursor: Option<[u8; 16]>,
    want: usize,
) -> Result<Vec<PlayKey>, Error> {
    let mut out = Vec::with_capacity(want);
    if want == 0 {
        return Ok(out);
    }
    let sql = match (asc, cursor.is_some()) {
        (true, false) => PLAYS_UNDATED_ASC,
        (true, true) => PLAYS_UNDATED_AFTER,
        (false, false) => PLAYS_UNDATED_DESC,
        (false, true) => PLAYS_UNDATED_BEFORE,
    };
    let mut stmt = connection.prepare_cached(sql)?;
    let mut rows = match cursor {
        Some(uuid) => stmt.query((listener, uuid))?,
        None => stmt.query([listener])?,
    };
    while let Some(row) = rows.next()? {
        out.push(PlayKey {
            id: row.get("pe_id")?,
            at_ms: None,
            uuid: row.get("uuid")?,
        });
        if out.len() == want {
            break;
        }
    }
    Ok(out)
}

fn collect_timeline(
    connection: &Connection,
    listener: i64,
    asc: bool,
    cursor: Option<PlayCursor>,
    bounds: FilterBounds,
    want: usize,
) -> Result<Vec<PlayKey>, Error> {
    let mut out = Vec::new();
    match (asc, cursor) {
        (
            false,
            Some(PlayCursor {
                at_ms: None,
                play_id,
            }),
        ) => {
            if !bounds.dated_only {
                out =
                    collect_undated(connection, listener, false, Some(*play_id.as_bytes()), want)?;
            }
        }
        (false, dated_or_none) => {
            let cur = dated_or_none.and_then(|c| Some((c.at_ms?, *c.play_id.as_bytes())));
            out = collect_dated(connection, listener, false, cur, bounds, want)?;
            if !bounds.dated_only && out.len() < want {
                out.extend(collect_undated(
                    connection,
                    listener,
                    false,
                    None,
                    want - out.len(),
                )?);
            }
        }
        (
            true,
            Some(PlayCursor {
                at_ms: Some(at),
                play_id,
            }),
        ) => {
            out = collect_dated(
                connection,
                listener,
                true,
                Some((at, *play_id.as_bytes())),
                bounds,
                want,
            )?;
        }
        (true, undated_or_none) => {
            if !bounds.dated_only {
                let cur = undated_or_none.map(|c| *c.play_id.as_bytes());
                out = collect_undated(connection, listener, true, cur, want)?;
            }
            if out.len() < want {
                out.extend(collect_dated(
                    connection,
                    listener,
                    true,
                    None,
                    bounds,
                    want - out.len(),
                )?);
            }
        }
    }
    Ok(out)
}

/// Adds `days` calendar days to a `YYYYMMDD` integer using `jiff`.
fn add_calendar_days(yyyymmdd: i64, days: i64) -> i64 {
    let year = i16::try_from(yyyymmdd / 10_000).unwrap_or(9999);
    let month = i8::try_from(yyyymmdd / 100 % 100).unwrap_or(1);
    let day = i8::try_from(yyyymmdd % 100).unwrap_or(1);
    jiff::civil::Date::new(year, month, day)
        .ok()
        .and_then(|d| d.checked_add(jiff::Span::new().days(days)).ok())
        .map_or(99_999_999, |d| {
            i64::from(d.year()) * 10_000 + i64::from(d.month()) * 100 + i64::from(d.day())
        })
}

/// Resolves queued track duration for an unbound capture whose `played_ms` and
/// `duration_ms` are both absent, matching `history_store::play_rows_with_ids`.
pub(crate) fn queued_capture_duration(
    connection: &Connection,
    raw: &str,
    cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<Option<i64>, Error> {
    let Ok(record) = serde_json::from_str::<ListenRecord>(raw) else {
        return Ok(None);
    };
    if let Some(&cached) = cache.get(&record.track_id) {
        return Ok(cached);
    }
    let dur: Option<i64> = connection
        .prepare_cached("SELECT display_duration_ms AS dur FROM track WHERE public_uuid = ?1")?
        .query_row([record.track_id.as_bytes()], |row| row.get("dur"))
        .optional()?
        .flatten();
    cache.insert(record.track_id, dur);
    Ok(dur)
}

/// Distance-aware session-origin cache entry so `sessionStartPlayId` is
/// invariant across every page, scope, and mode (`Some(start_id)` iff distance
/// from the verified session start is `<= MAX_SESSION_WALK`, `None` beyond).
#[derive(Clone, Copy)]
struct SessionRow {
    key: PlayKey,
    sp: SessionPlay,
    local_date: Option<i64>,
    utc_offset_minutes: Option<i32>,
}

#[derive(Clone, Copy)]
struct SessionOrigin {
    start_id: Option<Id>,
    start_at_ms: Option<i64>,
    start_local_date: Option<i64>,
    start_utc_offset_minutes: Option<i32>,
    dist: usize,
}

/// Walks backward along the listener's full dated timeline from `cur_row` to
/// determine `(session_start, SessionOrigin)`, reusing `cache` across plays on
/// the same page without ever leaking a cached origin past `MAX_SESSION_WALK`.
fn walk_session_start(
    connection: &Connection,
    listener: i64,
    cur_row: SessionRow,
    cache: &mut HashMap<i64, SessionOrigin>,
    queued_dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<(bool, SessionOrigin), Error> {
    let cur_key = cur_row.key;
    let Some(cursor_at) = cur_key.at_ms else {
        let origin = SessionOrigin {
            start_id: Some(Id::from_bytes(cur_key.uuid)),
            start_at_ms: None,
            start_local_date: None,
            start_utc_offset_minutes: None,
            dist: 0,
        };
        cache.insert(cur_key.id, origin);
        return Ok((true, origin));
    };
    let mut later = cur_row;
    let mut visited: Vec<i64> = Vec::new();
    let mut walked = 0usize;

    let mut stmt = connection.prepare_cached(PLAYS_PREV_SESSION_BATCH)?;
    // Stream up to `MAX_SESSION_WALK + 1` predecessors so a play at exact
    // distance `MAX_SESSION_WALK` verifies the predecessor before play 0
    // without draining unused rows.
    let mut rows = stmt.query((
        listener,
        cursor_at,
        cur_key.uuid,
        (MAX_SESSION_WALK + 1) as i64,
    ))?;
    while let Some(row) = rows.next()? {
        let prev = row_to_session_play(connection, row, queued_dur_cache)?;
        if starts_session(Some(prev.sp), later.sp) {
            let start_id = Id::from_bytes(later.key.uuid);
            let origin = SessionOrigin {
                start_id: Some(start_id),
                start_at_ms: later.sp.started_at_ms,
                start_local_date: later.local_date,
                start_utc_offset_minutes: later.utc_offset_minutes,
                dist: walked,
            };
            cache.insert(cur_key.id, origin);
            for (i, id) in visited.into_iter().enumerate() {
                cache.insert(
                    id,
                    SessionOrigin {
                        dist: walked.saturating_sub(i + 1),
                        ..origin
                    },
                );
            }
            return Ok((walked == 0, origin));
        }
        let step = walked + 1;
        if let Some(&cached) = cache.get(&prev.key.id) {
            let cur_dist = cached.dist.saturating_add(step);
            let within = cur_dist <= MAX_SESSION_WALK;
            let origin = SessionOrigin {
                start_id: cached.start_id.filter(|_| within),
                start_at_ms: cached.start_at_ms.filter(|_| within),
                start_local_date: cached.start_local_date.filter(|_| within),
                start_utc_offset_minutes: cached.start_utc_offset_minutes.filter(|_| within),
                dist: cur_dist,
            };
            cache.insert(cur_key.id, origin);
            for (i, id) in visited.into_iter().enumerate() {
                let d = cached.dist.saturating_add(step - (i + 1));
                let w = d <= MAX_SESSION_WALK;
                cache.insert(
                    id,
                    SessionOrigin {
                        start_id: cached.start_id.filter(|_| w),
                        start_at_ms: cached.start_at_ms.filter(|_| w),
                        start_local_date: cached.start_local_date.filter(|_| w),
                        start_utc_offset_minutes: cached.start_utc_offset_minutes.filter(|_| w),
                        dist: d,
                    },
                );
            }
            return Ok((false, origin));
        }
        walked = step;
        if walked > MAX_SESSION_WALK {
            let origin = SessionOrigin {
                start_id: None,
                start_at_ms: None,
                start_local_date: None,
                start_utc_offset_minutes: None,
                dist: MAX_SESSION_WALK + 1,
            };
            cache.insert(cur_key.id, origin);
            return Ok((false, origin));
        }
        visited.push(prev.key.id);
        later = prev;
    }
    // Reached the start of the listener's timeline within `MAX_SESSION_WALK`.
    let start_id = Id::from_bytes(later.key.uuid);
    let origin = SessionOrigin {
        start_id: Some(start_id),
        start_at_ms: later.sp.started_at_ms,
        start_local_date: later.local_date,
        start_utc_offset_minutes: later.utc_offset_minutes,
        dist: walked,
    };
    cache.insert(cur_key.id, origin);
    for (i, id) in visited.into_iter().enumerate() {
        cache.insert(
            id,
            SessionOrigin {
                dist: walked.saturating_sub(i + 1),
                ..origin
            },
        );
    }
    Ok((walked == 0, origin))
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PrimaryArtistKey {
    Library(i64),
    Unbound(i64),
}

/// Checks whether `(target_at, target_uuid)` is the listener's earliest counted
/// play across all `heard_artist_id` rows of one artist, honoring PR #910's
/// counting rules (including undated `not_before_ms` bounds and zoneless plays).
fn is_first_artist_play(
    connection: &Connection,
    listener: i64,
    ha_ids: &[i64],
    target_at: i64,
    target_uuid: [u8; 16],
    now_ms: i64,
) -> Result<bool, Error> {
    let mut dated_stmt = connection.prepare_cached(FIRST_ARTIST_DATED_PLAY)?;
    for &ha_id in ha_ids {
        let mut rows = dated_stmt.query((listener, ha_id))?;
        let mut date_limit: Option<i64> = None;
        while let Some(row) = rows.next()? {
            let local_date: i64 = row.get("local_date")?;
            let at_ms: Option<i64> = row.get("at_ms")?;
            let Some(at_ms) = at_ms else { continue };
            if at_ms > now_ms {
                continue;
            }
            let limit = *date_limit.get_or_insert_with(|| add_calendar_days(local_date, 2));
            if local_date > limit {
                break;
            }
            let uuid: [u8; 16] = row.get("uuid")?;
            if (at_ms, uuid) < (target_at, target_uuid) {
                return Ok(false);
            }
        }
    }
    let mut undated_stmt = connection.prepare_cached(FIRST_ARTIST_UNDATED_PLAY)?;
    for &ha_id in ha_ids {
        let mut rows = undated_stmt.query((listener, ha_id))?;
        while let Some(row) = rows.next()? {
            let at_ms: Option<i64> = row.get("at_ms")?;
            match at_ms {
                Some(at) if at <= now_ms => {
                    let uuid: [u8; 16] = row.get("uuid")?;
                    if (at, uuid) < (target_at, target_uuid) {
                        return Ok(false);
                    }
                }
                Some(_) => {}
                None => {
                    let not_before: Option<i64> = row.get("not_before_ms")?;
                    if not_before.is_none_or(|nb| nb < target_at) {
                        return Ok(false);
                    }
                }
            }
        }
    }
    Ok(true)
}

/// Checks whether `(target_at, target_uuid)` is the listener's earliest counted
/// play across `rec_ids` (canonical recording plus merged predecessors).
fn is_first_recording_play(
    connection: &Connection,
    listener: i64,
    rec_ids: &[i64],
    target_at: i64,
    target_uuid: [u8; 16],
) -> Result<bool, Error> {
    let mut timed_stmt = connection.prepare_cached(FIRST_RECORDING_TIMED_PLAY)?;
    for &rid in rec_ids {
        let mut rows = timed_stmt.query((listener, rid))?;
        while let Some(row) = rows.next()? {
            let at_ms: i64 = row.get("at_ms")?;
            if at_ms > target_at {
                break;
            }
            let uuid: [u8; 16] = row.get("uuid")?;
            if (at_ms, uuid) < (target_at, target_uuid) {
                return Ok(false);
            }
        }
    }
    let mut undated_stmt = connection.prepare_cached(FIRST_RECORDING_UNDATED_PLAY)?;
    for &rid in rec_ids {
        let mut rows = undated_stmt.query((listener, rid))?;
        while let Some(row) = rows.next()? {
            let not_before: Option<i64> = row.get("not_before_ms")?;
            if not_before.is_none_or(|nb| nb < target_at) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Batch-loads the full recording family (canonical + transitive merged
/// predecessors) for every canonical recording ID in `cids`.
fn load_recording_families_batch(
    connection: &Connection,
    cids: &[i64],
) -> Result<HashMap<i64, Vec<i64>>, Error> {
    let mut families: HashMap<i64, Vec<i64>> = HashMap::with_capacity(cids.len());
    let mut owner: HashMap<i64, i64> = HashMap::with_capacity(cids.len());
    let mut frontier: Vec<i64> = Vec::with_capacity(cids.len());
    for &cid in cids {
        if owner.insert(cid, cid).is_none() {
            families.insert(cid, vec![cid]);
            frontier.push(cid);
        }
    }
    let mut stmt = connection.prepare_cached(RECORDING_PREDECESSORS_BATCH)?;
    while !frontier.is_empty() {
        let json = serde_json::to_string(&frontier)?;
        let mut next_frontier = Vec::new();
        let mut rows = stmt.query([&json])?;
        while let Some(row) = rows.next()? {
            let pred: i64 = row.get("entity_id")?;
            let succ: i64 = row.get("successor_id")?;
            if let Some(&root) = owner.get(&succ)
                && owner.insert(pred, root).is_none()
            {
                families.entry(root).or_default().push(pred);
                next_frontier.push(pred);
            }
        }
        frontier = next_frontier;
    }
    Ok(families)
}

/// Returns a `scrobble_subject` item's normalized title key if cached or
/// resolvable from `source_item`, caching `None` for non-scrobble items.
pub(crate) fn cached_scrobble_title_key<'a>(
    connection: &Connection,
    sid: i64,
    item_cache: &'a mut HashMap<i64, Option<String>>,
) -> Result<Option<&'a str>, Error> {
    use std::collections::hash_map::Entry;
    let slot = match item_cache.entry(sid) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            let mut stmt = connection.prepare_cached(SOURCE_ITEM_KIND_KEY)?;
            let resolved = stmt
                .query_row([sid], |row| {
                    let kind = row.get_ref("item_kind")?.as_str_or_null()?;
                    if kind == Some("scrobble_subject") {
                        let pkey = row.get_ref("provider_key")?.as_str_or_null()?;
                        Ok(pkey.and_then(scrobble_subject_title_key))
                    } else {
                        Ok(None)
                    }
                })
                .optional()?
                .flatten();
            entry.insert(resolved)
        }
    };
    Ok(slot.as_deref())
}

/// Resolves an unbound play's normalized `title_key` from `source_item`
/// (`scrobble_subject`) when available, falling back to its primary observation.
fn unbound_row_title_key(
    connection: &Connection,
    pe_id: i64,
    item_kind: Option<&str>,
    provider_key: Option<&str>,
    queued_cache: &mut HashMap<TrackId, Option<String>>,
) -> Result<Option<String>, Error> {
    if item_kind == Some("scrobble_subject")
        && let Some(pkey) = provider_key
        && let Some(key) = scrobble_subject_title_key(pkey)
    {
        return Ok(Some(key));
    }
    Ok(unbound_play_title(connection, pe_id, queued_cache)?
        .map(|raw| title_key(&raw))
        .filter(|k| !k.is_empty()))
}

/// Computes `(first_song_play, first_artist_play)` for every play on a page.
fn compute_first_marks(
    connection: &Connection,
    listener: i64,
    keys: &[PlayKey],
    rows: &[PlayRow],
    today: Today,
) -> Result<Vec<(bool, bool)>, Error> {
    let mut first_song = vec![false; rows.len()];
    let mut first_artist = vec![false; rows.len()];
    let mut eligible: Vec<(usize, i64, i64, i64, [u8; 16])> = Vec::new();
    for (idx, (key, row)) in keys.iter().zip(rows.iter()).enumerate() {
        if let PlayDisposition::Dated { at_ms, local_date } = classify_play(
            row.counts,
            row.excluded,
            row.at_ms,
            row.local_date,
            today.now_ms,
        ) {
            eligible.push((idx, key.id, at_ms, local_date, key.uuid));
        }
    }
    if eligible.is_empty() {
        return Ok(vec![(false, false); rows.len()]);
    }

    let elig_ids: Vec<i64> = eligible.iter().map(|&(_, pe_id, ..)| pe_id).collect();
    let elig_json = serde_json::to_string(&elig_ids)?;

    // Batch-fetch primary artist (lowest `pa.id`) per eligible play.
    let mut primary_by_play: HashMap<i64, (i64, i64, Option<i64>, String)> =
        HashMap::with_capacity(eligible.len());
    let mut pa_stmt = connection.prepare_cached(PLAY_PRIMARY_ARTIST_KEYS_BATCH)?;
    let mut pa_rows = pa_stmt.query([&elig_json])?;
    while let Some(row) = pa_rows.next()? {
        let pe_id: i64 = row.get("pe_id")?;
        let pa_id: i64 = row.get("pa_id")?;
        if primary_by_play
            .get(&pe_id)
            .is_some_and(|(cur, ..)| pa_id >= *cur)
        {
            continue;
        }
        let ha_id: i64 = row.get("ha_id")?;
        let canonical_artist: Option<i64> = row.get("canonical_artist")?;
        let akey = if let Some(name) = row.get::<_, Option<String>>("artist_name")? {
            artist_key(&name)
        } else {
            row.get::<_, Option<String>>("name_key")?
                .unwrap_or_default()
        };
        primary_by_play.insert(pe_id, (pa_id, ha_id, canonical_artist, akey));
    }

    // Batch-fetch canonical recording IDs for eligible bound plays.
    let mut rec_by_play: HashMap<i64, i64> = HashMap::new();
    let mut rec_stmt = connection.prepare_cached(PLAY_CANONICAL_RECORDINGS_BATCH)?;
    let mut rec_rows = rec_stmt.query([&elig_json])?;
    while let Some(row) = rec_rows.next()? {
        rec_by_play.insert(row.get("pe_id")?, row.get("cid")?);
    }

    // Page-scoped `heard_artist` lookup: only query the canonical artists and
    // unbound artist keys present on this page (never scanning `heard_artist`).
    let mut page_canon_ids: BTreeSet<i64> = primary_by_play
        .values()
        .filter_map(|&(_, _, cid, _)| cid)
        .collect();
    let mut page_unbound_keys: BTreeSet<String> = BTreeSet::new();
    for &(idx, pe_id, ..) in &eligible {
        if rec_by_play.contains_key(&pe_id) {
            continue;
        }
        if let Some(HistorySubject::Song {
            recording_id: None,
            artist_key: Some(akey),
            title_key: Some(_),
        }) = rows.get(idx).and_then(|r| r.song_subject.as_ref())
        {
            page_unbound_keys.insert(akey.clone());
        }
    }
    let mut by_artist_key: HashMap<String, Vec<i64>> = HashMap::new();
    if !page_unbound_keys.is_empty() {
        let keys_vec: Vec<String> = page_unbound_keys.into_iter().collect();
        let keys_json = serde_json::to_string(&keys_vec)?;
        let mut stmt = connection.prepare_cached(HEARD_ARTISTS_BY_KEYS_BATCH)?;
        let mut krows = stmt.query([&keys_json])?;
        while let Some(row) = krows.next()? {
            let hid: i64 = row.get("hid")?;
            let nkey: String = row.get("nkey")?;
            if let Some(cid) = row.get::<_, Option<i64>>("cid")? {
                page_canon_ids.insert(cid);
            }
            by_artist_key.entry(nkey).or_default().push(hid);
        }
    }
    let canon_vec: Vec<i64> = page_canon_ids.into_iter().collect();
    let by_canonical_artist = load_heard_artist_ids_for_canonical(connection, &canon_vec)?;
    for &(_, ha_id, canonical_artist, ref akey) in primary_by_play.values() {
        if akey.is_empty() {
            continue;
        }
        let slot = by_artist_key.entry(akey.clone()).or_default();
        if !slot.contains(&ha_id) {
            slot.push(ha_id);
        }
        if let Some(cid) = canonical_artist
            && let Some(ids) = by_canonical_artist.get(&cid)
        {
            for &id in ids {
                if !slot.contains(&id) {
                    slot.push(id);
                }
            }
        }
    }

    // 1. `firstArtistPlay`: collect the earliest eligible play on the page per
    //    distinct primary artist, batch-check `play_event_artist_listed` for
    //    an earlier dated play without joining `play_event`, and fall back to
    //    `is_first_artist_play` only when no strictly earlier play was proven.
    type ArtistFirstCheck = (usize, i64, [u8; 16], Option<i64>, i64);
    let mut seen_artists: HashSet<PrimaryArtistKey> = HashSet::new();
    let mut artist_checks: Vec<ArtistFirstCheck> = Vec::new();
    let mut check_ha_ids: BTreeSet<i64> = BTreeSet::new();
    for &(idx, pe_id, at_ms, _, uuid) in &eligible {
        let Some(&(_, ha_id, canonical_artist, ref artist_key)) = primary_by_play.get(&pe_id)
        else {
            continue;
        };
        if canonical_artist.is_none()
            && !crate::history_heard::is_unbound_artist_identity(artist_key)
        {
            continue;
        }
        let akey = match canonical_artist {
            Some(cid) => PrimaryArtistKey::Library(cid),
            None => PrimaryArtistKey::Unbound(ha_id),
        };
        if !seen_artists.insert(akey) {
            continue;
        }
        let ha_ids: &[i64] = match canonical_artist {
            Some(cid) => by_canonical_artist.get(&cid).map_or(&[][..], Vec::as_slice),
            None => std::slice::from_ref(&ha_id),
        };
        if ha_ids.is_empty() {
            continue;
        }
        check_ha_ids.extend(ha_ids.iter().copied());
        artist_checks.push((idx, at_ms, uuid, canonical_artist, ha_id));
    }
    let mut artist_min_at: HashMap<i64, Option<i64>> = HashMap::with_capacity(check_ha_ids.len());
    if !check_ha_ids.is_empty() {
        let ids_vec: Vec<i64> = check_ha_ids.into_iter().collect();
        let ids_json = serde_json::to_string(&ids_vec)?;
        let mut stmt = connection.prepare_cached(FIRST_ARTIST_MIN_AT_BATCH)?;
        let mut arows = stmt.query((listener, &ids_json, today.now_ms))?;
        while let Some(row) = arows.next()? {
            artist_min_at.insert(row.get("ha_id")?, row.get("first_at")?);
        }
    }
    for (idx, at_ms, uuid, canonical_artist, ha_id) in artist_checks {
        let ha_ids: &[i64] = match canonical_artist {
            Some(cid) => by_canonical_artist.get(&cid).map_or(&[][..], Vec::as_slice),
            None => std::slice::from_ref(&ha_id),
        };
        let disqualified = ha_ids.iter().any(|id| {
            artist_min_at
                .get(id)
                .copied()
                .flatten()
                .is_some_and(|m| m < at_ms)
        });
        if !disqualified
            && is_first_artist_play(connection, listener, ha_ids, at_ms, uuid, today.now_ms)?
            && let Some(slot) = first_artist.get_mut(idx)
        {
            *slot = true;
        }
    }

    // 2. `firstSongPlay`: bound plays batch-check covering `play_event_counted`
    //    across merged families; unbound plays reuse `song_subject`, inherit
    //    `true` when `firstArtistPlay` is already `true`, and otherwise
    //    batch-check per primary `artist_key` with cached `source_item` titles.
    let mut seen_recordings: HashSet<i64> = HashSet::new();
    let mut bound_checks: Vec<(usize, i64, i64, [u8; 16])> = Vec::new();
    let mut seen_unbound_songs: HashSet<(String, String)> = HashSet::new();
    type UnboundPending = HashMap<String, (usize, i64, [u8; 16], i64)>;
    let mut unbound_by_artist: HashMap<String, UnboundPending> = HashMap::new();
    for &(idx, pe_id, at_ms, local_date, uuid) in &eligible {
        if let Some(&cid) = rec_by_play.get(&pe_id) {
            if seen_recordings.insert(cid) {
                bound_checks.push((idx, cid, at_ms, uuid));
            }
            continue;
        }
        let Some(HistorySubject::Song {
            recording_id: None,
            artist_key: Some(akey),
            title_key: Some(tkey),
        }) = rows.get(idx).and_then(|r| r.song_subject.as_ref())
        else {
            continue;
        };
        if !crate::history_heard::is_unbound_pair_identity(akey, tkey)
            || !seen_unbound_songs.insert((akey.clone(), tkey.clone()))
        {
            continue;
        }
        if first_artist.get(idx).copied().unwrap_or(false)
            && by_artist_key.get(akey).is_some_and(|ids| ids.len() == 1)
        {
            if let Some(slot) = first_song.get_mut(idx) {
                *slot = true;
            }
            continue;
        }
        unbound_by_artist
            .entry(akey.clone())
            .or_default()
            .insert(tkey.clone(), (idx, at_ms, uuid, local_date));
    }

    if !bound_checks.is_empty() {
        let cids: Vec<i64> = bound_checks.iter().map(|&(_, cid, ..)| cid).collect();
        let families = load_recording_families_batch(connection, &cids)?;
        let all_rids: BTreeSet<i64> = families.values().flatten().copied().collect();
        let mut rec_min_at: HashMap<i64, Option<i64>> = HashMap::with_capacity(all_rids.len());
        if !all_rids.is_empty() {
            let rids_vec: Vec<i64> = all_rids.into_iter().collect();
            let rids_json = serde_json::to_string(&rids_vec)?;
            let mut stmt = connection.prepare_cached(FIRST_RECORDING_MIN_AT_BATCH)?;
            let mut rrows = stmt.query((listener, &rids_json))?;
            while let Some(row) = rrows.next()? {
                rec_min_at.insert(row.get("rid")?, row.get("first_at")?);
            }
        }
        for (idx, cid, at_ms, uuid) in bound_checks {
            let rec_ids = families.get(&cid).map_or(&[][..], Vec::as_slice);
            let disqualified = rec_ids.iter().any(|rid| {
                rec_min_at
                    .get(rid)
                    .copied()
                    .flatten()
                    .is_some_and(|m| m < at_ms)
            });
            if !disqualified
                && is_first_recording_play(connection, listener, rec_ids, at_ms, uuid)?
                && let Some(slot) = first_song.get_mut(idx)
            {
                *slot = true;
            }
        }
    }

    if !unbound_by_artist.is_empty() {
        let mut item_cache: HashMap<i64, Option<String>> = HashMap::new();
        let mut queued_cache: HashMap<TrackId, Option<String>> = HashMap::new();
        let mut dated_stmt = connection.prepare_cached(FIRST_UNBOUND_SONG_DATED)?;
        let mut undated_stmt = connection.prepare_cached(FIRST_UNBOUND_SONG_UNDATED)?;
        for (akey, mut pending) in unbound_by_artist {
            let Some(ha_ids) = by_artist_key.get(&akey) else {
                continue;
            };
            let max_date = pending
                .values()
                .map(|&(_, _, _, d)| d)
                .max()
                .map_or(99_999_999, |d| add_calendar_days(d, 2));
            let max_target_at = pending
                .values()
                .map(|&(_, at, ..)| at)
                .max()
                .unwrap_or(today.now_ms)
                .min(today.now_ms);
            for &ha_id in ha_ids {
                if pending.is_empty() {
                    break;
                }
                let mut rows = dated_stmt.query((listener, ha_id, max_date, max_target_at))?;
                while let Some(row) = rows.next()? {
                    if pending.is_empty() {
                        break;
                    }
                    let Some(at_ms): Option<i64> = row.get("at_ms")? else {
                        continue;
                    };
                    let pe_id: i64 = row.get("pe_id")?;
                    let item_id: Option<i64> = row.get("item_id")?;
                    let fallback_key;
                    let tkey: &str = if let Some(sid) = item_id
                        && let Some(k) =
                            cached_scrobble_title_key(connection, sid, &mut item_cache)?
                    {
                        k
                    } else if let Some(k) =
                        unbound_play_title(connection, pe_id, &mut queued_cache)?
                            .map(|raw| title_key(&raw))
                            .filter(|k| !k.is_empty())
                    {
                        fallback_key = k;
                        &fallback_key
                    } else {
                        continue;
                    };
                    let Some(&(_, target_at, target_uuid, _)) = pending.get(tkey) else {
                        continue;
                    };
                    let uuid: [u8; 16] = row.get("uuid")?;
                    if (at_ms, uuid) < (target_at, target_uuid)
                        && primary_artist_row(connection, pe_id)?
                            .is_some_and(|p| ha_ids.contains(&p))
                    {
                        pending.remove(tkey);
                    }
                }
            }
            if !pending.is_empty() {
                for &ha_id in ha_ids {
                    if pending.is_empty() {
                        break;
                    }
                    let mut rows = undated_stmt.query((listener, ha_id))?;
                    while let Some(row) = rows.next()? {
                        if pending.is_empty() {
                            break;
                        }
                        let pe_id: i64 = row.get("pe_id")?;
                        let item_id: Option<i64> = row.get("item_id")?;
                        let fallback_key;
                        let tkey: &str = if let Some(sid) = item_id
                            && let Some(k) =
                                cached_scrobble_title_key(connection, sid, &mut item_cache)?
                        {
                            k
                        } else if let Some(k) =
                            unbound_play_title(connection, pe_id, &mut queued_cache)?
                                .map(|raw| title_key(&raw))
                                .filter(|k| !k.is_empty())
                        {
                            fallback_key = k;
                            &fallback_key
                        } else {
                            continue;
                        };
                        let Some(&(_, target_at, target_uuid, _)) = pending.get(tkey) else {
                            continue;
                        };
                        let at_ms: Option<i64> = row.get("at_ms")?;
                        let blocks = match at_ms {
                            Some(at) if at <= today.now_ms => {
                                let uuid: [u8; 16] = row.get("uuid")?;
                                (at, uuid) < (target_at, target_uuid)
                            }
                            Some(_) => false,
                            None => {
                                let nb: Option<i64> = row.get("not_before_ms")?;
                                nb.is_none_or(|v| v < target_at)
                            }
                        };
                        if blocks
                            && primary_artist_row(connection, pe_id)?
                                .is_some_and(|p| ha_ids.contains(&p))
                        {
                            pending.remove(tkey);
                        }
                    }
                }
            }
            for (_, (idx, ..)) in pending {
                if let Some(slot) = first_song.get_mut(idx) {
                    *slot = true;
                }
            }
        }
    }

    Ok(first_song.into_iter().zip(first_artist).collect())
}

#[derive(Clone, Copy)]
struct PageMeta {
    per_row_prev: bool,
    has_older: bool,
    has_newer: bool,
    today: Today,
    library_revision: u64,
}

#[derive(Clone, Copy)]
struct SubjectPlay {
    key: PlayKey,
    local_date: Option<i64>,
    local_dow: Option<i64>,
    local_hour: Option<i64>,
}

fn drain_subject_ids(
    connection: &Connection,
    sql: &str,
    listener: i64,
    ids: &[i64],
    bounds: FilterBounds,
    seen: &mut HashSet<i64>,
    out: &mut Vec<SubjectPlay>,
) -> Result<(), Error> {
    let mut stmt = connection.prepare_cached(sql)?;
    for &id in ids {
        let mut rows = stmt.query((id, listener))?;
        while let Some(row) = rows.next()? {
            push_subject_row(seen, out, bounds, row)?;
        }
    }
    Ok(())
}

fn finish_page(
    connection: &Connection,
    listener: i64,
    keys: &[PlayKey],
    meta: PageMeta,
) -> Result<HistoryPlaysPage, Error> {
    if keys.is_empty() {
        return Ok(HistoryPlaysPage {
            plays: Vec::new(),
            older: None,
            newer: None,
            library_revision: meta.library_revision,
        });
    }
    let page_ids: Vec<i64> = keys.iter().map(|k| k.id).collect();
    let hydrated = hydrate_plays(connection, &page_ids)?;
    let mut rows = Vec::with_capacity(hydrated.len());
    let mut sessions = Vec::with_capacity(hydrated.len());
    for (row, duration_ms) in hydrated {
        sessions.push(SessionPlay {
            started_at_ms: row.at_ms,
            played_ms: row.played_ms,
            duration_ms,
        });
        rows.push(row);
    }

    let mut session_cache: HashMap<i64, SessionOrigin> = HashMap::with_capacity(keys.len());
    let mut queued_dur_cache: HashMap<TrackId, Option<i64>> = HashMap::new();
    let mut session_info: Vec<(bool, SessionOrigin)> = Vec::with_capacity(rows.len());
    for (idx, (&key, &cur_sp)) in keys.iter().zip(sessions.iter()).enumerate() {
        let cur_row = SessionRow {
            key,
            sp: cur_sp,
            local_date: rows.get(idx).and_then(|r| r.local_date),
            utc_offset_minutes: rows
                .get(idx)
                .and_then(|r| r.offset_minutes)
                .and_then(|m| i32::try_from(m).ok()),
        };
        if meta.per_row_prev || idx == 0 {
            let info = walk_session_start(
                connection,
                listener,
                cur_row,
                &mut session_cache,
                &mut queued_dur_cache,
            )?;
            session_info.push(info);
        } else if let (Some(&prev_sp), Some(&(_, prev_origin))) =
            (sessions.get(idx - 1), session_info.get(idx - 1))
        {
            let is_start = starts_session(Some(prev_sp), cur_sp);
            let origin = if is_start {
                SessionOrigin {
                    start_id: Some(Id::from_bytes(key.uuid)),
                    start_at_ms: cur_sp.started_at_ms,
                    start_local_date: cur_row.local_date,
                    start_utc_offset_minutes: cur_row.utc_offset_minutes,
                    dist: 0,
                }
            } else {
                let dist = prev_origin.dist.saturating_add(1);
                let within = dist <= MAX_SESSION_WALK;
                SessionOrigin {
                    start_id: prev_origin.start_id.filter(|_| within),
                    start_at_ms: prev_origin.start_at_ms.filter(|_| within),
                    start_local_date: prev_origin.start_local_date.filter(|_| within),
                    start_utc_offset_minutes: prev_origin
                        .start_utc_offset_minutes
                        .filter(|_| within),
                    dist,
                }
            };
            session_cache.insert(key.id, origin);
            session_info.push((is_start, origin));
        }
    }

    let marks = compute_first_marks(connection, listener, keys, &rows, meta.today)?;
    let plays = rows
        .into_iter()
        .zip(session_info)
        .zip(marks)
        .map(
            |((play, (session_start, origin)), (first_song_play, first_artist_play))| {
                HistoryPlayEntry {
                    play,
                    session_start,
                    session_start_play_id: origin.start_id,
                    first_song_play,
                    first_artist_play,
                }
            },
        )
        .collect();
    Ok(HistoryPlaysPage {
        plays,
        older: keys.first().filter(|_| meta.has_older).map(|k| k.cursor()),
        newer: keys.last().filter(|_| meta.has_newer).map(|k| k.cursor()),
        library_revision: meta.library_revision,
    })
}

fn push_subject_row(
    seen: &mut HashSet<i64>,
    rows_out: &mut Vec<SubjectPlay>,
    bounds: FilterBounds,
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<()> {
    let id: i64 = row.get("pe_id")?;
    if !seen.insert(id) {
        return Ok(());
    }
    let at_ms: Option<i64> = row.get("at_ms")?;
    if bounds.dated_only {
        let Some(at) = at_ms else {
            return Ok(());
        };
        if !bounds.matches_dated(at, row)? {
            return Ok(());
        }
    }
    rows_out.push(SubjectPlay {
        key: PlayKey {
            id,
            at_ms,
            uuid: row.get("uuid")?,
        },
        local_date: row.get("local_date")?,
        local_dow: row.get("local_dow")?,
        local_hour: row.get("local_hour")?,
    });
    Ok(())
}

fn load_subject_plays_with_meta(
    connection: &Connection,
    listener: i64,
    subject: &HistorySubject,
    bounds: FilterBounds,
) -> Result<Vec<SubjectPlay>, Error> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    match resolve_subject(connection, subject)? {
        ResolvedSubject::Empty => return Ok(Vec::new()),
        ResolvedSubject::Artists(ha_ids) => {
            drain_subject_ids(
                connection,
                SUBJECT_ARTIST_PLAYS,
                listener,
                &ha_ids,
                bounds,
                &mut seen,
                &mut out,
            )?;
        }
        ResolvedSubject::Albums(ha_ids) => {
            drain_subject_ids(
                connection,
                SUBJECT_ALBUM_PLAYS,
                listener,
                &ha_ids,
                bounds,
                &mut seen,
                &mut out,
            )?;
        }
        ResolvedSubject::Recording(cid) => {
            let rec_ids = recording_family(connection, cid)?;
            for &rid in &rec_ids {
                for sql in [
                    SUBJECT_RECORDING_COUNTED,
                    SUBJECT_RECORDING_UNCOUNTED_PLACEMENT,
                ] {
                    let mut stmt = connection.prepare_cached(sql)?;
                    let mut rows = stmt.query((listener, rid))?;
                    while let Some(row) = rows.next()? {
                        push_subject_row(&mut seen, &mut out, bounds, row)?;
                    }
                }
            }
            let mut canon_artists: BTreeSet<i64> = BTreeSet::new();
            {
                let mut ca_stmt = connection.prepare_cached(
                    "SELECT coalesce(sa.successor_id, acn.artist_id) AS cid
                     FROM recording r
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = r.display_artist_credit_id
                     LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
                     WHERE r.id = ?1",
                )?;
                for &rid in &rec_ids {
                    for ca in ca_stmt.query_map([rid], |row| row.get::<_, i64>("cid"))? {
                        canon_artists.insert(ca?);
                    }
                }
            }
            let ca_vec: Vec<i64> = canon_artists.into_iter().collect();
            let mut artist_rows: BTreeSet<i64> = BTreeSet::new();
            for ids in load_heard_artist_ids_for_canonical(connection, &ca_vec)?.into_values() {
                artist_rows.extend(ids);
            }
            let mut stmt = connection.prepare_cached(SUBJECT_RECORDING_UNCOUNTED_ARTIST)?;
            for &rid in &rec_ids {
                for &ha_id in &artist_rows {
                    let mut rows = stmt.query((listener, rid, ha_id))?;
                    while let Some(row) = rows.next()? {
                        push_subject_row(&mut seen, &mut out, bounds, row)?;
                    }
                }
            }
        }
        ResolvedSubject::UnboundSong { artists, title_key } => {
            let mut stmt = connection.prepare_cached(SUBJECT_UNBOUND_SONG_PLAYS)?;
            let mut queued_cache: HashMap<TrackId, Option<String>> = HashMap::new();
            for &ha_id in &artists {
                let mut rows = stmt.query((ha_id, listener))?;
                while let Some(row) = rows.next()? {
                    if row.get::<_, Option<i64>>("recording_id")?.is_some() {
                        continue;
                    }
                    let pe_id: i64 = row.get("pe_id")?;
                    if seen.contains(&pe_id) {
                        continue;
                    }
                    let item_kind: Option<String> = row.get("item_kind")?;
                    let provider_key: Option<String> = row.get("provider_key")?;
                    if unbound_row_title_key(
                        connection,
                        pe_id,
                        item_kind.as_deref(),
                        provider_key.as_deref(),
                        &mut queued_cache,
                    )?
                    .as_deref()
                        == Some(title_key.as_str())
                        && primary_artist_row(connection, pe_id)?
                            .is_some_and(|p| artists.contains(&p))
                    {
                        push_subject_row(&mut seen, &mut out, bounds, row)?;
                    }
                }
            }
        }
    }
    out.sort_unstable_by_key(|sp| sp.key.sort_key());
    Ok(out)
}

fn load_subject_plays(
    connection: &Connection,
    listener: i64,
    subject: &HistorySubject,
    bounds: FilterBounds,
) -> Result<Vec<PlayKey>, Error> {
    Ok(
        load_subject_plays_with_meta(connection, listener, subject, bounds)?
            .into_iter()
            .map(|sp| sp.key)
            .collect(),
    )
}

/// Checks which plays among `play_ids` belong to `subject` without scanning
/// all-time plays of `subject` (O(`play_ids.len()`) via primary-key and
/// autoindex batch lookups).
fn match_subject_on_plays(
    connection: &Connection,
    resolved: &ResolvedSubject,
    play_ids: &[i64],
) -> Result<HashSet<i64>, Error> {
    if play_ids.is_empty() || matches!(resolved, ResolvedSubject::Empty) {
        return Ok(HashSet::new());
    }
    let json = serde_json::to_string(play_ids)?;
    let mut matched = HashSet::new();
    match resolved {
        ResolvedSubject::Empty => {}
        ResolvedSubject::Artists(ha_ids) => {
            let want: HashSet<i64> = ha_ids.iter().copied().collect();
            let mut stmt = connection.prepare_cached(PLAY_ARTISTS_IN_BATCH)?;
            let mut rows = stmt.query([&json])?;
            while let Some(row) = rows.next()? {
                let pe_id: i64 = row.get("pe_id")?;
                let ha_id: i64 = row.get("ha_id")?;
                if want.contains(&ha_id) {
                    matched.insert(pe_id);
                }
            }
        }
        ResolvedSubject::Albums(ha_ids) => {
            let want: HashSet<i64> = ha_ids.iter().copied().collect();
            let mut stmt = connection.prepare_cached(PLAY_SUBJECT_COLS_BATCH)?;
            let mut rows = stmt.query([&json])?;
            while let Some(row) = rows.next()? {
                if let Some(aid) = row.get::<_, Option<i64>>("album_id")?
                    && want.contains(&aid)
                {
                    matched.insert(row.get("pe_id")?);
                }
            }
        }
        ResolvedSubject::Recording(cid) => {
            let mut stmt = connection.prepare_cached(PLAY_SUBJECT_COLS_BATCH)?;
            let mut rows = stmt.query([&json])?;
            while let Some(row) = rows.next()? {
                if row.get::<_, Option<i64>>("canonical_rec")? == Some(*cid) {
                    matched.insert(row.get("pe_id")?);
                }
            }
        }
        ResolvedSubject::UnboundSong { artists, title_key } => {
            let mut unbound_ids = Vec::new();
            {
                let mut stmt = connection.prepare_cached(PLAY_SUBJECT_COLS_BATCH)?;
                let mut rows = stmt.query([&json])?;
                while let Some(row) = rows.next()? {
                    if row.get::<_, Option<i64>>("canonical_rec")?.is_none() {
                        unbound_ids.push(row.get::<_, i64>("pe_id")?);
                    }
                }
            }
            if !unbound_ids.is_empty() {
                let ujson = serde_json::to_string(&unbound_ids)?;
                let mut primary: HashMap<i64, (i64, i64)> = HashMap::new();
                {
                    let mut stmt = connection.prepare_cached(PLAY_ARTISTS_IN_BATCH)?;
                    let mut rows = stmt.query([&ujson])?;
                    while let Some(row) = rows.next()? {
                        let pe_id: i64 = row.get("pe_id")?;
                        let pa_id: i64 = row.get("pa_id")?;
                        let ha_id: i64 = row.get("ha_id")?;
                        if primary.get(&pe_id).is_none_or(|&(cur, _)| pa_id < cur) {
                            primary.insert(pe_id, (pa_id, ha_id));
                        }
                    }
                }
                let mut unbound = UnboundSongResolver::default();
                for (pe_id, (_, ha_id)) in primary {
                    if artists.contains(&ha_id)
                        && unbound.matches_subject(connection, pe_id, artists, title_key)?
                    {
                        matched.insert(pe_id);
                    }
                }
            }
        }
    }
    Ok(matched)
}

fn row_to_session_play(
    connection: &Connection,
    row: &rusqlite::Row<'_>,
    queued_dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<SessionRow, Error> {
    let key = PlayKey {
        id: row.get("pe_id")?,
        at_ms: row.get("at_ms")?,
        uuid: row.get("uuid")?,
    };
    let local_date: Option<i64> = row.get("local_date")?;
    let utc_offset_minutes: Option<i32> = row.get("utc_offset_minutes")?;
    let played_ms: Option<i64> = row.get("played_ms")?;
    let mut duration_ms: Option<i64> = row.get("duration_ms")?;
    let is_ours: i64 = row.get("is_ours")?;
    if played_ms.is_none() && duration_ms.is_none() && is_ours != 0 {
        let track_id: Option<i64> = row.get("track_id")?;
        let recording_id: Option<i64> = row.get("recording_id")?;
        let fallback: Option<(Option<String>, Option<String>, Option<i64>)> = connection
            .prepare_cached(PLAY_SESSION_FALLBACK_DURATION)?
            .query_row([key.id], |r| {
                Ok((
                    r.get("obs_kind")?,
                    r.get("obs_record")?,
                    r.get("held_duration_ms")?,
                ))
            })
            .optional()?;
        if let Some((obs_kind, obs_record, held_dur)) = fallback {
            if track_id.is_none() && recording_id.is_none() {
                duration_ms = held_dur;
            }
            if duration_ms.is_none()
                && obs_kind.as_deref() == Some("capture")
                && let Some(raw) = obs_record.as_deref()
            {
                duration_ms = queued_capture_duration(connection, raw, queued_dur_cache)?;
            }
        }
    }
    Ok(SessionRow {
        key,
        sp: SessionPlay {
            started_at_ms: key.at_ms,
            played_ms,
            duration_ms,
        },
        local_date,
        utc_offset_minutes,
    })
}

/// One listening session expanded along the listener's full timeline.
struct ExpandedSession {
    plays: Vec<PlayKey>,
    sessions: Vec<SessionPlay>,
    start_local_date: Option<i64>,
    start_utc_offset_minutes: Option<i32>,
    walk_hit_before: bool,
    walk_hit_after: bool,
}

impl ExpandedSession {
    fn first_key(&self) -> Option<PlayKey> {
        self.plays.first().copied()
    }

    fn last_key(&self) -> Option<PlayKey> {
        self.plays.last().copied()
    }

    fn start_play_id(&self) -> Id {
        self.plays
            .first()
            .map_or_else(|| Id::from_bytes([0; 16]), |k| Id::from_bytes(k.uuid))
    }
}

/// Expands the complete listening session containing `anchor` by walking
/// backward and forward along `play_event_recent` (capped at
/// `MAX_SESSION_WALK` in each direction).
fn expand_session(
    connection: &Connection,
    listener: i64,
    anchor: PlayKey,
    queued_dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<ExpandedSession, Error> {
    if anchor.at_ms.is_none() {
        return Ok(ExpandedSession {
            plays: vec![anchor],
            sessions: vec![SessionPlay {
                started_at_ms: None,
                played_ms: None,
                duration_ms: None,
            }],
            start_local_date: None,
            start_utc_offset_minutes: None,
            walk_hit_before: false,
            walk_hit_after: false,
        });
    }
    let anchor_row = {
        let mut stmt = connection.prepare_cached(PLAY_SESSION_ROW)?;
        let mut rows = stmt.query([anchor.id])?;
        let Some(row) = rows.next()? else {
            return Err(Error::NotFound("no such play"));
        };
        row_to_session_play(connection, row, queued_dur_cache)?
    };

    let anchor_at = anchor.at_ms.unwrap_or(0);
    let mut before: Vec<SessionRow> = Vec::new();
    let mut walk_hit_before = false;
    {
        let mut later = anchor_row.sp;
        let mut walked = 0usize;
        let mut stmt = connection.prepare_cached(PLAYS_PREV_SESSION_BATCH)?;
        // Stream up to `MAX_SESSION_WALK` in-session plays backward plus 1
        // lookahead step without draining unused rows.
        let mut rows = stmt.query((
            listener,
            anchor_at,
            anchor.uuid,
            (MAX_SESSION_WALK + 1) as i64,
        ))?;
        while let Some(row) = rows.next()? {
            let prev = row_to_session_play(connection, row, queued_dur_cache)?;
            if starts_session(Some(prev.sp), later) {
                break;
            }
            if walked == MAX_SESSION_WALK {
                walk_hit_before = true;
                break;
            }
            before.push(prev);
            later = prev.sp;
            walked += 1;
        }
    }
    before.reverse();

    let mut after: Vec<SessionRow> = Vec::new();
    let mut walk_hit_after = false;
    {
        let mut earlier = anchor_row.sp;
        let mut walked = 0usize;
        let mut stmt = connection.prepare_cached(PLAYS_NEXT_SESSION_BATCH)?;
        // Stream up to `MAX_SESSION_WALK` in-session plays forward plus 1
        // lookahead step without draining unused rows.
        let mut rows = stmt.query((
            listener,
            anchor_at,
            anchor.uuid,
            (MAX_SESSION_WALK + 1) as i64,
        ))?;
        while let Some(row) = rows.next()? {
            let next = row_to_session_play(connection, row, queued_dur_cache)?;
            if starts_session(Some(earlier), next.sp) {
                break;
            }
            if walked == MAX_SESSION_WALK {
                walk_hit_after = true;
                break;
            }
            after.push(next);
            earlier = next.sp;
            walked += 1;
        }
    }

    let first_row = before.first().copied().unwrap_or(anchor_row);
    let total = before.len() + 1 + after.len();
    let mut plays = Vec::with_capacity(total);
    let mut sessions = Vec::with_capacity(total);
    for r in before {
        plays.push(r.key);
        sessions.push(r.sp);
    }
    plays.push(anchor_row.key);
    sessions.push(anchor_row.sp);
    for r in after {
        plays.push(r.key);
        sessions.push(r.sp);
    }
    Ok(ExpandedSession {
        plays,
        sessions,
        start_local_date: first_row.local_date,
        start_utc_offset_minutes: first_row.utc_offset_minutes,
        walk_hit_before,
        walk_hit_after,
    })
}

/// Builds merged per-match play windows `[lo..hi)` around every matching index
/// in `matched_indices` with [`SESSION_MATCH_CONTEXT`] neighbours on each side,
/// keeping total plays within [`MAX_SESSION_PLAYS`].
fn build_session_windows(
    len: usize,
    matched_indices: &[usize],
    anchor_idx: Option<usize>,
) -> Vec<(usize, usize)> {
    if len == 0 || matched_indices.is_empty() {
        return Vec::new();
    }
    let radius = SESSION_MATCH_CONTEXT as usize;
    let cap = MAX_SESSION_PLAYS as usize;
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for &m in matched_indices {
        let lo = m.saturating_sub(radius);
        let hi = m.saturating_add(radius + 1).min(len);
        if let Some(last) = merged.last_mut()
            && lo <= last.1
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }
    let total: usize = merged.iter().map(|&(lo, hi)| hi - lo).sum();
    if total <= cap {
        return merged;
    }
    let Some(anchor) = anchor_idx else {
        let mut kept = Vec::new();
        let mut used = 0usize;
        for (lo, hi) in merged {
            let wlen = hi - lo;
            if kept.is_empty() && wlen > cap {
                kept.push((lo, lo + cap));
                break;
            }
            if used + wlen > cap {
                break;
            }
            kept.push((lo, hi));
            used += wlen;
        }
        return kept;
    };
    let center_pos = merged
        .iter()
        .position(|&(lo, hi)| anchor >= lo && anchor < hi)
        .unwrap_or_else(|| {
            merged
                .iter()
                .enumerate()
                .min_by_key(|&(_, &(lo, hi))| {
                    if anchor < lo {
                        lo - anchor
                    } else {
                        anchor.saturating_sub(hi.saturating_sub(1))
                    }
                })
                .map_or(0, |(idx, _)| idx)
        });
    let Some(&(c_lo, c_hi)) = merged.get(center_pos) else {
        return Vec::new();
    };
    if c_hi - c_lo > cap {
        let half = cap / 2;
        let max_lo = c_hi.saturating_sub(cap);
        let lo = anchor.saturating_sub(half).clamp(c_lo, max_lo);
        return vec![(lo, (lo + cap).min(c_hi))];
    }
    let mut used = c_hi - c_lo;
    let mut left = center_pos;
    let mut right = center_pos;
    let mut left_done = left == 0;
    let mut right_done = right + 1 >= merged.len();
    while !left_done || !right_done {
        if !left_done {
            if left == 0 {
                left_done = true;
            } else if let Some(&(lo, hi)) = merged.get(left - 1)
                && used + (hi - lo) <= cap
            {
                left -= 1;
                used += hi - lo;
            } else {
                left_done = true;
            }
        }
        if !right_done {
            if let Some(&(lo, hi)) = merged.get(right + 1)
                && used + (hi - lo) <= cap
            {
                right += 1;
                used += hi - lo;
            } else {
                right_done = true;
            }
        }
    }
    merged.get(left..=right).unwrap_or_default().to_vec()
}

/// One selected session with its computed play windows and exact gap metadata.
struct WindowedSession {
    expanded: ExpandedSession,
    /// `(abs_idx, inter_window_omitted_before)` for each play to emit in
    /// chronological order; `inter_window_omitted_before` is only set for gaps
    /// between windows (never on the first row).
    selected: Vec<(usize, Option<u64>)>,
    matched_count: Option<u64>,
    omitted_before: Option<u64>,
    omitted_after: Option<u64>,
}

impl WindowedSession {
    fn win_len(&self) -> usize {
        self.selected.len()
    }
}

fn build_windowed_session(
    expanded: ExpandedSession,
    all_subject_ids: &HashSet<i64>,
    anchor_play_id: Option<i64>,
) -> Option<WindowedSession> {
    let mut matched_indices = Vec::new();
    for (idx, k) in expanded.plays.iter().enumerate() {
        if all_subject_ids.contains(&k.id) {
            matched_indices.push(idx);
        }
    }
    if matched_indices.is_empty() {
        return None;
    }
    let anchor_idx = anchor_play_id.and_then(|aid| expanded.plays.iter().position(|k| k.id == aid));
    let windows = build_session_windows(expanded.plays.len(), &matched_indices, anchor_idx);
    if windows.is_empty() {
        return None;
    }
    let len = expanded.plays.len();
    let mut selected: Vec<(usize, Option<u64>)> = Vec::new();
    let mut prev_hi: Option<usize> = None;
    for &(lo, hi) in &windows {
        for idx in lo..hi {
            let omitted_before = if idx == lo {
                prev_hi.and_then(|prev| (lo > prev).then_some((lo - prev) as u64))
            } else {
                None
            };
            selected.push((idx, omitted_before));
        }
        prev_hi = Some(hi);
    }
    let first_lo = windows.first().map_or(0, |&(lo, _)| lo);
    let last_hi = windows.last().map_or(len, |&(_, hi)| hi);
    let omitted_before = (!expanded.walk_hit_before).then_some(first_lo as u64);
    let omitted_after = (!expanded.walk_hit_after).then_some((len - last_hi) as u64);
    let complete = !expanded.walk_hit_before && !expanded.walk_hit_after;
    let matched_count = complete.then_some(matched_indices.len() as u64);
    Some(WindowedSession {
        expanded,
        selected,
        matched_count,
        omitted_before,
        omitted_after,
    })
}

/// Builds a whole-session window for subjectless `history.sessions`: leading
/// plays up to [`MAX_SESSION_PLAYS`] (or starting from `anchor_play_id` when
/// the session start lies beyond `MAX_SESSION_WALK`).
fn build_unscoped_session(
    expanded: ExpandedSession,
    anchor_play_id: Option<i64>,
) -> Option<WindowedSession> {
    let len = expanded.plays.len();
    if len == 0 {
        return None;
    }
    let cap = MAX_SESSION_PLAYS as usize;
    let (lo, hi) = if !expanded.walk_hit_before {
        (0, len.min(cap))
    } else if let Some(anchor_idx) =
        anchor_play_id.and_then(|aid| expanded.plays.iter().position(|k| k.id == aid))
    {
        (anchor_idx, (anchor_idx + cap).min(len))
    } else {
        (0, len.min(cap))
    };
    let selected = (lo..hi).map(|idx| (idx, None)).collect();
    let omitted_before = (!expanded.walk_hit_before).then_some(lo as u64);
    let omitted_after = (!expanded.walk_hit_after).then_some((len - hi) as u64);
    Some(WindowedSession {
        expanded,
        selected,
        matched_count: None,
        omitted_before,
        omitted_after,
    })
}

/// Cursor strictly newer than `key` (or just before `fallback_dated_ms` when
/// `key` is undated) so a `before` read lands on `key`'s session.
fn cursor_just_after(key: PlayKey, fallback_dated_ms: i64) -> PlayCursor {
    match key.at_ms {
        Some(at) => PlayCursor {
            at_ms: Some(at.saturating_add(1)),
            play_id: Id::from_bytes(key.uuid),
        },
        None => PlayCursor {
            at_ms: Some(fallback_dated_ms.saturating_sub(1)),
            play_id: Id::from_bytes(key.uuid),
        },
    }
}

/// Cursor strictly older than `key` so an `after` read lands on `key`'s
/// session.
fn cursor_just_before(key: PlayKey) -> PlayCursor {
    PlayCursor {
        at_ms: key.at_ms.map(|at| at.saturating_sub(1)),
        play_id: Id::from_bytes(key.uuid),
    }
}

#[derive(Clone, Copy)]
struct PlaysCtx<'a> {
    connection: &'a Connection,
    listener: i64,
    today: Today,
    library_revision: u64,
}

#[derive(Clone, Copy)]
struct SessionRowMeta {
    session_start: bool,
    session_start_play_id: Option<Id>,
    position: Option<u64>,
    omitted_before: Option<u64>,
}

fn finish_sessions_page(
    ctx: PlaysCtx<'_>,
    chosen: Vec<WindowedSession>,
    all_subject_ids: Option<&HashSet<i64>>,
    older: Option<PlayCursor>,
    newer: Option<PlayCursor>,
) -> Result<HistorySessionsResult, Error> {
    let total_rows: usize = chosen.iter().map(WindowedSession::win_len).sum();
    let mut keys = Vec::with_capacity(total_rows);
    let mut row_meta: Vec<SessionRowMeta> = Vec::with_capacity(total_rows);
    let mut session_lengths = Vec::with_capacity(chosen.len());
    let mut session_cache: HashMap<i64, SessionOrigin> = HashMap::new();
    let mut queued_dur_cache: HashMap<TrackId, Option<i64>> = HashMap::new();

    for ws in &chosen {
        let start_id = ws.expanded.start_play_id();
        let mut count = 0usize;
        for &(abs_idx, omitted_before) in &ws.selected {
            let (Some(&k), Some(&sp)) = (
                ws.expanded.plays.get(abs_idx),
                ws.expanded.sessions.get(abs_idx),
            ) else {
                continue;
            };
            let (session_start, session_start_play_id, position) = if !ws.expanded.walk_hit_before {
                let within = abs_idx <= MAX_SESSION_WALK;
                (
                    abs_idx == 0,
                    within.then_some(start_id),
                    within.then_some(abs_idx as u64),
                )
            } else {
                let (is_s, origin) = walk_session_start(
                    ctx.connection,
                    ctx.listener,
                    SessionRow {
                        key: k,
                        sp,
                        local_date: None,
                        utc_offset_minutes: None,
                    },
                    &mut session_cache,
                    &mut queued_dur_cache,
                )?;
                let pos = origin.start_id.map(|_| origin.dist as u64);
                (is_s, origin.start_id, pos)
            };
            keys.push(k);
            row_meta.push(SessionRowMeta {
                session_start,
                session_start_play_id,
                position,
                omitted_before,
            });
            count += 1;
        }
        session_lengths.push(count);
    }

    if keys.is_empty() {
        return Ok(HistorySessionsResult {
            sessions: Vec::new(),
            older,
            newer,
            library_revision: ctx.library_revision,
        });
    }

    let page_ids: Vec<i64> = keys.iter().map(|k| k.id).collect();
    let rows: Vec<PlayRow> = hydrate_plays(ctx.connection, &page_ids)?
        .into_iter()
        .map(|(row, _)| row)
        .collect();
    let marks = compute_first_marks(ctx.connection, ctx.listener, &keys, &rows, ctx.today)?;
    let mut flat_plays = rows
        .into_iter()
        .zip(keys.iter())
        .zip(row_meta)
        .zip(marks)
        .map(
            |(((play, key), meta), (first_song_play, first_artist_play))| HistorySessionPlayEntry {
                play: HistoryPlayEntry {
                    play,
                    session_start: meta.session_start,
                    session_start_play_id: meta.session_start_play_id,
                    first_song_play,
                    first_artist_play,
                },
                position: meta.position,
                omitted_before: meta.omitted_before,
                matched: all_subject_ids.map(|ids| ids.contains(&key.id)),
            },
        );

    let mut sessions = Vec::with_capacity(chosen.len());
    for (ws, count) in chosen.into_iter().zip(session_lengths) {
        let plays: Vec<HistorySessionPlayEntry> = flat_plays.by_ref().take(count).collect();
        let complete = !ws.expanded.walk_hit_before && !ws.expanded.walk_hit_after;
        let session_start_play_id =
            (!ws.expanded.walk_hit_before).then(|| ws.expanded.start_play_id());
        let play_count = complete.then_some(ws.expanded.plays.len() as u64);
        let started_at_ms = (!ws.expanded.walk_hit_before)
            .then(|| ws.expanded.sessions.first().and_then(|s| s.started_at_ms))
            .flatten();
        let started_date = (!ws.expanded.walk_hit_before)
            .then_some(ws.expanded.start_local_date)
            .flatten()
            .map(crate::history_pages::date);
        let started_utc_offset_minutes = (!ws.expanded.walk_hit_before)
            .then_some(ws.expanded.start_utc_offset_minutes)
            .flatten();
        let ended_at_ms = (!ws.expanded.walk_hit_after)
            .then(|| ws.expanded.sessions.last().and_then(|s| s.ended_at_ms()))
            .flatten();
        sessions.push(HistorySessionEntry {
            session_start_play_id,
            play_count,
            matched_count: ws.matched_count,
            started_at_ms,
            started_date,
            started_utc_offset_minutes,
            ended_at_ms,
            omitted_before: ws.omitted_before,
            omitted_after: ws.omitted_after,
            plays,
        });
    }

    Ok(HistorySessionsResult {
        sessions,
        older,
        newer,
        library_revision: ctx.library_revision,
    })
}

fn cursor_sort_key(c: PlayCursor) -> (bool, Option<i64>, [u8; 16]) {
    (c.at_ms.is_some(), c.at_ms, *c.play_id.as_bytes())
}

/// When `date` begins in UTC, by the calendar alone: the last days a date can
/// name begin past the last instant a clock library holds.
fn utc_day_start_ms(date: i64) -> i64 {
    const EPOCH: i64 = 19_700_101;
    calendar_days_between(EPOCH, date).unwrap_or(0) * DAY_MS
}

/// The instants a play in scope can have, in whatever zone it was played.
fn instants_around(
    from: Option<i64>,
    to: Option<i64>,
    when: Option<WhenFilter>,
    today: Today,
) -> (i64, i64) {
    let earliest = from.map_or(i64::MIN, |date| utc_day_start_ms(date) - ZONE_MARGIN_MS);
    let latest = match to {
        Some(date) => (utc_day_start_ms(date) + DAY_MS + ZONE_MARGIN_MS).min(today.now_ms),
        None if from.is_some() || when.is_some() => today.now_ms,
        None => i64::MAX,
    };
    (earliest, latest)
}

/// Unified anchor and windowing source shared by subject-scoped and all-music
/// `history.sessions` walks.
enum SessionSource<'a> {
    Subject {
        all_subject_ids: &'a HashSet<i64>,
        when_plays: &'a [PlayKey],
        landing_plays: &'a [PlayKey],
        when_meta: &'a [SubjectPlay],
    },
    All {
        when_bounds: FilterBounds,
        landing_bounds: FilterBounds,
    },
}

impl<'a> SessionSource<'a> {
    fn all_subject_ids(&self) -> Option<&'a HashSet<i64>> {
        match self {
            Self::Subject {
                all_subject_ids, ..
            } => Some(all_subject_ids),
            Self::All { .. } => None,
        }
    }

    fn next_anchor(
        &self,
        ctx: PlaysCtx<'_>,
        asc: bool,
        landing: bool,
        cursor: Option<PlayCursor>,
    ) -> Result<Option<PlayKey>, Error> {
        match self {
            Self::Subject {
                when_plays,
                landing_plays,
                ..
            } => {
                let arr = if landing { landing_plays } else { when_plays };
                if asc {
                    let idx = match cursor {
                        Some(c) => {
                            let ck = cursor_sort_key(c);
                            arr.partition_point(|k| k.sort_key() <= ck)
                        }
                        None => 0,
                    };
                    Ok(arr.get(idx).copied())
                } else {
                    let idx = match cursor {
                        Some(c) => {
                            let ck = cursor_sort_key(c);
                            arr.partition_point(|k| k.sort_key() < ck)
                        }
                        None => arr.len(),
                    };
                    Ok(idx.checked_sub(1).and_then(|i| arr.get(i).copied()))
                }
            }
            Self::All {
                when_bounds,
                landing_bounds,
            } => {
                let bounds = if landing {
                    *landing_bounds
                } else {
                    *when_bounds
                };
                Ok(
                    collect_timeline(ctx.connection, ctx.listener, asc, cursor, bounds, 1)?
                        .first()
                        .copied(),
                )
            }
        }
    }

    fn build_session(
        &self,
        expanded: ExpandedSession,
        anchor_play_id: Option<i64>,
    ) -> Option<WindowedSession> {
        match self {
            Self::Subject {
                all_subject_ids, ..
            } => build_windowed_session(expanded, all_subject_ids, anchor_play_id),
            Self::All { .. } => build_unscoped_session(expanded, anchor_play_id),
        }
    }

    fn around_qualifies(
        &self,
        ctx: PlaysCtx<'_>,
        center_exp: &ExpandedSession,
    ) -> Result<bool, Error> {
        match self {
            Self::Subject { when_plays, .. } => {
                let when_ids: HashSet<i64> = when_plays.iter().map(|k| k.id).collect();
                Ok(center_exp.plays.iter().any(|k| when_ids.contains(&k.id)))
            }
            Self::All { when_bounds, .. } => {
                let Some(w) = when_bounds.when else {
                    return Ok(true);
                };
                let (Some(first_ms), Some(last_ms)) = (
                    center_exp.first_key().and_then(|k| k.at_ms),
                    center_exp.last_key().and_then(|k| k.at_ms),
                ) else {
                    return Ok(false);
                };
                let session_when = FilterBounds {
                    from: None,
                    to: None,
                    when: Some(w),
                    min_ms: first_ms,
                    max_ms: last_ms.min(ctx.today.now_ms),
                    dated_only: true,
                };
                Ok(
                    !collect_dated(ctx.connection, ctx.listener, true, None, session_when, 1)?
                        .is_empty(),
                )
            }
        }
    }

    fn nearest_before(
        &self,
        ctx: PlaysCtx<'_>,
        from: Option<i64>,
        to: Option<i64>,
    ) -> Result<Option<PlayKey>, Error> {
        let f_ms = from.map(utc_day_start_ms);
        let t_end_ms = to.map(|t| utc_day_start_ms(t) + DAY_MS);
        match self {
            Self::Subject { when_meta, .. } => Ok(when_meta
                .iter()
                .rev()
                .find(|sp| {
                    sp.key.at_ms.is_none()
                        || from.is_some_and(|f| sp.local_date.is_some_and(|d| d < f))
                        || (sp.local_date.is_none()
                            && sp.key.at_ms.is_some_and(|at| {
                                at <= ctx.today.now_ms
                                    && match (f_ms, t_end_ms) {
                                        (Some(fm), _) => at < fm,
                                        (None, Some(te)) => at < te,
                                        (None, None) => false,
                                    }
                            }))
                })
                .map(|sp| sp.key)),
            Self::All { when_bounds, .. } => {
                if when_bounds.when.is_some() {
                    let Some(f) = from else {
                        return Ok(None);
                    };
                    let fm = f_ms.unwrap_or(i64::MIN);
                    let older_bounds = FilterBounds {
                        from: None,
                        to: Some(add_calendar_days(f, -1)),
                        when: when_bounds.when,
                        min_ms: i64::MIN,
                        max_ms: fm.saturating_add(ZONE_MARGIN_MS).min(ctx.today.now_ms),
                        dated_only: true,
                    };
                    return Ok(collect_dated(
                        ctx.connection,
                        ctx.listener,
                        false,
                        None,
                        older_bounds,
                        1,
                    )?
                    .first()
                    .copied());
                }
                let start_ms = match (f_ms, t_end_ms) {
                    (Some(fm), _) => fm.saturating_add(ZONE_MARGIN_MS).min(ctx.today.now_ms),
                    (None, Some(te)) => te.saturating_sub(1).min(ctx.today.now_ms),
                    (None, None) => return Ok(None),
                };
                let mut stmt = ctx.connection.prepare_cached(PLAYS_DATED_DESC)?;
                let mut rows = stmt.query((ctx.listener, start_ms))?;
                while let Some(row) = rows.next()? {
                    let at_ms: i64 = row.get("at_ms")?;
                    let local_date: Option<i64> = row.get("local_date")?;
                    let matches = match (from, f_ms, t_end_ms) {
                        (Some(f), Some(fm), _) => {
                            local_date.is_some_and(|d| d < f)
                                || (local_date.is_none() && at_ms < fm)
                        }
                        (None, None, Some(te)) => local_date.is_none() && at_ms < te,
                        _ => false,
                    };
                    if matches {
                        return Ok(Some(PlayKey {
                            id: row.get("pe_id")?,
                            at_ms: Some(at_ms),
                            uuid: row.get("uuid")?,
                        }));
                    }
                }
                Ok(
                    collect_undated(ctx.connection, ctx.listener, false, None, 1)?
                        .first()
                        .copied(),
                )
            }
        }
    }

    fn nearest_after(
        &self,
        ctx: PlaysCtx<'_>,
        from: Option<i64>,
        to: Option<i64>,
    ) -> Result<Option<PlayKey>, Error> {
        let f_ms = from.map(utc_day_start_ms);
        let t_end_ms = to.map(|t| utc_day_start_ms(t) + DAY_MS);
        let zoneless_from_ms = f_ms.or(t_end_ms);
        match self {
            Self::Subject { when_meta, .. } => Ok(when_meta
                .iter()
                .find(|sp| {
                    sp.key.at_ms.is_some_and(|at| at > ctx.today.now_ms)
                        || to.is_some_and(|t| sp.local_date.is_some_and(|d| d > t))
                        || (sp.local_date.is_none()
                            && zoneless_from_ms.is_some_and(|zm| {
                                sp.key
                                    .at_ms
                                    .is_some_and(|at| at <= ctx.today.now_ms && at >= zm)
                            }))
                })
                .map(|sp| sp.key)),
            Self::All { when_bounds, .. } => {
                if when_bounds.when.is_some() {
                    let Some(t) = to else {
                        return Ok(None);
                    };
                    let te = t_end_ms.unwrap_or(i64::MAX);
                    let newer_bounds = FilterBounds {
                        from: Some(add_calendar_days(t, 1)),
                        to: None,
                        when: when_bounds.when,
                        min_ms: te.saturating_sub(ZONE_MARGIN_MS),
                        max_ms: ctx.today.now_ms,
                        dated_only: true,
                    };
                    return Ok(collect_dated(
                        ctx.connection,
                        ctx.listener,
                        true,
                        None,
                        newer_bounds,
                        1,
                    )?
                    .first()
                    .copied());
                }
                let start_ms = match (f_ms, t_end_ms) {
                    (Some(fm), _) => fm,
                    (None, Some(te)) => te.saturating_sub(ZONE_MARGIN_MS),
                    (None, None) => ctx.today.now_ms.saturating_add(1),
                }
                .min(ctx.today.now_ms.saturating_add(1));
                let mut stmt = ctx.connection.prepare_cached(PLAYS_DATED_ASC)?;
                let mut rows = stmt.query((ctx.listener, start_ms))?;
                while let Some(row) = rows.next()? {
                    let at_ms: i64 = row.get("at_ms")?;
                    let local_date: Option<i64> = row.get("local_date")?;
                    let matches = at_ms > ctx.today.now_ms
                        || to.is_some_and(|t| local_date.is_some_and(|d| d > t))
                        || (local_date.is_none() && zoneless_from_ms.is_some_and(|zm| at_ms >= zm));
                    if matches {
                        return Ok(Some(PlayKey {
                            id: row.get("pe_id")?,
                            at_ms: Some(at_ms),
                            uuid: row.get("uuid")?,
                        }));
                    }
                }
                Ok(None)
            }
        }
    }
}

type PlaySortKey = (bool, Option<i64>, [u8; 16]);

/// Advances one distinct non-overlapping session in `asc` (forward) or `!asc`
/// (backward) direction along `source`, updating `scan_cur` strictly past each
/// expanded session so the loop always terminates. When `stop_after` is set
/// (`asc == true`), stops before expanding an anchor strictly past `stop_after`.
fn step_one_session(
    ctx: PlaysCtx<'_>,
    source: &SessionSource<'_>,
    mode: (bool, bool),
    scan_cur: &mut Option<PlayCursor>,
    bounds: (Option<PlaySortKey>, Option<PlaySortKey>),
    queued_dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<Option<(WindowedSession, PlayKey, PlayKey)>, Error> {
    let (asc, landing) = mode;
    let (boundary, stop_after) = bounds;
    loop {
        let Some(anchor) = source.next_anchor(ctx, asc, landing, *scan_cur)? else {
            return Ok(None);
        };
        if asc && stop_after.is_some_and(|stop| anchor.sort_key() > stop) {
            return Ok(None);
        }
        let exp = expand_session(ctx.connection, ctx.listener, anchor, queued_dur_cache)?;
        let first_key = exp.first_key().unwrap_or(anchor);
        let last_key = exp.last_key().unwrap_or(anchor);
        let first_sort = first_key.sort_key();
        let last_sort = last_key.sort_key();
        *scan_cur = Some(if asc {
            last_key.cursor()
        } else {
            first_key.cursor()
        });
        let overlaps = if asc {
            boundary.is_some_and(|b| first_sort <= b)
        } else {
            boundary.is_some_and(|b| last_sort >= b)
        };
        if overlaps {
            continue;
        }
        if let Some(ws) = source.build_session(exp, None) {
            return Ok(Some((ws, first_key, last_key)));
        }
    }
}

#[derive(Clone, Copy)]
struct SessionCap {
    sessions: usize,
    plays: usize,
}

/// Walks up to `cap.sessions` sessions (capped at `cap.plays` total plays,
/// always returning at least one session) in either direction.
///
/// On a date-bounded landing (`landing == true`), the first session is anchored
/// in the landing range and subsequent sessions on the same page walk the full
/// `when` timeline (capped at `stop_after` when both `from` and `to` are set)
/// so a landing page is always a contiguous slice of the timeline and never
/// skips a zoneless session sitting between two dated sessions.
fn walk_direction(
    ctx: PlaysCtx<'_>,
    source: &SessionSource<'_>,
    mode: (bool, bool, Option<PlaySortKey>),
    start_cursor: Option<PlayCursor>,
    cap: SessionCap,
    queued_dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<Vec<WindowedSession>, Error> {
    let (asc, landing, stop_after) = mode;
    let mut scan_cur = start_cursor;
    let mut boundary = start_cursor.map(cursor_sort_key);
    let mut out = Vec::new();
    let mut used = 0usize;
    while out.len() < cap.sessions {
        let step_landing = landing && out.is_empty();
        if !step_landing
            && asc
            && stop_after.is_some_and(|stop| boundary.is_some_and(|b| b >= stop))
        {
            break;
        }
        let Some((ws, first_key, last_key)) = step_one_session(
            ctx,
            source,
            (asc, step_landing),
            &mut scan_cur,
            (boundary, if step_landing { None } else { stop_after }),
            queued_dur_cache,
        )?
        else {
            break;
        };
        if !out.is_empty() && used + ws.win_len() > cap.plays {
            break;
        }
        boundary = Some(if asc {
            last_key.sort_key()
        } else {
            first_key.sort_key()
        });
        used += ws.win_len();
        out.push(ws);
    }
    if !asc {
        out.reverse();
    }
    Ok(out)
}

/// Expands the session containing `target` and alternates adding older and
/// newer sessions outward, stopping once either `session_limit` or `max_plays`
/// is reached.
fn walk_around(
    ctx: PlaysCtx<'_>,
    source: &SessionSource<'_>,
    target: PlayKey,
    session_limit: usize,
    max_plays: usize,
    queued_dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<Vec<WindowedSession>, Error> {
    let not_found = || match source {
        SessionSource::Subject { .. } => Error::NotFound("no such play for this subject"),
        SessionSource::All { .. } => Error::NotFound("no such play"),
    };
    let center_exp = expand_session(ctx.connection, ctx.listener, target, queued_dur_cache)?;
    if !source.around_qualifies(ctx, &center_exp)? {
        return Err(not_found());
    }
    let center = source
        .build_session(center_exp, Some(target.id))
        .ok_or_else(not_found)?;
    let center_first = center.expanded.first_key().ok_or_else(not_found)?;
    let center_last = center.expanded.last_key().ok_or_else(not_found)?;

    let mut o_cur = Some(center_first.cursor());
    let mut n_cur = Some(center_last.cursor());
    let mut cur_oldest_first = center_first.sort_key();
    let mut cur_newest_last = center_last.sort_key();
    let mut kept_older = Vec::new();
    let mut kept_newer = Vec::new();
    let mut used = center.win_len();
    let mut total_sessions = 1usize;
    let mut older_done = false;
    let mut newer_done = false;

    while total_sessions < session_limit && (!older_done || !newer_done) {
        if !older_done && total_sessions < session_limit {
            match step_one_session(
                ctx,
                source,
                (false, false),
                &mut o_cur,
                (Some(cur_oldest_first), None),
                queued_dur_cache,
            )? {
                Some((ws, first_key, _)) if used + ws.win_len() <= max_plays => {
                    cur_oldest_first = first_key.sort_key();
                    used += ws.win_len();
                    kept_older.push(ws);
                    total_sessions += 1;
                }
                _ => older_done = true,
            }
        }
        if !newer_done && total_sessions < session_limit {
            match step_one_session(
                ctx,
                source,
                (true, false),
                &mut n_cur,
                (Some(cur_newest_last), None),
                queued_dur_cache,
            )? {
                Some((ws, _, last_key)) if used + ws.win_len() <= max_plays => {
                    cur_newest_last = last_key.sort_key();
                    used += ws.win_len();
                    kept_newer.push(ws);
                    total_sessions += 1;
                }
                _ => newer_done = true,
            }
        }
    }
    kept_older.reverse();
    let mut out = Vec::with_capacity(kept_older.len() + 1 + kept_newer.len());
    out.extend(kept_older);
    out.push(center);
    out.extend(kept_newer);
    Ok(out)
}

/// Emits a session cursor on the `older` (`asc == false`) or `newer`
/// (`asc == true`) side only when following it will actually return at least
/// one non-overlapping session. When the edge session reached its true end
/// (`!walk_hit`), any qualifying play beyond it is guaranteed to belong to a
/// distinct session (O(1) probe); when the walk bound was hit, verifies via a
/// 1-session walk so a cursor never leads to an empty page.
fn edge_session_cursor(
    ctx: PlaysCtx<'_>,
    source: &SessionSource<'_>,
    asc: bool,
    edge: Option<&WindowedSession>,
    max_plays: usize,
    queued_dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<Option<PlayCursor>, Error> {
    let Some(ws) = edge else {
        return Ok(None);
    };
    let (key, walk_hit) = if asc {
        (ws.expanded.last_key(), ws.expanded.walk_hit_after)
    } else {
        (ws.expanded.first_key(), ws.expanded.walk_hit_before)
    };
    let Some(key) = key else {
        return Ok(None);
    };
    let cur = key.cursor();
    let has_more = if !walk_hit {
        source.next_anchor(ctx, asc, false, Some(cur))?.is_some()
    } else {
        !walk_direction(
            ctx,
            source,
            (asc, false, None),
            Some(cur),
            SessionCap {
                sessions: 1,
                plays: max_plays,
            },
            queued_dur_cache,
        )?
        .is_empty()
    };
    Ok(has_more.then_some(cur))
}

/// Computes `(older, newer)` cursors for an empty date landing so the client
/// can scroll to the nearest sessions on either side without ever receiving
/// two cursors that open the same spanning session (when both nearest anchors
/// expand to the same session, `older` opens it and `newer` advances to the
/// next distinct session after it, or is omitted).
fn empty_landing_cursors(
    ctx: PlaysCtx<'_>,
    source: &SessionSource<'_>,
    from: Option<i64>,
    to: Option<i64>,
    max_plays: usize,
    queued_dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<(Option<PlayCursor>, Option<PlayCursor>), Error> {
    let mut older_last: Option<PlayKey> = None;
    let older = if from.is_some() || to.is_some() {
        let fallback_ms = match (from, to) {
            (Some(f), _) => utc_day_start_ms(f) - ZONE_MARGIN_MS,
            (None, Some(t)) => utc_day_start_ms(t) + DAY_MS,
            (None, None) => unreachable!(),
        };
        match source.nearest_before(ctx, from, to)? {
            Some(a) => {
                let exp = expand_session(ctx.connection, ctx.listener, a, queued_dur_cache)?;
                let last = exp.last_key().unwrap_or(a);
                older_last = Some(last);
                Some(cursor_just_after(last, fallback_ms))
            }
            None => None,
        }
    } else {
        None
    };

    let newer = match source.nearest_after(ctx, from, to)? {
        Some(a) => {
            let exp = expand_session(ctx.connection, ctx.listener, a, queued_dur_cache)?;
            let first = exp.first_key().unwrap_or(a);
            if let Some(ol) = older_last
                && first.sort_key() <= ol.sort_key()
            {
                let next = walk_direction(
                    ctx,
                    source,
                    (true, false, None),
                    Some(ol.cursor()),
                    SessionCap {
                        sessions: 1,
                        plays: max_plays,
                    },
                    queued_dur_cache,
                )?;
                next.first()
                    .and_then(|s| s.expanded.first_key())
                    .map(cursor_just_before)
            } else {
                Some(cursor_just_before(first))
            }
        }
        None => None,
    };

    Ok((older, newer))
}

#[derive(Clone, Copy)]
struct ValidatedSessionsRequest {
    from: Option<i64>,
    to: Option<i64>,
    when: Option<WhenFilter>,
}

/// Pure request-only validation for `history.sessions`, run before any
/// listener, snapshot, or library read.
fn validate_sessions_request(
    params: &HistorySessionsParams,
) -> Result<ValidatedSessionsRequest, Error> {
    let scope = params.scope.as_ref();
    if params
        .limit
        .is_some_and(|limit| !(1..=MAX_SESSIONS).contains(&limit))
    {
        return Err(Error::Invalid("limit must be between 1 and 50"));
    }
    if params.before.is_some() && params.after.is_some() {
        return Err(Error::Invalid("give before or after, not both"));
    }
    let has_dates = scope.is_some_and(|s| s.from_date.is_some() || s.to_date.is_some());
    if params.around_play_id.is_some()
        && (params.before.is_some() || params.after.is_some() || has_dates)
    {
        return Err(Error::Invalid(
            "aroundPlayId cannot be combined with date bounds or cursors",
        ));
    }
    if has_dates && (params.before.is_some() || params.after.is_some()) {
        return Err(Error::Invalid(
            "date bounds cannot be combined with before or after cursors",
        ));
    }
    let (from, to) = parse_date_range(
        scope.and_then(|s| s.from_date.as_deref()),
        scope.and_then(|s| s.to_date.as_deref()),
    )?;
    let when = parse_when(scope.and_then(|s| s.time_of_week.as_ref()))?;
    if let Some(subject) = scope.and_then(|s| s.subject.as_ref()) {
        validate_subject_shape(subject)?;
    }
    Ok(ValidatedSessionsRequest { from, to, when })
}

/// Pure request-only validation for `history.sessions`.
pub fn validate_history_sessions(params: &HistorySessionsParams) -> Result<(), Error> {
    validate_sessions_request(params).map(|_| ())
}

fn read_sessions(
    connection: &Connection,
    listener: Id,
    params: &HistorySessionsParams,
    session_limit: usize,
    validated: ValidatedSessionsRequest,
    today: Today,
) -> Result<HistorySessionsResult, Error> {
    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;

    let scope = params.scope.as_ref();
    let ValidatedSessionsRequest { from, to, when } = validated;
    let to_cursor = |c: ritornel_contract::PlayCursor| PlayCursor {
        at_ms: c.played_at_ms,
        play_id: c.play_id.into(),
    };
    let before = params.before.map(to_cursor);
    let after = params.after.map(to_cursor);
    let ctx = PlaysCtx {
        connection,
        listener,
        today,
        library_revision,
    };
    let max_plays = MAX_PLAYS as usize;
    let mut queued_dur_cache = HashMap::new();

    let all_subject_ids: HashSet<i64>;
    let when_meta: Vec<SubjectPlay>;
    let when_plays: Vec<PlayKey>;
    let landing_plays: Vec<PlayKey>;

    let source = if let Some(subject) = scope.and_then(|s| s.subject.as_ref()) {
        let unconstrained = FilterBounds {
            from: None,
            to: None,
            when: None,
            min_ms: i64::MIN,
            max_ms: i64::MAX,
            dated_only: false,
        };
        let all_subject =
            load_subject_plays_with_meta(connection, listener, subject, unconstrained)?;
        if all_subject.is_empty() {
            if params.around_play_id.is_some() {
                return Err(Error::NotFound("no such play for this subject"));
            }
            return Ok(HistorySessionsResult {
                sessions: Vec::new(),
                older: None,
                newer: None,
                library_revision,
            });
        }
        all_subject_ids = all_subject.iter().map(|sp| sp.key.id).collect();
        when_meta = all_subject
            .iter()
            .copied()
            .filter(|sp| match when {
                None => true,
                Some(w) => {
                    sp.key.at_ms.is_some_and(|at| at <= today.now_ms)
                        && sp.local_date.is_some()
                        && w.matches(sp.local_dow, sp.local_hour)
                }
            })
            .collect();
        when_plays = when_meta.iter().map(|sp| sp.key).collect();
        if when_plays.is_empty() {
            if params.around_play_id.is_some() {
                return Err(Error::NotFound("no such play for this subject"));
            }
            return Ok(HistorySessionsResult {
                sessions: Vec::new(),
                older: None,
                newer: None,
                library_revision,
            });
        }
        landing_plays = if from.is_some() || to.is_some() {
            when_meta
                .iter()
                .filter(|sp| {
                    sp.key.at_ms.is_some_and(|at| at <= today.now_ms)
                        && sp.local_date.is_some_and(|d| {
                            !from.is_some_and(|f| d < f) && !to.is_some_and(|t| d > t)
                        })
                })
                .map(|sp| sp.key)
                .collect()
        } else {
            when_plays.clone()
        };
        SessionSource::Subject {
            all_subject_ids: &all_subject_ids,
            when_plays: &when_plays,
            landing_plays: &landing_plays,
            when_meta: &when_meta,
        }
    } else {
        let (min_ms, max_ms) = instants_around(from, to, when, today);
        let when_bounds = FilterBounds {
            from: None,
            to: None,
            when,
            min_ms: i64::MIN,
            max_ms: if when.is_some() {
                today.now_ms
            } else {
                i64::MAX
            },
            dated_only: when.is_some(),
        };
        let landing_bounds = FilterBounds {
            from,
            to,
            when,
            min_ms,
            max_ms,
            dated_only: from.is_some() || to.is_some() || when.is_some(),
        };
        SessionSource::All {
            when_bounds,
            landing_bounds,
        }
    };

    let cap = SessionCap {
        sessions: session_limit,
        plays: max_plays,
    };
    let chosen = if let Some(around) = params.around_play_id {
        let not_found = match source {
            SessionSource::Subject { .. } => "no such play for this subject",
            SessionSource::All { .. } => "no such play",
        };
        let target: PlayKey = connection
            .prepare_cached(PLAY_BY_UUID)?
            .query_row((around.as_bytes(), listener), |row| {
                Ok(PlayKey {
                    id: row.get("pe_id")?,
                    at_ms: row.get("at_ms")?,
                    uuid: row.get("uuid")?,
                })
            })
            .optional()?
            .ok_or(Error::NotFound(not_found))?;
        walk_around(
            ctx,
            &source,
            target,
            session_limit,
            max_plays,
            &mut queued_dur_cache,
        )?
    } else if let Some(c) = after {
        walk_direction(
            ctx,
            &source,
            (true, false, None),
            Some(c),
            cap,
            &mut queued_dur_cache,
        )?
    } else if let Some(c) = before {
        walk_direction(
            ctx,
            &source,
            (false, false, None),
            Some(c),
            cap,
            &mut queued_dur_cache,
        )?
    } else {
        let stop_after = if from.is_some() && to.is_some() {
            source
                .next_anchor(ctx, false, true, None)?
                .map(PlayKey::sort_key)
        } else {
            None
        };
        walk_direction(
            ctx,
            &source,
            (from.is_some(), true, stop_after),
            None,
            cap,
            &mut queued_dur_cache,
        )?
    };

    let (older, newer) = if !chosen.is_empty() {
        let older = edge_session_cursor(
            ctx,
            &source,
            false,
            chosen.first(),
            max_plays,
            &mut queued_dur_cache,
        )?;
        let newer = edge_session_cursor(
            ctx,
            &source,
            true,
            chosen.last(),
            max_plays,
            &mut queued_dur_cache,
        )?;
        (older, newer)
    } else if from.is_some() || to.is_some() {
        empty_landing_cursors(ctx, &source, from, to, max_plays, &mut queued_dur_cache)?
    } else {
        (None, None)
    };

    finish_sessions_page(ctx, chosen, source.all_subject_ids(), older, newer)
}

#[derive(Clone, Copy)]
struct ValidatedSessionRequest {
    anchor_play_id: Option<ritornel_contract::PlayId>,
}

/// Pure request-only validation for `history.session`, run before any
/// listener, snapshot, or library read.
fn validate_session_request(
    params: &HistorySessionParams,
) -> Result<ValidatedSessionRequest, Error> {
    if params
        .limit
        .is_some_and(|limit| !(1..=MAX_PLAYS).contains(&limit))
    {
        return Err(Error::Invalid("limit must be between 1 and 500"));
    }
    if params.before_play_id.is_some() && params.after_play_id.is_some() {
        return Err(Error::Invalid("give beforePlayId or afterPlayId, not both"));
    }
    let anchor_play_id = params.after_play_id.or(params.before_play_id);
    match (params.play_id, anchor_play_id) {
        (Some(_), Some(_)) => {
            return Err(Error::Invalid(
                "give playId, beforePlayId, or afterPlayId, not more than one",
            ));
        }
        (None, None) => {
            return Err(Error::Invalid("give playId, beforePlayId, or afterPlayId"));
        }
        _ => {}
    }
    if let Some(until_id) = params.until_play_id {
        let Some(anchor_id) = anchor_play_id else {
            return Err(Error::Invalid(
                "untilPlayId requires beforePlayId or afterPlayId",
            ));
        };
        if until_id == anchor_id {
            return Err(Error::Invalid(if params.after_play_id.is_some() {
                "untilPlayId must lie after afterPlayId"
            } else {
                "untilPlayId must lie before beforePlayId"
            }));
        }
    }
    if let Some(subject) = params.subject.as_ref() {
        validate_subject_shape(subject)?;
    }
    Ok(ValidatedSessionRequest { anchor_play_id })
}

/// Pure request-only validation for `history.session`.
pub fn validate_history_session(params: &HistorySessionParams) -> Result<(), Error> {
    validate_session_request(params).map(|_| ())
}

fn read_session(
    connection: &Connection,
    listener: Id,
    params: &HistorySessionParams,
    limit: usize,
    validated: ValidatedSessionRequest,
    today: Today,
) -> Result<HistorySessionResult, Error> {
    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;
    let anchor_play_id = validated.anchor_play_id;

    let resolved_subject = params
        .subject
        .as_ref()
        .map(|s| resolve_subject(connection, s))
        .transpose()?;
    let mut queued_dur_cache = HashMap::new();

    // Anchor paging (`afterPlayId` / `beforePlayId`, optionally bounded by
    // `untilPlayId`): walks strictly within the anchor's session in the
    // requested direction and reports exact remaining plays up to
    // `MAX_SESSION_WALK`.
    if let Some(anchor_id) = anchor_play_id {
        let is_after = params.after_play_id.is_some();
        let cur_key: PlayKey = connection
            .prepare_cached(PLAY_BY_UUID)?
            .query_row((anchor_id.as_bytes(), listener), |row| {
                Ok(PlayKey {
                    id: row.get("pe_id")?,
                    at_ms: row.get("at_ms")?,
                    uuid: row.get("uuid")?,
                })
            })
            .optional()?
            .ok_or(Error::NotFound("no such play"))?;
        let until_key: Option<PlayKey> = if let Some(until_id) = params.until_play_id {
            let uk: PlayKey = connection
                .prepare_cached(PLAY_BY_UUID)?
                .query_row((until_id.as_bytes(), listener), |row| {
                    Ok(PlayKey {
                        id: row.get("pe_id")?,
                        at_ms: row.get("at_ms")?,
                        uuid: row.get("uuid")?,
                    })
                })
                .optional()?
                .ok_or(Error::NotFound("no such play"))?;
            if cur_key.at_ms.is_none() || uk.at_ms.is_none() {
                return Err(Error::Invalid(
                    "untilPlayId cannot be used with an undated play",
                ));
            }
            if is_after && uk.sort_key() <= cur_key.sort_key() {
                return Err(Error::Invalid("untilPlayId must lie after afterPlayId"));
            }
            if !is_after && uk.sort_key() >= cur_key.sort_key() {
                return Err(Error::Invalid("untilPlayId must lie before beforePlayId"));
            }
            Some(uk)
        } else {
            None
        };
        let Some(cur_at) = cur_key.at_ms else {
            return Ok(HistorySessionResult {
                session_start_play_id: Some(Id::from_bytes(cur_key.uuid)),
                play_count: None,
                matched_count: None,
                started_at_ms: None,
                started_date: None,
                started_utc_offset_minutes: None,
                ended_at_ms: None,
                omitted_before: Some(0),
                omitted_after: Some(0),
                plays: Vec::new(),
                older_play_id: None,
                newer_play_id: None,
                library_revision,
            });
        };
        let cur_row = {
            let mut stmt = connection.prepare_cached(PLAY_SESSION_ROW)?;
            let mut rows = stmt.query([cur_key.id])?;
            let Some(row) = rows.next()? else {
                return Err(Error::NotFound("no such play"));
            };
            row_to_session_play(connection, row, &mut queued_dur_cache)?
        };

        let mut collected: Vec<SessionRow> = Vec::with_capacity(limit);
        let mut edge_sp = cur_row.sp;
        let mut far_edge_row = cur_row;
        let mut remaining_in_dir = 0usize;
        let mut dir_walk_hit = false;
        let mut stopped_at_until = false;
        let sql = if is_after {
            PLAYS_NEXT_SESSION_BATCH
        } else {
            PLAYS_PREV_SESSION_BATCH
        };
        let mut stmt = connection.prepare_cached(sql)?;
        let walk_limit = (limit + MAX_SESSION_WALK + 1) as i64;
        let mut rows = stmt.query((listener, cur_at, cur_key.uuid, walk_limit))?;
        while let Some(row) = rows.next()? {
            let next_row = row_to_session_play(connection, row, &mut queued_dur_cache)?;
            let broke = if is_after {
                starts_session(Some(edge_sp), next_row.sp)
            } else {
                starts_session(Some(next_row.sp), edge_sp)
            };
            if broke {
                break;
            }
            if let Some(u) = until_key {
                let reached = if is_after {
                    next_row.key.id == u.id || next_row.key.sort_key() >= u.sort_key()
                } else {
                    next_row.key.id == u.id || next_row.key.sort_key() <= u.sort_key()
                };
                if reached {
                    stopped_at_until = true;
                    break;
                }
            }
            edge_sp = next_row.sp;
            far_edge_row = next_row;
            if collected.len() < limit {
                collected.push(next_row);
            } else {
                remaining_in_dir += 1;
                if remaining_in_dir > MAX_SESSION_WALK {
                    dir_walk_hit = true;
                    break;
                }
            }
        }
        if !is_after {
            collected.reverse();
        }
        let mut session_cache = HashMap::new();
        if collected.is_empty() {
            let (_, cur_origin) = walk_session_start(
                connection,
                listener,
                cur_row,
                &mut session_cache,
                &mut queued_dur_cache,
            )?;
            let omitted_before = if until_key.is_some() || !is_after {
                Some(0)
            } else {
                cur_origin
                    .start_id
                    .map(|_| cur_origin.dist.saturating_add(1) as u64)
            };
            let omitted_after = if until_key.is_some() || is_after {
                Some(0)
            } else {
                None
            };
            return Ok(HistorySessionResult {
                session_start_play_id: cur_origin.start_id,
                play_count: None,
                matched_count: None,
                started_at_ms: cur_origin.start_at_ms,
                started_date: cur_origin.start_local_date.map(crate::history_pages::date),
                started_utc_offset_minutes: cur_origin.start_utc_offset_minutes,
                ended_at_ms: (is_after && !stopped_at_until)
                    .then(|| cur_row.sp.ended_at_ms())
                    .flatten(),
                omitted_before,
                omitted_after,
                plays: Vec::new(),
                older_play_id: None,
                newer_play_id: None,
                library_revision,
            });
        }
        let keys: Vec<PlayKey> = collected.iter().map(|r| r.key).collect();
        let page_ids: Vec<i64> = keys.iter().map(|k| k.id).collect();
        let matched_set = resolved_subject
            .as_ref()
            .map(|res| match_subject_on_plays(connection, res, &page_ids))
            .transpose()?;
        let first_row = collected
            .first()
            .copied()
            .ok_or(Error::NotFound("no such play"))?;
        let last_row = collected
            .last()
            .copied()
            .ok_or(Error::NotFound("no such play"))?;
        let (first_is_start, first_origin) = if !is_after && !stopped_at_until {
            if !dir_walk_hit {
                (
                    remaining_in_dir == 0,
                    SessionOrigin {
                        start_id: Some(Id::from_bytes(far_edge_row.key.uuid)),
                        start_at_ms: far_edge_row.sp.started_at_ms,
                        start_local_date: far_edge_row.local_date,
                        start_utc_offset_minutes: far_edge_row.utc_offset_minutes,
                        dist: remaining_in_dir,
                    },
                )
            } else {
                (
                    false,
                    SessionOrigin {
                        start_id: None,
                        start_at_ms: None,
                        start_local_date: None,
                        start_utc_offset_minutes: None,
                        dist: MAX_SESSION_WALK + 1,
                    },
                )
            }
        } else {
            walk_session_start(
                connection,
                listener,
                first_row,
                &mut session_cache,
                &mut queued_dur_cache,
            )?
        };
        let rows: Vec<PlayRow> = hydrate_plays(connection, &page_ids)?
            .into_iter()
            .map(|(r, _)| r)
            .collect();
        let marks = compute_first_marks(connection, listener, &keys, &rows, today)?;
        let plays: Vec<HistorySessionPlayEntry> = rows
            .into_iter()
            .enumerate()
            .zip(keys.iter())
            .zip(marks)
            .map(
                |(((idx, play), key), (first_song_play, first_artist_play))| {
                    let d = first_origin.dist.saturating_add(idx);
                    let within = d <= MAX_SESSION_WALK;
                    let start_id = first_origin.start_id.filter(|_| within);
                    HistorySessionPlayEntry {
                        play: HistoryPlayEntry {
                            play,
                            session_start: idx == 0 && first_is_start,
                            session_start_play_id: start_id,
                            first_song_play,
                            first_artist_play,
                        },
                        position: start_id.map(|_| d as u64),
                        omitted_before: None,
                        matched: matched_set.as_ref().map(|s| s.contains(&key.id)),
                    }
                },
            )
            .collect();
        let has_more_in_dir = remaining_in_dir > 0;
        let (omitted_before, omitted_after, older_play_id, newer_play_id, ended_at_ms) = if is_after
        {
            let ob = if until_key.is_some() {
                Some(0)
            } else {
                first_origin.start_id.map(|_| first_origin.dist as u64)
            };
            let oa = (!dir_walk_hit).then_some(remaining_in_dir as u64);
            let older = until_key
                .is_none()
                .then(|| Id::from_bytes(first_row.key.uuid));
            let newer = has_more_in_dir.then(|| Id::from_bytes(last_row.key.uuid));
            let ended = (!dir_walk_hit && !stopped_at_until)
                .then(|| far_edge_row.sp.ended_at_ms())
                .flatten();
            (ob, oa, older, newer, ended)
        } else {
            let ob = (!dir_walk_hit).then_some(remaining_in_dir as u64);
            let oa = until_key.is_some().then_some(0);
            let older = has_more_in_dir.then(|| Id::from_bytes(first_row.key.uuid));
            let newer = until_key
                .is_none()
                .then(|| Id::from_bytes(last_row.key.uuid));
            (ob, oa, older, newer, None)
        };
        return Ok(HistorySessionResult {
            session_start_play_id: first_origin.start_id,
            play_count: None,
            matched_count: None,
            started_at_ms: first_origin.start_at_ms,
            started_date: first_origin
                .start_local_date
                .map(crate::history_pages::date),
            started_utc_offset_minutes: first_origin.start_utc_offset_minutes,
            ended_at_ms,
            omitted_before,
            omitted_after,
            plays,
            older_play_id,
            newer_play_id,
            library_revision,
        });
    }

    // Initial open (`playId` only): expand around `anchor` up to
    // `MAX_SESSION_WALK` in each direction. Start at the session start when
    // within reach; otherwise centre the page on `anchor` with `olderPlayId`
    // and/or `newerPlayId`.
    let play_id = params
        .play_id
        .ok_or(Error::Invalid("give playId, beforePlayId, or afterPlayId"))?;
    let anchor: PlayKey = connection
        .prepare_cached(PLAY_BY_UUID)?
        .query_row((play_id.as_bytes(), listener), |row| {
            Ok(PlayKey {
                id: row.get("pe_id")?,
                at_ms: row.get("at_ms")?,
                uuid: row.get("uuid")?,
            })
        })
        .optional()?
        .ok_or(Error::NotFound("no such play"))?;

    if anchor.at_ms.is_none() {
        let matched_set = resolved_subject
            .as_ref()
            .map(|res| match_subject_on_plays(connection, res, &[anchor.id]))
            .transpose()?;
        let rows: Vec<PlayRow> = hydrate_plays(connection, &[anchor.id])?
            .into_iter()
            .map(|(r, _)| r)
            .collect();
        let marks = compute_first_marks(connection, listener, &[anchor], &rows, today)?;
        let plays = rows
            .into_iter()
            .zip(marks)
            .map(
                |(play, (first_song_play, first_artist_play))| HistorySessionPlayEntry {
                    play: HistoryPlayEntry {
                        play,
                        session_start: true,
                        session_start_play_id: Some(Id::from_bytes(anchor.uuid)),
                        first_song_play,
                        first_artist_play,
                    },
                    position: Some(0),
                    omitted_before: None,
                    matched: matched_set.as_ref().map(|s| s.contains(&anchor.id)),
                },
            )
            .collect();
        return Ok(HistorySessionResult {
            session_start_play_id: Some(Id::from_bytes(anchor.uuid)),
            play_count: Some(1),
            matched_count: matched_set.as_ref().map(|s| s.len() as u64),
            started_at_ms: None,
            started_date: None,
            started_utc_offset_minutes: None,
            ended_at_ms: None,
            omitted_before: Some(0),
            omitted_after: Some(0),
            plays,
            older_play_id: None,
            newer_play_id: None,
            library_revision,
        });
    }

    let expanded = expand_session(connection, listener, anchor, &mut queued_dur_cache)?;
    let complete = !expanded.walk_hit_before && !expanded.walk_hit_after;
    let (win_start, win_end) = if !expanded.walk_hit_before {
        (0, limit.min(expanded.plays.len()))
    } else {
        let anchor_idx = expanded
            .plays
            .iter()
            .position(|k| k.id == anchor.id)
            .unwrap_or(0);
        let (take_before, take_after) = around_split(
            anchor_idx,
            expanded.plays.len().saturating_sub(1 + anchor_idx),
            limit,
        );
        (anchor_idx - take_before, anchor_idx + 1 + take_after)
    };
    let slice_keys = expanded.plays.get(win_start..win_end).unwrap_or_default();
    let slice_ids: Vec<i64> = slice_keys.iter().map(|k| k.id).collect();
    let (matched_set, matched_count) = match resolved_subject.as_ref() {
        Some(res) if complete => {
            let all_ids: Vec<i64> = expanded.plays.iter().map(|k| k.id).collect();
            let set = match_subject_on_plays(connection, res, &all_ids)?;
            let count = set.len() as u64;
            (Some(set), Some(count))
        }
        Some(res) => {
            let set = match_subject_on_plays(connection, res, &slice_ids)?;
            (Some(set), None)
        }
        None => (None, None),
    };
    let rows: Vec<PlayRow> = hydrate_plays(connection, &slice_ids)?
        .into_iter()
        .map(|(r, _)| r)
        .collect();
    let marks = compute_first_marks(connection, listener, slice_keys, &rows, today)?;
    let start_id = expanded.start_play_id();
    let mut session_cache = HashMap::new();
    let mut row_meta = Vec::with_capacity(slice_keys.len());
    let mut first_walked_origin: Option<SessionOrigin> = None;
    for (idx, &k) in slice_keys.iter().enumerate() {
        let abs_idx = win_start + idx;
        if !expanded.walk_hit_before {
            let within = abs_idx <= MAX_SESSION_WALK;
            row_meta.push((
                abs_idx == 0,
                within.then_some(start_id),
                within.then_some(abs_idx as u64),
            ));
        } else if let Some(&sp) = expanded.sessions.get(abs_idx) {
            let (is_s, origin) = walk_session_start(
                connection,
                listener,
                SessionRow {
                    key: k,
                    sp,
                    local_date: rows.get(idx).and_then(|r| r.local_date),
                    utc_offset_minutes: rows
                        .get(idx)
                        .and_then(|r| r.offset_minutes)
                        .and_then(|m| i32::try_from(m).ok()),
                },
                &mut session_cache,
                &mut queued_dur_cache,
            )?;
            if idx == 0 {
                first_walked_origin = Some(origin);
            }
            row_meta.push((
                is_s,
                origin.start_id,
                origin.start_id.map(|_| origin.dist as u64),
            ));
        }
    }
    let plays: Vec<HistorySessionPlayEntry> = rows
        .into_iter()
        .zip(slice_keys.iter())
        .zip(row_meta)
        .zip(marks)
        .map(
            |(
                ((play, key), (session_start, session_start_play_id, position)),
                (first_song_play, first_artist_play),
            )| HistorySessionPlayEntry {
                play: HistoryPlayEntry {
                    play,
                    session_start,
                    session_start_play_id,
                    first_song_play,
                    first_artist_play,
                },
                position,
                omitted_before: None,
                matched: matched_set.as_ref().map(|s| s.contains(&key.id)),
            },
        )
        .collect();
    let older_play_id = (win_start > 0 || expanded.walk_hit_before)
        .then(|| slice_keys.first().map(|k| Id::from_bytes(k.uuid)))
        .flatten();
    let newer_play_id = (win_end < expanded.plays.len() || expanded.walk_hit_after)
        .then(|| slice_keys.last().map(|k| Id::from_bytes(k.uuid)))
        .flatten();
    let (header_start_id, header_started_at_ms, header_started_date, header_started_offset) =
        if !expanded.walk_hit_before {
            (
                Some(start_id),
                expanded.sessions.first().and_then(|s| s.started_at_ms),
                expanded.start_local_date.map(crate::history_pages::date),
                expanded.start_utc_offset_minutes,
            )
        } else {
            (
                first_walked_origin.and_then(|o| o.start_id),
                first_walked_origin.and_then(|o| o.start_at_ms),
                first_walked_origin
                    .and_then(|o| o.start_local_date)
                    .map(crate::history_pages::date),
                first_walked_origin.and_then(|o| o.start_utc_offset_minutes),
            )
        };
    let omitted_before = if !expanded.walk_hit_before {
        Some(win_start as u64)
    } else {
        first_walked_origin.and_then(|o| o.start_id.map(|_| o.dist as u64))
    };
    let omitted_after =
        (!expanded.walk_hit_after).then_some((expanded.plays.len() - win_end) as u64);

    Ok(HistorySessionResult {
        session_start_play_id: header_start_id,
        play_count: complete.then_some(expanded.plays.len() as u64),
        matched_count,
        started_at_ms: header_started_at_ms,
        started_date: header_started_date,
        started_utc_offset_minutes: header_started_offset,
        ended_at_ms: (!expanded.walk_hit_after)
            .then(|| expanded.sessions.last().and_then(|s| s.ended_at_ms()))
            .flatten(),
        omitted_before,
        omitted_after,
        plays,
        older_play_id,
        newer_play_id,
        library_revision,
    })
}

#[derive(Clone, Copy)]
struct ValidatedPlaysRequest {
    from: Option<i64>,
    to: Option<i64>,
    when: Option<WhenFilter>,
}

/// Pure request-only validation for `history.plays`, run before any listener,
/// snapshot, or library read.
fn validate_plays_request(params: &HistoryPlaysParams) -> Result<ValidatedPlaysRequest, Error> {
    let scope = params.scope.as_ref();
    if params
        .limit
        .is_some_and(|limit| !(1..=MAX_PLAYS).contains(&limit))
    {
        return Err(Error::Invalid("limit must be between 1 and 500"));
    }
    let has_dates = scope.is_some_and(|s| s.from_date.is_some() || s.to_date.is_some());
    if params.before.is_some() && params.after.is_some() {
        return Err(Error::Invalid("give before or after, not both"));
    }
    if params.around_play_id.is_some()
        && (params.before.is_some() || params.after.is_some() || has_dates)
    {
        return Err(Error::Invalid(
            "aroundPlayId cannot be combined with date bounds or cursors",
        ));
    }
    let (from, to) = parse_date_range(
        scope.and_then(|s| s.from_date.as_deref()),
        scope.and_then(|s| s.to_date.as_deref()),
    )?;
    let when = parse_when(scope.and_then(|s| s.time_of_week.as_ref()))?;
    if let Some(subject) = scope.and_then(|s| s.subject.as_ref()) {
        validate_subject_shape(subject)?;
    }
    Ok(ValidatedPlaysRequest { from, to, when })
}

/// Pure request-only validation for `history.plays`.
pub fn validate_history_plays(params: &HistoryPlaysParams) -> Result<(), Error> {
    validate_plays_request(params).map(|_| ())
}

fn read_plays(
    connection: &Connection,
    listener: Id,
    params: &HistoryPlaysParams,
    limit: usize,
    validated: ValidatedPlaysRequest,
    today: Today,
) -> Result<HistoryPlaysPage, Error> {
    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;

    let scope = params.scope.as_ref();
    let ValidatedPlaysRequest { from, to, when } = validated;
    let dated_only = from.is_some() || to.is_some() || when.is_some();
    let (min_ms, max_ms) = instants_around(from, to, when, today);
    let bounds = FilterBounds {
        from,
        to,
        when,
        min_ms,
        max_ms,
        dated_only,
    };
    let to_cursor = |c: ritornel_contract::PlayCursor| PlayCursor {
        at_ms: c.played_at_ms,
        play_id: c.play_id.into(),
    };
    let before = params.before.map(to_cursor);
    let after = params.after.map(to_cursor);

    if let Some(subject) = scope.and_then(|s| s.subject.as_ref()) {
        let all = load_subject_plays(connection, listener, subject, bounds)?;
        let cursor_key = |c: PlayCursor| (c.at_ms.is_some(), c.at_ms, *c.play_id.as_bytes());
        let (start, end) = if let Some(around) = params.around_play_id {
            let uuid = *Id::from(around).as_bytes();
            let pos = all
                .iter()
                .position(|k| k.uuid == uuid)
                .ok_or(Error::NotFound("no such play for this subject"))?;
            let (take_before, take_after) = around_split(pos, all.len() - 1 - pos, limit);
            (pos - take_before, pos + 1 + take_after)
        } else if let Some(cursor) = before {
            let end = all.partition_point(|k| k.sort_key() < cursor_key(cursor));
            (end.saturating_sub(limit), end)
        } else if let Some(cursor) = after {
            let start = all.partition_point(|k| k.sort_key() <= cursor_key(cursor));
            (start, (start + limit).min(all.len()))
        } else if from.is_some() {
            (0, limit.min(all.len()))
        } else {
            (all.len().saturating_sub(limit), all.len())
        };
        let keys = all.get(start..end).unwrap_or_default();
        return finish_page(
            connection,
            listener,
            keys,
            PageMeta {
                per_row_prev: true,
                has_older: start > 0,
                has_newer: end < all.len(),
                today,
                library_revision,
            },
        );
    }

    if let Some(around) = params.around_play_id {
        let (target, _) = connection
            .prepare_cached(PLAY_BY_UUID)?
            .query_row((around.as_bytes(), listener), |row| {
                let key = PlayKey {
                    id: row.get("pe_id")?,
                    at_ms: row.get("at_ms")?,
                    uuid: row.get("uuid")?,
                };
                let in_scope = match key.at_ms {
                    Some(at) => bounds.matches_dated(at, row)?,
                    None => !bounds.dated_only,
                };
                Ok((key, in_scope))
            })
            .optional()?
            .filter(|&(_, in_scope)| in_scope)
            .ok_or(Error::NotFound("no such play in scope"))?;
        let mut older = collect_timeline(
            connection,
            listener,
            false,
            Some(target.cursor()),
            bounds,
            limit,
        )?;
        let mut newer = collect_timeline(
            connection,
            listener,
            true,
            Some(target.cursor()),
            bounds,
            limit,
        )?;
        let (take_before, take_after) = around_split(older.len(), newer.len(), limit);
        let has_older = older.len() > take_before;
        let has_newer = newer.len() > take_after;
        older.truncate(take_before);
        older.reverse();
        newer.truncate(take_after);
        let mut keys = Vec::with_capacity(older.len() + 1 + newer.len());
        keys.extend(older);
        keys.push(target);
        keys.extend(newer);
        return finish_page(
            connection,
            listener,
            &keys,
            PageMeta {
                per_row_prev: bounds.dated_only,
                has_older,
                has_newer,
                today,
                library_revision,
            },
        );
    }

    let walk_asc = after.is_some() || (before.is_none() && from.is_some());
    let mut fetched = collect_timeline(
        connection,
        listener,
        walk_asc,
        if walk_asc { after } else { before },
        bounds,
        limit + 1,
    )?;
    let has_more_in_dir = fetched.len() > limit;
    if has_more_in_dir {
        fetched.pop();
    }
    if !walk_asc {
        fetched.reverse();
    }
    let opposite_edge = if walk_asc {
        fetched.first()
    } else {
        fetched.last()
    }
    .copied();
    let has_opposite = match opposite_edge {
        Some(edge) => !collect_timeline(
            connection,
            listener,
            !walk_asc,
            Some(edge.cursor()),
            bounds,
            1,
        )?
        .is_empty(),
        None => false,
    };
    let (keys, has_older, has_newer) = if walk_asc {
        (fetched, has_opposite, has_more_in_dir)
    } else {
        (fetched, has_more_in_dir, has_opposite)
    };
    finish_page(
        connection,
        listener,
        &keys,
        PageMeta {
            per_row_prev: bounds.dated_only,
            has_older,
            has_newer,
            today,
            library_revision,
        },
    )
}

/// The places of a page's `len` rows in the order the page took them: round
/// `center`, or else from its first row on, or from its last back.
fn taken(len: usize, center: Option<usize>, older_first: bool, forward: bool) -> Vec<usize> {
    match center {
        Some(center) => outward(len, center, older_first),
        None if forward => (0..len).collect(),
        None => (0..len).rev().collect(),
    }
}

impl crate::History<'_> {
    /// `history.plays`: chronological play log over a date range, around a
    /// play, or scoped to a subject, with bidirectional cursors and session
    /// boundaries.
    pub fn history_plays(
        &self,
        listener: Id,
        params: HistoryPlaysParams,
        today: Today,
    ) -> Result<HistoryPlaysPage, Error> {
        let validated = validate_plays_request(&params)?;
        let limit = params.limit.unwrap_or(DEFAULT_PLAYS);
        let around = params.around_play_id.map(Id::from);
        let forward =
            params.after.is_some() || (params.before.is_none() && validated.from.is_some());
        self.read_snapshot(move |connection| {
            page_that_fits(
                limit as usize,
                |limit| read_plays(connection, listener, &params, limit, validated, today),
                |page| HistoryPlays::from(page.clone()),
                |page| {
                    let center = around.and_then(|id| {
                        page.plays.iter().position(|entry| entry.play.play_id == id)
                    });
                    taken(page.plays.len(), center, false, forward)
                },
            )
        })
    }

    /// `history.sessions`: listening sessions containing a subject, each with
    /// its header, nested match windows with neighbours, exact gap counts, and
    /// bidirectional all-dates cursors.
    pub fn history_sessions(
        &self,
        listener: Id,
        params: HistorySessionsParams,
        today: Today,
    ) -> Result<HistorySessionsResult, Error> {
        let validated = validate_sessions_request(&params)?;
        let limit = params.limit.unwrap_or(DEFAULT_SESSIONS);
        let around = params.around_play_id.map(Id::from);
        let forward =
            params.after.is_some() || (params.before.is_none() && validated.from.is_some());
        self.read_snapshot(move |connection| {
            page_that_fits(
                limit as usize,
                |limit| read_sessions(connection, listener, &params, limit, validated, today),
                |page| HistorySessions::from(page.clone()),
                |page| {
                    let center = around.and_then(|id| {
                        page.sessions
                            .iter()
                            .position(|s| s.plays.iter().any(|entry| entry.play.play.play_id == id))
                    });
                    taken(page.sessions.len(), center, true, forward)
                },
            )
        })
    }

    /// `history.session`: open one listening session in full from any play
    /// inside it and page through it to either end.
    pub fn history_session(
        &self,
        listener: Id,
        params: HistorySessionParams,
        today: Today,
    ) -> Result<HistorySessionResult, Error> {
        let validated = validate_session_request(&params)?;
        let limit = params.limit.unwrap_or(MAX_PLAYS);
        let opened = params.play_id.map(Id::from);
        let forward = params.before_play_id.is_none();
        self.read_snapshot(move |connection| {
            page_that_fits(
                limit as usize,
                |limit| read_session(connection, listener, &params, limit, validated, today),
                |page| HistorySessionPage::from(page.clone()),
                |page| {
                    // A session opened from its start is read on from there,
                    // and one whose start is too far from the play opened.
                    let center = opened
                        .filter(|_| page.omitted_before != Some(0))
                        .and_then(|id| {
                            page.plays
                                .iter()
                                .position(|entry| entry.play.play.play_id == id)
                        });
                    taken(page.plays.len(), center, false, forward)
                },
            )
        })
    }
}

#[cfg(test)]
mod tests;
