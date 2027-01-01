//! History in `library.db`: the one ingest path for a listen, derivation of
//! plays in the same transaction, the full rebuild, and history queries. See
//! "Observations and derivation", "Incremental updates and rebuilds", and
//! "Queries" in docs/internals/history.md.
//!
//! An observation is written once and never changed. Plays are derived
//! from observations by the pure functions in `ritornel_domain::history`,
//! and are dropped and derived again whenever what they rest on changes:
//! for a new listen, the listens it is chained to; for a new binding, the
//! plays of the items it moved; for a new rule, everything.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::{ArtistId, DominantColor, HistorySubject, ImageId, RecordingId};
use ritornel_domain::history::{
    self as derive, Binding, Calendar, ContextKind, CopyKind, Correction, DeviceCounter,
    DeviceLine, EndReason, Import, Inputs, Listen, Play, PlayRule, Received, RecordingOverride,
    StartReason, TimeZonePeriod, Verb, Window,
};
use ritornel_domain::key::{
    EndpointKey, ListenerKey, ObservationKey, RecordingKey, SourceItemKey, TrackKey,
};
use ritornel_domain::normalize::{artist_key, title_key};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::types::{Type, Value};
use rusqlite::{Connection, OptionalExtension, Row};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::library_store::{OWN_PLAYER, Write, add_player_endpoint};
use crate::{Client, Error, Id, WriteRequest};
use ritornel_domain::scrobble::same_track;
use ritornel_store::history_record::{AdjustmentRecord, RECORD_VERSION, ScrobbleRecord};
pub use ritornel_store::history_record::{ContextId, LISTEN_RECORD_VERSION, ListenRecord};
pub(crate) use ritornel_store::history_record::{CounterRecord, LineRecord};
use ritornel_store::{HistoryInputs, HistorySnapshotToken, SelectSpec, shown_cover, sql_row};

/// What a write that takes in a listen is called, as its [`WriteRequest`]
/// names it: what the library's commit hook is told.
pub(crate) const INGEST_METHOD: &str = "history.ingest";

/// What a write that names an external player is called.
const ENDPOINT_METHOD: &str = "history.endpoint";

/// What the sender stamps each send with, retries included. See "Clocks and
/// monotonic age dating" in docs/internals/history.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendStamps {
    /// The sender's wall clock.
    pub sent_at_ms: i64,
    /// The sender's monotonic clock.
    pub sent_mono_ms: i64,
    /// The sender's boot.
    pub sent_boot: Id,
}

/// What the one ingest call takes: observations of one kind, from one
/// endpoint. See "Observations and derivation" in docs/internals/history.md.
#[derive(Debug, Clone, Copy)]
pub enum Observations<'a> {
    /// One listen, as the playing server sends it, with the stamps of this
    /// send.
    Listen {
        /// The listen.
        record: &'a ListenRecord,
        /// The send's stamps.
        stamps: SendStamps,
    },
    /// Import records a history source read for an account, with the
    /// cursor that says how far it has read.
    Imports {
        /// The account, a `service_account`.
        account: Id,
        /// What the source read.
        batch: &'a ritornel_source::Batch,
        /// Whether it is of a full read, which sets aside what an earlier
        /// read stored twice ("Last.fm" in docs/internals/history.md).
        full: bool,
    },
}

/// What the one ingest call did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestOutcome {
    /// What became of a listen.
    Listen(Ingested),
    /// What became of a batch of import records.
    Imports(ritornel_source::Stored),
}

/// What became of a listen sent to the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ingested {
    /// It is stored, at this library revision.
    Stored(i64),
    /// It was stored before, as it is: nothing was written.
    Duplicate,
    /// It was stored before with another payload. The first is kept and
    /// this one is recorded as a conflict.
    Conflict,
}

/// What a rebuild found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rebuilt {
    /// Plays before.
    pub before: i64,
    /// Plays after.
    pub after: i64,
    /// Plays that are new, gone or different.
    pub changed: i64,
    /// The library revision it was committed at, when it wrote.
    pub revision: Option<i64>,
}

/// One play, as the history reads give it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayRow {
    /// The play's ID.
    pub play_id: Id,
    /// When it began.
    pub at_ms: Option<i64>,
    /// Its local date, as YYYYMMDD.
    pub local_date: Option<i64>,
    /// Its local hour.
    pub local_hour: Option<i64>,
    /// The zone that date is in.
    pub zone_name: Option<String>,
    /// The zone's offset from UTC then, in minutes.
    pub offset_minutes: Option<i64>,
    /// Which clock the time rests on.
    pub clock_basis: String,
    /// The appearance, when the play is bound to one.
    pub appearance: Option<Id>,
    /// The recording, when the play is bound.
    pub recording: Option<Id>,
    /// What it shows: title, artist and album, from the appearance it is
    /// bound to or, for a play that is not bound, from the appearance its
    /// first listen queued, which history keeps as a hint for display.
    pub title: Option<String>,
    /// See `title`.
    pub artist: Option<String>,
    /// See `title`.
    pub album: Option<String>,
    /// Canonical History reference for this play's song, when identifiable.
    pub song_subject: Option<HistorySubject>,
    /// Canonical History reference for this play's primary artist, when known.
    pub artist_subject: Option<HistorySubject>,
    /// Canonical History reference for this play's album, when known.
    pub album_subject: Option<HistorySubject>,
    /// Cover art of the played release or matching library release group.
    pub image_id: Option<ImageId>,
    /// Stored dominant colour of `image_id`, when already measured.
    pub dominant_color: Option<DominantColor>,
    /// Audio rendered, where it is known: not for a play another service
    /// reported.
    pub played_ms: Option<i64>,
    /// The track's length.
    pub track_duration_ms: Option<i64>,
    /// What became of it.
    pub outcome: String,
    /// Whether it counts.
    pub counts: bool,
    /// Whether it is excluded.
    pub excluded: bool,
    /// The listens behind it, first first.
    pub listens: Vec<ListenRow>,
}

/// One stretch of time a listener spent in one zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZonePeriodRow {
    /// The zone, by its IANA name.
    pub zone_name: String,
    /// From when, as Unix milliseconds; `None` is open.
    pub from_ms: Option<i64>,
    /// Until when, not included; `None` is open.
    pub to_ms: Option<i64>,
}

/// The zones a listener was in, and the revision an edit of them is decided
/// on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListenerZones {
    /// The periods.
    pub periods: Vec<ZonePeriodRow>,
    /// The library revision that last set them, and 0 if none has. Clearing
    /// them is a set like any other.
    pub revision: i64,
}

/// Where a page of recent plays ended: its last play's instant, when it
/// has one, and its ID, which no two plays share. The next page holds the
/// plays after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayCursor {
    /// The play's instant.
    pub at_ms: Option<i64>,
    /// The play's ID.
    pub play_id: Id,
}

impl PlayRow {
    /// The cursor a page that ends with this play hands on.
    pub fn cursor(&self) -> PlayCursor {
        PlayCursor {
            at_ms: self.at_ms,
            play_id: self.play_id,
        }
    }
}

/// One listen behind a play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenRow {
    /// The listen's ID.
    pub listen_id: Id,
    /// When it began and ended, by the playing server's clock.
    pub started_at_ms: i64,
    /// See `started_at_ms`.
    pub ended_at_ms: i64,
    /// Why it began.
    pub start_reason: String,
    /// Why it ended.
    pub end_reason: String,
    /// Where in the track it began and ended.
    pub start_position_ms: i64,
    /// See `start_position_ms`.
    pub end_position_ms: i64,
    /// Audio rendered.
    pub played_ms: i64,
    /// The listen it continues.
    pub continues: Option<Id>,
    /// The playing server's zone at the start.
    pub zone_name: Option<String>,
}

/// A play event's ID: 16 bytes computed from its first observation's
/// endpoint and source key, so a rebuild gives it again. See "Observations
/// and derivation" in docs/internals/history.md.
fn play_id(endpoint: &[u8; 16], source_key: &[u8]) -> [u8; 16] {
    let mut hash = Sha256::new();
    hash.update(b"ritornel-play-event");
    hash.update(endpoint);
    hash.update(source_key);
    let digest = hash.finalize();
    let mut bytes = [0; 16];
    for (byte, from) in bytes.iter_mut().zip(digest.iter()) {
        *byte = *from;
    }
    bytes
}

const LISTEN_COLUMNS: &str = "o.id, o.endpoint_id, o.external_key, o.listener_id, o.source_item_id,
    o.received_at_ms, o.sent_mono_ms, o.sent_boot_uuid, o.clock_skew_ms, o.zone_name, o.record
    FROM history_observation o WHERE o.kind = 'capture'";

/// The record of an observation, read as its kind's type.
pub(crate) fn record_of<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    column: usize,
) -> rusqlite::Result<T> {
    let text: String = row.get(column)?;
    serde_json::from_str(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, error.into())
    })
}

fn listen(row: &Row<'_>) -> rusqlite::Result<Listen> {
    let observation = row.get(0)?;
    let record: ListenRecord = record_of(row, 10)?;
    // The hub refuses a listen naming a reason or a context it does not
    // know, so an unknown one here was written by a newer server or is
    // damage. Derivation stops and names it rather than skip the play,
    // which would leave history short with nothing to say so.
    let unknown = |field, word: &str| {
        let at = format!("history_observation {observation} record.{field}");
        sql_row::unknown_word(10, at, word)
    };
    Ok(Listen {
        observation: ObservationKey::from_raw(observation),
        endpoint: EndpointKey::from_raw(row.get(1)?),
        source_key: row.get(2)?,
        listener: ListenerKey::from_raw(row.get(3)?),
        source_item: SourceItemKey::from_raw(row.get(4)?),
        received: Received {
            received_at_ms: row.get(5)?,
            sent_mono_ms: row.get(6)?,
            sent_boot: row.get(7)?,
            clock_skew_ms: row.get(8)?,
        },
        zone_name: row.get(9)?,
        started_at_ms: record.started_at_ms,
        ended_at_ms: record.ended_at_ms,
        started_mono_ms: record.started_mono_ms,
        ended_mono_ms: record.ended_mono_ms,
        handoff_mono_ms: record
            .handoff_mono_ms
            .filter(|_| record.end_reason == "shutdown"),
        boot: *record.boot_id.as_bytes(),
        continues: record
            .continues_observation_id
            .map(|id| id.as_bytes().to_vec()),
        played_ms: record.played_ms,
        track_duration_ms: record.track_duration_ms,
        end_reason: EndReason::parse(&record.end_reason)
            .ok_or_else(|| unknown("endReason", &record.end_reason))?,
        context_kind: ContextKind::parse(&record.context_kind)
            .ok_or_else(|| unknown("contextKind", &record.context_kind))?,
        context_uuid: record.context_id.map(|id| *id.id().as_bytes()),
        shuffle: record.shuffle,
    })
}

/// The listens with these observation IDs, or every listen.
fn listens(connection: &Connection, only: Option<&BTreeSet<i64>>) -> Result<Vec<Listen>, Error> {
    let Some(only) = only else {
        let mut statement =
            connection.prepare_cached(&format!("SELECT {LISTEN_COLUMNS} ORDER BY o.id"))?;
        let all = statement.query_map([], listen)?;
        return Ok(all.collect::<Result<_, _>>()?);
    };
    let mut one = connection.prepare_cached(&format!("SELECT {LISTEN_COLUMNS} AND o.id = ?1"))?;
    let mut found = Vec::with_capacity(only.len());
    for observation in only {
        found.extend(one.query_row([observation], listen).optional()?);
    }
    Ok(found)
}

/// SQL subquery resolving the `log_clock` of the most recently forgotten
/// target that held the given endpoint expression.
macro_rules! forgotten_log_clock_sql {
    ($endpoint:literal) => {
        concat!(
            "(SELECT prev.log_clock FROM device prev
              WHERE prev.endpoint_id = ",
            $endpoint,
            " AND prev.setup = 'forgotten'
              ORDER BY prev.forgotten_at_ms DESC, prev.id DESC LIMIT 1)"
        )
    };
}
pub(crate) use forgotten_log_clock_sql;

/// SQL expression resolving the active `log_clock` for a `device_log`
/// endpoint expression: the active (non-forgotten) target holding it, else
/// the most recently forgotten target that held it, else `'local'`.
macro_rules! endpoint_log_clock_sql {
    ($endpoint:literal) => {
        concat!(
            "coalesce(
                (SELECT active.log_clock FROM device active
                 WHERE active.endpoint_id = ",
            $endpoint,
            " AND active.setup <> 'forgotten'),
                ",
            $crate::history_store::forgotten_log_clock_sql!($endpoint),
            ",
                'local'
            )"
        )
    };
}
pub(crate) use endpoint_log_clock_sql;

const LINE_COLUMNS: &str = concat!(
    "o.id, o.endpoint_id, o.listener_id, held.source_item_id, o.record, held.written_at_ms,
    max(held.written_at_ms, min(r.read_at_ms, coalesce(held.ended_at_ms - 1, r.read_at_ms))),
    r.device_clock_at_ms, r.host_clock_at_ms, ",
    endpoint_log_clock_sql!("o.endpoint_id"),
    ", coalesce(r.host_zone, o.host_zone)
    FROM history_observation o
    JOIN device_read r ON r.id = o.device_read_id AND r.kind = 'device_log'
    JOIN device_object held ON held.id = o.device_object_id"
);

fn device_line(row: &Row<'_>) -> rusqlite::Result<DeviceLine> {
    let record: LineRecord = record_of(row, 4)?;
    let device_clock_at_ms: Option<i64> = row.get(7)?;
    let host_clock_at_ms: Option<i64> = row.get(8)?;
    let log_clock: String = row.get(9)?;
    Ok(DeviceLine {
        observation: ObservationKey::from_raw(row.get(0)?),
        endpoint: EndpointKey::from_raw(row.get(1)?),
        listener: ListenerKey::from_raw(row.get(2)?),
        source_item: SourceItemKey::from_raw(row.get(3)?),
        ended_wall_s: record.device_ended_at_s,
        position_ms: record.position_ms,
        length_ms: record.track_duration_ms,
        written_at_ms: row.get(5)?,
        read_at_ms: row.get(6)?,
        log_clock: derive::LogClock::parse(&log_clock).unwrap_or(derive::LogClock::Local),
        read_clock: device_clock_at_ms.zip(host_clock_at_ms),
        possible_repeat: record.possible_repeat,
        host_zone: row.get(10)?,
    })
}

/// The lines of play logs with these observation IDs, or every one, of those
/// that resolved to a file Ritornel wrote.
fn device_lines(
    connection: &Connection,
    only: Option<&BTreeSet<i64>>,
) -> Result<Vec<DeviceLine>, Error> {
    let Some(only) = only else {
        let mut statement =
            connection.prepare_cached(&format!("SELECT {LINE_COLUMNS} ORDER BY o.id"))?;
        let all = statement.query_map([], device_line)?;
        return Ok(all.collect::<Result<_, _>>()?);
    };
    let mut one = connection.prepare_cached(&format!("SELECT {LINE_COLUMNS} WHERE o.id = ?1"))?;
    let mut found = Vec::new();
    for observation in only {
        found.extend(one.query_row([observation], device_line).optional()?);
    }
    Ok(found)
}

const COUNTER_COLUMNS: &str = "o.id, o.endpoint_id, o.listener_id, o.source_item_id, o.record
    FROM history_observation o
    WHERE o.kind = 'device_counter' AND o.source_item_id IS NOT NULL";

fn device_counter(row: &Row<'_>) -> rusqlite::Result<DeviceCounter> {
    let record: CounterRecord = record_of(row, 4)?;
    Ok(DeviceCounter {
        observation: ObservationKey::from_raw(row.get(0)?),
        endpoint: EndpointKey::from_raw(row.get(1)?),
        listener: ListenerKey::from_raw(row.get(2)?),
        source_item: SourceItemKey::from_raw(row.get(3)?),
        not_before_ms: record.not_before_at_ms,
        not_after_ms: record.not_after_at_ms,
    })
}

/// The device-counter plays with these observation IDs, or every one.
fn device_counters(
    connection: &Connection,
    only: Option<&BTreeSet<i64>>,
) -> Result<Vec<DeviceCounter>, Error> {
    let Some(only) = only else {
        let mut statement =
            connection.prepare_cached(&format!("SELECT {COUNTER_COLUMNS} ORDER BY o.id"))?;
        let all = statement.query_map([], device_counter)?;
        return Ok(all.collect::<Result<_, _>>()?);
    };
    let mut one = connection.prepare_cached(&format!("SELECT {COUNTER_COLUMNS} AND o.id = ?1"))?;
    let mut found = Vec::new();
    for observation in only {
        found.extend(one.query_row([observation], device_counter).optional()?);
    }
    Ok(found)
}

