//! Read-only database introspection: entity and play provenance, conflicts,
//! and revision logs. See "Database inspection" in docs/internals/contract.md.

use std::collections::HashMap;
use std::path::Path;

use ritornel_contract::{
    EntityProvenance, Id, InspectedAudioAsset, InspectedDelivery, InspectedIdentifierClaim,
    InspectedIdentityExclusion, InspectedIngestConflict, InspectedMetadataClaim,
    InspectedObservation, InspectedPlayCorrection, InspectedSourceItem, InspectedSourceRevision,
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

/// Maximum child rows per provenance list (`revisions`, `claims`, `assignments`,
/// `decisions`, `exclusions`, `observations`, `deliveries`, `corrections`).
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

fn parse_json_or_string(raw: &str) -> Value {
    if raw.len() > MAX_PARSED_JSON_BYTES {
        return json!({
            "truncatedBytes": raw.len(),
            "preview": truncate_text(raw.to_owned()),
        });
    }
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(truncate_text(raw.to_owned())))
}

/// What a listen, a scrobble or a stream says of itself, in its record.
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Said {
    ms_played: Option<i64>,
    end_reason: Option<String>,
    artist: Option<String>,
    title: Option<String>,
    album: Option<String>,
}

struct EntityTarget {
    canonical_id: Option<Id>,
    title: Option<String>,
    artist: Option<String>,
    source_item_ids: Vec<i64>,
}

