//! The players and folders the library is synced to, on the hub they are
//! attached to. See "Devices" in docs/internals/server.md.
//!
//! One thread ([`tend`]) follows what is attached, and each read and each run
//! of a device has a thread of its own for as long as it takes. A device does
//! one thing at a time ([`DeviceActivity`]), which is claimed before the
//! thread that does it begins: the claim is the lease, held by this boot in
//! memory, and it is let go only once that thread has stopped writing.
//!
//! A session on a device is that thread's own and ends with what it does: a
//! session holds the device's root open, and a volume held open cannot be
//! ejected by the person whose it is.
//!
//! Locks are taken in one order: the databases, then a device's planning, then
//! its state.

mod attach;
mod plan;
mod read;
mod run;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ritornel_contract::{
    DeviceActivity, DeviceAttentionCode, DeviceChange, DeviceKind, DeviceOutcome,
    DeviceProblemReason, DeviceTrackRow, DevicesEvent, Event, Id, SyncActionErrorCode,
    SyncActionState, SyncRun, SyncRunState, SyncStep, SyncStepName, SyncStepState,
};
use ritornel_engine::sync::SyncTarget;
use ritornel_engine::{Error, SendingTo, ServerStore};
use ritornel_sync::device::mounted::Eject;
use ritornel_sync::device::{
    Attachment, DeviceDriver, DeviceSession, MtpEndpoint, Token, Volume, VolumeIdentity,
};
use tracing::{error, warn};

use crate::dispatch::{Core, lock};

pub(crate) use plan::{
    MUSIC_ROOT, NoPlan, Summary, description, format_offers, known_description, replan,
};
pub(crate) use read::{Logs, ReadNow};
pub(crate) use run::{JOB, RunParams, cancelled_unclaimed, run_of, start_job, start_run, stopping};

/// The volumes of the machine a server runs on.
pub trait VolumeHost: fmt::Debug + Send + Sync {
    /// Mounted removable volumes available for discovery and sync. macOS
    /// omits Finder-hidden volumes, including backup mounts.
    fn volumes(&self) -> Vec<Volume>;

    /// Whether the folder is on a removable volume hidden from discovery.
    fn is_hidden_removable(&self, path: &Path) -> bool {
        let _ = path;
        false
    }

    /// Ejects one, and returns once it is safe to unplug.
    fn eject(&self, volume: &Volume) -> std::io::Result<()>;

    /// What tells the disk a volume is on from every other: those of one disk
    /// are ejected together.
    fn disk(&self, volume: &Volume) -> std::io::Result<String>;

    /// Calls `wake` whenever a volume may have come or gone, until what it
    /// returns is dropped. `None` where the system does not say: the volumes
    /// are looked at every so often either way.
    fn watch(&self, wake: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
        let _ = wake;
        None
    }
}

/// This machine's own volumes.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemVolumes;

impl VolumeHost for SystemVolumes {
    fn volumes(&self) -> Vec<Volume> {
        crate::platform::volumes()
    }

    fn is_hidden_removable(&self, path: &Path) -> bool {
        crate::platform::is_hidden_removable(path)
    }

    fn eject(&self, volume: &Volume) -> std::io::Result<()> {
        crate::platform::eject_volume(volume)
    }

    fn disk(&self, volume: &Volume) -> std::io::Result<String> {
        crate::platform::disk_of(volume)
    }

    fn watch(&self, wake: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
        crate::platform::watch_volumes(wake)
    }
}

/// USB MTP/PTP devices attached to the machine a server runs on.
pub trait MtpHost: fmt::Debug + Send + Sync {
    /// Enumerates attached USB MTP endpoints matching any of `usb_ids`.
    /// Returns `Err` when USB enumeration itself failed so callers keep last
    /// known MTP attachment state instead of treating the error as detachment.
    fn endpoints(&self, usb_ids: &[(u16, u16)]) -> Result<Vec<MtpEndpoint>, String>;

    /// Calls `wake` whenever a USB MTP device may have come or gone, until the
    /// returned guard is dropped. `None` where hotplug watching is unavailable:
    /// `tend` still polls periodically.
    fn watch(
        &self,
        usb_ids: &[(u16, u16)],
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Option<Box<dyn Send>> {
        let _ = (usb_ids, wake);
        None
    }
}

/// This machine's own USB MTP devices.
#[cfg(feature = "mtp")]
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemMtp;

#[cfg(feature = "mtp")]
impl MtpHost for SystemMtp {
    fn endpoints(&self, usb_ids: &[(u16, u16)]) -> Result<Vec<MtpEndpoint>, String> {
        if usb_ids.is_empty() {
            return Ok(Vec::new());
        }
        ritornel_sync::list_mtp_endpoints(usb_ids).map_err(|error| error.to_string())
    }

    fn watch(
        &self,
        usb_ids: &[(u16, u16)],
        wake: Box<dyn Fn() + Send + Sync>,
    ) -> Option<Box<dyn Send>> {
        if usb_ids.is_empty() {
            return None;
        }
        ritornel_sync::watch_mtp_endpoints(usb_ids, wake)
    }
}

/// Where in a run a test is told it is.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPoint {
    /// After a run's job was queued, before it is its device's.
    Queued,
    /// After that job was claimed.
    Claimed,
    /// Before the thread it is carried out on begins: `false` is one that
    /// cannot.
    Spawning,
    /// After a new epoch was begun in the library, before this machine binds
    /// a folder by its root. A backup waits while a test holds it here.
    EpochBegun,
    /// Before the device is asked for an action, after it was written down.
    BeforeAction(u64),
    /// After it carried one out, before that is written down.
    AfterAction(u64),
    /// After the marker it is about to write was written down.
    MarkerExpected,
    /// After the marker was written, before the run is recorded as finished.
    MarkerWritten,
    /// After a run ends and turns to reading, before the post-run read and
    /// replan runs.
    AfterRun,
}

/// What a test does at a [`RunPoint`]: `false` ends the run there as a crash
/// would, with nothing more written.
#[cfg(any(test, feature = "test-hooks"))]
pub type RunHook = Arc<dyn Fn(RunPoint) -> bool + Send + Sync>;

/// How a server reaches devices.
#[derive(Clone, Default)]
pub struct DevicesRun {
    /// The machine's volumes. With none, as in most tests, only folders that
    /// are always there are reached.
    pub host: Option<Arc<dyn VolumeHost>>,
    /// The machine's USB MTP devices. With none, as in most tests, only
    /// mounted volumes and folders are reached.
    pub mtp: Option<Arc<dyn MtpHost>>,
    /// The families of players. With none, those this build has.
    pub families: Option<Vec<Arc<dyn DeviceDriver>>>,
    /// How long the library must have been still before what a sync would do
    /// is worked out again. With none, two seconds.
    pub quiet: Option<Duration>,
    /// For the tests alone.
    #[cfg(any(test, feature = "test-hooks"))]
    pub hook: Option<RunHook>,
}

impl fmt::Debug for DevicesRun {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DevicesRun")
            .field("host", &self.host)
            .field("mtp", &self.mtp)
            .field("quiet", &self.quiet)
            .finish_non_exhaustive()
    }
}

/// How long the library must have been still before a plan is made again.
const QUIET: Duration = Duration::from_secs(2);
/// The longest that waits while the library keeps changing.
const LONGEST: Duration = Duration::from_secs(30);
/// How often the volumes are looked at when nothing says they changed.
const LOOK_EVERY: Duration = Duration::from_secs(30);
/// The least time between two events of one device.
const EVENT_EVERY: Duration = Duration::from_millis(250);

/// A family ejects a volume as the host does.
struct HostEject(Arc<dyn VolumeHost>);

impl Eject for HostEject {
    fn eject(&self, volume: &Volume) -> std::io::Result<()> {
        self.0.eject(&whole(self.0.as_ref(), volume))
    }
}

/// The volume a device is on: a folder's root is inside it.
fn whole(host: &dyn VolumeHost, volume: &Volume) -> Volume {
    host.volumes()
        .into_iter()
        .find(|one| is_on(volume, one))
        .unwrap_or_else(|| volume.clone())
}

