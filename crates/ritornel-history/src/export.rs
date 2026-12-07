//! The export of the record: what was heard, said and corrected, in files
//! a program that knows nothing of Ritornel can read. See "Export" in
//! docs/internals/history.md.
//!
//! ```text
//! manifest.json        what this is: its format and version, the library, and
//!                      the endpoints, listeners and sources the lines name
//! observations.jsonl   every observation, oldest first: a listen, an import
//!                      record, a line of a player's log or a correction, with
//!                      the record as it was received
//! ratings.jsonl        every rating and love as it was said, a clearing included
//! deliveries.jsonl     every play sent, or to be sent, to a service such as
//!                      Last.fm: what was sent and what became of it
//! runs.jsonl           every archive of streams applied, such as Spotify's,
//!                      with its ledger: whether it is in force
//! run_streams.jsonl    the streams each run's archive held
//! plays.csv            the plays derived from them, as a plain table
//! ```
//!
//! A stream is a `stream_import` whose line has a `stream` object: what
//! only a stream knows. It is in force while a run that held it is: one whose
//! newest ledger entry in runs.jsonl is `applied`.
//!
//! A line of a player's log has a `deviceLog` object. One whose `file` is
//! `null` resolved to no file Ritornel wrote, and makes no play. Another's
//! play ended at `endedAtWall`, interpreted under `logClock` (`local` in the
//! listener's zone then or else `clock.hostZone` / `record.hostZone`, or
//! `utc` directly), when that end is no earlier than `file.writtenAt` and no
//! later than `readAt` or `file.endedAt`. Otherwise it is undated. Its play
//! instant is `end - min(positionMs, trackDurationMs)`. It counts by
//! `positionMs` of `trackDurationMs`, unless it may repeat a line held before.
//!
//! A play derived from a counter-based player's usage delta is a
//! `device_counter` with a `deviceCounter` object (`objectKey`, `readAt`,
//! `playOrdinal`, `playCount`, `rating`, `notBefore`, `notAfter`, and
//! `file`). Counter plays are undated
//! (`played_at_utc` is empty in `plays.csv`, with the `[notBefore, notAfter]`
//! window preserved in `observations.jsonl`) and count by `source_verdict`.
//!
//! An observation is named by its endpoint and its source key, never by
//! the ID of a play, which a rebuild can change. The observations and the ratings are the record; the plays are derived
//! from it, by the rule the manifest names, and are there to be used at
//! once. The deliveries are what the record needs besides to derive again,
//! without Ritornel, which plays there are, which observations make each,
//! and whether each counts: a play Ritornel scrobbled comes back in an
//! import as its echo, which joins the play rather than making another.
//! In `plays.csv`, `endpoint` and `external_key` identify the primary
//! observation. `corroborated_by` lists the others as space-separated
//! `endpoint:external_key` pairs. Display names come from the play's track
//! appearance, or the queued appearance for an unbound listen. The title
//! and artist can fall back to the recording. Missing names are taken
//! from the primary import when available.
//!
//! An import can echo a listen's delivery when all of these hold:
//! - the delivery went to the import's own endpoint, and may have arrived:
//!   its state is `sending`, `accepted` or `unknown`;
//! - the import was played at a whole second, and that second is the
//!   delivery's `sentTimestamp`;
//! - the import names the same track as the delivery was sent under, or as
//!   the service took it: the artist and the title each equal once made a
//!   key. `same_track` in `ritornel-domain` removes emoji presentation
//!   selectors (`U+FE0E`, `U+FE0F`) and compares `words_key`: Unicode NFKC
//!   and lower case, with "&" read as "and", punctuation that parts words
//!   (such as a hyphen or slash) made a space, other punctuation and symbols
//!   removed, and each run of white space made one space (a name with no
//!   letter or digit keeps its punctuation).
//!
//! Within each import endpoint, `pair_echoes` pairs as many eligible
//! imports and delivered listens as possible, one to one, preferring active
//! imports over excluded duplicates and processing imports and candidate
//! listens in ascending observation order to break ties deterministically.
//! A paired import corroborates the listen's play. An excess echo remains a
//! separate play.
//!
//! Every file is read in one read transaction on a connection of its own,
//! so the export is of one moment and holds up neither the writer nor the
//! readers.

use std::io::{BufWriter, Write};
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Row};
use serde_json::{Value, json};

use crate::history_store::{CounterRecord, LineRecord, ListenRecord};
use crate::history_streams::runs_in_force;
use crate::{Error, Id};
use ritornel_contract::SpotifyStream;
use ritornel_store::HistorySnapshotToken;
use ritornel_store::history_record::{ScrobbleRecord, unpack_raw};

/// The format's name, in the manifest.
pub const EXPORT_FORMAT: &str = "ritornel-record";

/// The format's version. A change a reader of one version would misread is
/// the next. Version 2 added `deliveries.jsonl`, and version 3 streams,
/// `runs.jsonl` and `run_streams.jsonl`. Version 4 added the lines of
/// players' logs. Version 5 added device counter plays (`deviceCounter`).
/// Version 6 names a stream's kind `stream_import` and a counter play's
/// `device_counter`, and gives a scrobble's `record` as the reply it came in.
pub const EXPORT_VERSION: u32 = 6;

/// How many of each were written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Exported {
    pub observations: u64,
    pub ratings: u64,
    pub deliveries: u64,
    pub runs: u64,
    pub run_streams: u64,
    pub plays: u64,
}