/// Which observations a `set_recording` correction targets: explicit
/// observations named by `(endpoint, source_key)`, or a half-open UTC time
/// window on one endpoint, optionally narrowed to one source item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorrectionTargets {
    /// Specific observations, named by `(endpoint public ID, source key)`.
    Observations(Vec<(Id, Vec<u8>)>),
    /// Observations on `endpoint` whose source-reported time falls in
    /// `[from_ms, to_ms)`, optionally narrowed to `source_item`.
    Window {
        /// The endpoint whose observations the window covers.
        endpoint: Id,
        /// Earliest reported instant, inclusive. `None` is open.
        from_ms: Option<i64>,
        /// Latest reported instant, exclusive. `None` is open.
        to_ms: Option<i64>,
        /// Narrow to observations of this source item, when set.
        source_item: Option<Id>,
    },
}

/// The current binding of each of these source items that has one, or of
/// every source item, the recording and appearance read through their
/// redirects. An appearance that leads to another recording's is no
/// appearance of this one, as for a correction.
const BINDING_SQL: &str = "SELECT a.source_item_id, coalesce(sr.successor_id, a.recording_id),
                CASE WHEN coalesce(sr_ta.successor_id, ta_canon.recording_id)
                          = coalesce(sr.successor_id, a.recording_id)
                     THEN coalesce(sta.successor_id, a.track_id) END
         FROM placement a
         LEFT JOIN entity_successor sr ON sr.entity_id = a.recording_id
         LEFT JOIN entity_successor sta ON sta.entity_id = a.track_id
         LEFT JOIN track ta_canon ON ta_canon.id = coalesce(sta.successor_id, a.track_id)
         LEFT JOIN entity_successor sr_ta ON sr_ta.entity_id = ta_canon.recording_id";

pub(crate) fn bindings(
    connection: &Connection,
    only: Option<&BTreeSet<i64>>,
) -> Result<HashMap<SourceItemKey, Binding>, Error> {
    let binding = |row: &Row<'_>| -> rusqlite::Result<(SourceItemKey, Binding)> {
        Ok((
            SourceItemKey::from_raw(row.get(0)?),
            Binding {
                recording: RecordingKey::from_raw(row.get(1)?),
                appearance: row.get::<_, Option<i64>>(2)?.map(TrackKey::from_raw),
            },
        ))
    };
    let Some(only) = only else {
        let mut statement = connection.prepare_cached(BINDING_SQL)?;
        let rows = statement.query_map([], binding)?;
        return Ok(rows.collect::<Result<_, _>>()?);
    };
    let mut one =
        connection.prepare_cached(&format!("{BINDING_SQL} WHERE a.source_item_id = ?1"))?;
    let mut found = HashMap::new();
    for item in only {
        if let Some((item, bound)) = one.query_row([item], binding).optional()? {
            found.insert(item, bound);
        }
    }
    Ok(found)
}

/// Every correction, with its targets, window and recording override.
pub(crate) const CORRECTIONS: &str = "SELECT c.observation_id, c.verb, c.target_endpoint_id,
        c.target_from_at_ms, c.target_to_at_ms, c.verb = 'set_recording',
        coalesce(sr.successor_id, c.recording_id),
        CASE WHEN coalesce(sr_ta.successor_id, ta_canon.recording_id)
                  = coalesce(sr.successor_id, c.recording_id)
             THEN ta_canon.id ELSE NULL END,
        c.source_item_id, t.target_observation_id
    FROM history_adjustment c
    LEFT JOIN history_adjustment_target t ON t.adjustment_id = c.observation_id
    LEFT JOIN entity_successor sr ON sr.entity_id = c.recording_id
    LEFT JOIN entity_successor sta ON sta.entity_id = c.track_id
    LEFT JOIN track ta_canon ON ta_canon.id = coalesce(sta.successor_id, c.track_id)
    LEFT JOIN entity_successor sr_ta ON sr_ta.entity_id = ta_canon.recording_id
    ORDER BY c.observation_id, t.target_observation_id";

/// Batched capture members for a page of plays (sorted per play in Rust).
/// `CROSS JOIN` keeps SQLite driving from `play_members` rather than scanning
/// every `'capture'` row in `history_observation`.
pub(crate) const PLAY_LISTEN_MEMBERS_BATCH: &str = "SELECT peo.play_event_id AS pe_id,
        o.external_key AS ext_key, o.zone_name AS zone_name, o.record AS record,
        peo.role = 'primary' AS is_primary, o.played_at_ms AS played_at_ms, o.id AS obs_id
    FROM play_event_observation peo
    CROSS JOIN history_observation o ON o.id = peo.observation_id AND o.kind = 'capture'
    WHERE peo.play_event_id IN (SELECT value FROM json_each(?1))";

/// Batched primary-artist lookup for a page of plays (lowest `pa.id` wins).
pub(crate) const PLAY_PRIMARY_ARTISTS_BATCH: &str = "SELECT pa.play_event_id AS pe_id,
        pa.id AS pa_id, ha.name_key AS name_key,
        ca.public_uuid AS artist_uuid, ca.display_name AS artist_name
    FROM play_event_artist pa
    CROSS JOIN heard_artist ha ON ha.id = pa.heard_artist_id
    LEFT JOIN entity_successor sa ON sa.entity_id = coalesce(ha.artist_id, ha.library_artist_id)
    LEFT JOIN artist ca ON ca.id = coalesce(sa.successor_id, ha.artist_id, ha.library_artist_id)
    WHERE pa.play_event_id IN (SELECT value FROM json_each(?1))";

/// Every correction, with its targets, window and recording override.
pub(crate) fn corrections(connection: &Connection) -> Result<Vec<Correction>, Error> {
    let mut statement = connection.prepare_cached(CORRECTIONS)?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, bool>(5)?,
            row.get::<_, Option<i64>>(6)?,
            row.get::<_, Option<i64>>(7)?,
            row.get::<_, Option<i64>>(8)?,
            row.get::<_, Option<i64>>(9)?,
        ))
    })?;
    let mut by_id: BTreeMap<i64, Correction> = BTreeMap::new();
    for row in rows {
        let (
            observation,
            verb,
            endpoint,
            from_ms,
            to_ms,
            has_recording,
            recording,
            appearance,
            source_item,
            target,
        ) = row?;
        let verb = Verb::parse(&verb).ok_or(Error::Corrupt("a correction's verb"))?;
        let window = endpoint.map(|endpoint| Window {
            endpoint: EndpointKey::from_raw(endpoint),
            from_ms,
            to_ms,
            source_item: source_item.map(SourceItemKey::from_raw),
        });
        let recording = has_recording.then(|| RecordingOverride {
            binding: recording.map(|recording| Binding {
                recording: RecordingKey::from_raw(recording),
                appearance: appearance.map(TrackKey::from_raw),
            }),
        });
        let correction = by_id.entry(observation).or_insert_with(|| Correction {
            observation: ObservationKey::from_raw(observation),
            verb,
            targets: Vec::new(),
            window,
            recording,
        });
        correction
            .targets
            .extend(target.map(ObservationKey::from_raw));
    }
    Ok(by_id.into_values().collect())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredZonePeriod {
    pub(crate) zone_name: String,
    pub(crate) from_ms: Option<i64>,
    pub(crate) to_ms: Option<i64>,
}

pub(crate) fn parse_zone_periods(json_text: &str) -> Result<Vec<StoredZonePeriod>, Error> {
    Ok(serde_json::from_str(json_text)?)
}

/// Every listener's zone periods.
pub fn zone_periods(connection: &Connection) -> Result<Vec<TimeZonePeriod>, Error> {
    let mut statement = connection.prepare_cached("SELECT id, zone_periods_json FROM listener")?;
    let mut rows = statement.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let listener = ListenerKey::from_raw(row.get(0)?);
        let json_text: String = row.get(1)?;
        for p in parse_zone_periods(&json_text)? {
            out.push(TimeZonePeriod {
                listener,
                zone_name: p.zone_name,
                from_ms: p.from_ms,
                to_ms: p.to_ms,
            });
        }
    }
    Ok(out)
}

/// The states of a delivery that can have reached its destination, and so
/// can come back from it as an echo.
const MAY_HAVE_ARRIVED: &str = "('sending', 'accepted', 'unknown')";

/// Whether an import naming `(artist, title)` matches a delivery's track,
/// either as sent or as the service took it.
fn matches_delivery(
    artist: &str,
    title: &str,
    sent_artist: &str,
    sent_title: &str,
    took_artist: Option<&str>,
    took_title: Option<&str>,
) -> bool {
    let took = match (took_artist, took_title) {
        (Some(a), Some(t)) => same_track(artist, title, a, t),
        _ => false,
    };
    took || same_track(artist, title, sent_artist, sent_title)
}

/// Every listen whose play an import may be the echo of: deliveries to the
/// import's own endpoint, which may have arrived, sent with the import's
/// time to the second and naming the same track, as sent or as the service
/// took it, ordered by listen observation.
///
/// An import runs this for each stored scrobble, and [`keys`] for each play.
/// Their values are read by `+?`, as SQLite would compile a statement with a
/// plain `?` there again each time it comes from the cache.
pub(crate) fn echo_candidates(
    connection: &Connection,
    endpoint: i64,
    played_at_ms: i64,
    artist: &str,
    title: &str,
) -> Result<Vec<i64>, Error> {
    if played_at_ms % 1000 != 0 {
        return Ok(Vec::new());
    }
    let mut sent = connection.prepare_cached(&format!(
        "SELECT observation_id, artist, title, accepted_artist, accepted_title
         FROM history_delivery
         WHERE endpoint_id = +?1 AND sent_at_s = +?2 AND state IN {MAY_HAVE_ARRIVED}
         ORDER BY observation_id"
    ))?;
    let rows = sent.query_map((endpoint, played_at_ms / 1000), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut matched = Vec::new();
    for row in rows {
        let (listen, sent_artist, sent_title, took_artist, took_title) = row?;
        if matches_delivery(
            artist,
            title,
            &sent_artist,
            &sent_title,
            took_artist.as_deref(),
            took_title.as_deref(),
        ) {
            matched.push(listen);
        }
    }
    Ok(matched)
}

/// The imports that may echo any of this listen's deliveries.
fn echoes_of(connection: &Connection, listen: i64) -> Result<Vec<i64>, Error> {
    type DeliveryRow = (i64, i64, String, String, Option<String>, Option<String>);
    let mut deliveries = connection.prepare_cached(&format!(
        "SELECT endpoint_id, sent_at_s, artist, title, accepted_artist, accepted_title
         FROM history_delivery
         WHERE observation_id = ?1 AND state IN {MAY_HAVE_ARRIVED}"
    ))?;
    let sent: Vec<DeliveryRow> = deliveries
        .query_map([listen], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let mut found = Vec::new();
    for (endpoint, seconds, sent_artist, sent_title, took_artist, took_title) in sent {
        let Some(at_ms) = seconds.checked_mul(1000) else {
            continue;
        };
        for (import, record) in scrobbles_at(connection, endpoint, at_ms)? {
            if matches_delivery(
                &record.artist,
                &record.title,
                &sent_artist,
                &sent_title,
                took_artist.as_deref(),
                took_title.as_deref(),
            ) {
                found.push(import);
            }
        }
    }
    Ok(found)
}

/// The scrobbles of an endpoint at an instant.
pub(crate) const SCROBBLES_AT: &str = "SELECT id, record FROM history_observation
    WHERE kind = 'scrobble_import' AND endpoint_id = ?1 AND played_at_ms = ?2";

/// The scrobbles `endpoint` dates at `at_ms`, each with its record.
pub(crate) fn scrobbles_at(
    connection: &Connection,
    endpoint: i64,
    at_ms: i64,
) -> Result<Vec<(i64, ScrobbleRecord)>, Error> {
    let mut at = connection.prepare_cached(SCROBBLES_AT)?;
    let found = at.query_map((endpoint, at_ms), |row| {
        Ok((row.get(0)?, record_of(row, 1)?))
    })?;
    Ok(found.collect::<Result<_, _>>()?)
}

const IMPORT_COLUMNS: &str = "o.id, o.endpoint_id, o.listener_id, o.source_item_id, o.record,
    o.external_key FROM history_observation o WHERE o.kind = 'scrobble_import'";

/// The reason an exclusion of a phantom duplicate of an earlier shifted
/// paged read names.
pub(crate) const SHIFTED_READ: &str = "shifted_read";

/// The `exclude` corrections whose record names `reason`, revoked or not.
pub(crate) fn excluded_for(connection: &Connection, reason: &str) -> Result<BTreeSet<i64>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT o.id, o.record FROM history_adjustment c
         JOIN history_observation o ON o.id = c.observation_id
         WHERE c.verb = 'exclude'",
    )?;
    let mut found = BTreeSet::new();
    for row in statement.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            record_of::<AdjustmentRecord>(row, 1)?,
        ))
    })? {
        let (id, record) = row?;
        if let AdjustmentRecord::Exclude {
            reason: Some(said), ..
        } = record
            && said == reason
        {
            found.insert(id);
        }
    }
    Ok(found)
}

/// Observations currently excluded by an active `shifted_read` correction
/// (phantom duplicates from an earlier shifted paged read). These are never
/// real echoes of a local listen and must not pair with a delivered listen.
fn shifted_read_excluded(connection: &Connection) -> Result<BTreeSet<i64>, Error> {
    let shifted_ids = excluded_for(connection, SHIFTED_READ)?;
    if shifted_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let relevant: Vec<Correction> = corrections(connection)?
        .into_iter()
        .filter(|correction| {
            correction.verb == Verb::Revoke || shifted_ids.contains(&correction.observation.raw())
        })
        .collect();
    Ok(derive::excluded(&relevant)
        .into_iter()
        .map(ObservationKey::raw)
        .collect())
}

/// The imports with these observation IDs, or every import, each with the
/// listens it may be the echo of.
fn imports(connection: &Connection, only: Option<&BTreeSet<i64>>) -> Result<Vec<Import>, Error> {
    type Found = (i64, i64, i64, i64, ScrobbleRecord, Vec<u8>);
    let row = |row: &Row<'_>| -> rusqlite::Result<Found> {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            record_of(row, 4)?,
            row.get(5)?,
        ))
    };
    let found: Vec<Found> = match only {
        None => {
            let mut statement =
                connection.prepare_cached(&format!("SELECT {IMPORT_COLUMNS} ORDER BY o.id"))?;
            statement.query_map([], row)?.collect::<Result<_, _>>()?
        }
        Some(only) => {
            let mut one =
                connection.prepare_cached(&format!("SELECT {IMPORT_COLUMNS} AND o.id = ?1"))?;
            let mut found = Vec::with_capacity(only.len());
            for observation in only {
                found.extend(one.query_row([observation], row).optional()?);
            }
            found
        }
    };
    let shifted_excluded = if found.is_empty() {
        BTreeSet::new()
    } else {
        shifted_read_excluded(connection)?
    };
    found
        .into_iter()
        .map(
            |(observation, endpoint, listener, source_item, record, key)| {
                let echo_of = if shifted_excluded.contains(&observation) {
                    Vec::new()
                } else {
                    let (at, artist, title) = (record.played_at_ms, &record.artist, &record.title);
                    echo_candidates(connection, endpoint, at, artist, title)?
                };
                Ok(Import {
                    observation: ObservationKey::from_raw(observation),
                    endpoint: EndpointKey::from_raw(endpoint),
                    listener: ListenerKey::from_raw(listener),
                    source_item: SourceItemKey::from_raw(source_item),
                    played_at_ms: record.played_at_ms,
                    echo_of: echo_of.into_iter().map(ObservationKey::from_raw).collect(),
                    key,
                    artist: record.artist,
                    title: record.title,
                })
            },
        )
        .collect()
}

/// What may be the same line in another log, whichever zones their clocks
/// are read in: no two are more than a day and two hours apart. Endpoint by
/// endpoint, as `STREAMS_NEAR` reads them.
pub(crate) const LINE_NEIGHBOURS: &str = "SELECT p.id, p.record FROM history_endpoint e
    CROSS JOIN history_observation p
      ON p.kind = 'device_log' AND p.endpoint_id = e.id
     AND p.played_at_ms BETWEEN ?2 - 93600000 AND ?2 + 93600000
    WHERE e.kind = 'device_log' AND e.id <> ?1 AND p.listener_id = ?3";

/// The listen a listen carries on, at a player, and those that carry on
/// from it.
pub(crate) const CONTINUATION: [&str; 2] = [
    // Looked up by each player's key: `+` keeps the kind from choosing
    // `observation_time`, which would read every listen.
    "SELECT p.id FROM history_observation o
     JOIN history_endpoint ep ON ep.kind = 'player'
     JOIN history_observation p ON p.endpoint_id = ep.id
                               AND p.external_key = o.continues_observation_uuid
                               AND +p.kind = 'capture'
                               AND (p.endpoint_id = o.endpoint_id OR p.listener_id = o.listener_id)
     WHERE o.id = ?1",
    "SELECT m.id FROM history_observation o
     JOIN history_observation m ON m.continues_observation_uuid = o.external_key
                               AND m.kind = 'capture'
                               AND (m.endpoint_id = o.endpoint_id OR m.listener_id = o.listener_id)
     WHERE o.id = ?1",
];

