//! Read-only database introspection: entity and play provenance, conflicts,
//! and revision logs. See "Database inspection" in docs/internals/contract.md.

use std::collections::HashMap;
use std::path::Path;

use ritornel_contract::{
    EntityProvenance, Id, InspectedAudioAsset, InspectedDelivery, InspectedIdentifierClaim,
    InspectedIdentityExclusion, InspectedIngestConflict, InspectedMetadataClaim,
    InspectedObservation, InspectedPlayAdjustment, InspectedSourceItem, InspectedSourceRevision,
    LibraryRevisionEntry, LibraryRevisionsPage, OpsEntityKind, OpsEntityParams, PlayProvenance,
    hex,
};
use ritornel_store::ops::{
    clamp_limit, format_key, id_from_blob, truncate_text, unsigned, unsigned_u32,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

use crate::{Error, LibraryStore};

pub use ritornel_store::OpsTableError as InspectTableError;
pub use ritornel_store::ops::{ServerOutboxPage, ServerQueueDepths};

/// Maximum raw JSON string length parsed into a structured `serde_json::Value` in
/// provenance and conflict responses before returning a truncated summary object.
const MAX_PARSED_JSON_BYTES: usize = 8192;

/// Maximum source items loaded by one `ops.entity` call.
const MAX_ENTITY_SOURCE_ITEMS: i64 = 64;

/// Maximum child rows per provenance list (`revisions`, `claims`, `exclusions`,
/// `observations`, `deliveries`, `adjustments`).
const MAX_PROVENANCE_CHILDREN: i64 = 64;

/// Queue and conflict counts from `library.db`.
#[derive(Debug, Clone, Copy, Default)]
pub struct LibraryQueueDepths {
    /// Pending rows in `history_delivery`.
    pub history_delivery_pending: u64,
    /// Refused rows in `history_delivery`.
    pub history_delivery_refused: u64,
    /// Unknown-outcome rows in `history_delivery`.
    pub history_delivery_unknown: u64,
    /// Rows in `history_ingest_conflict`.
    pub history_ingest_conflicts: u64,
}

/// Paged conflicts and stuck deliveries from `library.db`.
#[derive(Debug, Clone)]
pub struct LibraryConflicts {
    /// Total rows in `history_ingest_conflict`.
    pub ingest_conflicts_total: u64,
    /// Paged rows from `history_ingest_conflict`.
    pub ingest_conflicts: Vec<InspectedIngestConflict>,
    /// Total stuck/refused/unknown rows in `history_delivery`.
    pub stuck_deliveries_total: u64,
    /// Paged stuck/refused/unknown rows in `history_delivery`.
    pub stuck_deliveries: Vec<InspectedDelivery>,
}

fn id_from_column(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Id> {
    let bytes: Vec<u8> = row.get(idx)?;
    id_from_blob(&bytes).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            idx,
            rusqlite::types::Type::Blob,
            format!("expected 16-byte UUID blob, got {} bytes", bytes.len()).into(),
        )
    })
}

fn opt_id<T: From<Id>>(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<T>> {
    let bytes: Option<Vec<u8>> = row.get(idx)?;
    Ok(bytes.as_deref().and_then(id_from_blob).map(Into::into))
}

/// A stored word in column `idx`, as the wire enum that spells it the same,
/// or `None` for `NULL`. One this server does not know is refused.
fn opt_word<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    idx: usize,
) -> rusqlite::Result<Option<T>> {
    use serde::de::IntoDeserializer;
    let Some(word) = row.get_ref(idx)?.as_str_or_null()? else {
        return Ok(None);
    };
    let read: Result<T, serde::de::value::Error> = T::deserialize(word.into_deserializer());
    read.map(Some).map_err(|_| {
        let column = row.as_ref().column_name(idx).unwrap_or("a column");
        ritornel_store::sql_row::unknown_word(idx, column, word)
    })
}

/// As [`opt_word`], for a column that is never `NULL`.
fn word<T: serde::de::DeserializeOwned>(
    row: &rusqlite::Row<'_>,
    idx: usize,
) -> rusqlite::Result<T> {
    opt_word(row, idx)?.ok_or_else(|| {
        rusqlite::Error::InvalidColumnType(idx, "a word".to_owned(), rusqlite::types::Type::Null)
    })
}

