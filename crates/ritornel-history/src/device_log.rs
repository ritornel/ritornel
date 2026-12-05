//! Play logs read from players: archived as they were read, and each line
//! kept as an observation. See "Device logs" in docs/internals/history.md.
//!
//! What a log's bytes are told by is their content. The bytes held of a
//! generation are the opening of the log when it is read again, so a read
//! that extends them brings its new lines and one that is the same brings
//! nothing. Anything else is a new generation, stored whole. A line's key is
//! its generation and where it begins, so no line is counted twice however
//! often it is read.
//!
//! Starting a new storage epoch baselines the log's raw bytes with zero
//! observations so pre-existing lines (including an unterminated trailing
//! line) can never leak in as plays of files written afterward.

use std::collections::{BTreeSet, HashSet};

use ritornel_contract::{
    SyncDeviceDelivery, SyncDeviceDeliveryCount, SyncDeviceNotSent, SyncDevicePlay,
    SyncDevicePlayCounts,
};
use ritornel_device::mounted::folded;
use ritornel_device::{ClockPair, DeviceDriver, PlayLine};
use ritornel_domain::history::{self as derive, PlayRule, ZonePeriod};
use rusqlite::{Connection, OptionalExtension};
use unicode_normalization::UnicodeNormalization;

use crate::delivery_store::SEND_WITHIN_MS;
use crate::history_store::INGEST_METHOD;
use crate::library_store::Write;
use crate::{Error, Id, WriteRequest};

/// One read of one log of a player.
#[derive(Debug, Clone)]
pub struct DeviceLogRead<'a> {
    /// The player.
    pub target: Id,
    /// The log's name on it, as it has it now: what it holds says whether it
    /// is one held under another.
    pub log: &'a str,
    /// The log, from its start to its end as it was read.
    pub bytes: &'a [u8],
    /// The server that read it.
    pub host: Id,
    /// The player's clock, written as its log writes a time, and its host's
    /// at the same moment, where it shows one.
    pub clock: Option<ClockPair>,
    /// The host's zone, by its IANA name, in which the player's clock is
    /// read where the listener's zone is not known.
    pub host_zone: Option<&'a str>,
}

/// What the live inventory established before the hub reads the log.
#[derive(Debug, Clone, Default)]
pub struct DeviceLogInventory {
    /// Open sync_object rows whose file has changed on the player.
    pub changed_objects: BTreeSet<i64>,
    /// The sync run that read this log, when its preflight triggered the read.
    pub run: Option<Id>,
}

/// What a read of a log brought in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeviceLogIngested {
    /// Lines kept as observations.
    pub lines: u64,
    /// Of those, the ones that resolved to a file Ritornel wrote.
    pub matched: u64,
    /// Of those, the ones that may be copies of a line held before, and
    /// are neither counted nor sent.
    pub possible_repeats: u64,
    /// Lines that are copies of one held before, and make no observation.
    pub copies: u64,
}

/// What is sent for a player's plays, and since when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendingTo {
    /// The account.
    pub account: Id,
    /// When its scrobbling was last turned on.
    pub from_ms: i64,
}

/// The longest whole-line opening of a log: what ends in a line end.
fn whole_lines(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |at| at + 1);
    bytes.get(..end).unwrap_or_default()
}

/// A line's key: its log, its generation and where it begins.
fn source_key(log: &str, generation: i64, offset: u64) -> Vec<u8> {
    let mut key = log.as_bytes().to_vec();
    key.push(0);
    key.extend(generation.to_be_bytes());
    key.extend(offset.to_be_bytes());
    key
}

/// A target as a log's read needs it.
struct Target {
    row: i64,
    name: String,
    endpoint: Option<i64>,
    listener: i64,
    /// The folder every file is under, as it is set. Empty for the storage
    /// root itself.
    music_root: String,
    /// Whether it is set up and its plays are read.
    read: bool,
    /// Whether it has been forgotten.
    forgotten: bool,
    /// Which clock its play log is written in, if explicitly set or locked on
    /// this target yet.
    log_clock: Option<derive::LogClock>,
    /// Which clock the first probe that reported one saw on this target.
    probe_log_clock: Option<derive::LogClock>,
}

fn target_of(connection: &Connection, target: Id) -> Result<Target, Error> {
    connection
        .query_row(
            "SELECT id, name, endpoint_id,
                    coalesce(listener_id, (SELECT min(id) FROM listener)),
                    setup = 'ready' AND read_plays = 1,
                    setup = 'forgotten',
                    log_clock, json_extract(probe_json, '$.logClock'), music_root
             FROM sync_target WHERE public_id = ?1",
            [target.as_bytes()],
            |row| {
                let log_clock: Option<String> = row.get(6)?;
                let probe_log_clock: Option<String> = row.get(7)?;
                Ok(Target {
                    row: row.get(0)?,
                    name: row.get(1)?,
                    endpoint: row.get(2)?,
                    listener: row.get(3)?,
                    music_root: row.get(8)?,
                    read: row.get(4)?,
                    forgotten: row.get(5)?,
                    log_clock: log_clock.as_deref().and_then(derive::LogClock::parse),
                    probe_log_clock: probe_log_clock.as_deref().and_then(derive::LogClock::parse),
                })
            },
        )
        .optional()?
        .ok_or(Error::NotFound("no such device"))
}

/// Ensures `target` holds a `device_log` endpoint and a non-null `log_clock`.
fn ensure_endpoint(write: &Write<'_>, target: &mut Target) -> Result<i64, Error> {
    if let Some(endpoint) = target.endpoint {
        return Ok(endpoint);
    }
    let connection = write.connection();
    let effective = target
        .log_clock
        .or(target.probe_log_clock)
        .unwrap_or(derive::LogClock::Local);
    connection.execute(
        "INSERT INTO history_endpoint (public_id, kind, name, rev)
         VALUES (?1, 'device_log', ?2, ?3)",
        (write.new_id()?.as_bytes(), &target.name, write.rev()),
    )?;
    let endpoint = connection.last_insert_rowid();
    connection.execute(
        "UPDATE sync_target
         SET endpoint_id = ?2, log_clock = ?3, rev = ?4
         WHERE id = ?1",
        (target.row, endpoint, effective.as_str(), write.rev()),
    )?;
    target.endpoint = Some(endpoint);
    target.log_clock = Some(effective);
    Ok(endpoint)
}

