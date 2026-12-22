//! `history.neighbors`: nearest counted, non-excluded songs played after
//! (`next`) or before (`previous`) a target song within the same listening
//! session, in scope, passing over uncounted and excluded plays and omitting
//! self-transitions without looking further.

use std::collections::HashMap;

use ritornel_contract::{
    DEFAULT_HEARD, HeardOrder, HistoryNeighborsParams, HistorySubject, MAX_SONGS,
    NeighborDirection, NeighborOrder, NeighborSong, NeighborSongs, TrackId,
};
use ritornel_domain::history::{PlayDisposition, SessionPlay, WhenFilter, starts_session};
use ritornel_store::HistorySnapshotToken;
use rusqlite::Connection;

use crate::answer::shorten;
use crate::history_heard::{
    BoundSongAcc, CountedFilter, FastHashSet, PLAY_ARTISTS_LOOKUP, ResolvedSubject, SongInterner,
    UnboundSongAcc, apply_song_lifetime_stats, follow_successor, for_each_grouped_play,
    hydrate_song_window, load_entity_successors, load_live_recording_ids, load_song_lifetime_stats,
    obs_title, parse_date_range, parse_when, recording_family, resolve_subject, revision,
    scrobble_subject_title, scrobble_subject_title_key, select_song_candidates,
    validate_subject_shape,
};
use crate::history_plays::queued_capture_duration;
use crate::{Error, Id, Today};

