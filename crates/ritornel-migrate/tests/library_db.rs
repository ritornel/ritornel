//! Importing invented `v0.1` libraries, saved at earlier schemas, and
//! holding the result to what the in-place migrations made of the same
//! library, and its listening history to the records `v0.2` keeps.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use ritornel_migrate::Error;
use ritornel_migrate::library_db::{IN_PLACE, import, import_hub, in_place};
use ritornel_migrate::server_db::{V01_MIGRATIONS, V01Server};
use ritornel_store::history_record::unpack_raw;
use ritornel_store::{Id, LibraryStore, OsEntropy, ServerStore, SystemClock, migrate};
use rusqlite::types::Value;
use rusqlite::{Connection, params};
use serde_json::{Map, json};
use tempfile::TempDir;

/// The target of the invented library's portable player.
const PLAYER: [u8; 16] = [0xa1; 16];

/// The invented library's hub.
const HUB: [u8; 16] = [0x01; 16];

fn folder() -> TempDir {
    tempfile::Builder::new()
        .prefix("ritornel-migrate-")
        .tempdir()
        .unwrap()
}

/// The tables `v0.2` keeps listening history in otherwise than `v0.1` did,
/// those it no longer has, and `library_meta`, which gained a column.
const COLLAPSED: [&str; 25] = [
    "album_play_totals",
    "artist_tile_shelf",
    "correction_recording",
    "correction_target",
    "history_adjustment",
    "history_adjustment_target",
    "history_cursor",
    "history_observation",
    "history_observation_raw",
    "import_run_event",
    "import_run_stream",
    "library_meta",
    "library_command",
    "library_revision",
    "listener_recording_state",
    "listener_zone_period",
    "observation_correction",
    "observation_device_counter",
    "observation_device_log",
    "observation_import",
    "observation_import_stream",
    "observation_listen",
    "play_effective",
    "play_event_album",
    "stream_device",
];

/// The saved invented library at `schema`, at least 12, at `path`: rows
/// loaded at schemas 2, 9, 10, 11 and 12, and 13 when it is that far, then
/// brought forward in place.
fn v01_library(path: &Path, schema: usize) {
    let mut db = Connection::open(path).unwrap();
    for (at, rows) in [
        (2, include_str!("fixtures/library/0002.sql")),
        (9, include_str!("fixtures/library/0009.sql")),
        (10, include_str!("fixtures/library/0010.sql")),
        (11, include_str!("fixtures/library/0011.sql")),
        (12, include_str!("fixtures/library/0012.sql")),
        (13, include_str!("fixtures/library/0013.sql")),
    ] {
        if at > schema {
            break;
        }
        in_place(&mut db, at).unwrap();
        db.execute_batch(rows).unwrap();
    }
    in_place(&mut db, schema).unwrap();
}

/// Storage names shared by the independent row and schema comparisons.
fn canonical(text: &str) -> String {
    let mut text = text.to_owned();
    for (old, new) in [
        (
            "a sync target has the endpoint",
            "a device has the endpoint",
        ),
        ("device_skip_choice_target", "device_skip_choice_device"),
        ("sync_target_identity", "device_identity"),
        ("sync_target_epoch", "device_epoch"),
        ("sync_target", "device"),
        ("sync_unmanaged", "device_unmanaged"),
        ("sync_object_appearance", "device_object_track"),
        ("sync_object", "device_object"),
        ("track_appearance", "track"),
        ("display_picture_id", "display_image_id"),
        ("revision_picture", "revision_image"),
        ("artist_picture", "artist_image"),
        ("picture_id", "image_id"),
        ("picture", "image"),
        ("appearance_id", "track_id"),
        ("target_id", "device_id"),
        ("source_key", "external_key"),
        ("usb_vid", "usb_vendor_id"),
        ("usb_pid", "usb_product_id"),
        ("_pid", "_uuid"),
        ("public_id", "public_uuid"),
        ("library_id", "library_uuid"),
        ("_utc_ms", "_ms"),
    ] {
        text = text.replace(old, new);
    }
    if !text.contains("local_date_ymd") {
        text = text.replace("local_date", "local_date_ymd");
    }
    text
}

/// Every row of every table but the ledger, with its row ID where it has
/// one, as SQL literals: FTS5's own tables included, SQLite's planner
/// statistics not.
fn rows(db: &Connection, schema: &Connection, folded: bool) -> BTreeMap<String, Vec<String>> {
    let tables: Vec<(String, bool)> = schema
        .prepare(
            "SELECT name, wr FROM pragma_table_list
             WHERE schema = 'main' AND type IN ('table', 'shadow')
               AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND name <> 'schema_migration'",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    tables
        .into_iter()
        .filter(|(table, _)| !folded || !COLLAPSED.contains(&table.as_str()))
        .map(|(table, without_rowid)| {
            let mut columns: Vec<String> = schema
                .prepare("SELECT 'quote(\"' || name || '\")' FROM pragma_table_info(?1)")
                .unwrap()
                .query_map([&table], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            if folded && table != "placement" {
                for column in &mut columns {
                    if !column.contains("picture_type") {
                        *column = canonical(column);
                    }
                }
            }
            if folded && table == "sync_run" {
                for column in &mut columns {
                    *column = column
                        .replace("command_id", "command_uuid")
                        .replace("session_uuid", "device_run_nonce");
                }
            }
            if !without_rowid {
                columns.insert(0, "rowid".to_owned());
            }
            let from = if folded { legacy_rows(&table) } else { None };
            let from = from.map(|sql| format!("({sql})")).unwrap_or_else(|| {
                let table = if folded {
                    canonical(&table)
                } else {
                    table.clone()
                };
                format!("main.\"{table}\"")
            });
            let rows = db
                .prepare(&format!(
                    "SELECT concat_ws(',', {}) FROM {from} ORDER BY 1",
                    columns.join(", ")
                ))
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            (table, rows)
        })
        .collect()
}

/// Project the folded rows back into each v0.1 table's original column names.
fn legacy_rows(table: &str) -> Option<&'static str> {
    Some(match table {
        "library_root" => {
            "SELECT old.id AS rowid, old.id, f.* FROM source f
             LEFT JOIN original.library_root old ON old.public_id = f.public_uuid
             WHERE f.role = 'root'"
        }
        "picture_folder" => {
            "SELECT old.id AS rowid, old.id, f.* FROM source f
             LEFT JOIN original.picture_folder old ON old.public_id = f.public_uuid
             WHERE f.role = 'pictures'"
        }
        "source_instance" => {
            "SELECT i.id AS rowid, old.id AS root_id, i.* FROM source i
             LEFT JOIN source r ON i.root_id = r.id AND r.role = 'root'
             LEFT JOIN original.library_root old ON old.public_id = r.public_uuid
             WHERE i.role = 'items'"
        }
        "artist_picture" => {
            "SELECT p.id AS rowid, old.id AS folder_id, p.* FROM main.artist_image p
             LEFT JOIN source f ON f.id = p.folder_id AND f.role = 'pictures'
             LEFT JOIN original.picture_folder old ON old.public_id = f.public_uuid"
        }
        "source_item_revision" => {
            "SELECT id AS rowid, *,
                CAST(zstd_decompress(payload_zstd) AS TEXT) AS payload_json
                FROM source_item_revision"
        }
        "sidecar" => {
            "SELECT old.id AS rowid, old.id, s.id AS current_revision_id, s.* FROM sidecar s
             LEFT JOIN original.sidecar old USING (source_instance_id, rel_path) WHERE s.current"
        }
        "sidecar_revision" => {
            "SELECT s.id AS rowid, old.id AS sidecar_id, s.content_rev AS rev,
                    zstd_decompress(s.content_zstd) AS content, s.* FROM sidecar s
             LEFT JOIN original.sidecar old USING (source_instance_id, rel_path)"
        }
        "lookup_response" => {
            "SELECT id AS rowid, *,
                CAST(zstd_decompress(body_zstd) AS TEXT) AS body FROM lookup_response"
        }
        "revision_replay_gain" => {
            "SELECT revision_id AS rowid, * FROM source_item_facts
             WHERE gain_read"
        }
        "source_item_facts" => {
            "SELECT revision_id AS rowid, * FROM source_item_facts
             WHERE extractor_version <> 0"
        }
        "device_log_read" => {
            "SELECT r.id AS rowid, r.* FROM device_read r
             WHERE r.kind = 'log' AND r.segment_ordinal = 0"
        }
        "device_log_segment" => {
            "SELECT orig.id AS rowid, orig.id, r0.id AS read_id, r.*
             FROM device_read r
             JOIN device_read r0
               ON r0.read_group_uuid = r.read_group_uuid AND r0.segment_ordinal = 0
             JOIN original.device_log_segment orig
               ON orig.read_id = r0.id AND orig.byte_offset = r.byte_offset
             WHERE r.kind = 'log' AND r.bytes IS NOT NULL"
        }
        "device_counter_read" => {
            "SELECT r.id - (SELECT coalesce(max(id), 0)
                           FROM device_read WHERE kind = 'log') AS rowid,
                    r.id - (SELECT coalesce(max(id), 0)
                           FROM device_read WHERE kind = 'log') AS id,
                    r.*
             FROM device_read r WHERE r.kind = 'counter'"
        }
        "device_counter_snapshot" => {
            "SELECT s.id AS rowid,
                    CASE WHEN s.read_id IS NOT NULL
                         THEN s.read_id - (SELECT coalesce(max(id), 0)
                                           FROM device_read WHERE kind = 'log')
                    END AS read_id,
                    s.*
             FROM device_counter_snapshot s"
        }
        _ => return None,
    })
}

