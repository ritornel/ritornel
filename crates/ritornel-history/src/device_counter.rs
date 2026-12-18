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
/// seeds its `'written'` baseline. For a normal `Add` (or a conflict-overruling
/// replace, or an `old_remains` replace whose predecessor stays live), that is
/// `carry`, the live counters the new object was written with, so
/// already-recorded plays are never double-counted. For a completed replace or
/// delete-first retry `Add` whose predecessor ended (`'replaced'` or
/// `'missing'`), it seeds the replaced object's last recorded counters instead
/// (with `at_ms` tightened when `carry` shows no unrecorded plays), so plays
/// and hearts accumulated while `read_plays` was off—including across
/// interrupted replaces settled or retried after `read_plays` resumes—are
/// recorded once. It keeps `carry` if that already shows a counter reset or an
/// implausible jump since the last recorded count.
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
        |row| {
            Ok((
                row.get("name")?,
                row.get("endpoint_id")?,
                row.get("read_plays")?,
            ))
        },
    )?;
    if endpoint.is_none() && !read_plays {
        return Ok(());
    }
    let endpoint = ensure_counter_endpoint(write, target_row, &name)?;
    let recorded = recorded_baseline(connection, endpoint, sync_object_id)?
        .filter(|base| is_plausible_carry(*base, carry))
        .map(|mut base| {
            if carry.is_some_and(|(plays, _)| plays == base.play_count) {
                base.at_ms = base.at_ms.max(at_ms);
            }
            base
        });
    let baseline = recorded.unwrap_or_else(|| {
        let (play_count, rating) = carry.unwrap_or((0, 0));
        PreviousSnapshot {
            play_count,
            rating,
            at_ms,
        }
    });
    insert_written_snapshot(write, endpoint, sync_object_id, object_key, baseline)
}

fn insert_written_snapshot(
    write: &Write<'_>,
    endpoint: i64,
    sync_object_id: i64,
    object_key: &str,
    baseline: PreviousSnapshot,
) -> Result<(), Error> {
    write.connection().execute(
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

fn is_plausible_carry(base: PreviousSnapshot, carry: Option<(u32, u16)>) -> bool {
    carry.is_none_or(|(plays, _)| {
        plays >= base.play_count && plays.saturating_sub(base.play_count) <= MAX_PLAUSIBLE_DELTA
    })
}

ritornel_store::sql_row! {
    /// An object along a replacement chain.
    struct AncestorObject {
        id: i64 = "o.id",
        epoch_id: i64 = "o.epoch_id",
        object_key: String = "o.object_key",
        written_at_ms: i64 = "o.written_at_ms",
        last_observed_at_ms: Option<i64> = "o.last_observed_at_ms",
        end_reason: Option<String> = "o.end_reason",
        rev: i64 = "o.rev",
        replaces_object_id: Option<i64> = "o.replaces_object_id",
    }
}

struct InheritedPredecessor {
    predecessor_key: String,
    baseline: PreviousSnapshot,
    carried: PreviousSnapshot,
}

fn ancestor_object(
    connection: &Connection,
    epoch_id: i64,
    object_id: i64,
) -> Result<Option<AncestorObject>, Error> {
    Ok(AncestorObject::query_optional(
        connection,
        "FROM device_object o WHERE o.id = ?1 AND o.epoch_id = ?2",
        (object_id, epoch_id),
    )?)
}

fn object_has_read_snapshot_after(
    connection: &Connection,
    endpoint_id: i64,
    object_id: i64,
    after_snapshot_id: i64,
) -> Result<bool, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM device_counter_snapshot s
                 WHERE s.device_object_id = ?1
                   AND s.endpoint_id = ?2
                   AND s.kind = 'read'
                   AND s.id > ?3
             )",
        )?
        .query_row((object_id, endpoint_id, after_snapshot_id), |row| {
            row.get(0)
        })?)
}

fn isolated_action_carry(
    connection: &Connection,
    target_row: i64,
    epoch_id: i64,
    object_key: &str,
) -> Result<Option<(u32, u16)>, Error> {
    struct Row {
        kind: String,
        reason: String,
        choice: Option<String>,
        plays: Option<i64>,
        rating: Option<i64>,
    }
    let row: Option<Row> = connection
        .prepare_cached(
            "SELECT sa.kind, sa.reason, sa.choice,
                    sa.carry_play_count, sa.carry_raw_device_rating
             FROM sync_action sa
             JOIN sync_run sr ON sr.id = sa.run_id
             WHERE sa.device_id = ?1
               AND sr.epoch_id = ?2
               AND sa.object_key = ?3
               AND sa.kind IN ('add', 'replace')
               AND sa.state = 'done'
             ORDER BY sa.id DESC LIMIT 1",
        )?
        .query_row((target_row, epoch_id, object_key), |row| {
            Ok(Row {
                kind: row.get("kind")?,
                reason: row.get("reason")?,
                choice: row.get("choice")?,
                plays: row.get("carry_play_count")?,
                rating: row.get("carry_raw_device_rating")?,
            })
        })
        .optional()?;
    let Some(row) = row else {
        return Ok(None);
    };
    let is_isolated_carry = row.kind == "add"
        || row.reason == "changed_on_device"
        || row.choice.as_deref() == Some("keep_library");
    if !is_isolated_carry {
        return Ok(None);
    }
    Ok(row
        .plays
        .and_then(|p| u32::try_from(p).ok())
        .zip(row.rating.and_then(|r| u16::try_from(r).ok())))
}

