//! Spotify's streams in the library: what applying a run of them would do,
//! read without writing; applying it, which stores the streams that are
//! new and records the run; and undoing it. See "Spotify streams" in
//! docs/internals/history.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_contract::{HardwareKind, ImportReport, Platform, PlayedVia, SpotifyStream};
use ritornel_domain::history::{Correction, StreamImport};
use ritornel_domain::stream_report::{DryRunInput, OtherListener, dry_run, keyed};
use ritornel_domain::streams::{Scrobble, Stream, kept, repeat_order};
use ritornel_domain::{ListenerKey, ObservationKey};
use ritornel_store::history_record::{RECORD_VERSION, ScrobbleRecord};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::history_store::{echo_candidates, zone_periods};
use crate::import_store::{Scope, bind_in};
use crate::library_store::Write;
use crate::{Error, Id, WriteRequest};

/// What a dry run reads from the library, as of one commit.
struct Read {
    scrobbles: Vec<Scrobble>,
    excluded: u64,
    echoes: u64,
    plays_by_year: BTreeMap<i32, (u64, u64)>,
    listener: ListenerKey,
    zone_periods: Vec<ritornel_domain::history::TimeZonePeriod>,
    stored: HashMap<Vec<u8>, SpotifyStream>,
    observations: HashMap<Vec<u8>, ObservationKey>,
    owners: HashMap<Vec<u8>, ListenerKey>,
    corrections: Vec<Correction>,
    in_force: Vec<Stream>,
    others: Vec<OtherListener>,
    set_aside: HashSet<Vec<u8>>,
}

/// The streams stored already, each by its key.
#[derive(Default)]
struct Stored {
    /// As it was stored.
    records: HashMap<Vec<u8>, SpotifyStream>,
    /// Its observation.
    observations: HashMap<Vec<u8>, ObservationKey>,
    /// Whose it is.
    owners: HashMap<Vec<u8>, ListenerKey>,
}

fn stored_streams(connection: &Connection) -> Result<Stored, Error> {
    let mut statement = connection.prepare(&format!(
        "SELECT o.id, o.listener_id, {STORED_STREAM}
         FROM history_observation o WHERE o.kind = 'stream_import'"
    ))?;
    let mut rows = statement.query([])?;
    let mut stored = Stored::default();
    while let Some(row) = rows.next()? {
        let key: Vec<u8> = row.get(2)?;
        stored
            .observations
            .insert(key.clone(), ObservationKey::from_raw(row.get(0)?));
        stored
            .owners
            .insert(key.clone(), ListenerKey::from_raw(row.get(1)?));
        stored.records.insert(key, stored_stream(row, 3)?);
    }
    Ok(stored)
}

/// A stored stream's source key and record: what [`stored_stream`] reads,
/// from the observation `o`.
pub(crate) const STORED_STREAM: &str = "o.external_key, o.record";

/// Immutable observations can carry fields written by a newer server. Decode the
/// fields this version knows directly into the contract type.
#[derive(Deserialize)]
#[serde(remote = "SpotifyStream", rename_all = "camelCase")]
struct StoredStreamFields {
    ended_at_ms: i64,
    played_ms: i64,
    track_uri: String,
    title: String,
    artist: String,
    album: Option<String>,
    reason_start: Option<String>,
    reason_end: Option<String>,
    shuffle: Option<bool>,
    skipped: Option<bool>,
    offline: Option<bool>,
    offline_timestamp: Option<i64>,
    incognito: Option<bool>,
    #[serde(default, deserialize_with = "stored_word")]
    platform: Option<Platform>,
    #[serde(default, deserialize_with = "stored_word")]
    hardware_kind: Option<HardwareKind>,
    #[serde(default, deserialize_with = "stored_word")]
    via: Option<PlayedVia>,
}

/// A word of what a stream played on, which a newer server may have kept
/// though this one does not know it: read as `other`, never refused.
fn stored_word<'de, D, W>(deserializer: D) -> Result<Option<W>, D::Error>
where
    D: serde::Deserializer<'de>,
    W: for<'a> From<&'a str>,
{
    Ok(Option::<String>::deserialize(deserializer)?.map(|word| W::from(&word)))
}

