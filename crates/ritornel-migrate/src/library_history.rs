//! A `v0.1` library's listening history, from the detail table each kind of
//! observation had into the record `v0.2` keeps on the observation itself.
//! See "Observation records" in docs/internals/history.md.
//!
//! Every observation keeps its row ID, its key and its clocks. A listen's
//! and a correction's record is the payload they were stored with, and a
//! listen's must agree with its detail row in every field. A scrobble's is
//! what its detail row said, and the reply it came in is kept apart, packed.
//! A stream's is what its detail rows said, with its track from its payload,
//! written from its type, so that nothing an archive holds but the fields
//! that type names, such as who streamed, rides along. A log line's and a
//! counter play's are their payloads with what their detail rows said. Each
//! record is read back as its kind's type before it is written.

use ritornel_contract::{Id, SpotifyStream};
use ritornel_store::history_record::{
    CorrectionRecord, CounterRecord, LineRecord, ListenRecord, RECORD_VERSION, ScrobbleRecord,
    pack_raw,
};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, Transaction};
use serde_json::{Map, json};

use crate::{Error, refused};

/// The tables this module fills, which the copy of the rest leaves alone.
pub(crate) const TABLES: [&str; 7] = [
    "device_counter_snapshot",
    "device_read",
    "history_adjustment",
    "history_adjustment_target",
    "history_observation",
    "history_observation_raw",
    "import_run_stream",
];

/// The columns every observation keeps as they were.
const KEPT: &str = "id, endpoint_id, source_key, source_item_id, listener_id, captured_at_utc_ms,
    received_at_utc_ms, sent_at_utc_ms, sent_mono_ms, sent_boot_id, clock_skew_ms, zone_name,
    zone_basis, utc_offset_minutes, local_date, local_hour, rev";

/// How many of [`KEPT`] there are.
const KEPT_COUNT: usize = 17;

/// Deterministic 16-byte group UUID for one legacy `device_log_read` row.
fn legacy_read_group_uuid(read_id: i64) -> [u8; 16] {
    let mut hash = blake3::Hasher::new();
    hash.update(b"ritornel-v01-device-log-read");
    hash.update(&read_id.to_le_bytes());
    let mut uuid = [0_u8; 16];
    uuid.copy_from_slice(&hash.finalize().as_bytes()[..16]);
    uuid
}