fn replace_action_carry(
    connection: &Connection,
    target_row: i64,
    old_object_id: i64,
    new_object_key: &str,
) -> Result<Option<(u32, u16)>, Error> {
    let row: Option<(i64, i64)> = connection
        .prepare_cached(
            "SELECT carry_play_count, carry_raw_device_rating
             FROM sync_action
             WHERE device_id = ?1
               AND kind = 'replace'
               AND state = 'done'
               AND object_id = ?2
               AND object_key = ?3
               AND carry_play_count IS NOT NULL
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row((target_row, old_object_id, new_object_key), |row| {
            Ok((
                row.get("carry_play_count")?,
                row.get("carry_raw_device_rating")?,
            ))
        })
        .optional()?;
    Ok(row.and_then(|(plays, rating)| u32::try_from(plays).ok().zip(u16::try_from(rating).ok())))
}

fn object_recorded_baseline(
    connection: &Connection,
    endpoint: i64,
    obj: &AncestorObject,
) -> Result<PreviousSnapshot, Error> {
    let mut baseline = match previous_snapshot_stored(
        connection,
        endpoint,
        obj.epoch_id,
        &obj.object_key,
        obj.id,
    )? {
        Some(stored) if !stored.is_read => unread_predecessor_baseline(
            connection,
            endpoint,
            obj.epoch_id,
            obj.id,
            obj.replaces_object_id,
            stored,
            stored.rev,
        )?
        .map_or(stored.snapshot, |inherited| inherited.baseline),
        Some(stored) => stored.snapshot,
        None => PreviousSnapshot {
            play_count: 0,
            rating: 0,
            at_ms: earliest_written_at_ms(connection, obj.epoch_id, obj.id, obj.written_at_ms)?,
        },
    };
    baseline.at_ms = baseline
        .at_ms
        .max(obj.last_observed_at_ms.unwrap_or(i64::MIN));
    Ok(baseline)
}

/// If `written` is a `'written'` snapshot seeded while an `old_remains`
/// predecessor stayed live and that predecessor later ended after
/// `min_end_rev` without ever being read after `written` was written, returns
/// the predecessor and its recorded baseline (provided `written` shows neither
/// a reset nor an implausible jump).
fn unread_predecessor_baseline(
    connection: &Connection,
    endpoint: i64,
    epoch_id: i64,
    start_id: i64,
    mut next_id: Option<i64>,
    written: StoredSnapshot,
    min_end_rev: i64,
) -> Result<Option<InheritedPredecessor>, Error> {
    let mut cur_id = start_id;
    let mut cutoff_id = written.id;
    let mut cutoff_end_rev = min_end_rev;
    let mut carried_samples = vec![written.snapshot];
    while let Some(prev_id) = next_id {
        if prev_id >= cur_id {
            break;
        }
        cur_id = prev_id;
        let Some(prev) = ancestor_object(connection, epoch_id, prev_id)? else {
            break;
        };
        let Some(end_reason) = prev.end_reason.as_deref() else {
            return Ok(None);
        };
        if object_has_read_snapshot_after(connection, endpoint, prev.id, cutoff_id)? {
            return Ok(None);
        }
        if matches!(end_reason, "removed" | "missing" | "unmanaged") && prev.rev > cutoff_end_rev {
            let mut base = object_recorded_baseline(connection, endpoint, &prev)?;
            if carried_samples
                .iter()
                .all(|sample| is_plausible_carry(base, Some((sample.play_count, sample.rating))))
            {
                if written.snapshot.play_count == base.play_count {
                    base.at_ms = base.at_ms.max(written.snapshot.at_ms);
                }
                return Ok(Some(InheritedPredecessor {
                    predecessor_key: prev.object_key,
                    baseline: base,
                    carried: written.snapshot,
                }));
            }
            return Ok(None);
        }
        if end_reason == "replaced" {
            if let Some(prev_stored) = previous_snapshot_stored(
                connection,
                endpoint,
                prev.epoch_id,
                &prev.object_key,
                prev.id,
            )? {
                if prev_stored.is_read {
                    return Ok(None);
                }
                cutoff_id = cutoff_id.min(prev_stored.id);
                if cutoff_end_rev == written.rev {
                    cutoff_end_rev = cutoff_end_rev.min(prev_stored.rev);
                }
                carried_samples.push(prev_stored.snapshot);
            }
            next_id = prev.replaces_object_id;
        } else {
            break;
        }
    }
    Ok(None)
}

fn earliest_written_snapshot(
    connection: &Connection,
    endpoint_id: i64,
    epoch_id: i64,
    object_key: &str,
    live_object_id: i64,
) -> Result<Option<StoredSnapshot>, Error> {
    connection
        .prepare_cached(&format!(
            "{OBJECT_LINEAGE_CTE}
             SELECT s.id, s.rev, s.play_count, s.raw_device_rating, s.taken_at_ms
             FROM device_counter_snapshot s
             JOIN lineage l ON l.id = s.device_object_id
             WHERE s.endpoint_id = ?4 AND s.object_key = ?2 AND s.kind = 'written'
             ORDER BY s.id ASC LIMIT 1"
        ))?
        .query_row((epoch_id, object_key, live_object_id, endpoint_id), |row| {
            Ok(StoredSnapshot {
                id: row.get("id")?,
                rev: row.get("rev")?,
                is_read: false,
                snapshot: PreviousSnapshot {
                    play_count: u32::try_from(row.get::<_, i64>("play_count")?).unwrap_or(u32::MAX),
                    rating: u16::try_from(row.get::<_, i64>("raw_device_rating")?)
                        .unwrap_or(u16::MAX),
                    at_ms: row.get("taken_at_ms")?,
                },
            })
        })
        .optional()
        .map_err(Error::from)
}

/// What the next read would have compared the object `object_id` replaces
/// with: its last recorded counters, or zero since it was first written, as of
/// when it was last observed. `None` when `object_id` replaces no object that
/// ended as `'replaced'` or `'missing'`: a cut-off replace leaves the old copy
/// live, and that copy still records its own plays while it remains live.
fn recorded_baseline(
    connection: &Connection,
    endpoint: i64,
    object_id: i64,
) -> Result<Option<PreviousSnapshot>, Error> {
    let Some(prev) = AncestorObject::query_optional(
        connection,
        "FROM device_object cur
         JOIN device_object o ON o.id = cur.replaces_object_id
         WHERE cur.id = ?1 AND o.end_reason IN ('replaced', 'missing')",
        [object_id],
    )?
    else {
        return Ok(None);
    };
    Ok(Some(object_recorded_baseline(connection, endpoint, &prev)?))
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

#[derive(Debug, Clone, Copy)]
struct StoredSnapshot {
    id: i64,
    rev: i64,
    is_read: bool,
    snapshot: PreviousSnapshot,
}

const OBJECT_LINEAGE_CTE: &str = "WITH RECURSIVE lineage(id) AS (
  SELECT ?3
  UNION ALL
  SELECT prev.id FROM device_object cur
  JOIN lineage l ON cur.id = l.id
  JOIN device_object prev ON prev.id = cur.replaces_object_id
  WHERE prev.epoch_id = ?1 AND prev.object_key = ?2 AND prev.end_reason = 'replaced'
)";

const REPLACE_LINEAGE_CTE: &str = "WITH RECURSIVE lineage(id) AS (
  SELECT ?2
  UNION ALL
  SELECT prev.id FROM device_object cur
  JOIN lineage l ON cur.id = l.id
  JOIN device_object prev ON prev.id = cur.replaces_object_id
  WHERE prev.epoch_id = ?1 AND prev.end_reason IN ('replaced', 'missing', 'removed')
)";

