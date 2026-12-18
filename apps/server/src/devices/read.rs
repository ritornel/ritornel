//! Reading a device: what it says it is, what is on it, its logs, and what
//! the last run left on it. Nothing is written to it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use ritornel_contract::{
    DeviceActivity, DeviceAttentionCode, DeviceChange, DeviceLogClock, DeviceLogging,
    DeviceOnConnect, DeviceOnLibraryChange, DeviceProblemReason, DeviceSetup,
};
use ritornel_engine::sync::{
    Doubt, DoubtFound, DoubtTarget, MarkerState, ReadRecord, Seen, StoredProbe, SyncTarget,
    reads_needed,
};
use ritornel_engine::{
    CounterEntry, DeviceCounterRead, DeviceLogInventory, DeviceLogRead, Error, Id, LibraryStore,
};
use ritornel_playback::{SystemTimekeeper, Timekeeper};
use ritornel_sync::device::{
    CarryUsage, DeviceError, DeviceSession, Expected, InventoryScope, Logging, Marker, Object,
    ObjectKey, ObjectPath, PlaySource, Probe, Signature, Storage, Token,
};
use tracing::{info, warn};

use super::{Device, Here, Open, log_failed, plan, run};
use crate::dispatch::Core;

/// How much of a log is read at a time.
const LOG_BLOCK: usize = 1 << 20;

/// The longest log that is read: some hundred thousand plays. One is read
/// whole or not at all, since what is kept of it is told by what it begins
/// with. A device whose plays are read is not written to while one is longer.
const LOG_MAX: u64 = 64 << 20;

/// What became of a device's logs as it was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Logs {
    /// Each was read.
    Read,
    /// They were not asked for.
    NotAsked,
    /// One is too long, and was not read.
    TooLong,
}

/// A log's name, and what it holds.
type NamedLog = (String, Vec<u8>);

/// What was read of a device.
#[derive(Debug, Clone)]
pub(crate) struct ReadNow {
    pub(crate) session: Token,
    pub(crate) inventory: Token,
    pub(crate) inventory_at_ms: i64,
    pub(crate) seen: Seen,
    pub(crate) storage: Storage,
    pub(crate) probe: StoredProbe,
    /// The marker's text.
    pub(crate) marker: Option<String>,
    /// What it says of what is recorded.
    pub(crate) state: MarkerState,
    /// How many plays the read brought in.
    pub(crate) plays_read: u64,
    /// Its logs, of a device that is not set up: none of it is kept until a
    /// person says that it is.
    pub(crate) logs: Arc<Vec<NamedLog>>,
    /// Whether that is all of them (for log-based players) or whether counter
    /// ingestion completed (for counter-based players).
    pub(crate) logs_read: Logs,
    /// Live usage counters observed during this session's read on a
    /// counter-based player, reused by `Copying` for replace carry without a
    /// second USB read.
    pub(crate) live_usage: Option<HashMap<ObjectKey, CarryUsage>>,
}

/// Why a device is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Trigger {
    /// It was attached.
    Attached,
    /// The library changed.
    Library,
    /// What was read of it was let go of, and it is here still.
    Again,
}

/// Why a read came to nothing.
#[derive(Debug)]
pub(crate) enum ReadFailed {
    Device(DeviceError),
    Engine(Error),
    /// It was given up as it went on.
    Stopped,
    /// The server is stopping, or holds no library.
    Closed,
}

impl std::fmt::Display for ReadFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Device(error) => error.fmt(f),
            Self::Engine(error) => error.fmt(f),
            Self::Stopped => f.write_str("the read was stopped"),
            Self::Closed => f.write_str("the server is stopping"),
        }
    }
}

impl From<DeviceError> for ReadFailed {
    fn from(error: DeviceError) -> Self {
        Self::Device(error)
    }
}