#[derive(Deserialize)]
pub(crate) struct StoredStream(#[serde(with = "StoredStreamFields")] pub(crate) SpotifyStream);

/// A stored stream's record, at column `at`: as it was kept, with nothing of
/// what it was played on, and the track as it spelled it.
pub(crate) fn stored_stream(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<SpotifyStream> {
    crate::history_store::record_of(row, at).map(|StoredStream(record)| record)
}

/// How many streams are in force. A run applied only adds to them and one
/// undone only takes from them, so the same count is the same streams.
fn in_force(connection: &Connection) -> Result<i64, Error> {
    Ok(connection.query_row(
        &format!(
            "SELECT count(*) FROM ({})",
            crate::history_streams::IN_FORCE
        ),
        [],
        |row| row.get(0),
    )?)
}

/// Every scrobble of a listener's accounts, sorted into those a stream may
/// take, those set aside and those that are this library's own listens
/// come back.
/// An import is an echo when it matches a delivery of a listen, as
/// derivation finds it, so that a second copy of an echo, which stands as a
/// play of its own, is an echo too; and it is set aside when it is one of
/// `set_aside`, those a correction that stands excludes.
fn offered(
    connection: &Connection,
    set_aside: &BTreeSet<ObservationKey>,
    listener: ListenerKey,
) -> Result<(Vec<Scrobble>, u64, u64), Error> {
    let mut statement = connection.prepare(
        "SELECT o.id, o.external_key, o.record, o.endpoint_id
           FROM service_account a
           JOIN history_observation o
             ON o.kind = 'scrobble_import' AND o.endpoint_id = a.endpoint_id
          WHERE o.listener_id = ?1",
    )?;
    let mut rows = statement.query([listener.raw()])?;
    let (mut offered, mut excluded, mut echoes) = (Vec::new(), 0, 0);
    while let Some(row) = rows.next()? {
        let observation = ObservationKey::from_raw(row.get(0)?);
        let record: ScrobbleRecord = crate::history_store::record_of(row, 2)?;
        let (at_ms, artist, title) = (record.played_at_ms, record.artist, record.title);
        if !echo_candidates(connection, row.get(3)?, at_ms, &artist, &title)?.is_empty() {
            echoes += 1;
            continue;
        }
        if set_aside.contains(&observation) {
            excluded += 1;
            continue;
        }
        // Keyed as derivation keys it, so that a tie goes the same way.
        offered.push(Scrobble {
            observation,
            key: row.get(1)?,
            at_ms,
            artist,
            title,
        });
    }
    Ok((offered, excluded, echoes))
}

/// The plays now, and of those the ones that count, by the year of their
/// start in UTC. A play set aside is not one.
fn plays_by_year(connection: &Connection) -> Result<BTreeMap<i32, (u64, u64)>, Error> {
    let mut statement = connection.prepare(
        "SELECT CAST(strftime('%Y', event_at_ms / 1000, 'unixepoch') AS INTEGER),
                count(*), sum(counts)
           FROM play_event
          WHERE excluded = 0 AND event_at_ms IS NOT NULL
          GROUP BY 1",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, Option<i32>>(0)?.unwrap_or(0),
            (row.get::<_, i64>(1)?, row.get::<_, Option<i64>>(2)?),
        ))
    })?;
    let mut by_year = BTreeMap::new();
    for row in rows {
        let (year, (plays, counted)) = row?;
        let unsigned = |n: i64| u64::try_from(n).unwrap_or(0);
        by_year.insert(year, (unsigned(plays), unsigned(counted.unwrap_or(0))));
    }
    Ok(by_year)
}