/// The volumes a player is known by, whether or not it was looked for.
fn volumes_of(target: &SyncTarget) -> impl Iterator<Item = &VolumeIdentity> {
    target
        .identities
        .iter()
        .filter(|identity| target.kind == DeviceKind::Portable && identity.mtp.is_none())
        .map(|identity| &identity.volume)
}

/// The USB MTP serials a player is known by.
fn mtp_serials_of(target: &SyncTarget) -> impl Iterator<Item = &str> {
    target
        .identities
        .iter()
        .filter(|_| target.kind == DeviceKind::Portable)
        .filter_map(|identity| {
            identity
                .mtp
                .as_ref()
                .map(|mtp| mtp.serial.trim())
                .filter(|serial| !serial.is_empty())
        })
}

/// Whether a device, at its own root, is on a volume.
fn is_on(device: &Volume, volume: &Volume) -> bool {
    use crate::platform::plain_path;
    device.identity == volume.identity
        && plain_path(&device.root).starts_with(plain_path(&volume.root))
}

/// Where a device is attached.
#[derive(Clone)]
pub(crate) struct Here {
    pub(crate) attachment: Attachment,
    pub(crate) driver: Arc<dyn DeviceDriver>,
}

impl Here {
    pub(crate) fn volume(&self) -> Option<&Volume> {
        match &self.attachment {
            Attachment::Mounted(volume) => Some(volume),
            Attachment::Mtp(_) => None,
        }
    }

    pub(crate) fn is_removable_volume(&self) -> bool {
        self.volume().is_some_and(|volume| volume.removable)
    }

    pub(crate) fn filesystem(&self) -> Option<&str> {
        self.volume()
            .and_then(|volume| volume.filesystem.as_deref())
    }

    pub(crate) fn usb_speed(&self) -> Option<&str> {
        match &self.attachment {
            Attachment::Mounted(volume) => volume.usb.as_ref()?.speed.as_deref(),
            Attachment::Mtp(endpoint) => endpoint.speed.as_deref(),
        }
    }

    pub(crate) fn same_attachment(&self, other: &Self) -> bool {
        match (&self.attachment, &other.attachment) {
            (Attachment::Mounted(a), Attachment::Mounted(b)) => {
                a.root == b.root && a.identity == b.identity
            }
            (Attachment::Mtp(a), Attachment::Mtp(b)) => {
                a.vendor_id == b.vendor_id
                    && a.product_id == b.product_id
                    && a.serial == b.serial
                    && a.location_id == b.location_id
            }
            _ => false,
        }
    }
}

/// A session on a device, for as long as it is read or synced.
pub(crate) struct Open {
    pub(crate) session: Box<dyn DeviceSession>,
    pub(crate) id: Token,
}

/// An action settled inside the current sync window before `sync_window`
/// commits it to the library database.
#[derive(Debug, Clone)]
pub(crate) struct SettledLive {
    pub(crate) state: SyncActionState,
    pub(crate) error: Option<(SyncActionErrorCode, Option<String>)>,
}

/// A run under way, or asked for.
#[derive(Debug, Clone)]
pub(crate) struct Live {
    pub(crate) run: Id,
    pub(crate) job: Id,
    pub(crate) begin_again: bool,
    /// Whether `freeze_sync_run` has recorded this run's actions yet.
    pub(crate) frozen: bool,
    pub(crate) step: Option<SyncStepName>,
    pub(crate) stopping: bool,
    /// Whether a test ended it as a crash would: nothing lets go of it.
    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) crashed: bool,
    pub(crate) actions_done: u64,
    pub(crate) actions_total: u64,
    pub(crate) actions_failed: u64,
    pub(crate) bytes_done: u64,
    pub(crate) bytes_total: u64,
    /// The bytes of the object being written.
    pub(crate) in_hand: u64,
    pub(crate) rate: Option<u64>,
    pub(crate) working: Vec<DeviceTrackRow>,
    /// Actions settled within the current window before `sync_window` commits
    /// them to the library database.
    pub(crate) settled: HashMap<Id, SettledLive>,
}

impl Live {
    pub(crate) fn new(run: Id, job: Id, begin_again: bool) -> Self {
        Self {
            run,
            job,
            begin_again,
            frozen: false,
            step: None,
            stopping: false,
            #[cfg(any(test, feature = "test-hooks"))]
            crashed: false,
            actions_done: 0,
            actions_total: 0,
            actions_failed: 0,
            bytes_done: 0,
            bytes_total: 0,
            in_hand: 0,
            rate: None,
            working: Vec::new(),
            settled: HashMap::new(),
        }
    }

    /// The run as the contract has it.
    pub(crate) fn wire(&self) -> SyncRun {
        let bytes_done = self.bytes_done.saturating_add(self.in_hand);
        SyncRun {
            sync_run_id: self.run.into(),
            job_id: self.job.into(),
            state: if self.stopping {
                SyncRunState::Stopping
            } else {
                SyncRunState::Running
            },
            steps: steps(self.begin_again, self.step.as_ref(), None),
            outcome: None,
            error: None,
            actions_done: self.actions_done,
            actions_total: self.actions_total,
            actions_failed: self.actions_failed,
            bytes_done,
            bytes_total: self.bytes_total,
            rate_bytes_per_sec: self.rate,
            eta_ms: self.rate.filter(|rate| *rate > 0).map(|rate| {
                self.bytes_total
                    .saturating_sub(bytes_done)
                    .saturating_mul(1000)
                    / rate
            }),
            working: self.working.clone(),
        }
    }
}

/// The steps of a run at `at`, live (`outcome: None`) or ended (`Some`).
pub(crate) fn steps(
    begin_again: bool,
    at: Option<&SyncStepName>,
    outcome: Option<DeviceOutcome>,
) -> Vec<SyncStep> {
    use DeviceOutcome::{Complete, FailedInPart};
    use SyncStepName::{BeginAgain, Copy, Finish, Plan, Read};
    let order = [Read, Plan, BeginAgain, Copy, Finish];
    let place = |step: &SyncStepName| order.iter().position(|one| one == step);
    let now = at.and_then(place);
    let finished_all = matches!(outcome, Some(Complete | FailedInPart));
    order
        .iter()
        .filter(|step| begin_again || **step != BeginAgain)
        .map(|step| SyncStep {
            step: step.clone(),
            state: match (outcome, finished_all, now, place(step)) {
                (Some(_), true, ..) => SyncStepState::Done,
                (Some(_), false, Some(now), Some(this)) if this < now => SyncStepState::Done,
                (Some(_), false, ..) => SyncStepState::ToCome,
                (None, _, Some(now), Some(this)) if this < now => SyncStepState::Done,
                (None, _, Some(now), Some(this)) if this == now => SyncStepState::Running,
                (None, ..) => SyncStepState::ToCome,
            },
        })
        .collect()
}

/// What is known of a device only while the server runs.
#[derive(Default)]
pub(crate) struct State {
    /// Where it is, while it is attached.
    pub(crate) here: Option<Here>,
    /// How often this run saw it come.
    pub(crate) arrivals: u64,
    /// Since when it has been attached, or away, where this run saw that.
    pub(crate) since_ms: Option<i64>,
    /// What keeps it from being reached.
    pub(crate) problem: Option<DeviceProblemReason>,
    /// What is being done with it.
    activity: Option<DeviceActivity>,
    /// What was last read of it since it was attached.
    pub(crate) read: Option<Arc<ReadNow>>,
    /// Why it could not be read or planned, and since when.
    pub(crate) trouble: Option<(DeviceAttentionCode, i64)>,
    /// The run under way, or asked for.
    pub(crate) run: Option<Live>,
    /// Whether this run has looked for it.
    pub(crate) looked: bool,
    /// Whether the library changed while something was being done with it.
    pub(crate) stale: bool,
    /// Whether what it is set to changed then too.
    pub(crate) unplanned: bool,
    /// Whether a sync that would have started by itself waits for the library's first scan
    /// ([`Core::awaits_first_scan`]).
    pub(crate) awaits_scan: bool,
    /// Counts what is said of it.
    revision: u64,
    changed: BTreeSet<DeviceChange>,
    sent: Option<Instant>,
}

impl State {
    pub(crate) fn activity(&self) -> DeviceActivity {
        self.activity.unwrap_or(DeviceActivity::Idle)
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }
}