impl From<Error> for ReadFailed {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

/// Reads a device on a thread of its own, unless something is done with it
/// already, and starts what its settings say comes after.
pub(crate) fn start(core: &Arc<Core>, device: &Arc<Device>, trigger: Trigger) {
    let devices = core.synced();
    if devices.stopping() || !devices.claim(device, DeviceActivity::Reading) {
        return;
    }
    devices.changed(device, &[DeviceChange::State]);
    let spawned = {
        let (core, device) = (Arc::clone(core), Arc::clone(device));
        devices.spawn("ritornel-device-read", move || {
            let planned = read_and_plan(&core, &device);
            core.device_done(&device);
            if let Some(planned) = planned
                && starts_itself(&planned, trigger)
            {
                run::start_unattended(&core, &device, &planned);
            }
        })
    };
    if let Err(failed) = spawned {
        log_failed(device.id, "a device could not be read", &failed);
        core.device_idle(device);
    }
}

/// Whether a sync starts by itself after a read.
fn starts_itself(planned: &plan::Planned, trigger: Trigger) -> bool {
    let settings = &planned.target.settings;
    let asked = match trigger {
        Trigger::Attached => {
            settings.on_connect == Some(DeviceOnConnect::Sync)
                || settings.on_library_change == Some(DeviceOnLibraryChange::Sync)
        }
        Trigger::Library => settings.on_library_change == Some(DeviceOnLibraryChange::Sync),
        Trigger::Again => false,
    };
    asked && planned.may_start_itself()
}

/// Reads a device that is claimed, and plans the next sync of it. What goes
/// wrong is said of the device.
pub(crate) fn read_and_plan(core: &Core, device: &Device) -> Option<plan::Planned> {
    match read(core, device, None, &|| core.synced().stopping()) {
        Ok((read, _)) => {
            let mut changed = vec![DeviceChange::State];
            if read.plays_read > 0 {
                changed.push(DeviceChange::Plays);
                core.wake_scrobbler();
            }
            {
                let mut state = device.state();
                state.read = Some(Arc::new(read));
                state.problem = None;
                state.trouble = None;
            }
            core.synced().changed(device, &changed);
            match core.with_library(|server, library| plan::replan(core, server, library, device)) {
                Some(Ok(planned)) => Some(planned),
                Some(Err(failed)) => {
                    log_failed(device.id, "a sync could not be planned", &failed);
                    None
                }
                None => None,
            }
        }
        Err(failed) => {
            let gone = matches!(failed, ReadFailed::Device(DeviceError::Detached));
            let unsupported_driver =
                matches!(failed, ReadFailed::Device(DeviceError::UnsupportedDriver));
            if matches!(failed, ReadFailed::Closed | ReadFailed::Stopped) {
                return None;
            }
            log_failed(device.id, "a device could not be read", &failed);
            let mut state = device.state();
            state.read = None;
            if unsupported_driver {
                state.problem = Some(DeviceProblemReason::UnsupportedDriver);
                state.trouble = None;
            } else if !gone {
                state.problem = None;
                state.trouble = Some((DeviceAttentionCode::ReadFailed, core.now_ms()));
            }
            drop(state);
            core.synced().changed(device, &[DeviceChange::State]);
            if gone {
                // The next look says that it is away.
                core.look_at_devices();
            }
            None
        }
    }
}

/// Reads a device that is claimed, in a session of its own, until `stopped`
/// says that it is given up.
pub(crate) fn read(
    core: &Core,
    device: &Device,
    run: Option<Id>,
    stopped: &dyn Fn() -> bool,
) -> Result<(ReadNow, Open), ReadFailed> {
    let here = device
        .state()
        .here
        .clone()
        .ok_or(ReadFailed::Device(DeviceError::Detached))?;
    let target = core
        .with_library(|_, library| library.sync_target(device.id))
        .ok_or(ReadFailed::Closed)??
        .ok_or(ReadFailed::Engine(Error::NotFound("no such device")))?;
    let mut open = Open {
        session: here.driver.open_attachment(&here.attachment)?,
        id: core.new_token()?,
    };
    let read = read_session(core, device, &here, &target, &mut open, run, stopped)?;
    Ok((read, open))
}

fn read_session(
    core: &Core,
    device: &Device,
    here: &Here,
    target: &SyncTarget,
    open: &mut Open,
    run: Option<Id>,
    stopped: &dyn Fn() -> bool,
) -> Result<ReadNow, ReadFailed> {
    let (session, id) = (&mut open.session, open.id);
    let probe = session.probe()?;
    let storage = session.storage()?;
    let marker = session.read_marker(Marker::Root)?;
    let inventory = core.new_token()?;
    let objects = take_inventory(session.as_mut(), target, inventory, stopped)?;
    let inventory_at_ms = core.now_ms();
    let description = here.driver.description();
    let key_kind = description.key_kind;
    let logs_plays = description.has_play_log();
    let reads_plays = description.reads_plays();
    let probe = stored(here, &probe, &storage, inventory_at_ms);

    let (state, in_doubt, live_keys) = core
        .with_library(|_, library| -> Result<_, Error> {
            library.record_sync_read(
                target.id,
                ReadRecord {
                    capacity_bytes: storage.total_bytes,
                    free_bytes: storage.free_bytes,
                    probe: probe.clone(),
                    whole: !reads_plays,
                },
            )?;
            let state = library.sync_marker(target.id, marker.as_deref())?;
            // What is in doubt is of this storage only.
            let in_doubt = if state.needs_adopting() {
                Vec::new()
            } else {
                library.sync_in_doubt(target.id, key_kind)?
            };
            let live_keys: HashSet<ObjectKey> = if in_doubt
                .iter()
                .any(|doubt| matches!(doubt.target, DoubtTarget::ByContent { .. }))
            {
                library
                    .sync_recorded(target.id, key_kind)?
                    .0
                    .into_iter()
                    .map(|baseline| baseline.object_key)
                    .collect()
            } else {
                HashSet::new()
            };
            Ok((state, in_doubt, live_keys))
        })
        .ok_or(ReadFailed::Closed)??;

    if !in_doubt.is_empty() {
        let found = settle_lookup(session.as_mut(), &objects, &live_keys, &in_doubt, stopped)?;
        let settled = core
            .with_library(|_, library| {
                library.sync_settle(target.id, key_kind, description.play_source, found)
            })
            .ok_or(ReadFailed::Closed)??;
        if settled.done > 0 || settled.not_done > 0 || settled.conflicts > 0 {
            core.synced().changed(device, &[DeviceChange::Music]);
        }
        info!(
            device = %target.id,
            done = settled.done,
            not_done = settled.not_done,
            conflicts = settled.conflicts,
            "what the last run left is settled"
        );
    }
    let (baselines, doubted) = core
        .with_library(|_, library| library.sync_recorded(target.id, key_kind))
        .ok_or(ReadFailed::Closed)??;
    let baselines = if state.needs_adopting() {
        Vec::new()
    } else {
        baselines
    };
    let (ask, mut sign) = reads_needed(&baselines, &objects, &doubted);
    if stopped() {
        return Err(ReadFailed::Stopped);
    }
    let found = session.stat(&ask)?;
    if stopped() {
        return Err(ReadFailed::Stopped);
    }
    let asked: BTreeMap<ObjectKey, Option<Object>> = ask.iter().cloned().zip(found).collect();
    // A doubted or length-changed object that was absent from inventory but
    // returned by `stat` still needs its signature verified before the planner
    // or play reader may trust it.
    for baseline in &baselines {
        let key = &baseline.object_key;
        if let Some(Some(object)) = asked.get(key)
            && (object.bytes != baseline.signature.bytes || doubted.contains(key))
            && !sign.contains(key)
        {
            sign.push(key.clone());
        }
    }
    let mut signed = BTreeMap::new();
    for key in &sign {
        if stopped() {
            return Err(ReadFailed::Stopped);
        }
        let signature = match signature(session.as_mut(), key) {
            Ok(found) => found,
            Err(error @ (DeviceError::Unsupported | DeviceError::Io(_))) => {
                warn!(
                    device = %target.id,
                    key = %key.to_storage(),
                    %error,
                    "could not read a device file's signature"
                );
                None
            }
            Err(error) => return Err(error.into()),
        };
        signed.insert(key.clone(), signature);
    }
    let seen = Seen {
        objects,
        asked,
        signed,
    };
    // Read logs whenever play reading is on, or when adoption (`set_up` /
    // `begin_again`) must baseline raw log bytes regardless of `read_plays`.
    let keeps = target.setup == DeviceSetup::Ready && target.settings.read_plays;
    let needs_baseline = target.setup == DeviceSetup::New || state.needs_adopting();
    let (logs, mut logs_read) = if !reads_plays {
        (Vec::new(), Logs::Read)
    } else if !logs_plays {
        (
            Vec::new(),
            if needs_baseline {
                Logs::Read
            } else {
                Logs::NotAsked
            },
        )
    } else if keeps || needs_baseline {
        read_logs(session.as_mut(), stopped)?
    } else {
        (Vec::new(), Logs::NotAsked)
    };
    // A play of a file that was in doubt is of what it was found to be, and
    // is kept before anything on the device is planned for or changed. When the
    // marker does not verify this storage (`needs_adopting`), hold the raw logs
    // for `begin_again` to baseline instead of ingesting against the old epoch.
    let mut plays_read = if keeps && !state.needs_adopting() && !logs.is_empty() {
        core.with_library(|_, library| -> Result<u64, Error> {
            // It may have been told to keep none since.
            let wanted = library.sync_target(target.id)?.is_some_and(|target| {
                target.setup == DeviceSetup::Ready && target.settings.read_plays
            });
            if !wanted {
                return Ok(0);
            }
            let evidence = DeviceLogInventory {
                changed_objects: seen.changed_objects(&baselines),
                run,
            };
            let zone = probe.host_zone.clone().or_else(|| SystemTimekeeper.zone());
            let reads: Vec<DeviceLogRead<'_>> = logs
                .iter()
                .map(|(name, bytes)| {
                    log_read(core, target.id, &probe, zone.as_deref(), name, bytes)
                })
                .collect();
            ingest(library, &reads, here, &evidence)
        })
        .ok_or(ReadFailed::Closed)??
    } else {
        0
    };
    if device.state().here.is_none() {
        if plays_read > 0 {
            core.wake_scrobbler();
            core.synced().changed(device, &[DeviceChange::Plays]);
        }
        return Err(ReadFailed::Device(DeviceError::Detached));
    }
    let mut live_usage = None;
    if keeps
        && !state.needs_adopting()
        && let PlaySource::Counters { heart_rating } = description.play_source
    {
        if stopped() {
            return Err(ReadFailed::Stopped);
        }
        let verified_keys = seen.verified_keys(&baselines, &doubted);
        let counters = session.play_counters().ok_or(DeviceError::Unsupported)?;
        let usage = counters.read_usage()?;
        let usage_map: HashMap<ObjectKey, CarryUsage> = usage
            .iter()
            .map(|entry| {
                (
                    entry.key.clone(),
                    CarryUsage {
                        play_count: entry.play_count,
                        rating: entry.rating,
                    },
                )
            })
            .collect();
        live_usage = Some(usage_map);
        let entries: Vec<CounterEntry> = usage
            .into_iter()
            .filter(|entry| verified_keys.contains(&entry.key))
            .map(|entry| CounterEntry {
                object_key: entry.key.to_storage(),
                play_count: entry.play_count,
                rating: entry.rating,
            })
            .collect();
        let absent_objects = seen.absent_objects(&baselines);
        let (plays, ingested, closed_predecessors) = core
            .with_library(|_, library| -> Result<_, Error> {
                let wanted = library.sync_target(target.id)?.is_some_and(|target| {
                    target.setup == DeviceSetup::Ready && target.settings.read_plays
                });
                if !wanted {
                    return Ok((0, false, 0));
                }
                let closed = if absent_objects.is_empty() {
                    0
                } else {
                    library.sync_close_absent_predecessors(target.id, &absent_objects)?
                };
                let done = library
                    .history()
                    .ingest_device_counters(&DeviceCounterRead {
                        target: target.id,
                        host: core.server_id(),
                        entries: &entries,
                        heart_rating,
                        run,
                    })?;
                if done.plays > 0 || done.loves > 0 {
                    info!(
                        device = %target.id,
                        plays = done.plays,
                        loves = done.loves,
                        "usage counters are read from a device"
                    );
                }
                Ok((done.plays, true, closed))
            })
            .ok_or(ReadFailed::Closed)??;
        if closed_predecessors > 0 {
            core.synced().changed(device, &[DeviceChange::Music]);
        }
        if ingested {
            logs_read = Logs::Read;
        }
        plays_read = plays;
    }
    if device.state().here.is_none() {
        if plays_read > 0 {
            core.wake_scrobbler();
            core.synced().changed(device, &[DeviceChange::Plays]);
        }
        return Err(ReadFailed::Device(DeviceError::Detached));
    }
    Ok(ReadNow {
        session: id,
        inventory,
        inventory_at_ms,
        seen,
        storage,
        probe,
        marker,
        state,
        plays_read,
        logs: Arc::new(if needs_baseline { logs } else { Vec::new() }),
        logs_read,
        live_usage,
    })
}

/// Looks up each action in `in_doubt` on the device: by key when the
/// destination key was known before write, or by unambiguous 1-to-1 content
/// match against unrecorded, non-excluded objects in `objects` when the device
/// assigns persistent keys on write.
fn settle_lookup(
    session: &mut dyn DeviceSession,
    objects: &[Object],
    live_keys: &HashSet<ObjectKey>,
    in_doubt: &[Doubt],
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<DoubtFound>, ReadFailed> {
    let mut demand: HashMap<Expected, usize> = HashMap::new();
    for doubt in in_doubt {
        if let DoubtTarget::ByContent { expected, .. } = &doubt.target {
            *demand.entry(*expected).or_insert(0) += 1;
        }
    }
    let mut checked: HashMap<ObjectKey, Option<Expected>> = HashMap::new();
    let mut claimed: HashSet<ObjectKey> = HashSet::new();
    let mut read_key = |session: &mut dyn DeviceSession,
                        key: &ObjectKey|
     -> Result<Option<Expected>, ReadFailed> {
        if let Some(cached) = checked.get(key) {
            return Ok(*cached);
        }
        if stopped() {
            return Err(ReadFailed::Stopped);
        }
        let found = whole(session, key)?;
        checked.insert(key.clone(), found);
        Ok(found)
    };
    let mut results = Vec::with_capacity(in_doubt.len());
    for doubt in in_doubt {
        if stopped() {
            return Err(ReadFailed::Stopped);
        }
        let old = match &doubt.old_key {
            Some(key) => read_key(session, key)?,
            None => None,
        };
        let (new, metadata_unverified) = match &doubt.target {
            DoubtTarget::None => (None, false),
            DoubtTarget::Key(key) => (
                read_key(session, key)?.map(|found| (key.clone(), found)),
                false,
            ),
            DoubtTarget::ByContent {
                expected,
                exclude_keys,
            } => {
                // If multiple in-doubt writes expect identical bytes, ownership
                // between them is ambiguous: leave any matching object unmanaged.
                if demand.get(expected).copied().unwrap_or(0) != 1 {
                    (None, false)
                } else {
                    let mut matched: Option<ObjectKey> = None;
                    let mut ambiguous = false;
                    for object in objects {
                        if object.bytes != expected.signature.bytes
                            || live_keys.contains(&object.key)
                            || exclude_keys.contains(&object.key)
                            || claimed.contains(&object.key)
                        {
                            continue;
                        }
                        if stopped() {
                            return Err(ReadFailed::Stopped);
                        }
                        if whole_if(session, &object.key, Some(*expected))? == Some(*expected) {
                            if matched.is_some() {
                                ambiguous = true;
                                break;
                            }
                            matched = Some(object.key.clone());
                        }
                    }
                    if !ambiguous && let Some(key) = matched {
                        claimed.insert(key.clone());
                        (Some((key, *expected)), true)
                    } else {
                        (None, false)
                    }
                }
            }
        };
        results.push(DoubtFound {
            row: doubt.row,
            new,
            metadata_unverified,
            old,
        });
    }
    Ok(results)
}

/// The signature of what is at `key`: `None` where nothing is. What is there
/// and cannot be signed, such as a link, is signed as nothing Ritornel wrote
/// ever is, so that it stands as something else.
fn signature(
    session: &mut dyn DeviceSession,
    key: &ObjectKey,
) -> Result<Option<Signature>, DeviceError> {
    match session.signature(key) {
        Ok(found) => Ok(Some(found)),
        Err(DeviceError::NotFound) => Ok(None),
        Err(DeviceError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput => {
            Ok(session
                .stat(std::slice::from_ref(key))?
                .into_iter()
                .flatten()
                .next()
                .map(|object| Signature {
                    bytes: object.bytes,
                    sampled: ritornel_sync::device::Digest([0; 32]),
                }))
        }
        Err(error) => Err(error),
    }
}

/// What is at `key`, read whole: `None` where nothing is. What is there and
/// cannot be read, such as a link, is as nothing Ritornel wrote ever is.
pub(super) fn whole(
    session: &mut dyn DeviceSession,
    key: &ObjectKey,
) -> Result<Option<Expected>, DeviceError> {
    match session.whole(key) {
        Ok(found) => Ok(Some(found)),
        Err(DeviceError::NotFound) => Ok(None),
        Err(DeviceError::Io(error)) if error.kind() == std::io::ErrorKind::InvalidInput => {
            Ok(signature(session, key)?.map(unread))
        }
        Err(error) => Err(error),
    }
}

/// What is at `key`, read whole only where its signature is what `meant`'s is:
/// anything else is told from it by that.
pub(super) fn whole_if(
    session: &mut dyn DeviceSession,
    key: &ObjectKey,
    meant: Option<Expected>,
) -> Result<Option<Expected>, DeviceError> {
    match signature(session, key)? {
        Some(found) if meant.is_some_and(|meant| meant.signature == found) => whole(session, key),
        found => Ok(found.map(unread)),
    }
}

/// What has this signature, and the digest of nothing Ritornel wrote.
fn unread(signature: Signature) -> Expected {
    Expected {
        signature,
        digest: ritornel_sync::device::Digest([0; 32]),
    }
}

fn take_inventory(
    session: &mut dyn DeviceSession,
    target: &SyncTarget,
    inventory: Token,
    stopped: &dyn Fn() -> bool,
) -> Result<Vec<Object>, ReadFailed> {
    let scope = InventoryScope {
        inventory,
        music_root: ObjectPath::new(&target.music_root),
    };
    let (mut objects, mut cursor) = (Vec::new(), None);
    loop {
        if stopped() {
            return Err(ReadFailed::Stopped);
        }
        let page = match session.inventory(&scope, cursor, stopped) {
            Err(DeviceError::Cancelled) => return Err(ReadFailed::Stopped),
            page => page?,
        };
        objects.extend(page.objects);
        cursor = page.next;
        if cursor.is_none() {
            return Ok(objects);
        }
    }
}

/// What a device's logs hold, each as long as it was when they were listed:
/// what is added to one meanwhile is read the next time. One that is too long
/// is left out, and said.
fn read_logs(
    session: &mut dyn DeviceSession,
    stopped: &dyn Fn() -> bool,
) -> Result<(Vec<NamedLog>, Logs), ReadFailed> {
    let (mut logs, mut read) = (Vec::new(), Logs::Read);
    // A driver that says it keeps logs and gives none is not read as empty.
    let source = session.play_log().ok_or(DeviceError::Unsupported)?;
    for log in source.play_logs()? {
        if log.bytes > LOG_MAX {
            warn!(log = %log.name, bytes = log.bytes, "a log is too long to be read");
            read = Logs::TooLong;
            continue;
        }
        let mut bytes = Vec::new();
        loop {
            if stopped() {
                return Err(ReadFailed::Stopped);
            }
            let left = log.bytes.saturating_sub(bytes.len() as u64);
            let block = usize::try_from(left).unwrap_or(LOG_BLOCK).min(LOG_BLOCK);
            if block == 0 {
                break;
            }
            let part = source.read_play_log(&log.name, bytes.len() as u64, block)?;
            if part.is_empty() {
                break;
            }
            bytes.extend(part.into_iter().take(block));
        }
        logs.push((log.name, bytes));
    }
    Ok((logs, read))
}

fn log_read<'a>(
    core: &Core,
    target: Id,
    probe: &StoredProbe,
    host_zone: Option<&'a str>,
    log: &'a str,
    bytes: &'a [u8],
) -> DeviceLogRead<'a> {
    DeviceLogRead {
        target,
        log,
        bytes,
        host: core.server_id(),
        clock: probe
            .device_ms
            .zip(probe.host_ms)
            .map(|(device_ms, host_ms)| ritornel_sync::device::ClockPair { device_ms, host_ms }),
        host_zone,
    }
}

/// Archives raw pre-adoption log bytes at epoch start with zero observations,
/// regardless of `read_plays`.
pub(super) fn baseline(
    core: &Core,
    library: &LibraryStore,
    target: Id,
    probe: &StoredProbe,
    logs: &[NamedLog],
) -> Result<(), Error> {
    let zone = probe.host_zone.clone().or_else(|| SystemTimekeeper.zone());
    for (name, bytes) in logs {
        let read = log_read(core, target, probe, zone.as_deref(), name, bytes);
        library.history().baseline_device_log(&read)?;
    }
    Ok(())
}

/// Keeps what is new of a device's logs, and says how many plays that is.
fn ingest(
    library: &LibraryStore,
    reads: &[DeviceLogRead<'_>],
    here: &Here,
    evidence: &DeviceLogInventory,
) -> Result<u64, Error> {
    let ingested = library
        .history()
        .ingest_device_logs(reads, here.driver.as_ref(), evidence)?;
    let mut lines = 0;
    for (read, done) in reads.iter().zip(ingested) {
        if done.lines > 0 {
            info!(
                device = %read.target,
                log = %read.log,
                lines = done.lines,
                matched = done.matched,
                "plays are read from a device"
            );
        }
        if done.possible_repeats > 0 {
            warn!(device = %read.target, repeats = done.possible_repeats, "lines of a log may be copies");
        }
        lines += done.lines;
    }
    Ok(lines)
}

fn stored(here: &Here, probe: &Probe, storage: &Storage, now_ms: i64) -> StoredProbe {
    StoredProbe {
        read_at_ms: now_ms,
        model: probe.model.clone(),
        firmware: probe.firmware.clone(),
        mode: probe.mode.clone(),
        logging: match probe.logging {
            Logging::On => DeviceLogging::On,
            Logging::Off => DeviceLogging::Off,
            Logging::Unknown => DeviceLogging::Unknown,
        },
        device_ms: probe.clock.map(|clock| clock.device_ms),
        host_ms: probe.clock.map(|clock| clock.host_ms),
        log_clock: probe.log_clock.map(|clock| match clock {
            ritornel_sync::device::LogClock::Local => DeviceLogClock::Local,
            ritornel_sync::device::LogClock::Utc => DeviceLogClock::Utc,
        }),
        host_zone: SystemTimekeeper.zone(),
        notes: probe.notes.clone(),
        filesystem: here.filesystem().map(str::to_owned),
        speed: here.usb_speed().map(str::to_owned),
        cluster_bytes: storage.cluster_bytes,
        raw: probe.raw.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use ritornel_sync::device::{
        Authority, Close, InventoryPage, PlayLog, PlayLogSource, Progress, Put, Result,
    };

    use super::*;

    /// A device that holds nothing but logs, each `said` long as it is listed.
    struct Holding {
        said: Vec<(&'static str, u64)>,
        bytes: usize,
        reads: Cell<usize>,
    }

    impl DeviceSession for Holding {
        fn probe(&mut self) -> Result<Probe> {
            Err(DeviceError::Unsupported)
        }
        fn inventory(
            &mut self,
            _: &InventoryScope,
            _: Option<u64>,
            _: &dyn Fn() -> bool,
        ) -> Result<InventoryPage> {
            Err(DeviceError::Unsupported)
        }
        fn stat(&mut self, _: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
            Err(DeviceError::Unsupported)
        }
        fn read_range(&mut self, _: &ObjectKey, _: u64, _: usize) -> Result<Vec<u8>> {
            Err(DeviceError::Unsupported)
        }
        fn signature(&mut self, _: &ObjectKey) -> Result<Signature> {
            Err(DeviceError::Unsupported)
        }
        fn whole(&mut self, _: &ObjectKey) -> Result<Expected> {
            Err(DeviceError::Unsupported)
        }
        fn storage(&mut self) -> Result<Storage> {
            Err(DeviceError::Unsupported)
        }
        fn read_marker(&mut self, _: Marker) -> Result<Option<String>> {
            Err(DeviceError::Unsupported)
        }
        fn put(&mut self, _: &Authority, _: Put<'_>, _: &dyn Progress) -> Result<Object> {
            Err(DeviceError::Unsupported)
        }
        fn delete(&mut self, _: &Authority, _: &ObjectKey, _: Signature) -> Result<()> {
            Err(DeviceError::Unsupported)
        }
        fn write_marker(&mut self, _: &Authority, _: Marker, _: &str) -> Result<()> {
            Err(DeviceError::Unsupported)
        }
        fn remove_marker(&mut self, _: &Authority, _: Marker) -> Result<()> {
            Err(DeviceError::Unsupported)
        }
        fn clear_partial(&mut self, _: &Authority) -> Result<()> {
            Err(DeviceError::Unsupported)
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
        fn close(self: Box<Self>, _: Close) -> Result<()> {
            Ok(())
        }
        fn play_log(&mut self) -> Option<&mut dyn PlayLogSource> {
            Some(self)
        }
    }

    impl PlayLogSource for Holding {
        fn play_logs(&mut self) -> Result<Vec<PlayLog>> {
            let log = |(name, bytes): &(&str, u64)| PlayLog {
                name: (*name).to_owned(),
                bytes: *bytes,
            };
            Ok(self.said.iter().map(log).collect())
        }
        fn read_play_log(&mut self, _: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
            self.reads.set(self.reads.get() + 1);
            let left = self.bytes.saturating_sub(usize::try_from(offset).unwrap());
            Ok(vec![b'.'; left.min(len)])
        }
    }

    #[test]
    fn a_log_is_read_as_long_as_it_was_listed_and_not_where_that_is_too_long() {
        let mut device = Holding {
            said: vec![
                ("grows", 3),
                ("shrank", 10 * LOG_BLOCK as u64),
                ("too long", LOG_MAX + 1),
            ],
            bytes: LOG_BLOCK + 7,
            reads: Cell::new(0),
        };
        let (logs, read) = read_logs(&mut device, &|| false).unwrap();
        assert_eq!(read, Logs::TooLong);
        let logs: Vec<(String, usize)> = logs
            .into_iter()
            .map(|(name, bytes)| (name, bytes.len()))
            .collect();
        assert_eq!(
            logs,
            [
                ("grows".to_owned(), 3),
                ("shrank".to_owned(), LOG_BLOCK + 7)
            ]
        );
        // One block of the first, and of the second two and where it ends.
        assert_eq!(device.reads.get(), 4);
    }

    #[test]
    fn a_log_is_given_up_between_two_blocks() {
        let mut device = Holding {
            said: vec![("long", 10 * LOG_BLOCK as u64)],
            bytes: 10 * LOG_BLOCK,
            reads: Cell::new(0),
        };
        let asked = Cell::new(0);
        let stopped = || {
            asked.set(asked.get() + 1);
            asked.get() > 2
        };
        let read = read_logs(&mut device, &stopped);
        assert!(matches!(read, Err(ReadFailed::Stopped)));
        assert_eq!(device.reads.get(), 2);
    }

    #[test]
    fn no_log_source_is_unsupported_and_an_empty_one_is_read() {
        let mut none = InMemory {
            files: HashMap::new(),
            whole_calls: Cell::new(0),
        };
        let read = read_logs(&mut none, &|| false);
        assert!(matches!(
            read,
            Err(ReadFailed::Device(DeviceError::Unsupported))
        ));
        let mut empty = Holding {
            said: Vec::new(),
            bytes: 0,
            reads: Cell::new(0),
        };
        let (logs, read) = read_logs(&mut empty, &|| false).unwrap();
        assert!(logs.is_empty());
        assert_eq!(read, Logs::Read);
    }

    struct InMemory {
        files: HashMap<ObjectKey, Vec<u8>>,
        whole_calls: Cell<usize>,
    }

    impl InMemory {
        fn expected_of(bytes: &[u8]) -> Expected {
            let mut raw = [0u8; 32];
            for (i, byte) in bytes.iter().enumerate() {
                raw[i % 32] = raw[i % 32].wrapping_add(byte.wrapping_add(i as u8));
            }
            let digest = ritornel_sync::device::Digest(raw);
            Expected {
                signature: Signature {
                    bytes: bytes.len() as u64,
                    sampled: digest,
                },
                digest,
            }
        }
    }

    impl DeviceSession for InMemory {
        fn probe(&mut self) -> Result<Probe> {
            Err(DeviceError::Unsupported)
        }
        fn inventory(
            &mut self,
            _: &InventoryScope,
            _: Option<u64>,
            _: &dyn Fn() -> bool,
        ) -> Result<InventoryPage> {
            Err(DeviceError::Unsupported)
        }
        fn stat(&mut self, _: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
            Err(DeviceError::Unsupported)
        }
        fn read_range(&mut self, _: &ObjectKey, _: u64, _: usize) -> Result<Vec<u8>> {
            Err(DeviceError::Unsupported)
        }
        fn signature(&mut self, key: &ObjectKey) -> Result<Signature> {
            self.files
                .get(key)
                .map(|bytes| Self::expected_of(bytes).signature)
                .ok_or(DeviceError::NotFound)
        }
        fn whole(&mut self, key: &ObjectKey) -> Result<Expected> {
            self.whole_calls.set(self.whole_calls.get() + 1);
            self.files
                .get(key)
                .map(|bytes| Self::expected_of(bytes))
                .ok_or(DeviceError::NotFound)
        }
        fn storage(&mut self) -> Result<Storage> {
            Err(DeviceError::Unsupported)
        }
        fn read_marker(&mut self, _: Marker) -> Result<Option<String>> {
            Ok(None)
        }
        fn put(&mut self, _: &Authority, _: Put<'_>, _: &dyn Progress) -> Result<Object> {
            Err(DeviceError::Unsupported)
        }
        fn delete(&mut self, _: &Authority, _: &ObjectKey, _: Signature) -> Result<()> {
            Err(DeviceError::Unsupported)
        }
        fn write_marker(&mut self, _: &Authority, _: Marker, _: &str) -> Result<()> {
            Err(DeviceError::Unsupported)
        }
        fn remove_marker(&mut self, _: &Authority, _: Marker) -> Result<()> {
            Err(DeviceError::Unsupported)
        }
        fn clear_partial(&mut self, _: &Authority) -> Result<()> {
            Ok(())
        }
        fn flush(&mut self) -> Result<()> {
            Ok(())
        }
        fn close(self: Box<Self>, _: Close) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn settle_lookup_matches_unambiguous_content_and_respects_exclusions() {
        let wanted_bytes = b"newly uploaded mp3 bytes".to_vec();
        let other_same_len = b"some other song same len".to_vec();
        assert_eq!(wanted_bytes.len(), other_same_len.len());
        let expected = InMemory::expected_of(&wanted_bytes);

        let live_key = ObjectKey::Persistent(1);
        let pre_existing_unmanaged = ObjectKey::Persistent(2);
        let wrong_key = ObjectKey::Persistent(3);
        let landed_key = ObjectKey::Persistent(4);
        let mut session = InMemory {
            files: HashMap::from([
                (live_key.clone(), wanted_bytes.clone()),
                (pre_existing_unmanaged.clone(), wanted_bytes.clone()),
                (wrong_key.clone(), other_same_len),
                (landed_key.clone(), wanted_bytes.clone()),
            ]),
            whole_calls: Cell::new(0),
        };
        let obj = |key: &ObjectKey| Object {
            key: key.clone(),
            path: "01 Track.mp3".to_owned(),
            bytes: wanted_bytes.len() as u64,
            modified_ms: None,
        };
        let objects = vec![
            obj(&live_key),
            obj(&pre_existing_unmanaged),
            obj(&wrong_key),
            obj(&landed_key),
        ];
        let live_keys = HashSet::from([live_key.clone()]);

        // Unambiguous single doubt excludes live_key AND pre_existing_unmanaged, claiming landed_key.
        let single = vec![Doubt {
            row: 10,
            target: DoubtTarget::ByContent {
                expected,
                exclude_keys: vec![pre_existing_unmanaged.clone()],
            },
            old_key: None,
        }];
        let found = settle_lookup(&mut session, &objects, &live_keys, &single, &|| false).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].row, 10);
        assert_eq!(found[0].new, Some((landed_key.clone(), expected)));
        assert!(found[0].metadata_unverified);
        // whole() was called only once (for landed_key); live, excluded, and wrong-sig skipped it.
        assert_eq!(session.whole_calls.get(), 1);

        // If the write never landed (only live + excluded unmanaged exist), recovery claims nothing.
        let before_upload = vec![
            obj(&live_key),
            obj(&pre_existing_unmanaged),
            obj(&wrong_key),
        ];
        let found =
            settle_lookup(&mut session, &before_upload, &live_keys, &single, &|| false).unwrap();
        assert_eq!(found[0].new, None);
        assert!(!found[0].metadata_unverified);

        // Two doubts expecting identical bytes are ambiguous: neither claims landed_key.
        let two_doubts = vec![
            Doubt {
                row: 10,
                target: DoubtTarget::ByContent {
                    expected,
                    exclude_keys: vec![pre_existing_unmanaged.clone()],
                },
                old_key: None,
            },
            Doubt {
                row: 11,
                target: DoubtTarget::ByContent {
                    expected,
                    exclude_keys: vec![pre_existing_unmanaged.clone()],
                },
                old_key: None,
            },
        ];
        let found =
            settle_lookup(&mut session, &objects, &live_keys, &two_doubts, &|| false).unwrap();
        assert_eq!(found[0].new, None);
        assert_eq!(found[1].new, None);

        // Two unexcluded matching objects for one doubt are also ambiguous: claim neither.
        let extra_key = ObjectKey::Persistent(5);
        session
            .files
            .insert(extra_key.clone(), wanted_bytes.clone());
        let two_candidates = vec![
            obj(&live_key),
            obj(&pre_existing_unmanaged),
            obj(&landed_key),
            obj(&extra_key),
        ];
        let found = settle_lookup(&mut session, &two_candidates, &live_keys, &single, &|| {
            false
        })
        .unwrap();
        assert_eq!(found[0].new, None);
        assert!(!found[0].metadata_unverified);
    }
}