impl crate::History<'_> {
    /// Writes the record into the folder `into`, which must exist and be
    /// empty, as of the last commit before this began. `now_ms` is the time
    /// the manifest gives.
    pub fn export_record(&self, into: &Path, now_ms: i64) -> Result<Exported, Error> {
        let connection = self.location().open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.execute_batch("BEGIN")?;
        // The plays are exported only whole, never while they are rebuilt.
        let whole = HistorySnapshotToken::take(&connection)?;
        let exported = Exported {
            observations: observations(&connection, &into.join("observations.jsonl"))?,
            ratings: ratings(&connection, &into.join("ratings.jsonl"))?,
            deliveries: deliveries(&connection, &into.join("deliveries.jsonl"))?,
            runs: runs(&connection, &into.join("runs.jsonl"))?,
            run_streams: run_streams(&connection, &into.join("run_streams.jsonl"))?,
            plays: plays(&connection, &whole, &into.join("plays.csv"))?,
        };
        let manifest = manifest(&connection, self.library_id(), now_ms, exported)?;
        connection.execute_batch("COMMIT")?;
        let mut file = create(&into.join("manifest.json"))?;
        serde_json::to_writer_pretty(&mut file, &manifest)?;
        finish(file)?;
        Ok(exported)
    }
}

fn create(path: &Path) -> Result<BufWriter<std::fs::File>, Error> {
    Ok(BufWriter::new(
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(Error::Io)?,
    ))
}

fn finish(file: BufWriter<std::fs::File>) -> Result<(), Error> {
    file.into_inner()
        .map_err(|error| Error::Io(error.into_error()))?
        .sync_all()
        .map_err(Error::Io)
}

fn line(file: &mut BufWriter<std::fs::File>, value: &Value) -> Result<(), Error> {
    serde_json::to_writer(&mut *file, value)?;
    file.write_all(b"\n").map_err(Error::Io)
}

/// Sets a field of a JSON object.
fn put(value: &mut Value, field: &str, to: Value) {
    if let Some(object) = value.as_object_mut() {
        object.insert(field.to_owned(), to);
    }
}

/// A public ID as its UUID, or a key of any other length as hex.
fn key(bytes: Option<Vec<u8>>) -> Value {
    match bytes {
        Some(bytes) => match <[u8; 16]>::try_from(bytes.as_slice()) {
            Ok(id) => Value::String(crate::Id::from_bytes(id).to_string()),
            Err(_) => Value::String(hex(&bytes)),
        },
        None => Value::Null,
    }
}

/// Bytes as lower-case hex, always: a source key is shown so whatever its
/// length.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Unix milliseconds as UTC, to the millisecond.
fn utc(ms: Option<i64>) -> Value {
    ms.and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
        .map_or(Value::Null, |at| Value::String(at.to_string()))
}

/// `YYYYMMDD` as `YYYY-MM-DD`.
fn date(day: Option<i64>) -> Value {
    day.map_or(Value::Null, |day| {
        Value::String(format!(
            "{:04}-{:02}-{:02}",
            day / 10_000,
            day / 100 % 100,
            day % 100
        ))
    })
}

fn manifest(
    connection: &Connection,
    library_id: crate::Id,
    now_ms: i64,
    exported: Exported,
) -> Result<Value, Error> {
    let list = |sql: &str, row: fn(&Row<'_>) -> rusqlite::Result<Value>| -> Result<Value, Error> {
        let mut statement = connection.prepare(sql)?;
        let rows = statement.query_map([], row)?;
        Ok(Value::Array(rows.collect::<Result<_, _>>()?))
    };
    // The rules the plays were derived by: more than one before a
    // rebuild has caught up.
    let versions = |column: &str| -> Result<Vec<i64>, Error> {
        let mut statement = connection.prepare(&format!(
            "SELECT DISTINCT {column} FROM play_event ORDER BY {column}"
        ))?;
        let rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let mut zone_periods = Vec::new();
    let mut stmt =
        connection.prepare("SELECT public_uuid, zone_periods_json FROM listener ORDER BY id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let listener_key = key(row.get(0)?);
        let json_text: String = row.get(1)?;
        for p in crate::history_store::parse_zone_periods(&json_text)? {
            zone_periods.push(json!({
                "listener": listener_key,
                "zone": p.zone,
                "from": utc(p.from_ms),
                "until": utc(p.to_ms),
            }));
        }
    }
    Ok(json!({
        "format": EXPORT_FORMAT,
        "version": EXPORT_VERSION,
        "exportedAt": utc(Some(now_ms)),
        "libraryId": library_id.to_string(),
        "files": {
            "observations.jsonl": { "lines": exported.observations },
            "ratings.jsonl": { "lines": exported.ratings },
            "deliveries.jsonl": { "lines": exported.deliveries },
            "runs.jsonl": { "lines": exported.runs },
            "run_streams.jsonl": { "lines": exported.run_streams },
            "plays.csv": {
                "rows": exported.plays,
                "playRuleVersions": versions("play_rule_version")?,
                "grouperVersions": versions("grouper_version")?,
            },
        },
        "servers": list(
            "SELECT public_uuid, name FROM server ORDER BY id",
            |row| Ok(json!({ "id": key(row.get(0)?), "name": row.get::<_, String>(1)? })),
        )?,
        "endpoints": list(
            "SELECT e.public_uuid, e.kind, e.name, e.player_uuid, s.public_uuid
             FROM history_endpoint e LEFT JOIN server s ON s.id = e.server_id ORDER BY e.id",
            |row| Ok(json!({
                "id": key(row.get(0)?),
                "kind": row.get::<_, String>(1)?,
                "name": row.get::<_, String>(2)?,
                "player": key(row.get(3)?),
                "server": key(row.get(4)?),
            })),
        )?,
        "listeners": list(
            "SELECT public_uuid, name FROM listener ORDER BY id",
            |row| Ok(json!({ "id": key(row.get(0)?), "name": row.get::<_, String>(1)? })),
        )?,
        "sources": list(
            "SELECT public_uuid, kind, name FROM source WHERE role = 'items' ORDER BY id",
            |row| {
                Ok(json!({
                    "id": key(row.get(0)?),
                    "kind": row.get::<_, String>(1)?,
                    "name": row.get::<_, String>(2)?,
                }))
            },
        )?,
        // Where each listener was, as they said: what a play with no zone
        // of its own is dated in.
        "zonePeriods": zone_periods,
    }))
}

/// A source item: a file by its path under its source's root, or what a
/// service's play or love was of, by the text the service gave, which is
/// what its key holds.
fn item_of(id: Option<Vec<u8>>, kind: String, key_text: String, source: Option<Vec<u8>>) -> Value {
    let subject = (kind == "scrobble_subject")
        .then(|| serde_json::from_str::<(String, Option<String>, String)>(&key_text).ok())
        .flatten();
    let mut value = json!({
        "id": key(id),
        "kind": kind,
        "key": key_text,
        "source": key(source),
    });
    if let Some((artist, album, title)) = subject {
        put(
            &mut value,
            "subject",
            json!({ "artist": artist, "album": album, "title": title }),
        );
    }
    value
}

/// The record as it was received, which is JSON; text that is not is
/// given as text.
fn record(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned()))
}