/// The observations a `join` pins to one with it.
pub(crate) const PINNED: &str = "SELECT other.target_observation_id
    FROM history_adjustment_target mine
    JOIN history_adjustment c ON c.observation_id = mine.adjustment_id AND c.verb = 'join'
    JOIN history_adjustment_target other ON other.adjustment_id = mine.adjustment_id
    WHERE mine.target_observation_id = ?1";

/// The observations a play of this one can depend on, one step away: a
/// listen's, those joined to it by a `continues` link either way and the
/// echoes of its deliveries; an import's, the listen it is the echo of and
/// the streams and scrobbles the stream matcher could join it with; and any
/// observation a correction joins to it. [`rederive`] follows them as far
/// as they go.
fn neighbours(connection: &Connection, at: i64) -> Result<Vec<i64>, Error> {
    let (what, endpoint, listener, played_at, record): (String, i64, i64, Option<i64>, String) =
        connection
            .prepare_cached(
                "SELECT kind, endpoint_id, listener_id, played_at_ms, record
                 FROM history_observation WHERE id = ?1",
            )?
            .query_row([at], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?;
    let mut near = Vec::new();
    if what == "scrobble_import" {
        let scrobble: ScrobbleRecord = serde_json::from_str(&record)?;
        near.extend(echo_candidates(
            connection,
            endpoint,
            scrobble.played_at_ms,
            &scrobble.artist,
            &scrobble.title,
        )?);
        near.extend(crate::history_streams::neighbours(connection, at)?);
    } else if what == "stream_import" {
        near.extend(crate::history_streams::neighbours(connection, at)?);
    } else if what == "device_log" {
        let mine: LineRecord = serde_json::from_str(&record)?;
        let mut others = connection.prepare_cached(LINE_NEIGHBOURS)?;
        for other in others.query_map((endpoint, played_at, listener), |row| {
            Ok((row.get::<_, i64>(0)?, record_of::<LineRecord>(row, 1)?))
        })? {
            let (other, line) = other?;
            if line.position_ms == mine.position_ms
                && line.track_duration_ms == mine.track_duration_ms
            {
                near.push(other);
            }
        }
        near.extend(echoes_of(connection, at)?);
    } else if what == "capture" {
        for sql in CONTINUATION {
            let joined: Vec<i64> = connection
                .prepare_cached(sql)?
                .query_map([at], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            near.extend(joined);
        }
        near.extend(echoes_of(connection, at)?);
    } else {
        near.extend(echoes_of(connection, at)?);
    }
    let pinned: Vec<i64> = connection
        .prepare_cached(PINNED)?
        .query_map([at], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    near.extend(pinned);
    Ok(near)
}

/// Drops every derived play holding any observation in `observations`, and
/// every link to it, which `heard` tidies when it finishes. Returns
/// `(listener_id, recording_id)` pairs from dropped plays and whether any
/// dropped play was counted (`counts = 1 AND excluded = 0`).
fn drop_plays_of(
    connection: &Connection,
    observations: &BTreeSet<i64>,
    heard: &mut crate::history_heard::Linker<'_>,
) -> Result<(Vec<(i64, i64)>, bool), Error> {
    let mut plays = BTreeSet::new();
    let mut find = connection.prepare_cached(
        "SELECT play_event_id FROM play_event_observation WHERE observation_id = ?1",
    )?;
    for observation in observations {
        let found: Vec<i64> = find
            .query_map([observation], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        plays.extend(found);
    }
    let mut dropped_keys = Vec::new();
    let mut dropped_counted = false;
    if !plays.is_empty() {
        let json = serde_json::to_string(&plays.iter().copied().collect::<Vec<_>>())?;
        dropped_counted = connection
            .prepare_cached(
                "SELECT EXISTS (
                   SELECT 1 FROM play_event
                   WHERE id IN (SELECT value FROM json_each(?1))
                     AND counts = 1 AND excluded = 0
                 )",
            )?
            .query_row([&json], |row| row.get(0))?;
        let mut stmt = connection.prepare_cached(
            "SELECT DISTINCT listener_id, recording_id FROM play_event
             WHERE id IN (SELECT value FROM json_each(?1)) AND recording_id IS NOT NULL",
        )?;
        for row in stmt.query_map([&json], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))? {
            dropped_keys.push(row?);
        }
    }
    heard.unlink(&plays)?;
    for play in plays {
        connection
            .prepare_cached("DELETE FROM play_event_observation WHERE play_event_id = ?1")?
            .execute([play])?;
        connection
            .prepare_cached("DELETE FROM play_event WHERE id = ?1")?
            .execute([play])?;
    }
    Ok((dropped_keys, dropped_counted))
}

/// The payload this library holds of the listen `record` is of, under its
/// own player's endpoint.
fn stored_payload(connection: &Connection, record: &ListenRecord) -> Result<Option<String>, Error> {
    let (player, key) = (record.played_by(), record.observation_id);
    Ok(connection
        .query_row(
            "SELECT o.record FROM history_observation o
             JOIN history_endpoint e ON e.id = o.endpoint_id
             WHERE e.kind = 'player' AND e.player_uuid = ?1 AND o.external_key = ?2",
            (player.as_bytes(), key.as_bytes()),
            sql_row::scalar,
        )
        .optional()?)
}

/// Whether an observation already holds a listen's ID as its public ID. A capture
/// keeps its own ID as its public ID, so one not under the listen's own
/// player is of another endpoint: the ID was used again for another listen.
/// The listen is well formed, and never this one. Only that tells the two
/// apart, so a caller looks under the listen's own player first
/// ([`stored_payload`]).
fn id_taken(connection: &Connection, listen: &[u8]) -> Result<bool, Error> {
    Ok(connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM history_observation WHERE public_uuid = ?1)",
        [listen],
        sql_row::scalar,
    )?)
}

/// Computes the deterministic 16-byte `history_observation.public_uuid` of an
/// imported or device observation from `(endpoint, external_key)`.
///
/// Observations minted by Ritornel, captures and corrections, keep their own
/// UUID, their `external_key`, as `public_uuid`; imported and device
/// observations derive it deterministically from `(endpoint_uuid,
/// external_key)`, since their source key is no UUID of Ritornel's.
pub(crate) fn obs_uuid(
    connection: &Connection,
    endpoint: i64,
    external_key: &[u8],
) -> Result<[u8; 16], Error> {
    let ep_uuid: [u8; 16] = connection
        .prepare_cached("SELECT public_uuid FROM history_endpoint WHERE id = ?1")?
        .query_row([endpoint], |row| row.get(0))?;
    Ok(ritornel_store::observation_uuid(ep_uuid, external_key))
}

/// The endpoint's public ID and the source key of an observation, which a
/// play's ID is computed from.
fn keys(connection: &Connection, observation: i64) -> Result<([u8; 16], Vec<u8>), Error> {
    Ok(connection
        .prepare_cached(
            "SELECT e.public_uuid, o.external_key FROM history_observation o
             JOIN history_endpoint e ON e.id = o.endpoint_id WHERE o.id = +?1",
        )?
        .query_row([observation], |row| Ok((row.get(0)?, row.get(1)?)))?)
}

/// The columns of `play_event` that a play's [`Calendar`] is written to.
macro_rules! calendar_columns {
    () => {
        "zone_name, zone_basis, utc_offset_minutes, local_date_ymd, month_day, local_hour,
         local_dow, calendar_basis"
    };
}

/// The columns of `play_event` a play is written with, in order, but `rev`.
pub(crate) const PLAY_COLUMNS: &str = concat!(
    "public_uuid, listener_id, recording_id, track_id,
    source_item_id, event_at_ms, time_anchor, clock_basis, time_precision_ms, ",
    calendar_columns!(),
    ", evidence_class, played_ms, track_duration_ms, outcome, counts, count_basis,
    play_rule_version, grouper_version, excluded, context_kind, context_uuid, shuffle,
    not_before_ms, not_after_ms, is_ours"
);

/// What is written to `calendar_columns!`, in order.
fn calendar_values(calendar: &Calendar) -> [Value; 8] {
    let Calendar {
        zone_name,
        zone_basis,
        local,
        calendar_basis,
    } = calendar;
    [
        Value::from(zone_name.clone()),
        Value::from(zone_basis.as_str().to_owned()),
        Value::from(local.map(|local| local.offset_minutes)),
        Value::from(local.map(|local| local.date)),
        Value::from(local.map(|local| local.month_day)),
        Value::from(local.map(|local| local.hour)),
        Value::from(local.map(|local| local.weekday)),
        Value::from(calendar_basis.as_str().to_owned()),
    ]
}

/// A play as its rows are written: [`PLAY_COLUMNS`] and its observations,
/// the first first, each with its role and what joined it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlayRows {
    pub(crate) values: Vec<Value>,
    pub(crate) observations: Vec<(i64, String, Option<String>)>,
}

impl PlayRows {
    /// The play's public ID.
    pub(crate) fn id(&self) -> Option<&[u8]> {
        match self.values.first() {
            Some(Value::Blob(id)) => Some(id),
            _ => None,
        }
    }
}

/// The rows `play` is written as.
pub(crate) fn play_rows_of(connection: &Connection, play: &Play) -> Result<PlayRows, Error> {
    let head = play.observations.first().map_or(0, |&(head, _)| head.raw());
    let (endpoint, key) = keys(connection, head)?;
    let time = &play.time;
    let mut values = vec![
        Value::Blob(play_id(&endpoint, &key).to_vec()),
        Value::from(play.listener.raw()),
        Value::from(play.recording.map(RecordingKey::raw)),
        Value::from(play.appearance.map(TrackKey::raw)),
        Value::from(play.source_item.raw()),
        Value::from(time.event_at_ms),
        Value::from(time.anchor.as_str().to_owned()),
        Value::from(time.clock_basis.as_str().to_owned()),
        Value::from(time.precision_ms),
    ];
    values.extend(calendar_values(&time.calendar));
    values.extend([
        Value::from("observed".to_owned()),
        Value::from(play.played_ms),
        Value::from(play.track_duration_ms),
        Value::from(play.outcome.as_str().to_owned()),
        Value::from(play.counts),
        Value::from(play.count_basis.as_str().to_owned()),
        Value::from(play.play_rule_version),
        Value::from(play.grouper_version),
        Value::from(play.excluded),
        Value::from(play.context_kind.map(|kind| kind.as_str().to_owned())),
        Value::from(play.context_uuid.map(|id| id.to_vec())),
        Value::from(play.shuffle),
        Value::from(time.bounds_ms.map(|(from, _)| from)),
        Value::from(time.bounds_ms.map(|(_, to)| to)),
        Value::from(play.is_ours),
    ]);
    let joined: HashMap<ObservationKey, derive::Joined> = play.joined.iter().copied().collect();
    let observations = play
        .observations
        .iter()
        .map(|(observation, role)| {
            let by = joined.get(observation).map(|by| by.as_str().to_owned());
            (observation.raw(), role.as_str().to_owned(), by)
        })
        .collect();
    Ok(PlayRows {
        values,
        observations,
    })
}

