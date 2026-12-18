//! Play counters and device ratings read from counter-based players (such as
//! Microsoft Zune over MTPZ): archived verbatim as immutable snapshots, with
//! counter deltas recorded as undated observations and heart transitions mapped
//! to `listener_rating` loves. See "Device counters" in
//! docs/internals/history.md.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU16;

use ritornel_domain::history::PlayRule;
use ritornel_store::{InvalidationSet, SelectSpec, WriteScope};
use rusqlite::{Connection, OptionalExtension, params};

use crate::library_store::Write;
use crate::{Error, Id, WriteRequest};
use ritornel_store::history_record::{CounterRecord, RECORD_VERSION};

/// What a write that takes in a device's counters is called. It marks `STATS`
/// when plays change and `RATINGS` when loves do, each on its own.
pub(crate) const COUNTER_INGEST_METHOD: &str = "history.deviceCounters";

/// Maximum play-count delta for a single object in one read that will be
/// expanded into immutable `history_observation` rows. A corrupt counter jump
/// above this threshold still archives the raw snapshot verbatim so the new
/// baseline is recorded, but emits zero phantom plays.
pub const MAX_PLAUSIBLE_DELTA: u32 = 2_000;

/// One object's usage counters read from a counter-based player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterEntry {
    /// Persistent device object key as stored in `device_object.object_key`.
    pub object_key: String,
    /// Cumulative play count reported by the device.
    pub play_count: u32,
    /// Raw device rating value, archived verbatim in `device_counter_snapshot`.
    pub rating: u16,
}

/// One read of a counter-based player's usage properties.
#[derive(Debug, Clone)]
pub struct DeviceCounterRead<'a> {
    /// The player target.
    pub target: Id,
    /// The server that read it.
    pub host: Id,
    /// Usage counters observed for present managed objects.
    pub entries: &'a [CounterEntry],
    /// Non-zero raw `CounterEntry::rating` value that represents a heart/love
    /// for this driver, or `None` when the driver has no binary heart mapping
    /// (raw ratings are still archived verbatim in `device_counter_snapshot`).
    pub heart_rating: Option<NonZeroU16>,
    /// The sync run that read these counters, when its preflight triggered the
    /// read.
    pub run: Option<Id>,
}

/// What taking in a counter read brought into the library.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeviceCounterIngested {
    /// Undated play observations created from play-count deltas.
    pub plays: u64,
    /// Love transitions written to `listener_rating`.
    pub loves: u64,
    /// Managed objects whose play-count delta exceeded `MAX_PLAUSIBLE_DELTA`
    /// and was archived verbatim without expanding phantom plays.
    pub implausible_deltas: u64,
}

/// The most recent counter state recorded for one object on a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatestCounter {
    /// Cumulative play count.
    pub play_count: u32,
    /// Raw device rating value.
    pub rating: u16,
}

struct Target {
    row: i64,
    name: String,
    endpoint: Option<i64>,
    listener: i64,
    read: bool,
}

fn target_of(connection: &Connection, target: Id) -> Result<Target, Error> {
    connection
        .query_row(
            "SELECT id, name, endpoint_id,
                    coalesce(listener_id, (SELECT min(id) FROM listener)),
                    setup = 'ready' AND read_plays = 1
             FROM device WHERE public_uuid = ?1",
            [target.as_bytes()],
            |row| {
                Ok(Target {
                    row: row.get(0)?,
                    name: row.get(1)?,
                    endpoint: row.get(2)?,
                    listener: row.get(3)?,
                    read: row.get(4)?,
                })
            },
        )
        .optional()?
        .ok_or(Error::NotFound("no such device"))
}

