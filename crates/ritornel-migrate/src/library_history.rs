//! A `v0.1` library's listening history, from the detail table each kind of
//! observation had into the record `v0.2` keeps on the observation itself.
//! See "Observation records" in docs/internals/history.md.
//!
//! Every observation keeps its row ID, its key and its clocks. A listen's
//! and a correction's record is the payload they were stored with. A
//! scrobble's is what its detail row said, and the reply it came in is kept
//! apart, packed. A stream's is its payload, which already left out what
//! it played on, less anything private an archive holds. A log line's and a
//! counter play's are their payloads with what their detail rows said.

use ritornel_store::history_record::{RECORD_VERSION, ScrobbleRecord, pack_raw};
use rusqlite::types::Value;
use rusqlite::{Row, Transaction};
use serde_json::{Map, json};

use crate::{Error, refused};

/// The tables this module fills, which the copy of the rest leaves alone.
pub(crate) const TABLES: [&str; 5] = [
    "history_adjustment",
    "history_adjustment_target",
    "history_observation",
    "history_observation_raw",
    "import_run_stream",
];

/// What a streaming service's archive says of whoever streamed, which is
/// never kept, in either spelling. A stream stored by `v0.1` was written
/// from its typed form and holds none of them.
const PRIVATE: [&str; 10] = [
    "ip_addr",
    "ip_addr_decrypted",
    "user_agent_decrypted",
    "username",
    "conn_country",
    "ipAddr",
    "ipAddrDecrypted",
    "userAgentDecrypted",
    "connCountry",
    "userName",
];

/// The columns every observation keeps as they were.
const KEPT: &str = "id, endpoint_id, source_key, source_item_id, listener_id, captured_at_utc_ms,
    received_at_utc_ms, sent_at_utc_ms, sent_mono_ms, sent_boot_id, clock_skew_ms, zone_name,
    zone_basis, utc_offset_minutes, local_date, local_hour, rev";

/// How many of [`KEPT`] there are.
const KEPT_COUNT: usize = 17;