/// Writes one play's rows and links it, with `heard`.
pub(crate) fn insert_play(
    connection: &Connection,
    rev: i64,
    rows: &PlayRows,
    heard: &mut crate::history_heard::Linker<'_>,
) -> Result<(), Error> {
    connection
        .prepare_cached(&format!(
            "INSERT INTO play_event ({PLAY_COLUMNS}, rev)
             VALUES ({}?)",
            "?, ".repeat(rows.values.len())
        ))?
        .execute(rusqlite::params_from_iter(
            rows.values.iter().chain([&Value::Integer(rev)]),
        ))?;
    let event = connection.last_insert_rowid();
    link_play(rows, event, heard)?;
    for (observation, role, joined_by) in &rows.observations {
        connection
            .prepare_cached(
                "INSERT INTO play_event_observation
                   (play_event_id, observation_id, role, joined_by, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute((event, observation, role, joined_by, rev))?;
    }
    Ok(())
}

/// Links the play stored as row `event`, whose rows are `rows`, with `heard`.
pub(crate) fn link_play(
    rows: &PlayRows,
    event: i64,
    heard: &mut crate::history_heard::Linker<'_>,
) -> Result<(), Error> {
    let int = |at: usize| match rows.values.get(at) {
        Some(Value::Integer(number)) => Some(*number),
        _ => None,
    };
    // A play is linked by its first observation, the one its ID is of.
    let primary = rows.observations.first();
    heard.link(&crate::history_heard::ToLink {
        event,
        listener: int(1).unwrap_or_default(),
        recording: int(2),
        appearance: int(3),
        primary: primary.map_or(0, |(observation, ..)| *observation),
        counted: int(21) == Some(1) && int(25) == Some(0),
        local_date: int(12),
        at_ms: int(5),
    })
}

/// Writes derived plays and links them, with `heard`, which the caller
/// finishes.
fn link_plays_conn(
    connection: &Connection,
    rev: i64,
    plays: &[Play],
    heard: &mut crate::history_heard::Linker<'_>,
) -> Result<(), Error> {
    for play in plays.iter().filter(|play| !play.observations.is_empty()) {
        insert_play(connection, rev, &play_rows_of(connection, play)?, heard)?;
    }
    Ok(())
}

test_helper! {
    /// Derives again what a change to a delivery can move: whether an import
    /// is the echo of its listen depends on the delivery's state and on the
    /// names the service took it under. With no import of that second on that
    /// account there is nothing to move.
    fn rederive_delivery(write: &Write<'_>, delivery: i64) -> Result<(), Error> {
        rederive_delivery_by(write, delivery, PlayRule::CURRENT)
    }
}

/// As [`rederive_delivery`], under `rule`.
pub(crate) fn rederive_delivery_by(
    write: &Write<'_>,
    delivery: i64,
    rule: PlayRule,
) -> Result<(), Error> {
    let connection = write.connection();
    let (listen, endpoint, seconds): (i64, i64, i64) = connection
        .prepare_cached(
            "SELECT observation_id, endpoint_id, sent_at_s FROM history_delivery
             WHERE id = ?1",
        )?
        .query_row([delivery], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    let imports = scrobbles_at(connection, endpoint, seconds * 1000)?;
    if imports.is_empty() {
        return Ok(());
    }
    let mut affected: BTreeSet<i64> = imports.into_iter().map(|(id, _)| id).collect();
    affected.insert(listen);
    rederive(write, &affected, rule)
}

/// Derives again every `device_log` observation of `endpoint` (and any play
/// sharing an observation or repeat with it), used when a target's `log_clock`
/// setting is updated.
#[cfg(feature = "portable-sync")]
pub fn rederive_endpoint_plays(write: &Write<'_>, endpoint: i64) -> Result<(), Error> {
    let observations: BTreeSet<i64> = write
        .connection()
        .prepare_cached(
            "SELECT id FROM history_observation
             WHERE endpoint_id = ?1 AND kind IN ('device_log', 'device_counter')",
        )?
        .query_map([endpoint], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    if observations.is_empty() {
        return Ok(());
    }
    rederive(write, &observations, PlayRule::CURRENT)
}

/// Derives again the plays of these observations, and of everything chained
/// to them or sharing an existing play with them, after something besides
/// new observations changed what they derive to.
pub(crate) fn rederive(
    write: &Write<'_>,
    observations: &BTreeSet<i64>,
    rule: PlayRule,
) -> Result<(), Error> {
    inputs_changed(write)?;
    rederive_new(write, observations, rule)
}

/// Marks that what plays derive from changed other than by new observations,
/// so that a rebuild under way derives every play again rather than keep
/// what it worked out before.
pub(crate) fn inputs_changed(write: &Write<'_>) -> Result<(), Error> {
    let current: i64 = write
        .connection()
        .prepare_cached("SELECT history_input_revision FROM library_meta WHERE id = 1")?
        .query_row([], |row| row.get(0))?;
    if current == write.rev() {
        return Ok(());
    }
    write
        .connection()
        .prepare_cached("UPDATE library_meta SET history_input_revision = ?1 WHERE id = 1")?
        .execute([write.rev()])?;
    Ok(())
}

/// As [`rederive`], for observations just stored: a rebuild under way
/// derives them again when it finishes.
pub(crate) fn rederive_new(
    write: &Write<'_>,
    observations: &BTreeSet<i64>,
    rule: PlayRule,
) -> Result<(), Error> {
    if observations.is_empty() {
        return Ok(());
    }
    write.touch(InvalidationSet::STATS);
    let around = around(write.connection(), observations)?;
    // A play that moves to another recording can take its love with it.
    let (touched, search_changed) =
        rederive_around(write.connection(), write.rev(), &around, rule, true)?;
    write.touch(touched);
    if search_changed {
        write.invalidate_search();
    }
    Ok(())
}

/// These observations, and every one chained to them or sharing a play
/// with them: what [`rederive_new`] derives again.
pub(crate) fn around(
    connection: &Connection,
    observations: &BTreeSet<i64>,
) -> Result<BTreeSet<i64>, Error> {
    let mut around = BTreeSet::new();
    let mut todo: Vec<i64> = observations.iter().copied().collect();
    // Widen to every observation currently sharing a derived play with any
    // affected observation so moving an echo or breaking a chain can never
    // drop a sibling observation's play.
    let mut siblings = connection.prepare_cached(
        "SELECT other.observation_id
         FROM play_event_observation mine
         JOIN play_event_observation other ON other.play_event_id = mine.play_event_id
         WHERE mine.observation_id = ?1",
    )?;
    while let Some(observation) = todo.pop() {
        if !around.insert(observation) {
            continue;
        }
        for near in neighbours(connection, observation)? {
            if !around.contains(&near) {
                todo.push(near);
            }
        }
        for sibling in siblings.query_map([observation], |row| row.get::<_, i64>(0))? {
            let sibling = sibling?;
            if !around.contains(&sibling) {
                todo.push(sibling);
            }
        }
    }
    Ok(around)
}

/// Drops the plays of `around`, observations [`around`] returned, and
/// derives theirs again by `rule`. It returns what the totals changed of what
/// recordings show: their plays, and a love or rating a play moved.
pub(crate) fn rederive_around(
    connection: &Connection,
    rev: i64,
    around: &BTreeSet<i64>,
    rule: PlayRule,
    sync_totals: bool,
) -> Result<(InvalidationSet, bool), Error> {
    // One linker drops the plays' links and makes the new ones, so that a
    // row the old plays and the new share is never dropped and made again.
    let mut heard = crate::history_heard::Linker::new(connection, rev);
    let (dropped_keys, dropped_counted) = drop_plays_of(connection, around, &mut heard)?;
    let listens = listens(connection, Some(around))?;
    let imports = imports(connection, Some(around))?;
    let lines = device_lines(connection, Some(around))?;
    let counters = device_counters(connection, Some(around))?;
    let streams = crate::history_streams::streams(connection, Some(around))?;
    let items: BTreeSet<i64> = listens
        .iter()
        .map(|listen| listen.source_item.raw())
        .chain(imports.iter().map(|import| import.source_item.raw()))
        .chain(lines.iter().map(|line| line.source_item.raw()))
        .chain(counters.iter().map(|counter| counter.source_item.raw()))
        .chain(streams.iter().map(|stream| stream.source_item.raw()))
        .collect();
    let tracks: BTreeSet<i64> = streams
        .iter()
        .map(|stream| stream.source_item.raw())
        .collect();
    let plays = derive::derive(&Inputs {
        listens: &listens,
        imports: &imports,
        device_lines: &lines,
        device_counters: &counters,
        bindings: &bindings(connection, Some(&items))?,
        corrections: &corrections(connection)?,
        zone_periods: &zone_periods(connection)?,
        rule,
        lengths: &crate::history_streams::lengths(connection, &tracks)?,
        streams: &streams,
    });
    let inserted_counted = plays.iter().any(|play| play.counts && !play.excluded);
    link_plays_conn(connection, rev, &plays, &mut heard)?;
    let names_changed = heard.finish()?;
    let search_changed = dropped_counted || inserted_counted || names_changed;
    if !sync_totals {
        return Ok((InvalidationSet::NONE, search_changed));
    }
    let touched = crate::totals::sync_for_plays(connection, rev, &dropped_keys, &plays)?;
    Ok((touched, search_changed))
}

/// Every play, derived from scratch, as the rows a rebuild would write.
pub(crate) fn derive_all(connection: &Connection, rule: PlayRule) -> Result<Vec<Play>, Error> {
    let listens = listens(connection, None)?;
    let imports = imports(connection, None)?;
    let streams = crate::history_streams::streams(connection, None)?;
    Ok(derive::derive(&Inputs {
        listens: &listens,
        imports: &imports,
        device_lines: &device_lines(connection, None)?,
        device_counters: &device_counters(connection, None)?,
        bindings: &bindings(connection, None)?,
        corrections: &corrections(connection)?,
        zone_periods: &zone_periods(connection)?,
        rule,
        lengths: &crate::history_streams::lengths_of(&streams),
        streams: &streams,
    }))
}

/// Drops every play and derives each again, in the write: what applying or
/// undoing a run of streams does, since a stream in force or out of it can
/// move a track's length, and so any play of it.
pub(crate) fn derive_every_play(write: &Write<'_>) -> Result<(), Error> {
    derive_every_play_by(write, PlayRule::CURRENT)
}

/// Drops every play and derives each again by `rule`, in the write.
pub(crate) fn derive_every_play_by(write: &Write<'_>, rule: PlayRule) -> Result<(), Error> {
    inputs_changed(write)?;
    write.invalidate_search();
    write.touch(InvalidationSet::STATS);
    write.touch(derive_every_play_conn(
        write.connection(),
        write.rev(),
        rule,
        true,
    )?);
    Ok(())
}

/// Drops every play and derives each again by `rule`, returning what the
/// totals changed of what recordings show, or nothing without `sync_totals`.
pub(crate) fn derive_every_play_conn(
    connection: &Connection,
    rev: i64,
    rule: PlayRule,
    sync_totals: bool,
) -> Result<InvalidationSet, Error> {
    crate::history_heard::clear(connection)?;
    connection.execute("DELETE FROM play_event_observation", [])?;
    connection.execute("DELETE FROM play_event", [])?;
    let plays = derive_all(connection, rule)?;
    let mut heard = crate::history_heard::Linker::new(connection, rev);
    link_plays_conn(connection, rev, &plays, &mut heard)?;
    let _ = heard.finish()?;
    if !sync_totals {
        return Ok(InvalidationSet::NONE);
    }
    crate::totals::sync_all(connection, rev)
}

/// Brings the plays of `listener` in line with their zones, which were `was` and are `now`,
/// and gives how many changed. Of most a zone moves the [`Calendar`] alone, which is
/// written over. A line of a player's log has its instant read in a zone, so those are
/// derived again that can take their zone from where the two differ, or whose player's clock
/// was checked there.
fn rezone(
    write: &Write<'_>,
    listener: i64,
    was: &[TimeZonePeriod],
    now: &[TimeZonePeriod],
) -> Result<i64, Error> {
    // Outside the span of the periods that were added or removed, both sets agree.
    let gone = was.iter().filter(|period| !now.contains(period));
    let come = now.iter().filter(|period| !was.contains(period));
    let Some((from, to)) = gone
        .chain(come)
        .map(|of| (of.from_ms.unwrap_or(i64::MIN), of.to_ms.unwrap_or(i64::MAX)))
        .reduce(|one, other| (one.0.min(other.0), one.1.max(other.1)))
    else {
        return Ok(0);
    };
    inputs_changed(write)?;
    let (connection, rev) = (write.connection(), write.rev());
    // `played_at_ms` of a line is what the player's clock showed at its end, as if in UTC.
    // A line of a clock on local time takes its zone from its end, which is within 14 hours of
    // that. One of a clock on UTC takes it from its beginning, which is
    // `MAX_DEVICE_ELAPSED_MS`, a day, before that at most. A check of the clock moves every
    // line of its read, however far away, so it selects them by itself.
    let lines: BTreeSet<i64> = connection
        .prepare_cached(
            "SELECT o.id FROM history_observation o JOIN device_read r ON r.id = o.device_read_id
             WHERE o.kind = 'device_log' AND o.listener_id = ?1
               AND (o.played_at_ms BETWEEN ?2 - ?4 AND ?3 + ?4
                    OR r.host_clock_at_ms BETWEEN ?2 AND ?3)",
        )?
        .query_map((listener, from, to, derive::MAX_DEVICE_ELAPSED_MS), |row| {
            row.get(0)
        })?
        .collect::<Result<_, _>>()?;
    let mut changed = rederive_counted(write, &lines)?;
    // Read whole first: an index that this goes by may be of what is written.
    let plays: Vec<(i64, i64, Option<i64>, Option<String>)> = connection
        .prepare_cached(PLAYS_DATED_BY_ZONE)?
        .query_map((listener, from, to), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    let mut play = connection.prepare_cached(concat!(
        "UPDATE play_event SET (",
        calendar_columns!(),
        ") = (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8), rev = ?9 WHERE id = ?10 AND (",
        calendar_columns!(),
        ") IS NOT (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
    ))?;
    let mut artists = connection.prepare_cached(
        "UPDATE play_event_artist SET local_date_ymd = ?2, rev = ?3 WHERE play_event_id = ?1",
    )?;
    let mut recordings = Vec::new();
    for (id, at_ms, recording, captured) in plays {
        let captured = captured.as_deref();
        let calendar = Calendar::at(captured, ListenerKey::from_raw(listener), at_ms, now);
        let row = [Value::from(rev), Value::from(id)];
        let values = calendar_values(&calendar).into_iter().chain(row);
        if play.execute(rusqlite::params_from_iter(values))? > 0 {
            artists.execute((id, calendar.local.map(|local| local.date), rev))?;
            recordings.extend(recording);
            changed += 1;
        }
    }
    crate::totals::sync_for_recordings(connection, rev, listener, &recordings)?;
    Ok(changed)
}

/// The plays of a listener in a span of time of which a zone moves the [`Calendar`] alone,
/// each with the zone that was captured. Every other kind of observation has to be derived
/// again where a zone moves its play, as [`rezone`] does with `device_log`. A play of a
/// `device_counter` has no instant, and an `adjustment` is no play.
const PLAYS_DATED_BY_ZONE: &str = "
    SELECT p.id, p.event_at_ms, p.recording_id, o.zone_name
    FROM play_event p
    JOIN play_event_observation head ON head.play_event_id = p.id AND head.role = 'primary'
    JOIN history_observation o ON o.id = head.observation_id
    WHERE p.listener_id = ?1 AND p.event_at_ms BETWEEN ?2 AND ?3
      AND o.kind IN ('capture', 'scrobble_import', 'stream_import')";

/// Derives again the plays of these observations and of what is chained to them, and gives
/// how many changed.
fn rederive_counted(write: &Write<'_>, observations: &BTreeSet<i64>) -> Result<i64, Error> {
    if observations.is_empty() {
        return Ok(0);
    }
    let connection = write.connection();
    let around = around(connection, observations)?;
    let rows = || -> Result<Vec<String>, Error> {
        let mut rows = Vec::new();
        for observation in &around {
            rows.extend(derived_where(
                connection,
                "WHERE pe.id = (SELECT play_event_id FROM play_event_observation
                                WHERE observation_id = ?1 AND role = 'primary')",
                &[observation],
            )?);
        }
        Ok(rows)
    };
    let before = rows()?;
    let rule = PlayRule::CURRENT;
    let (touched, _) = rederive_around(connection, write.rev(), &around, rule, true)?;
    write.touch(touched);
    Ok(count_changed(&before, &rows()?))
}

/// The derived tables, one line per play with its observations and links,
/// in the order of the plays' IDs: what a rebuild is compared by.
pub(crate) fn derived(connection: &Connection) -> Result<Vec<String>, Error> {
    derived_where(connection, "", &[])
}

/// As [`derived`], of the plays `clause` (a `WHERE` on `pe`, or nothing)
/// keeps. Each line begins with the play's ID in hex; row keys and `rev`
/// are left out, since a rebuild writes them anew, as is how a name is
/// spelled, which other plays move.
pub(crate) fn derived_where(
    connection: &Connection,
    clause: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<String>, Error> {
    let mut statement = connection.prepare_cached(&format!(
        "SELECT hex(pe.public_uuid), pe.listener_id, pe.recording_id, pe.track_id,
                pe.source_item_id, pe.event_at_ms, pe.time_anchor, pe.clock_basis,
                pe.time_precision_ms, pe.zone_name, pe.zone_basis, pe.utc_offset_minutes,
                pe.local_date_ymd, pe.month_day, pe.local_hour, pe.local_dow, pe.calendar_basis,
                pe.not_before_ms, pe.not_after_ms, pe.evidence_class, pe.played_ms,
                pe.track_duration_ms, pe.outcome, pe.counts, pe.count_basis,
                pe.play_rule_version, pe.grouper_version, pe.excluded, pe.context_kind,
                hex(pe.context_uuid), pe.shuffle, pe.is_ours,
                (SELECT group_concat(observation_id || ':' || role || ':'
                                     || coalesce(joined_by, ''), ',')
                 FROM (SELECT observation_id, role, joined_by FROM play_event_observation
                       WHERE play_event_id = pe.id ORDER BY observation_id)),
                (SELECT group_concat(link, ',' ORDER BY link_id)
                 FROM (SELECT l.id AS link_id,
                              concat_ws(':', iif(h.artist_id IS NULL, 'n' || h.name_key,
                                                 'a' || h.artist_id),
                                        quote(l.spelling), l.listener_id, l.counted,
                                        quote(l.local_date_ymd), quote(l.event_at_ms)) AS link
                       FROM play_event_artist l JOIN heard_artist h ON h.id = l.heard_artist_id
                       WHERE l.play_event_id = pe.id)),
                (SELECT concat_ws(':', iif(h.release_group_id IS NULL,
                                           'n' || a.name_key || '/' || h.name_key,
                                           'r' || h.release_group_id),
                                  quote(pe.album_spelling), pe.listener_id,
                                  pe.counts = 1 AND pe.excluded = 0,
                                  quote(pe.local_date_ymd), quote(pe.event_at_ms))
                 FROM heard_album h
                 LEFT JOIN heard_artist a ON a.id = h.heard_artist_id
                 WHERE h.id = pe.heard_album_id)
         FROM play_event pe {clause} ORDER BY pe.public_uuid"
    ))?;
    let columns = statement.column_count();
    let rows = statement.query_map(params, |row| {
        (0..columns)
            .map(|column| {
                Ok(match row.get_ref(column)? {
                    rusqlite::types::ValueRef::Null => "-".to_owned(),
                    rusqlite::types::ValueRef::Integer(number) => number.to_string(),
                    rusqlite::types::ValueRef::Real(number) => number.to_string(),
                    rusqlite::types::ValueRef::Text(text) => {
                        String::from_utf8_lossy(text).into_owned()
                    }
                    rusqlite::types::ValueRef::Blob(bytes) => {
                        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
                    }
                })
            })
            .collect::<rusqlite::Result<Vec<String>>>()
            .map(|columns| columns.join("|"))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Builds a SQL `WHERE` predicate and parameter list for a window target.
/// Filters observations of an endpoint, optional source item, and half-open
/// time bounds. Empty clauses are omitted so SQLite uses endpoint/time indexes.
fn window_where(window: Window, from_col: &str, to_col: &str) -> (String, Vec<Value>) {
    let mut clauses = vec!["o.endpoint_id = ?".to_owned()];
    let mut params = vec![Value::Integer(window.endpoint.raw())];
    if let Some(item) = window.source_item {
        clauses.push("o.source_item_id = ?".to_owned());
        params.push(Value::Integer(item.raw()));
    }
    if let Some(from) = window.from_ms {
        clauses.push(format!("{from_col} >= ?"));
        params.push(Value::Integer(from));
    }
    if let Some(to) = window.to_ms {
        clauses.push(format!("{to_col} < ?"));
        params.push(Value::Integer(to));
    }
    (clauses.join(" AND "), params)
}

/// The observations matched by a window target on one endpoint: reported
/// plays by when their source says they played, log plays by their derived
/// instant, and undated counter plays when `[not_before_ms, not_after_ms]`
/// lies inside the window.
fn window_observations(connection: &Connection, window: Window) -> Result<Vec<i64>, Error> {
    let (reported, mut params) = window_where(window, "o.played_at_ms", "o.played_at_ms");
    let (dated, dated_params) = window_where(window, "pe.event_at_ms", "pe.event_at_ms");
    let (bounded, bounded_params) = window_where(
        window,
        "pe.not_before_ms",
        "max(pe.not_before_ms, pe.not_after_ms)",
    );
    params.extend(dated_params);
    params.extend(bounded_params);
    let mut statement = connection.prepare(&format!(
        "SELECT o.id FROM history_observation o
         WHERE o.kind IN ('capture', 'scrobble_import', 'stream_import') AND {reported}
         UNION ALL
         SELECT o.id FROM history_observation o
         JOIN play_event_observation peo ON peo.observation_id = o.id
         JOIN play_event pe ON pe.id = peo.play_event_id
         WHERE o.kind = 'device_log' AND {dated}
         UNION ALL
         SELECT o.id FROM history_observation o
         JOIN play_event_observation peo ON peo.observation_id = o.id
         JOIN play_event pe ON pe.id = peo.play_event_id
         WHERE o.kind = 'device_counter' AND {bounded}"
    ))?;
    let found = statement.query_map(rusqlite::params_from_iter(params), |row| row.get(0))?;
    Ok(found.collect::<Result<_, _>>()?)
}

/// What a correction says besides its record.
#[derive(Debug, Default)]
struct Adjustment<'a> {
    verb: &'static str,
    note: Option<&'a str>,
    session: Option<Id>,
    window: Option<Window>,
    recording: Option<i64>,
    appearance: Option<i64>,
}

/// Writes a correction keyed `key` on the manual endpoint `manual`, made
/// by `listener`, with `record`, what it says and its targets, and returns
/// its observation's row.
fn insert_correction(
    write: &Write<'_>,
    (manual, key, listener): (i64, Id, i64),
    record: &AdjustmentRecord,
    adjustment: &Adjustment<'_>,
    targets: &[i64],
) -> Result<i64, Error> {
    // A correction changes what plays derive from even when no play is of
    // it yet, such as a window a rebuild under way has not derived.
    inputs_changed(write)?;
    let connection = write.connection();
    connection
        .prepare_cached(
            "INSERT INTO history_observation
               (public_uuid, endpoint_id, external_key, kind, listener_id, captured_at_ms,
                received_at_ms, zone_basis, ingested_at_revision, record_version, record, rev)
             VALUES (?1, ?2, ?3, 'adjustment', ?4, ?5, ?5, 'none', ?6, ?7, ?8, ?6)",
        )?
        .execute(rusqlite::params![
            key.as_bytes(),
            manual,
            key.as_bytes(),
            listener,
            write.now_ms(),
            write.rev(),
            RECORD_VERSION,
            serde_json::to_string(record)?,
        ])?;
    let correction = connection.last_insert_rowid();
    let window = adjustment.window;
    connection
        .prepare_cached(
            "INSERT INTO history_adjustment
               (observation_id, verb, target_endpoint_id, target_from_at_ms, target_to_at_ms,
                recording_id, track_id, source_item_id, note, actor_session_uuid, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?
        .execute(rusqlite::params![
            correction,
            adjustment.verb,
            window.map(|window| window.endpoint.raw()),
            window.and_then(|window| window.from_ms),
            window.and_then(|window| window.to_ms),
            adjustment.recording,
            adjustment.appearance,
            window.and_then(|window| window.source_item.map(SourceItemKey::raw)),
            adjustment.note,
            adjustment.session.as_ref().map(Id::as_bytes),
            write.rev(),
        ])?;
    for target in targets {
        connection
            .prepare_cached(
                "INSERT INTO history_adjustment_target
                   (adjustment_id, target_observation_id, rev)
                 VALUES (?1, ?2, ?3)",
            )?
            .execute((correction, target, write.rev()))?;
    }
    Ok(correction)
}

test_helper! {
    /// Sets aside each of `targets`, observations of the account's history,
    /// with an `exclude` correction of its own on the manual endpoint, which
    /// says `note` and whose payload names its `reason` where it has one, and
    /// derives their plays again by `rule`. Nothing is removed, and a
    /// correction is revoked as any other is.
    fn exclude(
        write: &Write<'_>,
        targets: &[i64],
        note: &str,
        reason: Option<&str>,
        rule: PlayRule,
    ) -> Result<(), Error> {
        if targets.is_empty() {
            return Ok(());
        }
        let connection = write.connection();
        let manual: i64 = connection
            .query_row(
                "SELECT id FROM history_endpoint WHERE kind = 'manual'",
                [],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::Corrupt("a library with no manual endpoint"))?;
        let payload = AdjustmentRecord::Exclude {
            reason: reason.map(str::to_owned),
            note: Some(note.to_owned()),
        };
        for target in targets {
            let listener: i64 = connection.query_row(
                "SELECT listener_id FROM history_observation WHERE id = ?1",
                [target],
                |row| row.get(0),
            )?;
            let adjustment = Adjustment {
                verb: "exclude",
                note: Some(note),
                ..Adjustment::default()
            };
            let key = write.new_id()?;
            insert_correction(
                write,
                (manual, key, listener),
                &payload,
                &adjustment,
                &[*target],
            )?;
        }
        rederive(write, &targets.iter().copied().collect(), rule)
    }
}

/// Revokes the correction `correction`, an observation's row, with a
/// `revoke` correction on the manual endpoint that says `note`, and derives
/// every play it touched again by `rule`.
pub(crate) fn revoke(
    write: &Write<'_>,
    correction: i64,
    note: &str,
    rule: PlayRule,
) -> Result<(), Error> {
    revoke_by(write, correction, Some(note), None, rule).map(|_| ())
}

/// [`revoke`], by the client session `session` where there is one. Returns
/// the revocation's key.
fn revoke_by(
    write: &Write<'_>,
    correction: i64,
    note: Option<&str>,
    session: Option<Id>,
    rule: PlayRule,
) -> Result<Id, Error> {
    let connection = write.connection();
    let (manual, listener, target): (i64, i64, [u8; 16]) = connection.query_row(
        "SELECT endpoint_id, listener_id, external_key FROM history_observation WHERE id = ?1",
        [correction],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let key = write.new_id()?;
    let payload = AdjustmentRecord::Revoke {
        target_observation_id: Id::from_bytes(target).into(),
        note: note.map(str::to_owned),
    };
    let adjustment = Adjustment {
        verb: "revoke",
        note,
        session,
        ..Adjustment::default()
    };
    insert_correction(
        write,
        (manual, key, listener),
        &payload,
        &adjustment,
        &[correction],
    )?;
    let affected = correction_affected_observations(connection, correction)?;
    rederive(write, &affected, rule)?;
    Ok(key)
}

/// The non-correction observations affected by a correction, following
/// `revoke` targets down to the corrections they undo.
fn correction_affected_observations(
    connection: &Connection,
    correction: i64,
) -> Result<BTreeSet<i64>, Error> {
    let all = corrections(connection)?;
    let by_id: HashMap<i64, &Correction> = all
        .iter()
        .map(|entry| (entry.observation.raw(), entry))
        .collect();
    let mut seen_corrections = BTreeSet::new();
    let mut todo = vec![correction];
    let mut affected = BTreeSet::new();
    while let Some(id) = todo.pop() {
        if !seen_corrections.insert(id) {
            continue;
        }
        let Some(entry) = by_id.get(&id) else {
            continue;
        };
        if entry.verb == Verb::Revoke {
            todo.extend(entry.targets.iter().map(|t| t.raw()));
            continue;
        }
        affected.extend(entry.targets.iter().map(|t| t.raw()));
        if let Some(window) = entry.window {
            affected.extend(window_observations(connection, window)?);
        }
    }
    Ok(affected)
}

/// Plays touched by any source item in the JSON array `?1`, with their
/// member observations, read from `json_each(?1)` so SQLite never scans
/// `play_event` or `history_observation`.
pub(crate) const SCOPED_PLAY_CANDIDATES: &str = "WITH t AS (
        SELECT DISTINCT x.play_event_id
        FROM json_each(?1)
        CROSS JOIN history_observation yo ON yo.source_item_id = json_each.value
        CROSS JOIN play_event_observation x ON x.observation_id = yo.id
    )
    SELECT pe.id, pe.recording_id, pe.track_id,
           pe.source_item_id, pe.event_at_ms, pe.not_before_ms, pe.not_after_ms,
           o.id, o.kind, peo.role, peo.joined_by,
           o.endpoint_id, o.source_item_id, o.played_at_ms
    FROM t
    JOIN play_event pe ON pe.id = t.play_event_id
    JOIN play_event_observation peo ON peo.play_event_id = pe.id
    JOIN history_observation o ON o.id = peo.observation_id
    ORDER BY pe.id, o.id";

/// The device lines of moved source items that corroborate a play, or whose
/// play has an echo observation whose correction may mask a placement move
/// across `derive_lines`: of the JSON array `?1` when `scoped`, else of the
/// items the write `?1` changed. Each `CROSS JOIN` keeps SQLite reading from
/// the items.
pub(crate) fn moved_repeats(scoped: bool) -> String {
    let moved = if scoped {
        "SELECT value AS id FROM json_each(?1)"
    } else {
        "SELECT id FROM source_item WHERE rev = ?1
         UNION SELECT source_item_id FROM placement WHERE rev = ?1
         UNION SELECT p.source_item_id FROM entity_successor es
               JOIN placement p ON p.recording_id = es.entity_id WHERE es.rev = ?1"
    };
    let echo = "m.joined_by = 'repeat' OR (m.role = 'primary' AND EXISTS (
        SELECT 1 FROM play_event_observation other
        JOIN history_observation oo ON oo.id = other.observation_id
        WHERE other.play_event_id = m.play_event_id AND oo.kind <> 'device_log'))";
    let base = format!(
        "SELECT o.id FROM ({moved}) si
         CROSS JOIN history_observation o ON o.source_item_id = si.id
         CROSS JOIN play_event_observation m ON m.observation_id = o.id
         WHERE o.kind = 'device_log' AND ({echo})"
    );
    if scoped {
        return base;
    }
    format!(
        "{base} UNION SELECT o.id FROM entity_successor es
         JOIN history_adjustment adj
           ON adj.recording_id = es.entity_id AND adj.verb = 'set_recording'
         LEFT JOIN history_adjustment_target hat ON hat.adjustment_id = adj.observation_id
         JOIN history_observation o ON o.kind = 'device_log'
          AND (o.id = hat.target_observation_id OR (adj.target_endpoint_id = o.endpoint_id
               AND (adj.source_item_id IS NULL OR adj.source_item_id = o.source_item_id)))
         JOIN play_event_observation m ON m.observation_id = o.id
         WHERE es.rev = ?1 AND ({echo})"
    )
}

fn load_set_recording_corrections(connection: &Connection) -> Result<Vec<Correction>, Error> {
    if connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM history_adjustment WHERE verb = 'set_recording')",
        [],
        |row| row.get(0),
    )? {
        corrections(connection)
    } else {
        Ok(Vec::new())
    }
}

pub(crate) fn has_active_recording_overrides(connection: &Connection) -> Result<bool, Error> {
    let all = load_set_recording_corrections(connection)?;
    Ok(!derive::RecordingOverrides::build(&all).is_empty())
}

/// The plays whose binding is not what derivation would give them now: a
/// scan, a merge or an observation correction has moved what they point to
/// since they were derived. Of the plays of these source items alone, when
/// `items` (a JSON array) is given.
fn stale_bindings(connection: &Connection, items: Option<&str>) -> Result<BTreeSet<i64>, Error> {
    let all_corrections = load_set_recording_corrections(connection)?;
    let overrides = derive::RecordingOverrides::build(&all_corrections);
    if items.is_none() && overrides.is_empty() {
        let mut statement = connection.prepare_cached(
            "SELECT peo.observation_id FROM play_event pe
             JOIN play_event_observation peo ON peo.play_event_id = pe.id
             LEFT JOIN placement a ON a.source_item_id = pe.source_item_id
             LEFT JOIN entity_successor sr ON sr.entity_id = a.recording_id
             LEFT JOIN entity_successor sta ON sta.entity_id = a.track_id
             LEFT JOIN track ta_canon
               ON ta_canon.id = coalesce(sta.successor_id, a.track_id)
             LEFT JOIN entity_successor sr_ta ON sr_ta.entity_id = ta_canon.recording_id
             WHERE pe.recording_id IS NOT coalesce(sr.successor_id, a.recording_id)
                OR pe.track_id IS NOT
                   (CASE WHEN coalesce(sr_ta.successor_id, ta_canon.recording_id)
                              = coalesce(sr.successor_id, a.recording_id)
                         THEN coalesce(sta.successor_id, a.track_id) END)",
        )?;
        let rows = statement.query_map([], |row| row.get(0))?;
        return Ok(rows.collect::<Result<_, _>>()?);
    }

    type Cand = (
        i64,
        Option<Binding>,
        Option<SourceItemKey>,
        Vec<derive::StoredPlayMember>,
    );
    let mut statement = connection.prepare_cached(if items.is_some() {
        SCOPED_PLAY_CANDIDATES
    } else {
        "SELECT pe.id, pe.recording_id, pe.track_id, pe.source_item_id,
                pe.event_at_ms, pe.not_before_ms, pe.not_after_ms,
                o.id, o.kind, peo.role, peo.joined_by,
                o.endpoint_id, o.source_item_id, o.played_at_ms
         FROM play_event pe
         JOIN play_event_observation peo ON peo.play_event_id = pe.id
         JOIN history_observation o ON o.id = peo.observation_id
         ORDER BY pe.id, o.id"
    })?;
    let mut rows = statement.query(rusqlite::params_from_iter(items))?;
    let mut candidates: Vec<Cand> = Vec::new();
    let mut needed_items = BTreeSet::new();
    let mut current: Option<Cand> = None;
    while let Some(row) = rows.next()? {
        let pe_id: i64 = row.get(0)?;
        if current.as_ref().is_some_and(|c| c.0 != pe_id) {
            candidates.extend(current.take());
        }
        let kind_str: String = row.get(8)?;
        let bounds = row.get::<_, Option<i64>>(5)?.zip(row.get(6)?);
        let Some(wt) = derive::ObservationWindowTime::for_stored_kind(
            &kind_str,
            row.get(13)?,
            row.get(4)?,
            bounds,
        ) else {
            continue;
        };
        if current.is_none() {
            let source_item: Option<i64> = row.get(3)?;
            if items.is_some() {
                needed_items.extend(source_item);
            }
            let rec: Option<i64> = row.get(1)?;
            let track = row.get::<_, Option<i64>>(2)?.map(TrackKey::from_raw);
            let stored = rec.map(|r| Binding {
                recording: RecordingKey::from_raw(r),
                appearance: track,
            });
            current = Some((
                pe_id,
                stored,
                source_item.map(SourceItemKey::from_raw),
                Vec::new(),
            ));
        }
        if let Some(entry) = current.as_mut() {
            let member_si: Option<i64> = row.get(12)?;
            if items.is_some() {
                needed_items.extend(member_si);
            }
            entry.3.push(derive::StoredPlayMember {
                observation: ObservationKey::from_raw(row.get(7)?),
                endpoint: EndpointKey::from_raw(row.get(11)?),
                source_item: member_si.map(SourceItemKey::from_raw),
                window_time: wt,
                primary: row.get::<_, String>(9)? == "primary",
                device_log: kind_str == "device_log",
                joined_repeat: row.get::<_, Option<String>>(10)?.as_deref() == Some("repeat"),
            });
        }
    }
    candidates.extend(current.take());

    let item_bindings = if candidates.is_empty() || (items.is_some() && needed_items.is_empty()) {
        HashMap::new()
    } else {
        bindings(connection, items.is_some().then_some(&needed_items))?
    };
    let mut stale = BTreeSet::new();
    for (_, stored, source_item, members) in candidates {
        if derive::play_binding_stale(stored, source_item, &members, &overrides, |item| {
            item_bindings.get(&item).copied()
        }) {
            stale.extend(members.iter().map(|m| m.observation.raw()));
        }
    }
    Ok(stale)
}

/// What a change to the catalog moves, in its write: plays follow their
/// source items' new bindings, and what each play was heard as follows the
/// catalog. Only what `inputs` says changed, when they are given.
pub fn catalog_changed(write: &Write<'_>, inputs: Option<&HistoryInputs>) -> Result<(), Error> {
    let scoped = inputs.filter(|inputs| !inputs.everything);
    rebind_items(write, scoped.map(|inputs| inputs.source_items.as_slice()))?;
    if crate::history_heard::catalog_changed(write.connection(), write.rev(), scoped)? {
        write.touch(InvalidationSet::STATS);
    }
    // A recording split or merged can take plays, a rating or a love with it.
    write.touch(crate::totals::sync_for_catalog_change(
        write.connection(),
        write.rev(),
        scoped,
    )?);
    Ok(())
}

/// Derives again the plays whose binding has moved, in the transaction that
/// moves bindings: the resolver's, through [`catalog_changed`], and the
/// matcher's.
#[cfg(feature = "test-helpers")]
pub fn rebind(write: &Write<'_>) -> Result<(), Error> {
    rebind_items(write, None)
}

/// As [`rebind`], of the plays of these source items alone when given.
pub(crate) fn rebind_items(write: &Write<'_>, items: Option<&[i64]>) -> Result<(), Error> {
    let connection = write.connection();
    if items.is_some_and(<[i64]>::is_empty) {
        return Ok(());
    }
    let items = items.map(serde_json::to_string).transpose()?;
    let mut stale = stale_bindings(connection, items.as_deref())?;
    let rev = write.rev();
    let moved: &dyn rusqlite::ToSql = items.as_ref().map_or(&rev, |items| items);
    let mut repeats = connection.prepare_cached(&moved_repeats(items.is_some()))?;
    for row in repeats.query_map([moved], |row| row.get(0))? {
        stale.insert(row?);
    }
    if stale.is_empty() {
        return Ok(());
    }
    rederive(write, &stale, PlayRule::CURRENT)
}

/// The endpoint of `player`, if it has one, with the public ID of the server
/// that drives it and its name.
fn player_endpoint(
    connection: &Connection,
    player: Id,
) -> Result<Option<(i64, Id, String)>, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT e.id, s.public_uuid, e.name FROM history_endpoint e
             JOIN server s ON s.id = e.server_id
             WHERE e.kind = 'player' AND e.player_uuid = ?1",
        )?
        .query_row([player.as_bytes()], |row| {
            Ok((row.get(0)?, Id::from_bytes(row.get(1)?), row.get(2)?))
        })
        .optional()?)
}

/// The row of a server in the library's registry.
fn server_row(connection: &Connection, server: Id) -> Result<Option<i64>, Error> {
    Ok(connection
        .query_row(
            "SELECT id FROM server WHERE public_uuid = ?1",
            [server.as_bytes()],
            |row| row.get(0),
        )
        .optional()?)
}

/// Whether `stored`, a listen's record as this library holds it, is `record`,
/// written as `payload`: the same listen sent again, though its fields be
/// written in another order.
fn same_listen(stored: &str, payload: &str, record: &ListenRecord) -> bool {
    stored == payload || serde_json::from_str::<ListenRecord>(stored).is_ok_and(|s| s == *record)
}

ritornel_store::sql_row! {
    /// A listen held under the key of one sent at its endpoint.
    struct HeldListen {
        id: i64,
        record: String,
    }
}

/// Stores one listen, in the transaction of `write`, and derives its play.
/// `received_at_ms` is when the hub took it in, before it waited for the
/// writer.
fn ingest(
    write: &Write<'_>,
    record: &ListenRecord,
    stamps: SendStamps,
    received_at_ms: i64,
    payload: &str,
    rule: PlayRule,
) -> Result<Ingested, Error> {
    let connection = write.connection();
    let played_on = Id::from(record.played_on_server_id);
    let server = server_row(connection, played_on)?.ok_or(Error::BadListen(
        "the server that played it is not in this library",
    ))?;
    let player = record.played_by();
    let endpoint = match player_endpoint(connection, player)? {
        Some((endpoint, driven_by, _)) if driven_by == played_on => endpoint,
        Some(_) => {
            return Err(Error::BadListen(
                "the player that played it is another server's",
            ));
        }
        // A library restored from a backup older than the endpoint takes the
        // listen all the same, and the player is named when it next plays.
        None if player != played_on => add_player_endpoint(write, server, player, OWN_PLAYER)?,
        None => {
            return Err(Error::BadListen(
                "the server that played it has no player endpoint here",
            ));
        }
    };
    let existing = HeldListen::query_optional(
        connection,
        "FROM history_observation WHERE endpoint_id = ?1 AND external_key = ?2",
        (endpoint, record.observation_id.as_bytes()),
    )?;
    if let Some(HeldListen {
        id: first,
        record: stored,
    }) = existing
    {
        if same_listen(&stored, payload, record) {
            return Ok(Ingested::Duplicate);
        }
        connection.execute(
            "INSERT INTO history_ingest_conflict
               (endpoint_id, external_key, existing_observation_id, payload_json,
                received_at_ms, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (
                endpoint,
                record.observation_id.as_bytes(),
                first,
                payload,
                received_at_ms,
                write.rev(),
            ),
        )?;
        return Ok(Ingested::Conflict);
    }
    if id_taken(connection, record.observation_id.as_bytes())? {
        return Err(Error::CommandMismatch {
            command: record.observation_id.into(),
        });
    }
    let one = |sql: &str, id: &Id| -> Result<Option<i64>, Error> {
        Ok(connection
            .query_row(sql, [id.as_bytes()], |row| row.get(0))
            .optional()?)
    };
    let source_item = one(
        "SELECT id FROM source_item WHERE public_uuid = ?1",
        &record.source_item_id.into(),
    )?
    .ok_or(Error::BadListen("its source item is not in this library"))?;
    let revision_is_its: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM source_item_revision
                        WHERE source_item_id = ?1 AND revision_number = ?2)",
        (source_item, record.source_revision_number),
        |row| row.get(0),
    )?;
    if !revision_is_its {
        return Err(Error::BadListen(
            "its revision is not one of its source item's",
        ));
    }
    let listener = one(
        "SELECT id FROM listener WHERE public_uuid = ?1",
        &record.listener_id.into(),
    )?
    .ok_or(Error::BadListen("its listener is not in this library"))?;
    if StartReason::parse(&record.start_reason).is_none()
        || EndReason::parse(&record.end_reason).is_none()
        || ContextKind::parse(&record.context_kind).is_none()
        || CopyKind::parse(&record.copy_kind).is_none()
    {
        return Err(Error::BadListen(
            "a reason, a context or a kind of copy it names is not one there is",
        ));
    }
    let measures = [
        record.start_position_ms,
        record.end_position_ms,
        record.max_position_ms,
        record.track_duration_ms,
        record.played_ms,
        record.seek_count,
        record.pause_count,
    ];
    if measures
        .into_iter()
        .chain(record.heard_ranges.iter().flatten().copied())
        .any(|n| n < 0)
    {
        return Err(Error::BadListen(
            "a position, a length or a count it gives is below zero",
        ));
    }
    // What the sender knew of its own wall clock: its zone, the offset,
    // and the local date and hour at the start. Kept as evidence; the
    // play's own date comes from the corrected instant.
    let local = record
        .zone_name
        .as_deref()
        .and_then(|zone| derive::local_time(record.started_at_ms, zone));
    connection.execute(
        "INSERT INTO history_observation
           (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
            captured_at_ms, received_at_ms, sent_at_ms, sent_mono_ms, sent_boot_uuid, clock_skew_ms,
            zone_name, zone_basis, utc_offset_minutes, local_date_ymd, local_hour, played_at_ms,
            continues_observation_uuid, ingested_at_revision, record_version, record, rev)
         VALUES (?1, ?2, ?3, 'capture', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                 ?17, ?18, ?19, ?20, ?21, ?19)",
        rusqlite::params![
            record.observation_id.as_bytes(),
            endpoint,
            record.observation_id.as_bytes(),
            source_item,
            listener,
            record.ended_at_ms,
            received_at_ms,
            stamps.sent_at_ms,
            stamps.sent_mono_ms,
            stamps.sent_boot.as_bytes(),
            stamps.sent_at_ms - received_at_ms,
            record.zone_name,
            if record.zone_name.is_some() {
                "captured"
            } else {
                "none"
            },
            local.map(|local| local.offset_minutes),
            local.map(|local| local.date),
            local.map(|local| local.hour),
            record.started_at_ms,
            record
                .continues_observation_id
                .as_ref()
                .map(ritornel_contract::ObservationId::as_bytes),
            write.rev(),
            record.record_version,
            payload,
        ],
    )?;
    let observation = connection.last_insert_rowid();
    rederive_new(write, &BTreeSet::from([observation]), rule)?;
    crate::delivery_store::reconcile_late_listens(write, &[observation], rule)?;
    Ok(Ingested::Stored(write.rev()))
}

/// What an import's record names, of a play that is not bound.
#[derive(Deserialize)]
struct Named {
    title: Option<String>,
    artist: Option<String>,
    album: Option<String>,
}

fn play_rows(
    connection: &Connection,
    filter: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<PlayRow>, Error> {
    Ok(play_rows_with_ids(connection, filter, params)?
        .into_iter()
        .map(|(_, play, _)| play)
        .collect())
}

/// The picture that the album of a play shows, for a statement that is put together.
const SHOWN_COVER: &str = shown_cover!("rel", "ad");

fn play_rows_with_ids(
    connection: &Connection,
    filter: &str,
    params: &[&dyn rusqlite::ToSql],
) -> Result<Vec<(i64, PlayRow, Option<i64>)>, Error> {
    // A play that is not bound shows the appearance its first listen
    // queued, and one another service reported shows what it named.
    let mut statement = connection.prepare_cached(&format!(
        "SELECT pe.id, pe.public_uuid, pe.event_at_ms, pe.local_date_ymd, pe.local_hour,
                pe.zone_name, pe.utc_offset_minutes, pe.clock_basis, ta.public_uuid, r.public_uuid,
                coalesce(shown.display_title, r.display_title), ac.display_text,
                rel.display_title, pe.played_ms, pe.track_duration_ms, pe.outcome, pe.counts,
                pe.excluded, po.kind, po.record,
                coalesce(pe.track_duration_ms, shown.display_duration_ms) AS session_duration_ms,
                pe.heard_album_id AS heard_album_id,
                cr.public_uuid AS canonical_recording_uuid,
                rel_img.public_uuid AS rel_img_uuid,
                rel_img.dominant_color AS rel_img_color
         FROM play_event pe
         LEFT JOIN history_observation po ON po.id = (
           SELECT peo.observation_id FROM play_event_observation peo
           WHERE peo.play_event_id = pe.id AND peo.role = 'primary')
         LEFT JOIN track ta ON ta.id = pe.track_id
         LEFT JOIN recording r ON r.id = pe.recording_id
         LEFT JOIN entity_successor sr ON sr.entity_id = pe.recording_id
         LEFT JOIN recording cr ON cr.id = coalesce(sr.successor_id, pe.recording_id)
         LEFT JOIN device_object held ON held.id = po.device_object_id
         LEFT JOIN track shown ON shown.id = coalesce(
           pe.track_id, CASE WHEN pe.recording_id IS NULL THEN held.track_id END)
         LEFT JOIN artist_credit ac
           ON ac.id = coalesce(shown.display_artist_credit_id, r.display_artist_credit_id)
         LEFT JOIN release rel ON rel.id = shown.release_id
         LEFT JOIN artwork_display ad
           ON ad.subject_kind = 'album_cover' AND ad.entity_id = rel.id
         LEFT JOIN image rel_img ON rel_img.id = {SHOWN_COVER}
         {filter}"
    ))?;
    let mut queued = connection.prepare_cached(concat!(
        "SELECT coalesce(cta.display_title, cr.display_title) AS title,
                ac.display_text AS artist, rel.display_title AS album,
                cta.display_duration_ms AS duration_ms,
                qimg.public_uuid AS img_uuid, qimg.dominant_color AS img_color
         FROM track ta
         LEFT JOIN entity_successor sta ON sta.entity_id = ta.id
         JOIN track cta ON cta.id = coalesce(sta.successor_id, ta.id)
         LEFT JOIN entity_successor sr ON sr.entity_id = cta.recording_id
         LEFT JOIN recording cr ON cr.id = coalesce(sr.successor_id, cta.recording_id)
         LEFT JOIN artist_credit ac
           ON ac.id = coalesce(cta.display_artist_credit_id, cr.display_artist_credit_id)
         LEFT JOIN release rel ON rel.id = cta.release_id
         LEFT JOIN artwork_display ad
           ON ad.subject_kind = 'album_cover' AND ad.entity_id = rel.id
         LEFT JOIN image qimg ON qimg.id = ",
        shown_cover!("rel", "ad"),
        " WHERE ta.public_uuid = ?1"
    ))?;
    struct PendingPlay {
        pe_id: i64,
        play: PlayRow,
        session_duration: Option<i64>,
        heard_album_id: Option<i64>,
        canonical_recording: Option<RecordingId>,
        unbound_title_key: Option<String>,
    }
    let mut queued_titles: HashMap<ritornel_contract::TrackId, Option<String>> = HashMap::new();
    let mut found: Vec<PendingPlay> = Vec::new();
    let mut rows = statement.query(params)?;
    while let Some(row) = rows.next()? {
        let id = |column: usize| -> rusqlite::Result<Option<Id>> {
            Ok(row.get::<_, Option<[u8; 16]>>(column)?.map(Id::from_bytes))
        };
        let mut image_id: Option<ImageId> = row
            .get::<_, Option<[u8; 16]>>("rel_img_uuid")?
            .map(|b| Id::from_bytes(b).into());
        let mut dominant_color = if image_id.is_some() {
            crate::history_heard::decode_dominant_color(row.get("rel_img_color")?)
        } else {
            None
        };
        let mut play = PlayRow {
            play_id: Id::from_bytes(row.get(1)?),
            at_ms: row.get(2)?,
            local_date: row.get(3)?,
            local_hour: row.get(4)?,
            zone_name: row.get(5)?,
            offset_minutes: row.get(6)?,
            clock_basis: row.get(7)?,
            appearance: id(8)?,
            recording: id(9)?,
            title: row.get(10)?,
            artist: row.get(11)?,
            album: row.get(12)?,
            song_subject: None,
            artist_subject: None,
            album_subject: None,
            image_id: None,
            dominant_color: None,
            played_ms: row.get(13)?,
            track_duration_ms: row.get(14)?,
            outcome: row.get(15)?,
            counts: row.get(16)?,
            excluded: row.get(17)?,
            listens: Vec::new(),
        };
        let mut session_duration: Option<i64> = row.get("session_duration_ms")?;
        let heard_album_id: Option<i64> = row.get("heard_album_id")?;
        let canonical_recording: Option<RecordingId> = row
            .get::<_, Option<[u8; 16]>>("canonical_recording_uuid")?
            .map(|b| Id::from_bytes(b).into());
        let kind = row
            .get_ref(18)?
            .as_str_or_null()
            .map_err(rusqlite::Error::from)?;
        let raw_record = row
            .get_ref(19)?
            .as_str_or_null()
            .map_err(rusqlite::Error::from)?;
        let (shown, unbound_title_key) = match kind {
            Some("scrobble_import" | "stream_import") => {
                let named: Named = record_of(row, 19)?;
                let utkey = if canonical_recording.is_none() {
                    named
                        .title
                        .as_deref()
                        .map(title_key)
                        .filter(|k| !k.is_empty())
                } else {
                    None
                };
                (
                    Some((named.title, named.artist, named.album, None, None, None)),
                    utkey,
                )
            }
            Some("capture") => {
                let utkey = if canonical_recording.is_none()
                    && let Some(raw) = raw_record
                {
                    crate::history_heard::obs_title(connection, "capture", raw, &mut queued_titles)?
                        .map(|t| title_key(&t))
                        .filter(|k| !k.is_empty())
                } else {
                    None
                };
                let shown = if play.recording.is_none() && play.title.is_none() {
                    let record: ListenRecord = record_of(row, 19)?;
                    queued
                        .query_row([record.track_id.as_bytes()], |row| {
                            let qimg: Option<ImageId> = row
                                .get::<_, Option<[u8; 16]>>("img_uuid")?
                                .map(|b| Id::from_bytes(b).into());
                            let qcolor = if qimg.is_some() {
                                crate::history_heard::decode_dominant_color(row.get("img_color")?)
                            } else {
                                None
                            };
                            Ok((
                                row.get("title")?,
                                row.get("artist")?,
                                row.get("album")?,
                                row.get("duration_ms")?,
                                qimg,
                                qcolor,
                            ))
                        })
                        .optional()?
                } else {
                    None
                };
                (shown, utkey)
            }
            Some(k) => {
                let utkey = if canonical_recording.is_none()
                    && let Some(raw) = raw_record
                {
                    crate::history_heard::obs_title(connection, k, raw, &mut queued_titles)?
                        .map(|t| title_key(&t))
                        .filter(|k| !k.is_empty())
                } else {
                    None
                };
                (None, utkey)
            }
            None => (None, None),
        };
        if let Some((title, artist, album, queued_dur, qimg, qcolor)) = shown {
            play.title = play.title.or(title);
            play.artist = play.artist.or(artist);
            play.album = play.album.or(album);
            session_duration = session_duration.or(queued_dur);
            if image_id.is_none() && qimg.is_some() {
                image_id = qimg;
                dominant_color = qcolor;
            }
        }
        play.image_id = image_id;
        play.dominant_color = dominant_color;
        found.push(PendingPlay {
            pe_id: row.get(0)?,
            play,
            session_duration,
            heard_album_id,
            canonical_recording,
            unbound_title_key,
        });
    }
    if found.is_empty() {
        return Ok(Vec::new());
    }

    let play_ids: Vec<i64> = found.iter().map(|p| p.pe_id).collect();
    let ids_json = serde_json::to_string(&play_ids)?;

    // Batch-fetch capture members for every play on the page.
    type OrderedListen = ((bool, Option<i64>, i64), ListenRow);
    let mut listens_by_play: HashMap<i64, Vec<OrderedListen>> = HashMap::new();
    let mut behind = connection.prepare_cached(PLAY_LISTEN_MEMBERS_BATCH)?;
    let mut lrows = behind.query([&ids_json])?;
    while let Some(row) = lrows.next()? {
        let pe_id: i64 = row.get("pe_id")?;
        let text: String = row.get("record")?;
        let record: ListenRecord = serde_json::from_str(&text)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, e.into()))?;
        let key: Vec<u8> = row.get("ext_key")?;
        let primary: bool = row.get("is_primary")?;
        let played_at_ms: Option<i64> = row.get("played_at_ms")?;
        let obs_id: i64 = row.get("obs_id")?;
        listens_by_play.entry(pe_id).or_default().push((
            (!primary, played_at_ms, obs_id),
            ListenRow {
                listen_id: <[u8; 16]>::try_from(key)
                    .map_or(record.observation_id.into(), Id::from_bytes),
                started_at_ms: record.started_at_ms,
                ended_at_ms: record.ended_at_ms,
                start_reason: record.start_reason,
                end_reason: record.end_reason,
                start_position_ms: record.start_position_ms,
                end_position_ms: record.end_position_ms,
                played_ms: record.played_ms,
                continues: record.continues_observation_id.map(Into::into),
                zone_name: row.get("zone_name")?,
            },
        ));
    }

    // Batch-fetch primary (lowest `pa.id`) artist per play.
    let mut primary_artists: HashMap<i64, (i64, Option<ArtistId>, String)> =
        HashMap::with_capacity(found.len());
    let mut pa_stmt = connection.prepare_cached(PLAY_PRIMARY_ARTISTS_BATCH)?;
    let mut pa_rows = pa_stmt.query([&ids_json])?;
    while let Some(row) = pa_rows.next()? {
        let pe_id: i64 = row.get("pe_id")?;
        let pa_id: i64 = row.get("pa_id")?;
        if primary_artists
            .get(&pe_id)
            .is_some_and(|(cur, _, _)| pa_id >= *cur)
        {
            continue;
        }
        let artist_id: Option<ArtistId> = row
            .get::<_, Option<[u8; 16]>>("artist_uuid")?
            .map(|b| Id::from_bytes(b).into());
        let akey = if let Some(name) = row.get::<_, Option<String>>("artist_name")? {
            artist_key(&name)
        } else {
            row.get::<_, Option<String>>("name_key")?
                .unwrap_or_default()
        };
        primary_artists.insert(pe_id, (pa_id, artist_id, akey));
    }

    // Batch-fetch heard album metadata (subjects and fallback cover art).
    let album_ids: BTreeSet<i64> = found.iter().filter_map(|p| p.heard_album_id).collect();
    let album_meta = crate::history_heard::resolve_heard_albums_meta(connection, &album_ids)?;

    let mut plays = Vec::with_capacity(found.len());
    for mut pending in found {
        if let Some(mut ordered) = listens_by_play.remove(&pending.pe_id) {
            if ordered.len() > 1 {
                ordered.sort_by_key(|(k, _)| *k);
            }
            pending.play.listens = ordered.into_iter().map(|(_, r)| r).collect();
        }
        let primary = primary_artists.get(&pending.pe_id);
        pending.play.artist_subject = primary.and_then(|(_, aid, akey)| {
            if let Some(id) = aid {
                Some(HistorySubject::artist_id(*id))
            } else {
                crate::history_heard::unbound_artist_subject(akey)
            }
        });
        pending.play.song_subject = if let Some(rec_id) = pending.canonical_recording {
            Some(HistorySubject::song_recording(rec_id))
        } else if let Some(tkey) = pending.unbound_title_key {
            let akey = primary.map(|(_, _, k)| k.as_str()).unwrap_or_default();
            crate::history_heard::unbound_song_subject(akey, &tkey)
        } else {
            None
        };
        if let Some(info) = pending.heard_album_id.and_then(|id| album_meta.get(&id)) {
            pending.play.album_subject = Some(info.subject());
            if pending.play.image_id.is_none() && info.image_id.is_some() {
                pending.play.image_id = info.image_id;
                pending.play.dominant_color = info.dominant_color;
            }
        }
        plays.push((pending.pe_id, pending.play, pending.session_duration));
    }
    Ok(plays)
}

