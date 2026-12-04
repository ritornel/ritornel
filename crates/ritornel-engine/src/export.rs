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
//! A stream is an import whose line has a `stream` object: what only a
//! stream knows. It is in force while a run that held it is: one whose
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
//! A play derived from a counter-based player's usage delta has a
//! `deviceCounter` object (`objectKey`, `readAt`, `playOrdinal`, `playCount`,
//! `rating`, `notBefore`, `notAfter`, and `file`). Counter plays are undated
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
//! In `plays.csv`, `endpoint` and `source_key` identify the primary
//! observation. `corroborated_by` lists the others as space-separated
//! `endpoint:source_key` pairs. Display names come from the play's track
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

use crate::{Error, LibraryStore};

/// The format's name, in the manifest.
pub const EXPORT_FORMAT: &str = "ritornel-record";

/// The format's version. A change a reader of one version would misread is
/// the next. Version 2 added `deliveries.jsonl`, and version 3 streams,
/// `runs.jsonl` and `run_streams.jsonl`. Version 4 added the lines of
/// players' logs. Version 5 added device counter plays (`deviceCounter`).
pub const EXPORT_VERSION: u32 = 5;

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

impl LibraryStore {
    /// Writes the record into the folder `into`, which must exist and be
    /// empty, as of the last commit before this began. `now_ms` is the time
    /// the manifest gives.
    pub fn export_record(&self, into: &Path, now_ms: i64) -> Result<Exported, Error> {
        let connection = self.location().open(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        connection.execute_batch("BEGIN")?;
        let exported = Exported {
            observations: observations(&connection, &into.join("observations.jsonl"))?,
            ratings: ratings(&connection, &into.join("ratings.jsonl"))?,
            deliveries: deliveries(&connection, &into.join("deliveries.jsonl"))?,
            runs: runs(&connection, &into.join("runs.jsonl"))?,
            run_streams: run_streams(&connection, &into.join("run_streams.jsonl"))?,
            plays: plays(&connection, &into.join("plays.csv"))?,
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
            "SELECT public_id, name FROM server ORDER BY id",
            |row| Ok(json!({ "id": key(row.get(0)?), "name": row.get::<_, String>(1)? })),
        )?,
        "endpoints": list(
            "SELECT e.public_id, e.kind, e.name, e.player_pid, s.public_id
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
            "SELECT public_id, name FROM listener ORDER BY id",
            |row| Ok(json!({ "id": key(row.get(0)?), "name": row.get::<_, String>(1)? })),
        )?,
        "sources": list(
            "SELECT public_id, kind, name FROM source_instance ORDER BY id",
            |row| Ok(json!({ "id": key(row.get(0)?), "kind": row.get::<_, String>(1)?, "name": row.get::<_, String>(2)? })),
        )?,
        // Where each listener was, as they said: what a play with no zone
        // of its own is dated in.
        "zonePeriods": list(
            "SELECT l.public_id, z.zone_name, z.valid_from_ms, z.valid_to_ms
             FROM listener_zone_period z JOIN listener l ON l.id = z.listener_id
             ORDER BY z.listener_id, z.valid_from_ms IS NOT NULL, z.valid_from_ms, z.id",
            |row| Ok(json!({
                "listener": key(row.get(0)?),
                "zone": row.get::<_, String>(1)?,
                "from": utc(row.get(2)?),
                "until": utc(row.get(3)?),
            })),
        )?,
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
        "SELECT o.id, e.public_id, o.source_key, o.kind, l.public_id,
                o.captured_at_utc_ms, o.received_at_utc_ms, o.sent_at_utc_ms, o.clock_skew_ms,
                o.zone_name, o.zone_basis, o.utc_offset_minutes, o.local_date, o.local_hour,
                o.payload_json,
                si.public_id, si.item_kind, si.provider_key, src.public_id,
                rec.public_id, rec.display_title, credit.display_text,
                o.sent_mono_ms, o.sent_boot_id
         FROM history_observation o
         JOIN history_endpoint e ON e.id = o.endpoint_id
         JOIN listener l ON l.id = o.listener_id
         LEFT JOIN source_item si ON si.id = o.source_item_id
         LEFT JOIN source_instance src ON src.id = si.source_instance_id
         LEFT JOIN entity_successor s_bound ON s_bound.entity_id = si.current_recording_id
         LEFT JOIN recording rec ON rec.id = coalesce(s_bound.successor_id, si.current_recording_id)
         LEFT JOIN artist_credit credit ON credit.id = rec.display_artist_credit_id
         ORDER BY o.id",
    )?;
    let mut rows = statement.query([])?;
    let mut written = 0;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let kind: String = row.get(3)?;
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
            "sentMonoMs": row.get::<_, Option<i64>>(22)?,
            "sentBoot": key(row.get(23)?),
            "clockSkewMs": row.get::<_, Option<i64>>(8)?,
            "zone": {
                "name": row.get::<_, Option<String>>(9)?,
                "basis": row.get::<_, String>(10)?,
                "utcOffsetMinutes": row.get::<_, Option<i64>>(11)?,
            },
            "localDate": date(row.get(12)?),
            "localHour": row.get::<_, Option<i64>>(13)?,
            "record": record(&row.get::<_, String>(14)?),
        });
        let item: Option<Vec<u8>> = row.get(15)?;
        if item.is_some() {
            put(
                &mut value,
                "item",
                item_of(item, row.get(16)?, row.get(17)?, row.get(18)?),
            );
            put(
                &mut value,
                "now",
                json!({
                    "recording": key(row.get(19)?),
                    "title": row.get::<_, Option<String>>(20)?,
                    "artist": row.get::<_, Option<String>>(21)?,
                }),
            );
        }
        match kind.as_str() {
            "listen" => put(&mut value, "listen", listen(connection, id)?),
            "import" => put(&mut value, "import", import(connection, id)?),
            "correction" => put(&mut value, "correction", correction(connection, id)?),
            "device_log" => {
                if let Some(log) = device_log(connection, id, &periods)? {
                    put(&mut value, "deviceLog", log);
                } else if let Some(counter) = device_counter(connection, id)? {
                    put(&mut value, "deviceCounter", counter);
                }
            }
            _ => {}
        }
        line(&mut file, &value)?;
        written += 1;
    }
    finish(file)?;
    Ok(written)
}