fn previous_snapshot_stored(
    connection: &Connection,
    endpoint_id: i64,
    epoch_id: i64,
    object_key: &str,
    live_object_id: i64,
) -> Result<Option<StoredSnapshot>, Error> {
    connection
        .prepare_cached(&format!(
            "{OBJECT_LINEAGE_CTE}
             SELECT s.id, s.rev, s.kind = 'read' AS is_read,
                    s.play_count, s.raw_device_rating, s.taken_at_ms
             FROM device_counter_snapshot s
             JOIN lineage l ON l.id = s.device_object_id
             WHERE s.endpoint_id = ?4 AND s.object_key = ?2
             ORDER BY s.id DESC LIMIT 1"
        ))?
        .query_row((epoch_id, object_key, live_object_id, endpoint_id), |row| {
            Ok(StoredSnapshot {
                id: row.get("id")?,
                rev: row.get("rev")?,
                is_read: row.get("is_read")?,
                snapshot: PreviousSnapshot {
                    play_count: u32::try_from(row.get::<_, i64>("play_count")?).unwrap_or(u32::MAX),
                    rating: u16::try_from(row.get::<_, i64>("raw_device_rating")?)
                        .unwrap_or(u16::MAX),
                    at_ms: row.get("taken_at_ms")?,
                },
            })
        })
        .optional()
        .map_err(Error::from)
}

fn previous_snapshot(
    connection: &Connection,
    endpoint_id: i64,
    epoch_id: i64,
    object_key: &str,
    live_object_id: i64,
) -> Result<Option<PreviousSnapshot>, Error> {
    Ok(previous_snapshot_stored(
        connection,
        endpoint_id,
        epoch_id,
        object_key,
        live_object_id,
    )?
    .map(|stored| stored.snapshot))
}

