//! Reading a device: what it says it is, what is on it, its logs, and what
//! the last run left on it. Nothing is written to it.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use ritornel_contract::{
    SyncDeviceActivity, SyncDeviceChange, SyncDeviceFirstPlays, SyncDeviceLogging,
    SyncDeviceOnConnect, SyncDeviceOnLibraryChange, SyncDeviceSetup,
};
use ritornel_device::{
    DeviceError, DeviceSession, Expected, InventoryScope, Logging, Marker, Object, ObjectKey,
    ObjectPath, Probe, Signature, Storage, Token,
};
use ritornel_engine::sync::{MarkerState, ReadRecord, Seen, StoredProbe, SyncTarget, reads_needed};
use ritornel_engine::{
    DeviceLogRead, Error, Id, LibraryStore, ServerStore, SystemTimekeeper, Timekeeper,
};
use tracing::{info, warn};

use super::{Device, Here, Open, log_failed, plan, run};
use crate::dispatch::Core;

/// How much of a log is read at a time.
const LOG_BLOCK: usize = 1 << 20;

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
    pub(crate) logs: Arc<Vec<(String, Vec<u8>)>>,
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
    /// The server is stopping, or holds no library.
    Closed,
}

impl std::fmt::Display for ReadFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Device(error) => error.fmt(f),
            Self::Engine(error) => error.fmt(f),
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
    if devices.stopping() || !device.claim(SyncDeviceActivity::Reading) {
        return;
    }
    devices.changed(device, &[SyncDeviceChange::State]);
    let spawned = {
        let (core, device) = (Arc::clone(core), Arc::clone(device));
        devices.spawn("ritornel-device-read", move || {
            let planned = read_and_plan(&core, &device);
            core.device_idle(&device);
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
            settings.on_connect == Some(SyncDeviceOnConnect::Sync)
                || settings.on_library_change == Some(SyncDeviceOnLibraryChange::Sync)
        }
        Trigger::Library => settings.on_library_change == Some(SyncDeviceOnLibraryChange::Sync),
        Trigger::Again => false,
    };
    asked && planned.may_start_itself()
}

/// Reads a device that is claimed, and plans the next sync of it. What goes
/// wrong is said of the device.
pub(crate) fn read_and_plan(core: &Core, device: &Device) -> Option<plan::Planned> {
    match read(core, device) {
        Ok((read, _)) => {
            let mut changed = vec![SyncDeviceChange::State];
            if read.plays_read > 0 {
                changed.push(SyncDeviceChange::Plays);
                core.wake_scrobbler();
            }
            {
                let mut state = device.state();
                state.read = Some(Arc::new(read));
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
            if !matches!(failed, ReadFailed::Closed) {
                log_failed(device.id, "a device could not be read", &failed);
            }
            let mut state = device.state();
            state.read = None;
            if !gone {
                state.trouble = Some(("read_failed", core.now_ms()));
            }
            drop(state);
            core.synced().changed(device, &[SyncDeviceChange::State]);
            if gone {
                // The next look says that it is away.
                core.look_at_devices();
            }
            None
        }
    }
}

/// Reads a device that is claimed, in a session of its own.
pub(crate) fn read(core: &Core, device: &Device) -> Result<(ReadNow, Open), ReadFailed> {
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
        session: here.driver.open(&here.volume)?,
        id: core.new_token()?,
    };
    let read = read_session(core, device, &here, &target, &mut open)?;
    Ok((read, open))
}

fn read_session(
    core: &Core,
    device: &Device,
    here: &Here,
    target: &SyncTarget,
    open: &mut Open,
) -> Result<ReadNow, ReadFailed> {
    let (session, id) = (&mut open.session, open.id);
    let probe = session.probe()?;
    let storage = session.storage()?;
    let marker = session.read_marker(Marker::Root)?;
    let inventory = core.new_token()?;
    let objects = take_inventory(session.as_mut(), target, inventory)?;
    let inventory_at_ms = core.now_ms();
    let logs = read_logs(session.as_mut())?;
    let probe = stored(here, &probe, &storage, inventory_at_ms);

    // Plays and what was found are saved before anything else.
    // A player's log is kept once it is set up.
    let keeps = target.setup == SyncDeviceSetup::Ready && target.settings.read_plays;
    let logs_plays = here.driver.description().logs_plays;
    let (state, in_doubt, plays_read) = core
        .with_library(|_, library| -> Result<_, Error> {
            library.record_sync_read(
                target.id,
                ReadRecord {
                    capacity_bytes: storage.total_bytes,
                    free_bytes: storage.free_bytes,
                    probe: probe.clone(),
                    whole: !logs_plays,
                },
            )?;
            let plays = if keeps {
                ingest(core, library, target.id, here, &probe, &logs)?
            } else {
                0
            };
            let state = library.sync_marker(target.id, marker.as_deref())?;
            // What is in doubt is of this storage only.
            let in_doubt = if state.needs_adopting() {
                Vec::new()
            } else {
                library.sync_in_doubt(target.id)?
            };
            Ok((state, in_doubt, plays))
        })
        .ok_or(ReadFailed::Closed)??;

    if !in_doubt.is_empty() {
        let mut found = HashMap::new();
        for path in in_doubt {
            let there = match ObjectPath::new(&path) {
                Some(key) => whole(session.as_mut(), &ObjectKey::Path(key))?,
                None => None,
            };
            found.insert(path, there);
        }
        let settled = core
            .with_library(|_, library| library.sync_settle(target.id, found))
            .ok_or(ReadFailed::Closed)??;
        info!(
            device = %target.id,
            done = settled.done,
            not_done = settled.not_done,
            conflicts = settled.conflicts,
            "what the last run left is settled"
        );
    }
    if device.state().here.is_none() {
        return Err(ReadFailed::Device(DeviceError::Detached));
    }
    let (baselines, doubted) = core
        .with_library(|_, library| library.sync_recorded(target.id))
        .ok_or(ReadFailed::Closed)??;
    let baselines = if state.needs_adopting() {
        Vec::new()
    } else {
        baselines
    };
    let (ask, sign) = reads_needed(&baselines, &objects, &doubted);
    let asked: BTreeMap<String, Option<Object>> = ask
        .iter()
        .filter_map(path_of)
        .zip(session.stat(&ask)?)
        .collect();
    let mut signed = BTreeMap::new();
    for key in &sign {
        if let (Some(path), Some(found)) = (path_of(key), signature(session.as_mut(), key)?) {
            signed.insert(path, found);
        }
    }
    Ok(ReadNow {
        session: id,
        inventory,
        inventory_at_ms,
        seen: Seen {
            objects,
            asked,
            signed,
        },
        storage,
        probe,
        marker,
        state,
        plays_read,
        logs: Arc::new(if target.setup == SyncDeviceSetup::New {
            logs
        } else {
            Vec::new()
        }),
    })
}