fn listen(connection: &Connection, observation: i64) -> Result<Value, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT s.public_id, ol.actor_session_pid, ol.copy_kind,
                ol.started_at_utc_ms, ol.ended_at_utc_ms, ol.start_reason, ol.end_reason,
                ol.continues_source_key, ol.start_position_ms, ol.end_position_ms,
                ol.max_position_ms, ol.track_duration_ms, ol.ms_played, ol.heard_ranges_json,
                ol.heard_ranges_approximate, ol.seek_count, ol.pause_count,
                ol.context_kind, ol.context_ref, ol.shuffle,
                coalesce(rel.display_title, art.display_name),
                ta.display_title, queued_release.display_title, ol.device_kind, ol.via
         FROM observation_listen ol
         JOIN server s ON s.id = ol.played_on_server_id
         LEFT JOIN release rel ON ol.context_kind = 'album' AND rel.public_id = ol.context_ref
         LEFT JOIN artist art ON ol.context_kind = 'artist' AND art.public_id = ol.context_ref
         LEFT JOIN track_appearance ta ON ta.id = ol.queued_appearance_id
         LEFT JOIN release queued_release ON queued_release.id = ta.release_id
         WHERE ol.observation_id = ?1",
    )?;
    Ok(statement.query_row([observation], |row| {
        Ok(json!({
            "playedOn": key(row.get(0)?),
            "session": key(row.get(1)?),
            "copy": row.get::<_, String>(2)?,
            "deviceKind": row.get::<_, Option<String>>(23)?,
            "playedVia": row.get::<_, Option<String>>(24)?,
            "startedAt": utc(row.get(3)?),
            "endedAt": utc(row.get(4)?),
            "startReason": row.get::<_, String>(5)?,
            "endReason": row.get::<_, String>(6)?,
            "continues": row.get::<_, Option<Vec<u8>>>(7)?.map(|bytes| hex(&bytes)),
            "startPositionMs": row.get::<_, i64>(8)?,
            "endPositionMs": row.get::<_, i64>(9)?,
            "maxPositionMs": row.get::<_, i64>(10)?,
            "trackDurationMs": row.get::<_, i64>(11)?,
            "msPlayed": row.get::<_, i64>(12)?,
            "heardRanges": record(&row.get::<_, String>(13)?),
            "heardRangesApproximate": row.get::<_, bool>(14)?,
            "seekCount": row.get::<_, i64>(15)?,
            "pauseCount": row.get::<_, i64>(16)?,
            "playedFrom": {
                "kind": row.get::<_, String>(17)?,
                "id": key(row.get(18)?),
                "title": row.get::<_, Option<String>>(20)?,
            },
            "shuffle": row.get::<_, bool>(19)?,
            "queued": {
                "title": row.get::<_, Option<String>>(21)?,
                "album": row.get::<_, Option<String>>(22)?,
            },
        }))
    })?)
}