fn one<T: rusqlite::types::FromSql>(db: &Connection, sql: &str) -> T {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// What is in `dir`, by name.
fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Imports `source` into `dir`, which must be refused with nothing written,
/// and says why it was.
fn refusal(dir: &Path, source: &Path) -> String {
    let before = files(dir);
    let imported = import(source, &dir.join("library.db"));
    let Err(Error::Refused(why)) = imported else {
        panic!("imported, or failed otherwise: {imported:?}");
    };
    assert_eq!(files(dir), before, "a refused import left something behind");
    why
}

/// Each object's every column, foreign key and index, as SQLite describes
/// them, in the order the objects were made, but for those of the
/// [`COLLAPSED`] tables.
fn schema(db: &Connection) -> Vec<String> {
    let described = |sql: &str, name: &str| -> Vec<String> {
        let mut statement = db.prepare(sql).unwrap();
        let width = statement.column_count();
        statement
            .query_map([name], |row| {
                (0..width)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i))
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .map(|row| format!("{name}: {:?}", row.unwrap()))
            .collect()
    };
    let objects: Vec<(String, String, Option<String>, String)> = db
        .prepare(
            "SELECT type, name, sql, tbl_name FROM sqlite_schema
             WHERE tbl_name NOT IN ('assignment', 'identity_decision', 'placement', 'source',
               'library_root', 'picture_folder', 'source_instance', 'sidecar', 'sidecar_revision',
               'lookup_response', 'source_item_revision', 'source_item_facts',
               'revision_replay_gain', 'asset_location')
             ORDER BY rowid",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut said = Vec::new();
    for (kind, name, sql, table) in objects {
        if COLLAPSED.contains(&table.as_str())
            || matches!(
                canonical(&table).as_str(),
                "device_identity"
                    | "device_object"
                    | "device_read"
                    | "device_log_read"
                    | "device_log_segment"
                    | "device_counter_read"
                    | "image"
                    | "sync_action"
                    | "sync_run"
                    | "artist"
                    | "release"
                    | "track"
                    | "listener"
                    | "history_endpoint"
                    | "import_run"
                    | "play_event"
                    | "artist_credit_name"
            )
            || matches!(
                name.as_str(),
                "device_counter_snapshot_of_its_read"
                    | "device_endpoint_unchanged_after_observation"
                    | "device_no_delete_after_history"
                    | "entity_successor_successor"
                    | "history_endpoint_device_stays"
                    | "history_endpoint_device_no_delete"
                    | "history_endpoint_device_log_stays"
                    | "history_endpoint_device_counter_stays"
                    | "play_members"
            )
        {
            continue;
        }
        let sql = sql.map(|sql| {
            let mut sql = sql
                .replace("REFERENCES source_instance(id)", "REFERENCES source(id)")
                .replace("REFERENCES picture_folder(id)", "REFERENCES source(id)")
                .replace(
                    "REFERENCES device_counter_read(id)",
                    "REFERENCES device_read(id)",
                );
            if kind == "table" && name == "play_event" {
                sql = sql
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("is_ours "))
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            sql.lines()
                .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
                .join("\n")
        });
        said.push(format!("{kind} {name}: {sql:?}"));
        if kind == "table" {
            let mut xinfo = described("SELECT * FROM pragma_table_xinfo(?1)", &name);
            if name == "play_event" {
                xinfo.retain(|line| !line.contains("\"is_ours\""));
                let mut cid = 0_usize;
                for line in &mut xinfo {
                    if let Some(open) = line.find("[Integer(")
                        && let Some(close) = line[open..].find("),")
                    {
                        line.replace_range(open..open + close + 1, &format!("[Integer({cid})"));
                        cid += 1;
                    }
                }
            }
            said.extend(xinfo);
            said.extend(described(
                "SELECT id, seq, CASE \"table\" WHEN 'source_instance' THEN 'source'
                   WHEN 'picture_folder' THEN 'source'
                   WHEN 'device_counter_read' THEN 'device_read' ELSE \"table\" END,
                        \"from\", \"to\", on_update, on_delete, match
                 FROM pragma_foreign_key_list(?1)",
                &name,
            ));
            let mut idx_list = described("SELECT * FROM pragma_index_list(?1)", &name);
            if name == "play_event_observation" || name == "entity_successor" {
                idx_list.retain(|line| {
                    !line.contains("\"play_members\"")
                        && !line.contains("\"entity_successor_successor\"")
                });
                let mut seq = 0_usize;
                for line in &mut idx_list {
                    if let Some(open) = line.find("[Integer(")
                        && let Some(close) = line[open..].find("),")
                    {
                        line.replace_range(open..open + close + 1, &format!("[Integer({seq})"));
                        seq += 1;
                    }
                }
            }
            said.extend(idx_list);
        } else if kind == "index" {
            said.extend(described("SELECT * FROM pragma_index_xinfo(?1)", &name));
        }
    }
    said.into_iter().map(|line| canonical(&line)).collect()
}

/// `0001_initial` is where the frozen migrations end, but for listening
/// history, which it keeps in records, and current placements.
#[test]
fn unconverted_schema_matches_frozen_migrations() {
    let mut fresh = Connection::open_in_memory().unwrap();
    migrate::run(&mut fresh, migrate::LIBRARY, &SystemClock).unwrap();
    let mut migrated = Connection::open_in_memory().unwrap();
    in_place(&mut migrated, IN_PLACE.len()).unwrap();
    migrated
        .execute_batch("ALTER TABLE artist_key DROP COLUMN decision_id")
        .unwrap();
    assert_eq!(schema(&fresh), schema(&migrated));
}

/// Each row `sql` reads from `db`.
fn listed(db: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut statement = db.prepare(sql).unwrap();
    let width = statement.column_count();
    statement
        .query_map([], |row| (0..width).map(|at| row.get(at)).collect())
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// `text` as a JSON object.
fn object(text: &Value) -> Map<String, serde_json::Value> {
    let Value::Text(text) = text else {
        panic!("not text: {text:?}");
    };
    serde_json::from_str(text).unwrap()
}

/// Every observation of `v01`, a library at the end of the in-place
/// migrations, is in `v02`, its import, with its row, under the kind its
/// detail row made it, and with all that row said in its record or beside
/// it; every correction is, with its targets; and what a stream's archive
/// says of whoever streamed is not anywhere.
fn history_is_lossless(v01: &Connection, v02: &Connection) {
    let kept = "id, endpoint_id, source_key, source_item_id, listener_id, captured_at_utc_ms,
        received_at_utc_ms, sent_at_utc_ms, sent_mono_ms, sent_boot_id, clock_skew_ms, zone_name,
        zone_basis, utc_offset_minutes, local_date, local_hour, rev";
    let observations = format!("SELECT {kept} FROM history_observation ORDER BY id");
    assert_eq!(
        listed(v02, &canonical(&observations)),
        listed(v01, &observations)
    );
    assert_eq!(
        listed(
            v02,
            "SELECT id, library_uuid, hub_server_id, hub_epoch, rev, created_at_ms
             FROM library_meta"
        ),
        listed(
            v01,
            "SELECT id, library_id, hub_server_id, hub_epoch, rev, created_at_ms
             FROM library_meta"
        )
    );
    assert_eq!(
        listed(v02, "SELECT id, kind FROM history_observation ORDER BY id"),
        listed(
            v01,
            "SELECT o.id, CASE
                 WHEN o.kind = 'listen' THEN 'capture'
                 WHEN s.observation_id IS NOT NULL THEN 'stream_import'
                 WHEN o.kind = 'import' THEN 'scrobble_import'
                 WHEN c.observation_id IS NOT NULL THEN 'device_counter'
                 ELSE o.kind END
             FROM history_observation o
             LEFT JOIN observation_import_stream s ON s.observation_id = o.id
             LEFT JOIN observation_device_counter c ON c.observation_id = o.id
             ORDER BY o.id"
        )
    );

    // A listen's and a correction's record is their payload.
    assert_eq!(
        listed(
            v02,
            "SELECT id, record, played_at_ms, continues_external_key FROM history_observation
             WHERE kind IN ('capture', 'correction') ORDER BY id"
        ),
        listed(
            v01,
            "SELECT o.id, o.payload_json, l.started_at_utc_ms, l.continues_source_key
             FROM history_observation o
             LEFT JOIN observation_listen l ON l.observation_id = o.id
             WHERE o.kind IN ('listen', 'correction') ORDER BY o.id"
        )
    );

    // A scrobble's is its detail row, and its reply is kept apart.
    let scrobbles: Vec<Vec<Value>> = listed(
        v02,
        "SELECT o.id, o.played_at_ms, o.record, r.raw_zstd FROM history_observation o
         LEFT JOIN history_observation_raw r ON r.observation_id = o.id
         WHERE o.kind = 'scrobble_import' ORDER BY o.id",
    )
    .iter()
    .map(|row| {
        let record = object(&row[2]);
        let said = |key: &str| match record.get(key) {
            Some(serde_json::Value::String(text)) => Value::Text(text.clone()),
            Some(value) => panic!("{key} is {value}"),
            None => Value::Null,
        };
        let Value::Blob(raw) = &row[3] else {
            panic!("a scrobble without its reply");
        };
        let Value::Integer(played_at_ms) = row[1] else {
            panic!("a scrobble without its time");
        };
        assert_eq!(record["playedAtMs"], json!(played_at_ms));
        vec![
            row[0].clone(),
            row[1].clone(),
            said("artist"),
            said("album"),
            said("title"),
            said("artistMbid"),
            said("albumMbid"),
            said("trackMbid"),
            Value::Text(String::from_utf8(unpack_raw(raw).unwrap()).unwrap()),
        ]
    })
    .collect();
    assert_eq!(
        scrobbles,
        listed(
            v01,
            "SELECT o.id, i.played_at_utc_ms, i.artist, i.album, i.title, i.artist_mbid,
                    i.album_mbid, i.track_mbid, o.payload_json
             FROM history_observation o
             JOIN observation_import i ON i.observation_id = o.id
             LEFT JOIN observation_import_stream s ON s.observation_id = o.id
             WHERE s.observation_id IS NULL ORDER BY o.id"
        )
    );

    // A stream's is its payload, less whatever was private, and what it
    // played on stays with the run that said it.
    let private = ["ip_addr", "connCountry"];
    let streams = |db: &Connection, sql: &str| -> Vec<(Value, Value, Map<String, _>)> {
        listed(db, sql)
            .into_iter()
            .map(|row| {
                let mut record = object(&row[2]);
                record.retain(|key, _| !private.contains(&key.as_str()));
                (row[0].clone(), row[1].clone(), record)
            })
            .collect()
    };
    assert_eq!(
        streams(
            v02,
            "SELECT id, played_at_ms, record FROM history_observation
             WHERE kind = 'stream_import' ORDER BY id"
        ),
        streams(
            v01,
            "SELECT o.id, i.played_at_utc_ms, o.payload_json FROM history_observation o
             JOIN observation_import i ON i.observation_id = o.id
             JOIN observation_import_stream s ON s.observation_id = o.id ORDER BY o.id"
        )
    );
    assert_eq!(
        listed(
            v02,
            "SELECT run_id, observation_id, platform, device_kind, via, rev
             FROM import_run_stream ORDER BY 1, 2"
        ),
        listed(
            v01,
            "SELECT s.run_id, s.observation_id, d.platform, d.device_kind, d.via, s.rev
             FROM import_run_stream s
             LEFT JOIN stream_device d
               ON d.observation_id = s.observation_id AND d.run_id = s.run_id
             ORDER BY 1, 2"
        )
    );
    for row in rows(v02, v02, false).values().flatten() {
        assert!(!row.contains("MARKED"), "{row}");
    }

    // A log line's and a counter play's detail rows are in their records.
    let lines: Vec<Vec<Value>> = listed(
        v02,
        "SELECT id, device_read_id, device_object_id, played_at_ms, record
         FROM history_observation WHERE kind = 'device_log' ORDER BY id",
    )
    .into_iter()
    .map(|mut row| {
        let record = object(&row[4]);
        row.truncate(4);
        for key in [
            "log",
            "generation",
            "offset",
            "order",
            "endedAt",
            "positionMs",
            "trackLengthMs",
            "path",
            "possibleRepeat",
        ] {
            row.push(match record.get(key) {
                Some(serde_json::Value::String(text)) => Value::Text(text.clone()),
                Some(serde_json::Value::Bool(yes)) => Value::Integer((*yes).into()),
                Some(number) => Value::Integer(number.as_i64().unwrap()),
                None => Value::Null,
            });
        }
        row
    })
    .collect();
    assert_eq!(
        lines,
        listed(
            v01,
            "SELECT observation_id, read_id, sync_object_id, device_ended_at * 1000, log_name,
                    generation, byte_offset, line_order, device_ended_at, position_ms,
                    track_length_ms, device_path, possible_repeat
             FROM observation_device_log ORDER BY observation_id"
        )
    );
    let counters: Vec<Vec<Value>> = listed(
        v02,
        "SELECT id, device_object_id, record FROM history_observation
         WHERE kind = 'device_counter' ORDER BY id",
    )
    .into_iter()
    .map(|mut row| {
        let record = object(&row[2]);
        row.truncate(2);
        for key in [
            "readId",
            "snapshotId",
            "objectKey",
            "playOrdinal",
            "notBeforeMs",
            "notAfterMs",
        ] {
            row.push(match &record[key] {
                serde_json::Value::String(text) => Value::Text(text.clone()),
                number => Value::Integer(number.as_i64().unwrap()),
            });
        }
        row
    })
    .collect();
    assert_eq!(
        counters,
        listed(
            v01,
            "SELECT observation_id, sync_object_id,
                    read_id + (SELECT coalesce(max(id), 0) FROM device_log_read)
                      + (SELECT coalesce(sum(
                                  CASE WHEN split_header = 1 THEN segs
                                       WHEN segs > 1 THEN segs - 1
                                       ELSE 0 END), 0)
                         FROM (SELECT count(s.id) AS segs,
                                      max(coalesce(s.rev <> r.rev, 0)) AS split_header
                               FROM device_log_read r
                               LEFT JOIN device_log_segment s ON s.read_id = r.id
                               GROUP BY r.id)),
                    snapshot_id, object_key, play_ordinal, not_before_ms, not_after_ms
             FROM observation_device_counter ORDER BY observation_id"
        )
    );

    // Corrections, with what they set a recording to and their targets.
    assert_eq!(
        listed(
            v02,
            "SELECT observation_id, verb, set_listener_id, target_endpoint_id,
                    target_from_ms, target_to_ms, clock_offset_ms, recording_id,
                    track_id, source_item_id, note, actor_session_uuid, rev
             FROM history_adjustment ORDER BY 1"
        ),
        listed(
            v01,
            "SELECT c.observation_id, c.verb, c.set_listener_id, c.target_endpoint_id,
                    c.target_from_utc_ms, c.target_to_utc_ms, c.clock_offset_ms, r.recording_id,
                    r.appearance_id, r.source_item_id, c.note, c.actor_session_pid, c.rev
             FROM observation_correction c
             LEFT JOIN correction_recording r ON r.correction_id = c.observation_id
             ORDER BY 1"
        )
    );
    assert_eq!(
        listed(
            v02,
            "SELECT id, adjustment_id, target_observation_id, rev
             FROM history_adjustment_target ORDER BY 1"
        ),
        listed(
            v01,
            "SELECT id, correction_id, target_observation_id, rev FROM correction_target ORDER BY 1"
        )
    );
}

/// A library at each schema imported, against the same library brought to
/// the end of the frozen migrations, with its expected placements.
#[test]
fn import_matches_in_place() {
    for schema in [12, 13, 16] {
        matches_in_place(schema);
    }
}

fn matches_in_place(schema: usize) {
    let dir = folder();
    let (source, answer) = (dir.path().join("v01.db"), dir.path().join("answer.db"));
    v01_library(&source, schema);
    let db = Connection::open(&source).unwrap();
    db.execute_batch(
        "INSERT INTO library_root VALUES
           (2, randomblob(16), 1, 'cache', 'cache', 0, 0, 101, 2),
           (3, randomblob(16), 1, 'more', 'master', 0, 0, 101, 2);
         INSERT INTO source_instance VALUES (3, randomblob(16), 'folder', 'more', 3, 101, 2);
         UPDATE library_revision SET command_id = zeroblob(16) WHERE rev = 1;
         INSERT INTO library_command
           (command_id, request_fingerprint, method, result_json, rev, created_at_ms)
         SELECT command_id, zeroblob(32), method, '{\"created\":true}', rev, committed_at_ms
         FROM library_revision WHERE rev = 1;
         INSERT INTO picture_folder VALUES
           (1, randomblob(16), 1, 'main', 101, 2),
           (2, randomblob(16), 1, 'other', 101, 2),
           (3, randomblob(16), 1, 'more', 101, 2);
         INSERT INTO revision_replay_gain VALUES (1, -2.75, 0.5, NULL, NULL, 2);
         INSERT INTO picture VALUES (19, zeroblob(16), x'1829', 'image/png', 2, 3, 32, 2);
         INSERT INTO artist_picture (artist_id, kind, picture_id, folder_id, path, matched_by, rev)
           SELECT id, 'portrait', 19, row_number() OVER (ORDER BY id), 'portrait.png', 'name', 2
           FROM artist ORDER BY id LIMIT 3;
         INSERT INTO revision_picture VALUES (72, 1, 19, 4, 'folder_image', 'cover.png', NULL, 2);
         INSERT INTO sidecar VALUES (7, 1, 'disc/rip.log', NULL, 3, 6, NULL, 101, 7);
         INSERT INTO sidecar_revision VALUES (71, 7, zeroblob(32), x'fffe00', 103, 5);
         INSERT INTO sidecar_revision VALUES (84, 7, randomblob(32), x'ff0020', 110, 7);
         UPDATE sidecar SET current_revision_id = 84 WHERE id = 7;
         INSERT INTO lookup_response VALUES
           (76, 'musicbrainz', 'disc', 'disc-1', '', 200, '  {  }  ', zeroblob(32), 4, 1);
         INSERT INTO source_item_revision
            (id, source_item_id, revision_no, payload_hash, payload_json, observed_at_ms, rev)
         VALUES (99, 1, 2, x'99', '{ \"container\":\"ogg\", \"audio\":{\"opus_output_gain_q8\":-64},
                   \"error\":{\"kind\":\"io\", \"message\":\"read error\"}}', 5, 2);",
    )
    .unwrap();
    drop(db);
    std::fs::copy(&source, &answer).unwrap();
    let mut answer = Connection::open(&answer).unwrap();
    in_place(&mut answer, IN_PLACE.len()).unwrap();

    let destination = dir.path().join("library.db");
    let copied = import(&source, &destination).unwrap();
    let imported = Connection::open(&destination).unwrap();
    answer
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
         ALTER TABLE artist_key DROP COLUMN decision_id;
         DROP TABLE assignment;
         DROP TABLE identity_decision;
         CREATE TABLE placement (
           source_item_id INTEGER PRIMARY KEY, recording_id, track_id, release_id,
           release_group_id, method, by_user, needs_review, across_albums, rev);
         INSERT INTO placement VALUES
           (1, 10, 13, 12, 11, 'new', 0, 0, 0, 2),
           (2, 18, 21, 20, 19, 'new', 0, 0, 0, 2),
           (3, 10, 13, 12, 11, 'scrobble_text', 0, 0, 0, 3);",
        )
        .unwrap();
    imported
        .execute("ATTACH DATABASE ?1 AS original", [source.to_str().unwrap()])
        .unwrap();
    ritornel_store::cold::register(&imported).unwrap();
    let mut expected = rows(&answer, &answer, false);
    expected.retain(|table, _| !COLLAPSED.contains(&table.as_str()));
    assert_eq!(rows(&imported, &answer, true), expected);
    assert_eq!(
        listed(
            &imported,
            "SELECT rev, method, actor_session_uuid, actor_kind, committed_at_ms, command_uuid,
                request_fingerprint, result_json, catalog_revision FROM library_revision
                  ORDER BY rev"
        ),
        listed(
            &answer,
            "SELECT r.rev, r.method, r.client_session_pid, r.client_kind, r.committed_at_ms,
                coalesce(r.command_id, c.command_id), c.request_fingerprint, c.result_json,
                coalesce(c.catalog_revision, 0)
         FROM library_revision r LEFT JOIN library_command c ON c.rev = r.rev ORDER BY r.rev"
        )
    );
    assert!(one::<bool>(
        &imported,
        "SELECT derived_schema_version = 0 AND normalizer_version = 1 FROM library_meta"
    ));
    assert_eq!(
        one::<Option<i64>>(&imported, "SELECT dominant_color FROM image WHERE id = 19"),
        None
    );
    history_is_lossless(&answer, &imported);
    assert_eq!(one::<String>(&imported,
        "SELECT concat_ws('|', container, scan_error_kind, scan_error_message, opus_output_gain_q8)
         FROM source_item_revision WHERE id = 99"), "ogg|io|read error|-64");
    let held = rows(&imported, &imported, false);
    let counted: BTreeMap<String, usize> = copied
        .tables
        .into_iter()
        .map(|(table, rows)| (table, usize::try_from(rows).unwrap()))
        .collect();
    let held: BTreeMap<String, usize> = held
        .into_iter()
        .map(|(table, rows)| (table, rows.len()))
        .collect();
    assert_eq!(counted, held);
    let ledger: Vec<(i64, String)> = imported
        .prepare("SELECT version, name FROM schema_migration")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ledger, [(1, "0001_initial".to_owned())]);
    assert_eq!(one::<String>(&imported, "PRAGMA integrity_check"), "ok");
    assert_eq!(
        one::<i64>(&imported, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    imported
        .execute(
            "INSERT INTO search_text (search_text) VALUES ('integrity-check')",
            [],
        )
        .unwrap();
    // The new library has the triggers a fresh one has.
    let mut fresh = Connection::open_in_memory().unwrap();
    migrate::run(&mut fresh, migrate::LIBRARY, &SystemClock).unwrap();
    let triggers = |db: &Connection| -> Vec<(String, String)> {
        db.prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' ORDER BY name")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(triggers(&imported), triggers(&fresh));
}

#[test]
fn device_import_reconstructs_replacement_lineage() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 16);
    let old = Connection::open(&source).unwrap();
    old.execute_batch(
        "UPDATE sync_object SET ended_at_ms = 1794780010000, end_reason = 'replaced' WHERE id = 1;
         INSERT INTO sync_object
           (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         SELECT 2, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                'assigned', projection_key, size_bytes, sampled_hash, file_hash, ended_at_ms, rev
         FROM sync_object WHERE id = 1;
         UPDATE sync_action SET kind = 'replace', object_id = 1, object_key = 'assigned',
                issued_at_ms = 1794780010000, expect_old_bytes = 1000,
                expect_old_sampled = zeroblob(32) WHERE id = 1;",
    )
    .unwrap();
    drop(old);
    let into = dir.path().join("v02.db");
    import(&source, &into).unwrap();
    let db = Connection::open(into).unwrap();
    assert_eq!(
        one::<i64>(
            &db,
            "SELECT replaces_object_id FROM device_object WHERE id = 2"
        ),
        1
    );
}

// run_row_id(run [a4; 16], plan action [bc; 16]) from the v0.1 writer.
const ISSUED_UPLOAD: &str = "UPDATE sync_action SET state = 'issued', ended_at_ms = NULL,
    public_id = x'd229d33f0a7bc6a74d7c9c87524e4274',
    object_key = 'pending:bcbcbcbc-bcbc-bcbc-bcbc-bcbcbcbcbcbc' WHERE id = 1";
const MTP: &str = "UPDATE sync_target_identity SET transport = 'mtp', volume_serial = NULL,
    volume_bytes = NULL, mtp_serial = 'test-player', usb_vid = 1, usb_pid = 2 WHERE target_id = 1";

#[test]
fn unassigned_mtp_upload_imports_without_a_key() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 16);
    let db = Connection::open(&source).unwrap();
    db.execute_batch(MTP).unwrap();
    db.execute_batch(ISSUED_UPLOAD).unwrap();
    let into = dir.path().join("v02.db");
    import(&source, &into).unwrap();
    assert!(one::<bool>(
        &Connection::open(into).unwrap(),
        "SELECT state = 'issued' AND object_key IS NULL FROM sync_action WHERE id = 1"
    ));
}

#[test]
fn pending_path_imports_verbatim() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 16);
    let db = Connection::open(&source).unwrap();
    db.execute_batch(ISSUED_UPLOAD).unwrap();
    db.execute_batch("UPDATE sync_action SET public_id = randomblob(16) WHERE id = 1")
        .unwrap();
    let into = dir.path().join("v02.db");
    import(&source, &into).unwrap();
    assert_eq!(
        one::<String>(
            &Connection::open(into).unwrap(),
            "SELECT object_key FROM sync_action WHERE id = 1"
        ),
        "pending:bcbcbcbc-bcbc-bcbc-bcbc-bcbcbcbcbcbc"
    );
}

#[test]
fn unrecognized_mtp_placeholder_refuses_import() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 16);
    let db = Connection::open(&source).unwrap();
    db.execute_batch(MTP).unwrap();
    db.execute_batch(ISSUED_UPLOAD).unwrap();
    db.execute_batch("UPDATE sync_action SET public_id = randomblob(16) WHERE id = 1")
        .unwrap();
    assert!(refusal(dir.path(), &source).contains("pending object key"));
}

