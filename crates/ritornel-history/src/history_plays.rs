//! `history.plays`: chronological play log over a date range, around a play,
//! or scoped to an artist, album, or song, with bidirectional cursors and
//! 30-minute end-to-start session boundaries.

use std::collections::{BTreeSet, HashMap, HashSet};

use ritornel_contract::{HistoryPlaysParams, HistorySubject};
use ritornel_domain::history::{SessionPlay, WhenFilter, start_of_day_ms, starts_session};
use ritornel_store::HistorySnapshotToken;
use rusqlite::{Connection, OptionalExtension};

use crate::history_heard::{
    ResolvedSubject, UnboundSongResolver, parse_date_range, parse_when, resolve_subject, revision,
};
use crate::history_store::{PlayCursor, PlayRow, hydrate_plays};
use crate::{Error, Id, Today};

const DEFAULT_PLAYS: u32 = 50;
const MAX_PLAYS: u32 = 500;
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
    pe.public_uuid AS uuid FROM play_event pe WHERE pe.public_uuid = ?1 AND pe.listener_id = ?2";

pub(crate) const PLAYS_DATED_DESC: &str = plays_dated_sql!("pe.event_at_ms <= ?2", "DESC");
pub(crate) const PLAYS_DATED_BEFORE: &str =
    plays_dated_sql!("(pe.event_at_ms, pe.public_uuid) < (?2, ?3)", "DESC");
pub(crate) const PLAYS_DATED_ASC: &str = plays_dated_sql!("pe.event_at_ms >= ?2", "ASC");
pub(crate) const PLAYS_DATED_AFTER: &str =
    plays_dated_sql!("(pe.event_at_ms, pe.public_uuid) > (?2, ?3)", "ASC");

pub(crate) const PLAYS_UNDATED_DESC: &str = plays_undated_sql!("", "DESC");
pub(crate) const PLAYS_UNDATED_BEFORE: &str =
    plays_undated_sql!(" AND pe.public_uuid < ?2", "DESC");
pub(crate) const PLAYS_UNDATED_ASC: &str = plays_undated_sql!("", "ASC");
pub(crate) const PLAYS_UNDATED_AFTER: &str = plays_undated_sql!(" AND pe.public_uuid > ?2", "ASC");

/// Immediately preceding dated play ID before `(?2, ?3)` for session grouping.
pub(crate) const PLAYS_PREV_SESSION: &str = concat!(
    "SELECT pe.id AS pe_id FROM play_event pe ",
    "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NOT NULL ",
    "AND (pe.event_at_ms, pe.public_uuid) < (?2, ?3) ",
    "ORDER BY pe.event_at_ms DESC, pe.public_uuid DESC LIMIT 1"
);