/// Fills [`TABLES`] from the attached `v01`.
pub(crate) fn take(transaction: &Transaction<'_>) -> Result<(), Error> {
    observations(transaction)?;
    transaction.execute_batch(
        "INSERT INTO main.history_adjustment
           (observation_id, verb, set_listener_id, target_endpoint_id, target_from_utc_ms,
            target_to_utc_ms, clock_offset_ms, recording_id, appearance_id, source_item_id,
            note, actor_session_pid, rev)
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
         SELECT s.run_id, s.observation_id,
                iif(d.run_id = s.run_id, d.platform, NULL),
                iif(d.run_id = s.run_id, d.device_kind, NULL),
                iif(d.run_id = s.run_id, d.via, NULL),
                s.rev
         FROM v01.import_run_stream s
         LEFT JOIN v01.stream_device d ON d.observation_id = s.observation_id;",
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
    host_zone: Option<String>,
    record: String,
    raw: Option<Vec<u8>>,
}

fn observations(transaction: &Transaction<'_>) -> Result<(), Error> {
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
                l.ended_at_utc_ms, l.ms_played, l.end_reason
         FROM v01.history_observation o
         LEFT JOIN v01.observation_listen l ON l.observation_id = o.id
         LEFT JOIN v01.observation_import i ON i.observation_id = o.id
         LEFT JOIN v01.observation_import_stream s ON s.observation_id = o.id
         LEFT JOIN v01.observation_device_log d ON d.observation_id = o.id
         LEFT JOIN v01.observation_device_counter c ON c.observation_id = o.id
         ORDER BY o.id"
    ))?;
    let mut write = transaction.prepare(&format!(
        "INSERT INTO main.history_observation
           ({KEPT}, kind, played_at_ms, continues_source_key, device_read_id, sync_object_id,
            host_zone, record_version, record)
         VALUES ({})",
        (1..=KEPT_COUNT + 8)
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
        let detail = detail(row)?;
        let (id, rev) = (row.get::<_, i64>(0)?, row.get::<_, i64>(KEPT_COUNT - 1)?);
        values.extend([
            Value::from(detail.kind.to_owned()),
            Value::from(detail.played_at_ms),
            Value::from(detail.continues),
            Value::from(detail.device_read),
            Value::from(detail.sync_object),
            Value::from(detail.host_zone),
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
fn detail(row: &Row<'_>) -> Result<Detail, Error> {
    let at = KEPT_COUNT;
    let kind: String = row.get(at)?;
    let payload: String = row.get(at + 1)?;
    let mut detail = Detail {
        kind: "correction",
        played_at_ms: None,
        continues: None,
        device_read: None,
        sync_object: None,
        host_zone: None,
        record: payload.clone(),
        raw: None,
    };
    let unreadable = |what: &str| {
        refused(format!(
            "observation {} has a {what} that is not a JSON object",
            row.get::<_, i64>(0).unwrap_or_default()
        ))
    };
    match kind.as_str() {
        "listen" => {
            // The row was written from the record, so they agree, and the
            // record keeps all of it.
            let said: Map<String, serde_json::Value> =
                serde_json::from_str(&payload).map_err(|_| unreadable("listen"))?;
            let number = |key: &str| said.get(key).and_then(serde_json::Value::as_i64);
            let agrees = number("startedAtMs") == row.get(at + 2)?
                && number("endedAtMs") == row.get(at + 30)?
                && number("msPlayed") == row.get(at + 31)?
                && said.get("endReason").and_then(serde_json::Value::as_str)
                    == row.get::<_, Option<String>>(at + 32)?.as_deref();
            if !agrees {
                return Err(refused(format!(
                    "listen {} says other than its record: the library is damaged",
                    row.get::<_, i64>(0)?
                )));
            }
            detail.kind = "listen";
            detail.played_at_ms = row.get(at + 2)?;
            detail.continues = row.get(at + 3)?;
        }
        "import" if row.get(at + 11)? => {
            let mut stream: Map<String, serde_json::Value> =
                serde_json::from_str(&payload).map_err(|_| unreadable("stream"))?;
            for key in PRIVATE {
                stream.remove(key);
            }
            detail.kind = "stream_import";
            detail.played_at_ms = row.get(at + 4)?;
            detail.record = serde_json::Value::Object(stream).to_string();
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
            detail.kind = "import";
            detail.played_at_ms = Some(scrobble.played_at_ms);
            detail.record = serde_json::to_string(&scrobble).map_err(std::io::Error::from)?;
            detail.raw = Some(pack_raw(payload.as_bytes())?);
        }
        "device_log" if row.get::<_, Option<i64>>(at + 12)?.is_some() => {
            let said: Map<String, serde_json::Value> =
                serde_json::from_str(&payload).map_err(|_| unreadable("log line"))?;
            let ended_at: Option<i64> = row.get(at + 17)?;
            detail.kind = "device_log";
            detail.played_at_ms = ended_at.and_then(|wall_s| wall_s.checked_mul(1000));
            detail.device_read = row.get(at + 12)?;
            detail.sync_object = row.get(at + 21)?;
            detail.host_zone = said
                .get("hostZone")
                .and_then(serde_json::Value::as_str)
                .filter(|zone| !zone.is_empty())
                .map(str::to_owned);
            let mut record: Map<String, serde_json::Value> = [
                ("log", json!(row.get::<_, String>(at + 13)?)),
                ("generation", json!(row.get::<_, i64>(at + 14)?)),
                ("offset", json!(row.get::<_, i64>(at + 15)?)),
                (
                    "line",
                    said.get("line").cloned().unwrap_or_else(|| json!("")),
                ),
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
            for (key, column) in [
                ("readId", at + 23),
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
            detail.sync_object = Some(row.get(at + 25)?);
            detail.record = serde_json::Value::Object(record).to_string();
        }
        _ => {}
    }
    Ok(detail)
}