#[test]
fn ambiguous_command_identity_refuses_import() {
    for sql in [
        "UPDATE library_revision SET command_id = zeroblob(16) WHERE rev IN (1, 2)",
        "INSERT INTO library_command
           (command_id, request_fingerprint, method, result_json, rev, created_at_ms)
         SELECT randomblob(16), zeroblob(32), method, '{}', rev, committed_at_ms
         FROM library_revision CROSS JOIN (SELECT 1 UNION ALL SELECT 2) WHERE rev = 1",
    ] {
        let dir = folder();
        let source = dir.path().join("v01.db");
        v01_library(&source, 16);
        Connection::open(&source)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
        assert!(refusal(dir.path(), &source).contains("command receipt"));
    }
}

#[test]
fn sidecar_without_current_revision_refuses_import() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, IN_PLACE.len());
    Connection::open(&source)
        .unwrap()
        .execute(
            "INSERT INTO sidecar VALUES (9, 1, 'disc/empty.log', NULL, 0, 8, 9, 102, 7)",
            [],
        )
        .unwrap();
    assert!(refusal(dir.path(), &source).contains("sidecar 9 has no current revision"));
}

/// A frozen migration edited, even in a comment, no longer matches the
/// ledger of a library it was run on.
#[test]
fn in_place_checksums_are_as_shipped() {
    const SHIPPED: [&str; 16] = [
        "62cec2a19a590384d34a42a3b8b3bb1c4cabdcc21f7f7371bcd49f848bebee56",
        "6c46673f3d3da76a0115cc787be0537d9f2ec2660002ca9f579514ff617b498e",
        "4247daecea906f0640d8aec80e338886d707b933201711d07a6ad210e0b9efb1",
        "f500fbf7eb27851be43e1fc97395fa05818b4bd0186480758c6161fafd92059a",
        "87f1f257a31ef76053a0f7f6591d42176859dca46c9e4b8e809a5ea30467b36f",
        "5d6f0f953a8e5dab6217e7eeb472fcd0c9f5154ea3a65befc16b174ab20e21d1",
        "273949eacea8c041c35ba8fc54bc4e9c3f74a65a1c73bbf43106c987140c45cb",
        "e9ce8045bd8ecad934d57ecb7150f891907050e0591b711f9884c1231d1747e1",
        "55ebfb0e5fc33e399a26a4e8320c51ee33b1f930f98a9327b159c5b5160676dd",
        "0840cac689719ea7e2aaecc396c9f89ead8ebf321f5c30483235dc86d8e74ad1",
        "6edfa0cbf846ddd34496f299625f01e9ccb53c577905a3cbcfacde5660201b8e",
        "3d914927a3e61868c895fc77280cb30330795a6bacd6486894293a23172b979e",
        "4be2faa3b9c1f8af4efb93e2e07378c2a0326483b5f98d3b93d4452eec086969",
        "f824811452ddb57e76ac61bd134b6c3e7cb5153807917a128daa386ce1c7d539",
        "9ac0b66fef7b2b73f6e8126f5cb761f73503355119cd8d94e536f30bc8ceaa18",
        "b935489e05f446f9f78ee2762961d7b3552bbaff64ad6e1e8f3b679f18a81a04",
    ];
    let mut db = Connection::open_in_memory().unwrap();
    in_place(&mut db, IN_PLACE.len()).unwrap();
    let ledger: Vec<String> = db
        .prepare("SELECT lower(hex(checksum)) FROM schema_migration ORDER BY version")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ledger, SHIPPED);
}

#[test]
fn store_opens_import() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 13);
    let destination = dir.path().join("library.db");
    import(&source, &destination).unwrap();
    let store = LibraryStore::open(
        &destination,
        Id::from_bytes(HUB),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
    assert_eq!(store.migrations_applied(), 0);
}

#[test]
fn import_leaves_source_unchanged() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 12);
    let before = std::fs::read(&source).unwrap();
    import(&source, &dir.path().join("library.db")).unwrap();
    assert_eq!(std::fs::read(&source).unwrap(), before);
    assert_eq!(files(dir.path()), ["library.db", "v01.db"]);
}

/// A library saved at schema 1, before its search text was folded.
#[test]
fn schema_1_library_is_found_by_folded_search() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    {
        let mut db = Connection::open(&source).unwrap();
        in_place(&mut db, 1).unwrap();
        db.execute_batch(include_str!("fixtures/library/0001.sql"))
            .unwrap();
    }
    let destination = dir.path().join("library.db");
    import(&source, &destination).unwrap();
    let imported = Connection::open(&destination).unwrap();
    for query in ["title:quael", "artist:solen", "album:blae"] {
        let key: i64 = imported
            .query_row(
                "SELECT rowid FROM search_text WHERE search_text MATCH ?1",
                [query],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(key, 7 * 8 + 5);
    }
}