pub(crate) const SUBJECT_ARTIST_PLAYS: &str = subject_plays_sql!(
    ", pe.recording_id AS recording_id",
    "FROM play_event_artist pa INDEXED BY play_event_artist_heard \
     CROSS JOIN play_event pe ON pe.id = pa.play_event_id \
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

/// Result of [`crate::History::history_plays`].
#[derive(Debug)]
pub struct HistoryPlaysPage {
    /// Plays in chronological order (oldest first), paired with `session_start`.
    pub plays: Vec<(PlayRow, bool)>,
    /// Cursor to pass as `before` to fetch older plays, when more exist.
    pub older: Option<PlayCursor>,
    /// Cursor to pass as `after` to fetch newer plays, when more exist.
    pub newer: Option<PlayCursor>,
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

fn prev_play_id_for_key(
    connection: &Connection,
    listener: i64,
    key: PlayKey,
) -> Result<Option<i64>, Error> {
    let Some(at_ms) = key.at_ms else {
        return Ok(None);
    };
    Ok(connection
        .prepare_cached(PLAYS_PREV_SESSION)?
        .query_row((listener, at_ms, key.uuid), |row| row.get("pe_id"))
        .optional()?)
}

fn drain_subject_ids(
    connection: &Connection,
    sql: &str,
    listener: i64,
    ids: &[i64],
    bounds: FilterBounds,
    seen: &mut HashSet<i64>,
    out: &mut Vec<PlayKey>,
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
    per_row_prev: bool,
    has_older: bool,
    has_newer: bool,
    library_revision: u64,
) -> Result<HistoryPlaysPage, Error> {
    if keys.is_empty() {
        return Ok(HistoryPlaysPage {
            plays: Vec::new(),
            older: None,
            newer: None,
            library_revision,
        });
    }
    let mut prev_ids = Vec::with_capacity(keys.len());
    if per_row_prev {
        for &key in keys {
            prev_ids.push(prev_play_id_for_key(connection, listener, key)?);
        }
    } else if let Some(&first) = keys.first() {
        prev_ids.push(prev_play_id_for_key(connection, listener, first)?);
        for window in keys.windows(2) {
            prev_ids.push(window.first().map(|k| k.id));
        }
    }

    let mut seen_ids = HashSet::with_capacity(keys.len() * 2);
    let mut ids = Vec::with_capacity(keys.len() * 2);
    for id in keys
        .iter()
        .map(|k| k.id)
        .chain(prev_ids.iter().copied().flatten())
    {
        if seen_ids.insert(id) {
            ids.push(id);
        }
    }

    let hydrated = hydrate_plays(connection, &ids)?;
    let mut rows_by_id: HashMap<i64, (PlayRow, Option<i64>)> = HashMap::with_capacity(ids.len());
    let mut sessions: HashMap<i64, SessionPlay> = HashMap::with_capacity(ids.len());
    for (id, (row, duration_ms)) in ids.into_iter().zip(hydrated) {
        sessions.insert(
            id,
            SessionPlay {
                started_at_ms: row.at_ms,
                played_ms: row.played_ms,
                duration_ms,
            },
        );
        rows_by_id.insert(id, (row, duration_ms));
    }

    let mut plays = Vec::with_capacity(keys.len());
    for (key, prev_id) in keys.iter().zip(prev_ids) {
        let Some((row, duration_ms)) = rows_by_id.remove(&key.id) else {
            continue;
        };
        let prev = prev_id.and_then(|id| sessions.get(&id).copied());
        let current = SessionPlay {
            started_at_ms: row.at_ms,
            played_ms: row.played_ms,
            duration_ms,
        };
        let is_start = starts_session(prev, current);
        plays.push((row, is_start));
    }
    Ok(HistoryPlaysPage {
        plays,
        older: keys.first().filter(|_| has_older).map(|k| k.cursor()),
        newer: keys.last().filter(|_| has_newer).map(|k| k.cursor()),
        library_revision,
    })
}

fn push_subject_row(
    seen: &mut HashSet<i64>,
    rows_out: &mut Vec<PlayKey>,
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
    rows_out.push(PlayKey {
        id,
        at_ms,
        uuid: row.get("uuid")?,
    });
    Ok(())
}

fn load_subject_plays(
    connection: &Connection,
    listener: i64,
    subject: &HistorySubject,
    bounds: FilterBounds,
) -> Result<Vec<PlayKey>, Error> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    match resolve_subject(connection, subject)? {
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
            for sql in [
                SUBJECT_RECORDING_COUNTED,
                SUBJECT_RECORDING_UNCOUNTED_PLACEMENT,
            ] {
                let mut stmt = connection.prepare_cached(sql)?;
                let mut rows = stmt.query((listener, cid))?;
                while let Some(row) = rows.next()? {
                    push_subject_row(&mut seen, &mut out, bounds, row)?;
                }
            }
            let artist_rows: BTreeSet<i64> = connection
                .prepare_cached(
                    "SELECT h.id AS hid
                     FROM recording r
                     JOIN artist_credit_name acn
                       ON acn.artist_credit_id = r.display_artist_credit_id
                     LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
                     JOIN heard_artist h
                       ON h.artist_id = coalesce(sa.successor_id, acn.artist_id)
                     WHERE r.id = ?1",
                )?
                .query_map([cid], |row| row.get("hid"))?
                .collect::<Result<_, _>>()?;
            let mut stmt = connection.prepare_cached(SUBJECT_RECORDING_UNCOUNTED_ARTIST)?;
            for ha_id in artist_rows {
                let mut rows = stmt.query((listener, cid, ha_id))?;
                while let Some(row) = rows.next()? {
                    push_subject_row(&mut seen, &mut out, bounds, row)?;
                }
            }
        }
        ResolvedSubject::UnboundSong { artists, title_key } => {
            let mut stmt = connection.prepare_cached(SUBJECT_ARTIST_PLAYS)?;
            let mut unbound = UnboundSongResolver::default();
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
                    if unbound.matches_subject(connection, pe_id, &artists, &title_key)? {
                        push_subject_row(&mut seen, &mut out, bounds, row)?;
                    }
                }
            }
        }
    }
    out.sort_unstable_by_key(|k| k.sort_key());
    Ok(out)
}

fn read_plays(
    connection: &Connection,
    listener: Id,
    params: &HistoryPlaysParams,
    today: Today,
) -> Result<HistoryPlaysPage, Error> {
    let _whole = HistorySnapshotToken::take(connection)?;
    let library_revision = revision(connection)?;
    let listener = crate::history_pages::listener_key(connection, listener)?;

    let scope = params.scope.as_ref();
    if params.before.is_some() && params.after.is_some() {
        return Err(Error::Invalid("give before or after, not both"));
    }
    if params.around_play_id.is_some()
        && (params.before.is_some()
            || params.after.is_some()
            || scope
                .is_some_and(|s| s.from_date.is_some() || s.to_date.is_some() || s.when.is_some()))
    {
        return Err(Error::Invalid(
            "aroundPlayId cannot be combined with date bounds, when, or cursors",
        ));
    }

    let (from, to) = parse_date_range(
        scope.and_then(|s| s.from_date.as_deref()),
        scope.and_then(|s| s.to_date.as_deref()),
    )?;
    let when = parse_when(scope.and_then(|s| s.when.as_ref()))?;
    let dated_only = from.is_some() || to.is_some() || when.is_some();
    let utc_start =
        |d| start_of_day_ms(d, "UTC").ok_or(Error::Invalid("that calendar date does not exist"));
    let min_ms = match from {
        Some(d) => utc_start(d)?.saturating_sub(ZONE_MARGIN_MS),
        None => i64::MIN,
    };
    let max_ms = match to {
        Some(d) => utc_start(d)?
            .saturating_add(DAY_MS)
            .saturating_add(ZONE_MARGIN_MS)
            .min(today.now_ms),
        None if dated_only => today.now_ms,
        None => i64::MAX,
    };
    let bounds = FilterBounds {
        from,
        to,
        when,
        min_ms,
        max_ms,
        dated_only,
    };
    let limit = params.limit.unwrap_or(DEFAULT_PLAYS).clamp(1, MAX_PLAYS) as usize;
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
            true,
            start > 0,
            end < all.len(),
            library_revision,
        );
    }

    if let Some(around) = params.around_play_id {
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
            .ok_or(Error::NotFound("no such play"))?;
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
            false,
            has_older,
            has_newer,
            library_revision,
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
        bounds.dated_only,
        has_older,
        has_newer,
        library_revision,
    )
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
        self.read_snapshot(move |connection| read_plays(connection, listener, &params, today))
    }
}