fn import(connection: &Connection, observation: i64) -> Result<Value, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT i.played_at_utc_ms, i.artist, i.album, i.title, i.artist_mbid, i.album_mbid,
                i.track_mbid, s.observation_id IS NOT NULL, s.ended_at_utc_ms, s.ms_played,
                s.reason_start, s.reason_end, s.shuffle, s.skipped, s.offline,
                s.offline_timestamp, s.incognito, d.platform, d.device_kind, d.via
         FROM observation_import i
         LEFT JOIN observation_import_stream s ON s.observation_id = i.observation_id
         LEFT JOIN stream_device d ON d.observation_id = i.observation_id
         WHERE i.observation_id = ?1",
    )?;
    Ok(statement.query_row([observation], |row| {
        let mut import = json!({
            "playedAt": utc(row.get(0)?),
            "artist": row.get::<_, String>(1)?,
            "album": row.get::<_, Option<String>>(2)?,
            "title": row.get::<_, String>(3)?,
            "artistMbid": row.get::<_, Option<String>>(4)?,
            "albumMbid": row.get::<_, Option<String>>(5)?,
            "trackMbid": row.get::<_, Option<String>>(6)?,
        });
        // A stream's playedAt is its end less the time it played.
        if row.get::<_, bool>(7)? {
            put(
                &mut import,
                "stream",
                json!({
                    "endedAt": utc(row.get(8)?),
                    "msPlayed": row.get::<_, i64>(9)?,
                    "reasonStart": row.get::<_, Option<String>>(10)?,
                    "reasonEnd": row.get::<_, Option<String>>(11)?,
                    "shuffle": row.get::<_, Option<bool>>(12)?,
                    "skipped": row.get::<_, Option<bool>>(13)?,
                    "offline": row.get::<_, Option<bool>>(14)?,
                    "offlineTimestamp": row.get::<_, Option<i64>>(15)?,
                    "incognito": row.get::<_, Option<bool>>(16)?,
                    "platform": row.get::<_, Option<String>>(17)?,
                    "deviceKind": row.get::<_, Option<String>>(18)?,
                    "playedVia": row.get::<_, Option<String>>(19)?,
                }),
            );
        }
        Ok(import)
    })?)
}

/// A line of a player's log: what it says, the read that brought it in and
/// the file it resolved to.
fn device_log(
    connection: &Connection,
    observation: i64,
    periods: &[ritornel_domain::history::ZonePeriod],
) -> Result<Option<Value>, Error> {
    let mut statement = connection.prepare_cached(concat!(
        "SELECT d.log_name, d.generation, d.byte_offset, d.device_ended_at, d.position_ms,
                d.track_length_ms, d.device_path, d.possible_repeat, r.read_at_ms, s.public_id,
                r.device_clock_ms, r.host_clock_ms,
                coalesce(r.host_zone, json_extract(o.payload_json, '$.hostZone')),
                o.listener_id, ",
        crate::history_store::endpoint_log_clock_sql!("o.endpoint_id"),
        ", held.object_key, held.written_at_ms, held.ended_at_ms, ta.public_id
         FROM observation_device_log d
         JOIN history_observation o ON o.id = d.observation_id
         JOIN device_log_read r ON r.id = d.read_id
         JOIN server s ON s.id = r.host_server_id
         LEFT JOIN sync_object held ON held.id = d.sync_object_id
         LEFT JOIN track_appearance ta ON ta.id = held.appearance_id
         WHERE d.observation_id = ?1"
    ))?;
    Ok(statement
        .query_row([observation], |row| {
            let wall = |seconds: Option<i64>| {
                let text = seconds
                    .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
                    .map(|at| at.to_string());
                // A wall clock's, so no zone.
                text.map_or(Value::Null, |text| {
                    Value::String(text.trim_end_matches('Z').to_owned())
                })
            };
            let device_ms: Option<i64> = row.get(10)?;
            let host_ms: Option<i64> = row.get(11)?;
            let host_zone: Option<String> = row.get(12)?;
            let listener: i64 = row.get(13)?;
            let log_clock_text: String = row.get(14)?;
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
            let file: Option<String> = row.get(15)?;
            Ok(json!({
                "log": row.get::<_, String>(0)?,
                "generation": row.get::<_, i64>(1)?,
                "offset": row.get::<_, i64>(2)?,
                "endedAtWall": wall(row.get(3)?),
                "logClock": log_clock.as_str(),
                "positionMs": row.get::<_, Option<i64>>(4)?,
                "trackDurationMs": row.get::<_, Option<i64>>(5)?,
                "path": row.get::<_, String>(6)?,
                "possibleRepeat": row.get::<_, bool>(7)?,
                "readAt": utc(row.get(8)?),
                "readBy": key(row.get(9)?),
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
                        "writtenAt": utc(row.get(16)?),
                        "endedAt": utc(row.get(17)?),
                        "appearance": key(row.get(18)?),
                    }),
                },
            }))
        })
        .optional()?)
}