#[derive(Debug, Clone, Copy)]
struct LiveObject {
    id: i64,
    epoch_id: i64,
    appearance_id: i64,
    source_item_id: i64,
    written_at_ms: i64,
    last_observed_at_ms: Option<i64>,
    replaces_object_id: Option<i64>,
}

fn live_object(
    connection: &Connection,
    target_row: i64,
    object_key: &str,
) -> Result<Option<LiveObject>, Error> {
    connection
        .prepare_cached(
            "SELECT id, epoch_id, track_id, source_item_id, written_at_ms,
                    last_observed_at_ms, replaces_object_id
             FROM device_object
             WHERE device_id = ?1 AND object_key = ?2 AND ended_at_ms IS NULL
             ORDER BY id DESC LIMIT 1",
        )?
        .query_row((target_row, object_key), |row| {
            Ok(LiveObject {
                id: row.get("id")?,
                epoch_id: row.get("epoch_id")?,
                appearance_id: row.get("track_id")?,
                source_item_id: row.get("source_item_id")?,
                written_at_ms: row.get("written_at_ms")?,
                last_observed_at_ms: row.get("last_observed_at_ms")?,
                replaces_object_id: row.get("replaces_object_id")?,
            })
        })
        .optional()
        .map_err(Error::from)
}

/// Earliest `written_at_ms` across contiguous replaced lifetimes in the
/// object's replacement lineage (e.g. when a track was retagged or replaced
/// before its first counter read).
fn earliest_written_at_ms(
    connection: &Connection,
    epoch_id: i64,
    live_object_id: i64,
    fallback: i64,
) -> Result<i64, Error> {
    let earliest: Option<i64> = connection
        .prepare_cached(&format!(
            "{REPLACE_LINEAGE_CTE}
             SELECT min(o.written_at_ms) FROM device_object o JOIN lineage l ON l.id = o.id"
        ))?
        .query_row((epoch_id, live_object_id), |row| row.get(0))?;
    Ok(earliest.unwrap_or(fallback))
}

struct ResolvedBaseline {
    previous: Option<PreviousSnapshot>,
    must_snapshot: bool,
    backfill_written: Option<PreviousSnapshot>,
    pending_inherited: Option<InheritedPredecessor>,
}

struct ChangedEntry<'a> {
    object_key: &'a str,
    play_count: u32,
    rating: u16,
    previous: Option<PreviousSnapshot>,
    backfill_written: Option<PreviousSnapshot>,
    pending_inherited: Option<InheritedPredecessor>,
    add_carried_love: bool,
    live: LiveObject,
}

struct ReadLoves {
    present_ids: BTreeSet<i64>,
    hearted_ids: BTreeSet<i64>,
}

struct IngestBatch<'a, 'w> {
    write: &'a Write<'w>,
    target: &'a Target,
    endpoint: i64,
    read_id: i64,
    loves: &'a ReadLoves,
    device_reset: bool,
    observations: BTreeSet<i64>,
    done: DeviceCounterIngested,
}