#[test]
fn refuses_changed_migration() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 12);
    Connection::open(&source)
        .unwrap()
        .execute(
            "UPDATE schema_migration SET checksum = zeroblob(32) WHERE version = 3",
            [],
        )
        .unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("migration 3 "), "{why}");
}

#[test]
fn refuses_newer_ledger() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 16);
    Connection::open(&source)
        .unwrap()
        .execute(
            "INSERT INTO schema_migration (version, name, checksum, applied_at_ms)
             VALUES (17, '0017_later', zeroblob(32), 1)",
            [],
        )
        .unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("schema version 17"), "{why}");
}

#[test]
fn refuses_foreign_database() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    Connection::open(&source)
        .unwrap()
        .execute_batch("CREATE TABLE somebody_elses (id INTEGER PRIMARY KEY)")
        .unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("not a Ritornel library.db"), "{why}");
}

#[test]
fn refuses_library_less_database() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    in_place(&mut Connection::open(&source).unwrap(), 13).unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("holds no library"), "{why}");
}

#[test]
fn refuses_changed_schema() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 13);
    Connection::open(&source)
        .unwrap()
        .execute_batch("CREATE TABLE somebody_elses (id INTEGER PRIMARY KEY)")
        .unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("schema differs"), "{why}");
}

/// `source`, saved at `schema`, with `sql` run on it, which must change
/// something.
fn v01_changed(source: &Path, schema: usize, sql: &str) {
    v01_library(source, schema);
    let db = Connection::open(source).unwrap();
    db.execute_batch(&format!(
        "PRAGMA writable_schema = ON; {sql}; PRAGMA writable_schema = OFF;"
    ))
    .unwrap();
    assert!(db.changes() > 0);
}

/// A column added, filled, then rebuilt away by migration 15, is still
/// found: the schema is held to the one its ledger says it is at.
#[test]
fn refuses_column_added_before_rebuild() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_changed(
        &source,
        13,
        "ALTER TABLE artist ADD COLUMN curator_note TEXT; UPDATE artist SET curator_note = 'x'",
    );
    let why = refusal(dir.path(), &source);
    assert!(why.contains("the table artist"), "{why}");
}

/// A name a character SQLite does not take for space was added to.
#[test]
fn refuses_alias_changed_by_unicode_space() {
    for space in [0xa0, 0x2003] {
        let dir = folder();
        let source = dir.path().join("v01.db");
        v01_changed(
            &source,
            13,
            &format!(
                "UPDATE sqlite_schema
                 SET sql = replace(sql, 'AS play_event_id', 'AS play_event_id' || char({space}))
                 WHERE name = 'play_effective'"
            ),
        );
        let why = refusal(dir.path(), &source);
        assert!(why.contains("the view play_effective"), "{space:x}: {why}");
    }
}

#[test]
fn refuses_renamed_migration() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 13);
    Connection::open(&source)
        .unwrap()
        .execute_batch("UPDATE schema_migration SET name = '0003_renamed' WHERE version = 3")
        .unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("renamed"), "{why}");
}

#[test]
fn refuses_library_without_meta() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 13);
    Connection::open(&source)
        .unwrap()
        .execute_batch("PRAGMA foreign_keys = OFF; DROP TABLE library_meta")
        .unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("the table library_meta"), "{why}");
}

/// The first page, which holds the schema, written over.
#[test]
fn refuses_damaged_first_page() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 13);
    let mut bytes = std::fs::read(&source).unwrap();
    bytes[100..4096].fill(0xee);
    std::fs::write(&source, bytes).unwrap();
    refusal(dir.path(), &source);
}

/// A library made by an early build keeps the comments its tables were
/// first made with.
#[test]
fn imports_tables_whose_comments_differ() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_changed(
        &source,
        13,
        "UPDATE sqlite_schema
         SET sql = replace(sql, '-- ''folder'' and ''lastfm'' in M1', '/* an older
           word */-- and more')
         WHERE name = 'source_instance'",
    );
    import(&source, &dir.path().join("library.db")).unwrap();
}

/// Comments right beside a parenthesis.
#[test]
fn imports_tables_commented_beside_parentheses() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_changed(
        &source,
        13,
        "UPDATE sqlite_schema
         SET sql = replace(replace(sql, '(', '( /**/'), ')', ' /* note */)')
         WHERE name = 'library_meta'",
    );
    import(&source, &dir.path().join("library.db")).unwrap();
}

/// SQLite here reads a journal or WAL beside the file a link leads to, so
/// one beside the link, which another system would read, is refused rather
/// than passed over.
#[cfg(unix)]
#[test]
fn hub_refuses_journal_beside_link() {
    for name in ["library.db", "server.db"] {
        for suffix in ["-wal", "-journal"] {
            let (dir, source) = v01_hub(HUB, 13);
            let linked = dir.path().join("linked");
            std::fs::create_dir(&linked).unwrap();
            for file in ["library.db", "server.db"] {
                std::os::unix::fs::symlink(source.join(file), linked.join(file)).unwrap();
            }
            std::fs::write(linked.join(format!("{name}{suffix}")), b"").unwrap();
            let why = hub_refusal(dir.path(), &linked);
            assert!(
                why.contains("a journal or WAL is at"),
                "{name}{suffix}: {why}"
            );
        }
    }
}

/// A link that leads to another, with a WAL beside the one between,
/// which no system's SQLite reads.
#[cfg(unix)]
#[test]
fn refuses_wal_beside_link_between() {
    let dir = folder();
    for name in ["real", "between", "linked"] {
        std::fs::create_dir(dir.path().join(name)).unwrap();
    }
    v01_library(&dir.path().join("real/v01.db"), 13);
    std::os::unix::fs::symlink("../real/v01.db", dir.path().join("between/v01.db")).unwrap();
    std::os::unix::fs::symlink("../between/v01.db", dir.path().join("linked/v01.db")).unwrap();
    std::fs::write(dir.path().join("between/v01.db-wal"), b"").unwrap();
    let why = refusal(dir.path(), &dir.path().join("linked/v01.db"));
    assert!(why.contains("between/v01.db-wal"), "{why}");
}

/// A WAL link that leads nowhere is refused, not passed over, which would
/// import the library without what is in its WAL.
#[cfg(unix)]
#[test]
fn refuses_dangling_wal_link() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 13);
    std::os::unix::fs::symlink("gone", dir.path().join("v01.db-wal")).unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("No such file"), "{why}");
}

/// A file named in another case than it was saved in is no link, on a
/// system whose folders do not tell cases apart, so its WAL is read.
#[test]
fn imports_wal_of_file_named_in_another_case() {
    let dir = folder();
    v01_library(&dir.path().join("V01.db"), 13);
    std::fs::write(dir.path().join("V01.db-wal"), b"").unwrap();
    let source = dir.path().join("v01.db");
    if !source.exists() {
        return;
    }
    import(&source, &dir.path().join("library.db")).unwrap();
}

/// A folder named as a WAL is may be a source's WAL under a spelling that
/// folders may not tell from the source's own: `Café` here, and `Cafe`
/// with a combining accent there.
#[test]
fn hub_refuses_destination_named_as_sidecar() {
    let (dir, source) = v01_hub(HUB, 13);
    #[cfg(unix)]
    {
        std::fs::rename(source.join("library.db"), dir.path().join("Caf\u{e9}")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("Caf\u{e9}"), source.join("library.db"))
            .unwrap();
    }
    let before = files(dir.path());
    for name in ["Cafe\u{301}-wal", "v02-WAL", "v02.db-shm", "v02-journal"] {
        let imported = import_hub(&source, &dir.path().join(name));
        let Err(Error::Refused(why)) = imported else {
            panic!("imported, or failed otherwise: {imported:?}");
        };
        assert!(
            why.contains("named as a database's journal or WAL is"),
            "{why}"
        );
        assert_eq!(files(dir.path()), before);
    }
}

/// What SQLite made of a library left with commits in its WAL, and no
/// `-shm`, in a folder no one may write to: nothing is made beside it.
#[cfg(unix)]
#[test]
fn imports_wal_without_writing_beside_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = folder();
    let (live, source) = (dir.path().join("live"), dir.path().join("v01"));
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(&source).unwrap();
    v01_library(&live.join("library.db"), 13);
    let db = Connection::open(live.join("library.db")).unwrap();
    db.pragma_update(None, "journal_mode", "WAL").unwrap();
    db.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    db.execute("UPDATE server SET name = 'Only in the WAL'", [])
        .unwrap();
    for file in ["library.db", "library.db-wal"] {
        std::fs::copy(live.join(file), source.join(file)).unwrap();
    }
    drop(db);
    let before =
        ["library.db", "library.db-wal"].map(|file| std::fs::read(source.join(file)).unwrap());
    let mode = |mode| {
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o500);
    let destination = dir.path().join("library.db");
    let imported = import(&source.join("library.db"), &destination);
    mode(0o700);
    imported.unwrap();
    assert_eq!(files(&source), ["library.db", "library.db-wal"]);
    assert_eq!(
        ["library.db", "library.db-wal"].map(|file| std::fs::read(source.join(file)).unwrap()),
        before
    );
    let imported = Connection::open(&destination).unwrap();
    let others: i64 = one(
        &imported,
        "SELECT count(*) FROM server WHERE name <> 'Only in the WAL'",
    );
    assert_eq!(others, 0);
    let mode = std::fs::metadata(&destination)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn refuses_dangling_reference() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 14);
    Connection::open(&source)
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO device_skip_choice
               (target_id, action_uuid, sync_object_id, signature, updated_at_ms, rev)
             VALUES (99, zeroblob(16), 1, 'changed on both', 1, 1);",
        )
        .unwrap();
    let why = refusal(dir.path(), &source);
    assert!(why.contains("refers to a row that is gone"), "{why}");
}

#[test]
fn refuses_existing_destination() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 13);
    std::fs::write(dir.path().join("library.db"), b"kept").unwrap();
    let imported = import(&source, &dir.path().join("library.db"));
    assert!(matches!(imported, Err(Error::Refused(_))), "{imported:?}");
    assert_eq!(
        std::fs::read(dir.path().join("library.db")).unwrap(),
        b"kept"
    );
    assert_eq!(files(dir.path()), ["library.db", "v01.db"]);
}

/// A row the migration to 15 cannot carry: an edit of a field past its
/// first value.
#[test]
fn failed_migration_writes_nothing() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_library(&source, 14);
    Connection::open(&source)
        .unwrap()
        .execute(
            "INSERT INTO metadata_edit
               (entity_kind, entity_id, field, value, ordinal, actor_kind, edited_at_ms, rev)
             VALUES ('recording', 1, 'genre', 'Post-Rock', 1, 'person', 1794776470000, 7)",
            [],
        )
        .unwrap();
    let imported = import(&source, &dir.path().join("library.db"));
    assert!(
        matches!(
            imported,
            Err(Error::Store(ritornel_store::Error::MigrationFailed {
                version: 15,
                ..
            }))
        ),
        "{imported:?}"
    );
    assert_eq!(files(dir.path()), ["v01.db"]);
}

/// A hub's `v0.1` data folder: the invented library at `schema`, and a
/// `server.db` that is `server`'s, with a sync choice of each kind and an
/// ejection of the library's player.
fn v01_hub(server: [u8; 16], schema: usize) -> (TempDir, PathBuf) {
    let dir = folder();
    let source = dir.path().join("v01");
    std::fs::create_dir(&source).unwrap();
    v01_library(&source.join("library.db"), schema);
    let db = Connection::open(source.join("server.db")).unwrap();
    db.execute_batch(include_str!("fixtures/v01_server.sql"))
        .unwrap();
    for (version, (name, checksum)) in (1..).zip(V01_MIGRATIONS) {
        db.execute(
            "INSERT INTO schema_migration (version, name, checksum, applied_at_ms)
             VALUES (?1, ?2, unhex(?3), 1000)",
            params![version, name, checksum],
        )
        .unwrap();
    }
    db.execute(
        "INSERT INTO server_identity
           (id, server_id, signing_key, public_key, name, role, library_id, created_at_ms)
         VALUES (1, ?1, zeroblob(32), zeroblob(32), 'Desk', 'hub', ?2, 1000)",
        params![server, [0x02_u8; 16]],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_choice
           (target_pid, action_pid, sync_object_id, signature, choice, updated_at_ms)
         VALUES (?1, ?2, 1, 'changed on both', 'skip', 4000),
                (?1, ?3, 1, 'changed on both', 'keep_library', 4001)",
        params![PLAYER, [0xc1_u8; 16], [0xc2_u8; 16]],
    )
    .unwrap();
    db.execute(
        "INSERT INTO sync_eject (target_pid, ejected_at_ms) VALUES (?1, 5000)",
        [PLAYER],
    )
    .unwrap();
    (dir, source)
}