/// One device.
pub(crate) struct Device {
    pub(crate) id: Id,
    state: Mutex<State>,
    /// Held while what a sync of it would do is worked out and kept.
    planning: Mutex<()>,
    /// Held while a run is asked for: the worker that claims its job waits
    /// until the run is the device's.
    starting: Mutex<()>,
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Device")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Device {
    pub(crate) fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub(crate) fn planning(&self) -> MutexGuard<'_, ()> {
        lock(&self.planning)
    }

    /// Claims it for `activity`, unless something is done with it already.
    /// [`Devices::claim`] asks its disk too.
    fn claim(&self, activity: DeviceActivity) -> bool {
        let mut state = self.state();
        if state.activity.is_some() {
            return false;
        }
        state.activity = Some(activity);
        true
    }

    /// Turns a claim into one for another activity, or lets it go.
    pub(crate) fn turn(&self, activity: Option<DeviceActivity>) {
        self.state().activity = activity;
    }
}

/// What wakes the thread that tends devices.
#[derive(Debug, Default)]
pub(crate) struct Lines {
    heard: Mutex<Heard>,
    woken: Condvar,
}

#[derive(Debug, Default)]
struct Heard {
    look: bool,
    /// When the library first and last changed since it was acted on.
    library: Option<(Instant, Instant)>,
    stop: bool,
}

impl Lines {
    /// The volumes may have changed, or something asks to be looked at again.
    pub(crate) fn look(&self) {
        lock(&self.heard).look = true;
        self.woken.notify_all();
    }

    /// The library changed.
    pub(crate) fn library_changed(&self) {
        let now = Instant::now();
        let mut heard = lock(&self.heard);
        heard.library = Some((heard.library.map_or(now, |(first, _)| first), now));
        drop(heard);
        self.woken.notify_all();
    }

    /// Whether the library has changed since it was last acted on.
    #[cfg(test)]
    pub(crate) fn heard_library(&self) -> bool {
        lock(&self.heard).library.is_some()
    }

    fn stop(&self) {
        lock(&self.heard).stop = true;
        self.woken.notify_all();
    }