/// The newest generation of a log at an endpoint, with the bytes held of it:
/// none, where the log was found emptied.
fn held(connection: &Connection, endpoint: i64, log: &str) -> Result<(i64, Vec<u8>), Error> {
    let newest: Option<i64> = connection.query_row(
        "SELECT max(generation) FROM device_log_read WHERE endpoint_id = ?1 AND log_name = ?2",
        (endpoint, log),
        |row| row.get(0),
    )?;
    let Some(generation) = newest else {
        return Ok((0, Vec::new()));
    };
    Ok((
        generation,
        generation_bytes(connection, endpoint, log, generation)?,
    ))
}

fn generation_bytes(
    connection: &Connection,
    endpoint: i64,
    log: &str,
    generation: i64,
) -> Result<Vec<u8>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT bytes FROM device_log_segment
         WHERE endpoint_id = ?1 AND log_name = ?2 AND generation = ?3 ORDER BY byte_offset",
    )?;
    let mut bytes = Vec::new();
    let mut rows = statement.query((endpoint, log, generation))?;
    while let Some(row) = rows.next()? {
        bytes.extend_from_slice(row.get_ref(0)?.as_blob().map_err(rusqlite::Error::from)?);
    }
    Ok(bytes)
}

/// Every generation of every log held of an endpoint, in the order of their
/// first reads.
fn generations(connection: &Connection, endpoint: i64) -> Result<Vec<(String, i64)>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT log_name, generation FROM device_log_read WHERE endpoint_id = ?1
         GROUP BY log_name, generation ORDER BY min(id)",
    )?;
    let rows = statement.query_map([endpoint], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The exact texts of every line held of the player but those of `generation`
/// of `log`: of that log's other generations, and of the player's other logs,
/// as of one that was copied or kept beside another.
fn texts_besides(
    connection: &Connection,
    endpoint: i64,
    log: &str,
    generation: i64,
) -> Result<HashSet<String>, Error> {
    let mut texts = HashSet::new();
    for (other, of) in generations(connection, endpoint)? {
        if (other.as_str(), of) == (log, generation) {
            continue;
        }
        let bytes = generation_bytes(connection, endpoint, &other, of)?;
        texts.extend(bytes.split(|byte| *byte == b'\n').map(|line| {
            let text = String::from_utf8_lossy(line);
            text.strip_suffix('\r').unwrap_or(&text).to_owned()
        }));
    }
    Ok(texts)
}

/// One lifetime of a file at a path.
#[derive(Debug, Clone, Copy)]
struct Lifetime {
    object: i64,
    item: i64,
    written_at_ms: i64,
    ended_at_ms: i64,
}

/// `path` with the music root it is under spelled as it is set, which is how
/// a `sync_object` spells it. A folder that was on the player before keeps
/// its own spelling, and its log says that one: FAT takes `music` for
/// `Music`. Below the root, files are recorded under the spelling found.
///
/// The logs read are Rockbox's, of storage that ignores case, as the planner
/// takes every target's to.
fn under_music_root(path: &str, music_root: &str) -> String {
    if music_root.is_empty() {
        return path.to_owned();
    }
    let below = path
        .match_indices('/')
        .nth(music_root.matches('/').count())
        .and_then(|(at, _)| path.split_at_checked(at))
        .filter(|(root, _)| folded(root) == folded(music_root));
    match below {
        Some((_, below)) => format!("{music_root}{below}"),
        None => path.to_owned(),
    }
}

/// What a line resolved to.
#[derive(Debug, Clone, Copy, Default)]
struct Resolved {
    lifetime: Option<Lifetime>,
    /// Its instant, where that is within what the hub knows of that file.
    at_ms: Option<i64>,
}

/// One new line of a log.
struct NewLine<'a> {
    line: &'a PlayLine,
    /// Its place among the log's lines.
    order: u64,
    resolved: Resolved,
    /// Whether another generation, or another log, held the same text.
    held_before: bool,
    /// Whether it is of a log first seen after the player's others were read,
    /// and its time does not say that it is no older than that.
    uncertain: bool,
}

/// The one lifetime there is, and none of several.
fn only_one<'a>(mut of: impl Iterator<Item = &'a Lifetime>) -> Option<Lifetime> {
    match (of.next(), of.next()) {
        (Some(only), None) => Some(*only),
        _ => None,
    }
}

/// The target's current open storage epoch, if any.
fn open_epoch_of(connection: &Connection, target: i64) -> Result<Option<i64>, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT id FROM sync_target_epoch WHERE target_id = ?1 AND ended_at_ms IS NULL",
        )?
        .query_row([target], |row| row.get(0))
        .optional()?)
}

/// What a read of a log is, where its lines are resolved.
struct Reading<'a> {
    connection: &'a Connection,
    /// The target's open storage epoch whose `sync_object` lifetimes this read
    /// may attribute against. `None` matches no lifetime.
    epoch_id: Option<i64>,
    music_root: &'a str,
    changed_objects: &'a BTreeSet<i64>,
    listener: i64,
    log_clock: derive::LogClock,
    read_at_ms: i64,
    /// When the player's logs were read before.
    previous_ms: Option<i64>,
    /// Whether the player's other logs were read before and this never was,
    /// so that what it holds may be older than that.
    first_seen: bool,
    host_zone: Option<&'a str>,
    periods: &'a [ZonePeriod],
}