/// Runs `sql` on the `name` database in the folder `source`.
fn change(source: &Path, name: &str, sql: &str) {
    Connection::open(source.join(name))
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

/// Imports the hub in `source` into `v02` beside it, which must fail with
/// nothing written there or beside it, and says how.
fn hub_failure(dir: &Path, source: &Path) -> Error {
    let before = files(dir);
    let error = import_hub(source, &dir.join("v02")).unwrap_err();
    assert_eq!(files(dir), before, "a failed import left something behind");
    error
}

/// [`hub_failure`], which must be a refusal, and why.
fn hub_refusal(dir: &Path, source: &Path) -> String {
    match hub_failure(dir, source) {
        Error::Refused(why) => why,
        other => panic!("failed otherwise: {other:?}"),
    }
}

#[test]
fn hub_import_preserves_current_placement() {
    let (dir, source) = v01_hub(HUB, 16);
    change(
        &source,
        "library.db",
        "UPDATE assignment SET superseded_at_ms = 100 WHERE source_item_id = 1;
         INSERT INTO identity_decision
           (id, action, source_item_id, method, resolver_version, normalizer_version,
            evidence_json, needs_review, actor_kind, decided_at_ms, rev)
         VALUES (90, 'bind', 1, 'user', 1, 1, json_object('across_albums', json('{}')),
                 1, 'agent', 100, 7);
         INSERT INTO assignment
           (source_item_id, recording_id, appearance_id, decision_id, effective_from_ms, rev)
         VALUES (1, 18, NULL, 90, 100, 7);
         UPDATE source_item SET current_recording_id = 18 WHERE id = 1;",
    );
    let destination = dir.path().join("v02");
    import_hub(&source, &destination).unwrap();
    let db = Connection::open(destination.join("library.db")).unwrap();
    assert_eq!(one::<i64>(&db, "SELECT count(*) FROM placement"), 3);
    assert!(one::<bool>(
        &db,
        "SELECT recording_id = 18 AND track_id IS NULL AND method = 'user'
                AND by_user AND needs_review AND across_albums AND rev = 7
         FROM placement WHERE source_item_id = 1"
    ));
}

#[test]
fn hub_takes_skip_choices_and_ejections_into_library() {
    let (dir, source) = v01_hub(HUB, 13);
    let destination = dir.path().join("v02");
    let (copied, ledger) = import_hub(&source, &destination).unwrap();
    assert_eq!(
        ledger.rows("sync_choice", Some("library.db device_skip_choice")),
        1
    );
    assert_eq!(
        ledger.rows("sync_eject", Some("library.db device.ejected_at_ms")),
        1
    );
    assert!(
        copied
            .tables
            .contains(&("device_skip_choice".to_owned(), 1)),
        "{copied}"
    );
    let library = Connection::open(destination.join("library.db")).unwrap();
    let skip: (Vec<u8>, i64, String, i64, i64) = library
        .query_row(
            "SELECT c.action_uuid, c.device_object_id, c.signature, c.updated_at_ms,
                    c.rev = (SELECT rev FROM library_meta)
             FROM device_skip_choice c JOIN device t ON t.id = c.device_id
             WHERE t.public_uuid = ?1",
            [PLAYER],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        skip,
        (vec![0xc1; 16], 1, "changed on both".to_owned(), 4000, 1)
    );
    let ejected: i64 = library
        .query_row(
            "SELECT ejected_at_ms FROM device WHERE public_uuid = ?1",
            [PLAYER],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(ejected, 5000);
    drop(library);
    assert_eq!(files(&destination), ["library.db", "server.db"]);
    assert_eq!(files(dir.path()), ["v01", "v02"]);
    #[cfg(unix)]
    for name in ["library.db", "server.db"] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(destination.join(name))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&destination)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    ServerStore::open(
        &destination.join("server.db"),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
    LibraryStore::open(
        &destination.join("library.db"),
        Id::from_bytes(HUB),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .unwrap();
}

/// Into a folder that is there, the two files and nothing else.
#[test]
fn hub_imports_into_existing_folder() {
    let (dir, source) = v01_hub(HUB, 13);
    let destination = dir.path().join("v02");
    std::fs::create_dir(&destination).unwrap();
    import_hub(&source, &destination).unwrap();
    assert_eq!(files(&destination), ["library.db", "server.db"]);
}

#[test]
fn hub_refuses_empty_destination() {
    let (_dir, source) = v01_hub(HUB, 13);
    let imported = import_hub(&source, Path::new(""));
    assert!(matches!(imported, Err(Error::Refused(_))), "{imported:?}");
}

/// A library a cleanly stopped server left in WAL mode, whose skip choice
/// cannot be taken, leaves nothing in the folder it was to go into.
#[test]
fn hub_failure_leaves_existing_folder_empty() {
    for sql in [
        "UPDATE sync_choice SET signature = ''",
        "UPDATE sync_choice SET sync_object_id = 999",
    ] {
        let (dir, source) = v01_hub(HUB, 13);
        change(&source, "library.db", "PRAGMA journal_mode = WAL");
        change(&source, "server.db", sql);
        let destination = dir.path().join("v02");
        std::fs::create_dir(&destination).unwrap();
        import_hub(&source, &destination).unwrap_err();
        assert_eq!(files(&destination), Vec::<String>::new(), "{sql}");
    }
}

/// The folder's list of files cannot be read to be written to disk, so the
/// import says so rather than that it is done.
#[cfg(unix)]
#[test]
fn hub_reports_folder_it_cannot_sync() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, source) = v01_hub(HUB, 13);
    let destination = dir.path().join("v02");
    std::fs::create_dir(&destination).unwrap();
    let mode = |mode| {
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o300);
    // Whoever may read any folder cannot be kept from this one.
    let readable = std::fs::File::open(&destination).is_ok();
    let imported = import_hub(&source, &destination);
    mode(0o700);
    if readable {
        return;
    }
    let Err(Error::Io(error)) = imported else {
        panic!("imported, or failed otherwise: {imported:?}");
    };
    assert!(error.to_string().contains("may not be on disk"), "{error}");
}

/// A device's ejection the library did not hold takes the library's
/// revision, as the server gives one it records; one it held keeps its own.
#[test]
fn hub_stamps_new_ejection_with_library_revision() {
    for (held, kept) in [("NULL", false), ("5000", true)] {
        let (dir, source) = v01_hub(HUB, 14);
        change(
            &source,
            "library.db",
            &format!("UPDATE sync_target SET rev = 0, ejected_at_ms = {held}"),
        );
        let destination = dir.path().join("v02");
        import_hub(&source, &destination).unwrap();
        let library = Connection::open(destination.join("library.db")).unwrap();
        let (rev, library_rev): (i64, i64) = library
            .query_row(
                "SELECT t.rev, m.rev FROM device t, library_meta m WHERE t.public_uuid = ?1",
                [PLAYER],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_ne!(library_rev, 0);
        assert_eq!(rev, if kept { 0 } else { library_rev }, "{held}");
    }
}

/// A server that has no role yet, which the library names as its hub: `v0.2`
/// finishes making it the hub when it starts.
#[test]
fn hub_imports_unassigned_server_library_names() {
    let (dir, source) = v01_hub(HUB, 13);
    change(
        &source,
        "server.db",
        "UPDATE server_identity SET role = 'unassigned', library_id = NULL",
    );
    import_hub(&source, &dir.path().join("v02")).unwrap();
}

#[test]
fn hub_refuses_server_that_is_not_hub() {
    for sql in [
        "UPDATE server_identity SET role = 'satellite'",
        "UPDATE server_identity SET library_id = zeroblob(16)",
        "UPDATE server_identity SET role = 'unassigned';
         INSERT INTO hub_link
           (id, hub_server_id, hub_public_key, hub_name, library_id, hub_epoch, routes_json,
            token, linked_at_ms)
         VALUES (1, zeroblob(16), zeroblob(32), 'Other', zeroblob(16), 1, '[]', 'token', 1)",
    ] {
        let (dir, source) = v01_hub(HUB, 13);
        change(&source, "server.db", sql);
        let why = hub_refusal(dir.path(), &source);
        assert!(why.contains("not the library's hub's"), "{sql}: {why}");
    }
}

#[test]
fn hub_refuses_another_servers_library() {
    let (dir, source) = v01_hub([0x09; 16], 13);
    let why = hub_refusal(dir.path(), &source);
    assert!(why.contains("not the library's hub's"), "{why}");
}

/// A folder made where SQLite looks for the source's WAL would leave the
/// source unreadable.
#[test]
fn hub_refuses_destination_at_source_sidecar() {
    let (_dir, source) = v01_hub(HUB, 13);
    let before = files(&source);
    for name in [
        "server.db-wal",
        "library.db-journal",
        "Server.db-SHM",
        "server.db",
    ] {
        let imported = import_hub(&source, &source.join(name));
        let Err(Error::Refused(why)) = imported else {
            panic!("imported, or failed otherwise: {imported:?}");
        };
        assert!(why.contains("would put a file or folder at"), "{why}");
        assert_eq!(files(&source), before);
    }
    V01Server::open(&source.join("server.db")).unwrap();
}

#[test]
fn hub_refuses_skip_choice_or_ejection_of_unknown_device() {
    for sql in [
        "UPDATE sync_choice SET target_pid = zeroblob(16) WHERE choice = 'skip'",
        "UPDATE sync_eject SET target_pid = zeroblob(16)",
    ] {
        let (dir, source) = v01_hub(HUB, 13);
        change(&source, "server.db", sql);
        let why = hub_refusal(dir.path(), &source);
        assert!(why.contains("the library does not have"), "{sql}: {why}");
    }
}

#[test]
fn hub_refuses_skip_choice_of_missing_object() {
    let (dir, source) = v01_hub(HUB, 13);
    change(
        &source,
        "server.db",
        "UPDATE sync_choice SET sync_object_id = 999",
    );
    let why = hub_refusal(dir.path(), &source);
    assert!(
        why.contains("device_skip_choice refers to a row that is gone"),
        "{why}"
    );
}

/// An empty signature, and a skip the library holds already.
#[test]
fn hub_fails_skip_choice_library_does_not_take() {
    for (schema, library_sql, server_sql) in [
        (13, "", "UPDATE sync_choice SET signature = ''"),
        (
            14,
            "INSERT INTO device_skip_choice
               (target_id, action_uuid, sync_object_id, signature, updated_at_ms, rev)
             VALUES (1, X'c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1', 1, 'older', 1, 1)",
            "",
        ),
    ] {
        let (dir, source) = v01_hub(HUB, schema);
        change(&source, "library.db", library_sql);
        change(&source, "server.db", server_sql);
        let failed = hub_failure(dir.path(), &source);
        assert!(
            matches!(
                failed,
                Error::Copy {
                    from: "sync_choice",
                    into: "device_skip_choice",
                    ..
                }
            ),
            "{failed:?}"
        );
    }
}

/// An ejection the library holds already is kept, and one that differs,
/// earlier or later, refused.
#[test]
fn hub_refuses_ejection_library_holds_otherwise() {
    for (held, refused) in [(5000, false), (6000, true), (4000, true)] {
        let (dir, source) = v01_hub(HUB, 14);
        change(
            &source,
            "library.db",
            &format!("UPDATE sync_target SET ejected_at_ms = {held}"),
        );
        if refused {
            let why = hub_refusal(dir.path(), &source);
            assert!(
                why.contains("differs from the one the library holds"),
                "{why}"
            );
        } else {
            import_hub(&source, &dir.path().join("v02")).unwrap();
        }
    }
}

#[test]
fn cli_imports_hub() {
    let (dir, source) = v01_hub(HUB, 13);
    let destination = dir.path().join("v02");
    let output = Command::new(env!("CARGO_BIN_EXE_ritornel-migrate"))
        .arg("hub")
        .arg("--src")
        .arg(&source)
        .arg("--dst")
        .arg(&destination)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "exit {:?}\nstdout:\n{stdout}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("device_skip_choice"), "{stdout}");
    assert!(stdout.contains("sync_choice"), "{stdout}");
    assert_eq!(files(&destination), ["library.db", "server.db"]);
}

/// `source`, the invented library at schema 16, with `sql` run on it past
/// the triggers that keep its history as it was written, which are then made
/// again as they were.
fn v01_rewritten(source: &Path, sql: &str) {
    v01_library(source, 16);
    let db = Connection::open(source).unwrap();
    let triggers: Vec<(String, String)> = db
        .prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'trigger'")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for (name, _) in &triggers {
        db.execute_batch(&format!("DROP TRIGGER \"{name}\""))
            .unwrap();
    }
    db.execute_batch(sql).unwrap();
    assert!(db.changes() > 0);
    for (_, made) in &triggers {
        db.execute_batch(made).unwrap();
    }
}

/// Imports `source`, which `v01_rewritten` changed, into `dir`.
fn imported(dir: &Path, source: &Path) -> Connection {
    let destination = dir.join("library.db");
    import(source, &destination).unwrap();
    Connection::open(&destination).unwrap()
}

#[test]
fn refuses_listen_without_detail_row() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        "DELETE FROM observation_listen WHERE observation_id = 4",
    );
    let why = refusal(dir.path(), &source);
    assert!(why.contains("listen 4 says other than its record"), "{why}");
}

#[test]
fn refuses_listen_whose_detail_row_disagrees() {
    for column in [
        "track_duration_ms = 1",
        "pause_count = 3",
        "end_position_ms = 7",
        "boot_id = X'00000000000000000000000000000000'",
        "audio_asset_id = NULL",
        "queued_appearance_id = NULL",
    ] {
        let dir = folder();
        let source = dir.path().join("v01.db");
        v01_rewritten(
            &source,
            &format!("UPDATE observation_listen SET {column} WHERE observation_id = 4"),
        );
        let why = refusal(dir.path(), &source);
        assert!(
            why.contains("listen 4 says other than its record"),
            "{column}: {why}"
        );
    }
}