struct Observed<'a> {
    endpoint: Option<i64>,
    live_ids: Vec<i64>,
    changed: Vec<ChangedEntry<'a>>,
    loves: ReadLoves,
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
            loves,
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
            let mut batch = IngestBatch {
                write,
                target: &target,
                endpoint,
                read_id,
                loves: &loves,
                device_reset,
                observations: BTreeSet::new(),
                done,
            };

            for entry in &changed {
                if let Some(written) = entry.backfill_written {
                    insert_written_snapshot(
                        batch.write,
                        batch.endpoint,
                        entry.live.id,
                        entry.object_key,
                        written,
                    )?;
                }
                let snapshot_id =
                    self.record_snapshot(batch.write, batch.endpoint, batch.read_id, entry)?;
                self.record_deltas(&mut batch, snapshot_id, entry)?;
                if let Some(inherited) = &entry.pending_inherited {
                    self.record_inherited_deltas(&mut batch, snapshot_id, entry, inherited)?;
                }
            }

            // Apply positive loves before unhearts and check `loves` across
            // all observed live copies so divergent hearts on coexisting
            // copies never depend on object-key order.
            for entry in &changed {
                self.record_love_add(&mut batch, entry)?;
            }
            for entry in &changed {
                self.record_love_clear(&mut batch, entry)?;
            }

            if !batch.observations.is_empty() {
                crate::history_store::rederive_new(
                    batch.write,
                    &batch.observations,
                    PlayRule::CURRENT,
                )?;
            }
            done = batch.done;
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
        let present_ids: BTreeSet<i64> = live_ids.iter().copied().collect();
        let mut hearted_ids: BTreeSet<i64> = BTreeSet::new();
        if let Some(heart) = self.heart_rating.map(NonZeroU16::get) {
            for &(_, _, rating, live) in &live_entries {
                if rating == heart {
                    hearted_ids.insert(live.id);
                }
            }
        }
        let loves = ReadLoves {
            present_ids,
            hearted_ids,
        };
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
                loves,
            });
        };
        let present_counters: BTreeMap<i64, (u32, u16)> = live_entries
            .iter()
            .map(|&(_, play_count, rating, live)| (live.id, (play_count, rating)))
            .collect();
        let mut changed = Vec::new();
        for (object_key, play_count, rating, live) in live_entries {
            let direct =
                previous_snapshot_stored(connection, endpoint, live.epoch_id, object_key, live.id)?;
            let (resolved, written_carry_rev) = match direct {
                Some(stored) if stored.is_read => {
                    let written = earliest_written_snapshot(
                        connection,
                        endpoint,
                        live.epoch_id,
                        object_key,
                        live.id,
                    )?;
                    let pending_inherited = match written {
                        Some(written) => unread_predecessor_baseline(
                            connection,
                            endpoint,
                            live.epoch_id,
                            live.id,
                            live.replaces_object_id,
                            written,
                            stored.rev,
                        )?,
                        None => None,
                    };
                    let written_carry_rev = written
                        .filter(|w| {
                            self.heart_rating
                                .is_some_and(|h| w.snapshot.rating == h.get())
                        })
                        .map(|w| w.rev);
                    (
                        ResolvedBaseline {
                            previous: Some(stored.snapshot),
                            must_snapshot: pending_inherited.is_some(),
                            backfill_written: None,
                            pending_inherited,
                        },
                        written_carry_rev,
                    )
                }
                Some(stored) => {
                    let inherited = unread_predecessor_baseline(
                        connection,
                        endpoint,
                        live.epoch_id,
                        live.id,
                        live.replaces_object_id,
                        stored,
                        stored.rev,
                    )?;
                    let written_carry_rev = (inherited.is_none()
                        && self
                            .heart_rating
                            .is_some_and(|h| stored.snapshot.rating == h.get()))
                    .then_some(stored.rev);
                    (
                        ResolvedBaseline {
                            previous: Some(inherited.map_or(stored.snapshot, |inh| inh.baseline)),
                            must_snapshot: false,
                            backfill_written: None,
                            pending_inherited: None,
                        },
                        written_carry_rev,
                    )
                }
                None => {
                    let resolved = unseeded_predecessor_baseline(
                        connection,
                        target.row,
                        endpoint,
                        live,
                        (object_key, play_count, rating),
                        &present_counters,
                    )?;
                    let written_carry_rev = resolved
                        .previous
                        .filter(|prev| self.heart_rating.is_some_and(|h| prev.rating == h.get()))
                        .map(|_| 0);
                    (resolved, written_carry_rev)
                }
            };
            // If an `old_remains` replacement carried a heart while its live
            // predecessor is now observed unhearted, record the carried love
            // unless the lineage already holds a love or a clear since write.
            let add_carried_love = match (self.heart_rating, written_carry_rev) {
                (Some(heart_rating), Some(after_rev))
                    if rating == heart_rating.get()
                        && resolved.pending_inherited.is_none()
                        && resolved
                            .previous
                            .is_some_and(|prev| prev.rating == heart_rating.get())
                        && live.replaces_object_id.is_some()
                        && has_unhearted_live_predecessor(
                            connection,
                            live,
                            heart_rating.get(),
                            &present_counters,
                        )? =>
                {
                    !lineage_has_love_or_clear_after(
                        connection,
                        target,
                        endpoint,
                        &live,
                        heart_rating,
                        after_rev,
                    )?
                }
                _ => false,
            };
            let unchanged = !resolved.must_snapshot
                && !add_carried_love
                && resolved
                    .previous
                    .is_some_and(|prev| prev.play_count == play_count && prev.rating == rating);
            if !unchanged {
                changed.push(ChangedEntry {
                    object_key,
                    play_count,
                    rating,
                    previous: resolved.previous,
                    backfill_written: resolved.backfill_written,
                    pending_inherited: resolved.pending_inherited,
                    add_carried_love,
                    live,
                });
            }
        }
        Ok(Observed {
            endpoint: Some(endpoint),
            live_ids,
            changed,
            loves,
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

    fn record_deltas(
        &self,
        batch: &mut IngestBatch<'_, '_>,
        snapshot_id: i64,
        entry: &ChangedEntry<'_>,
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
            batch.done.implausible_deltas += 1;
            return Ok(());
        }
        let connection = batch.write.connection();
        let baseline_at = match entry.previous {
            Some(prev) => prev
                .at_ms
                .max(entry.live.last_observed_at_ms.unwrap_or(i64::MIN)),
            None => earliest_written_at_ms(
                connection,
                entry.live.epoch_id,
                entry.live.id,
                entry.live.written_at_ms,
            )?
            .max(entry.live.last_observed_at_ms.unwrap_or(i64::MIN)),
        };
        let not_before_ms = baseline_at.min(self.read_at_ms);
        self.insert_counter_observations(
            batch,
            snapshot_id,
            entry,
            entry.object_key,
            prev_count..prev_count.saturating_add(delta),
            (not_before_ms, self.read_at_ms),
        )
    }

    fn record_inherited_deltas(
        &self,
        batch: &mut IngestBatch<'_, '_>,
        snapshot_id: i64,
        entry: &ChangedEntry<'_>,
        inherited: &InheritedPredecessor,
    ) -> Result<(), Error> {
        let prev_count = inherited.baseline.play_count;
        let carried_count = inherited.carried.play_count;
        let delta = carried_count.saturating_sub(prev_count);
        if delta == 0 || delta > MAX_PLAUSIBLE_DELTA {
            return Ok(());
        }
        let not_before_ms = inherited.baseline.at_ms.min(self.read_at_ms);
        self.insert_counter_observations(
            batch,
            snapshot_id,
            entry,
            &inherited.predecessor_key,
            prev_count..prev_count.saturating_add(delta),
            (not_before_ms, self.read_at_ms),
        )
    }

    fn insert_counter_observations(
        &self,
        batch: &mut IngestBatch<'_, '_>,
        snapshot_id: i64,
        entry: &ChangedEntry<'_>,
        ext_key_object: &str,
        ordinals: std::ops::Range<u32>,
        (not_before_ms, not_after_ms): (i64, i64),
    ) -> Result<(), Error> {
        let connection = batch.write.connection();
        for ordinal in ordinals {
            let ext_key = source_key(batch.read_id, ext_key_object, ordinal);
            let obs_id = crate::history_store::obs_uuid(connection, batch.endpoint, &ext_key)?;
            let record = serde_json::to_string(&CounterRecord {
                device_read_id: batch.read_id,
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
                    batch.endpoint,
                    ext_key,
                    entry.live.source_item_id,
                    batch.target.listener,
                    self.read_at_ms,
                    batch.write.now_ms(),
                    batch.read_id,
                    entry.live.id,
                    batch.write.rev(),
                    RECORD_VERSION,
                    record,
                ])?;
            batch.observations.insert(connection.last_insert_rowid());
            batch.done.plays += 1;
        }
        Ok(())
    }

    fn record_love_add(
        &self,
        batch: &mut IngestBatch<'_, '_>,
        entry: &ChangedEntry<'_>,
    ) -> Result<(), Error> {
        let Some(heart_rating) = self.heart_rating else {
            return Ok(());
        };
        let heart = heart_rating.get();
        let prev_rating = entry.previous.map_or(0, |prev| prev.rating);
        let direct_add = prev_rating != heart && entry.rating == heart;
        let inherited_add = entry.pending_inherited.as_ref().is_some_and(|inh| {
            inh.baseline.rating != heart && inh.carried.rating == heart && entry.rating == heart
        });
        if !direct_add && !inherited_add && !entry.add_carried_love {
            return Ok(());
        }
        let item_id = entry.live.source_item_id;
        batch
            .write
            .connection()
            .prepare_cached(
                "INSERT INTO listener_rating
                   (listener_id, source_item_id, kind, cleared, endpoint_id,
                    rated_at_ms, rev)
                 VALUES (?1, ?2, 'love', 0, ?3, ?4, ?5)",
            )?
            .execute(params![
                batch.target.listener,
                item_id,
                batch.endpoint,
                self.read_at_ms,
                batch.write.rev(),
            ])?;
        crate::totals::sync_for_source_items(
            batch.write.connection(),
            batch.write.rev(),
            batch.target.listener,
            &[item_id],
        )?;
        crate::history_store::inputs_changed(batch.write)?;
        batch.done.loves += 1;
        Ok(())
    }

    fn record_love_clear(
        &self,
        batch: &mut IngestBatch<'_, '_>,
        entry: &ChangedEntry<'_>,
    ) -> Result<(), Error> {
        let Some(heart_rating) = self.heart_rating else {
            return Ok(());
        };
        let heart = heart_rating.get();
        let prev_count = entry.previous.map_or(0, |prev| prev.play_count);
        let prev_rating = entry.previous.map_or(0, |prev| prev.rating);
        let direct_clear = prev_rating == heart && entry.rating != heart;
        let inherited_clear = entry
            .pending_inherited
            .as_ref()
            .is_some_and(|inh| inh.baseline.rating == heart && entry.rating != heart);
        if !direct_clear && !inherited_clear {
            return Ok(());
        }
        // A counter decrease (on this track or elsewhere on the player in
        // the same read) indicates the player reset its database; do not
        // erase existing device loves from a reset.
        if batch.device_reset || entry.play_count < prev_count {
            return Ok(());
        }
        let cleared = clear_endpoint_loves(batch, &entry.live, heart_rating, self.read_at_ms)?;
        if !cleared.is_empty() {
            batch.done.loves += cleared.len() as u64;
            crate::totals::sync_for_source_items(
                batch.write.connection(),
                batch.write.rev(),
                batch.target.listener,
                &cleared,
            )?;
            crate::history_store::inputs_changed(batch.write)?;
        }
        Ok(())
    }
}