fn observations(connection: &Connection, path: &Path) -> Result<u64, Error> {
    let mut file = create(path)?;
    let periods = crate::history_store::zone_periods(connection)?;
    let mut statement = connection.prepare(
        "SELECT o.id, e.public_uuid, o.external_key, o.kind, l.public_uuid,
                o.captured_at_ms, o.received_at_ms, o.sent_at_ms, o.clock_skew_ms,
                o.zone_name, o.zone_basis, o.utc_offset_minutes, o.local_date_ymd, o.local_hour,
                raw.raw_zstd, o.record,
                si.public_uuid, si.item_kind, si.provider_key, src.public_uuid,
                rec.public_uuid, rec.display_title, credit.display_text,
                o.sent_mono_ms, o.sent_boot_id
         FROM history_observation o
         LEFT JOIN history_observation_raw raw ON raw.observation_id = o.id
         JOIN history_endpoint e ON e.id = o.endpoint_id
         JOIN listener l ON l.id = o.listener_id
         LEFT JOIN source_item si ON si.id = o.source_item_id
         LEFT JOIN source src ON src.id = si.source_instance_id
         LEFT JOIN entity_successor s_bound ON s_bound.entity_id = si.current_recording_id
         LEFT JOIN recording rec ON rec.id = coalesce(s_bound.successor_id, si.current_recording_id)
         LEFT JOIN artist_credit credit ON credit.id = rec.display_artist_credit_id
         ORDER BY o.id",
    )?;
    let mut rows = statement.query([])?;
    let mut written = 0;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let raw_kind: String = row.get(3)?;
        let kind = match raw_kind.as_str() {
            "capture" => "listen",
            "scrobble_import" => "import",
            other => other,
        };
        let mut value = json!({
            "endpoint": key(row.get(1)?),
            "sourceKey": hex(&row.get::<_, Vec<u8>>(2)?),
            "kind": kind,
            "listener": key(row.get(4)?),
            "capturedAt": utc(row.get(5)?),
            "receivedAt": utc(row.get(6)?),
            "sentAt": utc(row.get(7)?),
            // What a listen's age is read from: the sender's monotonic clock
            // at the send, and the boot it counts from.
            "sentMonoMs": row.get::<_, Option<i64>>(23)?,
            "sentBoot": key(row.get(24)?),
            "clockSkewMs": row.get::<_, Option<i64>>(8)?,
            "zone": {
                "name": row.get::<_, Option<String>>(9)?,
                "basis": row.get::<_, String>(10)?,
                "utcOffsetMinutes": row.get::<_, Option<i64>>(11)?,
            },
            "localDate": date(row.get(12)?),
            "localHour": row.get::<_, Option<i64>>(13)?,
            // What an outside source sent, as it sent it, where it is kept;
            // otherwise the record.
            "record": match row.get::<_, Option<Vec<u8>>>(14)? {
                Some(raw) => record(&String::from_utf8_lossy(&unpack_raw(&raw)?)),
                None => record(&row.get::<_, String>(15)?),
            },
        });
        let item: Option<Vec<u8>> = row.get(16)?;
        if item.is_some() {
            put(
                &mut value,
                "item",
                item_of(item, row.get(17)?, row.get(18)?, row.get(19)?),
            );
            put(
                &mut value,
                "now",
                json!({
                    "recording": key(row.get(20)?),
                    "title": row.get::<_, Option<String>>(21)?,
                    "artist": row.get::<_, Option<String>>(22)?,
                }),
            );
        }
        let text: String = row.get(15)?;
        match raw_kind.as_str() {
            "capture" => put(&mut value, "listen", listen(connection, &text)?),
            "scrobble_import" => put(&mut value, "import", scrobble(&text)?),
            "stream_import" => put(&mut value, "import", stream(connection, id, &text)?),
            "correction" => put(&mut value, "correction", correction(connection, id)?),
            "device_log" => {
                let log = device_log(connection, id, &text, &periods)?;
                put(&mut value, "deviceLog", log);
            }
            "device_counter" => {
                let counter = device_counter(connection, id, &text)?;
                put(&mut value, "deviceCounter", counter);
            }
            _ => {}
        }
        line(&mut file, &value)?;
        written += 1;
    }
    finish(file)?;
    Ok(written)
}