/// Batched play-hydration query used by [`hydrate_plays`].
pub(crate) const HYDRATE_PLAYS_FILTER: &str = "WHERE pe.id IN (SELECT value FROM json_each(?1))";

/// Hydrates `play_event` rows by primary key in the exact order of `ids`,
/// returning each [`PlayRow`] alongside its effective track duration
/// (`coalesce(pe.track_duration_ms, shown.display_duration_ms)`) for session
/// grouping.
pub(crate) fn hydrate_plays(
    connection: &Connection,
    ids: &[i64],
) -> Result<Vec<(PlayRow, Option<i64>)>, Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let json = serde_json::to_string(ids)?;
    let rows = play_rows_with_ids(connection, HYDRATE_PLAYS_FILTER, &[&json])?;
    let mut by_id: HashMap<i64, (PlayRow, Option<i64>)> = HashMap::with_capacity(rows.len());
    for (pe_id, play, duration) in rows {
        by_id.insert(pe_id, (play, duration));
    }
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if let Some(entry) = by_id.remove(&id) {
            out.push(entry);
        }
    }
    Ok(out)
}

pub(crate) const RECENT_FIRST: &str =
    "WHERE pe.listener_id = (SELECT id FROM listener WHERE public_uuid = ?1)
     ORDER BY pe.event_at_ms DESC, pe.public_uuid DESC LIMIT ?2";