    /// Waits for something to do: whether to look, and whether the library
    /// has settled after a change. `None` once the server stops.
    fn wait(&self, quiet: Duration, look_at: Instant) -> Option<(bool, bool)> {
        let mut heard = lock(&self.heard);
        loop {
            if heard.stop {
                return None;
            }
            let now = Instant::now();
            let settles = heard
                .library
                .map(|(first, last)| (last + quiet).min(first + LONGEST));
            let settled = settles.is_some_and(|at| at <= now);
            let look = heard.look || look_at <= now;
            if look || settled {
                heard.look = false;
                if settled {
                    heard.library = None;
                }
                return Some((look, settled));
            }
            let until = settles.map_or(look_at, |at| at.min(look_at));
            heard = self
                .woken
                .wait_timeout(heard, until.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// What wakes the thread that sends events.
#[derive(Debug, Default)]
struct Outbox {
    pending: Mutex<(BTreeSet<Id>, bool)>,
    woken: Condvar,
    /// Orders ordinary outbox event publication against a device's terminal
    /// forget event so an older event extracted before `forget` can never be
    /// published after it.
    publishing: Mutex<()>,
}

/// What is being ejected.
#[derive(Debug, Default)]
struct Ejecting {
    disks: BTreeSet<String>,
    /// How many ejects are over: a look that began before one of them may
    /// have seen what has gone.
    over: u64,
}

/// What was forgotten while attached.
#[derive(Debug, Default)]
struct Forgotten {
    /// How many forgets have been recorded: a look whose volumes or endpoints
    /// were listed before one of them does not clear what was added after.
    count: u64,
    volumes: Vec<(u64, VolumeIdentity)>,
    mtp_serials: Vec<(u64, String)>,
}

/// The devices of a server.
#[derive(Debug, Default)]
pub(crate) struct Devices {
    run: DevicesRun,
    /// What tells a job of this run of the server from one before it. Wired at
    /// construction; `state.here` gates sync until `Tending::start` runs.
    boot: Option<Id>,
    known: Mutex<BTreeMap<Id, Arc<Device>>>,
    lines: Arc<Lines>,
    outbox: Outbox,
    threads: Mutex<Vec<JoinHandle<()>>>,
    stopping: Arc<AtomicBool>,
    /// The volumes of players that were forgotten while they were attached:
    /// each is new again only once it has been away.
    forgotten: Mutex<Forgotten>,
    /// The devices that are forgotten, for a look that began before.
    gone: Mutex<BTreeSet<Id>>,
    /// The disks that are being ejected: nothing on one is found or claimed.
    ejecting: Mutex<Ejecting>,
    /// True while USB MTP enumeration is failing, so repeated polls log once
    /// per outage rather than warning on every tick.
    mtp_enum_failed: AtomicBool,
    first_revision: u64,
}

impl Devices {
    pub(crate) fn new(run: DevicesRun, boot: Option<Id>, first_revision: u64) -> Self {
        Self {
            run,
            boot,
            first_revision: first_revision.max(1),
            ..Self::default()
        }
    }

    /// What tells the thread that tends devices of a change to the library.
    pub(crate) fn lines(&self) -> Arc<Lines> {
        Arc::clone(&self.lines)
    }

    pub(crate) fn boot(&self) -> Option<Id> {
        self.boot
    }

    /// What a test does at a point: `false` is told of it.
    #[cfg(any(test, feature = "test-hooks"))]
    fn at(&self, point: RunPoint) -> bool {
        self.run.hook.as_ref().is_none_or(|hook| hook(point))
    }

    pub(crate) fn run(&self) -> &DevicesRun {
        &self.run
    }

    pub(crate) fn get(&self, id: Id) -> Option<Arc<Device>> {
        lock(&self.known).get(&id).cloned()
    }

    /// The device, known from now on if it was not. Callers outside
    /// [`Devices`] must go through [`Self::known_still`] so a forgotten device
    /// is never resurrected.
    fn known(&self, id: Id) -> Arc<Device> {
        let first = self.first_revision;
        let mut known = lock(&self.known);
        Arc::clone(known.entry(id).or_insert_with(|| {
            Arc::new(Device {
                id,
                state: Mutex::new(State {
                    revision: first,
                    ..State::default()
                }),
                planning: Mutex::default(),
                starting: Mutex::default(),
            })
        }))
    }

    pub(crate) fn all(&self) -> Vec<Arc<Device>> {
        lock(&self.known).values().cloned().collect()
    }

    /// Whether `id` has been marked forgotten.
    pub(crate) fn is_gone(&self, id: Id) -> bool {
        lock(&self.gone).contains(&id)
    }

    /// The device, unless it is forgotten.
    pub(crate) fn known_still(&self, id: Id) -> Option<Arc<Device>> {
        let gone = lock(&self.gone);
        (!gone.contains(&id)).then(|| self.known(id))
    }

    /// The device if it is known and not forgotten. None is made known.
    pub(crate) fn held(&self, id: Id) -> Option<Arc<Device>> {
        let gone = lock(&self.gone);
        if gone.contains(&id) {
            return None;
        }
        self.get(id)
    }

    /// Says that a device is about to be forgotten, before the library is
    /// told: no look finds it from then on, and a player that is attached is
    /// new again only once it has been away. Returns `None` if `target` is
    /// already forgotten or being forgotten.
    pub(crate) fn forgetting(&self, target: &SyncTarget) -> Option<u64> {
        let mut gone = lock(&self.gone);
        if !gone.insert(target.id) {
            return None;
        }
        let mut forgotten = lock(&self.forgotten);
        forgotten.count += 1;
        let mark = forgotten.count;
        forgotten
            .volumes
            .extend(volumes_of(target).cloned().map(|volume| (mark, volume)));
        forgotten.mtp_serials.extend(
            mtp_serials_of(target)
                .map(str::to_owned)
                .map(|serial| (mark, serial)),
        );
        Some(mark)
    }

    /// Takes back what [`Self::forgetting`] said.
    pub(crate) fn not_forgotten(&self, target: &SyncTarget, mark: u64) {
        let mut gone = lock(&self.gone);
        let mut forgotten = lock(&self.forgotten);
        forgotten.volumes.retain(|(at, _)| *at != mark);
        forgotten.mtp_serials.retain(|(at, _)| *at != mark);
        gone.remove(&target.id);
    }

    /// Lets go of a device that is forgotten.
    pub(crate) fn forget(&self, device: &Device) {
        device.state().here = None;
        lock(&self.known).remove(&device.id);
    }

    /// Lets go of a device that is forgotten and publishes its terminal event,
    /// serialized against [`publish_outbox_event`] so no earlier outbox event
    /// can overtake it.
    pub(crate) fn forget_and_publish(&self, core: &Core, device: &Device) {
        let _publishing = lock(&self.outbox.publishing);
        self.forget(device);
        // Read after removing from `known` under `outbox.publishing` so the
        // terminal revision is strictly greater than any outbox event published
        // before it, and no later outbox event can publish after it.
        let device_revision = device.state().revision() + 1;
        core.publish(&Event::Devices(Box::new(DevicesEvent {
            device_id: device.id.into(),
            device_revision,
            changed: vec![DeviceChange::State, DeviceChange::Music],
            run: None,
        })));
    }

    /// Claims a device for `activity`, unless something is done with it or
    /// the disk it is on is being ejected.
    pub(crate) fn claim(&self, device: &Device, activity: DeviceActivity) -> bool {
        let ejecting = lock(&self.ejecting);
        let here = device
            .state()
            .here
            .as_ref()
            .and_then(|here| here.volume().cloned());
        !here.is_some_and(|volume| self.is_leaving(&ejecting.disks, &volume))
            && device.claim(activity)
    }

    /// Whether a volume is, or may be, on a disk that is being ejected.
    fn is_leaving(&self, ejecting: &BTreeSet<String>, volume: &Volume) -> bool {
        if ejecting.is_empty() || !volume.removable {
            return false;
        }
        self.run
            .host
            .as_deref()
            .and_then(|host| host.disk(&whole(host, volume)).ok())
            .is_none_or(|disk| ejecting.contains(&disk))
    }

    /// Says what changed of a device: its revision moves now, and the event
    /// goes as soon as one may.
    pub(crate) fn changed(&self, device: &Device, changes: &[DeviceChange]) {
        {
            let mut state = device.state();
            state.revision += 1;
            state.changed.extend(changes.iter().cloned());
        }
        lock(&self.outbox.pending).0.insert(device.id);
        self.outbox.woken.notify_all();
    }

    /// Runs `work` on a thread that a stop waits for.
    pub(crate) fn spawn(
        &self,
        name: &str,
        work: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        let mut threads = lock(&self.threads);
        threads.retain(|thread| !thread.is_finished());
        threads.push(
            std::thread::Builder::new()
                .name(name.to_owned())
                .spawn(work)?,
        );
        Ok(())
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn families(&self) -> Vec<Arc<dyn DeviceDriver>> {
        let families = self.run().families.clone();
        families.unwrap_or_else(|| ritornel_sync::families(self.eject()))
    }

    /// USB `(vendor_id, product_id)` pairs claimed by registered MTP families.
    pub(crate) fn mtp_usb_ids(&self) -> Vec<(u16, u16)> {
        let mut ids: Vec<(u16, u16)> = self
            .families()
            .into_iter()
            .flat_map(|family| family.mtp_usb_ids().iter().copied())
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// The USB MTP endpoints attached now for `usb_ids`, with serials trimmed
    /// once at discovery so registration, matching, and forget suppression
    /// compare the exact same canonical string.
    pub(crate) fn mtp_endpoints(&self, usb_ids: &[(u16, u16)]) -> Result<Vec<MtpEndpoint>, String> {
        if usb_ids.is_empty() {
            return Ok(Vec::new());
        }
        let Some(mtp) = self.run().mtp.as_ref() else {
            return Ok(Vec::new());
        };
        let mut endpoints = mtp.endpoints(usb_ids)?;
        for endpoint in &mut endpoints {
            endpoint.serial = endpoint
                .serial
                .as_deref()
                .map(str::trim)
                .filter(|serial| !serial.is_empty())
                .map(str::to_owned);
        }
        Ok(endpoints)
    }

    fn eject(&self) -> Option<Arc<dyn Eject>> {
        Some(Arc::new(HostEject(self.run.host.clone()?)))
    }

    pub(crate) fn is_hidden_removable(&self, path: &Path) -> bool {
        self.run
            .host
            .as_deref()
            .is_some_and(|h| h.is_hidden_removable(path))
    }

    /// The volumes there are now.
    pub(crate) fn volumes(&self) -> Vec<Volume> {
        self.run
            .host
            .as_deref()
            .map_or_else(Vec::new, VolumeHost::volumes)
    }
}

/// Why the disk a device is on cannot be ejected now.
pub(crate) enum DiskHeld {
    /// Something is done with a device on it, or it is being ejected.
    Busy,
    /// What else is on it is not known.
    Unknown(std::io::Error),
}

/// A disk that is being ejected, with every device on it claimed. Nothing on
/// it is found or claimed until this is let go of.
pub(crate) struct Disk<'a> {
    core: &'a Core,
    /// What it is told by, once it is held.
    name: Option<String>,
    pub(crate) devices: Vec<Arc<Device>>,
}

impl Drop for Disk<'_> {
    fn drop(&mut self) {
        for device in &self.devices {
            self.core.device_idle(device);
        }
        if let Some(name) = self.name.take() {
            let mut ejecting = lock(&self.core.synced().ejecting);
            ejecting.disks.remove(&name);
            ejecting.over += 1;
        }
        // What is here still is found and read again.
        self.core.look_at_devices();
    }
}

/// The threads that tend the devices of a running server.
#[derive(Debug)]
pub(crate) struct Tending {
    core: Arc<Core>,
    threads: Vec<JoinHandle<()>>,
}

impl Tending {
    /// Starts them, for the run `boot`. Every run of a device an earlier run
    /// of the server left open is closed first, with its job: no session
    /// holds it now, and a job left queued or running would stand in for one
    /// that is asked for from now on.
    pub(crate) fn start(core: Arc<Core>) -> std::io::Result<Self> {
        let closed =
            core.with_library(|server, library| -> Result<usize, ritornel_engine::Error> {
                let ended = library.close_open_sync_runs(|job| {
                    // Asked to stop, whatever became of its job since.
                    matches!(server.job(job), Ok(Some(job)) if job.cancel_requested)
                })?;
                for &(target, _) in &ended {
                    server.clear_sync_plan(target);
                }
                Ok(ended.len())
            });
        match closed {
            Some(Ok(0)) | None => {}
            Some(Ok(closed)) => {
                tracing::info!(closed, "runs an earlier server left open are closed");
            }
            Some(Err(failed)) => {
                error!(error = %failed, "runs an earlier server left open could not be closed");
            }
        }
        match core.with_stores(|stores| stores.server().fail_jobs_left(JOB, run::SERVER_STOPPED)) {
            Some(Ok(0)) | None => {}
            Some(Ok(failed)) => {
                tracing::info!(failed, "syncs an earlier server left are failed");
            }
            Some(Err(failed)) => {
                error!(error = %failed, "syncs an earlier server left could not be failed");
            }
        }
        let mut threads = Vec::new();
        for (name, work) in [
            ("ritornel-devices", tend as fn(&Arc<Core>)),
            ("ritornel-device-events", send as fn(&Arc<Core>)),
        ] {
            let core = Arc::clone(&core);
            threads.push(
                std::thread::Builder::new()
                    .name(name.to_owned())
                    .spawn(move || work(&core))?,
            );
        }
        Ok(Self { core, threads })
    }

    /// Tells every thread to end, and waits for each: a run stops after the
    /// block it is writing, and is recorded as cut off.
    pub(crate) fn stop(mut self) {
        self.signal();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        loop {
            let threads = std::mem::take(&mut *lock(&self.core.synced().threads));
            if threads.is_empty() {
                break;
            }
            for thread in threads {
                let _ = thread.join();
            }
        }
    }

    pub(crate) fn signal(&self) {
        let devices = self.core.synced();
        devices.stopping.store(true, Ordering::SeqCst);
        devices.lines.stop();
        lock(&devices.outbox.pending).1 = true;
        devices.outbox.woken.notify_all();
    }
}

impl Drop for Tending {
    fn drop(&mut self) {
        self.signal();
    }
}

/// Follows what is attached, and works out again what a sync of each device
/// would do when the library changes.
fn tend(core: &Arc<Core>) {
    let devices = core.synced();
    let lines = devices.lines();
    let quiet = devices.run().quiet.unwrap_or(QUIET);
    let _watching = devices.run().host.clone().and_then(|host| {
        let lines = Arc::clone(&lines);
        host.watch(Box::new(move || lines.look()))
    });
    let mtp_ids = devices.mtp_usb_ids();
    let _watching_mtp = devices.run().mtp.clone().and_then(|mtp| {
        let lines = Arc::clone(&lines);
        mtp.watch(&mtp_ids, Box::new(move || lines.look()))
    });
    lines.look();
    let mut look_at = Instant::now();
    while let Some((look, settled)) = lines.wait(quiet, look_at) {
        if look {
            look_at = Instant::now() + LOOK_EVERY;
            attach::look(core);
        }
        if settled {
            plan::library_changed(core);
        }
    }
}

/// Publishes one outbox event unless its device has been forgotten (removed
/// from `known`), serialized against [`Devices::forget_and_publish`] so an
/// extracted event cannot overtake the terminal forget event.
pub(crate) fn publish_outbox_event(core: &Core, event: DevicesEvent) {
    let devices = core.synced();
    let _publishing = lock(&devices.outbox.publishing);
    if devices.get(event.device_id.into()).is_none() {
        return;
    }
    core.publish(&Event::Devices(Box::new(event)));
}

/// Sends each device's events, at most four a second.
fn send(core: &Arc<Core>) {
    let devices = core.synced();
    let mut pending = lock(&devices.outbox.pending);
    loop {
        if pending.1 {
            return;
        }
        let (mut due_next, mut events) = (None::<Instant>, Vec::new());
        pending.0.retain(|id| {
            let Some(device) = devices.get(*id) else {
                return false;
            };
            let now = Instant::now();
            let mut state = device.state();
            let due = state.sent.map_or(now, |sent| sent + EVENT_EVERY);
            if due > now {
                due_next = Some(due_next.map_or(due, |next| next.min(due)));
                return true;
            }
            state.sent = Some(now);
            events.push(DevicesEvent {
                device_id: (*id).into(),
                device_revision: state.revision,
                changed: std::mem::take(&mut state.changed).into_iter().collect(),
                run: state.run.as_ref().map(Live::wire),
            });
            false
        });
        if !events.is_empty() {
            drop(pending);
            for event in events {
                publish_outbox_event(core, event);
            }
            pending = lock(&devices.outbox.pending);
            continue;
        }
        pending = match due_next {
            Some(due) => {
                let wait = due.saturating_duration_since(Instant::now());
                let waited = devices.outbox.woken.wait_timeout(pending, wait);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
            None => devices
                .outbox
                .woken
                .wait(pending)
                .unwrap_or_else(PoisonError::into_inner),
        };
    }
}

impl Core {
    /// Looks at what is attached again.
    pub(crate) fn look_at_devices(&self) {
        self.synced().lines.look();
    }

    /// Claims a device until dropped or widened by [`Self::hold_disk`].
    pub(crate) fn claim_device(
        &self,
        device: &Arc<Device>,
        activity: DeviceActivity,
    ) -> Option<Disk<'_>> {
        self.synced().claim(device, activity).then(|| Disk {
            core: self,
            name: None,
            devices: vec![Arc::clone(device)],
        })
    }

    /// Claims the disk that the device at `here` is on, to eject it, with
    /// every other device on it. Takes the caller's claim on the device, and
    /// lets go of it with the disk, or here where that cannot be had.
    pub(crate) fn hold_disk<'a>(
        &'a self,
        mut disk: Disk<'a>,
        here: &Here,
    ) -> Result<Disk<'a>, DiskHeld> {
        let devices = self.synced();
        let unsupported =
            || DiskHeld::Unknown(std::io::Error::from(std::io::ErrorKind::Unsupported));
        let host = devices.run().host.as_ref().ok_or_else(unsupported)?;
        let volume = here.volume().ok_or_else(unsupported)?;
        let name = host
            .disk(&whole(host.as_ref(), volume))
            .map_err(DiskHeld::Unknown)?;
        // Nothing on it is found or claimed from here on, and what was before
        // is seen below. The system is asked with no lock held.
        if !lock(&devices.ejecting).disks.insert(name.clone()) {
            return Err(DiskHeld::Busy);
        }
        disk.name = Some(name.clone());
        let volumes = host.volumes();
        for other in devices.all() {
            let there = other
                .state()
                .here
                .as_ref()
                .and_then(|here| here.volume().cloned());
            let Some(there) = there.filter(|there| {
                there.removable && !disk.devices.iter().any(|held| held.id == other.id)
            }) else {
                continue;
            };
            // One that is not listed may be there still: its disk is asked
            // for as it was found.
            let on = volumes
                .iter()
                .find(|volume| is_on(&there, volume))
                .unwrap_or(&there);
            if host.disk(on).map_err(DiskHeld::Unknown)? != name {
                continue;
            }
            if !other.claim(DeviceActivity::Ejecting) {
                return Err(DiskHeld::Busy);
            }
            disk.devices.push(other);
        }
        for one in &disk.devices {
            devices.changed(one, &[DeviceChange::State]);
        }
        Ok(disk)
    }

    /// Releases `device` once any settings or conflict changes recorded while
    /// it was busy have been replanned. Checks `unplanned` and clears
    /// `activity` under the same state lock so, when replanning succeeds, a
    /// concurrent `devices.set` or `devices.resolve` cannot leave the device
    /// idle with a stale plan. If replanning fails or the server is closing,
    /// falls back to [`Self::device_idle`] rather than spinning on a persistent
    /// error.
    fn finish_device(
        &self,
        device: &Device,
        mut planned: Option<plan::Planned>,
        mut replan: impl FnMut() -> Option<Result<plan::Planned, plan::NoPlan>>,
    ) -> Option<plan::Planned> {
        loop {
            let stale = {
                let mut state = device.state();
                if state.unplanned {
                    None
                } else {
                    state.activity = None;
                    Some(std::mem::take(&mut state.stale))
                }
            };
            if let Some(stale) = stale {
                self.notify_idle(device, stale);
                return planned;
            }
            match replan() {
                Some(Ok(fresh)) => planned = Some(fresh),
                Some(Err(failed)) => {
                    log_failed(device.id, "a sync could not be planned again", &failed);
                    self.device_idle(device);
                    return None;
                }
                None => {
                    self.device_idle(device);
                    return None;
                }
            }
        }
    }

    /// As [`Self::device_idle`], for a caller that holds no database: what it
    /// was set to meanwhile is planned for before it is let go, returning the
    /// latest plan for unattended-sync checks.
    fn device_done(
        &self,
        device: &Device,
        planned: Option<plan::Planned>,
    ) -> Option<plan::Planned> {
        self.finish_device(device, planned, || {
            self.with_library(|server, library| plan::replan(self, server, library, device))
        })
    }

    /// As [`Self::device_done`], for a caller that already holds both
    /// databases.
    pub(crate) fn device_done_in(
        &self,
        server: &ServerStore,
        library: &ritornel_engine::LibraryStore,
        device: &Device,
    ) {
        self.finish_device(device, None, || {
            Some(plan::replan(self, server, library, device))
        });
    }

    /// As [`Self::device_done`], for a caller that already holds `stores`.
    pub(crate) fn device_done_stores(&self, stores: &crate::dispatch::Stores, device: &Device) {
        match self.library_in(stores) {
            Some(library) => self.device_done_in(stores.server(), &library, device),
            None => self.device_idle(device),
        }
    }

    /// Lets a device go that something was done with. What the library
    /// changed meanwhile is planned for now.
    pub(crate) fn device_idle(&self, device: &Device) {
        let stale = {
            let mut state = device.state();
            state.activity = None;
            let unplanned = std::mem::take(&mut state.unplanned);
            std::mem::take(&mut state.stale) || unplanned
        };
        self.notify_idle(device, stale);
    }

    fn notify_idle(&self, device: &Device, stale: bool) {
        self.synced().changed(device, &[DeviceChange::State]);
        if stale {
            self.synced().lines.library_changed();
        }
    }
}

/// The account plays are sent to, where its scrobbling is on.
pub(crate) fn sending(server: &ServerStore) -> Result<Option<SendingTo>, Error> {
    let session = server.service_session("lastfm")?;
    Ok(session.and_then(|session| {
        Some(SendingTo {
            from_ms: session
                .scrobble_from_ms
                .filter(|_| !session.sign_in_again)?,
            account: session.account,
        })
    }))
}

/// Says what went wrong with a device, where nothing else does.
fn log_failed(device: Id, what: &str, failed: &dyn fmt::Display) {
    warn!(device = %device, error = %failed, "{what}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_steps_of_a_run_are_done_in_order_and_only_a_first_one_begins_again() {
        use DeviceOutcome::{Complete, Failed};
        use SyncStepName::{BeginAgain, Copy, Finish, Plan, Read};
        use SyncStepState::{Done, Running, ToCome};
        let states = |begin_again, at: Option<SyncStepName>, outcome| -> Vec<_> {
            steps(begin_again, at.as_ref(), outcome)
                .into_iter()
                .map(|step| (step.step, step.state))
                .collect()
        };
        let first = states(true, Some(Copy), None);
        assert_eq!(first.len(), 5);
        assert_eq!(first[2], (BeginAgain, Done));
        assert_eq!(first[3], (Copy, Running));
        assert_eq!(first[4].1, ToCome);
        let later = states(false, Some(Plan), None);
        assert_eq!(later.len(), 4);
        assert_eq!(later[0], (Read, Done));
        assert!(
            states(false, Some(Finish), Some(Complete))
                .iter()
                .all(|(_, s)| *s == Done)
        );
        // A run that failed during Copy marks only steps strictly before Copy as Done.
        let failed = states(false, Some(Copy), Some(Failed));
        assert_eq!(
            failed,
            vec![(Read, Done), (Plan, Done), (Copy, ToCome), (Finish, ToCome)]
        );
    }

    #[test]
    fn a_library_that_keeps_changing_is_acted_on_once_it_is_still_or_after_a_while() {
        let lines = Lines::default();
        let far = Instant::now() + Duration::from_secs(600);
        lines.library_changed();
        assert_eq!(lines.wait(Duration::ZERO, far), Some((false, true)));
        lines.look();
        assert_eq!(
            lines.wait(Duration::from_secs(600), far),
            Some((true, false))
        );
        lines.stop();
        assert_eq!(lines.wait(Duration::ZERO, far), None);
    }

    fn read_folder_device(
        hook: Option<RunHook>,
    ) -> (
        Arc<Core>,
        Arc<crate::session::Session>,
        crate::testing::Scratch,
        ritornel_contract::DeviceId,
        Arc<Device>,
    ) {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};

        use ritornel_contract::{
            CONTRACT_VERSION, CommandId, DeviceId, Frame, MIN_CONTRACT_VERSION, Request, RequestId,
        };
        use ritornel_engine::sync::FolderDriver;
        use serde_json::json;

        let services = crate::dispatch::CoreServices {
            external_start: Some((
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                Id::from_bytes([0x66; 16]),
            )),
            devices: DevicesRun {
                hook,
                ..DevicesRun::default()
            },
            ..crate::dispatch::CoreServices::default()
        };
        let (core, scratch) = crate::testing::core_with(services);
        let session = core
            .open_session(crate::session::SessionGrant::OWNER)
            .unwrap();
        let dispatch = |method: &str, params: serde_json::Value| {
            let request = Frame::Request(Request {
                id: RequestId::Number(1),
                method: method.to_owned(),
                params: Some(params),
            });
            let Some(Frame::Response(response)) = core.dispatch(&session, request) else {
                panic!("request {method} gets a response");
            };
            response.outcome.unwrap_or_else(|e| panic!("{method}: {e}"))
        };
        dispatch(
            "server.hello",
            json!({
                "name": "test",
                "kind": "cli",
                "version": "1",
                "contractVersion": CONTRACT_VERSION,
                "minContractVersion": MIN_CONTRACT_VERSION,
            }),
        );
        dispatch(
            "library.create",
            json!({ "commandId": CommandId::from(Id::from_bytes([1; 16])) }),
        );
        let folder_path = scratch.path().join("folder");
        std::fs::create_dir_all(&folder_path).unwrap();
        let added = dispatch(
            "devices.addFolder",
            json!({
                "commandId": CommandId::from(Id::from_bytes([2; 16])),
                "path": folder_path,
                "name": "folder",
                "purpose": "plain_copy",
            }),
        );
        let device_id: DeviceId =
            serde_json::from_value(added["device"]["deviceId"].clone()).unwrap();
        let device = core.synced().known_still(device_id.into()).unwrap();
        device.state().here = Some(Here {
            attachment: Attachment::Mounted(Volume {
                root: folder_path,
                identity: VolumeIdentity::default(),
                filesystem: None,
                removable: false,
                usb: None,
            }),
            driver: Arc::new(FolderDriver::new(vec!["mp3"], None)),
        });
        (core, session, scratch, device_id, device)
    }

    #[test]
    fn device_done_replans_unplanned_change_before_going_idle() {
        let (core, _session, _scratch, _device_id, device) = read_folder_device(None);
        assert!(device.claim(DeviceActivity::Reading));
        assert!(read::read_and_plan(&core, &device).is_some());
        core.device_done(&device, None);

        let min_rounds = 2_000usize;
        let min_deferred = 50usize;
        let stop = Arc::new(AtomicBool::new(false));
        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let done_round = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let deferred = Arc::new(AtomicBool::new(false));
        let worker = {
            let device = Arc::clone(&device);
            let stop = Arc::clone(&stop);
            let phase = Arc::clone(&phase);
            let done_round = Arc::clone(&done_round);
            let deferred = Arc::clone(&deferred);
            std::thread::spawn(move || {
                let mut round = 1usize;
                loop {
                    let mut spins = 0u32;
                    while phase.load(Ordering::Acquire) < round {
                        if stop.load(Ordering::Acquire) {
                            return;
                        }
                        spins = spins.wrapping_add(1);
                        if spins.is_multiple_of(64) {
                            std::thread::yield_now();
                        } else {
                            std::hint::spin_loop();
                        }
                    }
                    for _ in 0..(round % 8) {
                        std::hint::spin_loop();
                    }
                    let was_busy = {
                        let mut state = device.state();
                        if state.activity() != DeviceActivity::Idle {
                            state.unplanned = true;
                            true
                        } else {
                            false
                        }
                    };
                    deferred.store(was_busy, Ordering::Release);
                    done_round.store(round, Ordering::Release);
                    round += 1;
                }
            })
        };

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut round = 0usize;
        let mut deferred_rounds = 0usize;
        while round < min_rounds || deferred_rounds < min_deferred {
            assert!(
                Instant::now() < deadline,
                "only {deferred_rounds}/{min_deferred} deferred rounds reached after {round} rounds"
            );
            round += 1;
            lock(&core.synced().lines.heard).library = None;
            assert!(device.claim(DeviceActivity::Reading));
            let rev_before = device.state().revision();
            phase.store(round, Ordering::Release);
            for _ in 0..((round / 8) % 8) {
                std::hint::spin_loop();
            }
            core.device_done(&device, None);
            let mut spins = 0u32;
            while done_round.load(Ordering::Acquire) < round {
                spins = spins.wrapping_add(1);
                if spins.is_multiple_of(64) {
                    std::thread::yield_now();
                } else {
                    std::hint::spin_loop();
                }
            }
            assert_eq!(device.state().activity(), DeviceActivity::Idle);
            if deferred.load(Ordering::Acquire) {
                deferred_rounds += 1;
                assert!(
                    lock(&core.synced().lines.heard).library.is_none(),
                    "round {round}: device_done dropped unplanned change into library_changed"
                );
                assert!(
                    device.state().revision() >= rev_before + 2,
                    "round {round}: device_done went idle without running replan"
                );
            }
        }
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
    }

    #[test]
    fn device_done_returns_fresh_plan_for_unplanned_change() {
        use ritornel_contract::{CommandId, DeviceOnLibraryChange, Frame, Request, RequestId};
        use serde_json::json;

        let (core, session, _scratch, device_id, device) = read_folder_device(None);
        assert!(device.claim(DeviceActivity::Reading));
        let initial = read::read_and_plan(&core, &device).expect("initial plan");
        assert_eq!(
            initial.target.settings.on_library_change,
            Some(DeviceOnLibraryChange::Nothing)
        );

        // Change device settings while still Reading so `devices.set` defers
        // replanning via `state.unplanned = true`.
        let set_request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: "devices.set".to_owned(),
            params: Some(json!({
                "commandId": CommandId::from(Id::from_bytes([3; 16])),
                "deviceId": device_id,
                "onLibraryChange": "sync",
            })),
        });
        let Some(Frame::Response(response)) = core.dispatch(&session, set_request) else {
            panic!("devices.set gets a response");
        };
        response.outcome.unwrap();
        assert!(device.state().unplanned);