fn listen(connection: &Connection, text: &str) -> Result<Value, Error> {
    let record: ListenRecord = serde_json::from_str(text)?;
    let from = record.context_ref.as_ref().map(Id::as_bytes);
    let played_from: Option<String> = connection
        .prepare_cached(
            "SELECT display_title FROM release WHERE ?1 = 'album' AND public_uuid = ?2
             UNION ALL
             SELECT display_name FROM artist WHERE ?1 = 'artist' AND public_uuid = ?2",
        )?
        .query_row((&record.context_kind, from), |row| row.get(0))
        .optional()?;
    let queued: Option<(Option<String>, Option<String>)> = connection
        .prepare_cached(
            "SELECT ta.display_title, rel.display_title FROM track ta
             LEFT JOIN release rel ON rel.id = ta.release_id
             WHERE ta.public_uuid = ?1",
        )?
        .query_row([record.appearance.as_bytes()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let (queued_title, queued_album) = queued.unwrap_or_default();
    Ok(json!({
        "playedOn": record.played_on_server.to_string(),
        "session": record.actor_session.map(|id| id.to_string()),
        "copy": record.copy_kind,
        "deviceKind": record.device_kind.map(|kind| kind.as_str()),
        "playedVia": record.via.map(|via| via.as_str()),
        "startedAt": utc(Some(record.started_at_ms)),
        "endedAt": utc(Some(record.ended_at_ms)),
        "startReason": record.start_reason,
        "endReason": record.end_reason,
        "continues": record.continues.map(|id| hex(id.as_bytes())),
        "startPositionMs": record.start_position_ms,
        "endPositionMs": record.end_position_ms,
        "maxPositionMs": record.max_position_ms,
        "trackDurationMs": record.track_duration_ms,
        "msPlayed": record.ms_played,
        "heardRanges": record.heard_ranges,
        "heardRangesApproximate": record.heard_ranges_approximate,
        "seekCount": record.seek_count,
        "pauseCount": record.pause_count,
        "playedFrom": {
            "kind": record.context_kind,
            "id": record.context_ref.map(|id| id.to_string()),
            "title": played_from,
        },
        "shuffle": record.shuffle,
        "queued": {
            "title": queued_title,
            "album": queued_album,
        },
    }))
}

/// What a scrobble's record says.
fn scrobble(text: &str) -> Result<Value, Error> {
    let record: ScrobbleRecord = serde_json::from_str(text)?;
    Ok(json!({
        "playedAt": utc(Some(record.played_at_ms)),
        "artist": record.artist,
        "album": record.album,
        "title": record.title,
        "artistMbid": record.artist_mbid,
        "albumMbid": record.album_mbid,
        "trackMbid": record.track_mbid,
    }))
}

/// What a stream's record says, with what the newest run in force that
/// held it said it was played on, or the newest undone one with none in
/// force.
fn stream(connection: &Connection, observation: i64, text: &str) -> Result<Value, Error> {
    let record: SpotifyStream = serde_json::from_str(text)?;
    let played_on: Option<(Option<String>, Option<String>, Option<String>)> = connection
        .prepare_cached(concat!(
            "SELECT platform, device_kind, via FROM import_run_stream
             WHERE observation_id = ?1
             ORDER BY run_id IN (",
            runs_in_force!(),
            ") DESC, run_id DESC LIMIT 1"
        ))?
        .query_row([observation], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    let (platform, device_kind, via) = played_on.unwrap_or_default();
    // A stream's playedAt is its end less the time it played.
    Ok(json!({
        "playedAt": utc(Some(record.ended_at_ms.saturating_sub(record.played_ms))),
        "artist": record.artist,
        "album": record.album,
        "title": record.title,
        "artistMbid": null,
        "albumMbid": null,
        "trackMbid": null,
        "stream": {
            "endedAt": utc(Some(record.ended_at_ms)),
            "msPlayed": record.played_ms,
            "reasonStart": record.reason_start,
            "reasonEnd": record.reason_end,
            "shuffle": record.shuffle,
            "skipped": record.skipped,
            "offline": record.offline,
            "offlineTimestamp": record.offline_timestamp,
            "incognito": record.incognito,
            "platform": platform,
            "deviceKind": device_kind,
            "playedVia": via,
        },
    }))
}

/// A line of a player's log: what it says, the read that brought it in and
/// the file it resolved to.
fn device_log(
    connection: &Connection,
    observation: i64,
    text: &str,
    periods: &[ritornel_domain::history::TimeZonePeriod],
) -> Result<Value, Error> {
    let line: LineRecord = serde_json::from_str(text)?;
    let mut statement = connection.prepare_cached(concat!(
        "SELECT r.read_at_ms, s.public_uuid, r.device_clock_ms, r.host_clock_ms,
                coalesce(r.host_zone, o.host_zone), o.listener_id, ",
        crate::history_store::endpoint_log_clock_sql!("o.endpoint_id"),
        ", held.object_key, held.written_at_ms, held.ended_at_ms, ta.public_uuid
         FROM history_observation o
         JOIN device_read r ON r.id = o.device_read_id AND r.kind = 'log'
         JOIN server s ON s.id = r.host_server_id
         LEFT JOIN device_object held ON held.id = o.device_object_id
         LEFT JOIN track ta ON ta.id = held.track_id
         WHERE o.id = ?1"
    ))?;
    Ok(statement.query_row([observation], |row| {
        let wall = |seconds: Option<i64>| {
            let text = seconds
                .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
                .map(|at| at.to_string());
            // A wall clock's, so no zone.
            text.map_or(Value::Null, |text| {
                Value::String(text.trim_end_matches('Z').to_owned())
            })
        };
        let device_ms: Option<i64> = row.get(2)?;
        let host_ms: Option<i64> = row.get(3)?;
        let host_zone: Option<String> = row.get(4)?;
        let listener: i64 = row.get(5)?;
        let log_clock_text: String = row.get(6)?;
        let log_clock = ritornel_domain::history::LogClock::parse(&log_clock_text)
            .unwrap_or(ritornel_domain::history::LogClock::Local);
        let agreed = device_ms.zip(host_ms).and_then(|(device_ms, host_ms)| {
            ritornel_domain::history::clock_agrees(
                ritornel_domain::key::ListenerKey::from_raw(listener),
                log_clock,
                device_ms,
                host_ms,
                host_zone.as_deref(),
                periods,
            )
        });
        let file: Option<String> = row.get(7)?;
        Ok(json!({
            "log": line.log,
            "generation": line.generation,
            "offset": line.offset,
            "endedAtWall": wall(line.ended_at),
            "logClock": log_clock.as_str(),
            "positionMs": line.position_ms,
            "trackDurationMs": line.track_length_ms,
            "path": line.path,
            "possibleRepeat": line.possible_repeat,
            "readAt": utc(row.get(0)?),
            "readBy": key(row.get(1)?),
            "clock": {
                "deviceMs": device_ms,
                "hostMs": host_ms,
                "hostZone": host_zone,
                "agreed": agreed,
            },
            "file": match file {
                None => Value::Null,
                Some(path) => json!({
                    "path": path,
                    "writtenAt": utc(row.get(8)?),
                    "endedAt": utc(row.get(9)?),
                    "appearance": key(row.get(10)?),
                }),
            },
        }))
    })?)
}

/// One play counted by a counter-based player: the counter snapshot, the read
/// that brought it in, its `[notBefore, notAfter]` window, and the managed
/// object it came from.
fn device_counter(connection: &Connection, observation: i64, text: &str) -> Result<Value, Error> {
    let counter: CounterRecord = serde_json::from_str(text)?;
    let mut statement = connection.prepare_cached(
        "SELECT s.play_count, s.rating, r.read_at_ms, srv.public_uuid,
                held.object_key, held.written_at_ms, held.ended_at_ms, ta.public_uuid
         FROM history_observation o
         JOIN device_read r ON r.id = ?2 AND r.kind = 'counter'
         JOIN device_counter_snapshot s ON s.id = ?3
         JOIN server srv ON srv.id = r.host_server_id
         LEFT JOIN device_object held ON held.id = o.device_object_id
         LEFT JOIN track ta ON ta.id = held.track_id
         WHERE o.id = ?1",
    )?;
    let at = (observation, counter.read_id, counter.snapshot_id);
    Ok(statement.query_row(at, |row| {
        let file: Option<String> = row.get(4)?;
        Ok(json!({
            "objectKey": counter.object_key,
            "playOrdinal": counter.play_ordinal,
            "playCount": row.get::<_, i64>(0)?,
            "rating": row.get::<_, i64>(1)?,
            "notBefore": utc(Some(counter.not_before_ms)),
            "notAfter": utc(Some(counter.not_after_ms)),
            "readAt": utc(row.get(2)?),
            "readBy": key(row.get(3)?),
            "file": match file {
                None => Value::Null,
                Some(object_key) => json!({
                    "key": object_key,
                    "writtenAt": utc(row.get(5)?),
                    "endedAt": utc(row.get(6)?),
                    "appearance": key(row.get(7)?),
                }),
            },
        }))
    })?)
}

fn correction(connection: &Connection, observation: i64) -> Result<Value, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT c.verb, l.public_uuid, e.public_uuid, c.target_from_ms, c.target_to_ms,
                c.clock_offset_ms, c.note, c.actor_session_uuid,
                c.verb = 'set_recording', rec.public_uuid, now.public_uuid, ta.public_uuid,
                si.public_uuid,
                CASE WHEN coalesce(sr_ta.successor_id, ta_now.recording_id) = now.id
                     THEN ta_now.public_uuid ELSE NULL END
         FROM history_adjustment c
         LEFT JOIN listener l ON l.id = c.set_listener_id
         LEFT JOIN history_endpoint e ON e.id = c.target_endpoint_id
         LEFT JOIN recording rec ON rec.id = c.recording_id
         LEFT JOIN entity_successor s_rec ON s_rec.entity_id = rec.id
         LEFT JOIN recording now ON now.id = coalesce(s_rec.successor_id, rec.id)
         LEFT JOIN track ta ON ta.id = c.track_id
         LEFT JOIN entity_successor s_ta ON s_ta.entity_id = ta.id
         LEFT JOIN track ta_now ON ta_now.id = coalesce(s_ta.successor_id, ta.id)
         LEFT JOIN entity_successor sr_ta ON sr_ta.entity_id = ta_now.recording_id
         LEFT JOIN source_item si ON si.id = c.source_item_id
         WHERE c.observation_id = ?1",
    )?;
    let mut value = statement.query_row([observation], |row| {
        let (endpoint, from, to): (Option<Vec<u8>>, Option<i64>, Option<i64>) =
            (row.get(2)?, row.get(3)?, row.get(4)?);
        let has_recording: bool = row.get(8)?;
        let mut object = json!({
            "verb": row.get::<_, String>(0)?,
            "setListener": key(row.get(1)?),
            "window": endpoint.map(|endpoint| json!({
                "endpoint": key(Some(endpoint)),
                "from": utc(from),
                "to": utc(to),
            })),
            "clockOffsetMs": row.get::<_, Option<i64>>(5)?,
            "note": row.get::<_, Option<String>>(6)?,
            "session": key(row.get(7)?),
        });
        if has_recording {
            put(
                &mut object,
                "setRecording",
                json!({
                    "recording": key(row.get(9)?),
                    "appearance": key(row.get(11)?),
                    "sourceItem": key(row.get(12)?),
                    "now": {
                        "recording": key(row.get(10)?),
                        "appearance": key(row.get(13)?),
                    },
                }),
            );
        }
        Ok(object)
    })?;
    let mut targets = connection.prepare_cached(
        "SELECT e.public_uuid, o.external_key FROM history_adjustment_target t
         JOIN history_observation o ON o.id = t.target_observation_id
         JOIN history_endpoint e ON e.id = o.endpoint_id
         WHERE t.adjustment_id = ?1 ORDER BY t.id",
    )?;
    let named = targets.query_map([observation], |row| {
        Ok(json!({
            "endpoint": key(row.get(0)?),
            "sourceKey": hex(&row.get::<_, Vec<u8>>(1)?),
        }))
    })?;
    put(
        &mut value,
        "targets",
        Value::Array(named.collect::<Result<_, _>>()?),
    );
    Ok(value)
}

fn ratings(connection: &Connection, path: &Path) -> Result<u64, Error> {
    let mut file = create(path)?;
    let mut statement = connection.prepare(
        "SELECT l.public_uuid, r.kind, r.value, r.cleared, r.rated_at_ms,
                rec.public_uuid, rec.display_title, credit.display_text,
                si.public_uuid, si.item_kind, si.provider_key, src.public_uuid,
                e.public_uuid, r.actor_kind, r.actor_session_uuid,
                now.public_uuid, now.display_title, now_credit.display_text
         FROM listener_rating r
         JOIN listener l ON l.id = r.listener_id
         LEFT JOIN recording rec ON rec.id = r.recording_id
         LEFT JOIN artist_credit credit ON credit.id = rec.display_artist_credit_id
         LEFT JOIN source_item si ON si.id = r.source_item_id
         LEFT JOIN source src ON src.id = si.source_instance_id
         LEFT JOIN history_endpoint e ON e.id = r.endpoint_id
         -- What it is of now: the recording it named, or its item's, as
         -- merges have left it.
         LEFT JOIN entity_successor s_bound
           ON s_bound.entity_id = coalesce(r.recording_id, si.current_recording_id)
         LEFT JOIN recording now
           ON now.id = coalesce(s_bound.successor_id, r.recording_id, si.current_recording_id)
         LEFT JOIN artist_credit now_credit ON now_credit.id = now.display_artist_credit_id
         ORDER BY r.id",
    )?;
    let mut rows = statement.query([])?;
    let mut written = 0;
    while let Some(row) = rows.next()? {
        let recording: Option<Vec<u8>> = row.get(5)?;
        let item: Option<Vec<u8>> = row.get(8)?;
        let value = json!({
            "listener": key(row.get(0)?),
            "kind": row.get::<_, String>(1)?,
            "value": row.get::<_, Option<i64>>(2)?,
            "cleared": row.get::<_, bool>(3)?,
            "at": utc(row.get(4)?),
            "recording": recording.is_some().then(|| -> rusqlite::Result<Value> {
                Ok(json!({
                    "id": key(recording.clone()),
                    "title": row.get::<_, Option<String>>(6)?,
                    "artist": row.get::<_, Option<String>>(7)?,
                }))
            }).transpose()?,
            "item": item.is_some().then(|| -> rusqlite::Result<Value> {
                Ok(item_of(item.clone(), row.get(9)?, row.get(10)?, row.get(11)?))
            }).transpose()?,
            "endpoint": key(row.get(12)?),
            "by": row.get::<_, Option<String>>(13)?,
            "session": key(row.get(14)?),
            "now": {
                "recording": key(row.get(15)?),
                "title": row.get::<_, Option<String>>(16)?,
                "artist": row.get::<_, Option<String>>(17)?,
            },
        });
        line(&mut file, &value)?;
        written += 1;
    }
    finish(file)?;
    Ok(written)
}

fn deliveries(connection: &Connection, path: &Path) -> Result<u64, Error> {
    let mut file = create(path)?;
    let mut statement = connection.prepare(
        "SELECT oe.public_uuid, o.external_key, de.public_uuid, d.state, d.sent_timestamp_s,
                d.artist, d.title, d.album, d.album_artist, d.track_number, d.duration_ms,
                d.accepted_artist, d.accepted_title, d.ignored_code, d.detail,
                d.attempts, d.created_at_ms, d.updated_at_ms
         FROM history_delivery d
         JOIN history_observation o ON o.id = d.observation_id
         JOIN history_endpoint oe ON oe.id = o.endpoint_id
         JOIN history_endpoint de ON de.id = d.endpoint_id
         ORDER BY d.id",
    )?;
    let mut rows = statement.query([])?;
    let mut written = 0;
    while let Some(row) = rows.next()? {
        let accepted: (Option<String>, Option<String>) = (row.get(11)?, row.get(12)?);
        let value = json!({
            // The listen sent, as observations.jsonl names it.
            "observation": {
                "endpoint": key(row.get(0)?),
                "sourceKey": hex(&row.get::<_, Vec<u8>>(1)?),
            },
            // Where it was sent: an endpoint the manifest lists.
            "destination": key(row.get(2)?),
            "state": row.get::<_, String>(3)?,
            // The time it was sent with, which is what its echo carries.
            "sentTimestamp": utc(row.get::<_, i64>(4)?.checked_mul(1000)),
            "sent": {
                "artist": row.get::<_, String>(5)?,
                "title": row.get::<_, String>(6)?,
                "album": row.get::<_, Option<String>>(7)?,
                "albumArtist": row.get::<_, Option<String>>(8)?,
                "trackNumber": row.get::<_, Option<i64>>(9)?,
                "durationMs": row.get::<_, Option<i64>>(10)?,
            },
            // The names the service took it under, which it may have
            // corrected; only once it was accepted.
            "accepted": match accepted {
                (Some(artist), Some(title)) => json!({ "artist": artist, "title": title }),
                _ => Value::Null,
            },
            "ignoredCode": row.get::<_, Option<i64>>(13)?,
            "detail": row.get::<_, Option<String>>(14)?,
            "attempts": row.get::<_, i64>(15)?,
            "recordedAt": utc(row.get(16)?),
            "updatedAt": utc(row.get(17)?),
        });
        line(&mut file, &value)?;
        written += 1;
    }
    finish(file)?;
    Ok(written)
}

/// The columns of `plays.csv`.
const PLAY_COLUMNS: [&str; 18] = [
    "play",
    "listener",
    "played_at_utc",
    "local_date",
    "zone",
    "artist",
    "title",
    "album",
    "ms_played",
    "duration_ms",
    "outcome",
    "counts",
    "excluded",
    "played_from",
    "source",
    "endpoint",
    "source_key",
    "corroborated_by",
];

/// Every run of streams applied, oldest first, with its ledger.
fn runs(connection: &Connection, path: &Path) -> Result<u64, Error> {
    let mut file = create(path)?;
    let mut statement = connection.prepare(
        "SELECT r.id, r.public_uuid, e.public_uuid, s.public_uuid, r.session_uuid, r.reader,
                r.records_hash, r.streams, r.new_streams, r.created_at_ms,
                r.state, r.applied_at_ms, r.undone_at_ms
         FROM import_run r
         JOIN history_endpoint e ON e.id = r.endpoint_id
         JOIN server s ON s.id = r.applied_by_server_id
         ORDER BY r.id",
    )?;
    let mut rows = statement.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let state: String = row.get(10)?;
        let applied_at: i64 = row.get(11)?;
        let undone_at: Option<i64> = row.get(12)?;
        let mut entries = vec![json!({ "state": "applied", "at": utc(Some(applied_at)) })];
        if state == "undone" {
            entries.push(json!({ "state": "undone", "at": utc(undone_at) }));
        }
        line(
            &mut file,
            &json!({
                "run": key(row.get(1)?),
                "endpoint": key(row.get(2)?),
                "appliedBy": key(row.get(3)?),
                "session": key(row.get(4)?),
                "reader": row.get::<_, String>(5)?,
                "recordsHash": hex(&row.get::<_, Vec<u8>>(6)?),
                "streams": row.get::<_, i64>(7)?,
                "newStreams": row.get::<_, i64>(8)?,
                "createdAt": utc(row.get(9)?),
                "ledger": entries,
            }),
        )?;
        count += 1;
    }
    finish(file)?;
    Ok(count)
}

/// The streams each run's archive held, by run and then as
/// observations.jsonl names them.
fn run_streams(connection: &Connection, path: &Path) -> Result<u64, Error> {
    let mut file = create(path)?;
    let mut statement = connection.prepare(
        "SELECT r.public_uuid, e.public_uuid, o.external_key
         FROM import_run_stream h
         JOIN import_run r ON r.id = h.run_id
         JOIN history_observation o ON o.id = h.observation_id
         JOIN history_endpoint e ON e.id = o.endpoint_id
         ORDER BY h.run_id, h.observation_id",
    )?;
    let mut rows = statement.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        line(
            &mut file,
            &json!({
                "run": key(row.get(0)?),
                "endpoint": key(row.get(1)?),
                "sourceKey": hex(&row.get::<_, Vec<u8>>(2)?),
            }),
        )?;
        count += 1;
    }
    finish(file)?;
    Ok(count)
}