#[test]
fn refuses_listen_record_without_boot() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        "UPDATE history_observation SET payload_json = json_remove(payload_json, '$.boot')
         WHERE id = 4",
    );
    let why = refusal(dir.path(), &source);
    assert!(why.contains("listen that cannot be read"), "{why}");
}

#[test]
fn stream_keeps_only_fields_its_type_names() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        "UPDATE history_observation
         SET payload_json = json_set(payload_json, '$.user_agent', 'MARKED_AGENT',
                                     '$.userName', 'MARKED_NAME')
         WHERE id = 910",
    );
    let db = imported(dir.path(), &source);
    let record: String = one(&db, "SELECT record FROM history_observation WHERE id = 910");
    let mut keys: Vec<String> = object(&Value::Text(record.clone()))
        .keys()
        .cloned()
        .collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "album",
            "artist",
            "endedAt",
            "msPlayed",
            "reasonEnd",
            "title",
            "trackUri"
        ]
    );
    assert!(!record.contains("MARKED"), "{record}");
    serde_json::from_str::<ritornel_contract::SpotifyStream>(&record).unwrap();
}

#[test]
fn refuses_stream_whose_payload_disagrees() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        "UPDATE history_observation SET payload_json = json_set(payload_json, '$.title', 'Other')
         WHERE id = 910",
    );
    let why = refusal(dir.path(), &source);
    assert!(
        why.contains("stream 910 says other than its record"),
        "{why}"
    );
}

#[test]
fn refuses_stream_whose_payload_holds_what_its_rows_leave_out() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        "UPDATE history_observation
         SET payload_json = json_set(payload_json, '$.shuffle', json('true')) WHERE id = 910",
    );
    let why = refusal(dir.path(), &source);
    assert!(
        why.contains("stream 910 says other than its record"),
        "{why}"
    );
}

#[test]
fn refuses_correction_record_its_reader_cannot_read() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        r#"UPDATE history_observation SET payload_json = '{"reason":7}' WHERE id = 3"#,
    );
    let why = refusal(dir.path(), &source);
    assert!(why.contains("observation 3 makes a record unread"), "{why}");
}

#[test]
fn log_line_keeps_its_line_and_host_zone() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        r#"UPDATE history_observation
           SET payload_json = '{"line":"01.flac 1794780005","hostZone":"Europe/Paris"}'
           WHERE id = 900"#,
    );
    let db = imported(dir.path(), &source);
    let (zone, record): (String, String) = db
        .query_row(
            "SELECT host_zone, record FROM history_observation WHERE id = 900",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(zone, "Europe/Paris");
    assert_eq!(
        object(&Value::Text(record))["line"],
        json!("01.flac 1794780005")
    );
}

#[test]
fn refuses_log_line_whose_line_is_null() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        r#"UPDATE history_observation SET payload_json = '{"line":null}' WHERE id = 900"#,
    );
    let why = refusal(dir.path(), &source);
    assert!(
        why.contains("log line 900 holds a line that is not text"),
        "{why}"
    );
}