impl LibraryStore {
    /// Reads queue and conflict counts from `library.db`.
    pub fn queue_depths(&self) -> Result<LibraryQueueDepths, Error> {
        self.read(|connection| {
            crate::sqlite::snapshot(connection, |connection| {
                let pending: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM history_delivery WHERE state = 'pending'",
                    [],
                    |row| row.get(0),
                )?;
                let refused: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM history_delivery WHERE state = 'refused'",
                    [],
                    |row| row.get(0),
                )?;
                let unknown: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM history_delivery WHERE state = 'unknown'",
                    [],
                    |row| row.get(0),
                )?;
                let conflicts: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM history_ingest_conflict",
                    [],
                    |row| row.get(0),
                )?;
                Ok(LibraryQueueDepths {
                    history_delivery_pending: unsigned(pending),
                    history_delivery_refused: unsigned(refused),
                    history_delivery_unknown: unsigned(unknown),
                    history_ingest_conflicts: unsigned(conflicts),
                })
            })
        })
    }

    /// Reads paged `library_revision` entries, newest first.
    pub fn library_revisions(
        &self,
        offset: u64,
        limit: Option<u32>,
    ) -> Result<LibraryRevisionsPage, InspectTableError> {
        let limit = clamp_limit(limit)?;
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);
        let limit_i64 = i64::from(limit);
        self.read(move |connection| {
            crate::sqlite::snapshot(connection, |connection| {
                let current_rev: i64 = connection.query_row(
                    "SELECT rev FROM library_meta WHERE id = 1",
                    [],
                    |row| row.get(0),
                )?;
                let total: i64 =
                    connection.query_row("SELECT COUNT(*) FROM library_revision", [], |row| {
                        row.get(0)
                    })?;
                let mut stmt = connection.prepare(
                    "SELECT rev, command_uuid, method, actor_session_uuid, actor_kind,
                      committed_at_ms
                         FROM library_revision
                         ORDER BY rev DESC
                         LIMIT ?1 OFFSET ?2",
                )?;
                let rows = stmt.query_map([limit_i64, offset_i64], |row| {
                    let command_id: Option<Vec<u8>> = row.get(1)?;
                    let session_pid: Option<Vec<u8>> = row.get(3)?;
                    Ok(LibraryRevisionEntry {
                        rev: unsigned(row.get(0)?),
                        command_id: command_id.as_deref().and_then(id_from_blob).map(Into::into),
                        method: row.get(2)?,
                        client_session_id: session_pid
                            .as_deref()
                            .and_then(id_from_blob)
                            .map(Into::into),
                        client_kind: row.get(4)?,
                        committed_at_ms: row.get(5)?,
                    })
                })?;
                let revisions = rows.collect::<Result<Vec<_>, _>>()?;
                Ok(LibraryRevisionsPage {
                    current_rev: unsigned(current_rev),
                    total: unsigned(total),
                    revisions,
                })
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
        let limit = clamp_limit(limit)?;
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);
        let limit_i64 = i64::from(limit);
        self.read(move |connection| {
            crate::sqlite::snapshot(connection, |connection| {
                let ingest_conflicts_total: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM history_ingest_conflict",
                    [],
                    |row| row.get(0),
                )?;
                let ingest_conflicts = {
                    let mut stmt = connection.prepare(
                        "SELECT c.id, e.name, e.kind, c.external_key, c.existing_observation_id,
                                c.payload_json, c.received_at_utc_ms, c.rev
                         FROM history_ingest_conflict c
                         JOIN history_endpoint e ON e.id = c.endpoint_id
                         ORDER BY c.id DESC
                         LIMIT ?1 OFFSET ?2",
                    )?;
                    let rows = stmt.query_map([limit_i64, offset_i64], |row| {
                        let source_key: Vec<u8> = row.get(3)?;
                        let payload_json: String = row.get(5)?;
                        Ok(InspectedIngestConflict {
                            id: row.get(0)?,
                            endpoint_name: row.get(1)?,
                            endpoint_kind: row.get(2)?,
                            source_key: format_key(&source_key),
                            existing_observation_id: row.get(4)?,
                            payload: parse_json_or_string(&payload_json),
                            received_at_utc_ms: row.get(6)?,
                            rev: unsigned(row.get(7)?),
                        })
                    })?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };

                let stuck_where = "state IN ('refused', 'unknown', 'sending') OR (state = 'pending' AND attempts > 0)";
                let stuck_deliveries_total: i64 = connection.query_row(
                    &format!("SELECT COUNT(*) FROM history_delivery WHERE {stuck_where}"),
                    [],
                    |row| row.get(0),
                )?;
                let stuck_deliveries = {
                    let mut stmt = connection.prepare(&format!(
                        "SELECT d.id, d.observation_id, e.name, d.state, d.sent_timestamp_s,
                                d.artist, d.title, d.album, d.accepted_artist, d.accepted_title,
                                d.ignored_code, d.detail, d.attempts, d.next_attempt_at_ms, d.updated_at_ms
                         FROM history_delivery d
                         JOIN history_endpoint e ON e.id = d.endpoint_id
                         WHERE {stuck_where}
                         ORDER BY d.updated_at_ms DESC, d.id DESC
                         LIMIT ?1 OFFSET ?2"
                    ))?;
                    let rows = stmt.query_map([limit_i64, offset_i64], map_delivery_row)?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };

                Ok(LibraryConflicts {
                    ingest_conflicts_total: unsigned(ingest_conflicts_total),
                    ingest_conflicts,
                    stuck_deliveries_total: unsigned(stuck_deliveries_total),
                    stuck_deliveries,
                })
            })
        })
        .map_err(InspectTableError::Engine)
    }

    /// Reads full provenance for a recording, appearance, release, source item, or audio asset.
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
        self.read(move |connection| {
            crate::sqlite::snapshot(connection, |connection| {
                let target = match kind {
                    OpsEntityKind::Recording => {
                        let Some((row_id, canonical_row_id, canonical_pid, title, artist)) =
                            connection
                                .query_row(
                                    "SELECT r.id, c.id, c.public_id, c.display_title, ac.display_text
                                     FROM recording r
                                     LEFT JOIN entity_successor s ON s.entity_id = r.id
                                     JOIN recording c ON c.id = coalesce(s.successor_id, r.id)
                                     LEFT JOIN artist_credit ac ON ac.id = c.display_artist_credit_id
                                     WHERE r.public_id = ?1",
                                    [id.as_bytes().as_slice()],
                                    |row| {
                                        Ok((
                                            row.get::<_, i64>(0)?,
                                            row.get::<_, i64>(1)?,
                                            id_from_column(row, 2)?,
                                            row.get::<_, Option<String>>(3)?,
                                            row.get::<_, Option<String>>(4)?,
                                        ))
                                    },
                                )
                                .optional()?
                        else {
                            return Ok(None);
                        };
                        let mut stmt = connection.prepare(
                            "SELECT a.source_item_id
                             FROM placement a
                             LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
                             WHERE coalesce(s.successor_id, a.recording_id) = ?1
                             ORDER BY a.source_item_id ASC
                             LIMIT ?2",
                        )?;
                        let ids: Vec<i64> = stmt
                            .query_map([canonical_row_id, MAX_ENTITY_SOURCE_ITEMS], |row| {
                                row.get(0)
                            })?
                            .collect::<Result<Vec<_>, _>>()?;
                        let redirected = (row_id != canonical_row_id).then_some(canonical_pid);
                        EntityTarget {
                            canonical_id: redirected,
                            title,
                            artist,
                            source_item_ids: ids,
                        }
                    }
                    OpsEntityKind::Track => {
                        let Some((row_id, canonical_row_id, canonical_pid, title, artist)) =
                            connection
                                .query_row(
                                    "SELECT ta.id, c.id, c.public_id,
                                            COALESCE(c.display_title, rec.display_title),
                                            ac.display_text
                                     FROM track ta
                                     LEFT JOIN entity_successor s ON s.entity_id = ta.id
                                     JOIN track c
                                       ON c.id = coalesce(s.successor_id, ta.id)
                                     LEFT JOIN entity_successor sr ON sr.entity_id = c.recording_id
                                     JOIN recording rec
                                       ON rec.id = coalesce(sr.successor_id, c.recording_id)
                                     LEFT JOIN artist_credit ac ON ac.id = COALESCE(c.display_artist_credit_id, rec.display_artist_credit_id)
                                     WHERE ta.public_id = ?1",
                                    [id.as_bytes().as_slice()],
                                    |row| {
                                        Ok((
                                            row.get::<_, i64>(0)?,
                                            row.get::<_, i64>(1)?,
                                            id_from_column(row, 2)?,
                                            row.get::<_, Option<String>>(3)?,
                                            row.get::<_, Option<String>>(4)?,
                                        ))
                                    },
                                )
                                .optional()?
                        else {
                            return Ok(None);
                        };
                        let mut stmt = connection.prepare(
                            "SELECT a.source_item_id
                             FROM placement a
                             LEFT JOIN entity_successor s ON s.entity_id = a.track_id
                             WHERE a.track_id IS NOT NULL
                               AND coalesce(s.successor_id, a.track_id) = ?1
                             ORDER BY a.source_item_id ASC
                             LIMIT ?2",
                        )?;
                        let ids: Vec<i64> = stmt
                            .query_map([canonical_row_id, MAX_ENTITY_SOURCE_ITEMS], |row| {
                                row.get(0)
                            })?
                            .collect::<Result<Vec<_>, _>>()?;
                        let redirected = (row_id != canonical_row_id).then_some(canonical_pid);
                        EntityTarget {
                            canonical_id: redirected,
                            title,
                            artist,
                            source_item_ids: ids,
                        }
                    }
                    OpsEntityKind::Release => {
                        let Some((row_id, canonical_row_id, canonical_pid, title, artist)) =
                            connection
                                .query_row(
                                    "SELECT rel.id, c.id, c.public_id, c.display_title, ac.display_text
                                     FROM release rel
                                     LEFT JOIN entity_successor s ON s.entity_id = rel.id
                                     JOIN release c ON c.id = coalesce(s.successor_id, rel.id)
                                     LEFT JOIN artist_credit ac ON ac.id = c.display_artist_credit_id
                                     WHERE rel.public_id = ?1",
                                    [id.as_bytes().as_slice()],
                                    |row| {
                                        Ok((
                                            row.get::<_, i64>(0)?,
                                            row.get::<_, i64>(1)?,
                                            id_from_column(row, 2)?,
                                            row.get::<_, Option<String>>(3)?,
                                            row.get::<_, Option<String>>(4)?,
                                        ))
                                    },
                                )
                                .optional()?
                        else {
                            return Ok(None);
                        };
                        let mut stmt = connection.prepare(
                            "SELECT a.source_item_id
                             FROM placement a
                             JOIN track ta ON ta.id = a.track_id
                             LEFT JOIN entity_successor s ON s.entity_id = ta.release_id
                             WHERE ta.release_id IS NOT NULL
                               AND coalesce(s.successor_id, ta.release_id) = ?1
                             ORDER BY a.source_item_id ASC
                             LIMIT ?2",
                        )?;
                        let ids: Vec<i64> = stmt
                            .query_map([canonical_row_id, MAX_ENTITY_SOURCE_ITEMS], |row| {
                                row.get(0)
                            })?
                            .collect::<Result<Vec<_>, _>>()?;
                        let redirected = (row_id != canonical_row_id).then_some(canonical_pid);
                        EntityTarget {
                            canonical_id: redirected,
                            title,
                            artist,
                            source_item_ids: ids,
                        }
                    }
                    OpsEntityKind::SourceItem => {
                        let Some(row_id) = connection
                            .query_row(
                                "SELECT id FROM source_item WHERE public_id = ?1",
                                [id.as_bytes().as_slice()],
                                |row| row.get::<_, i64>(0),
                            )
                            .optional()?
                        else {
                            return Ok(None);
                        };
                        EntityTarget {
                            canonical_id: None,
                            title: None,
                            artist: None,
                            source_item_ids: vec![row_id],
                        }
                    }
                    OpsEntityKind::AudioAsset => {
                        let Some(asset_id) = connection
                            .query_row(
                                "SELECT id FROM audio_asset WHERE public_id = ?1",
                                [id.as_bytes().as_slice()],
                                |row| row.get::<_, i64>(0),
                            )
                            .optional()?
                        else {
                            return Ok(None);
                        };
                        let mut stmt = connection.prepare(
                            "SELECT DISTINCT source_item_id
                             FROM source_item_revision
                             WHERE audio_asset_id = ?1
                             ORDER BY source_item_id ASC
                             LIMIT ?2",
                        )?;
                        let ids: Vec<i64> = stmt
                            .query_map([asset_id, MAX_ENTITY_SOURCE_ITEMS], |row| row.get(0))?
                            .collect::<Result<Vec<_>, _>>()?;
                        EntityTarget {
                            canonical_id: None,
                            title: None,
                            artist: None,
                            source_item_ids: ids,
                        }
                    }
                };
                let EntityTarget {
                    canonical_id,
                    title,
                    artist,
                    source_item_ids,
                } = target;

                let mut source_items = Vec::with_capacity(source_item_ids.len());
                for si_id in source_item_ids {
                    if let Some(item) = load_inspected_source_item(
                        connection,
                        si_id,
                        this_server_id,
                        local_roots.as_ref(),
                    )? {
                        source_items.push(item);
                    }
                }

                Ok(Some(EntityProvenance {
                    entity: OpsEntityParams::of(kind, id),
                    canonical: canonical_id.map(|id| OpsEntityParams::of(kind, id)),
                    title,
                    artist,
                    source_items,
                    entity_decisions: Vec::new(),
                }))
            })
        })
    }

    /// Reads a derived `play_event` along with its raw observations, deliveries, and corrections.
    pub fn inspect_play(&self, play_id: Id) -> Result<Option<PlayProvenance>, Error> {
        self.read(move |connection| {
            crate::sqlite::snapshot(connection, |connection| {
                let Some(play_row) = connection
                    .query_row(
                        "SELECT pe.id, l.public_id, l.name,
                                rec.public_id, ta.public_id, si.public_id,
                                rec.display_title, ac.display_text,
                                pe.event_at_utc_ms, pe.time_anchor, pe.clock_basis,
                                pe.zone_name, pe.zone_basis, pe.calendar_basis,
                                pe.evidence_class, pe.ms_played, pe.track_duration_ms,
                                pe.outcome, pe.counts, pe.count_basis,
                                pe.play_rule_version, pe.grouper_version, pe.excluded
                         FROM play_event pe
                         JOIN listener l ON l.id = pe.listener_id
                         LEFT JOIN recording rec ON rec.id = pe.recording_id
                         LEFT JOIN artist_credit ac ON ac.id = rec.display_artist_credit_id
                         LEFT JOIN track ta ON ta.id = pe.track_id
                         LEFT JOIN source_item si ON si.id = pe.source_item_id
                         WHERE pe.public_id = ?1",
                        [play_id.as_bytes().as_slice()],
                        |row| {
                            let rec_pid: Option<Vec<u8>> = row.get(3)?;
                            let app_pid: Option<Vec<u8>> = row.get(4)?;
                            let si_pid: Option<Vec<u8>> = row.get(5)?;
                            Ok((
                                row.get::<_, i64>(0)?,
                                id_from_column(row, 1)?,
                                row.get::<_, String>(2)?,
                                rec_pid.as_deref().and_then(id_from_blob),
                                app_pid.as_deref().and_then(id_from_blob),
                                si_pid.as_deref().and_then(id_from_blob),
                                row.get::<_, Option<String>>(6)?,
                                row.get::<_, Option<String>>(7)?,
                                row.get::<_, Option<i64>>(8)?,
                                row.get::<_, String>(9)?,
                                row.get::<_, String>(10)?,
                                row.get::<_, Option<String>>(11)?,
                                row.get::<_, String>(12)?,
                                row.get::<_, String>(13)?,
                                row.get::<_, String>(14)?,
                                row.get::<_, Option<i64>>(15)?.map(unsigned),
                                row.get::<_, Option<i64>>(16)?.map(unsigned),
                                row.get::<_, String>(17)?,
                                row.get::<_, i64>(18)? != 0,
                                row.get::<_, String>(19)?,
                                unsigned_u32(row.get(20)?),
                                unsigned_u32(row.get(21)?),
                                row.get::<_, i64>(22)? != 0,
                            ))
                        },
                    )
                    .optional()?
                else {
                    return Ok(None);
                };

                let (
                    play_row_id,
                    listener_id,
                    listener_name,
                    recording_id,
                    appearance_id,
                    source_item_id,
                    title,
                    artist,
                    event_at_utc_ms,
                    time_anchor,
                    clock_basis,
                    zone_name,
                    zone_basis,
                    calendar_basis,
                    evidence_class,
                    ms_played,
                    track_duration_ms,
                    outcome,
                    counts,
                    count_basis,
                    play_rule_version,
                    grouper_version,
                    excluded,
                ) = play_row;

                let observations = {
                    let mut stmt = connection.prepare(
                        "SELECT ho.id, e.name, e.kind, ho.kind, peo.role, peo.joined_by,
                                ho.external_key, ho.captured_at_utc_ms, ho.received_at_utc_ms,
                                ho.clock_skew_ms, ho.record
                         FROM play_event_observation peo
                         JOIN history_observation ho ON ho.id = peo.observation_id
                         JOIN history_endpoint e ON e.id = ho.endpoint_id
                         WHERE peo.play_event_id = ?1
                         ORDER BY CASE peo.role WHEN 'primary' THEN 0 ELSE 1 END, ho.id ASC
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map([play_row_id, MAX_PROVENANCE_CHILDREN], |row| {
                        let source_key: Vec<u8> = row.get(6)?;
                        let kind: String = row.get(3)?;
                        let payload_json: String = row.get(10)?;
                        let said: Said = match kind.as_str() {
                            "listen" | "import" | "stream_import" => {
                                serde_json::from_str(&payload_json).unwrap_or_default()
                            }
                            _ => Said::default(),
                        };
                        Ok(InspectedObservation {
                            id: row.get(0)?,
                            endpoint_name: row.get(1)?,
                            endpoint_kind: row.get(2)?,
                            kind,
                            role: row.get(4)?,
                            joined_by: row.get(5)?,
                            source_key: format_key(&source_key),
                            captured_at_utc_ms: row.get(7)?,
                            received_at_utc_ms: row.get(8)?,
                            clock_skew_ms: row.get(9)?,
                            ms_played: said.ms_played.map(unsigned),
                            end_reason: said.end_reason,
                            artist: said.artist,
                            title: said.title,
                            album: said.album,
                            payload: parse_json_or_string(&payload_json),
                        })
                    })?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };

                let deliveries = {
                    let mut stmt = connection.prepare(
                        "SELECT d.id, d.observation_id, e.name, d.state, d.sent_timestamp_s,
                                d.artist, d.title, d.album, d.accepted_artist, d.accepted_title,
                                d.ignored_code, d.detail, d.attempts, d.next_attempt_at_ms, d.updated_at_ms
                         FROM history_delivery d
                         JOIN history_endpoint e ON e.id = d.endpoint_id
                         WHERE d.observation_id IN (
                             SELECT observation_id FROM play_event_observation WHERE play_event_id = ?1
                         )
                         ORDER BY d.id ASC
                         LIMIT ?2",
                    )?;
                    let rows =
                        stmt.query_map([play_row_id, MAX_PROVENANCE_CHILDREN], map_delivery_row)?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };

                let corrections = {
                    let mut stmt = connection.prepare(
                        "SELECT DISTINCT oc.observation_id, oc.verb, oc.note, ct.target_observation_id,
                                rec.public_id, ho.received_at_utc_ms, oc.actor_session_uuid
                         FROM history_adjustment oc
                         JOIN history_observation ho ON ho.id = oc.observation_id
                         LEFT JOIN history_adjustment_target ct
                           ON ct.adjustment_id = oc.observation_id
                          AND ct.target_observation_id IN (
                              SELECT observation_id FROM play_event_observation WHERE play_event_id = ?1
                          )
                         LEFT JOIN recording rec ON rec.id = oc.recording_id
                         WHERE ct.adjustment_id IS NOT NULL
                            OR (
                                oc.target_endpoint_id IS NOT NULL
                                AND EXISTS (
                                    SELECT 1
                                    FROM play_event_observation peo
                                    JOIN play_event target_pe ON target_pe.id = peo.play_event_id
                                    JOIN history_observation target_ho
                                      ON target_ho.id = peo.observation_id
                                    WHERE peo.play_event_id = ?1
                                      AND target_ho.endpoint_id = oc.target_endpoint_id
                                      AND target_ho.kind
                                          IN ('listen', 'import', 'stream_import', 'device_log')
                                      AND (oc.source_item_id IS NULL
                                           OR target_ho.source_item_id = oc.source_item_id)
                                      AND (
                                          oc.target_from_utc_ms IS NULL
                                          OR iif(target_ho.kind = 'device_log',
                                                 target_pe.event_at_utc_ms,
                                                 target_ho.played_at_ms) >= oc.target_from_utc_ms
                                      )
                                      AND (
                                          oc.target_to_utc_ms IS NULL
                                          OR iif(target_ho.kind = 'device_log',
                                                 target_pe.event_at_utc_ms,
                                                 target_ho.played_at_ms) < oc.target_to_utc_ms
                                      )
                                )
                            )
                         ORDER BY oc.observation_id ASC
                         LIMIT ?2",
                    )?;
                    let rows = stmt.query_map([play_row_id, MAX_PROVENANCE_CHILDREN], |row| {
                        let rec_pid: Option<Vec<u8>> = row.get(4)?;
                        let session_pid: Option<Vec<u8>> = row.get(6)?;
                        Ok(InspectedPlayCorrection {
                            observation_id: row.get(0)?,
                            verb: row.get(1)?,
                            note: row.get(2)?,
                            target_observation_id: row.get(3)?,
                            recording_id: rec_pid.as_deref().and_then(id_from_blob).map(Into::into),
                            actor_session_id: session_pid
                                .as_deref()
                                .and_then(id_from_blob)
                                .map(Into::into),
                            created_at_ms: row.get(5)?,
                        })
                    })?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };

                Ok(Some(PlayProvenance {
                    play_id: play_id.into(),
                    listener_id: listener_id.into(),
                    listener_name,
                    recording_id: recording_id.map(Into::into),
                    track_id: appearance_id.map(Into::into),
                    source_item_id: source_item_id.map(Into::into),
                    title,
                    artist,
                    event_at_utc_ms,
                    time_anchor,
                    clock_basis,
                    zone_name,
                    zone_basis,
                    calendar_basis,
                    evidence_class,
                    ms_played,
                    track_duration_ms,
                    outcome,
                    counts,
                    count_basis,
                    play_rule_version,
                    grouper_version,
                    excluded,
                    observations,
                    deliveries,
                    corrections,
                }))
            })
        })
    }
}