fn plays(
    connection: &Connection,
    _whole: &HistorySnapshotToken,
    path: &Path,
) -> Result<u64, Error> {
    let mut file = create(path)?;
    csv_row(
        &mut file,
        PLAY_COLUMNS.iter().map(|column| (*column).to_owned()),
    )?;
    let mut statement = connection.prepare(
        "SELECT p.public_uuid, l.public_uuid, p.event_at_ms, p.local_date_ymd, p.zone_name,
                credit.display_text,
                coalesce(ta.display_title, queued.display_title, rec.display_title),
                coalesce(rel.display_title, queued_release.display_title),
                p.ms_played, p.track_duration_ms, p.outcome, p.counts, p.excluded,
                p.context_kind, e.kind, e.public_uuid, o.external_key,
                (SELECT group_concat(hex(ce.public_uuid) || ':' || hex(co.external_key), ' ')
                 FROM play_event_observation c
                 JOIN history_observation co ON co.id = c.observation_id
                 JOIN history_endpoint ce ON ce.id = co.endpoint_id
                 WHERE c.play_event_id = p.id AND c.role = 'corroborating'),
                p.recording_id IS NULL AND p.track_id IS NULL, o.kind, o.record
         FROM play_event p
         JOIN listener l ON l.id = p.listener_id
         -- Every play has a primary observation, and one that somehow had
         -- none is still a row of the table, with its source left empty.
         LEFT JOIN play_event_observation primary_one
           ON primary_one.play_event_id = p.id AND primary_one.role = 'primary'
         LEFT JOIN history_observation o ON o.id = primary_one.observation_id
         LEFT JOIN history_endpoint e ON e.id = o.endpoint_id
         -- The track as the library shows it: the play's own appearance,
         -- or for one not bound, the appearance its player's file was of, or
         -- its listen queued, before the recording's own title and credit.
         LEFT JOIN device_object held ON held.id = o.device_object_id
         LEFT JOIN track queued
           ON p.recording_id IS NULL AND queued.id = held.track_id
         LEFT JOIN release queued_release ON queued_release.id = queued.release_id
         LEFT JOIN recording rec ON rec.id = p.recording_id
         LEFT JOIN track ta ON ta.id = p.track_id
         LEFT JOIN release rel ON rel.id = ta.release_id
         LEFT JOIN artist_credit credit ON credit.id = coalesce(
           ta.display_artist_credit_id, queued.display_artist_credit_id,
           rec.display_artist_credit_id)
         ORDER BY p.event_at_ms IS NULL, p.event_at_ms, p.id",
    )?;
    let mut queued = connection.prepare_cached(
        "SELECT ac.display_text, ta.display_title, rel.display_title FROM track ta
         LEFT JOIN artist_credit ac ON ac.id = ta.display_artist_credit_id
         LEFT JOIN release rel ON rel.id = ta.release_id
         WHERE ta.public_uuid = ?1",
    )?;
    let mut rows = statement.query([])?;
    let mut written = 0;
    while let Some(row) = rows.next()? {
        // Names the library does not give: an unbound listen's from the
        // track it queued, an import's from what it named.
        let mut names: [Option<String>; 3] = [row.get(5)?, row.get(6)?, row.get(7)?];
        let found: Option<[Option<String>; 3]> = match row.get::<_, Option<String>>(19)?.as_deref()
        {
            Some("capture") if row.get(18)? => {
                let record: ListenRecord = crate::history_store::record_of(row, 20)?;
                queued
                    .query_row([record.appearance.as_bytes()], |row| {
                        Ok([row.get(0)?, row.get(1)?, row.get(2)?])
                    })
                    .optional()?
            }
            Some("scrobble_import") => {
                let record: ScrobbleRecord = crate::history_store::record_of(row, 20)?;
                Some([Some(record.artist), Some(record.title), record.album])
            }
            Some("stream_import") => {
                let record: SpotifyStream = crate::history_store::record_of(row, 20)?;
                Some([Some(record.artist), Some(record.title), record.album])
            }
            _ => None,
        };
        for (name, found) in names.iter_mut().zip(found.into_iter().flatten()) {
            if name.is_none() {
                *name = found;
            }
        }
        let [artist, title, album] = names;
        let text = |value: Value| match value {
            Value::String(text) => text,
            Value::Null => String::new(),
            other => other.to_string(),
        };
        let number = |value: Option<i64>| value.map_or_else(String::new, |n| n.to_string());
        let flag = |value: bool| if value { "1" } else { "0" }.to_owned();
        let cells = [
            text(key(row.get(0)?)),
            text(key(row.get(1)?)),
            text(utc(row.get(2)?)),
            text(date(row.get(3)?)),
            row.get::<_, Option<String>>(4)?.unwrap_or_default(),
            artist.unwrap_or_default(),
            title.unwrap_or_default(),
            album.unwrap_or_default(),
            number(row.get(8)?),
            number(row.get(9)?),
            row.get::<_, String>(10)?,
            flag(row.get(11)?),
            flag(row.get(12)?),
            row.get::<_, Option<String>>(13)?.unwrap_or_default(),
            row.get::<_, Option<String>>(14)?.unwrap_or_default(),
            text(key(row.get(15)?)),
            row.get::<_, Option<Vec<u8>>>(16)?
                .map(|bytes| hex(&bytes))
                .unwrap_or_default(),
            row.get::<_, Option<String>>(17)?
                .map(|also| named_observations(&also))
                .unwrap_or_default(),
        ];
        csv_row(&mut file, cells.into_iter())?;
        written += 1;
    }
    finish(file)?;
    Ok(written)
}