pub(super) fn path_of(key: &ObjectKey) -> Option<String> {
    match key {
        ObjectKey::Path(path) => Some(path.as_str().to_owned()),
        ObjectKey::Persistent(_) => None,
    }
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
                    sampled: ritornel_device::Digest([0; 32]),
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
        digest: ritornel_device::Digest([0; 32]),
    }
}

fn take_inventory(
    session: &mut dyn DeviceSession,
    target: &SyncTarget,
    inventory: Token,
) -> Result<Vec<Object>, DeviceError> {
    let scope = InventoryScope {
        inventory,
        music_root: ObjectPath::new(&target.music_root),
    };
    let (mut objects, mut cursor) = (Vec::new(), None);
    loop {
        let page = session.inventory(&scope, cursor)?;
        objects.extend(page.objects);
        cursor = page.next;
        if cursor.is_none() {
            return Ok(objects);
        }
    }
}

fn read_logs(session: &mut dyn DeviceSession) -> Result<Vec<(String, Vec<u8>)>, DeviceError> {
    let mut logs = Vec::new();
    for log in session.play_logs()? {
        let mut bytes = Vec::new();
        loop {
            let part = session.read_play_log(&log.name, bytes.len() as u64, LOG_BLOCK)?;
            if part.is_empty() {
                break;
            }
            bytes.extend(part);
        }
        logs.push((log.name, bytes));
    }
    Ok(logs)
}

/// What a first sync of a device that is not set up would bring in: with
/// nothing kept, as it and the account plays are sent to are now.
pub(super) fn first_plays(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    target: Id,
    here: &Here,
    read: &ReadNow,
) -> Result<Option<SyncDeviceFirstPlays>, Error> {
    if read.logs.is_empty() {
        return Ok(None);
    }
    let sending = super::sending(server)?;
    let zone = SystemTimekeeper.zone();
    let mut sum = SyncDeviceFirstPlays {
        read: 0,
        matched: 0,
        to_scrobble: 0,
    };
    for (name, bytes) in read.logs.iter() {
        let log = log_read(core, target, &read.probe, zone.as_deref(), name, bytes);
        let one = library.preview_device_log(&log, here.driver.as_ref(), sending)?;
        sum.read += one.read;
        sum.matched += one.matched;
        sum.to_scrobble += one.to_scrobble;
    }
    Ok(Some(sum))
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
            .map(|(device_ms, host_ms)| ritornel_device::ClockPair { device_ms, host_ms }),
        host_zone,
    }
}

/// Keeps what is new of a device's logs, and says how many plays that is.
pub(super) fn ingest(
    core: &Core,
    library: &LibraryStore,
    target: Id,
    here: &Here,
    probe: &StoredProbe,
    logs: &[(String, Vec<u8>)],
) -> Result<u64, Error> {
    let zone = SystemTimekeeper.zone();
    let mut lines = 0;
    for (name, bytes) in logs {
        let read = log_read(core, target, probe, zone.as_deref(), name, bytes);
        let done = library.ingest_device_log(&read, here.driver.as_ref())?;
        if done.lines > 0 {
            info!(
                device = %target,
                log = %name,
                lines = done.lines,
                matched = done.matched,
                "plays are read from a device"
            );
        }
        if done.possible_repeats > 0 {
            warn!(device = %target, repeats = done.possible_repeats, "lines of a log may be copies");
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
            Logging::On => SyncDeviceLogging::On,
            Logging::Off => SyncDeviceLogging::Off,
            Logging::Unknown => SyncDeviceLogging::Unknown,
        },
        device_ms: probe.clock.map(|clock| clock.device_ms),
        host_ms: probe.clock.map(|clock| clock.host_ms),
        notes: probe.notes.clone(),
        filesystem: here.volume.filesystem.clone(),
        speed: here.volume.usb.as_ref().and_then(|usb| usb.speed.clone()),
        cluster_bytes: storage.cluster_bytes,
        raw: probe.raw.clone(),
    }
}