#[test]
fn refuses_log_line_whose_source_item_or_endpoint_disagrees_with_sync_object() {
    for sql in [
        "UPDATE history_observation SET source_item_id = NULL WHERE id = 900",
        "UPDATE history_observation SET source_item_id = 2 WHERE id = 900",
        "INSERT INTO history_endpoint (id, public_id, kind, name, rev)
           VALUES (991, randomblob(16), 'device_log', 'second', 9);
         INSERT INTO sync_target
           (id, public_id, kind, family, removable, name, setup, endpoint_id, format_json,
            id3v1, layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
            log_clock, created_at_ms, rev)
           SELECT 99, randomblob(16), kind, family, removable, 'other', setup, 991, format_json,
                  id3v1, layout, music_root, when_full, on_connect, read_plays, scrobble_plays,
                  log_clock, created_at_ms, 9
           FROM sync_target WHERE id = 1;
         INSERT INTO sync_target_epoch (id, target_id, number, root_pid, started_at_ms, rev)
           VALUES (99, 99, 1, randomblob(16), 100, 9);
         INSERT INTO sync_object
           (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
           SELECT 99, 99, 99, appearance_id, source_item_id, source_revision_id,
                  'b.flac', projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, 9
           FROM sync_object WHERE id = 1;
         UPDATE observation_device_log SET sync_object_id = 99 WHERE observation_id = 900;",
    ] {
        let dir = folder();
        let source = dir.path().join("v01.db");
        v01_rewritten(&source, sql);
        let why = refusal(dir.path(), &source);
        assert!(
            why.contains("device_log") || why.contains("other than its record"),
            "{sql}: {why}"
        );
    }
}

#[test]
fn migrates_consecutive_counter_reads_and_multi_rev_log_read_header() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        "INSERT INTO device_counter_read (id, endpoint_id, read_at_ms, host_server_id, rev)
         VALUES (2, 90, 1794780010000, 1, 9);
         INSERT INTO device_counter_snapshot
           (id, endpoint_id, read_id, sync_object_id, object_key, kind, at_ms,
            play_count, rating, rev)
         VALUES (2, 90, 2, 1, 'Music/Moss Arcade/Tin Weather/01.flac', 'read',
                 1794780010000, 2, 0, 9);
         UPDATE device_log_read SET rev = 10 WHERE id = 1;
         UPDATE device_log_segment SET rev = 11 WHERE read_id = 1;
         INSERT INTO device_log_segment
           (id, read_id, endpoint_id, log_name, generation, byte_offset, bytes, rev)
         SELECT 2, read_id, endpoint_id, log_name, generation, byte_offset + 100,
                X'deadbeef', 12
         FROM device_log_segment WHERE read_id = 1 LIMIT 1;",
    );
    let db = imported(dir.path(), &source);
    let counter_snaps: Vec<(i64, i64, String)> = db
        .prepare(
            "SELECT id, read_id, object_key FROM device_counter_snapshot
             WHERE read_id IS NOT NULL ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(counter_snaps.len(), 2);
    assert_ne!(counter_snaps[0].1, counter_snaps[1].1);

    let counter_obs_read: i64 = db
        .query_row(
            "SELECT device_read_id FROM history_observation WHERE kind = 'device_counter'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(counter_obs_read, counter_snaps[0].1);

    let log_revs: Vec<(i64, Option<i64>, i64)> = db
        .prepare(
            "SELECT segment_ordinal, byte_offset, rev
             FROM device_read WHERE kind = 'log' ORDER BY segment_ordinal",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        log_revs,
        vec![(0, None, 10), (1, Some(0), 11), (2, Some(100), 12)]
    );
    let src = Connection::open(&source).unwrap();
    history_is_lossless(&src, &db);
}

#[test]
fn migrates_play_event_is_ours_including_device_counter() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        "INSERT INTO play_event
           (id, public_id, listener_id, recording_id, appearance_id, source_item_id,
            event_at_utc_ms, time_anchor, clock_basis, zone_basis, calendar_basis,
            not_before_ms, not_after_ms, evidence_class, outcome, counts, count_basis,
            play_rule_version, grouper_version, excluded, rev)
         VALUES
           (1, randomblob(16), 1, 10, 13, 3, 1794776400000, 'start', 'source_utc',
            'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 3),
           (2, randomblob(16), 1, 10, 13, 1, 1794776500000, 'start', 'hub_age',
            'captured', 'zone', NULL, NULL, 'observed', 'listened', 1, 'play_rule', 1, 6, 0, 7),
           (3, randomblob(16), 1, 10, 13, 1, 1794780004000, 'end', 'device_wall',
            'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'device_position', 1, 6, 0, 8),
           (4, randomblob(16), 1, NULL, NULL, NULL, 1794779920000, 'end', 'source_utc',
            'none', 'none', NULL, NULL, 'observed', 'listened', 1, 'play_rule', 1, 6, 0, 8),
           (5, randomblob(16), 1, 10, 13, 1, NULL, 'none', 'none', 'none', 'none',
            1794780002000, 1794780006000, 'observed', 'listened', 1, 'source_verdict', 1, 6, 0, 8);
         INSERT INTO play_event_observation (id, play_event_id, observation_id, role, rev)
         VALUES
           (1, 1, 1, 'primary', 3),
           (2, 2, 4, 'primary', 7),
           (3, 3, 900, 'primary', 8),
           (4, 4, 910, 'primary', 8),
           (5, 5, 920, 'primary', 8);",
    );
    let db = imported(dir.path(), &source);
    let rows: Vec<(i64, i64)> = db
        .prepare("SELECT id, is_ours FROM play_event ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, vec![(1, 0), (2, 1), (3, 1), (4, 0), (5, 1)]);
}

#[test]
fn dual_same_ms_retag_preserves_pruned_and_journal_lineage() {
    let dir = folder();
    let source = dir.path().join("v01.db");
    v01_rewritten(
        &source,
        "UPDATE sync_object SET ended_at_ms = 1794780010000, end_reason = 'replaced' WHERE id = 1;
         INSERT INTO sync_object
           (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms,
            ended_at_ms, end_reason, rev)
         SELECT 2, target_id, epoch_id, 21, 2, 2,
                'Glass Harbor/Harbor Fog/01 Salt Lantern.flac', projection_key, size_bytes,
                sampled_hash, file_hash, written_at_ms, 1794780010000, 'replaced', rev
         FROM sync_object WHERE id = 1;
         INSERT INTO sync_object
           (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         SELECT 3, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                object_key, projection_key, size_bytes, sampled_hash, file_hash, 1794780010000, rev
         FROM sync_object WHERE id = 1;
         INSERT INTO sync_object
           (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
            object_key, projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
         SELECT 4, target_id, epoch_id, appearance_id, source_item_id, source_revision_id,
                object_key, projection_key, size_bytes, sampled_hash, file_hash, 1794780010000, rev
         FROM sync_object WHERE id = 2;
         INSERT INTO sync_action
           (id, public_id, run_id, target_id, ordinal, kind, reason, appearance_id, source_item_id,
            source_revision_id, object_id, object_key, projection_key, bytes, expect_old_bytes,
            expect_old_sampled, expect_new_bytes, expect_new_sampled, expect_new_hash, state,
            detail_json, issued_at_ms, ended_at_ms, rev)
         SELECT 2, randomblob(16), run_id, target_id, 1, 'retag', 'metadata', 21, 2, 2, 2,
                'Glass Harbor/Harbor Fog/01 Salt Lantern.flac', projection_key, bytes, 1000,
                zeroblob(32), expect_new_bytes, expect_new_sampled, expect_new_hash, 'done',
                '{}', 1794780010000, 1794780010000, rev
         FROM sync_action WHERE id = 1;",
    );
    let db = imported(dir.path(), &source);
    let lineage: Vec<(i64, Option<i64>)> = db
        .prepare("SELECT id, replaces_object_id FROM device_object ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        lineage,
        vec![(1, None), (2, None), (3, Some(1)), (4, Some(2))]
    );
}

#[test]
fn prunes_orphan_artists_sole_credits_across_schemas() {
    for schema in [14, 15, 16] {
        let dir = folder();
        let source = dir.path().join("v01.db");
        v01_library(&source, schema);
        let db = Connection::open(&source).unwrap();
        let (orphan_bare, orphan_credited) = if schema < 15 {
            db.execute_batch(
                "INSERT INTO artist (id, public_id, redirect_to_id, canonical_id, display_name, rev)
                 VALUES
                   (101, X'aa000000000040008000000000000101', NULL, 101, 'Silent Drift', 2),
                   (102, X'aa000000000040008000000000000102', NULL, 102, 'Paper Anchor', 2);
                 INSERT INTO artist_credit (id, display_text, rev)
                 VALUES (102, 'Paper Anchor', 2);
                 INSERT INTO artist_credit_name
                   (id, artist_credit_id, position, artist_id, credited_name, rev)
                 VALUES (102, 102, 0, 102, 'Paper Anchor', 2);",
            )
            .unwrap();
            (101 * 8 + 1, 102 * 8 + 1)
        } else {
            let (e1, e2) = (101 * 8 + 1, 102 * 8 + 1);
            db.execute_batch(&format!(
                "INSERT INTO entity (id, kind, public_uuid, rev) VALUES
                   ({e1}, 'artist', X'aa000000000040008000000000000101', 2),
                   ({e2}, 'artist', X'aa000000000040008000000000000102', 2);
                 INSERT INTO artist (id, public_id, display_name, rev) VALUES
                   ({e1}, X'aa000000000040008000000000000101', 'Silent Drift', 2),
                   ({e2}, X'aa000000000040008000000000000102', 'Paper Anchor', 2);
                 INSERT INTO artist_credit (id, display_text, rev)
                 VALUES (102, 'Paper Anchor', 2);
                 INSERT INTO artist_credit_name
                   (id, artist_credit_id, position, artist_id, credited_name, rev)
                 VALUES (102, 102, 0, {e2}, 'Paper Anchor', 2);"
            ))
            .unwrap();
            (e1, e2)
        };
        drop(db);
        let destination = dir.path().join("library.db");
        let copied = import(&source, &destination).unwrap();
        assert_eq!(copied.pruned_artists, 2, "schema {schema}");
        assert_eq!(copied.pruned_artist_credits, 1, "schema {schema}");
        let printed = copied.to_string();
        assert!(printed.contains("pruned orphan artists"), "{printed}");
        assert!(
            printed.contains("pruned orphan artist credits"),
            "{printed}"
        );

        let out = Connection::open(&destination).unwrap();
        assert_eq!(
            one::<i64>(
                &out,
                &format!(
                    "SELECT count(*) FROM entity WHERE id IN ({orphan_bare}, {orphan_credited})"
                )
            ),
            0
        );
        assert_eq!(
            one::<i64>(
                &out,
                &format!(
                    "SELECT count(*) FROM artist WHERE id IN ({orphan_bare}, {orphan_credited})"
                )
            ),
            0
        );
        assert_eq!(
            one::<i64>(&out, "SELECT count(*) FROM artist_credit WHERE id = 102"),
            0
        );
        assert_eq!(
            one::<i64>(
                &out,
                "SELECT count(*) FROM artist_credit_name WHERE artist_credit_id = 102"
            ),
            0
        );
        assert_eq!(
            one::<i64>(&out, "SELECT count(*) FROM pragma_foreign_key_check"),
            0
        );
    }
}

#[test]
fn preserves_artists_for_every_reference_kind() {
    // Pre-0015 keep conditions (schema 14) + sync_rule query_json edge cases.
    let dir14 = folder();
    let src14 = dir14.path().join("v01-14.db");
    v01_library(&src14, 14);
    let listen_payload = concat!(
        "{\"v\":1,\"listener\":\"a1a1a1a1-a1a1-a1a1-a1a1-a1a1a1a1a1a1\",",
        "\"appearance\":\"71717171-7171-7171-7171-717171717171\",",
        "\"asset\":\"81818181-8181-8181-8181-818181818181\",\"copyKind\":\"master\",",
        "\"sourceItem\":\"91919191-9191-9191-9191-919191919191\",\"sourceRevision\":1,",
        "\"seekCount\":0,\"pauseCount\":0,\"contextKind\":\"artist\",",
        "\"contextRef\":\"aa000000-0000-4000-8000-000000000114\",\"shuffle\":false,",
        "\"listenId\":\"f0f0f0f0-f0f0-f0f0-f0f0-f0f0f0f0f050\",",
        "\"playedOnServer\":\"01010101-0101-0101-0101-010101010101\",",
        "\"startedAtMs\":1794776500000,\"startedMonoMs\":1000000,",
        "\"boot\":\"babababa-baba-baba-baba-babababababa\",\"startReason\":\"user_pick\",",
        "\"startPositionMs\":0,\"trackDurationMs\":200000,\"msPlayed\":100000,",
        "\"heardRanges\":[[0,100000]],\"maxPositionMs\":100000,\"endPositionMs\":100000,",
        "\"endReason\":\"stopped\",\"endedAtMs\":1794776600000,\"endedMonoMs\":1100000}"
    );
    let conflict_album = "{\"v\":1,\"contextKind\":\"album\",\
        \"contextRef\":\"aa000000-0000-4000-8000-000000000198\"}";
    let conflict_artist = "{\"v\":1,\"contextKind\":\"artist\",\
        \"contextRef\":\"aa000000-0000-4000-8000-000000000119\"}";
    let listen_album = concat!(
        "{\"v\":1,\"listener\":\"a1a1a1a1-a1a1-a1a1-a1a1-a1a1a1a1a1a1\",",
        "\"appearance\":\"71717171-7171-7171-7171-717171717171\",",
        "\"asset\":\"81818181-8181-8181-8181-818181818181\",\"copyKind\":\"master\",",
        "\"sourceItem\":\"91919191-9191-9191-9191-919191919191\",\"sourceRevision\":1,",
        "\"seekCount\":0,\"pauseCount\":0,\"contextKind\":\"album\",",
        "\"contextRef\":\"aa000000-0000-4000-8000-000000000119\",\"shuffle\":false,",
        "\"listenId\":\"f0f0f0f0-f0f0-f0f0-f0f0-f0f0f0f0f051\",",
        "\"playedOnServer\":\"01010101-0101-0101-0101-010101010101\",",
        "\"startedAtMs\":1794776500000,\"startedMonoMs\":1000000,",
        "\"boot\":\"babababa-baba-baba-baba-babababababa\",\"startReason\":\"user_pick\",",
        "\"startPositionMs\":0,\"trackDurationMs\":200000,\"msPlayed\":100000,",
        "\"heardRanges\":[[0,100000]],\"maxPositionMs\":100000,\"endPositionMs\":100000,",
        "\"endReason\":\"stopped\",\"endedAtMs\":1794776600000,\"endedMonoMs\":1100000}"
    );
    let rule_direct = concat!(
        "{\"list\":\"songs\",\"query\":{\"filter\":{\"version\":1,\"where\":",
        "{\"is\":\"by_artist\",\"artistId\":\"AA000000-0000-4000-8000-000000000115\"}}}}"
    );
    let rule_escaped = concat!(
        "{\"list\":\"songs\",\"query\":{\"text\":\"aa000000-0000-4000-8000-000000000199\",",
        "\"filter\":{\"version\":1,\"where\":{\"is\":\"all\",\"of\":[",
        "{\"is\":\"by_artist\",",
        "\"\\u0061rtistId\":\"\\u0061a000000-0000-4000-8000-000000000116\"},",
        "{\"is\":\"artists\",",
        "\"artistIds\":[\"art_aa000000000040008000000000000117\"]},",
        "{\"is\":\"with_artist\",",
        "\"artistId\":\"artist_aa000000000040008000000000000118\"},",
        "{\"is\":\"rated_at_least\",\"rating\":80,",
        "\"artistId\":\"aa000000-0000-4000-8000-000000000198\"}]}}}}"
    );
    Connection::open(&src14)
        .unwrap()
        .execute_batch(&format!(
            "INSERT INTO picture (id, public_id, content_hash, mime_type, size_bytes, rev)
             VALUES (50, X'cc000000000040008000000000000050', X'5050', 'image/png', 10, 2);
             INSERT INTO picture_folder (id, public_id, server_id, name, created_at_ms, rev)
             VALUES (50, X'dd000000000040008000000000000050', 1, 'portraits', 100, 2);
             INSERT INTO artist
               (id, public_id, redirect_to_id, canonical_id, display_name, rev)
             VALUES
               (101, X'aa000000000040008000000000000101', NULL, 101, 'Keep Picture', 2),
               (102, X'aa000000000040008000000000000102', NULL, 102, 'Keep Key', 2),
               (103, X'aa000000000040008000000000000103', NULL, 103, 'Keep Heard Direct', 2),
               (104, X'aa000000000040008000000000000104', NULL, 104, 'Keep Heard Lib', 2),
               (105, X'aa000000000040008000000000000105', NULL, 105, 'Keep Multi A', 2),
               (106, X'aa000000000040008000000000000106', NULL, 106, 'Keep Multi B', 2),
               (107, X'aa000000000040008000000000000107', NULL, 107, 'Keep Rec Credit', 2),
               (108, X'aa000000000040008000000000000108', NULL, 108, 'Keep Rel Credit', 2),
               (109, X'aa000000000040008000000000000109', NULL, 109, 'Keep Track Credit', 2),
               (110, X'aa000000000040008000000000000110', 111, 111, 'Keep Redirect From', 2),
               (111, X'aa000000000040008000000000000111', NULL, 111, 'Keep Redirect To', 2),
               (112, X'aa000000000040008000000000000112', NULL, 112, 'Keep Active Edit', 2),
               (113, X'aa000000000040008000000000000113', NULL, 113, 'Keep Withdrawn', 2),
               (114, X'aa000000000040008000000000000114', NULL, 114, 'Keep Listen Ctx', 2),
               (115, X'aa000000000040008000000000000115', NULL, 115, 'Keep Sync Rule', 2),
               (116, X'aa000000000040008000000000000116', NULL, 116, 'Keep Escaped', 2),
               (117, X'aa000000000040008000000000000117', NULL, 117, 'Keep Art Prefix', 2),
               (118, X'aa000000000040008000000000000118', NULL, 118, 'Keep Artist Pfx', 2),
               (119, X'aa000000000040008000000000000119', NULL, 119, 'Keep Conflict', 2),
               (198, X'aa000000000040008000000000000198', NULL, 198, 'Prune Wrong Pred', 2),
               (199, X'aa000000000040008000000000000199', NULL, 199, 'Prune Text Only', 2);
             INSERT INTO artist_credit (id, display_text, rev) VALUES
               (101, 'Keep Picture', 2),
               (105, 'Keep Multi A & Keep Multi B', 2),
               (107, 'Keep Rec Credit', 2),
               (108, 'Keep Rel Credit', 2),
               (109, 'Keep Track Credit', 2);
             INSERT INTO artist_credit_name
               (id, artist_credit_id, position, artist_id, credited_name, rev)
             VALUES
               (101, 101, 0, 101, 'Keep Picture', 2),
               (105, 105, 0, 105, 'Keep Multi A', 2),
               (106, 105, 1, 106, 'Keep Multi B', 2),
               (107, 107, 0, 107, 'Keep Rec Credit', 2),
               (108, 108, 0, 108, 'Keep Rel Credit', 2),
               (109, 109, 0, 109, 'Keep Track Credit', 2);
             INSERT INTO artist_picture
               (artist_id, kind, picture_id, folder_id, path, matched_by, rev)
             VALUES (101, 'portrait', 50, 50, '101/portrait.png', 'name', 2);
             INSERT INTO artist_key (key_kind, key_value, artist_id, normalizer_version, rev)
             VALUES ('name', 'keep key', 102, 1, 2);
             INSERT INTO heard_artist (id, artist_id, name_key, name, library_artist_id, rev)
             VALUES
               (103, 103, NULL, NULL, NULL, 2),
               (104, NULL, 'keep heard lib', 'Keep Heard Lib', 104, 2);
             INSERT INTO recording
               (id, public_id, redirect_to_id, canonical_id, display_title,
                display_artist_credit_id, rev)
             VALUES (50, X'ee000000000040008000000000000050', NULL, 50, 'Rec Ref', 107, 2);
             INSERT INTO release
               (id, public_id, release_group_id, redirect_to_id, canonical_id, display_title,
                display_artist_credit_id, rev)
             VALUES (50, X'ee000000000040008000000000000051', 1, NULL, 50, 'Rel Ref', 108, 2);
             INSERT INTO track_appearance
               (id, public_id, recording_id, release_id, redirect_to_id, canonical_id,
                display_title, display_artist_credit_id, rev)
             VALUES (50, X'ee000000000040008000000000000052', 50, 50, NULL, 50, 'Trk', 109, 2);
             INSERT INTO metadata_edit
               (id, entity_kind, entity_id, field, value, ordinal, actor_kind, edited_at_ms,
                withdrawn_at_ms, rev)
             VALUES
               (50, 'artist', 112, 'display_name', 'Edited', 0, 'person', 100, NULL, 2),
               (51, 'artist', 113, 'display_name', 'Withdrawn', 0, 'person', 100, 200, 2);
             INSERT INTO history_observation
               (id, endpoint_id, source_key, kind, source_item_id, listener_id,
                captured_at_utc_ms, received_at_utc_ms, zone_basis, payload_json, rev)
             VALUES
               (950, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f050', 'listen', 1, 1,
                1794776600000, 1794776601000, 'none', '{listen_payload}', 7),
               (951, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f051', 'listen', 1, 1,
                1794776600000, 1794776601000, 'none', '{listen_album}', 7);
             INSERT INTO observation_listen
               (observation_id, played_on_server_id, source_revision_no, queued_appearance_id,
                audio_asset_id, copy_kind, started_at_utc_ms, ended_at_utc_ms, started_mono_ms,
                ended_mono_ms, boot_id, start_reason, start_position_ms, end_position_ms,
                max_position_ms, track_duration_ms, ms_played, heard_ranges_json,
                heard_ranges_approximate, seek_count, pause_count, end_reason,
                context_kind, context_ref, shuffle, rev)
             VALUES
               (950, 1, 1, 1, 1, 'master', 1794776500000, 1794776600000, 1000000, 1100000,
                X'babababababababababababababababa', 'user_pick', 0, 100000, 100000, 200000,
                100000, '[[0,100000]]', 0, 0, 0, 'stopped', 'artist',
                X'aa000000000040008000000000000114', 0, 7),
               (951, 1, 1, 1, 1, 'master', 1794776500000, 1794776600000, 1000000, 1100000,
                X'babababababababababababababababa', 'user_pick', 0, 100000, 100000, 200000,
                100000, '[[0,100000]]', 0, 0, 0, 'stopped', 'album',
                X'aa000000000040008000000000000119', 0, 7);
             INSERT INTO history_ingest_conflict
               (id, endpoint_id, source_key, existing_observation_id, payload_json,
                received_at_utc_ms, rev)
             VALUES
               (1, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f051', 951, '{conflict_album}',
                1794776602000, 7),
               (2, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f051', 951, '{conflict_artist}',
                1794776603000, 7);
             INSERT INTO sync_rule
               (id, public_id, target_id, role, position, query_json, unit, rev)
             VALUES
               (50, X'bb000000000040008000000000000050', 1, 'always', 1,
                '{rule_direct}', 'tracks', 8),
               (51, X'bb000000000040008000000000000051', 1, 'always', 2,
                '{rule_escaped}', 'tracks', 8);"
        ))
        .unwrap();
    let dst14 = dir14.path().join("library.db");
    let copied14 = import(&src14, &dst14).unwrap();
    assert_eq!(copied14.pruned_artists, 2);
    assert_eq!(copied14.pruned_artist_credits, 0);
    let out14 = Connection::open(&dst14).unwrap();
    assert_eq!(
        one::<i64>(&out14, "SELECT count(*) FROM artist WHERE id >= 809"),
        19
    );
    assert_eq!(
        one::<i64>(&out14, "SELECT count(*) FROM artist_credit WHERE id >= 101"),
        5
    );

    // Post-0015 keep conditions (schema 16): entity_origin_memory, entity_emptied_memory,
    // entity_successor, and active/withdrawn entity_merge in curation_decision.
    let dir16 = folder();
    let src16 = dir16.path().join("v01-16.db");
    v01_library(&src16, 16);
    Connection::open(&src16)
        .unwrap()
        .execute_batch(
            "INSERT INTO entity (id, kind, public_uuid, rev) VALUES
               (961, 'artist', X'aa000000000040008000000000000120', 2),
               (969, 'artist', X'aa000000000040008000000000000121', 2),
               (977, 'artist', X'aa000000000040008000000000000122', 2),
               (985, 'artist', X'aa000000000040008000000000000123', 2),
               (993, 'artist', X'aa000000000040008000000000000124', 2),
               (1001, 'artist', X'aa000000000040008000000000000125', 2),
               (1009, 'artist', X'aa000000000040008000000000000126', 2),
               (1017, 'artist', X'aa000000000040008000000000000127', 2),
               (1025, 'artist', X'aa000000000040008000000000000128', 2);
             INSERT INTO artist (id, public_id, display_name, rev) VALUES
               (961, X'aa000000000040008000000000000120', 'Keep Origin Mem', 2),
               (969, X'aa000000000040008000000000000121', 'Keep Emptied Mem', 2),
               (977, X'aa000000000040008000000000000122', 'Keep Succ From', 2),
               (985, X'aa000000000040008000000000000123', 'Keep Succ To', 2),
               (993, X'aa000000000040008000000000000124', 'Keep Active Merge From', 2),
               (1001, X'aa000000000040008000000000000125', 'Keep Active Merge To', 2),
               (1009, X'aa000000000040008000000000000126', 'Keep Withdrawn Merge From', 2),
               (1017, X'aa000000000040008000000000000127', 'Keep Withdrawn Merge To', 2),
               (1025, X'aa000000000040008000000000000128', 'Keep Post15 Conflict', 2);
             INSERT INTO history_ingest_conflict
               (id, endpoint_id, source_key, existing_observation_id, payload_json,
                received_at_utc_ms, rev)
             VALUES
               (1, 1, X'f0f0f0f0f0f0f0f0f0f0f0f0f0f0f050', 900,
                '{\"v\":1,\"contextKind\":\"artist\",
                  \"contextRef\":\"aa000000-0000-4000-8000-000000000128\"}',
                1794776603000, 7);
             INSERT INTO entity_origin_memory (entity_id, source_item_id, rev)
             VALUES (961, 1, 2);
             INSERT INTO entity_emptied_memory (entity_id, source_item_id, rev)
             VALUES (969, 1, 2);
             INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             VALUES (977, 'artist', 985, 2);
             INSERT INTO curation_decision
               (id, public_uuid, kind, decision_origin, actor_kind, record,
                withdraws_id, decided_at_ms, rev)
             VALUES
               (900, X'dd000000000040008000000000000900', 'entity_merge', 'actor', 'person',
                '{\"entityKind\":\"artist\",\"fromEntityId\":993,\"toEntityId\":1001}',
                NULL, 100, 2),
               (901, X'dd000000000040008000000000000901', 'entity_merge', 'actor', 'person',
                '{\"entityKind\":\"artist\",\"fromEntityId\":1009,\"toEntityId\":1017}',
                NULL, 100, 2),
               (902, X'dd000000000040008000000000000902', 'withdraw', 'actor', 'person',
                '{}', 901, 200, 2);",
        )
        .unwrap();
    let dst16 = dir16.path().join("library.db");
    let copied16 = import(&src16, &dst16).unwrap();
    assert_eq!(copied16.pruned_artists, 0);
    assert_eq!(copied16.pruned_artist_credits, 0);
    let out16 = Connection::open(&dst16).unwrap();
    assert_eq!(
        one::<i64>(&out16, "SELECT count(*) FROM artist WHERE id >= 961"),
        9
    );
}

#[test]
fn preserves_artists_from_server_playback_contexts() {
    let (dir, source) = v01_hub([0x01; 16], 16);
    change(
        &source,
        "library.db",
        "INSERT INTO entity (id, kind, public_uuid, rev) VALUES
           (961, 'artist', X'aa000000000040008000000000000130', 2),
           (969, 'artist', X'aa000000000040008000000000000131', 2),
           (977, 'artist', X'aa000000000040008000000000000132', 2);
         INSERT INTO artist (id, public_id, display_name, rev) VALUES
           (961, X'aa000000000040008000000000000130', 'Keep Queue Ctx', 2),
           (969, X'aa000000000040008000000000000131', 'Keep Staging Ctx', 2),
           (977, X'aa000000000040008000000000000132', 'Prune Album Ctx', 2);",
    );
    change(
        &source,
        "server.db",
        "INSERT INTO queue_entry
           (id, player_pid, public_id, appearance_pid, position,
            context_kind, context_ref, added_at_ms)
         VALUES
           (1, X'01010101010101010101010101010101', X'11111111111140008000000000000001',
            X'22222222222240008000000000000001', 0, 'artist',
            X'aa000000000040008000000000000130', 1000),
           (2, X'01010101010101010101010101010101', X'11111111111140008000000000000002',
            X'22222222222240008000000000000002', 1, 'album',
            X'aa000000000040008000000000000132', 1001);
         INSERT INTO listen_staging
           (id, listen_id, listener_pid, played_on_server_pid, player_pid,
            appearance_pid, asset_pid, copy_kind, source_item_pid, source_revision_no,
            started_at_utc_ms, started_mono_ms, boot_id, start_reason,
            start_position_ms, track_duration_ms, context_kind, context_ref,
            shuffle, checkpoint_position_ms, checkpoint_at_ms)
         VALUES
           (1, X'33333333333340008000000000000001', X'44444444444440008000000000000001',
            X'01010101010101010101010101010101', X'01010101010101010101010101010101',
            X'55555555555540008000000000000001', X'66666666666640008000000000000001',
            'master', X'77777777777740008000000000000001', 1, 1000, 100,
            X'88888888888840008000000000000001', 'user_pick', 0, 200000, 'artist',
            X'aa000000000040008000000000000131', 0, 500, 1500);",
    );
    let standalone = dir.path().join("standalone.db");
    assert_eq!(
        import(&source.join("library.db"), &standalone)
            .unwrap()
            .pruned_artists,
        3
    );

    let v02 = dir.path().join("v02");
    let (copied, _) = import_hub(&source, &v02).unwrap();
    assert_eq!(copied.pruned_artists, 1);
    let out = Connection::open(v02.join("library.db")).unwrap();
    assert_eq!(
        one::<i64>(&out, "SELECT count(*) FROM artist WHERE id IN (961, 969)"),
        2
    );
    assert_eq!(
        one::<i64>(&out, "SELECT count(*) FROM artist WHERE id = 977"),
        0
    );
}

#[test]
fn normalizer_version_comes_from_versions_setting_and_rejects_invalid() {
    let cases = [
        (
            Some(r#"{"extractor":1,"resolver":2,"normalizer":3}"#),
            Ok(3),
        ),
        (None, Ok(1)),
        (Some(r#"{"extractor":1,"resolver":2}"#), Ok(1)),
        (Some(r#"{"extractor":1,"normalizer":null}"#), Ok(1)),
        (Some(r#"{"normalizer":"3"}"#), Err(())),
        (Some(r#"{"normalizer":0}"#), Err(())),
        (Some(r#"{"normalizer":-1}"#), Err(())),
        (Some(r#"{"normalizer":1.5}"#), Err(())),
        (Some("[]"), Err(())),
    ];
    for (idx, (setting, expected)) in cases.into_iter().enumerate() {
        let (dir, source) = v01_hub([0x01; 16], 16);
        let lib = source.join("library.db");
        match setting {
            Some(json) => change(
                &source,
                "library.db",
                &format!(
                    "INSERT INTO library_setting (key, value_json, rev)
                     VALUES ('identity.versions', '{json}', 2)
                     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json;"
                ),
            ),
            None => change(
                &source,
                "library.db",
                "DELETE FROM library_setting WHERE key = 'identity.versions';",
            ),
        }
        let dst = dir.path().join(format!("out-{idx}.db"));
        let res = import(&lib, &dst);
        match expected {
            Ok(ver) => {
                res.unwrap();
                let out = Connection::open(&dst).unwrap();
                assert_eq!(
                    one::<i64>(&out, "SELECT normalizer_version FROM library_meta"),
                    ver,
                    "case {idx}: {setting:?}"
                );
            }
            Err(()) => {
                assert!(
                    matches!(res, Err(Error::Refused(_))),
                    "case {idx}: {setting:?} => {res:?}"
                );
            }
        }
    }
}

#[test]
fn rejects_invalid_identity_versions_bytes_before_migration_0005() {
    for (idx, expr) in [
        "CAST(X'80' AS TEXT)",
        "'{'",
        "'{\"normalizer\":\"bad\"}'",
        "'{\"normalizer\":0}'",
    ]
    .into_iter()
    .enumerate()
    {
        let dir = folder();
        let src = dir.path().join(format!("pre5-{idx}.db"));
        {
            let mut db = Connection::open(&src).unwrap();
            in_place(&mut db, 2).unwrap();
            db.execute_batch(include_str!("fixtures/library/0002.sql"))
                .unwrap();
            in_place(&mut db, 4).unwrap();
            db.execute_batch(&format!(
                "UPDATE library_setting SET value_json = {expr} WHERE key = 'identity.versions';"
            ))
            .unwrap();
        }
        let dst = dir.path().join(format!("out-{idx}.db"));
        let res = import(&src, &dst);
        assert!(
            matches!(res, Err(Error::Refused(_))),
            "pre-0005 case {idx} ({expr}): {res:?}"
        );
    }
}

#[test]
fn retired_and_scrobble_subject_placements_backfill_release_links() {
    let dir = folder();
    let (source, destination) = (dir.path().join("v01.db"), dir.path().join("v02.db"));
    v01_library(&source, 16);
    let db = Connection::open(&source).unwrap();
    db.execute_batch(
        "UPDATE source_item SET retired_at_ms = 1794776500000 WHERE id = 2;
         INSERT INTO entity (id, kind, public_uuid, rev)
           VALUES (90, 'recording', randomblob(16), 4);
         INSERT INTO recording (id, public_id, display_title, rev)
           VALUES (90, randomblob(16), 'Albumless', 4);
         INSERT INTO source_item
           (id, public_id, source_instance_id, item_kind, provider_key, first_seen_at_ms, rev)
           VALUES (4, randomblob(16), 2, 'scrobble_subject', '[\"Moss Arcade\",\"\",\"Albumless\"]',
                   1794776510000, 4);
         INSERT INTO identity_decision
           (id, action, source_item_id, method, resolver_version, normalizer_version,
            evidence_json, needs_review, actor_kind, decided_at_ms, rev)
           VALUES (40, 'bind', 4, 'scrobble_text', 1, 1, '{}', 0, 'resolver', 1794776510000, 4);
         INSERT INTO assignment
           (id, source_item_id, recording_id, appearance_id, decision_id, effective_from_ms, rev)
           VALUES (40, 4, 90, NULL, 40, 1794776510000, 4);",
    )
    .unwrap();
    drop(db);

    import(&source, &destination).unwrap();
    let imported = Connection::open(&destination).unwrap();
    assert_eq!(
        listed(
            &imported,
            "SELECT p.source_item_id, si.item_kind, si.retired_at_ms IS NOT NULL,
                    p.track_id, p.release_id, p.release_group_id
             FROM placement p JOIN source_item si ON si.id = p.source_item_id
             ORDER BY p.source_item_id"
        ),
        vec![
            vec![
                Value::Integer(1),
                Value::Text("file".to_owned()),
                Value::Integer(0),
                Value::Integer(13),
                Value::Integer(12),
                Value::Integer(11),
            ],
            vec![
                Value::Integer(2),
                Value::Text("file".to_owned()),
                Value::Integer(1),
                Value::Integer(21),
                Value::Integer(20),
                Value::Integer(19),
            ],
            vec![
                Value::Integer(3),
                Value::Text("scrobble_subject".to_owned()),
                Value::Integer(0),
                Value::Integer(13),
                Value::Integer(12),
                Value::Integer(11),
            ],
            vec![
                Value::Integer(4),
                Value::Text("scrobble_subject".to_owned()),
                Value::Integer(0),
                Value::Null,
                Value::Null,
                Value::Null,
            ],
        ]
    );
}