pub(crate) const RECENT_AFTER_DATED: &str =
    "WHERE pe.listener_id = (SELECT id FROM listener WHERE public_uuid = ?1)
       AND (pe.event_at_ms, pe.public_uuid) < (?2, ?3)
     ORDER BY pe.event_at_ms DESC, pe.public_uuid DESC LIMIT ?4";

pub(crate) const RECENT_UNDATED_FIRST: &str =
    "WHERE pe.listener_id = (SELECT id FROM listener WHERE public_uuid = ?1)
       AND pe.event_at_ms IS NULL
     ORDER BY pe.public_uuid DESC LIMIT ?2";

pub(crate) const RECENT_AFTER_UNDATED: &str =
    "WHERE pe.listener_id = (SELECT id FROM listener WHERE public_uuid = ?1)
       AND pe.event_at_ms IS NULL AND pe.public_uuid < ?2
     ORDER BY pe.public_uuid DESC LIMIT ?3";

impl crate::History<'_> {
    /// The one ingest path, for every observation that comes from outside
    /// the library: a listen from a player, or import records from a
    /// history source. Each is stored keyed on its endpoint and its source
    /// key, with its detail, and its play is derived, in one transaction;
    /// a batch of imports moves its cursor in the same transaction. What is
    /// sent again as it was writes nothing. See "Observations and derivation"
    /// in docs/internals/history.md.
    pub fn ingest(&self, observations: Observations<'_>) -> Result<IngestOutcome, Error> {
        self.ingest_with(observations, None, None)
    }

    /// As [`ingest`](Self::ingest), for `client`, checking `cancel` inside
    /// `BEGIN IMMEDIATE` before any mutation.
    pub fn ingest_with(
        &self,
        observations: Observations<'_>,
        client: Option<Client>,
        cancel: Option<crate::JobCancel>,
    ) -> Result<IngestOutcome, Error> {
        match observations {
            Observations::Listen { record, stamps } => Ok(IngestOutcome::Listen(
                self.ingest_listen_with(record, stamps, PlayRule::CURRENT, client, cancel, true)?,
            )),
            Observations::Imports {
                account,
                batch,
                full,
            } => Ok(IngestOutcome::Imports(self.ingest_import_batch(
                account,
                batch,
                full,
                PlayRule::CURRENT,
                client,
                cancel,
            )?)),
        }
    }

    /// Makes `player`, an external player that this library's server
    /// `server` drives, a place listens come from, called `name`, or gives
    /// the one it is that name. One already so called is left as it is, and
    /// no revision is taken. For when a player first plays: one that is only
    /// found on the network has no endpoint.
    pub fn ensure_external_player(&self, server: Id, player: Id, name: &str) -> Result<(), Error> {
        if player == server {
            return Err(Error::Invalid("a server's own player is not external"));
        }
        let called = |connection: &Connection| player_endpoint(connection, player);
        if let Some((_, driven_by, now)) = self.read(called)?
            && driven_by == server
            && now == name
        {
            return Ok(());
        }
        let name = name.to_owned();
        self.write(
            WriteRequest {
                method: ENDPOINT_METHOD,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
            .search_when_marked(),
            move |write| {
                let connection = write.connection();
                match player_endpoint(connection, player)? {
                    Some((endpoint, driven_by, _)) if driven_by == server => {
                        connection.execute(
                            "UPDATE history_endpoint SET name = ?2, rev = ?3 WHERE id = ?1",
                            (endpoint, &name, write.rev()),
                        )?;
                    }
                    Some(_) => {
                        return Err(Error::Invalid("that player is another server's"));
                    }
                    None => {
                        let row = server_row(connection, server)?
                            .ok_or(Error::NotFound("no such server in this library"))?;
                        add_player_endpoint(write, row, player, &name)?;
                    }
                }
                Ok(String::new())
            },
        )?;
        Ok(())
    }

    /// What the endpoint of `player` is called, if it has one.
    pub fn player_name(&self, player: Id) -> Result<Option<String>, Error> {
        self.read(|connection| Ok(player_endpoint(connection, player)?.map(|(_, _, name)| name)))
    }

    /// Takes in one listen through [`ingest`](Self::ingest): stores it as
    /// an observation keyed on the player's endpoint and the
    /// listen's ID, and derives its play, in one transaction. A listen sent
    /// again as it was writes nothing. `client` is who sent it: a satellite's
    /// session, or `None` for this server's own player. Who queued the track
    /// is the record's.
    pub fn ingest_listen(
        &self,
        record: &ListenRecord,
        stamps: SendStamps,
        client: Option<Client>,
    ) -> Result<Ingested, Error> {
        match self.ingest_with(Observations::Listen { record, stamps }, client, None)? {
            IngestOutcome::Listen(ingested) => Ok(ingested),
            IngestOutcome::Imports(_) => Err(Error::Corrupt("a listen ingested as imports")),
        }
    }

    /// Whether this library holds the listen `record` is of as another
    /// record, so that ingesting this one would be a conflict, or holds its
    /// ID as another endpoint's observation, so that ingesting it would be
    /// refused.
    pub fn holds_another_record(&self, record: &ListenRecord) -> Result<bool, Error> {
        let payload = serde_json::to_string(record)?;
        self.read_snapshot(|connection| match stored_payload(connection, record)? {
            Some(stored) => Ok(!same_listen(&stored, &payload, record)),
            None => id_taken(connection, record.observation_id.as_bytes()),
        })
    }

    fn ingest_listen_with(
        &self,
        record: &ListenRecord,
        stamps: SendStamps,
        rule: PlayRule,
        client: Option<Client>,
        cancel: Option<crate::JobCancel>,
        read_first: bool,
    ) -> Result<Ingested, Error> {
        // A record no hub takes is refused before it is compared with what
        // is held, whatever is held: never a duplicate, never a conflict.
        if !record.context_is_named() {
            return Err(Error::BadListen(
                "its context ID is not of the entity its context kind names",
            ));
        }
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        // Received now, as the send's stamps were taken: the age and the
        // skew are measured from here, and the wait for the writer is no
        // part of either.
        let received_at_ms = self.clock_now_ms();
        let payload = serde_json::to_string(record)?;
        // Sent again as it was: answered from a read, so that no library
        // revision is taken for nothing.
        if read_first
            && self
                .read(|connection| stored_payload(connection, record))?
                .is_some_and(|stored| same_listen(&stored, &payload, record))
        {
            return Ok(Ingested::Duplicate);
        }
        let record = record.clone();
        let written = self.write_guarded(
            WriteRequest {
                method: INGEST_METHOD,
                command: None,
                client,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
            .search_when_marked(),
            cancel,
            move |write| {
                let ingested = ingest(write, &record, stamps, received_at_ms, &payload, rule)?;
                Ok(match ingested {
                    Ingested::Stored(_) => "stored",
                    Ingested::Conflict => "conflict",
                    // Sent again since the read: rolled back, as it was.
                    Ingested::Duplicate => return Err(Error::Unchanged),
                }
                .to_owned())
            },
        );
        let written = match written {
            Err(Error::Unchanged) => return Ok(Ingested::Duplicate),
            written => written?,
        };
        Ok(match written.result_json.as_str() {
            "stored" => Ingested::Stored(written.revision),
            _ => Ingested::Conflict,
        })
    }

    /// Derives every play again from the observations, under the rule in
    /// force, in batches that change only the plays that differ, and returns
    /// what `receipt` makes of what it did. With `dry_run` nothing is kept,
    /// and the answer says what would change. See "Incremental updates and
    /// rebuilds" in docs/internals/history.md.
    pub fn rebuild_history(
        &self,
        request: WriteRequest,
        dry_run: bool,
        receipt: impl Fn(Rebuilt) -> String + Send + Sync + 'static,
    ) -> Result<String, Error> {
        self.rebuild_history_with_progress(request, dry_run, |_, _| {}, receipt)
    }

    /// As [`rebuild_history`](Self::rebuild_history), forwarding `(done, total)`
    /// play counts after each committed batch when `dry_run` is false.
    pub fn rebuild_history_with_progress(
        &self,
        request: WriteRequest,
        dry_run: bool,
        on_progress: impl FnMut(u64, u64),
        receipt: impl Fn(Rebuilt) -> String + Send + Sync + 'static,
    ) -> Result<String, Error> {
        self.rebuild_history_with_rule(request, dry_run, PlayRule::CURRENT, on_progress, receipt)
    }

    fn rebuild_history_with_rule(
        &self,
        request: WriteRequest,
        dry_run: bool,
        rule: PlayRule,
        on_progress: impl FnMut(u64, u64),
        receipt: impl Fn(Rebuilt) -> String + Send + Sync + 'static,
    ) -> Result<String, Error> {
        let rebuild = move |write: &Write<'_>| -> Result<(Vec<String>, Vec<String>), Error> {
            let connection = write.connection();
            let before = derived(connection)?;
            derive_every_play_by(write, rule)?;
            Ok((before, derived(connection)?))
        };
        if dry_run {
            // The rows a rebuild would write are worked out by writing them
            // in a transaction that is then rolled back, so that a dry run
            // and a rebuild can never disagree.
            let request = WriteRequest {
                command: None,
                ..request
            };
            let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
            let outcome = self.write(scoped, move |write| {
                // Never compared with plays a rebuild has half derived.
                HistorySnapshotToken::take(write.connection())?;
                let (before, after) = rebuild(write)?;
                Err(Error::RolledBack(before, after))
            });
            return match outcome {
                Err(Error::RolledBack(before, after)) => Ok(receipt(Rebuilt {
                    before: before.len() as i64,
                    after: after.len() as i64,
                    changed: count_changed(&before, &after),
                    revision: None,
                })),
                Err(error) => Err(error),
                Ok(_) => Err(Error::Corrupt("a dry run that was kept")),
            };
        }
        self.project_history_with_progress(request, rule, receipt, |_, _, _| Ok(()), on_progress)
    }

    /// The zones `listener` was in, by date, as the library has them, with
    /// their revision.
    pub fn zone_periods_of(&self, listener: Id) -> Result<ListenerZones, Error> {
        self.read(move |connection| {
            let row: (i64, String) = connection.query_row(
                "SELECT zones_rev, zone_periods_json FROM listener WHERE public_uuid = ?1",
                [listener.as_bytes()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut periods: Vec<ZonePeriodRow> = parse_zone_periods(&row.1)?
                .into_iter()
                .map(|p| ZonePeriodRow {
                    zone_name: p.zone_name,
                    from_ms: p.from_ms,
                    to_ms: p.to_ms,
                })
                .collect();
            periods.sort_by(|a, b| {
                a.from_ms
                    .is_some()
                    .cmp(&b.from_ms.is_some())
                    .then(a.from_ms.cmp(&b.from_ms))
            });
            Ok(ListenerZones {
                revision: row.0,
                periods,
            })
        })
    }

    /// Makes `periods` the zones `listener` was in, in place of what was
    /// there, and dates the plays that this moves again, in one transaction.
    /// `receipt` makes the result from how many plays changed. See "Local
    /// dates and zone periods" in docs/internals/history.md.
    ///
    /// Periods may overlap: where several hold, the one that began last
    /// does. A period that ends before it begins, or as it begins, is
    /// refused, and so are two that begin and end at the same times, since
    /// neither would be the more particular. A refused set writes nothing.
    ///
    /// `expected` is the revision of the periods the set was decided on:
    /// when they have moved past it, the set is refused as
    /// [`Error::StaleZones`]. A command carried out before is answered from
    /// its receipt, whatever they have moved to since.
    pub fn set_zone_periods(
        &self,
        request: WriteRequest,
        listener: Id,
        expected: Option<i64>,
        periods: Vec<ZonePeriodRow>,
        receipt: impl FnOnce(i64) -> String + Send + 'static,
    ) -> Result<String, Error> {
        for period in &periods {
            if !derive::known_zone(&period.zone_name) {
                return Err(Error::Invalid("a zone the zone database does not know"));
            }
            if let (Some(from), Some(to)) = (period.from_ms, period.to_ms)
                && from >= to
            {
                return Err(Error::Invalid("a period that ends before it begins"));
            }
        }
        let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
        let written = self.write(scoped, move |write| {
            // Refused here, after the receipt is looked for: a command an
            // older build took, sent again, is answered as it was then.
            let mut spans: Vec<_> = periods
                .iter()
                .map(|period| (period.from_ms, period.to_ms))
                .collect();
            spans.sort_unstable();
            if spans.windows(2).any(|pair| pair.first() == pair.last()) {
                return Err(Error::Invalid(
                    "two periods that begin and end on the same days",
                ));
            }
            let connection = write.connection();
            let (listener, current): (i64, i64) = connection
                .query_row(
                    "SELECT id, zones_rev FROM listener WHERE public_uuid = ?1",
                    [listener.as_bytes()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
                .ok_or(Error::NotFound("no such listener"))?;
            if expected.is_some_and(|expected| expected != current) {
                return Err(Error::StaleZones { current });
            }
            let mut stored: Vec<StoredZonePeriod> = periods
                .iter()
                .map(|p| StoredZonePeriod {
                    zone_name: p.zone_name.clone(),
                    from_ms: p.from_ms,
                    to_ms: p.to_ms,
                })
                .collect();
            stored.sort_by(|a, b| {
                a.from_ms
                    .is_some()
                    .cmp(&b.from_ms.is_some())
                    .then(a.from_ms.cmp(&b.from_ms))
                    .then(a.zone_name.cmp(&b.zone_name))
            });
            let was = zone_periods(connection)?;
            let json = serde_json::to_string(&stored)?;
            connection.execute(
                "UPDATE listener
                 SET zone_periods_json = ?1, zones_rev = ?2, rev = ?2
                 WHERE id = ?3",
                (json, write.rev(), listener),
            )?;
            let now = zone_periods(connection)?;
            Ok(receipt(rezone(write, listener, &was, &now)?))
        })?;
        Ok(written.result_json)
    }

    /// Whether any play was derived under another rule or grouper, or a
    /// rebuild was cut off before it finished.
    ///
    /// Only the first and last plays by row are looked at. A play's versions
    /// are never updated, and a play derived again takes a row above every
    /// other, so whatever a build derived under its own rule beside another's
    /// plays lies above them. The server marks the rebuild before it derives
    /// any play under a new rule, so plays are mixed further in only while
    /// the mark is set.
    ///
    /// Should that ever not hold, [`any_play_needs_rebuild`](Self::any_play_needs_rebuild)
    /// finds it after the next scan.
    pub fn history_needs_rebuild(&self) -> Result<bool, Error> {
        self.plays_need_rebuild(
            "AND id IN ((SELECT min(id) FROM play_event), (SELECT max(id) FROM play_event)))
             OR (SELECT history_rebuild_pending FROM library_meta WHERE id = 1)",
        )
    }

    /// As [`history_needs_rebuild`](Self::history_needs_rebuild), looking at
    /// every play: too slow for a start. It is false where a rebuild is
    /// marked: that one runs now, or failed and is left to the next start.
    pub fn any_play_needs_rebuild(&self) -> Result<bool, Error> {
        self.plays_need_rebuild(
            ") AND NOT (SELECT history_rebuild_pending FROM library_meta WHERE id = 1)",
        )
    }

    fn plays_need_rebuild(&self, rest: &str) -> Result<bool, Error> {
        self.read(|connection| {
            Ok(connection.query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM play_event
                                    WHERE (play_rule_version <> ?1 OR grouper_version <> ?2) {rest}"
                ),
                [PlayRule::CURRENT.version, derive::GROUPER_VERSION],
                |row| row.get(0),
            )?)
        })
    }

    /// The newest plays of `listener`, newest first, at most `limit`, and
    /// when `after` is given only those after it. Plays are in the order of
    /// their instant and then of their ID, plays with no date last, so a
    /// page can end between two plays of the same instant and the next
    /// begins with the other.
    pub fn recent_plays(
        &self,
        listener: Id,
        limit: u32,
        after: Option<PlayCursor>,
    ) -> Result<Vec<PlayRow>, Error> {
        let listener_bytes = listener.as_bytes();
        self.read_snapshot(|connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            match after {
                None => play_rows(
                    connection,
                    RECENT_FIRST,
                    &[&listener_bytes.as_slice(), &limit],
                ),
                Some(PlayCursor {
                    at_ms: None,
                    play_id,
                }) => play_rows(
                    connection,
                    RECENT_AFTER_UNDATED,
                    &[
                        &listener_bytes.as_slice(),
                        &play_id.as_bytes().as_slice(),
                        &limit,
                    ],
                ),
                Some(PlayCursor {
                    at_ms: Some(at),
                    play_id,
                }) => {
                    let mut rows = play_rows(
                        connection,
                        RECENT_AFTER_DATED,
                        &[
                            &listener_bytes.as_slice(),
                            &at,
                            &play_id.as_bytes().as_slice(),
                            &limit,
                        ],
                    )?;
                    let remaining =
                        limit.saturating_sub(u32::try_from(rows.len()).unwrap_or(limit));
                    if remaining > 0 {
                        rows.extend(play_rows(
                            connection,
                            RECENT_UNDATED_FIRST,
                            &[&listener_bytes.as_slice(), &remaining],
                        )?);
                    }
                    Ok(rows)
                }
            }
        })
    }

    /// The plays of `listener` that count, are not excluded, have an eligible
    /// instant at or before `now_ms`, and fell on `month_day` (MMDD) of any
    /// year, newest first.
    pub fn plays_on_this_day(
        &self,
        listener: Id,
        month_day: i64,
        now_ms: i64,
    ) -> Result<Vec<PlayRow>, Error> {
        self.read_snapshot(|connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            play_rows(
                connection,
                "WHERE pe.listener_id = (SELECT id FROM listener WHERE public_uuid = ?1)
                   AND pe.month_day = ?2 AND pe.counts = 1 AND pe.excluded = 0
                   AND pe.local_date_ymd IS NOT NULL
                   AND pe.event_at_ms IS NOT NULL AND pe.event_at_ms <= ?3
                 ORDER BY pe.local_date_ymd DESC, pe.event_at_ms DESC, pe.public_uuid DESC",
                &[&listener.as_bytes().as_slice(), &month_day, &now_ms],
            )
        })
    }

    /// The library's listener the player plays for: its first.
    pub fn default_listener(&self) -> Result<Option<Id>, Error> {
        self.first_listener()
    }

    /// Records a `set_recording` correction on the manual endpoint, moving
    /// the targeted observations to `recording` (and optional `appearance`),
    /// or leaving them unbound when `recording` is `None`, above their source
    /// item's assignment. Re-derives the affected plays in the same
    /// transaction and returns the write receipt and the correction's key.
    ///
    /// `recording` and `appearance` are stored as named (never rewritten to
    /// their canonical rows), and reads follow redirects at derivation time.
    pub fn set_observation_recording(
        &self,
        request: WriteRequest,
        targets: CorrectionTargets,
        recording: Option<Id>,
        appearance: Option<Id>,
        note: Option<String>,
    ) -> Result<(crate::Written, Id), Error> {
        if recording.is_none() && appearance.is_some() {
            return Err(Error::Invalid("an appearance requires a recording"));
        }
        match &targets {
            CorrectionTargets::Observations(list) if list.is_empty() => {
                return Err(Error::Invalid(
                    "a correction must target at least one observation",
                ));
            }
            CorrectionTargets::Window { from_ms, to_ms, .. } => {
                for bound in [from_ms, to_ms].into_iter().flatten() {
                    if jiff::Timestamp::from_millisecond(*bound).is_err() {
                        return Err(Error::Invalid("a window bound is out of timestamp range"));
                    }
                }
                if let (Some(from), Some(to)) = (from_ms, to_ms)
                    && from >= to
                {
                    return Err(Error::Invalid("a window that ends before it begins"));
                }
            }
            _ => {}
        }
        let session = request.client.map(|client| client.session);
        let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
        let written = self.write(scoped, move |write| {
            let connection = write.connection();
            let manual: i64 = connection
                .query_row(
                    "SELECT id FROM history_endpoint WHERE kind = 'manual'",
                    [],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Error::Corrupt("a library with no manual endpoint"))?;
            let listener: i64 = connection
                .query_row("SELECT min(id) FROM listener", [], |row| {
                    row.get::<_, Option<i64>>(0)
                })?
                .ok_or(Error::Invalid("the library has no listener"))?;

            let named_recording: Option<(i64, i64)> = match recording {
                Some(id) => Some(
                    connection
                        .query_row(
                            "SELECT r.id, coalesce(s.successor_id, r.id) FROM recording r
                             LEFT JOIN entity_successor s ON s.entity_id = r.id
                             WHERE r.public_uuid = ?1",
                            [id.as_bytes()],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?
                        .ok_or(Error::NotFound("no such recording"))?,
                ),
                None => None,
            };
            let (recording_row, appearance_row): (Option<i64>, Option<i64>) =
                match (named_recording, appearance) {
                    (Some((_, rec_canonical)), Some(app_id)) => {
                        let found: Option<(i64, i64, i64)> = connection
                            .query_row(
                                "SELECT ta.id, ta.recording_id,
                                        coalesce(s.successor_id, ta.recording_id)
                                 FROM track ta
                                 LEFT JOIN entity_successor s ON s.entity_id = ta.recording_id
                                 WHERE ta.public_uuid = ?1",
                                [app_id.as_bytes()],
                                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                            )
                            .optional()?;
                        let Some((app_row, app_rec, app_rec_canonical)) = found else {
                            return Err(Error::NotFound("no such track appearance"));
                        };
                        if app_rec_canonical != rec_canonical {
                            return Err(Error::Invalid(
                                "that track appearance does not belong to that recording",
                            ));
                        }
                        // Like an assignment, an appearance keeps its own
                        // recording_id (satisfying the composite FK), and reads
                        // follow `entity_successor`.
                        (Some(app_rec), Some(app_row))
                    }
                    (Some((rec_row, _)), None) => (Some(rec_row), None),
                    (None, _) => (None, None),
                };

            let (target_rows, window_row): (Vec<i64>, Option<Window>) = match targets {
                CorrectionTargets::Observations(list) => {
                    let mut rows = Vec::with_capacity(list.len());
                    let mut seen = BTreeSet::new();
                    let mut find = connection.prepare_cached(
                        "SELECT o.id, o.kind FROM history_observation o
                         JOIN history_endpoint e ON e.id = o.endpoint_id
                         WHERE e.public_uuid = ?1 AND o.external_key = ?2",
                    )?;
                    for (endpoint_id, source_key) in list {
                        let found: Option<(i64, String)> = find
                            .query_row((endpoint_id.as_bytes(), source_key.as_slice()), |row| {
                                Ok((row.get(0)?, row.get(1)?))
                            })
                            .optional()?;
                        let Some((obs_id, kind)) = found else {
                            return Err(Error::NotFound("no such observation"));
                        };
                        if kind == "adjustment" {
                            return Err(Error::Invalid(
                                "a recording correction cannot target another correction",
                            ));
                        }
                        if seen.insert(obs_id) {
                            rows.push(obs_id);
                        }
                    }
                    (rows, None)
                }
                CorrectionTargets::Window {
                    endpoint,
                    from_ms,
                    to_ms,
                    source_item,
                } => {
                    let endpoint_row: i64 = connection
                        .query_row(
                            "SELECT id FROM history_endpoint WHERE public_uuid = ?1",
                            [endpoint.as_bytes()],
                            |row| row.get(0),
                        )
                        .optional()?
                        .ok_or(Error::NotFound("no such history endpoint"))?;
                    let source_item_row: Option<i64> = match source_item {
                        Some(item_id) => Some(
                            connection
                                .query_row(
                                    "SELECT id FROM source_item WHERE public_uuid = ?1",
                                    [item_id.as_bytes()],
                                    |row| row.get(0),
                                )
                                .optional()?
                                .ok_or(Error::NotFound("no such source item"))?,
                        ),
                        None => None,
                    };
                    (
                        Vec::new(),
                        Some(Window {
                            endpoint: EndpointKey::from_raw(endpoint_row),
                            from_ms,
                            to_ms,
                            source_item: source_item_row.map(SourceItemKey::from_raw),
                        }),
                    )
                }
            };

            let correction_key = write.new_id()?;
            let payload = AdjustmentRecord::SetRecording {
                recording_id: recording.map(Into::into),
                track_id: appearance.map(Into::into),
                note: note.clone(),
            };
            let adjustment = Adjustment {
                verb: "set_recording",
                note: note.as_deref(),
                session,
                window: window_row,
                recording: recording_row,
                appearance: appearance_row,
            };
            let keyed = (manual, correction_key, listener);
            insert_correction(write, keyed, &payload, &adjustment, &target_rows)?;
            let mut affected: BTreeSet<i64> = target_rows.iter().copied().collect();
            if let Some(window) = window_row {
                affected.extend(window_observations(connection, window)?);
            }
            rederive(write, &affected, PlayRule::CURRENT)?;
            Ok(serde_json::to_string(&correction_key.to_string())?)
        })?;
        let key: String = serde_json::from_str(&written.result_json)?;
        let key = key
            .parse()
            .map_err(|_| Error::Corrupt("a correction's ID"))?;
        Ok((written, key))
    }

    /// Records a `revoke` correction targeting an existing correction on the
    /// manual endpoint, and re-derives every play it touched.
    pub fn revoke_correction(
        &self,
        request: WriteRequest,
        correction: Id,
        note: Option<String>,
    ) -> Result<(crate::Written, Id), Error> {
        let session = request.client.map(|client| client.session);
        let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::STATS);
        let written = self.write(scoped, move |write| {
            let connection = write.connection();
            let target: i64 = connection
                .query_row(
                    "SELECT o.id FROM history_observation o
                     JOIN history_endpoint e ON e.id = o.endpoint_id
                     WHERE e.kind = 'manual' AND o.external_key = ?1 AND o.kind = 'adjustment'",
                    [correction.as_bytes()],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Error::NotFound("no such correction"))?;
            let key = revoke_by(write, target, note.as_deref(), session, PlayRule::CURRENT)?;
            Ok(serde_json::to_string(&key.to_string())?)
        })?;
        let key: String = serde_json::from_str(&written.result_json)?;
        let key = key
            .parse()
            .map_err(|_| Error::Corrupt("a correction's ID"))?;
        Ok((written, key))
    }
}