/// Ensures a counter-based target has a `history_endpoint`, creating a new
/// `device_counter` endpoint if none exists yet. A counter-based player
/// keeps no play log, so its target's `log_clock` is left `NULL`, as the
/// endpoint's kind requires.
pub(crate) fn ensure_counter_endpoint(
    write: &Write<'_>,
    target_row: i64,
    name: &str,
) -> Result<i64, Error> {
    let connection = write.connection();
    let existing: Option<i64> = connection
        .query_row(
            "SELECT endpoint_id FROM device WHERE id = ?1",
            [target_row],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    if let Some(endpoint) = existing {
        return Ok(endpoint);
    }
    connection.execute(
        "INSERT INTO history_endpoint (public_uuid, kind, name, rev)
         VALUES (?1, 'device_counter', ?2, ?3)",
        (write.new_id()?.as_bytes(), name, write.rev()),
    )?;
    let endpoint = connection.last_insert_rowid();
    connection.execute(
        "UPDATE device SET endpoint_id = ?2, log_clock = NULL, rev = ?3 WHERE id = ?1",
        (target_row, endpoint, write.rev()),
    )?;
    Ok(endpoint)
}

/// Records an initial `'written'` snapshot in `device_counter_snapshot` when an
/// object is written to a counter-based player (`Add` or `Replace`).
///
/// While `read_plays` is off and the target has never had a `history_endpoint`,
/// neither adds nor replaces create an endpoint or seed snapshots, so untouched
/// and replaced tracks behave identically if play import is enabled later. Once
/// `read_plays` is on or an endpoint already exists, every `Add` and `Replace`
/// seeds its `'written'` baseline. That is `carry`, the live counters the new
/// object was written with, so already-recorded plays are never double-counted.
/// A replace completed while `read_plays` is off takes the replaced object's last
/// recorded counters and observation time instead, because `carry` then includes
/// plays and hearts no read has recorded yet. It keeps `carry` if that already
/// shows a counter reset or an implausible jump since the last recorded count.
pub fn seed_written_snapshot(
    write: &Write<'_>,
    target_row: i64,
    sync_object_id: i64,
    object_key: &str,
    at_ms: i64,
    carry: Option<(u32, u16)>,
) -> Result<(), Error> {
    let connection = write.connection();
    let (name, endpoint, read_plays): (String, Option<i64>, bool) = connection.query_row(
        "SELECT name, endpoint_id, read_plays FROM device WHERE id = ?1",
        [target_row],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if endpoint.is_none() && !read_plays {
        return Ok(());
    }
    let endpoint = ensure_counter_endpoint(write, target_row, &name)?;
    let recorded = if read_plays {
        None
    } else {
        recorded_baseline(connection, endpoint, sync_object_id)?.filter(|base| {
            carry.is_none_or(|(plays, _)| {
                plays >= base.play_count
                    && plays.saturating_sub(base.play_count) <= MAX_PLAUSIBLE_DELTA
            })
        })
    };
    let baseline = recorded.unwrap_or_else(|| {
        let (play_count, rating) = carry.unwrap_or((0, 0));
        PreviousSnapshot {
            play_count,
            rating,
            at_ms,
        }
    });
    connection.execute(
        "INSERT INTO device_counter_snapshot
           (endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms, play_count,
             raw_device_rating, rev)
         VALUES (?1, NULL, ?2, ?3, 'written', ?4, ?5, ?6, ?7)",
        params![
            endpoint,
            sync_object_id,
            object_key,
            baseline.at_ms,
            i64::from(baseline.play_count),
            i64::from(baseline.rating),
            write.rev(),
        ],
    )?;
    Ok(())
}

ritornel_store::sql_row! {
    /// The object a replace took over from.
    struct ReplacedObject {
        id: i64 = "prev.id",
        epoch_id: i64 = "prev.epoch_id",
        object_key: String = "prev.object_key",
        written_at_ms: i64 = "prev.written_at_ms",
        last_observed_at_ms: Option<i64> = "prev.last_observed_at_ms",
    }
}

/// What the next read would have compared the object `object_id` replaces
/// with: its last recorded counters, or zero since it was first written, as of
/// when it was last observed. `None` when `object_id` replaces no object that
/// ended as `'replaced'`: a cut-off replace leaves the old copy live, and that
/// copy still records its own plays.
fn recorded_baseline(
    connection: &Connection,
    endpoint: i64,
    object_id: i64,
) -> Result<Option<PreviousSnapshot>, Error> {
    let Some(prev) = ReplacedObject::query_optional(
        connection,
        "FROM device_object cur
         JOIN device_object prev ON prev.id = cur.replaces_object_id
         WHERE cur.id = ?1 AND prev.end_reason = 'replaced'",
        [object_id],
    )?
    else {
        return Ok(None);
    };
    let key = &prev.object_key;
    let mut baseline = match previous_snapshot(connection, endpoint, prev.epoch_id, key, prev.id)? {
        Some(snapshot) => snapshot,
        None => PreviousSnapshot {
            play_count: 0,
            rating: 0,
            at_ms: earliest_written_at_ms(
                connection,
                prev.epoch_id,
                key,
                prev.id,
                prev.written_at_ms,
            )?,
        },
    };
    baseline.at_ms = baseline
        .at_ms
        .max(prev.last_observed_at_ms.unwrap_or(i64::MIN));
    Ok(Some(baseline))
}

/// Unique key for one counter-derived play observation.
fn source_key(read_id: i64, object_key: &str, play_ordinal: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(8 + 8 + object_key.len() + 1 + 4);
    key.extend_from_slice(b"counter\0");
    key.extend_from_slice(&read_id.to_be_bytes());
    key.extend_from_slice(object_key.as_bytes());
    key.push(0);
    key.extend_from_slice(&play_ordinal.to_be_bytes());
    key
}

#[derive(Debug, Clone, Copy)]
struct PreviousSnapshot {
    play_count: u32,
    rating: u16,
    at_ms: i64,
}

const OBJECT_LINEAGE_CTE: &str = "WITH RECURSIVE lineage(id) AS (
  SELECT ?3
  UNION ALL
  SELECT prev.id FROM device_object cur
  JOIN lineage l ON cur.id = l.id
  JOIN device_object prev ON prev.id = cur.replaces_object_id
  WHERE prev.epoch_id = ?1 AND prev.object_key = ?2 AND prev.end_reason = 'replaced'
)";

fn previous_snapshot(
    connection: &Connection,
    endpoint_id: i64,
    epoch_id: i64,
    object_key: &str,
    live_object_id: i64,
) -> Result<Option<PreviousSnapshot>, Error> {
    connection
        .prepare_cached(&format!(
            "{OBJECT_LINEAGE_CTE}
             SELECT s.play_count, s.raw_device_rating, s.taken_at_ms FROM device_counter_snapshot s
             JOIN lineage l ON l.id = s.device_object_id
             WHERE s.endpoint_id = ?4 AND s.object_key = ?2
             ORDER BY s.id DESC LIMIT 1"
        ))?
        .query_row((epoch_id, object_key, live_object_id, endpoint_id), |row| {
            Ok(PreviousSnapshot {
                play_count: u32::try_from(row.get::<_, i64>(0)?).unwrap_or(u32::MAX),
                rating: u16::try_from(row.get::<_, i64>(1)?).unwrap_or(u16::MAX),
                at_ms: row.get(2)?,
            })
        })
        .optional()
        .map_err(Error::from)
}

/// Whether `live_object_id`'s replacement lineage within `epoch_id` is already
/// covered by another copy — either an ancestor that is still live or already
/// has a `'read'` snapshot, or a sibling branch descending from a shared
/// ancestor that takes priority over `live_object_id` (a same-key continuation
/// of the shared ancestor beats a replacement key; ties break by lower
/// `device_object.id`) and is still live or already has a `'read'` snapshot.
///
/// When true and this copy has no prior snapshot of its own, it baselines at
/// its current counters without emitting plays or heart transitions so carried
/// history is never counted twice.
fn predecessor_already_covered(
    connection: &Connection,
    endpoint_id: i64,
    epoch_id: i64,
    live_object_id: i64,
    object_key: &str,
) -> Result<bool, Error> {
    connection
        .prepare_cached(
            "WITH RECURSIVE
               self_chain(id) AS (
                 SELECT ?3
                 UNION ALL
                 SELECT prev.id FROM device_object cur
                 JOIN self_chain c ON cur.id = c.id
                 JOIN device_object prev ON prev.id = cur.replaces_object_id
                 WHERE prev.epoch_id = ?2 AND prev.id < cur.id
               ),
               ancestors(id, object_key, ended_at_ms) AS (
                 SELECT o.id, o.object_key, o.ended_at_ms
                 FROM device_object o
                 JOIN self_chain c ON o.id = c.id
                 WHERE o.id <> ?3
               ),
               branches(id, root_key, object_key, ended_at_ms) AS (
                 SELECT child.id, a.object_key, child.object_key, child.ended_at_ms
                 FROM device_object child
                 JOIN ancestors a ON child.replaces_object_id = a.id
                 WHERE child.epoch_id = ?2
                   AND child.id > a.id
                   AND child.id NOT IN (SELECT id FROM self_chain)
                 UNION ALL
                 SELECT next.id, b.root_key, next.object_key, next.ended_at_ms
                 FROM device_object next
                 JOIN branches b ON next.replaces_object_id = b.id
                 WHERE next.epoch_id = ?2
                   AND next.id > b.id
                   AND next.id NOT IN (SELECT id FROM self_chain)
               )
             SELECT EXISTS (
               SELECT 1 FROM ancestors a
               WHERE a.ended_at_ms IS NULL
                  OR EXISTS (
                    SELECT 1 FROM device_counter_snapshot s
                    WHERE s.endpoint_id = ?1
                      AND s.device_object_id = a.id
                      AND s.kind = 'read'
                  )
             ) OR EXISTS (
               SELECT 1 FROM branches b
               WHERE (
                 (b.object_key = b.root_key AND ?4 <> b.root_key)
                 OR ((b.object_key = b.root_key) = (?4 = b.root_key) AND b.id < ?3)
               )
               AND (
                 b.ended_at_ms IS NULL
                 OR EXISTS (
                   SELECT 1 FROM device_counter_snapshot s
                   WHERE s.endpoint_id = ?1
                     AND s.device_object_id = b.id
                     AND s.kind = 'read'
                 )
               )
             )",
        )?
        .query_row((endpoint_id, epoch_id, live_object_id, object_key), |row| {
            row.get(0)
        })
        .map_err(Error::from)
}

#[derive(Debug, Clone, Copy)]
struct LiveObject {
    id: i64,
    epoch_id: i64,
    appearance_id: i64,
    source_item_id: i64,
    written_at_ms: i64,
    last_observed_at_ms: Option<i64>,
}

fn live_object(
    connection: &Connection,
    target_row: i64,
    object_key: &str,
) -> Result<Option<LiveObject>, Error> {
    connection
        .prepare_cached(
            "SELECT id, epoch_id, track_id, source_item_id, written_at_ms, last_observed_at_ms
             FROM device_object
             WHERE device_id = ?1 AND object_key = ?2 AND ended_at_ms IS NULL
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row((target_row, object_key), |row| {
            Ok(LiveObject {
                id: row.get(0)?,
                epoch_id: row.get(1)?,
                appearance_id: row.get(2)?,
                source_item_id: row.get(3)?,
                written_at_ms: row.get(4)?,
                last_observed_at_ms: row.get(5)?,
            })
        })
        .optional()
        .map_err(Error::from)
}

/// Earliest `written_at_ms` across contiguous replaced lifetimes in the
/// object's same-key replacement lineage (e.g. when a track was retagged
/// before its first counter read).
fn earliest_written_at_ms(
    connection: &Connection,
    epoch_id: i64,
    object_key: &str,
    live_object_id: i64,
    fallback: i64,
) -> Result<i64, Error> {
    let earliest: Option<i64> = connection
        .prepare_cached(&format!(
            "{OBJECT_LINEAGE_CTE}
             SELECT min(o.written_at_ms) FROM device_object o JOIN lineage l ON l.id = o.id"
        ))?
        .query_row((epoch_id, object_key, live_object_id), |row| row.get(0))?;
    Ok(earliest.unwrap_or(fallback))
}

struct ChangedEntry<'a> {
    object_key: &'a str,
    play_count: u32,
    rating: u16,
    previous: Option<PreviousSnapshot>,
    live: LiveObject,
}

struct Observed<'a> {
    endpoint: Option<i64>,
    live_ids: Vec<i64>,
    changed: Vec<ChangedEntry<'a>>,
}