fn device_reads(transaction: &Transaction<'_>) -> Result<i64, Error> {
    transaction.create_scalar_function(
        "legacy_read_group_uuid",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| Ok(legacy_read_group_uuid(ctx.get::<i64>(0)?)),
    )?;
    let log_fill = transaction.execute_batch(
        "WITH log_max AS (SELECT coalesce(max(id), 0) AS m FROM v01.device_log_read),
              segs AS (
                SELECT r.id AS read_id, r.endpoint_id, r.log_name, r.generation, r.file_hash,
                       r.file_bytes, r.read_at_ms, r.host_server_id, r.device_clock_ms,
                       r.host_clock_ms, r.host_zone, r.rev AS read_rev, s.id AS seg_id,
                       s.rev AS seg_rev, s.byte_offset, s.bytes,
                       max(coalesce(s.rev <> r.rev, 0)) OVER (PARTITION BY r.id) AS split_header,
                       row_number() OVER (PARTITION BY r.id ORDER BY s.byte_offset, s.id) AS rn
                FROM v01.device_log_read r LEFT JOIN v01.device_log_segment s
                  ON s.read_id = r.id AND s.endpoint_id = r.endpoint_id
                 AND s.log_name = r.log_name AND s.generation = r.generation
              ),
              log_segs AS (
                SELECT read_id, endpoint_id, log_name, generation, file_hash, file_bytes,
                       read_at_ms, host_server_id, device_clock_ms, host_clock_ms, host_zone,
                       read_rev AS rev, CAST(NULL AS INTEGER) AS byte_offset,
                       CAST(NULL AS INTEGER) AS bytes, 0 AS ordinal, CAST(NULL AS INTEGER) AS seg_id
                FROM segs WHERE split_header = 1 GROUP BY read_id
                UNION ALL
                SELECT read_id, endpoint_id, log_name, generation, file_hash, file_bytes,
                       read_at_ms, host_server_id, device_clock_ms, host_clock_ms, host_zone,
                       coalesce(seg_rev, read_rev), byte_offset, bytes,
                       CASE WHEN split_header = 1 THEN rn ELSE rn - 1 END, seg_id
                FROM segs
              ),
              extra_segs AS (
                SELECT read_id, seg_id,
                       (SELECT m FROM log_max) + row_number() OVER (ORDER BY read_id, ordinal)
                         AS extra_id
                FROM log_segs WHERE ordinal > 0
              )
         INSERT INTO main.device_read
           (id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
            file_hash, file_bytes, byte_offset, bytes, read_at_ms, host_server_id,
            device_clock_ms, host_clock_ms, host_zone, rev)
         SELECT coalesce(e.extra_id, l.read_id), 'log', l.endpoint_id,
                legacy_read_group_uuid(l.read_id), l.ordinal, l.log_name, l.generation,
                l.file_hash, l.file_bytes, l.byte_offset, l.bytes, l.read_at_ms,
                l.host_server_id, l.device_clock_ms, l.host_clock_ms, l.host_zone, l.rev
         FROM log_segs l LEFT JOIN extra_segs e ON e.read_id = l.read_id AND e.seg_id = l.seg_id;",
    );
    let _ = transaction.remove_function("legacy_read_group_uuid", 1);
    log_fill?;
    let counter_offset: i64 = transaction.query_row(
        "SELECT coalesce(max(id), 0) FROM main.device_read",
        [],
        |r| r.get(0),
    )?;
    transaction.execute(
        "INSERT INTO main.device_read
           (id, kind, endpoint_id, read_at_ms, host_server_id, rev)
         SELECT ?1 + id, 'counter', endpoint_id, read_at_ms, host_server_id, rev
         FROM v01.device_counter_read",
        [counter_offset],
    )?;
    transaction.execute(
        "INSERT INTO main.device_counter_snapshot
           (id, endpoint_id, read_id, device_object_id, object_key, kind, at_ms,
            play_count, rating, rev)
         SELECT id, endpoint_id, CASE WHEN read_id IS NOT NULL THEN read_id + ?1 END,
                sync_object_id, object_key, kind, at_ms, play_count, rating, rev
         FROM v01.device_counter_snapshot",
        [counter_offset],
    )?;
    Ok(counter_offset)
}

/// Refuses a `v0.1` library whose `stream_device` names a run that did not
/// record that stream observation, before any staging writes occur.
pub(crate) fn check_stream_devices(v01: &Connection) -> Result<(), Error> {
    let unlinked: bool = v01.query_row(
        "SELECT EXISTS (SELECT 1 FROM stream_device d WHERE NOT EXISTS (
           SELECT 1 FROM import_run_stream s
           WHERE s.run_id = d.run_id AND s.observation_id = d.observation_id))",
        [],
        |row| row.get(0),
    )?;
    if unlinked {
        return Err(refused(
            "a stream's device names a run that did not read it",
        ));
    }
    Ok(())
}

/// Fills [`TABLES`] from the attached `v01`.
pub(crate) fn take(transaction: &Transaction<'_>) -> Result<(), Error> {
    let counter_offset = device_reads(transaction)?;
    observations(transaction, counter_offset)?;
    transaction.execute_batch(
        "INSERT INTO main.history_adjustment
           (observation_id, verb, set_listener_id, target_endpoint_id, target_from_ms,
            target_to_ms, clock_offset_ms, recording_id, track_id, source_item_id,
            note, actor_session_uuid, rev)
         SELECT c.observation_id, c.verb, c.set_listener_id, c.target_endpoint_id,
                c.target_from_utc_ms, c.target_to_utc_ms, c.clock_offset_ms, r.recording_id,
                r.appearance_id, r.source_item_id, c.note, c.actor_session_pid, c.rev
         FROM v01.observation_correction c
         LEFT JOIN v01.correction_recording r ON r.correction_id = c.observation_id;

         INSERT INTO main.history_adjustment_target
           (id, adjustment_id, target_observation_id, rev)
         SELECT id, correction_id, target_observation_id, rev FROM v01.correction_target;

         INSERT INTO main.import_run_stream
           (run_id, observation_id, platform, device_kind, via, rev)
         SELECT s.run_id, s.observation_id, d.platform, d.device_kind, d.via, s.rev
         FROM v01.import_run_stream s
         LEFT JOIN v01.stream_device d
           ON d.observation_id = s.observation_id AND d.run_id = s.run_id;",
    )?;
    Ok(())
}