        lock(&core.synced().lines.heard).library = None;
        let fresh = core
            .device_done(&device, Some(initial))
            .expect("replanned result");
        assert_eq!(device.state().activity(), DeviceActivity::Idle);
        assert!(!device.state().unplanned);
        assert!(lock(&core.synced().lines.heard).library.is_none());
        assert_eq!(
            fresh.target.settings.on_library_change,
            Some(DeviceOnLibraryChange::Sync)
        );
    }

    #[test]
    fn cancelling_queued_sync_replans_unplanned_rule_change_before_going_idle() {
        use ritornel_contract::{
            CommandId, DeviceDetail, Frame, JobState, Request, RequestId, SyncRuleId,
        };
        use serde_json::json;

        let (core, session, scratch, device_id, device) = read_folder_device(None);
        let dispatch = |method: &str, params: serde_json::Value| {
            let request = Frame::Request(Request {
                id: RequestId::Number(1),
                method: method.to_owned(),
                params: Some(params),
            });
            let Some(Frame::Response(response)) = core.dispatch(&session, request) else {
                panic!("request {method} gets a response");
            };
            response.outcome.unwrap_or_else(|e| panic!("{method}: {e}"))
        };

        // Scan one invented track so changing sync rules changes the plan
        // fingerprint from 0 actions to 1 add action.
        let music = scratch.path().join("music");
        std::fs::create_dir_all(&music).unwrap();
        let fixture = Path::new("../../fixtures/audio/a.mp3");
        std::fs::copy(fixture, music.join("a.mp3")).unwrap();
        let source = dispatch(
            "sources.add",
            json!({
                "commandId": CommandId::from(Id::from_bytes([0x10; 16])),
                "name": "music",
                "path": music,
            }),
        );
        dispatch(
            "library.scan",
            json!({
                "commandId": CommandId::from(Id::from_bytes([0x11; 16])),
                "sourceId": source["source"]["sourceId"],
            }),
        );
        core.with_library(|server, library| {
            let job = server
                .claim_job(Id::from_bytes([0x12; 16]))
                .unwrap()
                .unwrap();
            let row = job.id;
            ritornel_engine::run_scan(
                job,
                server,
                library,
                ritornel_engine::ScanSettings::default(),
            )
            .unwrap();
            server.finish_job(row, JobState::Succeeded, None).unwrap();
        })
        .unwrap();

        assert!(device.claim(DeviceActivity::Reading));
        let initial = read::read_and_plan(&core, &device).expect("initial plan");
        core.device_done(&device, None);
        assert_eq!(initial.plan.counts.add.tracks, 0);

        // Queue a sync without a background worker running so it stays queued.
        let started = dispatch(
            "devices.sync",
            json!({
                "commandId": CommandId::from(Id::from_bytes([0x13; 16])),
                "deviceId": device_id,
                "planRevision": initial.revision,
                "beginAgain": true,
            }),
        );
        let job_id = started["job"]["jobId"].clone();
        assert_eq!(device.state().activity(), DeviceActivity::Syncing);

        // Change rules while the sync is queued; `replan_device` defers it.
        dispatch(
            "devices.set",
            json!({
                "commandId": CommandId::from(Id::from_bytes([0x14; 16])),
                "deviceId": device_id,
                "reserveBytes": 0,
                "rules": [{
                    "syncRuleId": SyncRuleId::from(Id::from_bytes([0x50; 16])),
                    "role": "in_order",
                    "list": "tracks",
                    "unit": "tracks",
                    "query": {},
                }],
            }),
        );
        assert!(device.state().unplanned);

        // Cancel the queued sync before the worker claims it.
        lock(&core.synced().lines.heard).library = None;
        dispatch(
            "jobs.cancel",
            json!({
                "commandId": CommandId::from(Id::from_bytes([0x15; 16])),
                "jobId": job_id,
            }),
        );

        let detail: DeviceDetail =
            serde_json::from_value(dispatch("devices.get", json!({ "deviceId": device_id })))
                .unwrap();
        assert_eq!(detail.device.activity, DeviceActivity::Idle);
        assert!(detail.start.can_sync);
        assert!(!device.state().unplanned);
        assert!(lock(&core.synced().lines.heard).library.is_none());

        let plan = detail.plan.expect("fresh plan after queued cancel");
        assert!(plan.plan_revision > initial.revision);
        assert_eq!(plan.counts.add.tracks, 1);

        // Preflight consumption against the shown revision must succeed rather
        // than rejecting with `PlanStale` (`NotStarted`).
        let consumed = core
            .with_library(|server, library| {
                let computed = plan::for_run(&core, server, library, &device).unwrap();
                server
                    .consume_sync_plan(
                        device.id,
                        plan.plan_revision,
                        Some(computed.fingerprint),
                        None,
                    )
                    .unwrap()
            })
            .unwrap();
        assert!(consumed);
    }

    /// What a first scan shows on the way is part of a root, as is what one shows that was
    /// cancelled: a folder that is synced when the library changes, or that comes meanwhile,
    /// waits until each root that was begun has been read to its end, also where another was.
    /// The end is told also where it changed nothing.
    #[tokio::test]
    async fn no_sync_starts_by_itself_before_a_first_scan_has_ended() {
        use ritornel_contract::{CommandId, Frame, JobState, Request, RequestId, SyncRuleId};
        use serde_json::json;

        let (core, session, scratch, device_id, device) = read_folder_device(None);
        let dispatch = |command: u8, method: &str, mut params: serde_json::Value| {
            params["commandId"] = json!(CommandId::from(Id::from_bytes([command; 16])));
            let request = Frame::Request(Request {
                id: RequestId::Number(1),
                method: method.to_owned(),
                params: Some(params),
            });
            let Some(Frame::Response(response)) = core.dispatch(&session, request) else {
                panic!("request {method} gets a response");
            };
            response.outcome.unwrap_or_else(|e| panic!("{method}: {e}"))
        };
        let claim = |boot| {
            let boot = Id::from_bytes([boot; 16]);
            let claimed = core.with_stores(|stores| stores.server().claim_job(boot).unwrap());
            claimed.flatten().unwrap()
        };
        let threads_end = || {
            let threads = std::mem::take(&mut *lock(&core.synced().threads));
            for thread in threads {
                thread.join().unwrap();
            }
        };
        let music = scratch.path().join("music");
        std::fs::create_dir_all(&music).unwrap();
        let more = scratch.path().join("more");
        std::fs::create_dir_all(&more).unwrap();
        let add = |command, name: &str, path: &Path| {
            let added = dispatch(
                command,
                "sources.add",
                json!({ "name": name, "path": path }),
            );
            added["source"]["sourceId"].clone()
        };
        let (source, other) = (add(0x20, "music", &music), add(0x1f, "more", &more));
        let ask = |command, source: &serde_json::Value| {
            dispatch(command, "library.scan", json!({ "sourceId": source }));
        };
        let put = |file: &str, folder: &Path| {
            let fixture = Path::new("../../fixtures/audio").join(file);
            std::fs::copy(fixture, folder.join(file)).unwrap();
        };
        // Carries the scan that is next to where its job is to end, and gives back its row.
        let scan = |boot| {
            let (job, settings) = (claim(boot), ritornel_engine::ScanSettings::default());
            let row = job.id;
            let scanned = core.with_library(|server, library| {
                ritornel_engine::run_scan(job, server, library, settings).unwrap()
            });
            scanned.unwrap();
            row
        };
        let end = |row, state| {
            let ended = core.with_stores(|stores| stores.server().finish_job(row, state, None));
            ended.unwrap().unwrap();
        };
        // Whether a sync is asked for by now.
        let starts = || {
            threads_end();
            let active = core.with_stores(|stores| stores.server().is_active(JOB).unwrap());
            active.unwrap()
        };

        put("a.mp3", &music);
        ask(0x21, &source);
        end(scan(0x21), JobState::Canceled);
        let rules = json!([{
            "syncRuleId": SyncRuleId::from(Id::from_bytes([0x50; 16])),
            "role": "in_order", "list": "tracks", "unit": "tracks", "query": {},
        }]);
        let settings = json!({ "deviceId": device_id, "rules": rules, "onLibraryChange": "sync" });
        dispatch(0x22, "devices.set", settings);
        assert!(device.claim(DeviceActivity::Reading));
        let planned = read::read_and_plan(&core, &device).expect("a plan");
        core.device_done(&device, None);
        let sync = json!({
            "deviceId": device_id, "planRevision": planned.revision, "beginAgain": true,
        });
        dispatch(0x23, "devices.sync", sync);
        run::start_run(&core, claim(0x24), &Arc::new(AtomicBool::new(false)));
        assert!(!starts(), "the first sync has ended");

        let scanning = core.enter_scan();
        put("g1.mp3", &music);
        ask(0x25, &source);
        let row = scan(0x25);
        plan::library_changed(&core);
        assert!(!starts(), "the library changed");
        read::start(&core, &device, read::Trigger::Attached);
        assert!(!starts(), "the folder came");
        end(row, JobState::Canceled);
        drop(scanning);
        plan::library_changed(&core);
        assert!(!starts(), "the scan was cancelled");

        // Both are asked for before either has come to its end.
        put("g2.mp3", &more);
        ask(0x28, &source);
        ask(0x29, &other);
        end(scan(0x2a), JobState::Succeeded);
        end(scan(0x2b), JobState::Canceled);
        plan::library_changed(&core);
        assert!(!starts(), "the other root was cancelled");
        read::start(&core, &device, read::Trigger::Attached);
        assert!(!starts(), "the folder came again");

        lock(&core.synced().lines.heard).library = None;
        ask(0x26, &other);
        let settings = ritornel_engine::ScanSettings::default();
        let boot = Id::from_bytes([0x27; 16]);
        let worker = crate::jobs::Worker::start(Arc::clone(&core), boot, settings).unwrap();
        let until = Instant::now() + Duration::from_secs(20);
        let heard = || core.synced().lines.wait(Duration::ZERO, until);
        while !matches!(heard(), Some((_, true))) {
            assert!(Instant::now() < until, "nobody was told of the end");
        }
        tokio::task::spawn_blocking(move || worker.stop())
            .await
            .unwrap();
        plan::library_changed(&core);
        assert!(starts(), "the scan has ended");
    }

    /// How a run ended whose writes of its end, and of its job's, are each refused once: the
    /// run's outcome and its job's state as stored, and how often each write was tried. The run
    /// is cancelled first for `stopped`, and panics for `cut_off`. The server is told to stop
    /// where the run gets to `stops_at`.
    fn end_refused_once(
        outcome: &'static str,
        stops_at: Option<RunPoint>,
    ) -> ((Option<String>, u32), (ritornel_contract::JobState, u32)) {
        use ritornel_contract::{CommandId, Frame, Request, RequestId};
        use serde_json::json;

        let stopped: Arc<std::sync::OnceLock<std::sync::Weak<Core>>> = Arc::default();
        let told = Arc::clone(&stopped);
        let hook: RunHook = Arc::new(move |point| {
            if stops_at == Some(point) {
                told.get().unwrap().upgrade().unwrap().begin_shutdown();
            }
            let panics = outcome == "cut_off" && point == RunPoint::EpochBegun;
            assert!(!panics, "a test ends the run");
            true
        });
        let (core, session, _scratch, device_id, device) = read_folder_device(Some(hook));
        stopped.set(Arc::downgrade(&core)).unwrap();
        let dispatch = |method: &str, params: serde_json::Value| {
            let request = Frame::Request(Request {
                id: RequestId::Number(1),
                method: method.to_owned(),
                params: Some(params),
            });
            let Some(Frame::Response(response)) = core.dispatch(&session, request) else {
                panic!("request {method} gets a response");
            };
            response.outcome.unwrap_or_else(|e| panic!("{method}: {e}"))
        };
        assert!(device.claim(DeviceActivity::Reading));
        let planned = read::read_and_plan(&core, &device).expect("a plan");
        core.device_done(&device, None);
        dispatch(
            "devices.sync",
            json!({
                "commandId": CommandId::from(Id::from_bytes([0x13; 16])),
                "deviceId": device_id,
                "planRevision": planned.revision,
                "beginAgain": true,
            }),
        );
        let job = core
            .with_stores(|stores| stores.server().claim_job(Id::from_bytes([0x14; 16])))
            .unwrap()
            .unwrap()
            .unwrap();
        let job_id = job.public_id;
        if outcome == "stopped" {
            dispatch(
                "jobs.cancel",
                json!({
                    "commandId": CommandId::from(Id::from_bytes([0x15; 16])),
                    "jobId": ritornel_contract::JobId::from(job_id),
                }),
            );
        }
        let job_tries = crate::testing::refuse_job_end(&core);
        let run_tries = core
            .with_library(|_, library| {
                library.run_on_writer_for_test(|connection| {
                    Ok(crate::testing::refuse_once(
                        connection,
                        "UPDATE OF ended_at_ms ON sync_run",
                    )?)
                })
            })
            .unwrap()
            .unwrap();

        run::start_run(&core, job, &Arc::new(AtomicBool::new(false)));
        let threads = std::mem::take(&mut *lock(&core.synced().threads));
        for thread in threads {
            thread.join().unwrap();
        }
        let is_idle = device.state().activity() == DeviceActivity::Idle;
        assert_eq!(
            is_idle,
            stops_at.is_none(),
            "the device is let go unless the server stops"
        );
        let stored = core
            .with_library(|_, library| {
                library.run_on_writer_for_test(|connection| {
                    let sql = "SELECT outcome FROM sync_run";
                    Ok(connection.query_row(sql, [], |row| row.get(0))?)
                })
            })
            .unwrap()
            .unwrap();
        let state = core
            .with_stores(|stores| stores.server().job(job_id).unwrap().unwrap().state)
            .unwrap();
        (
            (stored, run_tries.load(Ordering::SeqCst)),
            (state, job_tries.load(Ordering::SeqCst)),
        )
    }

    /// A run that is done, one that is stopped and one that panics each end as what they were,
    /// and so do their jobs, where the write that ends them fails once.
    #[tokio::test]
    async fn end_of_a_run_that_was_not_saved_is_written_again() {
        use ritornel_contract::JobState;

        for (outcome, state) in [
            ("complete", JobState::Succeeded),
            ("stopped", JobState::Canceled),
            ("cut_off", JobState::Failed),
        ] {
            let ended = end_refused_once(outcome, None);
            assert_eq!(ended, ((Some(outcome.to_owned()), 2), (state, 2)));
        }
    }

    /// Where the server stops before one of the two is saved, neither is written after that, and
    /// the device is not planned for: a server that has started since may have settled them.
    #[tokio::test]
    async fn stop_leaves_a_run_and_its_job_that_were_not_ended_to_the_next_server() {
        use ritornel_contract::JobState;

        let done = Some("complete".to_owned());
        for (outcome, stops_at, run, job_tries) in [
            ("complete", RunPoint::MarkerWritten, (None, 1), 0),
            ("complete", RunPoint::AfterRun, (done, 2), 1),
            ("cut_off", RunPoint::EpochBegun, (None, 0), 1),
        ] {
            let ended = end_refused_once(outcome, Some(stops_at));
            assert_eq!(ended, (run, (JobState::Running, job_tries)));
        }
    }
}