struct ToIngest {
    target: Id,
    host: Id,
    entries: BTreeMap<String, (u32, u16)>,
    heart_rating: Option<NonZeroU16>,
    run: Option<Id>,
    read_at_ms: i64,
}

impl ToIngest {
    fn store(&self, write: &Write<'_>) -> Result<DeviceCounterIngested, Error> {
        let connection = write.connection();
        let target = target_of(connection, self.target)?;
        if !target.read {
            return Err(Error::Invalid("the device's plays are not read"));
        }
        let host: i64 = connection
            .query_row(
                "SELECT id FROM server WHERE public_uuid = ?1",
                [self.host.as_bytes()],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(Error::NotFound("the server that read the device counters"))?;

        let mut done = DeviceCounterIngested::default();
        let Observed {
            endpoint,
            live_ids: observed,
            changed,
        } = self.collect_observed(write, &target)?;

        if let Some(endpoint) = endpoint
            && !changed.is_empty()
        {
            // A counter decrease on any managed object signals that the player
            // reset its database; suppress love-clearing across the whole read
            // so hearted tracks that had 0 plays before the reset keep their
            // loves too.
            let device_reset = changed.iter().any(|entry| {
                entry
                    .previous
                    .is_some_and(|prev| entry.play_count < prev.play_count)
            });
            connection.execute(
                "INSERT INTO device_read (kind, endpoint_id, read_at_ms, host_server_id, rev)
                 VALUES ('device_counter', ?1, ?2, ?3, ?4)",
                params![endpoint, self.read_at_ms, host, write.rev()],
            )?;
            let read_id = connection.last_insert_rowid();
            let mut observations = BTreeSet::new();

            for entry in changed {
                let snapshot_id = self.record_snapshot(write, endpoint, read_id, &entry)?;
                self.record_deltas(
                    write,
                    &target,
                    endpoint,
                    read_id,
                    snapshot_id,
                    &entry,
                    &mut observations,
                    &mut done,
                )?;
                self.record_love_transition(
                    write,
                    &target,
                    endpoint,
                    &entry,
                    device_reset,
                    &mut done,
                )?;
            }

            if !observations.is_empty() {
                crate::history_store::rederive_new(write, &observations, PlayRule::CURRENT)?;
            }
        }

        for object_id in observed {
            connection
                .prepare_cached(
                    "UPDATE device_object
                     SET last_observed_at_ms = ?2, rev = ?3
                     WHERE id = ?1 AND ended_at_ms IS NULL
                       AND (last_observed_at_ms IS NULL OR last_observed_at_ms < ?2)",
                )?
                .execute((object_id, self.read_at_ms, write.rev()))?;
        }

        if let Some(run) = self.run
            && done.plays > 0
        {
            let updated = connection.execute(
                "UPDATE sync_run SET plays_read = plays_read + ?3, rev = ?4
                 WHERE public_uuid = ?1 AND device_id = ?2 AND ended_at_ms IS NULL",
                (
                    run.as_bytes(),
                    target.row,
                    i64::try_from(done.plays).unwrap_or(i64::MAX),
                    write.rev(),
                ),
            )?;
            if updated != 1 {
                return Err(Error::Invalid("the counters' sync run is not open"));
            }
        }

        connection.execute(
            "UPDATE device SET last_read_at_ms = ?2, rev = ?3 WHERE id = ?1",
            (target.row, self.read_at_ms, write.rev()),
        )?;
        if done.loves > 0 {
            write.touch(InvalidationSet::RATINGS);
        }
        Ok(done)
    }

    /// Resolves the target's endpoint, collects every live managed `device_object`
    /// observed in this read (ignoring unmanaged device objects), and separates
    /// those whose `(play_count, rating)` changed or have no prior snapshot.
    fn collect_observed<'a>(
        &'a self,
        write: &Write<'_>,
        target: &Target,
    ) -> Result<Observed<'a>, Error> {
        let connection = write.connection();
        let mut live_entries = Vec::new();
        for (object_key, &(play_count, rating)) in &self.entries {
            if object_key.is_empty() {
                continue;
            }
            let Some(live) = live_object(connection, target.row, object_key)? else {
                continue;
            };
            live_entries.push((object_key.as_str(), play_count, rating, live));
        }
        let live_ids: Vec<i64> = live_entries.iter().map(|(_, _, _, live)| live.id).collect();
        let endpoint = match target.endpoint {
            Some(endpoint) => Some(endpoint),
            None if live_entries.is_empty() => None,
            None => Some(ensure_counter_endpoint(write, target.row, &target.name)?),
        };
        let Some(endpoint) = endpoint else {
            return Ok(Observed {
                endpoint: None,
                live_ids,
                changed: Vec::new(),
            });
        };
        let mut changed = Vec::new();
        for (object_key, play_count, rating, live) in live_entries {
            let stored =
                previous_snapshot(connection, endpoint, live.epoch_id, object_key, live.id)?;
            if stored.is_some_and(|prev| prev.play_count == play_count && prev.rating == rating) {
                continue;
            }
            let previous = match stored {
                Some(prev) => Some(prev),
                None if predecessor_already_covered(
                    connection,
                    endpoint,
                    live.epoch_id,
                    live.id,
                    object_key,
                )? =>
                {
                    // Conservative baseline: when an ancestor or higher-priority
                    // sibling branch is still live or already read, record this
                    // copy's current counters without emitting plays or heart
                    // transitions so carried history is never counted twice.
                    Some(PreviousSnapshot {
                        play_count,
                        rating,
                        at_ms: self.read_at_ms,
                    })
                }
                None => None,
            };
            changed.push(ChangedEntry {
                object_key,
                play_count,
                rating,
                previous,
                live,
            });
        }
        Ok(Observed {
            endpoint: Some(endpoint),
            live_ids,
            changed,
        })
    }

    fn record_snapshot(
        &self,
        write: &Write<'_>,
        endpoint: i64,
        read_id: i64,
        entry: &ChangedEntry<'_>,
    ) -> Result<i64, Error> {
        let connection = write.connection();
        connection
            .prepare_cached(
                "INSERT INTO device_counter_snapshot
                   (endpoint_id, read_id, device_object_id, object_key, kind, taken_at_ms,
                    play_count, raw_device_rating, rev)
                 VALUES (?1, ?2, ?3, ?4, 'read', ?5, ?6, ?7, ?8)",
            )?
            .execute(params![
                endpoint,
                read_id,
                entry.live.id,
                entry.object_key,
                self.read_at_ms,
                i64::from(entry.play_count),
                i64::from(entry.rating),
                write.rev(),
            ])?;
        Ok(connection.last_insert_rowid())
    }

    #[allow(clippy::too_many_arguments)]
    fn record_deltas(
        &self,
        write: &Write<'_>,
        target: &Target,
        endpoint: i64,
        read_id: i64,
        snapshot_id: i64,
        entry: &ChangedEntry<'_>,
        observations: &mut BTreeSet<i64>,
        done: &mut DeviceCounterIngested,
    ) -> Result<(), Error> {
        let prev_count = entry.previous.map_or(0, |prev| prev.play_count);
        let delta = entry.play_count.saturating_sub(prev_count);
        if delta == 0 {
            return Ok(());
        }
        if delta > MAX_PLAUSIBLE_DELTA {
            tracing::warn!(
                target = %self.target,
                object_key = entry.object_key,
                prev_count,
                play_count = entry.play_count,
                delta,
                max = MAX_PLAUSIBLE_DELTA,
                "skipping implausible device play-count delta after archiving raw snapshot"
            );
            done.implausible_deltas += 1;
            return Ok(());
        }
        let connection = write.connection();
        let baseline_at = match entry.previous {
            Some(prev) => prev
                .at_ms
                .max(entry.live.last_observed_at_ms.unwrap_or(i64::MIN)),
            None => earliest_written_at_ms(
                connection,
                entry.live.epoch_id,
                entry.object_key,
                entry.live.id,
                entry.live.written_at_ms,
            )?
            .max(entry.live.last_observed_at_ms.unwrap_or(i64::MIN)),
        };
        let not_before_ms = baseline_at.min(self.read_at_ms);
        let not_after_ms = self.read_at_ms;
        for offset in 0..delta {
            let ordinal = prev_count.saturating_add(offset);
            let ext_key = source_key(read_id, entry.object_key, ordinal);
            let obs_id = crate::history_store::obs_uuid(connection, endpoint, &ext_key)?;
            let record = serde_json::to_string(&CounterRecord {
                device_read_id: read_id,
                device_counter_snapshot_id: snapshot_id,
                object_key: entry.object_key.to_owned(),
                play_ordinal: ordinal.into(),
                play_count: entry.play_count.into(),
                raw_device_rating: entry.rating.into(),
                not_before_at_ms: not_before_ms,
                not_after_at_ms: not_after_ms,
            })?;
            connection
                .prepare_cached(
                    "INSERT INTO history_observation
                       (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                        captured_at_ms, received_at_ms, zone_basis, device_read_id,
                        device_object_id, ingested_at_revision, record_version, record, rev)
                     VALUES (?1, ?2, ?3, 'device_counter', ?4, ?5, ?6, ?7, 'none', ?8, ?9,
                             ?10, ?11, ?12, ?10)",
                )?
                .execute(params![
                    obs_id,
                    endpoint,
                    ext_key,
                    entry.live.source_item_id,
                    target.listener,
                    self.read_at_ms,
                    write.now_ms(),
                    read_id,
                    entry.live.id,
                    write.rev(),
                    RECORD_VERSION,
                    record,
                ])?;
            let observation_id = connection.last_insert_rowid();
            observations.insert(observation_id);
            done.plays += 1;
        }
        Ok(())
    }

    fn record_love_transition(
        &self,
        write: &Write<'_>,
        target: &Target,
        endpoint: i64,
        entry: &ChangedEntry<'_>,
        device_reset: bool,
        done: &mut DeviceCounterIngested,
    ) -> Result<(), Error> {
        let Some(heart_rating) = self.heart_rating else {
            return Ok(());
        };
        let heart = heart_rating.get();
        let prev_count = entry.previous.map_or(0, |prev| prev.play_count);
        let prev_rating = entry.previous.map_or(0, |prev| prev.rating);
        let was_loved = prev_rating == heart;
        let now_loved = entry.rating == heart;
        if was_loved == now_loved {
            return Ok(());
        }
        if !now_loved {
            // A counter decrease (on this track or elsewhere on the player in
            // the same read) indicates the player reset its database; do not
            // erase existing device loves from a reset.
            if device_reset || entry.play_count < prev_count {
                return Ok(());
            }
            let cleared = clear_endpoint_loves(
                write,
                target.listener,
                target.row,
                endpoint,
                &entry.live,
                heart_rating,
                self.read_at_ms,
            )?;
            done.loves += cleared.len() as u64;
            crate::totals::sync_for_source_items(
                write.connection(),
                write.rev(),
                target.listener,
                &cleared,
            )?;
            crate::history_store::inputs_changed(write)?;
            return Ok(());
        }
        write
            .connection()
            .prepare_cached(
                "INSERT INTO listener_rating
                   (listener_id, source_item_id, kind, cleared, endpoint_id,
                    rated_at_ms, rev)
                 VALUES (?1, ?2, 'love', 0, ?3, ?4, ?5)",
            )?
            .execute(params![
                target.listener,
                entry.live.source_item_id,
                endpoint,
                self.read_at_ms,
                write.rev(),
            ])?;
        crate::totals::sync_for_source_items(
            write.connection(),
            write.rev(),
            target.listener,
            &[entry.live.source_item_id],
        )?;
        crate::history_store::inputs_changed(write)?;
        done.loves += 1;
        Ok(())
    }
}