fn map_delivery_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<InspectedDelivery> {
    Ok(InspectedDelivery {
        id: row.get(0)?,
        observation_id: row.get(1)?,
        endpoint_name: row.get(2)?,
        state: row.get(3)?,
        sent_timestamp_s: row.get(4)?,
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
    let Some((
        public_id,
        source_name,
        source_kind,
        item_kind,
        server_id,
        server_name,
        root_name,
        rel_path,
        current_revision_id,
        size_bytes,
        mtime_ms,
        missing_since_ms,
        retired_at_ms,
        first_seen_at_ms,
    )) = connection
        .query_row(
            "SELECT si.public_id, src.name, src.kind, si.item_kind,
                    srv.public_id, srv.name, lr.name, si.provider_key,
                    si.current_revision_id, si.size_bytes, si.mtime_ms,
                    si.missing_since_ms, si.retired_at_ms, si.first_seen_at_ms
             FROM source_item si
             JOIN source src ON src.id = si.source_instance_id
             LEFT JOIN source lr ON lr.id = src.root_id
             LEFT JOIN server srv ON srv.id = lr.server_id
             WHERE si.id = ?1",
            [si_id],
            |row| {
                let srv_pid: Option<Vec<u8>> = row.get(4)?;
                Ok((
                    id_from_column(row, 0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    srv_pid.as_deref().and_then(id_from_blob),
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                    row.get::<_, Option<i64>>(9)?.map(unsigned),
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, Option<i64>>(11)?,
                    row.get::<_, Option<i64>>(12)?,
                    row.get::<_, i64>(13)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(None);
    };

    let abs_path = match (local_roots, server_id, root_name.as_deref()) {
        (Some(roots), Some(srv), Some(root)) if srv == this_server_id => {
            roots.get(root).map(|base| {
                Path::new(base)
                    .join(&rel_path)
                    .to_string_lossy()
                    .into_owned()
            })
        }
        _ => None,
    };

    let revisions = {
        let mut stmt = connection.prepare(
            "SELECT r.revision_no, r.observed_at_ms, r.payload_hash, aa.public_id
             FROM source_item_revision r
             LEFT JOIN audio_asset aa ON aa.id = r.audio_asset_id
             WHERE r.source_item_id = ?1
             ORDER BY r.revision_no DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map([si_id, MAX_PROVENANCE_CHILDREN], |row| {
            let payload_hash: Vec<u8> = row.get(2)?;
            let asset_pid: Option<Vec<u8>> = row.get(3)?;
            Ok(InspectedSourceRevision {
                revision_no: unsigned_u32(row.get(0)?),
                observed_at_ms: row.get(1)?,
                payload_hash: hex::encode(&payload_hash),
                audio_asset_id: asset_pid.as_deref().and_then(id_from_blob).map(Into::into),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    let audio_asset = if let Some(rev_id) = current_revision_id {
        connection
            .query_row(
                "SELECT aa.public_id, aa.hash_scheme, aa.audio_hash, aa.flac_md5,
                        aa.codec, aa.sample_rate_hz, aa.channel_layout, aa.bit_depth,
                        aa.bitrate_kbps, aa.lossless, aa.duration_ms
                 FROM source_item_revision r
                 JOIN audio_asset aa ON aa.id = r.audio_asset_id
                 WHERE r.id = ?1",
                [rev_id],
                |row| {
                    let audio_hash: Vec<u8> = row.get(2)?;
                    let flac_md5: Option<Vec<u8>> = row.get(3)?;
                    Ok(InspectedAudioAsset {
                        audio_asset_id: (id_from_column(row, 0)?).into(),
                        hash_scheme: unsigned_u32(row.get(1)?),
                        audio_hash: hex::encode(&audio_hash),
                        flac_md5: flac_md5.as_deref().map(hex::encode),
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
            .optional()?
    } else {
        None
    };

    let (identifier_claims, metadata_claims) = if let Some(rev_id) = current_revision_id {
        let mut claims = crate::resolver_task::claims_for_revision(connection, rev_id)?;
        claims.sort_by(|a, b| {
            a.scope
                .as_str()
                .cmp(b.scope.as_str())
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.ordinal.cmp(&b.ordinal))
        });
        let limit = usize::try_from(MAX_PROVENANCE_CHILDREN).unwrap_or(usize::MAX);
        let mut id_claims = Vec::new();
        let mut meta_claims = Vec::new();
        for claim in claims {
            if claim.identifier {
                if id_claims.len() < limit {
                    id_claims.push(InspectedIdentifierClaim {
                        scope: claim.scope.as_str().to_owned(),
                        namespace: claim.name,
                        value: claim.value,
                        source: claim.source.as_str().to_owned(),
                    });
                }
            } else if meta_claims.len() < limit {
                meta_claims.push(InspectedMetadataClaim {
                    scope: claim.scope.as_str().to_owned(),
                    field: claim.name,
                    value: claim.value,
                    source: claim.source.as_str().to_owned(),
                });
            }
        }
        (id_claims, meta_claims)
    } else {
        (Vec::new(), Vec::new())
    };

    let exclusions = {
        let mut stmt = connection.prepare(
            "SELECT d.id, rec.public_id, coalesce(d.actor_kind, d.decision_origin),
                    json_extract(d.record, '$.reason'), d.decided_at_ms, d.actor_session_uuid
             FROM curation_decision d
             JOIN recording rec
               ON rec.id = CAST(json_extract(d.record, '$.recordingId') AS INTEGER)
             WHERE d.kind = 'exclude'
               AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
               AND CAST(json_extract(d.record, '$.sourceItemId') AS INTEGER) = ?1
             ORDER BY d.id DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map([si_id, MAX_PROVENANCE_CHILDREN], |row| {
            let session_pid: Option<Vec<u8>> = row.get(5)?;
            Ok(InspectedIdentityExclusion {
                id: row.get(0)?,
                recording_id: (id_from_column(row, 1)?).into(),
                actor_kind: row.get(2)?,
                actor_session_id: session_pid
                    .as_deref()
                    .and_then(id_from_blob)
                    .map(Into::into),
                reason: row.get(3)?,
                created_at_ms: row.get(4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    Ok(Some(InspectedSourceItem {
        source_item_id: public_id.into(),
        source_name,
        source_kind,
        item_kind,
        server_id: server_id.map(Into::into),
        server_name,
        root_name,
        rel_path,
        abs_path,
        size_bytes,
        mtime_ms,
        missing_since_ms,
        retired_at_ms,
        first_seen_at_ms,
        audio_asset,
        revisions,
        identifier_claims,
        metadata_claims,
        assignments: Vec::new(),
        decisions: Vec::new(),
        exclusions,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ritornel_contract::{OpsDb, OpsTableParams};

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
                .ops_table(&OpsTableParams {
                    db: OpsDb::Library,
                    table: hidden.to_owned(),
                    offset: 0,
                    limit: None,
                    order: None,
                    column: None,
                    equals: None,
                })
                .unwrap_err();
            assert!(
                matches!(err, InspectTableError::NotFound(_)),
                "{hidden}: {err:?}"
            );
        }
    }

    #[test]
    fn exclusions_identify_actor_session() {
        let scratch = crate::testing::Scratch::new();
        let path = crate::testing::imported(scratch.path(), crate::testing::library_at_schema_nine);
        let clock = Arc::new(crate::testing::FixedClock::at(1_794_780_000_000));
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
                    record, withdraws_id, decided_at_ms, rev)
                 VALUES (X'66666666666666666666666666666666', 'exclude', 'actor', 'server',
                         X'7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c',
                         json_object('sourceItemId', 1, 'recordingId', 2 * 8 + 2, 'reason', NULL),
                         NULL, 1, 7);",
            )
            .unwrap();
        drop(connection);
        let server = Id::from_bytes([0x01; 16]);
        let library = LibraryStore::open(&path, server, clock, Arc::new(OsEntropy)).unwrap();
        let inspected = library
            .inspect_entity(
                OpsEntityKind::Recording,
                Id::from_bytes([0x41; 16]),
                server,
                None,
            )
            .unwrap()
            .unwrap();
        let linked = Some(Id::from_bytes([0x7c; 16]));
        let item = inspected
            .source_items
            .iter()
            .find(|item| item.source_item_id == (Id::from_bytes([0x91; 16])).into())
            .unwrap();
        let exclusions: Vec<_> = item
            .exclusions
            .iter()
            .map(|one| (one.actor_kind.as_str(), one.actor_session_id.map(Id::from)))
            .collect();
        assert_eq!(exclusions, [("server", linked), ("agent", None)]);
        assert!(item.assignments.is_empty());
        assert!(item.decisions.is_empty());

        // The rows themselves, as `ops.table` shows them.
        let page = library
            .ops_table(&OpsTableParams {
                db: OpsDb::Library,
                table: "curation_decision".to_owned(),
                offset: 0,
                limit: None,
                order: None,
                column: Some("actor_kind".to_owned()),
                equals: Some("server".to_owned()),
            })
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

        // backup.last and backup.failed in server_setting carry paths and are redacted without folders:manage.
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
        for row in &settings.rows {
            if row[key_idx].as_str() == Some("backup.last") {
                saw_last = true;
                assert_eq!(row[val_idx], Value::Null);
            }
            if row[key_idx].as_str() == Some("backup.failed") {
                saw_failed = true;
                assert_eq!(row[val_idx], Value::Null);
            }
        }
        assert!(saw_last && saw_failed);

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
}