/// How many plays are new, gone or different between two sets of derived
/// rows. Each row begins with its play's ID.
pub(crate) fn count_changed(before: &[String], after: &[String]) -> i64 {
    let by_id = |rows: &[String]| -> BTreeMap<String, String> {
        rows.iter()
            .map(|row| {
                let id = row.split('|').next().unwrap_or_default().to_owned();
                (id, row.clone())
            })
            .collect()
    };
    let (before, after) = (by_id(before), by_id(after));
    let ids: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    ids.into_iter()
        .filter(|id| before.get(*id) != after.get(*id))
        .count() as i64
}

/// The derived tables as a rebuild compares them.
#[cfg(feature = "test-helpers")]
pub fn derived_history(history: &crate::History<'_>) -> Result<Vec<String>, Error> {
    history.read(derived)
}

/// As [`History::ingest_listen`](crate::History::ingest_listen), judged by `rule`.
#[cfg(feature = "test-helpers")]
pub fn ingest_listen_by(
    history: &crate::History<'_>,
    record: &ListenRecord,
    stamps: SendStamps,
    rule: PlayRule,
) -> Result<Ingested, Error> {
    history.ingest_listen_with(record, stamps, rule, None, None, true)
}

/// As [`ingest_listen_by`], for a listen sent again that raced past the read
/// answering it.
#[cfg(feature = "test-helpers")]
pub fn ingest_listen_unread(
    history: &crate::History<'_>,
    record: &ListenRecord,
    stamps: SendStamps,
    rule: PlayRule,
) -> Result<Ingested, Error> {
    history.ingest_listen_with(record, stamps, rule, None, None, false)
}

/// As [`History::rebuild_history`](crate::History::rebuild_history), under `rule`.
#[cfg(feature = "test-helpers")]
pub fn rebuild_history_by(
    history: &crate::History<'_>,
    request: WriteRequest,
    dry_run: bool,
    rule: PlayRule,
    receipt: impl Fn(Rebuilt) -> String + Send + Sync + 'static,
) -> Result<String, Error> {
    history.rebuild_history_with_rule(request, dry_run, rule, |_, _| {}, receipt)
}

/// As [`rebuild_history_by`], kept, running `between` after each attempt's
/// snapshot.
#[cfg(feature = "test-helpers")]
pub fn rebuild_history_between(
    history: &crate::History<'_>,
    request: WriteRequest,
    rule: PlayRule,
    receipt: impl Fn(Rebuilt) -> String + Send + Sync + 'static,
    between: impl Fn(&crate::History<'_>, usize) -> Result<(), Error>,
) -> Result<String, Error> {
    use crate::history_projector::Phase;
    history.project_history(
        request,
        rule,
        receipt,
        move |history, attempt, phase| match phase {
            Phase::AfterSnapshot => between(history, attempt),
            Phase::AfterBatches => Ok(()),
        },
    )
}