/// The observations a play's `corroborated_by` names, as SQLite lists them,
/// `<endpoint hex>:<source key hex>` apart by spaces, each as
/// `<endpoint ID>:<source key>`, as the lines of observations.jsonl name
/// them.
fn named_observations(listed: &str) -> String {
    listed
        .split(' ')
        .filter_map(|one| {
            let (endpoint, source_key) = one.split_once(':')?;
            let bytes: Vec<u8> = (0..endpoint.len())
                .step_by(2)
                .filter_map(|at| u8::from_str_radix(endpoint.get(at..at + 2)?, 16).ok())
                .collect();
            let endpoint = match key(Some(bytes)) {
                Value::String(text) => text,
                _ => return None,
            };
            Some(format!("{endpoint}:{}", source_key.to_lowercase()))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One row of RFC 4180 CSV: a cell with a comma, a quote or a line break
/// is quoted, with its quotes doubled.
fn csv_row(
    file: &mut BufWriter<std::fs::File>,
    cells: impl Iterator<Item = String>,
) -> Result<(), Error> {
    let mut row = String::new();
    for (n, cell) in cells.enumerate() {
        if n > 0 {
            row.push(',');
        }
        if cell.contains([',', '"', '\n', '\r']) {
            row.push('"');
            row.push_str(&cell.replace('"', "\"\""));
            row.push('"');
        } else {
            row.push_str(&cell);
        }
    }
    row.push_str("\r\n");
    file.write_all(row.as_bytes()).map_err(Error::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corroborating_observations_are_named_as_the_lines_name_them() {
        assert_eq!(
            named_observations(&format!(
                "{}:6563686F01 {}:AB",
                "11".repeat(16),
                "22".repeat(16)
            )),
            "11111111-1111-1111-1111-111111111111:6563686f01 \
             22222222-2222-2222-2222-222222222222:ab"
        );
    }
}