/// Collects `live.source_item_id` plus any predecessor `source_item_id` in
/// `live`'s continuous replacement/retag history on this target and epoch
/// (same canonical `track`, stepping back only across same-key
/// retags or carried-heart replaces so independent appearances of the same
/// recording or previously removed copies are never cleared).
fn love_lineage_items(
    connection: &Connection,
    target_row: i64,
    endpoint: i64,
    live: &LiveObject,
    heart_rating: NonZeroU16,
) -> Result<BTreeSet<i64>, Error> {
    struct LineageRow {
        source_item_id: i64,
        object_key: String,
        end_reason: Option<String>,
        written_rating: Option<i64>,
    }

    let mut items = BTreeSet::new();
    items.insert(live.source_item_id);

    let canonical_appearance: Option<i64> = connection
        .prepare_cached(
            "SELECT coalesce(s.successor_id, ta.id) FROM track ta
             LEFT JOIN entity_successor s ON s.entity_id = ta.id
             WHERE ta.id = ?1",
        )?
        .query_row([live.appearance_id], |row| row.get(0))
        .optional()?;
    let Some(canonical_appearance) = canonical_appearance else {
        return Ok(items);
    };

    let mut statement = connection.prepare_cached(
        "SELECT so.source_item_id, so.object_key, so.end_reason,
                (SELECT dcs.raw_device_rating FROM device_counter_snapshot dcs
                 WHERE dcs.device_object_id = so.id
                   AND dcs.endpoint_id = ?4
                   AND dcs.kind = 'written'
                 ORDER BY dcs.id ASC LIMIT 1) AS written_rating
         FROM device_object so
         LEFT JOIN entity_successor sta ON sta.entity_id = so.track_id
         WHERE so.device_id = ?1
           AND so.epoch_id = ?2
           AND coalesce(sta.successor_id, so.track_id) = ?3
           AND so.id <= ?5
         ORDER BY so.id DESC",
    )?;
    let rows: Vec<LineageRow> = statement
        .query_map(
            params![
                target_row,
                live.epoch_id,
                canonical_appearance,
                endpoint,
                live.id,
            ],
            |row| {
                Ok(LineageRow {
                    source_item_id: row.get(0)?,
                    object_key: row.get(1)?,
                    end_reason: row.get(2)?,
                    written_rating: row.get(3)?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let Some(first) = rows.first() else {
        return Ok(items);
    };
    let mut cur_key = first.object_key.as_str();
    let mut cur_written_rating = first.written_rating;
    let heart = i64::from(heart_rating.get());
    for prev in rows.iter().skip(1) {
        let same_key_retag = cur_written_rating.is_none()
            && prev.object_key == cur_key
            && prev.end_reason.as_deref() == Some("replaced");
        let carried_replace = cur_written_rating == Some(heart)
            && matches!(prev.end_reason.as_deref(), Some("replaced" | "missing"));
        if !same_key_retag && !carried_replace {
            break;
        }
        items.insert(prev.source_item_id);
        cur_key = prev.object_key.as_str();
        cur_written_rating = prev.written_rating;
    }
    Ok(items)
}

/// Clears every outstanding device love at `endpoint` for `live.source_item_id`
/// or for any direct predecessor master in `live`'s carried replacement/retag
/// lineage on this device.
fn clear_endpoint_loves(
    write: &Write<'_>,
    listener: i64,
    target_row: i64,
    endpoint: i64,
    live: &LiveObject,
    heart_rating: NonZeroU16,
    at_ms: i64,
) -> Result<Vec<i64>, Error> {
    let connection = write.connection();
    let lineage = love_lineage_items(connection, target_row, endpoint, live, heart_rating)?;
    let mut latest_cleared: BTreeMap<i64, bool> = BTreeMap::new();
    for &item_id in &lineage {
        let cleared: Option<bool> = connection
            .prepare_cached(
                "SELECT cleared FROM listener_rating
                 WHERE listener_id = ?1
                   AND endpoint_id = ?2
                   AND kind = 'love'
                   AND source_item_id = ?3
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(params![listener, endpoint, item_id], |row| row.get(0))
            .optional()?;
        if let Some(cleared) = cleared {
            latest_cleared.insert(item_id, cleared);
        }
    }

    let mut to_clear = Vec::new();
    for (item_id, cleared) in latest_cleared {
        if cleared {
            continue;
        }
        // Leave alone a distinct live copy of the same master still present on
        // this device.
        if item_id != live.source_item_id {
            let still_live_elsewhere: bool = connection
                .prepare_cached(
                    "SELECT EXISTS (
                         SELECT 1 FROM device_object
                         WHERE device_id = ?1
                           AND ended_at_ms IS NULL
                           AND id <> ?2
                           AND source_item_id = ?3
                     )",
                )?
                .query_row((target_row, live.id, item_id), |row| row.get(0))?;
            if still_live_elsewhere {
                continue;
            }
        }
        to_clear.push(item_id);
    }
    if to_clear.is_empty() {
        to_clear.push(live.source_item_id);
    }

    for &item_id in &to_clear {
        connection
            .prepare_cached(
                "INSERT INTO listener_rating
                   (listener_id, source_item_id, kind, cleared, endpoint_id,
                    rated_at_ms, rev)
                 VALUES (?1, ?2, 'love', 1, ?3, ?4, ?5)",
            )?
            .execute(params![listener, item_id, endpoint, at_ms, write.rev()])?;
    }
    Ok(to_clear)
}

impl crate::History<'_> {
    /// Takes in one read of a counter-based player's usage properties: archives
    /// changed raw `(play_count, rating)` snapshots for live managed objects,
    /// updates per-object observation timestamps, creates undated
    /// `history_observation` rows for plausible positive play-count deltas,
    /// derives their plays, and maps heart/non-heart rating transitions to
    /// `listener_rating` loves. Refused when the target is not ready or does
    /// not read plays.
    pub fn ingest_device_counters(
        &self,
        read: &DeviceCounterRead<'_>,
    ) -> Result<DeviceCounterIngested, Error> {
        let target = read.target;
        if !self
            .read(move |connection| target_of(connection, target))?
            .read
        {
            return Err(Error::Invalid("the device's plays are not read"));
        }
        let mut entries = BTreeMap::new();
        for entry in read.entries {
            entries.insert(entry.object_key.clone(), (entry.play_count, entry.rating));
        }
        let to_ingest = ToIngest {
            target: read.target,
            host: read.host,
            entries,
            heart_rating: read.heart_rating,
            run: read.run,
            read_at_ms: self.clock_now_ms(),
        };
        let written = self.write(
            WriteRequest {
                method: COUNTER_INGEST_METHOD,
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let done = to_ingest.store(write)?;
                Ok(serde_json::to_string(&(
                    done.plays,
                    done.loves,
                    done.implausible_deltas,
                ))?)
            },
        )?;
        let (plays, loves, implausible_deltas) = serde_json::from_str(&written.result_json)?;
        Ok(DeviceCounterIngested {
            plays,
            loves,
            implausible_deltas,
        })
    }

    /// Returns the most recent `(play_count, rating)` recorded for the live
    /// object at `object_key` on `target`, if any.
    pub fn latest_device_counter(
        &self,
        target: Id,
        object_key: &str,
    ) -> Result<Option<LatestCounter>, Error> {
        let key = object_key.to_owned();
        self.read_snapshot(move |connection| {
            let Some((target_row, Some(endpoint))): Option<(i64, Option<i64>)> = connection
                .query_row(
                    "SELECT id, endpoint_id FROM device WHERE public_uuid = ?1",
                    [target.as_bytes()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let Some(live) = live_object(connection, target_row, &key)? else {
                return Ok(None);
            };
            let snap = previous_snapshot(connection, endpoint, live.epoch_id, &key, live.id)?;
            Ok(snap.map(|s| LatestCounter {
                play_count: s.play_count,
                rating: s.rating,
            }))
        })
    }
}