/// One play counted by a counter-based player: the counter snapshot, the read
/// that brought it in, its `[notBefore, notAfter]` window, and the managed
/// object it came from.
fn device_counter(connection: &Connection, observation: i64) -> Result<Option<Value>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT c.object_key, c.play_ordinal, s.play_count, s.rating,
                c.not_before_ms, c.not_after_ms, r.read_at_ms, srv.public_id,
                held.object_key, held.written_at_ms, held.ended_at_ms, ta.public_id
         FROM observation_device_counter c
         JOIN device_counter_read r ON r.id = c.read_id
         JOIN device_counter_snapshot s ON s.id = c.snapshot_id
         JOIN server srv ON srv.id = r.host_server_id
         LEFT JOIN sync_object held ON held.id = c.sync_object_id
         LEFT JOIN track_appearance ta ON ta.id = held.appearance_id
         WHERE c.observation_id = ?1",
    )?;
    Ok(statement
        .query_row([observation], |row| {
            let file: Option<String> = row.get(8)?;
            Ok(json!({
                "objectKey": row.get::<_, String>(0)?,
                "playOrdinal": row.get::<_, i64>(1)?,
                "playCount": row.get::<_, i64>(2)?,
                "rating": row.get::<_, i64>(3)?,
                "notBefore": utc(row.get(4)?),
                "notAfter": utc(row.get(5)?),
                "readAt": utc(row.get(6)?),
                "readBy": key(row.get(7)?),
                "file": match file {
                    None => Value::Null,
                    Some(object_key) => json!({
                        "key": object_key,
                        "writtenAt": utc(row.get(9)?),
                        "endedAt": utc(row.get(10)?),
                        "appearance": key(row.get(11)?),
                    }),
                },
            }))
        })
        .optional()?)
}

fn correction(connection: &Connection, observation: i64) -> Result<Value, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT c.verb, l.public_id, e.public_id, c.target_from_utc_ms, c.target_to_utc_ms,
                c.clock_offset_ms, c.note, c.actor_session_pid,
                cr.correction_id IS NOT NULL, rec.public_id, now.public_id, ta.public_id,
                si.public_id,
                CASE WHEN coalesce(sr_ta.successor_id, ta_now.recording_id) = now.id
                     THEN ta_now.public_id ELSE NULL END
         FROM observation_correction c
         LEFT JOIN listener l ON l.id = c.set_listener_id
         LEFT JOIN history_endpoint e ON e.id = c.target_endpoint_id
         LEFT JOIN correction_recording cr ON cr.correction_id = c.observation_id
         LEFT JOIN recording rec ON rec.id = cr.recording_id
         LEFT JOIN entity_successor s_rec ON s_rec.entity_id = rec.id
         LEFT JOIN recording now ON now.id = coalesce(s_rec.successor_id, rec.id)
         LEFT JOIN track_appearance ta ON ta.id = cr.appearance_id
         LEFT JOIN entity_successor s_ta ON s_ta.entity_id = ta.id
         LEFT JOIN track_appearance ta_now ON ta_now.id = coalesce(s_ta.successor_id, ta.id)
         LEFT JOIN entity_successor sr_ta ON sr_ta.entity_id = ta_now.recording_id
         LEFT JOIN source_item si ON si.id = cr.source_item_id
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
        "SELECT e.public_id, o.source_key FROM correction_target t
         JOIN history_observation o ON o.id = t.target_observation_id
         JOIN history_endpoint e ON e.id = o.endpoint_id
         WHERE t.correction_id = ?1 ORDER BY t.id",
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
        "SELECT l.public_id, r.kind, r.value, r.cleared, r.rated_at_ms,
                rec.public_id, rec.display_title, credit.display_text,
                si.public_id, si.item_kind, si.provider_key, src.public_id,
                e.public_id, r.actor_kind, r.actor_session_pid,
                now.public_id, now.display_title, now_credit.display_text
         FROM listener_rating r
         JOIN listener l ON l.id = r.listener_id
         LEFT JOIN recording rec ON rec.id = r.recording_id
         LEFT JOIN artist_credit credit ON credit.id = rec.display_artist_credit_id
         LEFT JOIN source_item si ON si.id = r.source_item_id
         LEFT JOIN source_instance src ON src.id = si.source_instance_id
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
        "SELECT oe.public_id, o.source_key, de.public_id, d.state, d.sent_timestamp_s,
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
        "SELECT r.id, r.public_id, e.public_id, s.public_id, r.session_pid, r.reader,
                r.records_hash, r.streams, r.new_streams, r.created_at_ms
         FROM import_run r
         JOIN history_endpoint e ON e.id = r.endpoint_id
         JOIN server s ON s.id = r.applied_by_server_id
         ORDER BY r.id",
    )?;
    let mut ledger = connection
        .prepare("SELECT state, at_ms FROM import_run_event WHERE run_id = ?1 ORDER BY id")?;
    let mut rows = statement.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let entries = ledger
            .query_map([row.get::<_, i64>(0)?], |entry| {
                Ok(json!({ "state": entry.get::<_, String>(0)?, "at": utc(entry.get(1)?) }))
            })?
            .collect::<Result<Vec<_>, _>>()?;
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
        "SELECT r.public_id, e.public_id, o.source_key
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