/// What an observation's detail row adds to it.
struct Detail {
    kind: &'static str,
    played_at_ms: Option<i64>,
    continues: Option<Vec<u8>>,
    device_read: Option<i64>,
    sync_object: Option<i64>,
    device_ended_at_ms: Option<i64>,
    host_zone: Option<String>,
    record: String,
    raw: Option<Vec<u8>>,
}

fn observations(transaction: &Transaction<'_>, counter_offset: i64) -> Result<(), Error> {
    let kept: String = KEPT
        .split(',')
        .map(|column| format!("o.{}", column.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    let mut read = transaction.prepare(&format!(
        "SELECT {kept}, o.kind, o.payload_json,
                l.started_at_utc_ms, l.continues_source_key,
                i.played_at_utc_ms, i.artist, i.album, i.title, i.artist_mbid, i.album_mbid,
                i.track_mbid, s.observation_id IS NOT NULL,
                d.read_id, d.log_name, d.generation, d.byte_offset, d.line_order,
                d.device_ended_at, d.position_ms, d.track_length_ms, d.device_path,
                d.sync_object_id, d.possible_repeat,
                c.read_id, c.snapshot_id, c.sync_object_id, c.object_key, c.play_ordinal,
                c.not_before_ms, c.not_after_ms,
                s.ended_at_utc_ms, s.ms_played, s.reason_start, s.reason_end, s.shuffle,
                s.skipped, s.offline, s.offline_timestamp, s.incognito,
                e.public_id
         FROM v01.history_observation o
         JOIN v01.history_endpoint e ON e.id = o.endpoint_id
         LEFT JOIN v01.observation_listen l ON l.observation_id = o.id
         LEFT JOIN v01.observation_import i ON i.observation_id = o.id
         LEFT JOIN v01.observation_import_stream s ON s.observation_id = o.id
         LEFT JOIN v01.observation_device_log d ON d.observation_id = o.id
         LEFT JOIN v01.observation_device_counter c ON c.observation_id = o.id
         ORDER BY o.id"
    ))?;
    let into = KEPT
        .replace("source_key", "external_key")
        .replace("_utc_ms", "_ms")
        .replace("local_date", "local_date_ymd");
    let mut write = transaction.prepare(&format!(
        "INSERT INTO main.history_observation
           ({into}, public_uuid, kind, played_at_ms, continues_external_key, device_read_id,
            device_object_id, device_ended_at_ms, host_zone, ingested_at_revision,
            record_version, record)
         VALUES ({})",
        (1..=KEPT_COUNT + 11)
            .map(|at| format!("?{at}"))
            .collect::<Vec<_>>()
            .join(", ")
    ))?;
    let mut raw = transaction.prepare(
        "INSERT INTO main.history_observation_raw (observation_id, raw_zstd, rev)
         VALUES (?1, ?2, ?3)",
    )?;
    let mut rows = read.query([])?;
    while let Some(row) = rows.next()? {
        let mut values = (0..KEPT_COUNT)
            .map(|at| row.get::<_, Value>(at))
            .collect::<Result<Vec<_>, _>>()?;
        let detail = detail(transaction, row, counter_offset)?;
        let (id, rev) = (row.get::<_, i64>(0)?, row.get::<_, i64>(KEPT_COUNT - 1)?);
        let ep_uuid: [u8; 16] = row.get(KEPT_COUNT + 39)?;
        let ext_key: Vec<u8> = row.get(2)?;
        let obs_uuid = ritornel_store::observation_uuid(ep_uuid, &ext_key);
        values.extend([
            Value::from(obs_uuid.to_vec()),
            Value::from(detail.kind.to_owned()),
            Value::from(detail.played_at_ms),
            Value::from(detail.continues),
            Value::from(detail.device_read),
            Value::from(detail.sync_object),
            Value::from(detail.device_ended_at_ms),
            Value::from(detail.host_zone),
            Value::from(rev),
            Value::from(RECORD_VERSION),
            Value::from(detail.record),
        ]);
        write.execute(rusqlite::params_from_iter(values))?;
        if let Some(packed) = detail.raw {
            raw.execute(rusqlite::params![id, packed, rev])?;
        }
    }
    Ok(())
}

/// The detail of the observation `row` reads, by what its detail row was.
fn detail(
    transaction: &Transaction<'_>,
    row: &Row<'_>,
    counter_offset: i64,
) -> Result<Detail, Error> {
    let at = KEPT_COUNT;
    let id: i64 = row.get(0)?;
    let kind: String = row.get(at)?;
    let payload: String = row.get(at + 1)?;
    let mut detail = Detail {
        kind: "correction",
        played_at_ms: None,
        continues: None,
        device_read: None,
        sync_object: None,
        device_ended_at_ms: None,
        host_zone: None,
        record: payload.clone(),
        raw: None,
    };
    let unreadable =
        |what: &str| refused(format!("observation {id} has a {what} that cannot be read"));
    let damaged = |what: &str| {
        refused(format!(
            "{what} {id} says other than its record: the library is damaged"
        ))
    };
    match kind.as_str() {
        "listen" => {
            let record: ListenRecord =
                serde_json::from_str(&payload).map_err(|_| unreadable("listen"))?;
            if !listen_agrees(transaction, id, &record)? {
                return Err(damaged("listen"));
            }
            detail.kind = "capture";
            detail.played_at_ms = row.get(at + 2)?;
            detail.continues = row.get(at + 3)?;
        }
        "import" if row.get(at + 11)? => {
            let said: Map<String, serde_json::Value> =
                serde_json::from_str(&payload).map_err(|_| unreadable("stream"))?;
            let track = said.get("trackUri").and_then(serde_json::Value::as_str);
            let stream = SpotifyStream {
                ended_at: row.get(at + 30)?,
                ms_played: row.get(at + 31)?,
                track_uri: track.ok_or_else(|| damaged("stream"))?.to_owned(),
                title: row.get(at + 7)?,
                artist: row.get(at + 5)?,
                album: row.get(at + 6)?,
                reason_start: row.get(at + 32)?,
                reason_end: row.get(at + 33)?,
                shuffle: row.get(at + 34)?,
                skipped: row.get(at + 35)?,
                offline: row.get(at + 36)?,
                offline_timestamp: row.get(at + 37)?,
                incognito: row.get(at + 38)?,
                platform: None,
                hardware_kind: None,
                via: None,
            };
            // The payload was written from the same stream as the rows: a
            // field the rows leave out, it leaves out or holds null.
            let kept = serde_json::to_value(&stream).map_err(std::io::Error::from)?;
            let left_out = [
                "album",
                "reasonStart",
                "reasonEnd",
                "shuffle",
                "skipped",
                "offline",
                "offlineTimestamp",
                "incognito",
            ];
            let agrees = kept.as_object().is_some_and(|kept| {
                kept.iter().all(|(key, value)| said.get(key) == Some(value))
                    && left_out.iter().all(|key| {
                        kept.contains_key(*key)
                            || said.get(*key).is_none_or(serde_json::Value::is_null)
                    })
            });
            if !agrees {
                return Err(damaged("stream"));
            }
            detail.kind = "stream_import";
            detail.played_at_ms = row.get(at + 4)?;
            detail.record = serde_json::to_string(&stream).map_err(std::io::Error::from)?;
        }
        "import" => {
            let scrobble = ScrobbleRecord {
                played_at_ms: row.get(at + 4)?,
                artist: row.get(at + 5)?,
                album: row.get(at + 6)?,
                title: row.get(at + 7)?,
                artist_mbid: row.get(at + 8)?,
                album_mbid: row.get(at + 9)?,
                track_mbid: row.get(at + 10)?,
            };
            detail.kind = "scrobble_import";
            detail.played_at_ms = Some(scrobble.played_at_ms);
            detail.record = serde_json::to_string(&scrobble).map_err(std::io::Error::from)?;
            detail.raw = Some(pack_raw(payload.as_bytes())?);
        }
        "device_log" if row.get::<_, Option<i64>>(at + 12)?.is_some() => {
            let said: Map<String, serde_json::Value> =
                serde_json::from_str(&payload).map_err(|_| unreadable("log line"))?;
            let line = match said.get("line") {
                None => json!(""),
                Some(line @ serde_json::Value::String(_)) => line.clone(),
                Some(_) => {
                    return Err(refused(format!(
                        "log line {id} holds a line that is not text"
                    )));
                }
            };
            let ended_at: Option<i64> = row.get(at + 17)?;
            detail.kind = "device_log";
            detail.played_at_ms = ended_at.and_then(|wall_s| wall_s.checked_mul(1000));
            detail.device_ended_at_ms = detail.played_at_ms;
            detail.device_read = row.get(at + 12)?;
            detail.sync_object = row.get(at + 21)?;
            if let Some(object_id) = detail.sync_object {
                let endpoint_id: i64 = row.get(1)?;
                let source_item_id: Option<i64> = row.get(3)?;
                let object_row: Option<(Option<i64>, i64)> = transaction
                    .prepare_cached(
                        "SELECT so.source_item_id, st.endpoint_id
                         FROM v01.sync_object so
                         JOIN v01.sync_target st ON st.id = so.target_id
                         WHERE so.id = ?1",
                    )?
                    .query_row([object_id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                if source_item_id.is_none() || object_row != Some((source_item_id, endpoint_id)) {
                    return Err(damaged("device_log"));
                }
            }
            detail.host_zone = said
                .get("hostZone")
                .and_then(serde_json::Value::as_str)
                .filter(|zone| !zone.is_empty())
                .map(str::to_owned);
            let mut record: Map<String, serde_json::Value> = [
                ("log", json!(row.get::<_, String>(at + 13)?)),
                ("generation", json!(row.get::<_, i64>(at + 14)?)),
                ("offset", json!(row.get::<_, i64>(at + 15)?)),
                ("line", line),
                ("order", json!(row.get::<_, i64>(at + 16)?)),
                ("path", json!(row.get::<_, String>(at + 20)?)),
                ("possibleRepeat", json!(row.get::<_, bool>(at + 22)?)),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
            for (key, column) in [
                ("endedAt", at + 17),
                ("positionMs", at + 18),
                ("trackLengthMs", at + 19),
            ] {
                if let Some(value) = row.get::<_, Option<i64>>(column)? {
                    record.insert(key.to_owned(), json!(value));
                }
            }
            detail.record = serde_json::Value::Object(record).to_string();
        }
        "device_log" => {
            let mut record: Map<String, serde_json::Value> =
                serde_json::from_str(&payload).map_err(|_| unreadable("counter play"))?;
            let mapped_read = row.get::<_, i64>(at + 23)? + counter_offset;
            record.insert("readId".to_owned(), json!(mapped_read));
            for (key, column) in [
                ("snapshotId", at + 24),
                ("playOrdinal", at + 27),
                ("notBeforeMs", at + 28),
                ("notAfterMs", at + 29),
            ] {
                record.insert(key.to_owned(), json!(row.get::<_, i64>(column)?));
            }
            record.insert(
                "objectKey".to_owned(),
                json!(row.get::<_, String>(at + 26)?),
            );
            detail.kind = "device_counter";
            detail.device_read = Some(mapped_read);
            detail.sync_object = Some(row.get(at + 25)?);
            detail.record = serde_json::Value::Object(record).to_string();
        }
        "correction" => {}
        other => {
            return Err(refused(format!(
                "observation {id} is of a kind no library had: {other}"
            )));
        }
    }
    // Every record is read back as what derives from it reads it.
    let read = match detail.kind {
        "capture" => serde_json::from_str::<ListenRecord>(&detail.record).map(drop),
        "scrobble_import" => serde_json::from_str::<ScrobbleRecord>(&detail.record).map(drop),
        "stream_import" => serde_json::from_str::<SpotifyStream>(&detail.record).map(drop),
        "device_log" => serde_json::from_str::<LineRecord>(&detail.record).map(drop),
        "device_counter" => serde_json::from_str::<CounterRecord>(&detail.record).map(drop),
        _ => serde_json::from_str::<CorrectionRecord>(&detail.record).map(drop),
    };
    read.map_err(|error| refused(format!("observation {id} makes a record unread: {error}")))?;
    Ok(detail)
}

/// Whether listen `id` has a detail row, and it says what `record` does in
/// every field it holds, the track and the copy it names among them.
fn listen_agrees(
    transaction: &Transaction<'_>,
    id: i64,
    record: &ListenRecord,
) -> Result<bool, Error> {
    let id_of = |id: Option<Id>| Value::from(id.map(|id| id.as_bytes().to_vec()));
    let ranges = serde_json::to_string(&record.heard_ranges).map_err(std::io::Error::from)?;
    let said = vec![
        id_of(Some(record.played_on_server)),
        id_of(record.actor_session),
        Value::from(record.source_revision),
        Value::from(record.copy_kind.clone()),
        Value::from(record.started_at_ms),
        Value::from(record.ended_at_ms),
        Value::from(record.started_mono_ms),
        Value::from(record.ended_mono_ms),
        id_of(Some(record.boot)),
        Value::from(record.start_reason.clone()),
        id_of(record.continues),
        Value::from(record.start_position_ms),
        Value::from(record.end_position_ms),
        Value::from(record.max_position_ms),
        Value::from(record.track_duration_ms),
        Value::from(record.ms_played),
        Value::from(ranges),
        Value::from(record.heard_ranges_approximate),
        Value::from(record.seek_count),
        Value::from(record.pause_count),
        Value::from(record.end_reason.clone()),
        Value::from(record.context_kind.clone()),
        id_of(record.context_ref),
        Value::from(record.shuffle),
        Value::from(record.device_kind.map(|kind| kind.as_str().to_owned())),
        Value::from(record.via.map(|via| via.as_str().to_owned())),
        Value::from(true),
        Value::from(true),
    ];
    let typed: Option<Vec<Value>> = transaction
        .prepare_cached(
            "SELECT s.public_id, l.actor_session_pid, l.source_revision_no, l.copy_kind,
                    l.started_at_utc_ms, l.ended_at_utc_ms, l.started_mono_ms, l.ended_mono_ms,
                    l.boot_id, l.start_reason, l.continues_source_key, l.start_position_ms,
                    l.end_position_ms, l.max_position_ms, l.track_duration_ms, l.ms_played,
                    json(l.heard_ranges_json), l.heard_ranges_approximate, l.seek_count,
                    l.pause_count, l.end_reason, l.context_kind, l.context_ref, l.shuffle,
                    l.device_kind, l.via,
                    l.queued_appearance_id
                      IS (SELECT id FROM v01.track_appearance WHERE public_id = ?2),
                    l.audio_asset_id IS (SELECT id FROM v01.audio_asset WHERE public_id = ?3)
             FROM v01.observation_listen l JOIN v01.server s ON s.id = l.played_on_server_id
             WHERE l.observation_id = ?1",
        )?
        .query_row(
            (id, record.appearance.as_bytes(), record.asset.as_bytes()),
            |row| (0..said.len()).map(|at| row.get(at)).collect(),
        )
        .optional()?;
    Ok(typed == Some(said))
}