/// Anchor plays for a bound target song, seeking `play_event_counted` across
/// the canonical recording and its `entity_successor` predecessors.
pub(crate) const NEIGHBOR_ANCHORS_BOUND: &str = concat!(
    "SELECT pe.id AS pe_id, pe.public_uuid AS uuid, pe.event_at_ms AS at_ms, ",
    "pe.local_date_ymd AS local_date, pe.local_dow AS local_dow, ",
    "pe.local_hour AS local_hour, pe.played_ms AS played_ms, ",
    "coalesce(pe.track_duration_ms, shown.display_duration_ms) AS duration_ms, ",
    "po.kind AS obs_kind, po.record AS obs_record ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "LEFT JOIN history_observation po ON po.id = (",
    "  SELECT peo.observation_id FROM play_event_observation peo ",
    "  WHERE peo.play_event_id = pe.id AND peo.role = 'primary') ",
    "LEFT JOIN device_object held ON held.id = po.device_object_id ",
    "LEFT JOIN track shown ON shown.id = coalesce(",
    "  pe.track_id, CASE WHEN pe.recording_id IS NULL THEN held.track_id END) ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.recording_id IN (SELECT value FROM json_each(?2)) ",
    "AND pe.event_at_ms IS NOT NULL"
);

/// Anchor plays for an unbound target song, seeking `play_event_artist_listed`
/// and joining `source_item` to avoid per-play observation decoding on
/// scrobble subjects.
pub(crate) const NEIGHBOR_ANCHORS_UNBOUND: &str = concat!(
    "SELECT pe.id AS pe_id, pe.public_uuid AS uuid, pe.event_at_ms AS at_ms, ",
    "pe.local_date_ymd AS local_date, pe.local_dow AS local_dow, ",
    "pe.local_hour AS local_hour, pe.played_ms AS played_ms, ",
    "coalesce(pe.track_duration_ms, shown.display_duration_ms) AS duration_ms, ",
    "si.item_kind AS item_kind, si.provider_key AS pkey, ",
    "po.kind AS obs_kind, po.record AS obs_record, ",
    "pa2.id AS pa_id, pa2.heard_artist_id AS heard_artist_id ",
    "FROM play_event_artist pa INDEXED BY play_event_artist_listed ",
    "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
    "LEFT JOIN source_item si ON si.id = pe.source_item_id ",
    "LEFT JOIN history_observation po ON po.id = (",
    "  SELECT peo.observation_id FROM play_event_observation peo ",
    "  WHERE peo.play_event_id = pe.id AND peo.role = 'primary') ",
    "LEFT JOIN device_object held ON held.id = po.device_object_id ",
    "LEFT JOIN track shown ON shown.id = coalesce(",
    "  pe.track_id, CASE WHEN pe.recording_id IS NULL THEN held.track_id END) ",
    "LEFT JOIN play_event_artist pa2 ON pa2.play_event_id = pe.id ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 ",
    "AND pa.heard_artist_id IN (SELECT value FROM json_each(?2)) ",
    "AND pe.recording_id IS NULL AND pe.event_at_ms IS NOT NULL"
);

macro_rules! neighbor_adjacent_sql {
    ($cmp:literal, $dir:literal) => {
        concat!(
            "SELECT pe.id AS pe_id, pe.public_uuid AS uuid, pe.event_at_ms AS at_ms, ",
            "pe.played_ms AS played_ms, pe.counts AS counts, pe.excluded AS excluded, ",
            "pe.recording_id AS recording_id, pe.heard_album_id AS heard_album_id, ",
            "coalesce(pe.track_duration_ms, shown.display_duration_ms) AS duration_ms, ",
            "si.item_kind AS item_kind, si.provider_key AS pkey, ",
            "po.kind AS obs_kind, po.record AS obs_record ",
            "FROM play_event pe ",
            "LEFT JOIN source_item si ON si.id = pe.source_item_id ",
            "LEFT JOIN history_observation po ON po.id = (",
            "  SELECT peo.observation_id FROM play_event_observation peo ",
            "  WHERE peo.play_event_id = pe.id AND peo.role = 'primary') ",
            "LEFT JOIN device_object held ON held.id = po.device_object_id ",
            "LEFT JOIN track shown ON shown.id = coalesce(",
            "  pe.track_id, CASE WHEN pe.recording_id IS NULL THEN held.track_id END) ",
            "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NOT NULL ",
            "AND (pe.event_at_ms, pe.public_uuid) ",
            $cmp,
            " (?2, ?3) ",
            "ORDER BY pe.event_at_ms ",
            $dir,
            ", pe.public_uuid ",
            $dir,
            " LIMIT 16"
        )
    };
}

/// Next timed plays after `(?2, ?3)` via `play_event_recent`, batched so
/// `history.neighbors` can pass over uncounted or excluded plays inside the
/// same session without extra round-trips.
pub(crate) const NEIGHBOR_NEXT_PLAY: &str = neighbor_adjacent_sql!(">", "ASC");

/// Previous timed plays before `(?2, ?3)` via `play_event_recent`, batched so
/// `history.neighbors` can pass over uncounted or excluded plays inside the
/// same session without extra round-trips.
pub(crate) const NEIGHBOR_PREV_PLAY: &str = neighbor_adjacent_sql!("<", "DESC");

struct AnchorPlay {
    uuid: [u8; 16],
    local_date: i64,
    session: SessionPlay,
}

fn build_session_play(
    connection: &Connection,
    at_ms: i64,
    played_ms: Option<i64>,
    mut duration_ms: Option<i64>,
    obs_kind: Option<&str>,
    obs_record: Option<&str>,
    dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<SessionPlay, Error> {
    if played_ms.is_none()
        && duration_ms.is_none()
        && obs_kind == Some("capture")
        && let Some(raw) = obs_record
    {
        duration_ms = queued_capture_duration(connection, raw, dur_cache)?;
    }
    Ok(SessionPlay {
        started_at_ms: Some(at_ms),
        played_ms,
        duration_ms,
    })
}

fn collect_bound_anchors(
    connection: &Connection,
    listener: i64,
    target_cid: i64,
    filter: CountedFilter,
    dur_cache: &mut HashMap<TrackId, Option<i64>>,
) -> Result<Vec<AnchorPlay>, Error> {
    let family = recording_family(connection, target_cid)?;
    let family_json = serde_json::to_string(&family)?;
    let mut stmt = connection.prepare_cached(NEIGHBOR_ANCHORS_BOUND)?;
    let c_uuid = stmt.column_index("uuid")?;
    let c_at = stmt.column_index("at_ms")?;
    let c_date = stmt.column_index("local_date")?;
    let c_dow = stmt.column_index("local_dow")?;
    let c_hour = stmt.column_index("local_hour")?;
    let c_played = stmt.column_index("played_ms")?;
    let c_dur = stmt.column_index("duration_ms")?;
    let c_kind = stmt.column_index("obs_kind")?;
    let c_rec = stmt.column_index("obs_record")?;
    let need_when = filter.when.is_some();
    let mut rows = stmt.query((listener, &family_json))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let (dow, hour) = if need_when {
            (row.get(c_dow)?, row.get(c_hour)?)
        } else {
            (None, None)
        };
        let at_ms: i64 = row.get(c_at)?;
        let Some(PlayDisposition::Dated { local_date, .. }) =
            filter.classify_cols(Some(at_ms), row.get(c_date)?, dow, hour)
        else {
            continue;
        };
        let session = build_session_play(
            connection,
            at_ms,
            row.get(c_played)?,
            row.get(c_dur)?,
            row.get_ref(c_kind)?.as_str().ok(),
            row.get_ref(c_rec)?.as_str().ok(),
            dur_cache,
        )?;
        out.push(AnchorPlay {
            uuid: row.get(c_uuid)?,
            local_date,
            session,
        });
    }
    Ok(out)
}

fn collect_unbound_anchors(
    connection: &Connection,
    listener: i64,
    artists: &[i64],
    target_title_key: &str,
    filter: CountedFilter,
    dur_cache: &mut HashMap<TrackId, Option<i64>>,
    queued_titles: &mut HashMap<TrackId, Option<String>>,
) -> Result<Vec<AnchorPlay>, Error> {
    if artists.is_empty() {
        return Ok(Vec::new());
    }
    let artist_set: FastHashSet<i64> = artists.iter().copied().collect();
    let artists_json = serde_json::to_string(artists)?;
    let mut stmt = connection.prepare_cached(NEIGHBOR_ANCHORS_UNBOUND)?;
    let c_pe = stmt.column_index("pe_id")?;
    let c_uuid = stmt.column_index("uuid")?;
    let c_at = stmt.column_index("at_ms")?;
    let c_date = stmt.column_index("local_date")?;
    let c_dow = stmt.column_index("local_dow")?;
    let c_hour = stmt.column_index("local_hour")?;
    let c_played = stmt.column_index("played_ms")?;
    let c_dur = stmt.column_index("duration_ms")?;
    let c_ikind = stmt.column_index("item_kind")?;
    let c_pkey = stmt.column_index("pkey")?;
    let c_kind = stmt.column_index("obs_kind")?;
    let c_rec = stmt.column_index("obs_record")?;
    let c_pa_id = stmt.column_index("pa_id")?;
    let c_ha_id = stmt.column_index("heard_artist_id")?;
    let need_when = filter.when.is_some();

    struct AnchorDraft {
        pe_id: i64,
        uuid: [u8; 16],
        at_ms: i64,
        local_date: i64,
        played_ms: Option<i64>,
        duration_ms: Option<i64>,
        scrobble_tkey: Option<String>,
        obs_kind: Option<String>,
        obs_record: Option<String>,
    }

    let mut seen_pe: FastHashSet<i64> = FastHashSet::default();
    let mut out = Vec::new();
    let rows = stmt.query((listener, &artists_json))?;
    for_each_grouped_play(
        rows,
        c_pe,
        c_pa_id,
        c_ha_id,
        |row, pe_id| {
            let (dow, hour) = if need_when {
                (row.get(c_dow)?, row.get(c_hour)?)
            } else {
                (None, None)
            };
            let at_ms: i64 = row.get(c_at)?;
            let Some(PlayDisposition::Dated { local_date, .. }) =
                filter.classify_cols(Some(at_ms), row.get(c_date)?, dow, hour)
            else {
                return Ok(None);
            };
            let scrobble_tkey = if row.get_ref(c_ikind)?.as_str().ok() == Some("scrobble_subject") {
                row.get_ref(c_pkey)?
                    .as_str()
                    .ok()
                    .and_then(scrobble_subject_title_key)
            } else {
                None
            };
            Ok(Some(AnchorDraft {
                pe_id,
                uuid: row.get(c_uuid)?,
                at_ms,
                local_date,
                played_ms: row.get(c_played)?,
                duration_ms: row.get(c_dur)?,
                scrobble_tkey,
                obs_kind: row.get(c_kind)?,
                obs_record: row.get(c_rec)?,
            }))
        },
        |done, primary_hid| {
            if !seen_pe.insert(done.pe_id) {
                return Ok(());
            }
            if !primary_hid.is_some_and(|phid| artist_set.contains(&phid)) {
                return Ok(());
            }
            let title_matches = match done.scrobble_tkey.as_deref() {
                Some(k) => k == target_title_key,
                None => match (done.obs_kind.as_deref(), done.obs_record.as_deref()) {
                    (Some(k), Some(raw)) => obs_title(connection, k, raw, queued_titles)?
                        .is_some_and(|t| {
                            ritornel_domain::normalize::title_key(&t) == target_title_key
                        }),
                    _ => false,
                },
            };
            if !title_matches {
                return Ok(());
            }
            let session = build_session_play(
                connection,
                done.at_ms,
                done.played_ms,
                done.duration_ms,
                done.obs_kind.as_deref(),
                done.obs_record.as_deref(),
                dur_cache,
            )?;
            out.push(AnchorPlay {
                uuid: done.uuid,
                local_date: done.local_date,
                session,
            });
            Ok(())
        },
    )?;
    Ok(out)
}

fn primary_artist_of_play(connection: &Connection, pe_id: i64) -> Result<Option<i64>, Error> {
    let mut stmt = connection.prepare_cached(PLAY_ARTISTS_LOOKUP)?;
    let c_row = stmt.column_index("artist_row")?;
    let c_link = stmt.column_index("link_id")?;
    let mut rows = stmt.query([pe_id])?;
    let mut best: Option<(i64, i64)> = None;
    while let Some(row) = rows.next()? {
        let link_id: i64 = row.get(c_link)?;
        let artist_row: i64 = row.get(c_row)?;
        if best.is_none_or(|(b, _)| link_id < b) {
            best = Some((link_id, artist_row));
        }
    }
    Ok(best.map(|(_, artist_row)| artist_row))
}

fn neighbor_order_to_heard(order: NeighborOrder) -> HeardOrder {
    match order {
        NeighborOrder::Transitions => HeardOrder::Plays,
        NeighborOrder::Days => HeardOrder::Days,
        NeighborOrder::First => HeardOrder::First,
        NeighborOrder::Last => HeardOrder::Last,
    }
}

struct ValidatedNeighborsRequest {
    from: Option<i64>,
    to: Option<i64>,
    when: Option<WhenFilter>,
}

/// Pure request-only validation for `history.neighbors`, run before any
/// listener, snapshot, or library read.
fn validate_neighbors_request(
    params: &HistoryNeighborsParams,
) -> Result<ValidatedNeighborsRequest, Error> {
    if let Some(limit) = params.limit
        && (limit == 0 || limit > MAX_SONGS)
    {
        return Err(Error::Invalid("limit must be between 1 and 500"));
    }
    let (from, to) = parse_date_range(
        params.scope.from_date.as_deref(),
        params.scope.to_date.as_deref(),
    )?;
    let when = parse_when(params.scope.time_of_week.as_ref())?;
    let Some(subject) = params.scope.subject.as_ref() else {
        return Err(Error::Invalid(
            "history.neighbors requires a song scope.subject",
        ));
    };
    if !matches!(subject, HistorySubject::Song { .. }) {
        return Err(Error::Invalid(
            "history.neighbors requires a song scope.subject",
        ));
    }
    validate_subject_shape(subject)?;
    Ok(ValidatedNeighborsRequest { from, to, when })
}

/// Pure request-only validation for `history.neighbors`.
pub fn validate_history_neighbors(params: &HistoryNeighborsParams) -> Result<(), Error> {
    validate_neighbors_request(params).map(|_| ())
}

fn neighbors(
    connection: &Connection,
    listener: i64,
    params: &HistoryNeighborsParams,
    validated: ValidatedNeighborsRequest,
    today: Today,
) -> Result<NeighborSongs, Error> {
    let ValidatedNeighborsRequest { from, to, when } = validated;
    let Some(subject) = params.scope.subject.as_ref() else {
        return Err(Error::Invalid(
            "history.neighbors requires a song scope.subject",
        ));
    };

    let resolved = resolve_subject(connection, subject)?;
    if matches!(resolved, ResolvedSubject::Empty) {
        return Ok(NeighborSongs {
            songs: Vec::new(),
            total: 0,
            library_revision: revision(connection)?,
        });
    }

    let filter = CountedFilter {
        from,
        to,
        when,
        today,
    };
    let mut dur_cache: HashMap<TrackId, Option<i64>> = HashMap::new();
    let mut queued_titles: HashMap<TrackId, Option<String>> = HashMap::new();

    enum TargetIdentity {
        Bound(i64),
        Unbound {
            artists: FastHashSet<i64>,
            title_key: String,
        },
    }

    let (anchors, target_id) = match resolved {
        ResolvedSubject::Recording(cid) => (
            collect_bound_anchors(connection, listener, cid, filter, &mut dur_cache)?,
            TargetIdentity::Bound(cid),
        ),
        ResolvedSubject::UnboundSong { artists, title_key } => {
            let anchors = collect_unbound_anchors(
                connection,
                listener,
                &artists,
                &title_key,
                filter,
                &mut dur_cache,
                &mut queued_titles,
            )?;
            (
                anchors,
                TargetIdentity::Unbound {
                    artists: artists.into_iter().collect(),
                    title_key,
                },
            )
        }
        ResolvedSubject::Empty => unreachable!("handled above"),
        ResolvedSubject::Artists(_) | ResolvedSubject::Albums(_) => {
            return Err(Error::Invalid(
                "history.neighbors requires a song scope.subject",
            ));
        }
    };

    if anchors.is_empty() {
        return Ok(NeighborSongs {
            songs: Vec::new(),
            total: 0,
            library_revision: revision(connection)?,
        });
    }

    let successors = load_entity_successors(connection)?;
    let mut interner = SongInterner::new(connection)?;
    let mut bound: HashMap<i64, BoundSongAcc> = HashMap::new();
    let mut unbound: HashMap<(usize, usize), UnboundSongAcc> = HashMap::new();

    let adj_sql = match params.direction {
        NeighborDirection::Next => NEIGHBOR_NEXT_PLAY,
        NeighborDirection::Previous => NEIGHBOR_PREV_PLAY,
    };
    let mut adj_stmt = connection.prepare_cached(adj_sql)?;
    let c_pe = adj_stmt.column_index("pe_id")?;
    let c_uuid = adj_stmt.column_index("uuid")?;
    let c_at = adj_stmt.column_index("at_ms")?;
    let c_played = adj_stmt.column_index("played_ms")?;
    let c_dur = adj_stmt.column_index("duration_ms")?;
    let c_counts = adj_stmt.column_index("counts")?;
    let c_excl = adj_stmt.column_index("excluded")?;
    let c_rec = adj_stmt.column_index("recording_id")?;
    let c_album = adj_stmt.column_index("heard_album_id")?;
    let c_ikind = adj_stmt.column_index("item_kind")?;
    let c_pkey = adj_stmt.column_index("pkey")?;
    let c_kind = adj_stmt.column_index("obs_kind")?;
    let c_obs_rec = adj_stmt.column_index("obs_record")?;

    for anchor in &anchors {
        let Some(mut cur_at) = anchor.session.started_at_ms else {
            continue;
        };
        let mut cur_uuid = anchor.uuid;
        let mut cur_session = anchor.session;
        'walk: loop {
            let mut rows = adj_stmt.query((listener, cur_at, cur_uuid))?;
            let mut batch_count = 0usize;
            while let Some(row) = rows.next()? {
                batch_count += 1;
                let n_at: i64 = row.get(c_at)?;
                let n_uuid: [u8; 16] = row.get(c_uuid)?;
                let n_session = build_session_play(
                    connection,
                    n_at,
                    row.get(c_played)?,
                    row.get(c_dur)?,
                    row.get_ref(c_kind)?.as_str().ok(),
                    row.get_ref(c_obs_rec)?.as_str().ok(),
                    &mut dur_cache,
                )?;
                let same_session = match params.direction {
                    NeighborDirection::Next => !starts_session(Some(cur_session), n_session),
                    NeighborDirection::Previous => !starts_session(Some(n_session), cur_session),
                };
                if !same_session {
                    break 'walk;
                }
                cur_at = n_at;
                cur_uuid = n_uuid;
                cur_session = n_session;
                let counts: i64 = row.get(c_counts)?;
                let excluded: i64 = row.get(c_excl)?;
                if counts != 1 || excluded != 0 {
                    continue;
                }
                if n_at > today.now_ms {
                    break 'walk;
                }
                let heard_album_id: Option<i64> = row.get(c_album)?;
                if let Some(rec) = row.get::<_, Option<i64>>(c_rec)? {
                    let cid = follow_successor(&successors, rec);
                    if matches!(target_id, TargetIdentity::Bound(target_cid) if cid == target_cid) {
                        break 'walk;
                    }
                    let entry = bound.entry(cid).or_default();
                    entry.tally.add_dated(anchor.local_date);
                    if let Some(aid) = heard_album_id {
                        entry.albums.add(aid);
                    }
                } else {
                    let pe_id: i64 = row.get(c_pe)?;
                    let primary_artist = primary_artist_of_play(connection, pe_id)?;
                    let raw_title =
                        if row.get_ref(c_ikind)?.as_str().ok() == Some("scrobble_subject") {
                            row.get_ref(c_pkey)?
                                .as_str()
                                .ok()
                                .and_then(scrobble_subject_title)
                        } else {
                            None
                        };
                    let resolved_title = match raw_title {
                        Some(t) => Some(t),
                        None => match (
                            row.get_ref(c_kind)?.as_str().ok(),
                            row.get_ref(c_obs_rec)?.as_str().ok(),
                        ) {
                            (Some(k), Some(raw)) => {
                                obs_title(connection, k, raw, &mut queued_titles)?
                            }
                            _ => None,
                        },
                    };
                    let Some(title) = resolved_title else {
                        break 'walk;
                    };
                    let Some((raw_title_id, title_key_id)) = interner.intern_title(&title) else {
                        break 'walk;
                    };
                    if let TargetIdentity::Unbound {
                        artists: target_artists,
                        title_key: target_tkey,
                    } = &target_id
                        && interner
                            .title_keys
                            .get(title_key_id)
                            .is_some_and(|tk| tk == target_tkey)
                        && primary_artist.is_some_and(|hid| target_artists.contains(&hid))
                    {
                        break 'walk;
                    }
                    let Some(song) =
                        interner.unbound_song_play(primary_artist, raw_title_id, title_key_id)
                    else {
                        break 'walk;
                    };
                    let entry = unbound
                        .entry((song.artist_slot, song.title_key_id))
                        .or_default();
                    if let Some(ar) = song.artist_row
                        && entry.artist_row.is_none_or(|cur| ar < cur)
                    {
                        entry.artist_row = Some(ar);
                    }
                    entry.tally.add_dated(anchor.local_date);
                    entry.spellings.add(song.raw_title_id);
                    if let Some(aid) = heard_album_id {
                        entry.albums.add(aid);
                    }
                }
                break 'walk;
            }
            if batch_count < 16 {
                break 'walk;
            }
        }
    }

    if !bound.is_empty() {
        let bound_ids: Vec<i64> = bound.keys().copied().collect();
        let live_recordings = load_live_recording_ids(connection, &bound_ids)?;
        bound.retain(|rid, _| live_recordings.contains(rid));
    }

    let order = neighbor_order_to_heard(params.order.unwrap_or_default());
    let offset = params.offset.unwrap_or(0) as usize;
    let limit = params.limit.unwrap_or(DEFAULT_HEARD).min(MAX_SONGS) as usize;
    let (window, strictly_before, total) =
        select_song_candidates(bound, unbound, order, offset, limit);
    if window.is_empty() {
        return Ok(NeighborSongs {
            songs: Vec::new(),
            total,
            library_revision: revision(connection)?,
        });
    }
    let mut rows = hydrate_song_window(
        connection,
        listener,
        window,
        &interner,
        Some(order),
        offset - strictly_before,
        limit,
    )?;
    let mut bound_rids: FastHashSet<i64> = FastHashSet::default();
    let mut unbound_keys: FastHashSet<(String, String)> = FastHashSet::default();
    for (rid, item) in &rows {
        if let Some(cid) = rid {
            bound_rids.insert(*cid);
        } else if let HistorySubject::Song {
            artist_key: Some(ak),
            title_key: Some(tk),
            ..
        } = &item.subject
        {
            unbound_keys.insert((ak.clone(), tk.clone()));
        }
    }
    let ((b_stats, u_stats), _) = load_song_lifetime_stats(
        connection,
        listener,
        &bound_rids,
        &unbound_keys,
        None,
        None,
        today,
    )?;
    apply_song_lifetime_stats(&mut rows, &b_stats, &u_stats);
    Ok(NeighborSongs {
        songs: rows
            .into_iter()
            .map(|(_, item)| NeighborSong {
                subject: item.subject,
                artist_subject: item.artist_subject,
                title: item.title,
                artist_name: item.artist_name,
                image_id: item.image_id,
                dominant_color: item.dominant_color,
                transitions: item.heard.plays,
                days: item.heard.days.unwrap_or(0),
                first_transition_date: item.heard.first_played_date,
                last_transition_date: item.heard.last_played_date,
                lifetime_plays: item.heard.lifetime_plays,
                lifetime_first_played_date: item.heard.lifetime_first_played_date,
                lifetime_last_played_date: item.heard.lifetime_last_played_date,
            })
            .collect(),
        total,
        library_revision: revision(connection)?,
    })
}

impl crate::History<'_> {
    /// `history.neighbors`: songs played immediately next or immediately before
    /// a target song within the same listening session, in scope, excluding
    /// self-transitions.
    pub fn history_neighbors(
        &self,
        listener: Id,
        params: HistoryNeighborsParams,
        today: Today,
    ) -> Result<NeighborSongs, Error> {
        let validated = validate_neighbors_request(&params)?;
        self.read_snapshot(move |connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            let listener = crate::history_pages::listener_key(connection, listener)?;
            let mut found = neighbors(connection, listener, &params, validated, today)?;
            shorten(&mut found)?;
            Ok(found)
        })
    }
}

#[cfg(test)]
mod tests;