impl Reading<'_> {
    /// Every lifetime a file had at a logged path within this read's open
    /// storage epoch, excluding any that ended as it began (as a clock set
    /// back leaves: no play is of it).
    fn lifetimes(&self, path: &str) -> Result<Vec<Lifetime>, Error> {
        let Some(epoch_id) = self.epoch_id else {
            return Ok(Vec::new());
        };
        let path: String = path.nfc().collect();
        let path = under_music_root(&path, self.music_root);
        let mut statement = self.connection.prepare_cached(
            "SELECT so.id, so.source_item_id, so.written_at_ms, so.ended_at_ms
             FROM sync_object so
             WHERE so.epoch_id = ?1 AND so.object_key = ?2
               AND (so.ended_at_ms IS NULL OR so.ended_at_ms > so.written_at_ms)
             ORDER BY so.written_at_ms, so.id",
        )?;
        let rows = statement.query_map((epoch_id, path), |row| {
            Ok(Lifetime {
                object: row.get(0)?,
                item: row.get(1)?,
                written_at_ms: row.get(2)?,
                ended_at_ms: row.get::<_, Option<i64>>(3)?.unwrap_or(i64::MAX),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Resolves one log line to a `sync_object` lifetime in the open epoch.
    ///
    /// - For lines whose text an earlier generation held (`held_before`),
    ///   keeps timestamp-first resolution so copies in a rotated log still
    ///   drop cleanly.
    /// - For brand-new lines (`!held_before`), filters open-epoch lifetimes
    ///   to those overlapping `(previous_ms, read_at_ms]` (or all open-epoch
    ///   lifetimes when there is no prior read). A unique overlapping lifetime
    ///   matches unconditionally (even if the device clock is wrong, with
    ///   `at_ms` dated only when within bounds); multiple overlapping
    ///   lifetimes tiebreak by half-open timestamp (`written <= at < ended`,
    ///   two holding at once -> unmatched).
    fn resolve(&self, line: &PlayLine, held_before: bool) -> Result<Resolved, Error> {
        let lifetimes = self.lifetimes(&line.path)?;
        let at = line
            .ended_wall_s
            .and_then(|wall_s| {
                derive::device_instant(
                    ritornel_domain::key::ListenerKey::from_raw(self.listener),
                    self.log_clock,
                    wall_s,
                    self.host_zone,
                    self.periods,
                )
            })
            .map(|(at, _)| at)
            .filter(|at| *at <= self.read_at_ms);
        let since = |one: &&Lifetime| {
            one.written_at_ms <= self.read_at_ms
                && self
                    .previous_ms
                    .is_none_or(|before| one.ended_at_ms > before)
        };
        if held_before {
            if let Some(at) = at {
                let held = |one: &&Lifetime| one.written_at_ms <= at && at < one.ended_at_ms;
                if lifetimes.iter().any(|one| held(&one)) {
                    let lifetime = only_one(lifetimes.iter().filter(held));
                    return Ok(Resolved {
                        lifetime,
                        at_ms: lifetime.map(|_| at),
                    });
                }
            }
            return Ok(Resolved {
                lifetime: only_one(lifetimes.iter().filter(since)),
                at_ms: None,
            });
        }
        let overlapping: Vec<&Lifetime> = lifetimes.iter().filter(since).collect();
        match overlapping.as_slice() {
            [] => Ok(Resolved::default()),
            [only] => Ok(Resolved {
                lifetime: Some(**only),
                at_ms: at.filter(|at| only.written_at_ms <= *at && *at < only.ended_at_ms),
            }),
            many => {
                if let Some(at) = at {
                    let held = |one: &&&Lifetime| one.written_at_ms <= at && at < one.ended_at_ms;
                    let lifetime = only_one(many.iter().filter(held).copied());
                    return Ok(Resolved {
                        lifetime,
                        at_ms: lifetime.map(|_| at),
                    });
                }
                Ok(Resolved::default())
            }
        }
    }

    /// The new lines of a log, those that begin at `from` or after, without
    /// copies of lines it held before, which are counted. Two plays cannot
    /// end in the same second at the same position, as long as the second is
    /// one that was.
    fn new_lines<'l>(
        &self,
        lines: &'l [PlayLine],
        from: u64,
        before: &HashSet<String>,
    ) -> Result<(Vec<NewLine<'l>>, u64), Error> {
        let (mut new, mut copies) = (Vec::new(), 0);
        for (order, line) in lines.iter().enumerate() {
            if line.offset < from {
                continue;
            }
            let held_before = before.contains(&line.text);
            let mut resolved = self.resolve(line, held_before)?;
            if held_before && resolved.at_ms.is_some() {
                copies += 1;
                continue;
            }
            if resolved
                .lifetime
                .is_some_and(|file| self.changed_objects.contains(&file.object))
            {
                resolved = Resolved::default();
            }
            new.push(NewLine {
                line,
                order: order as u64,
                resolved,
                held_before,
                uncertain: self.first_seen && resolved.at_ms.is_none(),
            });
        }
        Ok((new, copies))
    }
}

/// What was held of a player before its logs were read now.
struct Before {
    /// When its logs were last read.
    read_ms: Option<i64>,
    /// The logs read of it.
    logs: HashSet<String>,
}

fn held_before(connection: &Connection, target: &Target) -> Result<Before, Error> {
    let read_ms = connection.query_row(
        "SELECT max(at) FROM (
           SELECT last_read_at_ms AS at FROM sync_target WHERE id = ?1
           UNION ALL SELECT read_at_ms FROM device_log_read WHERE endpoint_id = ?2)",
        (target.row, target.endpoint),
        |row| row.get(0),
    )?;
    let logs = match target.endpoint {
        Some(endpoint) => generations(connection, endpoint)?
            .into_iter()
            .map(|(log, _)| log)
            .collect(),
        None => HashSet::new(),
    };
    Ok(Before { read_ms, logs })
}

/// What a log's raw bytes are beside what is held of the player: the log and
/// the generation they are of, and where what is new begins.
struct Continues {
    log: String,
    newest: i64,
    generation: i64,
    from: usize,
    /// Whether nothing is held of that generation yet, so that it is a new
    /// one, though it may have no line.
    starts_over: bool,
}

/// A log goes on from what is held under its name, and else from the most
/// that is held under another: a player moves its log, or closes it under a
/// number, and the bytes say which it was.
fn continues(
    connection: &Connection,
    endpoint: i64,
    log: &str,
    raw: &[u8],
) -> Result<Continues, Error> {
    let (newest, held) = held(connection, endpoint, log)?;
    // One that has held nothing yet is as one not seen; one that was emptied
    // is another generation.
    if newest == 0 || (newest == 1 && held.is_empty()) || !raw.starts_with(&held) {
        let mut moved: Option<Continues> = None;
        for (other, generation) in generations(connection, endpoint)? {
            if other == log {
                continue;
            }
            let bytes = generation_bytes(connection, endpoint, &other, generation)?;
            if raw.starts_with(&bytes) && bytes.len() > moved.as_ref().map_or(0, |moved| moved.from)
            {
                moved = Some(Continues {
                    log: other,
                    newest: generation,
                    generation,
                    from: bytes.len(),
                    starts_over: false,
                });
            }
        }
        if let Some(moved) = moved {
            return Ok(moved);
        }
    }
    Ok(if raw.starts_with(&held) {
        Continues {
            log: log.to_owned(),
            newest,
            generation: newest.max(1),
            from: held.len(),
            starts_over: false,
        }
    } else {
        Continues {
            log: log.to_owned(),
            newest,
            generation: newest + 1,
            from: 0,
            starts_over: true,
        }
    })
}

/// What a write of a read is given.
struct ToIngest {
    inventory: DeviceLogInventory,
    target: Id,
    log: String,
    raw: Vec<u8>,
    whole: Vec<u8>,
    /// The hash and the length of all that was read, a line cut short
    /// included.
    file_hash: blake3::Hash,
    file_bytes: u64,
    lines: Vec<PlayLine>,
    host: Id,
    clock: Option<ClockPair>,
    host_zone: Option<String>,
    read_at_ms: i64,
}

impl ToIngest {
    fn store(
        &self,
        write: &Write<'_>,
        before: &mut Option<Before>,
    ) -> Result<DeviceLogIngested, Error> {
        let connection = write.connection();
        let mut target = target_of(connection, self.target)?;
        if !target.read {
            return Err(Error::Invalid("the device's plays are not read"));
        }
        // Once for all the logs of a read, which are one moment's.
        let before = match before {
            Some(before) => before,
            None => before.insert(held_before(connection, &target)?),
        };
        let mut done = DeviceLogIngested::default();
        // A log with no whole line yet tells nothing of whose it is.
        if target.endpoint.is_some() || !self.whole.is_empty() {
            let endpoint = ensure_endpoint(write, &mut target)?;
            self.store_lines(write, &target, endpoint, before, &mut done)?;
            if let Some(run) = self.inventory.run
                && done.lines > 0
            {
                let updated = connection.execute(
                    "UPDATE sync_run SET plays_read = plays_read + ?3, rev = ?4
                     WHERE public_id = ?1 AND target_id = ?2 AND ended_at_ms IS NULL",
                    (run.as_bytes(), target.row, sql_int(done.lines), write.rev()),
                )?;
                if updated != 1 {
                    return Err(Error::Invalid("the log's sync run is not open"));
                }
            }
        }
        write.connection().execute(
            "UPDATE sync_target SET last_read_at_ms = ?2, rev = ?3 WHERE id = ?1",
            (target.row, self.read_at_ms, write.rev()),
        )?;
        Ok(done)
    }

    /// Records that this read found `generation` of `log`.
    fn record_read(
        &self,
        write: &Write<'_>,
        endpoint: i64,
        log: &str,
        generation: i64,
    ) -> Result<i64, Error> {
        let connection = write.connection();
        let host: i64 = connection
            .query_row(
                "SELECT id FROM server WHERE public_id = ?1",
                [self.host.as_bytes()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::NotFound("the server that read the log"))?;
        connection.execute(
            "INSERT INTO device_log_read
               (endpoint_id, log_name, generation, file_hash, file_bytes,
                read_at_ms, host_server_id, device_clock_ms, host_clock_ms,
                host_zone, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            rusqlite::params![
                endpoint,
                log,
                generation,
                self.file_hash.as_bytes(),
                sql_int(self.file_bytes),
                self.read_at_ms,
                host,
                self.clock.map(|clock| clock.device_ms),
                self.clock.map(|clock| clock.host_ms),
                self.host_zone.as_deref().filter(|zone| !zone.is_empty()),
                write.rev(),
            ],
        )?;
        Ok(connection.last_insert_rowid())
    }

    /// Records a log that has no whole line yet and is there beside others of
    /// the player, once those are stored: what it holds next is then new.
    fn store_empty(&self, write: &Write<'_>) -> Result<(), Error> {
        let connection = write.connection();
        let target = target_of(connection, self.target)?;
        let Some(endpoint) = target.endpoint.filter(|_| self.whole.is_empty()) else {
            return Ok(());
        };
        if held(connection, endpoint, &self.log)?.0 == 0
            && !generations(connection, endpoint)?.is_empty()
        {
            self.record_read(write, endpoint, &self.log, 1)?;
        }
        Ok(())
    }

    /// Stores one ordinary raw-byte baseline `device_log_read` + segment with
    /// zero observations, regardless of `read_plays`, so pre-existing log
    /// bytes (including an unterminated trailing line) cannot leak into a new
    /// storage epoch as plays.
    fn store_baseline(&self, write: &Write<'_>) -> Result<(), Error> {
        let connection = write.connection();
        let mut target = target_of(connection, self.target)?;
        if target.forgotten {
            return Err(Error::Invalid("the device was forgotten"));
        }
        let endpoint = ensure_endpoint(write, &mut target)?;
        let Continues {
            log,
            newest,
            generation,
            from,
            starts_over,
        } = continues(connection, endpoint, &self.log, &self.raw)?;
        let added = self.raw.get(from..).unwrap_or_default();
        if newest == 0 || starts_over || !added.is_empty() {
            let read = self.record_read(write, endpoint, &log, generation)?;
            if !added.is_empty() {
                connection.execute(
                    "INSERT INTO device_log_segment
                       (read_id, endpoint_id, log_name, generation, byte_offset, bytes, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        read,
                        endpoint,
                        log,
                        generation,
                        sql_int(from as u64),
                        added,
                        write.rev(),
                    ],
                )?;
            }
        }
        if target.read {
            connection.execute(
                "UPDATE sync_target SET last_read_at_ms = ?2, rev = ?3 WHERE id = ?1",
                (target.row, self.read_at_ms, write.rev()),
            )?;
        }
        Ok(())
    }

    fn store_lines(
        &self,
        write: &Write<'_>,
        target: &Target,
        endpoint: i64,
        before: &Before,
        done: &mut DeviceLogIngested,
    ) -> Result<(), Error> {
        let connection = write.connection();
        let Continues {
            log,
            generation,
            from,
            starts_over,
            ..
        } = continues(connection, endpoint, &self.log, &self.raw)?;
        let added = self.whole.get(from..).unwrap_or_default();
        // A log that was emptied is a generation that has no line yet: what
        // it is found to hold next is new, whatever it repeats.
        if added.is_empty() && !starts_over {
            return Ok(());
        }
        let periods = crate::history_store::zone_periods(connection)?;
        let host_zone = self.host_zone.as_deref().filter(|zone| !zone.is_empty());
        let epoch_id = open_epoch_of(connection, target.row)?;
        let read = self.record_read(write, endpoint, &log, generation)?;
        if added.is_empty() {
            return Ok(());
        }
        connection.execute(
            "INSERT INTO device_log_segment
               (read_id, endpoint_id, log_name, generation, byte_offset, bytes, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                read,
                endpoint,
                log,
                generation,
                sql_int(from as u64),
                added,
                write.rev(),
            ],
        )?;
        let reading = Reading {
            connection,
            epoch_id,
            music_root: &target.music_root,
            changed_objects: &self.inventory.changed_objects,
            listener: target.listener,
            log_clock: target.log_clock.unwrap_or(derive::LogClock::Local),
            read_at_ms: self.read_at_ms,
            previous_ms: before.read_ms,
            first_seen: !before.logs.is_empty() && !before.logs.contains(&log),
            host_zone,
            periods: &periods,
        };
        let besides = texts_besides(connection, endpoint, &log, generation)?;
        let (new, copies) = reading.new_lines(&self.lines, from as u64, &besides)?;
        done.copies = copies;
        let mut observations = BTreeSet::new();
        for one in new {
            let possible_repeat = one.held_before || one.uncertain;
            observations.insert(self.store_line(
                write,
                &Stored {
                    log: &log,
                    endpoint,
                    read,
                    generation,
                    order: one.order,
                    listener: target.listener,
                    lifetime: one.resolved.lifetime,
                    possible_repeat,
                },
                one.line,
            )?);
            done.lines += 1;
            done.matched += u64::from(one.resolved.lifetime.is_some());
            done.possible_repeats += u64::from(possible_repeat);
        }
        crate::history_store::rederive(write, &observations, PlayRule::CURRENT)?;
        let batch: Vec<i64> = observations.into_iter().collect();
        crate::delivery_store::reconcile_late_listens(write, &batch, PlayRule::CURRENT)?;
        Ok(())
    }

    fn store_line(
        &self,
        write: &Write<'_>,
        stored: &Stored<'_>,
        line: &PlayLine,
    ) -> Result<i64, Error> {
        let connection = write.connection();
        let payload = serde_json::json!({
            "log": stored.log,
            "generation": stored.generation,
            "offset": line.offset,
            "line": line.text,
            "hostZone": self.host_zone,
        })
        .to_string();
        // What the player's own clock showed, which needs no zone.
        let local = line
            .ended_wall_s
            .and_then(|wall_s| wall_s.checked_mul(1000))
            .and_then(|ms| derive::local_time(ms, "Etc/UTC"));
        connection
            .prepare_cached(
                "INSERT INTO history_observation
                   (endpoint_id, source_key, kind, source_item_id, listener_id,
                    captured_at_utc_ms, received_at_utc_ms, zone_basis, local_date, local_hour,
                    payload_json, rev)
                 VALUES (?1, ?2, 'device_log', ?3, ?4, ?5, ?6, 'none', ?7, ?8, ?9, ?10)",
            )?
            .execute(rusqlite::params![
                stored.endpoint,
                source_key(stored.log, stored.generation, line.offset),
                stored.lifetime.map(|one| one.item),
                stored.listener,
                self.read_at_ms,
                write.now_ms(),
                local.map(|local| local.date),
                local.map(|local| local.hour),
                payload,
                write.rev(),
            ])?;
        let observation = connection.last_insert_rowid();
        connection
            .prepare_cached(
                "INSERT INTO observation_device_log
                   (observation_id, read_id, log_name, generation, byte_offset, line_order,
                    device_ended_at, position_ms, track_length_ms, device_path,
                    sync_object_id, possible_repeat, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            )?
            .execute(rusqlite::params![
                observation,
                stored.read,
                stored.log,
                stored.generation,
                sql_int(line.offset),
                sql_int(stored.order),
                line.ended_wall_s,
                line.position_ms,
                line.length_ms,
                line.path,
                stored.lifetime.map(|one| one.object),
                stored.possible_repeat,
                write.rev(),
            ])?;
        Ok(observation)
    }
}

fn to_ingest(
    read: &DeviceLogRead<'_>,
    driver: &dyn DeviceDriver,
    inventory: &DeviceLogInventory,
    read_at_ms: i64,
) -> ToIngest {
    let whole = whole_lines(read.bytes);
    ToIngest {
        inventory: inventory.clone(),
        target: read.target,
        log: read.log.to_owned(),
        raw: read.bytes.to_vec(),
        whole: whole.to_vec(),
        file_hash: blake3::hash(read.bytes),
        file_bytes: read.bytes.len() as u64,
        lines: driver.play_lines(read.log, whole),
        host: read.host,
        clock: read.clock,
        host_zone: read.host_zone.map(str::to_owned),
        read_at_ms,
    }
}

/// Where one line is kept.
struct Stored<'a> {
    /// The log it is of, which may have had another name than it has now.
    log: &'a str,
    endpoint: i64,
    read: i64,
    generation: i64,
    order: u64,
    listener: i64,
    lifetime: Option<Lifetime>,
    possible_repeat: bool,
}

fn sql_int(number: u64) -> i64 {
    i64::try_from(number).unwrap_or(i64::MAX)
}

/// The plays `devices.plays` lists of the target `?1` (both play-log lines and
/// counter-derived plays), with what is known of sending each to the endpoint
/// `?2`. A track that was skipped, by the position it reached, is no play and
/// is left out.
const PLAYS: &str = "FROM sync_target t
    JOIN history_observation o ON o.endpoint_id = t.endpoint_id AND o.kind = 'device_log'
    LEFT JOIN observation_device_log d ON d.observation_id = o.id
    LEFT JOIN device_log_read r ON r.id = d.read_id
    LEFT JOIN observation_device_counter c ON c.observation_id = o.id
    LEFT JOIN device_counter_read cr ON cr.id = c.read_id
    LEFT JOIN sync_object held ON held.id = coalesce(d.sync_object_id, c.sync_object_id)
    LEFT JOIN play_event_observation peo ON peo.observation_id = o.id
    LEFT JOIN play_event pe ON pe.id = peo.play_event_id
    LEFT JOIN play_event_observation ppeo
      ON ppeo.play_event_id = pe.id AND ppeo.role = 'primary'
    LEFT JOIN history_observation po ON po.id = ppeo.observation_id
    LEFT JOIN observation_device_log pd ON pd.observation_id = po.id
    LEFT JOIN device_log_read pr ON pr.id = pd.read_id
    LEFT JOIN sync_target pt
      ON pt.endpoint_id = po.endpoint_id AND pt.setup <> 'forgotten'
    LEFT JOIN entity_successor s_heard
      ON s_heard.entity_id = coalesce(pe.appearance_id, held.appearance_id)
    LEFT JOIN track_appearance ta
      ON ta.id = coalesce(s_heard.successor_id, pe.appearance_id, held.appearance_id)
    LEFT JOIN recording rec ON rec.id = coalesce(pe.recording_id, ta.recording_id)
    LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
    LEFT JOIN release rel ON rel.id = coalesce(srel.successor_id, ta.release_id)
    LEFT JOIN picture pic ON pic.id = rel.display_picture_id
    LEFT JOIN artist_credit ac
      ON ac.id = coalesce(ta.display_artist_credit_id, rec.display_artist_credit_id)
    LEFT JOIN history_delivery del ON del.id = (
      SELECT sent.id FROM history_delivery sent
      WHERE sent.endpoint_id = ?2
        AND (
          sent.observation_id = o.id
          OR (pe.id IS NOT NULL AND EXISTS (
            SELECT 1 FROM play_event_observation mine
            WHERE mine.play_event_id = pe.id
              AND mine.observation_id = sent.observation_id
          ))
        )
      ORDER BY sent.state = 'withdrawn', sent.id LIMIT 1)
    WHERE t.public_id = ?1
      AND (d.observation_id IS NOT NULL OR c.observation_id IS NOT NULL)
      AND (pe.id IS NULL OR pe.counts = 1 OR coalesce(d.possible_repeat, 0) = 1)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClockState {
    Ok,
    Wrong,
    Uncheckable,
}

/// What is asked of one row of [`PLAYS`] to say what became of it.
struct Sent {
    matched: bool,
    at_ms: Option<i64>,
    clock_state: ClockState,
    scrobbles: bool,
    state: Option<String>,
    excluded: bool,
}

const SENT: &str = concat!(
    "coalesce(d.sync_object_id, c.sync_object_id) IS NOT NULL AND pe.recording_id IS NOT NULL,
    CASE WHEN pe.clock_basis = 'device_wall' THEN pe.event_at_utc_ms END,
    CASE WHEN pe.id IS NOT NULL THEN pr.device_clock_ms ELSE r.device_clock_ms END,
    CASE WHEN pe.id IS NOT NULL THEN pr.host_clock_ms ELSE r.host_clock_ms END,
    CASE WHEN pe.id IS NOT NULL
         THEN coalesce(pr.host_zone, json_extract(po.payload_json, '$.hostZone'))
         ELSE coalesce(r.host_zone, json_extract(o.payload_json, '$.hostZone')) END,
    CASE WHEN pe.id IS NOT NULL
         THEN coalesce(pt.log_clock, ",
    crate::history_store::forgotten_log_clock_sql!("po.endpoint_id"),
    ", 'local')
         ELSE coalesce(t.log_clock, 'local') END,
    coalesce(po.listener_id, o.listener_id),
    CASE WHEN pe.id IS NOT NULL
         THEN coalesce(pt.scrobble_plays AND pt.read_plays AND pt.setup = 'ready', 0)
         ELSE t.scrobble_plays AND t.read_plays AND t.setup = 'ready' END,
    del.state, coalesce(d.possible_repeat, 0), coalesce(pe.excluded, 0)"
);

fn sent(row: &rusqlite::Row<'_>, at: usize, periods: &[ZonePeriod]) -> rusqlite::Result<Sent> {
    let device_ms: Option<i64> = row.get(at + 2)?;
    let host_ms: Option<i64> = row.get(at + 3)?;
    let host_zone: Option<String> = row.get(at + 4)?;
    let log_clock: String = row.get(at + 5)?;
    let listener: i64 = row.get(at + 6)?;
    let log_clock = derive::LogClock::parse(&log_clock).unwrap_or(derive::LogClock::Local);
    let clock_state = match device_ms.zip(host_ms) {
        None => ClockState::Ok,
        Some((device_ms, host_ms)) => match derive::clock_agrees(
            ritornel_domain::key::ListenerKey::from_raw(listener),
            log_clock,
            device_ms,
            host_ms,
            host_zone.as_deref(),
            periods,
        ) {
            Some(true) => ClockState::Ok,
            Some(false) => ClockState::Wrong,
            None => ClockState::Uncheckable,
        },
    };
    let possible_repeat: bool = row.get(at + 9)?;
    Ok(Sent {
        matched: row.get::<_, Option<bool>>(at)?.unwrap_or(false),
        at_ms: row
            .get::<_, Option<i64>>(at + 1)?
            .filter(|_| !possible_repeat),
        clock_state,
        scrobbles: row.get(at + 7)?,
        state: row.get(at + 8)?,
        excluded: row.get(at + 10)?,
    })
}

impl Sent {
    fn delivery(&self, sending: Option<SendingTo>, now_ms: i64) -> SyncDeviceDelivery {
        let not = |why| SyncDeviceDelivery::NotSent { why };
        match self.state.as_deref() {
            // It is withdrawn when its turn comes.
            Some("pending") if self.excluded => return SyncDeviceDelivery::Withdrawn,
            Some("pending") => return SyncDeviceDelivery::Pending,
            Some("sending") => return SyncDeviceDelivery::Sending,
            Some("accepted") => return SyncDeviceDelivery::Accepted,
            Some("ignored") => return SyncDeviceDelivery::Ignored,
            Some("refused") => return SyncDeviceDelivery::Refused,
            Some("unknown") => return SyncDeviceDelivery::Unknown,
            Some("withdrawn") => return SyncDeviceDelivery::Withdrawn,
            _ => {}
        }
        if !self.matched {
            return not(SyncDeviceNotSent::Unmatched);
        }
        let Some(at) = self.at_ms else {
            return not(SyncDeviceNotSent::Undated);
        };
        match self.clock_state {
            ClockState::Ok => {}
            ClockState::Wrong => return not(SyncDeviceNotSent::ClockWrong),
            ClockState::Uncheckable => return not(SyncDeviceNotSent::Undated),
        }
        match sending {
            Some(sending) if self.scrobbles && at >= sending.from_ms => {}
            _ => return not(SyncDeviceNotSent::ScrobblingOff),
        }
        if at < now_ms - SEND_WITHIN_MS {
            return not(SyncDeviceNotSent::TooOld);
        }
        if self.excluded {
            return SyncDeviceDelivery::Withdrawn;
        }
        // Recorded the next time deliveries are planned.
        SyncDeviceDelivery::Pending
    }
}

impl crate::History<'_> {
    /// Takes in one read of a log of `read.target`, whose lines `driver`
    /// reads: archives what is new of it, keeps each new line as an
    /// observation and derives its play, in one transaction. What was read
    /// before adds nothing. A device that is not set up, or whose plays are
    /// not read, is refused, and nothing is written. The inventory must be
    /// from the same read as the log.
    pub fn ingest_device_log(
        &self,
        read: &DeviceLogRead<'_>,
        driver: &dyn DeviceDriver,
        inventory: &DeviceLogInventory,
    ) -> Result<DeviceLogIngested, Error> {
        let done = self.ingest_device_logs(std::slice::from_ref(read), driver, inventory)?;
        Ok(done.into_iter().next().unwrap_or_default())
    }

    /// As [`ingest_device_log`](Self::ingest_device_log), of every log of one
    /// player, read at one attach: all of them in one transaction, each line
    /// new since the read before this one. Returns what each brought in.
    pub fn ingest_device_logs(
        &self,
        reads: &[DeviceLogRead<'_>],
        driver: &dyn DeviceDriver,
        inventory: &DeviceLogInventory,
    ) -> Result<Vec<DeviceLogIngested>, Error> {
        // Refused before anything is worked out, and again in the write.
        for read in reads {
            let target = read.target;
            if !self
                .read(move |connection| target_of(connection, target))?
                .read
            {
                return Err(Error::Invalid("the device's plays are not read"));
            }
        }
        if reads.is_empty() {
            return Ok(Vec::new());
        }
        let read_at_ms = self.clock_now_ms();
        let to_ingest: Vec<ToIngest> = reads
            .iter()
            .map(|read| to_ingest(read, driver, inventory, read_at_ms))
            .collect();
        let written = self.write(
            WriteRequest {
                method: INGEST_METHOD,
                command: None,
                client: None,
            },
            move |write| {
                let mut before = None;
                let mut all = Vec::new();
                for one in &to_ingest {
                    let done = one.store(write, &mut before)?;
                    all.push((done.lines, done.matched, done.possible_repeats, done.copies));
                }
                for one in &to_ingest {
                    one.store_empty(write)?;
                }
                Ok(serde_json::to_string(&all)?)
            },
        )?;
        let all: Vec<(u64, u64, u64, u64)> = serde_json::from_str(&written.result_json)?;
        Ok(all
            .into_iter()
            .map(
                |(lines, matched, possible_repeats, copies)| DeviceLogIngested {
                    lines,
                    matched,
                    possible_repeats,
                    copies,
                },
            )
            .collect())
    }

    /// Archives the raw bytes of a log at epoch start (`set_up` /
    /// `begin_again`) with zero observations, regardless of `read_plays`, so
    /// pre-existing bytes (including an unterminated trailing line) cannot
    /// match or leak in as plays afterward.
    pub fn baseline_device_log(&self, read: &DeviceLogRead<'_>) -> Result<(), Error> {
        let to_ingest = ToIngest {
            inventory: DeviceLogInventory::default(),
            target: read.target,
            log: read.log.to_owned(),
            raw: read.bytes.to_vec(),
            whole: Vec::new(),
            file_hash: blake3::hash(read.bytes),
            file_bytes: read.bytes.len() as u64,
            lines: Vec::new(),
            host: read.host,
            clock: read.clock,
            host_zone: read.host_zone.map(str::to_owned),
            read_at_ms: self.clock_now_ms(),
        };
        self.write(
            WriteRequest {
                method: INGEST_METHOD,
                command: None,
                client: None,
            },
            move |write| {
                to_ingest.store_baseline(write)?;
                Ok(String::new())
            },
        )?;
        Ok(())
    }

    /// When a player's plays must next be read by for what was played right
    /// after the last read to be sent still. `None` where its plays are not
    /// sent, or it was never read.
    pub fn device_connect_by(&self, target: Id) -> Result<Option<i64>, Error> {
        self.read(move |connection| {
            let read: Option<Option<i64>> = connection
                .query_row(
                    "SELECT last_read_at_ms FROM sync_target
                     WHERE public_id = ?1 AND setup = 'ready' AND read_plays = 1
                       AND scrobble_plays = 1 AND endpoint_id IS NOT NULL",
                    [target.as_bytes()],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(read
                .flatten()
                .map(|read| read.saturating_add(SEND_WITHIN_MS)))
        })
    }

    /// The plays read from a player, newest first, at most `limit` from
    /// `offset`, and how many there are. `sending` is the account they are
    /// sent to, where its scrobbling is on.
    pub fn device_plays(
        &self,
        target: Id,
        sending: Option<SendingTo>,
        offset: u64,
        limit: u64,
    ) -> Result<(u64, Vec<SyncDevicePlay>), Error> {
        let now_ms = self.clock_now_ms();
        self.read_snapshot(move |connection| {
            // Told from one whose log holds nothing.
            target_of(connection, target)?;
            let endpoint = account_endpoint(connection, sending)?;
            let periods = crate::history_store::zone_periods(connection)?;
            let total: i64 = connection.query_row(
                &format!("SELECT count(*) {PLAYS}"),
                (target.as_bytes(), endpoint),
                |row| row.get(0),
            )?;
            let mut statement = connection.prepare(&format!(
                "SELECT {SENT}, ta.public_id, coalesce(ta.display_title, rec.display_title),
                        ac.display_text, coalesce(d.device_path, c.object_key), pic.public_id,
                        coalesce(pe.not_before_ms, c.not_before_ms),
                        coalesce(pe.not_after_ms, c.not_after_ms)
                 {PLAYS}
                 ORDER BY coalesce(pe.event_at_utc_ms, r.read_at_ms, cr.read_at_ms) DESC,
                          coalesce(d.generation, 0) DESC,
                          coalesce(d.byte_offset, c.play_ordinal, 0) DESC,
                          o.id DESC
                 LIMIT ?3 OFFSET ?4"
            ))?;
            let id = |row: &rusqlite::Row<'_>, at| -> rusqlite::Result<Option<Id>> {
                Ok(row.get::<_, Option<[u8; 16]>>(at)?.map(Id::from_bytes))
            };
            let rows = statement.query_map(
                (target.as_bytes(), endpoint, sql_int(limit), sql_int(offset)),
                |row| {
                    let sent = sent(row, 0, &periods)?;
                    let appearance = id(row, 11)?;
                    let not_before_ms: Option<i64> = row.get(16)?;
                    let not_after_ms: Option<i64> = row.get(17)?;
                    Ok(SyncDevicePlay {
                        appearance_id: appearance,
                        title: row.get(12)?,
                        artist: row.get(13)?,
                        path: match appearance {
                            Some(_) => None,
                            None => Some(row.get(14)?),
                        },
                        art_id: id(row, 15)?,
                        at_ms: sent.at_ms,
                        not_before_ms: sent.at_ms.is_none().then_some(not_before_ms).flatten(),
                        not_after_ms: sent.at_ms.is_none().then_some(not_after_ms).flatten(),
                        delivery: sent.delivery(sending, now_ms),
                    })
                },
            )?;
            Ok((
                u64::try_from(total).unwrap_or(0),
                rows.collect::<Result<_, _>>()?,
            ))
        })
    }

    /// The plays read from a player, counted by what became of each.
    pub fn device_play_counts(
        &self,
        target: Id,
        sending: Option<SendingTo>,
    ) -> Result<SyncDevicePlayCounts, Error> {
        let now_ms = self.clock_now_ms();
        self.read_snapshot(move |connection| {
            let endpoint = account_endpoint(connection, sending)?;
            let periods = crate::history_store::zone_periods(connection)?;
            let last_read_ms: Option<i64> = connection
                .query_row(
                    "SELECT last_read_at_ms FROM sync_target WHERE public_id = ?1",
                    [target.as_bytes()],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or(Error::NotFound("no such device"))?;
            let mut statement = connection.prepare(&format!("SELECT {SENT} {PLAYS}"))?;
            let rows =
                statement.query_map((target.as_bytes(), endpoint), |row| sent(row, 0, &periods))?;
            let mut counts = SyncDevicePlayCounts {
                last_read_ms,
                count: 0,
                deliveries: Vec::new(),
            };
            for row in rows {
                let delivery = row?.delivery(sending, now_ms);
                counts.count += 1;
                match counts
                    .deliveries
                    .iter_mut()
                    .find(|one| one.delivery == delivery)
                {
                    Some(one) => one.count += 1,
                    None => counts
                        .deliveries
                        .push(SyncDeviceDeliveryCount { delivery, count: 1 }),
                }
            }
            counts
                .deliveries
                .sort_by_key(|one| std::cmp::Reverse(one.count));
            Ok(counts)
        })
    }
}

/// The endpoint of the account plays are sent to, or no endpoint's row.
fn account_endpoint(connection: &Connection, sending: Option<SendingTo>) -> Result<i64, Error> {
    let Some(sending) = sending else {
        return Ok(0);
    };
    connection
        .query_row(
            "SELECT endpoint_id FROM service_account WHERE public_id = ?1",
            [sending.account.as_bytes()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound("no such service account"))
}

#[cfg(test)]
mod tests {
    use super::under_music_root;

    #[test]
    fn a_path_is_put_under_the_music_root_as_it_is_set() {
        for (path, root, under) in [
            ("music/A/b.mp3", "Music", "Music/A/b.mp3"),
            ("Music/A/b.mp3", "Music", "Music/A/b.mp3"),
            ("sd/MUSIC/A/b.mp3", "SD/Music", "SD/Music/A/b.mp3"),
            ("MUSIC/A/b.mp3", "SD/Music", "MUSIC/A/b.mp3"),
            ("m\u{fc}sik/a.mp3", "M\u{dc}SIK", "M\u{dc}SIK/a.mp3"),
            ("a/B.mp3", "", "a/B.mp3"),
            ("music", "Music", "music"),
        ] {
            assert_eq!(under_music_root(path, root), under, "{path}");
        }
    }
}