/// When `live` has no snapshot yet (e.g. written before the target's first
/// counter endpoint existed) and replaced an `old_remains` predecessor that is
/// still live or was already read, returns the carried starting baseline so
/// coexisting copies are not counted twice on first enable, plus snapshot
/// backfill metadata when `live` advances while its predecessor is absent.
fn unseeded_predecessor_baseline(
    connection: &Connection,
    target_row: i64,
    endpoint: i64,
    live: LiveObject,
    (object_key, play_count, rating): (&str, u32, u16),
    present_counters: &BTreeMap<i64, (u32, u16)>,
) -> Result<ResolvedBaseline, Error> {
    let empty = ResolvedBaseline {
        previous: None,
        must_snapshot: false,
        backfill_written: None,
        pending_inherited: None,
    };
    let carried = |plays, carried_rating, at_ms, must_snapshot, backfill_written: bool| {
        let snapshot = PreviousSnapshot {
            play_count: plays,
            rating: carried_rating,
            at_ms,
        };
        ResolvedBaseline {
            previous: Some(snapshot),
            must_snapshot,
            backfill_written: backfill_written.then_some(snapshot),
            pending_inherited: None,
        }
    };
    let mut cur_id = live.id;
    let mut child_key = object_key.to_owned();
    let mut child_written_at_ms = live.written_at_ms;
    let mut next_id = live.replaces_object_id;
    if next_id.is_none()
        && let Some((plays, carried_rating)) =
            isolated_action_carry(connection, target_row, live.epoch_id, object_key)?
    {
        return Ok(carried(
            plays,
            carried_rating,
            live.written_at_ms,
            true,
            false,
        ));
    }
    while let Some(prev_id) = next_id {
        if prev_id >= cur_id {
            break;
        }
        cur_id = prev_id;
        let Some(prev) = ancestor_object(connection, live.epoch_id, prev_id)? else {
            break;
        };
        if prev.end_reason.is_none() {
            let carry = replace_action_carry(connection, target_row, prev.id, &child_key)?;
            let prev_present = present_counters.get(&prev.id).copied();
            if let Some((plays, carried_rating)) = carry {
                let backfill =
                    prev_present.is_none() && (play_count != plays || rating != carried_rating);
                return Ok(carried(
                    plays,
                    carried_rating,
                    child_written_at_ms,
                    prev_present.is_some(),
                    backfill,
                ));
            }
            // Fallback for libraries upgraded mid-interruption after the
            // earlier `replace` row was already pruned.
            if let Some((prev_plays, prev_rating)) = prev_present {
                return Ok(carried(
                    prev_plays.min(play_count),
                    if prev_rating == rating { rating } else { 0 },
                    child_written_at_ms,
                    true,
                    false,
                ));
            }
            return Ok(empty);
        }
        // Handles a partial read that snapshotted `prev` before `prev` ended
        // while `live` had not yet been read.
        if object_has_read_snapshot_after(connection, endpoint, prev.id, 0)? {
            let carry = replace_action_carry(connection, target_row, prev.id, &child_key)?;
            if let Some((plays, carried_rating)) = carry {
                return Ok(carried(
                    plays,
                    carried_rating,
                    child_written_at_ms,
                    true,
                    false,
                ));
            }
            if let Some(prev_snap) = previous_snapshot(
                connection,
                endpoint,
                prev.epoch_id,
                &prev.object_key,
                prev.id,
            )? {
                return Ok(carried(
                    prev_snap.play_count.min(play_count),
                    prev_snap.rating,
                    prev_snap.at_ms,
                    true,
                    false,
                ));
            }
            return Ok(empty);
        }
        if matches!(prev.end_reason.as_deref(), Some("replaced" | "missing")) {
            child_key = prev.object_key;
            child_written_at_ms = prev.written_at_ms;
            next_id = prev.replaces_object_id;
        } else {
            break;
        }
    }
    Ok(empty)
}