fn query_vec<T, P: rusqlite::Params>(
    connection: &Connection,
    sql: &str,
    params: P,
    map: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, Error> {
    Ok(connection
        .prepare(sql)?
        .query_map(params, map)?
        .collect::<Result<Vec<_>, _>>()?)
}

fn parse_json_or_string(raw: &str) -> Value {
    if raw.len() > MAX_PARSED_JSON_BYTES {
        return json!({ "truncatedBytes": raw.len(), "preview": truncate_text(raw.to_owned()) });
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(truncate_text(raw.to_owned())))
}

/// What a listen, a scrobble or a stream says of itself, in its record.
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Said {
    played_ms: Option<i64>,
    end_reason: Option<String>,
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
}

impl LibraryStore {
    /// Reads queue and conflict counts from `library.db`.
    pub fn queue_depths(&self) -> Result<LibraryQueueDepths, Error> {
        self.read_snapshot(|connection| {
            let (pending, refused, unknown, conflicts): (i64, i64, i64, i64) = connection
                .query_row(
                    "SELECT count(CASE WHEN state = 'pending' THEN 1 END),
                        count(CASE WHEN state = 'refused' THEN 1 END),
                        count(CASE WHEN state = 'unknown' THEN 1 END),
                        (SELECT COUNT(*) FROM history_ingest_conflict)
                 FROM history_delivery",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
            Ok(LibraryQueueDepths {
                history_delivery_pending: unsigned(pending),
                history_delivery_refused: unsigned(refused),
                history_delivery_unknown: unsigned(unknown),
                history_ingest_conflicts: unsigned(conflicts),
            })
        })
    }

    /// Reads paged `library_revision` entries, newest first.
    pub fn library_revisions(
        &self,
        offset: u64,
        limit: Option<u32>,
    ) -> Result<LibraryRevisionsPage, InspectTableError> {
        let limit = i64::from(clamp_limit(limit)?);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        self.read_snapshot(move |connection| {
            let (current_rev, total): (i64, i64) = connection.query_row(
                "SELECT (SELECT rev FROM library_meta WHERE id = 1),
                        (SELECT COUNT(*) FROM library_revision)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let current_rev = unsigned(current_rev);
            let total = unsigned(total);
            let revisions = query_vec(
                connection,
                "SELECT rev, command_uuid, method, actor_session_uuid, actor_kind,
                        committed_at_ms
                 FROM library_revision ORDER BY rev DESC LIMIT ?1 OFFSET ?2",
                [limit, offset],
                |row| {
                    Ok(LibraryRevisionEntry {
                        rev: unsigned(row.get(0)?),
                        command_id: opt_id(row, 1)?,
                        method: row.get(2)?,
                        actor_session_id: opt_id(row, 3)?,
                        actor_kind: opt_word(row, 4)?,
                        committed_at_ms: row.get(5)?,
                    })
                },
            )?;
            Ok(LibraryRevisionsPage {
                current_rev,
                total,
                revisions,
            })
        })
        .map_err(InspectTableError::Engine)
    }

    /// Reads paged ingest conflicts and stuck/refused/unknown deliveries.
    pub fn inspect_conflicts(
        &self,
        offset: u64,
        limit: Option<u32>,
    ) -> Result<LibraryConflicts, InspectTableError> {
        let limit = i64::from(clamp_limit(limit)?);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        self.read_snapshot(move |connection| {
            let stuck_where = concat!(
                "state IN ('refused', 'unknown', 'sending') ",
                "OR (state = 'pending' AND attempts > 0)"
            );
            let (conflicts_raw, stuck_raw): (i64, i64) = connection.query_row(
                &format!(
                    "SELECT (SELECT COUNT(*) FROM history_ingest_conflict),
                            (SELECT COUNT(*) FROM history_delivery WHERE {stuck_where})"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let ingest_conflicts_total = unsigned(conflicts_raw);
            let ingest_conflicts = query_vec(
                connection,
                "SELECT c.id, e.name, e.kind, c.external_key, c.existing_observation_id,
                        c.payload_json, c.received_at_ms, c.rev
                 FROM history_ingest_conflict c
                 JOIN history_endpoint e ON e.id = c.endpoint_id
                 ORDER BY c.id DESC LIMIT ?1 OFFSET ?2",
                [limit, offset],
                |row| {
                    let source_key: Vec<u8> = row.get(3)?;
                    let payload_json: String = row.get(5)?;
                    Ok(InspectedIngestConflict {
                        row_id: row.get(0)?,
                        endpoint_name: row.get(1)?,
                        endpoint_kind: row.get(2)?,
                        external_key: format_key(&source_key),
                        existing_observation_row_id: row.get(4)?,
                        payload: parse_json_or_string(&payload_json),
                        received_at_ms: row.get(6)?,
                        rev: unsigned(row.get(7)?),
                    })
                },
            )?;
            let stuck_deliveries_total = unsigned(stuck_raw);
            let stuck_deliveries = query_vec(
                connection,
                &format!(
                    "SELECT d.id, d.observation_id, e.name, d.state, d.sent_at_s,
                            d.artist, d.title, d.album, d.accepted_artist, d.accepted_title,
                            d.ignored_code, d.detail, d.attempts, d.next_attempt_at_ms,
                            d.updated_at_ms
                     FROM history_delivery d
                     JOIN history_endpoint e ON e.id = d.endpoint_id
                     WHERE {stuck_where}
                     ORDER BY d.updated_at_ms DESC, d.id DESC LIMIT ?1 OFFSET ?2"
                ),
                [limit, offset],
                map_delivery_row,
            )?;
            Ok(LibraryConflicts {
                ingest_conflicts_total,
                ingest_conflicts,
                stuck_deliveries_total,
                stuck_deliveries,
            })
        })
        .map_err(InspectTableError::Engine)
    }

    /// Reads full provenance for a recording, track, release, source item, or audio asset.
    ///
    /// `local_roots` maps local root names to their absolute filesystem paths on this server;
    /// pass `None` when the calling session lacks `folders:manage`.
    pub fn inspect_entity(
        &self,
        kind: OpsEntityKind,
        id: Id,
        this_server_id: Id,
        local_roots: Option<HashMap<String, String>>,
    ) -> Result<Option<EntityProvenance>, Error> {
        self.read_snapshot(move |connection| {
            let id_slice = id.as_bytes().as_slice();
            let (canonical_id, title, artist, source_item_ids) = match kind {
                OpsEntityKind::Recording | OpsEntityKind::Track | OpsEntityKind::Release => {
                    let (lookup_sql, items_sql) = match kind {
                        OpsEntityKind::Recording => (
                            "SELECT r.id, c.id, c.public_uuid, c.display_title, ac.display_text
                             FROM recording r
                             LEFT JOIN entity_successor s ON s.entity_id = r.id
                             JOIN recording c ON c.id = coalesce(s.successor_id, r.id)
                             LEFT JOIN artist_credit ac ON ac.id = c.display_artist_credit_id
                             WHERE r.public_uuid = ?1",
                            "SELECT a.source_item_id FROM placement a
                             LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
                             WHERE coalesce(s.successor_id, a.recording_id) = ?1
                             ORDER BY a.source_item_id ASC LIMIT ?2",
                        ),
                        OpsEntityKind::Track => (
                            "SELECT ta.id, c.id, c.public_uuid,
                                    COALESCE(c.display_title, rec.display_title), ac.display_text
                             FROM track ta
                             LEFT JOIN entity_successor s ON s.entity_id = ta.id
                             JOIN track c ON c.id = coalesce(s.successor_id, ta.id)
                             LEFT JOIN entity_successor sr ON sr.entity_id = c.recording_id
                             JOIN recording rec
                               ON rec.id = coalesce(sr.successor_id, c.recording_id)
                             LEFT JOIN artist_credit ac
                               ON ac.id = COALESCE(
                                   c.display_artist_credit_id, rec.display_artist_credit_id)
                             WHERE ta.public_uuid = ?1",
                            "SELECT a.source_item_id FROM placement a
                             LEFT JOIN entity_successor s ON s.entity_id = a.track_id
                             WHERE a.track_id IS NOT NULL
                               AND coalesce(s.successor_id, a.track_id) = ?1
                             ORDER BY a.source_item_id ASC LIMIT ?2",
                        ),
                        OpsEntityKind::Release => (
                            "SELECT rel.id, c.id, c.public_uuid, c.display_title, ac.display_text
                             FROM release rel
                             LEFT JOIN entity_successor s ON s.entity_id = rel.id
                             JOIN release c ON c.id = coalesce(s.successor_id, rel.id)
                             LEFT JOIN artist_credit ac ON ac.id = c.display_artist_credit_id
                             WHERE rel.public_uuid = ?1",
                            "SELECT a.source_item_id FROM placement a
                             JOIN track ta ON ta.id = a.track_id
                             LEFT JOIN entity_successor s ON s.entity_id = ta.release_id
                             WHERE ta.release_id IS NOT NULL
                               AND coalesce(s.successor_id, ta.release_id) = ?1
                             ORDER BY a.source_item_id ASC LIMIT ?2",
                        ),
                        _ => unreachable!(),
                    };
                    let Some((row_id, canon_id, canon_pid, title, artist)) = connection
                        .query_row(lookup_sql, [id_slice], |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, i64>(1)?,
                                id_from_column(row, 2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                            ))
                        })
                        .optional()?
                    else {
                        return Ok(None);
                    };
                    let ids = query_vec(
                        connection,
                        items_sql,
                        [canon_id, MAX_ENTITY_SOURCE_ITEMS],
                        |r| r.get::<_, i64>(0),
                    )?;
                    (
                        (row_id != canon_id).then_some(canon_pid),
                        title,
                        artist,
                        ids,
                    )
                }
                OpsEntityKind::SourceItem | OpsEntityKind::AudioAsset => {
                    let id_sql = if matches!(kind, OpsEntityKind::SourceItem) {
                        "SELECT id FROM source_item WHERE public_uuid = ?1"
                    } else {
                        "SELECT id FROM audio_asset WHERE public_uuid = ?1"
                    };
                    let Some(row_id) = connection
                        .query_row(id_sql, [id_slice], |r| r.get::<_, i64>(0))
                        .optional()?
                    else {
                        return Ok(None);
                    };
                    let ids = if matches!(kind, OpsEntityKind::SourceItem) {
                        vec![row_id]
                    } else {
                        query_vec(
                            connection,
                            "SELECT DISTINCT source_item_id FROM source_item_revision
                             WHERE audio_asset_id = ?1 ORDER BY source_item_id ASC LIMIT ?2",
                            [row_id, MAX_ENTITY_SOURCE_ITEMS],
                            |r| r.get::<_, i64>(0),
                        )?
                    };
                    (None, None, None, ids)
                }
            };

            let source_items = source_item_ids
                .into_iter()
                .filter_map(|si_id| {
                    load_inspected_source_item(
                        connection,
                        si_id,
                        this_server_id,
                        local_roots.as_ref(),
                    )
                    .transpose()
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(EntityProvenance {
                entity: OpsEntityParams::of(kind, id).into(),
                canonical: canonical_id.map(|cid| OpsEntityParams::of(kind, cid).into()),
                title,
                artist,
                source_items,
            }))
        })
    }

    /// Reads a derived `play_event` along with its raw observations, deliveries, and adjustments.
    pub fn inspect_play(&self, play_id: Id) -> Result<Option<PlayProvenance>, Error> {
        self.read_snapshot(move |connection| {
            let Some((play_row_id, mut play)) = connection
                .query_row(
                    "SELECT pe.id, l.public_uuid, l.name,
                            rec.public_uuid, ta.public_uuid, si.public_uuid,
                            rec.display_title, ac.display_text,
                            pe.event_at_ms, pe.time_anchor, pe.clock_basis,
                            pe.zone_name, pe.zone_basis, pe.calendar_basis,
                            pe.evidence_class, pe.played_ms, pe.track_duration_ms,
                            pe.outcome, pe.counts, pe.count_basis,
                            pe.play_rule_version, pe.grouper_version, pe.excluded
                     FROM play_event pe
                     JOIN listener l ON l.id = pe.listener_id
                     LEFT JOIN recording rec ON rec.id = pe.recording_id
                     LEFT JOIN artist_credit ac ON ac.id = rec.display_artist_credit_id
                     LEFT JOIN track ta ON ta.id = pe.track_id
                     LEFT JOIN source_item si ON si.id = pe.source_item_id
                     WHERE pe.public_uuid = ?1",
                    [play_id.as_bytes().as_slice()],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            PlayProvenance {
                                play_id: play_id.into(),
                                listener_id: id_from_column(row, 1)?.into(),
                                listener_name: row.get(2)?,
                                recording_id: opt_id(row, 3)?,
                                track_id: opt_id(row, 4)?,
                                source_item_id: opt_id(row, 5)?,
                                title: row.get(6)?,
                                artist: row.get(7)?,
                                event_at_ms: row.get(8)?,
                                time_anchor: row.get(9)?,
                                clock_basis: row.get(10)?,
                                zone_name: row.get(11)?,
                                zone_basis: row.get(12)?,
                                calendar_basis: row.get(13)?,
                                evidence_class: row.get(14)?,
                                played_ms: row.get::<_, Option<i64>>(15)?.map(unsigned),
                                track_duration_ms: row.get::<_, Option<i64>>(16)?.map(unsigned),
                                outcome: word(row, 17)?,
                                counts: row.get::<_, i64>(18)? != 0,
                                count_basis: row.get(19)?,
                                play_rule_version: unsigned_u32(row.get(20)?),
                                grouper_version: unsigned_u32(row.get(21)?),
                                excluded: row.get::<_, i64>(22)? != 0,
                                observations: Vec::new(),
                                deliveries: Vec::new(),
                                adjustments: Vec::new(),
                            },
                        ))
                    },
                )
                .optional()?
            else {
                return Ok(None);
            };

            play.observations = query_vec(
                connection,
                "SELECT ho.id, e.name, e.kind, ho.kind, peo.role, peo.joined_by,
                        ho.external_key, ho.captured_at_ms, ho.received_at_ms,
                        ho.clock_skew_ms, ho.record
                 FROM play_event_observation peo
                 JOIN history_observation ho ON ho.id = peo.observation_id
                 JOIN history_endpoint e ON e.id = ho.endpoint_id
                 WHERE peo.play_event_id = ?1
                 ORDER BY CASE peo.role WHEN 'primary' THEN 0 ELSE 1 END, ho.id ASC LIMIT ?2",
                [play_row_id, MAX_PROVENANCE_CHILDREN],
                |row| {
                    let source_key: Vec<u8> = row.get(6)?;
                    let kind: String = row.get(3)?;
                    let payload_json: String = row.get(10)?;
                    let said: Said = matches!(
                        kind.as_str(),
                        "capture" | "scrobble_import" | "stream_import"
                    )
                    .then(|| serde_json::from_str(&payload_json).unwrap_or_default())
                    .unwrap_or_default();
                    Ok(InspectedObservation {
                        row_id: row.get(0)?,
                        endpoint_name: row.get(1)?,
                        endpoint_kind: row.get(2)?,
                        kind,
                        role: row.get(4)?,
                        joined_by: row.get(5)?,
                        external_key: format_key(&source_key),
                        captured_at_ms: row.get(7)?,
                        received_at_ms: row.get(8)?,
                        clock_skew_ms: row.get(9)?,
                        played_ms: said.played_ms.map(unsigned),
                        end_reason: said.end_reason,
                        artist: said.artist,
                        title: said.title,
                        album: said.album,
                        payload: parse_json_or_string(&payload_json),
                    })
                },
            )?;
            play.deliveries = query_vec(
                connection,
                "SELECT d.id, d.observation_id, e.name, d.state, d.sent_at_s,
                        d.artist, d.title, d.album, d.accepted_artist, d.accepted_title,
                        d.ignored_code, d.detail, d.attempts, d.next_attempt_at_ms,
                        d.updated_at_ms
                 FROM history_delivery d
                 JOIN history_endpoint e ON e.id = d.endpoint_id
                 WHERE d.observation_id IN (
                     SELECT observation_id FROM play_event_observation WHERE play_event_id = ?1
                 )
                 ORDER BY d.id ASC LIMIT ?2",
                [play_row_id, MAX_PROVENANCE_CHILDREN],
                map_delivery_row,
            )?;
            play.adjustments = query_vec(
                connection,
                "SELECT DISTINCT oc.observation_id, oc.verb, oc.note,
                        ct.target_observation_id, rec.public_uuid, ho.received_at_ms,
                        oc.actor_session_uuid
                 FROM history_adjustment oc
                 JOIN history_observation ho ON ho.id = oc.observation_id
                 LEFT JOIN history_adjustment_target ct
                   ON ct.adjustment_id = oc.observation_id
                  AND ct.target_observation_id IN (
                      SELECT observation_id FROM play_event_observation
                      WHERE play_event_id = ?1
                  )
                 LEFT JOIN recording rec ON rec.id = oc.recording_id
                 WHERE ct.adjustment_id IS NOT NULL
                    OR (oc.target_endpoint_id IS NOT NULL AND EXISTS (
                        SELECT 1
                        FROM play_event_observation peo
                        JOIN play_event target_pe ON target_pe.id = peo.play_event_id
                        JOIN history_observation target_ho ON target_ho.id = peo.observation_id
                        WHERE peo.play_event_id = ?1
                          AND target_ho.endpoint_id = oc.target_endpoint_id
                          AND target_ho.kind IN (
                              'capture', 'scrobble_import', 'stream_import', 'device_log'
                          )
                          AND (oc.source_item_id IS NULL
                               OR target_ho.source_item_id = oc.source_item_id)
                          AND (oc.target_from_at_ms IS NULL
                               OR iif(target_ho.kind = 'device_log',
                                      target_pe.event_at_ms,
                                      target_ho.played_at_ms) >= oc.target_from_at_ms)
                          AND (oc.target_to_at_ms IS NULL
                               OR iif(target_ho.kind = 'device_log',
                                      target_pe.event_at_ms,
                                      target_ho.played_at_ms) < oc.target_to_at_ms)
                    ))
                 ORDER BY oc.observation_id ASC LIMIT ?2",
                [play_row_id, MAX_PROVENANCE_CHILDREN],
                |row| {
                    Ok(InspectedPlayAdjustment {
                        observation_row_id: row.get(0)?,
                        verb: row.get(1)?,
                        note: row.get(2)?,
                        target_observation_row_id: row.get(3)?,
                        recording_id: opt_id(row, 4)?,
                        actor_session_id: opt_id(row, 6)?,
                        created_at_ms: row.get(5)?,
                    })
                },
            )?;
            Ok(Some(play))
        })
    }
}

fn map_delivery_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InspectedDelivery> {
    Ok(InspectedDelivery {
        row_id: row.get(0)?,
        observation_row_id: row.get(1)?,
        endpoint_name: row.get(2)?,
        state: row.get(3)?,
        sent_at_s: row.get(4)?,
        artist: row.get(5)?,
        title: row.get(6)?,
        album: row.get(7)?,
        accepted_artist: row.get(8)?,
        accepted_title: row.get(9)?,
        ignored_code: row.get(10)?,
        detail: row.get(11)?,
        attempts: unsigned_u32(row.get(12)?),
        next_attempt_at_ms: row.get(13)?,
        updated_at_ms: row.get(14)?,
    })
}

fn load_inspected_source_item(
    connection: &Connection,
    si_id: i64,
    this_server_id: Id,
    local_roots: Option<&HashMap<String, String>>,
) -> Result<Option<InspectedSourceItem>, Error> {
    let Some((current_revision_id, mut item)) = connection
        .query_row(
            "SELECT si.public_uuid, src.name, src.kind, si.item_kind,
                    srv.public_uuid, srv.name, lr.name, si.provider_key,
                    si.current_revision_id, si.size_bytes, si.mtime_ms,
                    si.missing_since_ms, si.retired_at_ms, si.first_seen_at_ms
             FROM source_item si
             JOIN source src ON src.id = si.source_id
             LEFT JOIN source lr ON lr.id = src.root_id
             LEFT JOIN server srv ON srv.id = lr.server_id
             WHERE si.id = ?1",
            [si_id],
            |row| {
                let srv_pid: Option<Vec<u8>> = row.get(4)?;
                let server_id = srv_pid.as_deref().and_then(id_from_blob);
                let root_name: Option<String> = row.get(6)?;
                let rel_path: String = row.get(7)?;
                let abs_path = local_roots
                    .zip(server_id.filter(|&srv| srv == this_server_id))
                    .zip(root_name.as_deref())
                    .and_then(|((roots, _), root)| roots.get(root))
                    .map(|base| {
                        Path::new(base)
                            .join(&rel_path)
                            .to_string_lossy()
                            .into_owned()
                    });
                Ok((
                    row.get::<_, Option<i64>>(8)?,
                    InspectedSourceItem {
                        source_item_id: id_from_column(row, 0)?.into(),
                        source_name: row.get(1)?,
                        source_kind: row.get(2)?,
                        item_kind: row.get(3)?,
                        server_id: server_id.map(Into::into),
                        server_name: row.get(5)?,
                        root_name,
                        rel_path,
                        abs_path,
                        size_bytes: row.get::<_, Option<i64>>(9)?.map(unsigned),
                        modified_at_ms: row.get(10)?,
                        missing_since_at_ms: row.get(11)?,
                        retired_at_ms: row.get(12)?,
                        first_seen_at_ms: row.get(13)?,
                        audio_asset: None,
                        revisions: Vec::new(),
                        identifier_claims: Vec::new(),
                        metadata_claims: Vec::new(),
                        exclusions: Vec::new(),
                    },
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };

    item.revisions = query_vec(
        connection,
        "SELECT r.revision_number, r.observed_at_ms, r.payload_hash, aa.public_uuid
         FROM source_item_revision r
         LEFT JOIN audio_asset aa ON aa.id = r.audio_asset_id
         WHERE r.source_item_id = ?1 ORDER BY r.revision_number DESC LIMIT ?2",
        [si_id, MAX_PROVENANCE_CHILDREN],
        |row| {
            let payload_hash: Vec<u8> = row.get(2)?;
            Ok(InspectedSourceRevision {
                revision_number: unsigned_u32(row.get(0)?),
                observed_at_ms: row.get(1)?,
                payload_hash: hex::encode(&payload_hash),
                audio_asset_id: opt_id(row, 3)?,
            })
        },
    )?;

    let limit = usize::try_from(MAX_PROVENANCE_CHILDREN).unwrap_or(usize::MAX);
    if let Some(rev_id) = current_revision_id {
        item.audio_asset = connection
            .query_row(
                "SELECT aa.public_uuid, aa.hash_scheme, aa.audio_hash, aa.flac_md5,
                        aa.codec, aa.sample_rate_hz, aa.channel_layout, aa.bit_depth,
                        aa.bitrate_kbps, aa.lossless, aa.duration_ms
                 FROM source_item_revision r
                 JOIN audio_asset aa ON aa.id = r.audio_asset_id
                 WHERE r.id = ?1",
                [rev_id],
                |row| {
                    Ok(InspectedAudioAsset {
                        audio_asset_id: id_from_column(row, 0)?.into(),
                        hash_scheme: unsigned_u32(row.get(1)?),
                        audio_hash: hex::encode(&row.get::<_, Vec<u8>>(2)?),
                        flac_md5: row
                            .get::<_, Option<Vec<u8>>>(3)?
                            .as_deref()
                            .map(hex::encode),
                        codec: row.get(4)?,
                        sample_rate_hz: unsigned_u32(row.get(5)?),
                        channel_layout: row.get(6)?,
                        bit_depth: row.get::<_, Option<i64>>(7)?.map(unsigned_u32),
                        bitrate_kbps: row.get::<_, Option<i64>>(8)?.map(unsigned_u32),
                        lossless: row.get::<_, i64>(9)? != 0,
                        duration_ms: unsigned(row.get(10)?),
                    })
                },
            )
            .optional()?;
        let mut claims = crate::resolver_task::claims_for_revision(connection, rev_id)?;
        claims.sort_by(|a, b| {
            (a.scope.as_str(), &a.name, a.ordinal).cmp(&(b.scope.as_str(), &b.name, b.ordinal))
        });
        for c in claims {
            let (scope, source) = (c.scope.as_str().to_owned(), c.source.as_str().to_owned());
            if c.identifier && item.identifier_claims.len() < limit {
                item.identifier_claims.push(InspectedIdentifierClaim {
                    scope,
                    namespace: c.name,
                    value: c.value,
                    source,
                });
            } else if !c.identifier && item.metadata_claims.len() < limit {
                item.metadata_claims.push(InspectedMetadataClaim {
                    scope,
                    field: c.name,
                    value: c.value,
                    source,
                });
            }
        }
    }

    let mut stmt = connection.prepare(
        "SELECT d.id, d.decision_origin, d.record, d.decided_at_ms,
                d.actor_session_uuid, d.actor_kind
         FROM curation_decision d
         WHERE d.kind = 'exclude'
           AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
         ORDER BY d.id DESC",
    )?;
    let mut rec_stmt =
        connection.prepare_cached("SELECT public_uuid FROM recording WHERE id = ?1")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let dec: Value = serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or(Value::Null);
        let Some(rec_id) = (dec.get("sourceItemId").and_then(Value::as_i64) == Some(si_id))
            .then(|| dec.get("recordingId").and_then(Value::as_i64))
            .flatten()
        else {
            continue;
        };
        if let Some(rec_pid) = rec_stmt
            .query_row([rec_id], |r| r.get::<_, [u8; 16]>(0))
            .optional()?
        {
            item.exclusions.push(InspectedIdentityExclusion {
                row_id: row.get(0)?,
                recording_id: Id::from_bytes(rec_pid).into(),
                decision_origin: word(row, 1)?,
                actor_kind: opt_word(row, 5)?,
                actor_session_id: opt_id(row, 4)?,
                reason: dec.get("reason").and_then(Value::as_str).map(str::to_owned),
                created_at_ms: row.get(3)?,
            });
            if item.exclusions.len() >= limit {
                break;
            }
        }
    }

    Ok(Some(item))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_contract::{ActorKind, DecisionOrigin, OpsDb, OpsTableParams};

    use super::*;
    use crate::{OsEntropy, ServerStore, SystemClock};

    #[test]
    fn every_server_table_is_manifest_browsable_without_secret_columns() {
        let store =
            ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let summary = store.ops_db(None).unwrap();
        assert_eq!(summary.tables.len(), ritornel_store::SERVER_TABLES.len());
        for table in &summary.tables {
            assert!(
                table.browsable,
                "server.db table '{}' must be browsable",
                table.name
            );
            assert!(
                ritornel_store::server_table(&table.name).is_some(),
                "server.db table '{}' missing from manifest",
                table.name
            );
            for col in &table.columns {
                assert!(
                    !col.name.starts_with("secret_"),
                    "inspect_db leaked secret column {}.{}",
                    table.name,
                    col.name
                );
            }
        }
    }

    #[test]
    fn every_library_table_but_search_index_is_browsable() {
        let server =
            ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (store, _) = LibraryStore::create_in_memory(
            &identity,
            crate::WriteRequest {
                method: "test.init",
                command: None,
                client: None,
            },
            |_| "{}".to_owned(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        let summary = store.ops_db(None).unwrap();
        assert!(!summary.tables.is_empty());
        for table in &summary.tables {
            assert_eq!(
                table.browsable,
                table.name != "search_text",
                "{}",
                table.name
            );
        }
        for hidden in [
            "search_text",
            "search_text_data",
            "sqlite_schema",
            "artist\" UNION SELECT 1 --",
        ] {
            let err = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Library,
                        table: hidden.to_owned(),
                        offset: 0,
                        limit: None,
                        order: None,
                        column: None,
                        equals: None,
                    },
                    true,
                )
                .unwrap_err();
            assert!(
                matches!(err, InspectTableError::NotFound(_)),
                "{hidden}: {err:?}"
            );
        }
    }

    #[test]
    fn library_receipts_naming_a_folder_are_redacted_without_folders_manage() {
        let server =
            ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let (store, _) = LibraryStore::create_in_memory(
            &identity,
            crate::WriteRequest {
                method: "test.init",
                command: None,
                client: None,
            },
            |_| "{}".to_owned(),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        let methods = [
            "sources.add",
            "images.import",
            "devices.addFolder",
            "library.setSettings",
        ];
        for (byte, method) in (1..).zip(methods) {
            let request = crate::WriteRequest {
                method,
                command: Some(crate::Command {
                    id: Id::from_bytes([byte; 16]),
                    fingerprint: crate::Fingerprint::of(method, &[byte]),
                }),
                client: None,
            };
            store
                .write(
                    request.scoped(
                        ritornel_store::WriteScope::NonCatalog,
                        ritornel_store::InvalidationSet::NONE,
                    ),
                    |_| Ok(r#"{"path":"/srv/music"}"#.to_owned()),
                )
                .unwrap();
        }
        let page = |show_paths, column: Option<&str>| {
            store.ops_table(
                &OpsTableParams {
                    db: OpsDb::Library,
                    table: "library_revision".to_owned(),
                    offset: 0,
                    limit: None,
                    order: None,
                    column: column.map(str::to_owned),
                    equals: column.map(|_| "probe".to_owned()),
                },
                show_paths,
            )
        };
        let results = |show_paths| {
            let page = page(show_paths, None).unwrap();
            let of = |name: &str| page.columns.iter().position(|c| c.name == name).unwrap();
            let (method, fingerprint) = (of("method"), of("request_fingerprint"));
            let result = of("result_json");
            page.rows
                .iter()
                .skip(1)
                .map(|row| {
                    let shown = !row[fingerprint].is_null();
                    (row[method].clone(), shown, row[result].clone())
                })
                .collect::<Vec<_>>()
        };
        let named = json!(r#"{"path":"/srv/music"}"#);
        assert_eq!(
            results(false),
            [
                (json!("sources.add"), false, Value::Null),
                (json!("images.import"), false, named.clone()),
                (json!("devices.addFolder"), false, named.clone()),
                (json!("library.setSettings"), false, named.clone()),
            ]
        );
        assert!(
            results(true)
                .iter()
                .all(|(_, fingerprint, result)| *fingerprint && *result == named)
        );
        for column in ["request_fingerprint", "result_json"] {
            assert!(matches!(
                page(false, Some(column)),
                Err(InspectTableError::Forbidden(_))
            ));
            assert!(page(true, Some(column)).is_ok(), "{column}");
        }
    }

    #[test]
    fn exclusions_identify_actor_session() {
        let at = crate::invent::testing::library(1);
        let library = &at.store;
        let (server, _) = at.servers.ensure_identity("desk").unwrap();
        let server = server.server_id;
        let (recording, item, recording_pid, item_pid): (i64, i64, [u8; 16], [u8; 16]) = library
            .read(|c| {
                Ok(c.query_row(
                    "SELECT r.id, si.id, r.public_uuid, si.public_uuid FROM placement p
                     JOIN recording r ON r.id = p.recording_id
                     JOIN source_item si ON si.id = p.source_item_id
                     ORDER BY si.id LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .unwrap();
        crate::invent::testing::tamper(
            library,
            &format!(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
                    record, withdraws_id, decided_at_ms, rev)
                 VALUES (X'65656565656565656565656565656565', 'exclude', 'actor', 'agent', NULL,
                         json_object('sourceItemId', {item}, 'recordingId', {recording},
                                     'reason', NULL),
                         NULL, 1, (SELECT rev FROM library_meta)),
                        (X'66666666666666666666666666666666', 'exclude', 'actor', 'server',
                         X'7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c',
                         json_object('sourceItemId', {item}, 'recordingId', {recording},
                                     'reason', NULL),
                         NULL, 2, (SELECT rev FROM library_meta));"
            ),
        );
        let inspected = library
            .inspect_entity(
                OpsEntityKind::Recording,
                Id::from_bytes(recording_pid),
                server,
                None,
            )
            .unwrap()
            .unwrap();
        let linked = Some(Id::from_bytes([0x7c; 16]));
        let item = inspected
            .source_items
            .iter()
            .find(|found| found.source_item_id == Id::from_bytes(item_pid).into())
            .unwrap();
        let exclusions: Vec<_> = item
            .exclusions
            .iter()
            .map(|one| {
                (
                    one.decision_origin,
                    one.actor_kind,
                    one.actor_session_id.map(Id::from),
                )
            })
            .collect();
        let actor = DecisionOrigin::Actor;
        assert_eq!(
            exclusions,
            [
                (actor, Some(ActorKind::Server), linked),
                (actor, Some(ActorKind::Agent), None)
            ]
        );

        // The rows themselves, as `ops.table` shows them.
        let page = library
            .ops_table(
                &OpsTableParams {
                    db: OpsDb::Library,
                    table: "curation_decision".to_owned(),
                    offset: 0,
                    limit: None,
                    order: None,
                    column: Some("actor_kind".to_owned()),
                    equals: Some("server".to_owned()),
                },
                true,
            )
            .unwrap();
        assert!(!page.rows.is_empty());
    }

    #[test]
    fn server_secret_columns_are_omitted_and_paths_redacted_without_folders_manage() {
        let store =
            ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        store.ensure_identity("desk").unwrap();
        store.add_root("music", "/srv/music").unwrap();
        store
            .backup_taken(&crate::BackupTaken {
                at_ms: 1_700_000_000_000,
                path: "/srv/backups/snap-1".to_owned(),
                reason: "on_demand".to_owned(),
            })
            .unwrap();
        store
            .backup_failed(&crate::BackupFailed {
                at_ms: 1_700_000_001_000,
                message: "could not write /srv/backups/snap-2: permission denied".to_owned(),
            })
            .unwrap();

        for (tbl, secret_col) in [
            ("server_identity", "secret_signing_key"),
            ("session", "secret_token_hash"),
            ("session", "secret_media_token_hash"),
            ("service_session", "secret_session_key"),
            ("hub_link", "secret_token"),
        ] {
            let page = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: tbl.to_owned(),
                        offset: 0,
                        limit: Some(10),
                        order: None,
                        column: None,
                        equals: None,
                    },
                    true,
                )
                .unwrap();
            assert!(
                page.columns.iter().all(|c| c.name != secret_col),
                "expected {tbl}.{secret_col} to be omitted from ops_table"
            );
            let err = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: tbl.to_owned(),
                        offset: 0,
                        limit: Some(10),
                        order: None,
                        column: Some(secret_col.to_owned()),
                        equals: Some("probe".to_owned()),
                    },
                    true,
                )
                .unwrap_err();
            assert!(
                matches!(err, InspectTableError::Forbidden(_)),
                "expected Forbidden filtering {tbl}.{secret_col}, got {err:?}"
            );
        }

        // With show_paths = true, root.abs_path is visible.
        let with_paths = store
            .ops_table(
                &OpsTableParams {
                    db: OpsDb::Server,
                    table: "root".to_owned(),
                    offset: 0,
                    limit: Some(10),
                    order: None,
                    column: None,
                    equals: None,
                },
                true,
            )
            .unwrap();
        let abs_idx = with_paths
            .columns
            .iter()
            .position(|c| c.name == "abs_path")
            .unwrap();
        assert_eq!(
            with_paths.rows[0][abs_idx],
            Value::String("/srv/music".to_owned())
        );

        // With show_paths = false, root.abs_path is redacted to null and cannot be filtered on.
        let redacted = store
            .ops_table(
                &OpsTableParams {
                    db: OpsDb::Server,
                    table: "root".to_owned(),
                    offset: 0,
                    limit: Some(10),
                    order: None,
                    column: None,
                    equals: None,
                },
                false,
            )
            .unwrap();
        assert_eq!(redacted.rows[0][abs_idx], Value::Null);

        let probe = store
            .ops_table(
                &OpsTableParams {
                    db: OpsDb::Server,
                    table: "root".to_owned(),
                    offset: 0,
                    limit: Some(10),
                    order: None,
                    column: Some("abs_path".to_owned()),
                    equals: Some("/srv/music".to_owned()),
                },
                false,
            )
            .unwrap_err();
        assert!(matches!(probe, InspectTableError::Forbidden(_)));

        // backup.last, backup.failed, and discs.ripping in server_setting
        // carry paths and are redacted without folders:manage.
        store
            .change_once(
                crate::Command {
                    id: Id::from_bytes([0xde; 16]),
                    fingerprint: crate::Fingerprint::of("server.setSettings", b"ripping"),
                },
                "server.setSettings",
                crate::SettingChange::ServerSettings {
                    awake: None,
                    ripping: Some(ritornel_contract::SetRippingSettingsParams {
                        output_dir: ritornel_contract::Patch::Set("/srv/rips".to_owned()),
                        ..Default::default()
                    }),
                },
            )
            .unwrap();
        let settings = store
            .ops_table(
                &OpsTableParams {
                    db: OpsDb::Server,
                    table: "server_setting".to_owned(),
                    offset: 0,
                    limit: Some(20),
                    order: None,
                    column: None,
                    equals: None,
                },
                false,
            )
            .unwrap();
        let key_idx = settings
            .columns
            .iter()
            .position(|c| c.name == "key")
            .unwrap();
        let val_idx = settings
            .columns
            .iter()
            .position(|c| c.name == "value_json")
            .unwrap();
        let mut saw_last = false;
        let mut saw_failed = false;
        let mut saw_ripping = false;
        for row in &settings.rows {
            if row[key_idx].as_str() == Some("backup.last") {
                saw_last = true;
                assert_eq!(row[val_idx], Value::Null);
            }
            if row[key_idx].as_str() == Some("backup.failed") {
                saw_failed = true;
                assert_eq!(row[val_idx], Value::Null);
            }
            if row[key_idx].as_str() == Some("discs.ripping") {
                saw_ripping = true;
                assert_eq!(row[val_idx], Value::Null);
            }
        }
        assert!(saw_last && saw_failed && saw_ripping);

        // Filtering on job.error or observation_outbox.last_error without folders:manage is forbidden.
        for (tbl, col) in [
            ("job", "error"),
            ("job", "checkpoint_json"),
            ("job_item", "detail_json"),
            ("observation_outbox", "last_error"),
        ] {
            let err = store
                .ops_table(
                    &OpsTableParams {
                        db: OpsDb::Server,
                        table: tbl.to_owned(),
                        offset: 0,
                        limit: Some(10),
                        order: None,
                        column: Some(col.to_owned()),
                        equals: Some("probe".to_owned()),
                    },
                    false,
                )
                .unwrap_err();
            assert!(
                matches!(err, InspectTableError::Forbidden(_)),
                "expected Forbidden filtering {tbl}.{col} without folders:manage, got {err:?}"
            );
        }
    }

    #[test]
    fn ops_play_shows_observation_kinds_as_stored() {
        let at = crate::invent::testing::library(1);
        let library = &at.store;
        let play_uuid = Id::from_bytes([0xaa; 16]);
        crate::invent::testing::tamper(
            library,
            "INSERT INTO history_endpoint (public_uuid, kind, server_id, name, rev)
             VALUES (X'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'import', NULL, 'lastfm-import',
                     (SELECT rev FROM library_meta));
             INSERT INTO history_observation
               (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                captured_at_ms, received_at_ms, zone_basis, played_at_ms, ingested_at_revision,
                record_version, record, rev)
             SELECT X'c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1',
                    (SELECT min(id) FROM history_endpoint WHERE kind = 'player'), X'01',
                    'capture', (SELECT min(id) FROM source_item), (SELECT min(id) FROM listener),
                    1000, 1001, 'none', 1000, rev, 1,
                    '{\"playedMs\": 180000, \"title\": \"Captured Song\"}', rev
             FROM library_meta
             UNION ALL
             SELECT X'c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2',
                    (SELECT id FROM history_endpoint WHERE kind = 'import'), X'02',
                    'scrobble_import', (SELECT min(id) FROM source_item),
                    (SELECT min(id) FROM listener), 1000, 1002, 'none', 1000, rev, 1,
                    '{\"artist\": \"Imported Artist\", \"title\": \"Imported Song\"}', rev
             FROM library_meta;
             INSERT INTO play_event
               (public_uuid, listener_id, source_item_id, event_at_ms, time_anchor, clock_basis,
                zone_basis, calendar_basis, evidence_class, played_ms, outcome, counts,
                count_basis, play_rule_version, grouper_version, is_ours, rev)
             SELECT X'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', (SELECT min(id) FROM listener),
                    (SELECT min(id) FROM source_item), 1000, 'start', 'hub_age', 'none', 'none',
                    'observed', 180000, 'listened', 1, 'play_rule', 1, 1, 1, rev
             FROM library_meta;
             INSERT INTO play_event_observation
               (play_event_id, observation_id, role, rev, joined_by)
             SELECT (SELECT id FROM play_event WHERE public_uuid =
                       X'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'),
                    id, CASE kind WHEN 'capture' THEN 'primary' ELSE 'corroborating' END,
                    (SELECT rev FROM library_meta),
                    CASE kind WHEN 'capture' THEN NULL ELSE 'echo' END
             FROM history_observation
             WHERE public_uuid IN (
                 X'c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1',
                 X'c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2'
             );",
        );

        let inspected = library.inspect_play(play_uuid).unwrap().unwrap();
        let kinds: Vec<_> = inspected
            .observations
            .iter()
            .map(|o| (o.kind.as_str(), o.title.as_deref(), o.played_ms))
            .collect();
        assert_eq!(
            kinds,
            [
                ("capture", Some("Captured Song"), Some(180_000)),
                ("scrobble_import", Some("Imported Song"), None),
            ]
        );
    }
}