impl crate::History<'_> {
    /// What applying these streams would do: which scrobble each joins, how
    /// many count, and what changes by year. It reads the library as of one
    /// commit and writes nothing.
    pub fn stream_dry_run(&self, records: Vec<SpotifyStream>) -> Result<ImportReport, Error> {
        let made_at = self.clock().now_ms();
        let read = self.read_snapshot(read)?;
        let streams = keyed(records, &read.stored);
        Ok(report(&read, &streams, made_at))
    }
}

/// What a dry run reads, as `connection` sees the library.
fn read(connection: &Connection) -> Result<Read, Error> {
    // The run's streams are the first listener's, as applying
    // stores them, and they are matched with that listener's own.
    let listener = ListenerKey::from_raw(connection.query_row(
        "SELECT coalesce((SELECT id FROM listener ORDER BY id LIMIT 1), 0)",
        [],
        |row| row.get(0),
    )?);
    let corrections = crate::history_store::corrections(connection)?;
    // Set aside as derivation has it: by the corrections that stand, and
    // never by what a play of a record shows, which another record can
    // decide.
    let set_aside_ids = ritornel_domain::history::excluded(&corrections);
    let (scrobbles, excluded, echoes) = offered(connection, &set_aside_ids, listener)?;
    let Stored {
        records: stored,
        observations,
        owners,
    } = stored_streams(connection)?;
    let set_aside = observations
        .iter()
        .filter(|(_, observation)| set_aside_ids.contains(observation))
        .map(|(key, _)| key.clone())
        .collect();
    let (in_force, theirs): (Vec<_>, Vec<_>) = crate::history_streams::streams(connection, None)?
        .into_iter()
        .partition(|stream| stream.listener == listener);
    // Every other listener with a stream stored, in force or not.
    let mut by_listener: BTreeMap<ListenerKey, Vec<StreamImport>> = owners
        .values()
        .filter(|owner| **owner != listener)
        .map(|owner| (*owner, Vec::new()))
        .collect();
    for stream in theirs {
        by_listener.entry(stream.listener).or_default().push(stream);
    }
    let as_streams = |streams: Vec<StreamImport>| -> Vec<Stream> {
        streams
            .into_iter()
            .map(|stream| Stream {
                key: stream.key,
                record: stream.record,
            })
            .collect()
    };
    // Every other listener's, matched with their own scrobbles.
    let others = by_listener
        .into_iter()
        .map(|(other, streams)| {
            Ok(OtherListener {
                listener: other,
                streams: as_streams(streams),
                scrobbles: offered(connection, &set_aside_ids, other)?.0,
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(Read {
        scrobbles,
        excluded,
        echoes,
        plays_by_year: plays_by_year(connection)?,
        listener,
        zone_periods: zone_periods(connection)?,
        stored,
        observations,
        owners,
        corrections,
        in_force: as_streams(in_force),
        others,
        set_aside,
    })
}

/// The dry run's report of these streams, keyed against what was read.
fn report(read: &Read, streams: &[Stream], made_at: i64) -> ImportReport {
    dry_run(&DryRunInput {
        streams,
        in_force: &read.in_force,
        others: &read.others,
        scrobbles: &read.scrobbles,
        excluded: read.excluded,
        echoes: read.echoes,
        plays_by_year: &read.plays_by_year,
        listener: read.listener,
        zone_periods: &read.zone_periods,
        corrections: &read.corrections,
        observations: &read.observations,
        stored: &read.stored,
        owners: &read.owners,
        set_aside: &read.set_aside,
        made_at,
    })
}

/// The name of the library's Spotify endpoint and source instance. Neither
/// holds an account's name.
const SPOTIFY: &str = "Spotify";

/// The item kind of what a stream was of: a track, by its URI.
const TRACK: &str = "spotify_track";

/// What a write that applies a run is called.
pub const APPLY_METHOD: &str = "imports.apply";

/// What a write that undoes a run is called.
pub const UNDO_METHOD: &str = "imports.undo";

/// A run of streams as the library holds it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredRun {
    /// The run, as it was staged.
    pub run: Id,
    /// The streams its archive held.
    pub streams: i64,
    /// Of those, the ones it stored: the rest were stored by an earlier run.
    pub new_streams: i64,
    /// Whether it is in force.
    pub in_force: bool,
    /// When it was applied.
    pub applied_at_ms: i64,
    /// When it was last undone, if it has been.
    pub undone_at_ms: Option<i64>,
    /// What read the archive.
    pub reader: String,
}

/// The rows of the library's Spotify endpoint and source instance, made
/// when the first run is applied.
fn spotify_rows(write: &Write<'_>) -> Result<(i64, i64), Error> {
    let connection = write.connection();
    let endpoint: Option<i64> = connection
        .query_row(
            "SELECT id FROM history_endpoint WHERE kind = 'import' AND name = ?1",
            [SPOTIFY],
            |row| row.get(0),
        )
        .optional()?;
    let endpoint = match endpoint {
        Some(endpoint) => endpoint,
        None => {
            connection.execute(
                "INSERT INTO history_endpoint (public_uuid, kind, name, rev)
                 VALUES (?1, 'import', ?2, ?3)",
                (write.new_id()?.as_bytes(), SPOTIFY, write.rev()),
            )?;
            connection.last_insert_rowid()
        }
    };
    let instance: Option<i64> = connection
        .query_row("SELECT id FROM source WHERE kind = 'spotify'", [], |row| {
            row.get(0)
        })
        .optional()?;
    let instance = match instance {
        Some(instance) => instance,
        None => {
            connection.execute(
                "INSERT INTO source (role, public_uuid, kind, name, created_at_ms, rev)
                 VALUES ('items', ?1, 'spotify', ?2, ?3, ?4)",
                (
                    write.new_id()?.as_bytes(),
                    SPOTIFY,
                    write.now_ms(),
                    write.rev(),
                ),
            )?;
            connection.last_insert_rowid()
        }
    };
    Ok((endpoint, instance))
}

/// The SHA-256 of an archive's records as they are kept, in an order of
/// their own and not by their keys: the same archive has the same hash.
fn records_hash(streams: &[Stream]) -> Vec<u8> {
    // The archive's own records as they are kept, in an order of their
    // own, so that the same archive has the same hash whatever is stored.
    let mut order: Vec<SpotifyStream> = streams.iter().map(|stream| kept(&stream.record)).collect();
    order.sort_by(|a, b| {
        (a.ended_at_ms, a.played_ms, &a.track_uri, repeat_order(a)).cmp(&(
            b.ended_at_ms,
            b.played_ms,
            &b.track_uri,
            repeat_order(b),
        ))
    });
    let mut hash = Sha256::new();
    for record in order {
        let written = serde_json::to_vec(&record).unwrap_or_default();
        hash.update((written.len() as u64).to_be_bytes());
        hash.update(written);
    }
    hash.finalize().to_vec()
}

fn stored_run(connection: &Connection, run: Id) -> Result<Option<StoredRun>, Error> {
    connection
        .query_row(
            "SELECT r.streams, r.new_streams, r.reader, r.applied_at_ms, r.state, r.undone_at_ms
               FROM import_run r WHERE r.public_uuid = ?1",
            [run.as_bytes()],
            |row| {
                Ok(StoredRun {
                    run,
                    streams: row.get(0)?,
                    new_streams: row.get(1)?,
                    reader: row.get(2)?,
                    applied_at_ms: row.get(3)?,
                    in_force: row.get::<_, String>(4)? == "applied",
                    undone_at_ms: row.get(5)?,
                })
            },
        )
        .optional()
        .map_err(Error::from)
}

/// How a stream was played, as `import_run_stream` writes it. UPnP is no word
/// of Spotify's, and that table takes only those.
fn stream_via(via: PlayedVia) -> &'static str {
    match via {
        PlayedVia::Upnp => PlayedVia::Other.as_str(),
        via => via.as_str(),
    }
}

/// Stores a run's streams that are not stored yet, and records the run, the
/// streams it held and that it is in force, in one write. A run applied
/// before is not applied again. It derives no play: its caller does.
fn apply_in(
    write: &Write<'_>,
    run: Id,
    streams: &[Stream],
    reader: &str,
    session: Option<Id>,
) -> Result<StoredRun, Error> {
    let connection = write.connection();
    if let Some(stored) = stored_run(connection, run)? {
        return Ok(stored);
    }
    let (endpoint, instance) = spotify_rows(write)?;
    let listener: i64 = connection
        .query_row("SELECT id FROM listener ORDER BY id LIMIT 1", [], |row| {
            row.get(0)
        })
        .optional()?
        .ok_or(Error::Corrupt("a library with no listener"))?;
    let server: i64 = connection.query_row(
        "SELECT hub_server_id FROM library_meta WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    let mut held_by_key = connection.prepare_cached(
        "SELECT id FROM history_observation WHERE endpoint_id = ?1 AND external_key = ?2",
    )?;
    let mut item_by_uri = connection.prepare_cached(
        "SELECT id FROM source_item WHERE source_instance_id = ?1 AND item_kind = ?2
           AND provider_key = ?3 AND retired_at_ms IS NULL",
    )?;
    let mut items: HashMap<&str, i64> = HashMap::new();
    let mut observations = Vec::with_capacity(streams.len());
    let mut new_streams = 0_i64;
    for stream in streams {
        if let Some(held) = held_by_key
            .query_row((endpoint, &stream.key), |row| row.get::<_, i64>(0))
            .optional()?
        {
            observations.push(held);
            continue;
        }
        let r = &stream.record;
        let item = match items.get(r.track_uri.as_str()) {
            Some(item) => *item,
            None => {
                let found: Option<i64> = item_by_uri
                    .query_row((instance, TRACK, &r.track_uri), |row| row.get(0))
                    .optional()?;
                let item = match found {
                    Some(item) => item,
                    None => {
                        connection
                            .prepare_cached(
                                "INSERT INTO source_item
                                   (public_uuid, source_instance_id, item_kind, provider_key,
                                    first_seen_at_ms, rev)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                            )?
                            .execute((
                                write.new_id()?.as_bytes(),
                                instance,
                                TRACK,
                                &r.track_uri,
                                write.now_ms(),
                                write.rev(),
                            ))?;
                        connection.last_insert_rowid()
                    }
                };
                items.insert(r.track_uri.as_str(), item);
                item
            }
        };
        // The record is written from its type, never from text it was
        // handed: the kept fields, and no other. What it was played on is
        // kept apart, where a later reader may say it again.
        let payload = serde_json::to_string(&kept(r))?;
        let obs_id = crate::history_store::obs_uuid(connection, endpoint, &stream.key)?;
        connection
            .prepare_cached(
                "INSERT INTO history_observation
                   (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                    captured_at_ms, received_at_ms, zone_basis, played_at_ms,
                    ingested_at_revision, record_version, record, rev)
                 VALUES (?1, ?2, ?3, 'stream_import', ?4, ?5, ?6, ?7, 'none', ?8, ?9, ?10,
                         ?11, ?9)",
            )?
            .execute(rusqlite::params![
                obs_id,
                endpoint,
                stream.key,
                item,
                listener,
                r.ended_at_ms,
                write.now_ms(),
                ritornel_domain::history::stream_start_ms(r),
                write.rev(),
                RECORD_VERSION,
                payload,
            ])?;
        let observation = connection.last_insert_rowid();
        observations.push(observation);
        new_streams += 1;
    }
    connection.execute(
        "INSERT INTO import_run
           (public_uuid, endpoint_id, applied_by_server_id, session_uuid, reader, records_hash,
            streams, new_streams, state, applied_at_ms, created_at_ms, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'applied', ?9, ?9, ?10)",
        rusqlite::params![
            run.as_bytes(),
            endpoint,
            server,
            session.as_ref().map(Id::as_bytes),
            reader,
            records_hash(streams),
            streams.len() as i64,
            new_streams,
            write.now_ms(),
            write.rev(),
        ],
    )?;
    let row = connection.last_insert_rowid();
    // What each stream was played on is said again by this run's reader,
    // for a stream stored before as for a new one.
    let mut held = connection.prepare_cached(
        "INSERT INTO import_run_stream
           (run_id, observation_id, platform, device_kind, via, rev)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for (observation, stream) in observations.iter().zip(streams) {
        held.execute(rusqlite::params![
            row,
            observation,
            stream.record.platform.map(Platform::as_str),
            stream.record.hardware_kind.map(HardwareKind::as_str),
            stream.record.via.map(stream_via),
            write.rev(),
        ])?;
    }
    stored_run(connection, run)?.ok_or(Error::Corrupt("a run that was just applied"))
}

impl crate::History<'_> {
    /// A run as the library holds it, or `None` if it was never applied.
    pub fn stored_run(&self, run: Id) -> Result<Option<StoredRun>, Error> {
        self.read(move |connection| stored_run(connection, run))
    }

    /// Applies a run of streams: stores those not stored yet and records
    /// the run, in one write, and returns it with the report of what it
    /// did, worked out in the same write from what it saw. A run applied
    /// before writes nothing, and returns what it is with no report. That
    /// is looked at before the write is begun, as one writer of runs, the
    /// hub's job worker, is enough to make sure of; a second writer racing
    /// it finds the run inside the write, and takes a revision that changes
    /// nothing.
    pub fn apply_streams(
        &self,
        request: WriteRequest,
        run: Id,
        records: Vec<SpotifyStream>,
        reader: String,
    ) -> Result<(StoredRun, Option<ImportReport>), Error> {
        self.apply_streams_with(request, run, records, reader, None)
    }

    /// As [`apply_streams`](Self::apply_streams), checking `cancel` inside
    /// `BEGIN IMMEDIATE` before any mutation.
    pub fn apply_streams_guarded(
        &self,
        request: WriteRequest,
        run: Id,
        records: Vec<SpotifyStream>,
        reader: String,
        cancel: crate::JobCancel,
    ) -> Result<(StoredRun, Option<ImportReport>), Error> {
        self.apply_streams_with(request, run, records, reader, Some(cancel))
    }

    fn apply_streams_with(
        &self,
        request: WriteRequest,
        run: Id,
        records: Vec<SpotifyStream>,
        reader: String,
        cancel: Option<crate::JobCancel>,
    ) -> Result<(StoredRun, Option<ImportReport>), Error> {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        if let Some(stored) = self.stored_run(run)? {
            return Ok((stored, None));
        }
        // The report goes beside the write's result, which a command sent
        // again is answered with, and not in it.
        let (sent, report_of) = std::sync::mpsc::sync_channel(1);
        let session = request.client.map(|client| client.session);
        let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        let written = self.write_guarded(scoped, cancel, move |write| {
            if let Some(stored) = stored_run(write.connection(), run)? {
                return Ok(serde_json::to_string(&stored)?);
            }
            // Keyed against what is stored as this write sees it, so that a
            // row a run stored before keeps its key.
            let read = read(write.connection())?;
            let streams = keyed(records, &read.stored);
            let _ = sent.send(report(&read, &streams, write.now_ms()));
            // What the report read is not held while the run is stored.
            drop(read);
            let before = in_force(write.connection())?;
            let stored = apply_in(write, run, &streams, &reader, session)?;
            drop(streams);
            // The tracks the run brought, and those whose newest stream in
            // force it changed, are judged against the library; and since a
            // stream in force can move its track's length, and so any play
            // of it, every play is derived again, all in the same write. A
            // run whose every stream was in force already changes neither.
            if in_force(write.connection())? != before {
                bind_in(write, Scope::Spotify)?;
                crate::history_store::derive_every_play(write)?;
            }
            Ok(serde_json::to_string(&stored)?)
        })?;
        Ok((
            serde_json::from_str(&written.result_json)?,
            report_of.try_recv().ok(),
        ))
    }

    /// Takes a run out of force: a row of its ledger, in one write. Its
    /// streams stay stored, and those another run in force holds stay in
    /// force. A run already out of force writes nothing.
    pub fn undo_streams(&self, request: WriteRequest, run: Id) -> Result<StoredRun, Error> {
        self.undo_streams_with(request, run, None)
    }

    /// As [`undo_streams`](Self::undo_streams), checking `cancel` inside
    /// `BEGIN IMMEDIATE` before any mutation.
    pub fn undo_streams_guarded(
        &self,
        request: WriteRequest,
        run: Id,
        cancel: crate::JobCancel,
    ) -> Result<StoredRun, Error> {
        self.undo_streams_with(request, run, Some(cancel))
    }

    fn undo_streams_with(
        &self,
        request: WriteRequest,
        run: Id,
        cancel: Option<crate::JobCancel>,
    ) -> Result<StoredRun, Error> {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        let stored = self
            .stored_run(run)?
            .ok_or(Error::NotFound("no run of that ID was applied"))?;
        if !stored.in_force {
            return Ok(stored);
        }
        let scoped = request.scoped(WriteScope::NonCatalog, InvalidationSet::NONE);
        let written = self.write_guarded(scoped, cancel, move |write| {
            let connection = write.connection();
            let (row, state): (i64, String) = connection.query_row(
                "SELECT id, state FROM import_run WHERE public_uuid = ?1",
                [run.as_bytes()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if state == "applied" {
                let before = in_force(connection)?;
                connection.execute(
                    "UPDATE import_run SET state = 'undone', undone_at_ms = ?2, rev = ?3
                     WHERE id = ?1",
                    (row, write.now_ms(), write.rev()),
                )?;
                // A run whose every stream another holds leaves them in force.
                if in_force(connection)? != before {
                    bind_in(write, Scope::Spotify)?;
                    crate::history_store::derive_every_play(write)?;
                }
            }
            let stored = stored_run(connection, run)?.ok_or(Error::Corrupt("a run undone"))?;
            Ok(serde_json::to_string(&stored)?)
        })?;
        Ok(serde_json::from_str(&written.result_json)?)
    }

    /// Every run the library holds, newest first.
    pub fn stored_runs(&self) -> Result<Vec<StoredRun>, Error> {
        self.read(|connection| {
            let runs: Vec<[u8; 16]> = connection
                .prepare("SELECT public_uuid FROM import_run ORDER BY id DESC")?
                .query_map([], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            runs.into_iter()
                .filter_map(|run| stored_run(connection, Id::from_bytes(run)).transpose())
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_stored_streams_accept_extra_fields() {
        let mut json = json!({
            "endedAtMs": 2000, "playedMs": 1000, "trackUri": "spotify:track:123",
            "title": "First Light", "artist": "Field Notes", "album": "Daybreak",
            "reasonStart": "clickrow", "reasonEnd": "trackdone", "shuffle": true,
            "skipped": false, "offline": true, "offlineTimestamp": 1, "incognito": false,
            "platform": "linux", "hardwareKind": "computer", "via": "app"
        });
        let expected: SpotifyStream = serde_json::from_value(json.clone()).unwrap();
        json["futureField"] = json!(123);
        assert!(serde_json::from_value::<SpotifyStream>(json.clone()).is_err());

        let db = Connection::open_in_memory().unwrap();
        let stored = db
            .query_row("SELECT ?1 AS record", [json.to_string()], |row| {
                stored_stream(row, 0)
            })
            .unwrap();
        assert_eq!(stored, expected);

        // A word a newer server kept is refused on the wire, read as `other`.
        json["via"] = json!("bluetooth");
        let mut wire = json.clone();
        wire.as_object_mut().unwrap().remove("futureField");
        assert!(serde_json::from_value::<SpotifyStream>(wire).is_err());
        let stored = db
            .query_row("SELECT ?1 AS record", [json.to_string()], |row| {
                stored_stream(row, 0)
            })
            .unwrap();
        assert_eq!(stored.via, Some(PlayedVia::Other));
    }
}