fn has_unhearted_live_predecessor(
    connection: &Connection,
    live: LiveObject,
    heart: u16,
    present_counters: &BTreeMap<i64, (u32, u16)>,
) -> Result<bool, Error> {
    let mut cur_id = live.id;
    let mut next_id = live.replaces_object_id;
    while let Some(prev_id) = next_id {
        if prev_id >= cur_id {
            break;
        }
        cur_id = prev_id;
        let Some(prev) = ancestor_object(connection, live.epoch_id, prev_id)? else {
            break;
        };
        if prev.end_reason.is_none() {
            return Ok(present_counters
                .get(&prev.id)
                .is_some_and(|&(_, prev_rating)| prev_rating != heart));
        }
        if prev.end_reason.as_deref() == Some("replaced") {
            next_id = prev.replaces_object_id;
        } else {
            break;
        }
    }
    Ok(false)
}

fn lineage_has_love_or_clear_after(
    connection: &Connection,
    target: &Target,
    endpoint: i64,
    live: &LiveObject,
    heart_rating: NonZeroU16,
    after_rev: i64,
) -> Result<bool, Error> {
    let lineage = love_lineage_items(connection, target.row, endpoint, live, heart_rating)?;
    for item_id in lineage {
        let latest: Option<(bool, i64)> = connection
            .prepare_cached(
                "SELECT cleared, rev FROM listener_rating
                 WHERE listener_id = ?1
                   AND endpoint_id = ?2
                   AND kind = 'love'
                   AND source_item_id = ?3
                 ORDER BY id DESC LIMIT 1",
            )?
            .query_row(params![target.listener, endpoint, item_id], |row| {
                Ok((row.get("cleared")?, row.get("rev")?))
            })
            .optional()?;
        if let Some((cleared, rev)) = latest
            && (!cleared || rev > after_rev)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Collects `live.source_item_id` plus any predecessor `source_item_id` in
/// `live`'s continuous replacement/retag history on this target and epoch
/// (same canonical `track`, stepping back across explicit `replaces_object_id`
/// links—and same-key retags or carried-heart replaces for older rows without
/// one—so independent appearances of the same recording or previously removed
/// copies are never cleared).
fn love_lineage_items(
    connection: &Connection,
    target_row: i64,
    endpoint: i64,
    live: &LiveObject,
    heart_rating: NonZeroU16,
) -> Result<BTreeSet<i64>, Error> {
    struct LineageRow {
        id: i64,
        source_item_id: i64,
        object_key: String,
        end_reason: Option<String>,
        replaces_object_id: Option<i64>,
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
        "SELECT so.id, so.source_item_id, so.object_key, so.end_reason,
                so.replaces_object_id,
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
                    id: row.get("id")?,
                    source_item_id: row.get("source_item_id")?,
                    object_key: row.get("object_key")?,
                    end_reason: row.get("end_reason")?,
                    replaces_object_id: row.get("replaces_object_id")?,
                    written_rating: row.get("written_rating")?,
                })
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let by_id: BTreeMap<i64, usize> = rows
        .iter()
        .enumerate()
        .map(|(idx, row)| (row.id, idx))
        .collect();
    let mut cur_idx = 0usize;
    let heart = i64::from(heart_rating.get());
    while let Some(cur) = rows.get(cur_idx) {
        let next_idx = if let Some(prev_id) = cur.replaces_object_id {
            by_id.get(&prev_id).copied()
        } else {
            rows.get(cur_idx + 1).and_then(|prev| {
                let same_key_retag = cur.written_rating.is_none()
                    && prev.object_key == cur.object_key
                    && prev.end_reason.as_deref() == Some("replaced");
                let carried_replace = cur.written_rating == Some(heart)
                    && matches!(prev.end_reason.as_deref(), Some("replaced" | "missing"));
                (same_key_retag || carried_replace).then_some(cur_idx + 1)
            })
        };
        let Some(next) = next_idx else {
            break;
        };
        let Some(prev) = rows.get(next) else {
            break;
        };
        if prev.id >= cur.id {
            break;
        }
        items.insert(prev.source_item_id);
        cur_idx = next;
    }
    Ok(items)
}

/// Clears every outstanding device love at `batch.endpoint` for
/// `live.source_item_id` or for any direct predecessor master in `live`'s
/// carried replacement/retag lineage on this device, skipping any master that
/// still has another live copy (or live replacement) on the device that is
/// still hearted in this read or absent from it.
fn clear_endpoint_loves(
    batch: &IngestBatch<'_, '_>,
    live: &LiveObject,
    heart_rating: NonZeroU16,
    at_ms: i64,
) -> Result<Vec<i64>, Error> {
    let connection = batch.write.connection();
    let lineage = love_lineage_items(
        connection,
        batch.target.row,
        batch.endpoint,
        live,
        heart_rating,
    )?;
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
            .query_row(
                params![batch.target.listener, batch.endpoint, item_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(cleared) = cleared {
            latest_cleared.insert(item_id, cleared);
        }
    }

    let mut to_clear = Vec::new();
    for (&item_id, &cleared) in &latest_cleared {
        if cleared {
            continue;
        }
        // Leave alone any master that still has another live copy (or live
        // replacement) on this device that is either still hearted in this
        // read or not observed as unhearted here.
        let mut other_stmt = connection.prepare_cached(
            "SELECT id FROM device_object
             WHERE device_id = ?1
               AND ended_at_ms IS NULL
               AND id <> ?2
               AND (source_item_id = ?3 OR replaces_object_id = ?2)",
        )?;
        let others: Vec<i64> = other_stmt
            .query_map((batch.target.row, live.id, item_id), |row| row.get("id"))?
            .collect::<Result<_, _>>()?;
        let protected = others.iter().any(|other_id| {
            !batch.loves.present_ids.contains(other_id)
                || batch.loves.hearted_ids.contains(other_id)
        });
        if protected {
            continue;
        }
        to_clear.push(item_id);
    }
    if to_clear.is_empty() {
        return Ok(Vec::new());
    }

    for &item_id in &to_clear {
        connection
            .prepare_cached(
                "INSERT INTO listener_rating
                   (listener_id, source_item_id, kind, cleared, endpoint_id,
                    rated_at_ms, rev)
                 VALUES (?1, ?2, 'love', 1, ?3, ?4, ?5)",
            )?
            .execute(params![
                batch.target.listener,
                item_id,
                batch.endpoint,
                at_ms,
                batch.write.rev(),
            ])?;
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