fn plays(connection: &Connection, path: &Path) -> Result<u64, Error> {
    let mut file = create(path)?;
    csv_row(
        &mut file,
        PLAY_COLUMNS.iter().map(|column| (*column).to_owned()),
    )?;
    let mut statement = connection.prepare(
        "SELECT p.public_id, l.public_id, p.event_at_utc_ms, p.local_date, p.zone_name,
                coalesce(credit.display_text, imported.artist),
                coalesce(ta.display_title, queued.display_title, rec.display_title, imported.title),
                coalesce(rel.display_title, queued_release.display_title, imported.album),
                p.ms_played, p.track_duration_ms, p.outcome, p.counts, p.excluded,
                p.context_kind, e.kind, e.public_id, o.source_key,
                (SELECT group_concat(hex(ce.public_id) || ':' || hex(co.source_key), ' ')
                 FROM play_event_observation c
                 JOIN history_observation co ON co.id = c.observation_id
                 JOIN history_endpoint ce ON ce.id = co.endpoint_id
                 WHERE c.play_event_id = p.id AND c.role = 'corroborating')
         FROM play_event p
         JOIN listener l ON l.id = p.listener_id
         -- Every play has a primary observation, and one that somehow had
         -- none is still a row of the table, with its source left empty.
         LEFT JOIN play_event_observation primary_one
           ON primary_one.play_event_id = p.id AND primary_one.role = 'primary'
         LEFT JOIN history_observation o ON o.id = primary_one.observation_id
         LEFT JOIN history_endpoint e ON e.id = o.endpoint_id
         LEFT JOIN observation_import imported ON imported.observation_id = o.id
         -- The track as the library shows it: the play's own appearance,
         -- or for one not bound, the appearance its listen queued or its
         -- player's file was of, before the recording's own title and credit.
         LEFT JOIN observation_listen heard ON heard.observation_id = o.id
         LEFT JOIN observation_device_log logged ON logged.observation_id = o.id
         LEFT JOIN observation_device_counter counted ON counted.observation_id = o.id
         LEFT JOIN sync_object held ON held.id = coalesce(logged.sync_object_id, counted.sync_object_id)
         LEFT JOIN track_appearance queued
           ON p.recording_id IS NULL
          AND queued.id = coalesce(heard.queued_appearance_id, held.appearance_id)
         LEFT JOIN release queued_release ON queued_release.id = queued.release_id
         LEFT JOIN recording rec ON rec.id = p.recording_id
         LEFT JOIN track_appearance ta ON ta.id = p.appearance_id
         LEFT JOIN release rel ON rel.id = ta.release_id
         LEFT JOIN artist_credit credit ON credit.id = coalesce(
           ta.display_artist_credit_id, queued.display_artist_credit_id,
           rec.display_artist_credit_id)
         ORDER BY p.event_at_utc_ms IS NULL, p.event_at_utc_ms, p.id",
    )?;
    let mut rows = statement.query([])?;
    let mut written = 0;
    while let Some(row) = rows.next()? {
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
            row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            row.get::<_, Option<String>>(7)?.unwrap_or_default(),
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
