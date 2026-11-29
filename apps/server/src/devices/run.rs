//! A run: Open, Read, Plan, Adopt, Copy, Finish. See "Sync runs" in
//! docs/internals/server.md.
//!
//! What a device is asked for is written down first, a window at a time, with
//! what it may destroy and what it must leave, in the transaction that
//! records what became of the window before. A run that ends between the two
//! leaves one window in doubt, which the next read of the device settles by
//! what is on it.

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ritornel_contract::methods::{DevicesSync, Method};
use ritornel_contract::{
    Id, SyncDeviceActionKind as Kind, SyncDeviceActionReason as Reason, SyncDeviceActionState,
    SyncDeviceActivity, SyncDeviceChange, SyncDeviceKind, SyncDeviceOutcome, SyncDeviceSetup,
    SyncDeviceStepName, SyncDeviceWhenFull,
};
use ritornel_device::{
    Authority, DeviceError, Expected, Marker, ObjectKey, ObjectPath, Progress as DeviceProgress,
    Put, Replaces, RootMarker, Token, mounted,
};
use ritornel_engine::sync::{
    Action, FILE_MS, FrozenAction, FrozenRun, Issue, Issued, IssuedKind, Master, OpenRun, Settled,
    SyncInputs, WindowResult, check_adopt, delete_first, settle,
};
use ritornel_engine::transcode::{
    Cover, EncodeItem, Encoding, PreparedTransfer, SYNC_WINDOW, Sent, TransferAudio, TransferItem,
};
use ritornel_engine::{
    Command, Error, Fingerprint, Job, JobCancel, JobState, JobStop, NewJob, Progress, step_command,
};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

use super::read::{self, ReadNow};
use super::{Device, Live, Logs, Open, RunPoint, log_failed, plan};
use crate::dispatch::{Core, Transcodes, track_row};
use crate::jobs::SAVE_EVERY;

/// The kind of a run's job.
pub(crate) const JOB: &str = DevicesSync::NAME;

/// The most removes in one window: they need no transfer.
const REMOVES: usize = 32;

/// How many writes in a row may fail before a run gives up on its device.
const FAILED_IN_A_ROW: u32 = 5;

/// The least written for its speed to be worth keeping.
const MEASURED_BYTES: u64 = 8 << 20;

/// Why a job that an earlier run of the server left is failed.
pub(super) const SERVER_STOPPED: &str = "the server stopped before the sync had ended";

/// What a job of a run was asked for.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunParams {
    pub(crate) device_id: Id,
    pub(crate) plan_revision: u64,
    pub(crate) adopt: bool,
    pub(crate) accept_cut: bool,
    pub(crate) skip_retags: bool,
    /// The run of the server that took it: what it read of the device is
    /// gone with it.
    pub(crate) boot: Id,
}

/// The run a job makes.
pub(crate) fn run_of(job: Id) -> Id {
    step_command(job, 1)
}

/// How a run came to its end, where it did not do all of it.
#[derive(Debug)]
enum Ended {
    /// A person stopped it.
    Stopped,
    /// The device went, or the server is stopping.
    CutOff,
    /// It could not be done, for this reason, with what the system said.
    Failed(&'static str, Option<String>),
    /// A test ended it as a crash would.
    Crashed,
}

impl From<Error> for Ended {
    fn from(error: Error) -> Self {
        Self::Failed("engine", Some(error.to_string()))
    }
}

impl From<read::ReadFailed> for Ended {
    fn from(failed: read::ReadFailed) -> Self {
        match failed {
            read::ReadFailed::Device(DeviceError::Detached) | read::ReadFailed::Closed => {
                Self::CutOff
            }
            read::ReadFailed::Stopped => Self::Stopped,
            read::ReadFailed::Device(error) => Self::Failed("read_failed", Some(error.to_string())),
            read::ReadFailed::Engine(error) => error.into(),
        }
    }
}

impl From<DeviceError> for Ended {
    fn from(error: DeviceError) -> Self {
        match error {
            DeviceError::Detached => Self::CutOff,
            DeviceError::Cancelled => Self::Stopped,
            error => Self::Failed("device", Some(error.to_string())),
        }
    }
}

/// Queues a run of a device that was claimed for one, and says so of it. The
/// claim is let go if it cannot be, or if its command was carried out before.
pub(crate) fn start_job(
    core: &Core,
    stores: &crate::dispatch::Stores,
    device: &Device,
    command: Command,
    params: RunParams,
    session: Option<Id>,
) -> Result<(Job, Id), Error> {
    // The worker that claims the job waits for this.
    let _starting = super::lock(&device.starting);
    let queued = serde_json::to_string(&params)
        .map_err(Error::Json)
        .and_then(|params_json| {
            stores.server().start_job_of_its_own(
                command,
                JOB,
                NewJob {
                    kind: JOB,
                    dedupe_key: device.id.to_string(),
                    params_json,
                    target_kind: "device",
                    target: device.id,
                    session,
                },
            )
        });
    let job = match queued {
        Ok((job, true)) => job,
        // Sent twice at once: it is the other's, which has ended or the claim
        // would be its own.
        Ok((job, false)) => {
            core.device_idle(device);
            let run = run_of(job.public_id);
            return Ok((job, run));
        }
        Err(failed) => {
            core.device_idle(device);
            return Err(failed);
        }
    };
    let run = run_of(job.public_id);
    core.synced().at(RunPoint::Queued);
    device.state().run = Some(Live::new(run, job.public_id, params.adopt));
    core.synced().changed(
        device,
        &[SyncDeviceChange::State, SyncDeviceChange::Actions],
    );
    core.publish_stored_job(stores, &job);
    core.jobs().wake();
    // Cancelled as soon as it was there, before it was this device's.
    if let Ok(Some(now)) = stores.server().job(job.public_id)
        && now.state == JobState::Cancelled
    {
        cancelled_unclaimed(core, &now);
    }
    Ok((job, run))
}

/// Starts a run of a device that nothing keeps from starting by itself.
pub(super) fn start_unattended(core: &Arc<Core>, device: &Arc<Device>, planned: &plan::Planned) {
    if core.synced().stopping() || !core.synced().claim(device, SyncDeviceActivity::Syncing) {
        return;
    }
    let Some(boot) = core.synced().boot() else {
        return core.device_idle(device);
    };
    let params = RunParams {
        device_id: device.id,
        plan_revision: planned.revision,
        adopt: false,
        accept_cut: false,
        skip_retags: false,
        boot,
    };
    let command = core.new_id().and_then(|id| {
        let fingerprint = serde_json::to_vec(&params).map_err(Error::Json)?;
        Ok(Command {
            id,
            fingerprint: Fingerprint::of(JOB, &fingerprint),
        })
    });
    let command = match command {
        Ok(command) => command,
        Err(failed) => {
            core.device_idle(device);
            return log_failed(device.id, "a sync could not start by itself", &failed);
        }
    };
    // It lets the claim go if it cannot begin.
    let started = core.with_stores(|stores| start_job(core, stores, device, command, params, None));
    let Some(started) = started else {
        return core.device_idle(device);
    };
    match started {
        Ok((job, _)) => {
            info!(device = %device.id, job_id = %job.public_id, "a sync starts by itself");
        }
        Err(failed) => {
            log_failed(device.id, "a sync could not start by itself", &failed);
        }
    }
}

/// Runs a claimed job on a thread of its own: a sync takes hours where
/// another job takes minutes, and holds none of them up.
pub(crate) fn start_run(core: &Arc<Core>, job: Job, shutdown: &Arc<AtomicBool>) {
    let (row, job_id) = (job.id, job.public_id);
    let device = serde_json::from_str::<RunParams>(&job.params_json)
        .ok()
        .and_then(|params| core.synced().get(params.device_id));
    core.synced().at(RunPoint::Claimed);
    if let Some(device) = &device {
        // Whatever becomes of it here, it is the device's by then.
        drop(super::lock(&device.starting));
    }
    let spawned = if core.synced().at(RunPoint::Spawning) {
        let (core_, device) = (Arc::clone(core), device.clone());
        let shutdown = Arc::clone(shutdown);
        core.synced().spawn("ritornel-device-sync", move || {
            crate::jobs::caught(&core_, job, |job| carry(&core_, job, &shutdown));
            if let Some(device) = device {
                let_go(&core_, &device, job_id);
            }
        })
    } else {
        Err(std::io::Error::other("a test refuses the thread"))
    };
    if let Err(failed) = spawned {
        error!(job_id = %job_id, error = %failed, "a sync could not begin");
        finish_job(core, row, JobState::Failed, Some(failed.to_string()));
        if let Some(device) = device {
            let_go(core, &device, job_id);
        }
    }
}

/// Lets go of a device whose run never began, or panicked, with whatever it
/// left open: the next read settles what it was at.
fn let_go(core: &Core, device: &Device, job: Id) {
    let mut state = device.state();
    let left = state
        .run
        .as_ref()
        .is_some_and(|live| live.job == job && !live.crashed);
    if !left {
        return;
    }
    state.run = None;
    state.read = None;
    drop(state);
    let _ = core.with_library(|_, library| {
        library.close_sync_run(run_of(job), SyncDeviceOutcome::CutOff, None, None)
    });
    core.device_idle(device);
    core.look_at_devices();
}

/// A job of a run that was cancelled before it was claimed: its device is
/// let go.
pub(crate) fn cancelled_unclaimed(core: &Core, job: &Job) {
    let Ok(params) = serde_json::from_str::<RunParams>(&job.params_json) else {
        return;
    };
    let Some(device) = core.synced().get(params.device_id) else {
        return;
    };
    let mut state = device.state();
    if state
        .run
        .as_ref()
        .is_some_and(|live| live.job == job.public_id)
    {
        state.run = None;
        drop(state);
        core.device_idle(&device);
    }
}

/// A run that is asked to stop says so.
pub(crate) fn stopping(core: &Core, job: &Job) {
    let Ok(params) = serde_json::from_str::<RunParams>(&job.params_json) else {
        return;
    };
    let Some(device) = core.synced().get(params.device_id) else {
        return;
    };
    if let Some(live) = &mut device.state().run
        && live.job == job.public_id
    {
        live.stopping = true;
    }
    core.synced().changed(&device, &[SyncDeviceChange::State]);
}

fn finish_job(core: &Core, row: i64, state: JobState, failure: Option<String>) {
    match core.with_stores(|stores| stores.server().finish_job(row, state, failure)) {
        Some(Ok(job)) => core.publish_job(&job),
        Some(Err(failed)) => error!(error = %failed, "a sync's end could not be saved"),
        None => {}
    }
}

/// Carries a claimed job to its end.
fn carry(core: &Arc<Core>, job: Job, shutdown: &Arc<AtomicBool>) {
    let params: RunParams = match serde_json::from_str(&job.params_json) {
        Ok(params) => params,
        Err(failed) => {
            return finish_job(core, job.id, JobState::Failed, Some(failed.to_string()));
        }
    };
    let device = core.synced().get(params.device_id);
    let (Some(device), true) = (device, core.synced().boot() == Some(params.boot)) else {
        // Its run, if it opened one, was closed as this server started.
        return finish_job(
            core,
            job.id,
            JobState::Failed,
            Some(SERVER_STOPPED.to_owned()),
        );
    };
    let cancel = match crate::jobs::cancel_handle(core, job.id, shutdown) {
        Some(Ok(cancel)) => cancel,
        Some(Err(failed)) => {
            return finish_job(core, job.id, JobState::Failed, Some(failed.to_string()));
        }
        None => return,
    };
    // Its session ends with it, before the next read opens another.
    let ended = Run::new(core, &device, &job, params, cancel).carry_out();
    let (state, failure) = match ended {
        None => return,
        Some((SyncDeviceOutcome::Complete | SyncDeviceOutcome::FailedInPart, _)) => {
            (JobState::Succeeded, None)
        }
        Some((SyncDeviceOutcome::Stopped, _)) => (JobState::Cancelled, None),
        Some((_, why)) => (JobState::Failed, why),
    };
    // What is on the device now is read before the device is let go, so that
    // what the next sync would do is said as soon as this one has ended.
    let here = device.state().here.is_some();
    device.state().run = None;
    if here && !core.synced().stopping() {
        device.turn(Some(SyncDeviceActivity::Reading));
        core.synced().changed(
            &device,
            &[SyncDeviceChange::State, SyncDeviceChange::Actions],
        );
        read::read_and_plan(core, &device);
    } else {
        let _ = core.with_library(|server, library| {
            if let Err(failed) = plan::replan(core, server, library, &device) {
                log_failed(
                    device.id,
                    "a sync could not be planned after a run",
                    &failed,
                );
            }
        });
    }
    // The job ends first: a sync that is asked for as soon as the device may
    // be claimed is a job of its own.
    finish_job(core, job.id, state, failure);
    core.device_done(&device);
    core.look_at_devices();
}

/// One run under way.
struct Run<'a> {
    core: &'a Arc<Core>,
    device: &'a Device,
    job: &'a Job,
    params: RunParams,
    cancel: JobCancel,
    run: Id,
    write_bps: Option<u64>,
    saved: Instant,
}

impl<'a> Run<'a> {
    fn new(
        core: &'a Arc<Core>,
        device: &'a Device,
        job: &'a Job,
        params: RunParams,
        cancel: JobCancel,
    ) -> Self {
        Self {
            core,
            device,
            job,
            params,
            cancel,
            run: run_of(job.public_id),
            write_bps: None,
            saved: Instant::now(),
        }
    }

    /// Runs `work` with the databases, or ends the run with the server.
    fn library<T>(
        &self,
        work: impl FnOnce(
            &ritornel_engine::ServerStore,
            &ritornel_engine::LibraryStore,
        ) -> Result<T, Error>,
    ) -> Result<T, Ended> {
        Ok(self.core.with_library(work).ok_or(Ended::CutOff)??)
    }

    /// Whether to go on.
    fn go_on(&self) -> Result<(), Ended> {
        if self.core.synced().stopping() {
            return Err(Ended::CutOff);
        }
        match self.cancel.stopped() {
            None => Ok(()),
            Some(JobStop::Cancelled) => Err(Ended::Stopped),
            Some(JobStop::Shutdown) => Err(Ended::CutOff),
        }
    }

    fn at(&self, point: RunPoint) -> Result<(), Ended> {
        if self.core.synced().at(point) {
            Ok(())
        } else {
            Err(Ended::Crashed)
        }
    }

    fn step(&self, step: SyncDeviceStepName) {
        if let Some(live) = &mut self.device.state().run {
            live.step = Some(step);
        }
        self.core
            .synced()
            .changed(self.device, &[SyncDeviceChange::State]);
    }

    /// Opens the run, carries it out and closes it. `None` where a test ended
    /// it as a crash would.
    fn carry_out(mut self) -> Option<(SyncDeviceOutcome, Option<String>)> {
        let opened = self.library(|_, library| {
            library.open_sync_run(OpenRun {
                run: self.run,
                command: step_command(self.job.public_id, 0),
                job: self.job.public_id,
                target: self.device.id,
                host: self.core.server_id(),
                plan_revision: self.params.plan_revision,
                adopt: self.params.adopt,
                accept_cut: self.params.accept_cut,
                skip_retags: self.params.skip_retags,
            })
        });
        if let Err(failed) = opened {
            let why = match failed {
                Ended::Failed(_, Some(why)) => why,
                _ => "the server is stopping".to_owned(),
            };
            return Some((SyncDeviceOutcome::Failed, Some(why)));
        }
        info!(device = %self.device.id, run = %self.run, "a sync begins");
        let done = self.carry_steps();
        let (outcome, code, said) = match done {
            Ok(outcome) => (outcome, None, None),
            Err(Ended::Stopped) => (SyncDeviceOutcome::Stopped, None, None),
            Err(Ended::CutOff) => (SyncDeviceOutcome::CutOff, Some("cut_off"), None),
            Err(Ended::Failed(code, said)) => (SyncDeviceOutcome::Failed, Some(code), said),
            Err(Ended::Crashed) => {
                if let Some(live) = &mut self.device.state().run {
                    live.crashed = true;
                }
                return None;
            }
        };
        if matches!(outcome, SyncDeviceOutcome::CutOff) {
            self.device.state().read = None;
        }
        let why = code.map(|code| match &said {
            Some(said) => format!("{code}: {said}"),
            None => code.to_owned(),
        });
        match outcome {
            // Recorded with the last of what it did.
            SyncDeviceOutcome::Complete | SyncDeviceOutcome::FailedInPart => {}
            _ => {
                let closed = self.library(|_, library| {
                    library.close_sync_run(self.run, outcome, why.clone(), self.write_bps)
                });
                if let Err(Ended::Failed(_, Some(failed))) = closed {
                    error!(run = %self.run, error = %failed, "a run could not be closed");
                }
            }
        }
        info!(device = %self.device.id, run = %self.run, ?outcome, why, "a sync has ended");
        Some((outcome, why))
    }

    fn carry_steps(&mut self) -> Result<SyncDeviceOutcome, Ended> {
        self.go_on()?;
        self.step(SyncDeviceStepName::Read);
        let (read, mut open) = self.read()?;
        let open = &mut open;
        self.go_on()?;
        self.step(SyncDeviceStepName::Plan);
        let planned = self.planned()?;
        let plays_read = self.set_up(&read, &planned)?;
        self.freeze(&read, &planned, plays_read)?;
        let (root, epoch) = match planned.inputs.epoch {
            Some((epoch, root)) if !self.params.adopt => (root, epoch),
            _ => {
                self.step(SyncDeviceStepName::Adopt);
                self.adopt(open, &read, &planned)?
            }
        };
        self.step(SyncDeviceStepName::Copy);
        let authority = Authority {
            inventory: read.inventory,
            root,
            epoch,
            reserve_bytes: planned.inputs.settings.room.reserve(&read.storage),
        };
        open.session.clear_partial(&authority)?;
        // Before a file is recorded where one of these was.
        self.library(|_, library| library.sync_close(self.device.id, planned.plan.close.clone()))?;
        let transcodes = self.core.transcodes();
        let cluster = read.storage.cluster_bytes;
        let mut copying = Copying::new(self, open, &planned, transcodes, authority, cluster)?;
        let copied = copying.all();
        let done = copying.ended();
        self.write_bps = done.write_bps;
        copied?;
        self.step(SyncDeviceStepName::Finish);
        self.finish(open, &authority, &done)
    }

    /// What is on the device now: every write stands on what its own session
    /// read.
    fn read(&self) -> Result<(Arc<ReadNow>, Open), Ended> {
        let read = read::read(self.core, self.device, &|| self.go_on().is_err());
        if matches!(read, Err(read::ReadFailed::Stopped)) {
            self.go_on()?;
        }
        let (read, open) = read?;
        let read = Arc::new(read);
        self.device.state().read = Some(Arc::clone(&read));
        self.read_plays(read.plays_read);
        Ok((read, open))
    }

    /// Says that plays were read, where any were.
    fn read_plays(&self, plays: u64) {
        if plays > 0 {
            self.core.wake_scrobbler();
            self.core
                .synced()
                .changed(self.device, &[SyncDeviceChange::Plays]);
        }
    }

    /// Sets up a device that is new, now that its plan stands, and keeps its
    /// plays and what else it holds before anything on it changes: a line is
    /// of what held its path then, and a file this run writes is not that.
    /// How many plays the run read, its own read's included.
    fn set_up(&self, read: &ReadNow, planned: &plan::Planned) -> Result<u64, Ended> {
        if planned.target.setup == SyncDeviceSetup::Ready {
            return Ok(read.plays_read);
        }
        let here = self.device.state().here.clone().ok_or(Ended::CutOff)?;
        let plays = self.library(|_, library| {
            library.sync_set_up(self.run)?;
            library.record_sync_unmanaged(self.device.id, &planned.plan.unmanaged)?;
            if !planned.target.settings.read_plays || read.logs.is_empty() {
                return Ok(0);
            }
            read::ingest(
                self.core,
                library,
                self.device.id,
                &here,
                &read.probe,
                &read.logs,
            )
        })?;
        self.read_plays(plays);
        self.core
            .synced()
            .changed(self.device, &[SyncDeviceChange::Settings]);
        Ok(plays)
    }

    /// The plan, if it is the one that was asked for and may be carried out.
    fn planned(&self) -> Result<plan::Planned, Ended> {
        let planned = self
            .core
            .with_library(|server, library| plan::replan(self.core, server, library, self.device))
            .ok_or(Ended::CutOff)?
            .map_err(|failed| match failed {
                plan::NoPlan::NotYet(why) => Ended::Failed(why, None),
                plan::NoPlan::Wrong(why) => Ended::Failed("bad_source", Some(why)),
                plan::NoPlan::Engine(error) => error.into(),
            })?;
        if planned.revision != self.params.plan_revision {
            return Err(Ended::Failed("plan_stale", None));
        }
        // What was played is kept before a file it was played from goes.
        let logs = self.device.state().read.as_ref().map(|read| read.logs_read);
        if planned.target.settings.read_plays {
            match logs {
                Some(Logs::Read) | None => {}
                Some(Logs::TooLong) => return Err(Ended::Failed("log_too_long", None)),
                // Its plays were wanted only once it had been read.
                Some(Logs::NotAsked) => return Err(Ended::Failed("plan_stale", None)),
            }
        }
        let set_up = planned.target.setup == SyncDeviceSetup::Ready;
        let Some(state) = planned.state else {
            return Err(Ended::CutOff);
        };
        check_adopt(self.params.adopt, set_up, state)
            .map_err(|bad| Ended::Failed("adopt", Some(bad.to_string())))?;
        if !planned.plan.fits
            && planned.inputs.settings.room.when_full == SyncDeviceWhenFull::Ask
            && !self.params.accept_cut
        {
            return Err(Ended::Failed("does_not_fit", None));
        }
        Ok(planned)
    }

    fn freeze(
        &self,
        read: &ReadNow,
        planned: &plan::Planned,
        plays_read: u64,
    ) -> Result<(), Ended> {
        let retag = |action: &Action| {
            self.params.skip_retags
                && action.kind == Kind::Replace
                && matches!(action.reason, Reason::Tags | Reason::Cover)
        };
        let actions: Vec<FrozenAction> = planned
            .plan
            .actions
            .iter()
            .zip(&planned.rows)
            .map(|(action, row)| FrozenAction {
                row: row.clone(),
                appearance: action.appearance,
                source: action
                    .file
                    .as_ref()
                    .filter(|_| matches!(action.kind, Kind::Add | Kind::Replace))
                    .map(|file| (file.item, file.revision)),
                object: action.old.as_ref().map(|(object, _)| *object),
                key: action.file.as_ref().map(|file| file.key),
                expect_old: action.expect_old,
                left_out: match action.kind {
                    Kind::Conflict => Some("undecided"),
                    Kind::Blocked => Some("blocked"),
                    _ if retag(action) => Some("skip_retags"),
                    _ => None,
                },
            })
            .collect();
        let total = actions
            .iter()
            .filter(|action| action.left_out.is_none())
            .count() as u64;
        let bytes: u64 = actions
            .iter()
            .filter(|action| action.left_out.is_none() && action.row.kind != Kind::Remove)
            .map(|action| action.row.bytes)
            .sum();
        self.library(|_, library| {
            library.freeze_sync_run(
                self.run,
                FrozenRun {
                    session: read.session,
                    inventory: read.inventory,
                    inventory_at_ms: read.inventory_at_ms,
                    library_revision: planned.inputs.revision,
                    probe: read.probe.clone(),
                    plays_read,
                    actions,
                },
            )
        })?;
        if let Some(live) = &mut self.device.state().run {
            live.actions_total = total;
            live.bytes_total = bytes;
        }
        self.core.synced().changed(
            self.device,
            &[SyncDeviceChange::State, SyncDeviceChange::Actions],
        );
        Ok(())
    }

    /// Begins a new epoch of the device's storage: the record first, then the
    /// marker that names it.
    fn adopt(
        &self,
        open: &mut Open,
        read: &ReadNow,
        planned: &plan::Planned,
    ) -> Result<(Token, u64), Ended> {
        let target = Token(*self.device.id.as_bytes());
        // A marker of an epoch the library has forgotten is not outdone by
        // one that is numbered as it was.
        let beyond = read
            .marker
            .as_deref()
            .and_then(|text| RootMarker::parse(text).ok())
            .filter(|marker| marker.target == target)
            .map_or(1, |marker| marker.epoch.saturating_add(1));
        let here = match planned.target.kind {
            SyncDeviceKind::Folder => Some(self.device.state().here.clone().ok_or(Ended::CutOff)?),
            SyncDeviceKind::Player => None,
        };
        let held = planned
            .target
            .identities
            .first()
            .and_then(|identity| identity.root);
        let begun = self
            .core
            .writing_both(|server, library| -> Result<_, Error> {
                let root = match held {
                    Some(root) if !library.sync_root_used(root)? => root,
                    _ => Token(*server.fresh_id()?.as_bytes()),
                };
                if let Some(held) = held.filter(|held| *held != root && here.is_some()) {
                    server.expect_sync_root(self.device.id, held, root)?;
                }
                let epoch = library.begin_sync_epoch(self.run, beyond, root)?;
                Ok((root, epoch))
            });
        let (root, epoch) = begun.ok_or(Ended::CutOff)??;
        self.at(RunPoint::EpochBegun)?;
        if let Some(here) = here {
            self.library(|server, _| server.bind_sync_root(root, &here.volume.root))?;
        }
        let authority = Authority {
            inventory: read.inventory,
            root,
            epoch,
            reserve_bytes: 0,
        };
        let marker = RootMarker {
            target,
            root,
            epoch,
            run: None,
        };
        open.session
            .write_marker(&authority, Marker::Root, &marker.to_text())?;
        Ok((root, epoch))
    }

    /// Makes sure of what was written, and says on the device and in the
    /// library that the run came to its end.
    fn finish(
        &self,
        open: &mut Open,
        authority: &Authority,
        done: &Copied,
    ) -> Result<SyncDeviceOutcome, Ended> {
        open.session.flush()?;
        match open.session.clear_sidecars(authority, &done.written) {
            Ok(sidecars) if sidecars.left > 0 => {
                info!(device = %self.device.id, left = sidecars.left, "sidecar files are left on a device");
            }
            Ok(_) => {}
            Err(DeviceError::Detached) => return Err(Ended::CutOff),
            Err(failed) => log_failed(self.device.id, "sidecar files were not cleared", &failed),
        }
        let marker = RootMarker {
            target: Token(*self.device.id.as_bytes()),
            root: authority.root,
            epoch: authority.epoch,
            run: Some(Token(*self.run.as_bytes())),
        }
        .to_text();
        self.library(|_, library| library.expect_sync_marker(self.run, &marker))?;
        self.at(RunPoint::MarkerExpected)?;
        open.session
            .write_marker(authority, Marker::Root, &marker)?;
        self.at(RunPoint::MarkerWritten)?;
        let outcome = if done.in_part {
            SyncDeviceOutcome::FailedInPart
        } else {
            SyncDeviceOutcome::Complete
        };
        self.library(|server, library| {
            library.close_sync_run(self.run, outcome, None, self.write_bps)?;
            if outcome == SyncDeviceOutcome::Complete {
                server.choices_carried_out(self.device.id)?;
            }
            Ok(())
        })?;
        Ok(outcome)
    }

    /// Saves the job's counters, about once a second.
    fn save(&mut self, done: &Copied, force: bool) {
        if !force && self.saved.elapsed() < SAVE_EVERY {
            return;
        }
        self.saved = Instant::now();
        let signed = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let total = self
            .device
            .state()
            .run
            .as_ref()
            .map(|live| signed(live.actions_total));
        let progress = Progress {
            done: signed(done.done),
            total,
            bytes: signed(done.bytes),
            failed: signed(done.failed),
            ..Progress::default()
        };
        if let Some(Ok(job)) = self
            .core
            .with_stores(|stores| stores.server().save_progress(self.job.id, progress))
        {
            self.core.publish_job(&job);
        }
    }
}

/// What a run has copied so far.
#[derive(Debug, Default)]
struct Copied {
    written: Vec<ObjectKey>,
    done: u64,
    failed: u64,
    bytes: u64,
    /// Whether anything that was planned was not done.
    in_part: bool,
    write_bps: Option<u64>,
}

/// An action of a run, and its place.
#[derive(Debug, Clone)]
struct Todo {
    ordinal: u64,
    action: Action,
}

/// An action whose window is being carried out.
struct Asked {
    todo: Todo,
    transfer: Option<PreparedTransfer>,
}

/// The Copy step.
struct Copying<'r, 'a> {
    run: &'r mut Run<'a>,
    open: &'r mut Open,
    authority: Authority,
    inputs: &'r SyncInputs,
    roots: HashMap<String, PathBuf>,
    transcodes: Option<Arc<Transcodes>>,
    runtime: tokio::runtime::Handle,
    todo: VecDeque<Todo>,
    rows: &'r [ritornel_engine::sync::PlanRow],
    /// What became of the window before, to be written down with the next.
    results: Vec<WindowResult>,
    copied: Copied,
    /// The cover written last: the tracks of an album share one.
    cover: Option<(Id, Option<Arc<[u8]>>)>,
    warming: Option<Warming>,
    in_a_row: u32,
    /// Whether one more file did not fit.
    full: bool,
    /// What Ritornel's files take on the device.
    managed: u64,
    cluster: u64,
    default_write_bps: u64,
    spent: Duration,
    timed_bytes: u64,
}

/// Encodes to come, made while the device is written.
struct Warming {
    task: tokio::task::JoinHandle<()>,
    through: u64,
}

impl Warming {
    fn needs_refill(&self, next: u64, uncached_remaining: impl Iterator) -> bool {
        if self.task.is_finished() {
            uncached_remaining.take(SYNC_WINDOW).count() < SYNC_WINDOW
        } else {
            self.through <= next
        }
    }
}

impl Drop for Warming {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Uses the rate of this run once it has timed enough device writes.
fn current_write_bps(default: u64, saved: Option<u64>, timed_bytes: u64, rate: Option<u64>) -> u64 {
    rate.filter(|&bps| timed_bytes >= MEASURED_BYTES && bps > 0)
        .or(saved)
        .unwrap_or(default)
        .max(1)
}

/// Workers needed to encode the upcoming audio while its files are being written.
/// Each file contributes its output bytes and its duration still to encode.
fn warm_workers(
    pool_workers: NonZeroUsize,
    write_bps: u64,
    upcoming: impl Iterator<Item = (u64, u64)>,
) -> NonZeroUsize {
    let (mut bytes, mut encode_ms, mut files) = (0_u128, 0_u128, 0_u128);
    for (size, duration) in upcoming.take(pool_workers.get().saturating_mul(2)) {
        bytes += u128::from(size);
        encode_ms += u128::from(duration);
        files += 1;
    }
    let transfer_ms = bytes.saturating_mul(1000) / u128::from(write_bps.max(1));
    let copy_ms = transfer_ms
        .saturating_add(files * u128::from(FILE_MS))
        .max(1);
    let worker_ms = encode_ms as f64 / plan::ENCODE_RATE;
    let needed = (worker_ms / copy_ms as f64).ceil() as usize;
    NonZeroUsize::new(needed)
        .unwrap_or(NonZeroUsize::MIN)
        .min(pool_workers)
}

impl<'r, 'a> Copying<'r, 'a> {
    fn new(
        run: &'r mut Run<'a>,
        open: &'r mut Open,
        planned: &'r plan::Planned,
        transcodes: Option<Arc<Transcodes>>,
        authority: Authority,
        cluster: u64,
    ) -> Result<Self, Ended> {
        let todo = planned
            .plan
            .actions
            .iter()
            .enumerate()
            .filter(|(_, action)| {
                matches!(action.kind, Kind::Add | Kind::Replace | Kind::Remove)
                    && !(run.params.skip_retags
                        && action.kind == Kind::Replace
                        && matches!(action.reason, Reason::Tags | Reason::Cover))
            })
            .map(|(ordinal, action)| Todo {
                ordinal: ordinal as u64,
                action: action.clone(),
            })
            .collect();
        let roots = run.library(|server, _| plan::roots(server))?;
        let runtime = run.core.runtime().ok_or(Ended::CutOff)?;
        let default_write_bps = plan::description(run.core, &planned.target).write_bps;
        Ok(Self {
            run,
            open,
            authority,
            inputs: &planned.inputs,
            roots,
            transcodes,
            runtime,
            todo,
            rows: &planned.rows,
            results: Vec::new(),
            copied: Copied::default(),
            cover: None,
            warming: None,
            in_a_row: 0,
            full: false,
            managed: planned.plan.room.now.managed_bytes,
            cluster,
            default_write_bps,
            spent: Duration::ZERO,
            timed_bytes: 0,
        })
    }

    /// Carries out every action, a window at a time.
    fn all(&mut self) -> Result<(), Ended> {
        let copied = loop {
            if let Err(ended) = self.run.go_on() {
                break Err(ended);
            }
            if self.todo.is_empty() {
                break Ok(());
            }
            let window = match self.window() {
                Ok(window) => window,
                Err(ended) => break Err(ended),
            };
            if let Err(ended) = self.issue(&window) {
                break Err(ended);
            }
            if let Err(ended) = self.carry_out(window) {
                break Err(ended);
            }
        };
        self.stop_warming();
        if matches!(copied, Err(Ended::Crashed)) {
            return copied;
        }
        // What became of the last window, whichever way this ended.
        let recorded = self.record(Vec::new());
        self.run.save(&self.copied, true);
        copied.and(recorded)
    }

    fn ended(self) -> Copied {
        let mut copied = self.copied;
        let ms = u64::try_from(self.spent.as_millis()).unwrap_or(u64::MAX);
        if self.timed_bytes >= MEASURED_BYTES && ms > 0 {
            copied.write_bps = Some(self.timed_bytes.saturating_mul(1000) / ms);
        }
        copied
    }

    /// The next few actions whose transfers are prepared. What cannot be
    /// asked for is left out, and said.
    fn window(&mut self) -> Result<Vec<Asked>, Ended> {
        if matches!(self.todo.front(), Some(one) if one.action.kind == Kind::Remove) {
            return self.removes();
        }
        self.warm();
        let mut picked: Vec<(Todo, TransferItem)> = Vec::new();
        while picked.len() < SYNC_WINDOW {
            let Some(next) = self.todo.pop_front() else {
                break;
            };
            match self.item(&next.action) {
                Ok(item) => picked.push((next, item)),
                Err((code, said)) => self.left_out(&next, "failed", code, said),
            }
        }
        if picked.is_empty() {
            return Ok(Vec::new());
        }
        self.working(
            picked.iter().map(|(todo, _)| todo.ordinal),
            SyncDeviceActionState::Preparing,
        );
        let Some(transcodes) = self.transcodes.clone() else {
            return Err(Ended::CutOff);
        };
        let items: Vec<TransferItem> = picked.iter().map(|(_, item)| item.clone()).collect();
        let run = &self.run;
        let prepared = self.runtime.block_on(async {
            let mut prepare = std::pin::pin!(transcodes.pool.prepare_window(items));
            loop {
                tokio::select! {
                    prepared = &mut prepare => return Ok(prepared),
                    () = tokio::time::sleep(Duration::from_millis(50)) => run.go_on()?,
                }
            }
        });
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(ended) => {
                for (todo, _) in picked.into_iter().rev() {
                    self.todo.push_front(todo);
                }
                return Err(ended);
            }
        };
        let mut window = Vec::new();
        let mut made = prepared.into_iter();
        let mut rest = Vec::new();
        for (todo, _) in picked {
            match made.next() {
                Some(Ok(transfer)) => window.push(Asked {
                    todo,
                    transfer: Some(transfer),
                }),
                Some(Err(failed)) => {
                    self.left_out(&todo, "failed", "prepare_failed", Some(failed.to_string()));
                }
                None => rest.push(todo),
            }
        }
        for todo in rest.into_iter().rev() {
            self.todo.push_front(todo);
        }
        Ok(window)
    }

    /// The next removes, each of a file whose master is there now, or that a
    /// person chose to let go.
    fn removes(&mut self) -> Result<Vec<Asked>, Ended> {
        let mut window = Vec::new();
        while window.len() < REMOVES
            && matches!(self.todo.front(), Some(one) if one.action.kind == Kind::Remove)
        {
            let Some(next) = self.todo.pop_front() else {
                break;
            };
            match self.keeps(&next.action)? {
                Some((state, code)) => self.left_out(&next, state, code, None),
                None => window.push(Asked {
                    todo: next,
                    transfer: None,
                }),
            }
        }
        Ok(window)
    }

    /// What keeps a file from being removed now, if anything does: the state
    /// and the reason its action ends with.
    fn keeps(&self, action: &Action) -> Result<Option<(&'static str, &'static str)>, Ended> {
        let Some(appearance) = action.appearance_id else {
            return Ok(Some(("failed", "no_track")));
        };
        let (server_id, roots) = (self.run.core.server_id(), &self.roots);
        let master = self
            .run
            .library(|_, library| library.sync_master(appearance, server_id, roots))?;
        let chosen = matches!(action.reason, Reason::MasterGone | Reason::ChangedOnDevice);
        Ok(match master {
            Master::Here => None,
            Master::Gone if chosen => None,
            Master::Gone => Some(("conflict", "master_gone")),
            Master::Unreachable => Some(("skipped", "master_unavailable")),
        })
    }

    /// What an action's file is made from.
    fn item(&mut self, action: &Action) -> Result<TransferItem, (&'static str, Option<String>)> {
        let appearance = action.appearance.ok_or(("no_track", None))?;
        let (master, sent, tags, art) = self
            .inputs
            .recipe(appearance)
            .ok_or(("master_unavailable", None))?;
        let file = action.file.as_ref().ok_or(("no_track", None))?;
        let cover = match (art, self.inputs.settings.cover_px) {
            (Some(art), Some(px)) => Some(
                self.cover_of(art)
                    .map(|bytes| Cover::new(bytes, px))
                    // Its key is of the picture, so it is not sent without.
                    .ok_or(("cover_unavailable", None))?,
            ),
            _ => None,
        };
        let audio = match sent {
            Sent::AsIs(codec) => TransferAudio::PassThrough(codec),
            Sent::Encoded(profile) => {
                let (backend, id) = self
                    .transcodes
                    .as_ref()
                    .and_then(|transcodes| transcodes.encoder(profile.target))
                    .ok_or(("no_encoder", None))?;
                TransferAudio::Encode(Encoding {
                    backend,
                    id: id.clone(),
                    profile,
                })
            }
        };
        Ok(TransferItem {
            master,
            audio,
            packaging: Arc::new(ritornel_engine::transcode::Packaging {
                tags,
                cover,
                id3v1: self.inputs.settings.id3v1
                    && file.codec == ritornel_engine::transcode::Codec::Mp3,
            }),
        })
    }

    fn cover_of(&mut self, art: Id) -> Option<Arc<[u8]>> {
        if let Some((held, bytes)) = &self.cover
            && *held == art
        {
            return bytes.clone();
        }
        let read = self.run.library(|server, library| {
            let roots = server.roots()?;
            library.original_cover(art, &roots)
        });
        let bytes: Option<Arc<[u8]>> = read.ok().flatten().map(Into::into);
        self.cover = Some((art, bytes.clone()));
        bytes
    }

    /// Warms uncached encodes at the rate this device can use them.
    fn warm(&mut self) {
        let Some(transcodes) = self.transcodes.clone() else {
            return;
        };
        let uncached = |todo: &&Todo| {
            todo.action
                .file
                .as_ref()
                .is_some_and(|file| file.encode_ms > 0)
        };
        let mut start = 0;
        if let Some(warming) = &self.warming {
            // The queue stays in plan order as copy windows consume it.
            start = self
                .todo
                .partition_point(|todo| todo.ordinal <= warming.through);
            if !warming.needs_refill(
                self.todo.front().map_or(0, |todo| todo.ordinal),
                self.todo.range(..start).filter(uncached),
            ) {
                return;
            }
        }
        let upcoming = self
            .todo
            .iter()
            .filter(|todo| matches!(todo.action.kind, Kind::Add | Kind::Replace))
            .filter_map(|todo| todo.action.file.as_ref())
            .map(|file| (file.size.bytes, file.encode_ms));
        let write_bps = current_write_bps(
            self.default_write_bps,
            self.inputs.settings.write_bps,
            self.timed_bytes,
            self.rate(),
        );
        let limit = warm_workers(transcodes.config.workers, write_bps, upcoming);
        let ahead: Vec<_> = self
            .todo
            .range(start..)
            .filter(uncached)
            .take(limit.get().saturating_mul(2).max(SYNC_WINDOW))
            .collect();
        let Some(through) = ahead.last().map(|todo| todo.ordinal) else {
            return;
        };
        let items = ahead
            .into_iter()
            .filter_map(|todo| {
                let (master, sent, ..) = self.inputs.recipe(todo.action.appearance?)?;
                let Sent::Encoded(profile) = sent else {
                    return None;
                };
                let (backend, id) = transcodes.encoder(profile.target)?;
                Some(EncodeItem {
                    master,
                    encoding: Encoding {
                        backend,
                        id: id.clone(),
                        profile,
                    },
                })
            })
            .collect();
        self.stop_warming();
        let cancel = self.run.cancel.clone();
        let task = self.runtime.spawn(async move {
            // What fails is said when it is asked for.
            let _ = transcodes
                .pool
                .encode_batch_limited(items, limit, &cancel, |_, _| {})
                .await;
        });
        self.warming = Some(Warming { task, through });
    }

    /// Ends what is being made ahead, and waits until it holds nothing.
    fn stop_warming(&mut self) {
        if let Some(mut warming) = self.warming.take() {
            warming.task.abort();
            let _ = self.runtime.block_on(&mut warming.task);
        }
    }

    /// Says what is being done with the actions of a window.
    fn working(&self, ordinals: impl Iterator<Item = u64>, state: SyncDeviceActionState) {
        let working = ordinals
            .filter_map(|ordinal| {
                let row = self.rows.get(usize::try_from(ordinal).ok()?)?;
                let mut shown = track_row(row, false);
                shown.action_id = ritornel_engine::sync::run_row_id(self.run.run, row.id);
                shown.state = state;
                Some(shown)
            })
            .collect();
        if let Some(live) = &mut self.run.device.state().run {
            live.working = working;
            live.in_hand = 0;
        }
        self.run.core.synced().changed(
            self.run.device,
            &[SyncDeviceChange::State, SyncDeviceChange::Actions],
        );
    }

    fn left_out(
        &mut self,
        todo: &Todo,
        state: &'static str,
        code: &'static str,
        said: Option<String>,
    ) {
        if let Some(said) = &said {
            warn!(run = %self.run.run, code, error = %said, "an action was not done");
        }
        self.results.push(WindowResult {
            ordinal: todo.ordinal,
            settled: None,
            failed: Some((state, code, said)),
        });
        self.copied.in_part = true;
        self.copied.failed += u64::from(state != "skipped");
    }

    /// Writes down what became of the window before, and that this one is
    /// asked for.
    fn issue(&mut self, window: &[Asked]) -> Result<(), Ended> {
        let issue = window
            .iter()
            .map(|asked| Issue {
                ordinal: asked.todo.ordinal,
                expect_new: asked.transfer.as_ref().map(PreparedTransfer::expected),
            })
            .collect();
        self.record(issue)
    }

    fn record(&mut self, issue: Vec<Issue>) -> Result<(), Ended> {
        let results = std::mem::take(&mut self.results);
        self.run
            .library(|_, library| library.sync_window(self.run.run, results, issue))
    }

    /// Asks the device for each action of a window.
    fn carry_out(&mut self, window: Vec<Asked>) -> Result<(), Ended> {
        self.working(
            window.iter().map(|asked| asked.todo.ordinal),
            SyncDeviceActionState::Waiting,
        );
        let mut window = VecDeque::from(window);
        loop {
            let went = match (self.run.go_on(), window.front()) {
                (Err(ended), _) => Err(ended),
                (Ok(()), None) => return Ok(()),
                (Ok(()), Some(next)) if self.full && next.todo.action.kind == Kind::Add => {
                    if let Some(next) = window.pop_front() {
                        self.not_asked(&next.todo, "skipped", "no_space");
                        self.copied.in_part = true;
                    }
                    continue;
                }
                (Ok(()), Some(_)) => match window.pop_front() {
                    Some(next) => self.one(next),
                    None => return Ok(()),
                },
            };
            if let Err(ended) = went {
                if matches!(ended, Ended::Stopped) {
                    for left in window {
                        self.not_asked(&left.todo, "skipped", "stopped");
                    }
                }
                return Err(ended);
            }
            self.run.save(&self.copied, false);
        }
    }

    /// What was issued and the device was not asked for: it is as it was.
    fn not_asked(&mut self, todo: &Todo, state: &'static str, code: &'static str) {
        self.results.push(WindowResult {
            ordinal: todo.ordinal,
            settled: Some(Settled::NotDone),
            failed: Some((state, code, None)),
        });
    }

    /// Asks the device for one action, and works out what became of it.
    fn one(&mut self, asked: Asked) -> Result<(), Ended> {
        let Asked { todo, transfer } = asked;
        self.run.at(RunPoint::BeforeAction(todo.ordinal))?;
        let Some(path) = todo.action.path.as_deref().and_then(ObjectPath::new) else {
            return Err(Ended::Failed("device", None));
        };
        // A master may have gone since its window was made.
        if transfer.is_none()
            && let Some((state, code)) = self.keeps(&todo.action)?
        {
            self.not_asked(&todo, state, code);
            self.copied.in_part = true;
            self.copied.failed += u64::from(state != "skipped");
            return Ok(());
        }
        let expected = transfer.as_ref().map(PreparedTransfer::expected);
        let began = Instant::now();
        let done = match &transfer {
            None => self.remove(&todo.action, &path),
            Some(transfer) => self.put(&todo, &path, transfer),
        };
        drop(transfer);
        self.run.at(RunPoint::AfterAction(todo.ordinal))?;
        match done {
            Ok(()) => {
                self.in_a_row = 0;
                if let Some(expected) = expected {
                    self.spent += began.elapsed();
                    self.timed_bytes += expected.signature.bytes;
                }
                self.did(&todo, &path, expected, Settled::Done { old_remains: false });
                Ok(())
            }
            Err(failed) => self.failed(&todo, &path, expected, failed),
        }
    }

    fn remove(&mut self, action: &Action, path: &ObjectPath) -> Result<(), DeviceError> {
        let Some(old) = action.expect_old else {
            return Err(DeviceError::NotAuthorised);
        };
        self.open
            .session
            .delete(&self.authority, &ObjectKey::Path(path.clone()), old)
    }

    fn put(
        &mut self,
        todo: &Todo,
        path: &ObjectPath,
        transfer: &PreparedTransfer,
    ) -> Result<(), DeviceError> {
        let action = &todo.action;
        let expected = transfer.expected();
        let storage = self.open.session.storage()?;
        let takes = |bytes| mounted::on_disk(bytes, storage.cluster_bytes);
        let freed = action.expect_old.map_or(0, |old| takes(old.bytes));
        // A folder's cap is the hub's to keep: its volume has room beyond it.
        if let Some(limit) = self.inputs.settings.room.limit_bytes
            && self
                .managed
                .saturating_sub(freed)
                .saturating_add(takes(expected.signature.bytes))
                > limit
            && takes(expected.signature.bytes) > freed
        {
            return Err(DeviceError::NoSpace);
        }
        let mut reader = self
            .runtime
            .block_on(transfer.reader())
            .map_err(|failed| DeviceError::Io(std::io::Error::other(failed.to_string())))?;
        let old = action
            .old
            .as_ref()
            .filter(|_| action.kind == Kind::Replace)
            .and_then(|(_, old)| ObjectPath::new(old).map(ObjectKey::Path))
            .zip(action.expect_old);
        if let Some(live) = &mut self.run.device.state().run {
            live.in_hand = 0;
            for row in &mut live.working {
                let this = ritornel_engine::sync::run_row_id(self.run.run, action.id);
                if row.action_id == this {
                    row.state = SyncDeviceActionState::Copying;
                }
            }
        }
        let telling = Telling {
            core: self.run.core,
            device: self.run.device,
            cancel: &self.run.cancel,
            action: ritornel_engine::sync::run_row_id(self.run.run, action.id),
            expected: expected.signature.bytes,
            before: self.copied.bytes,
            rate: self.rate(),
            told: Mutex::new(Instant::now()),
        };
        self.open
            .session
            .put(
                &self.authority,
                Put {
                    path,
                    expected,
                    replaces: old.as_ref().map(|(key, signature)| Replaces {
                        key,
                        signature: *signature,
                        delete_first: delete_first(
                            &storage,
                            self.authority.reserve_bytes,
                            expected.signature.bytes,
                        ),
                    }),
                    reader: &mut reader,
                },
                &telling,
            )
            .map(drop)
    }

    fn rate(&self) -> Option<u64> {
        let ms = u64::try_from(self.spent.as_millis()).unwrap_or(u64::MAX);
        (ms > 0 && self.timed_bytes > 0).then(|| self.timed_bytes.saturating_mul(1000) / ms)
    }

    /// What became of an action the device was asked for and did.
    fn did(&mut self, todo: &Todo, path: &ObjectPath, expected: Option<Expected>, how: Settled) {
        self.results.push(WindowResult {
            ordinal: todo.ordinal,
            settled: Some(how),
            failed: None,
        });
        let new = expected.map_or(0, |expected| expected.signature.bytes);
        let old = todo.action.expect_old.map_or(0, |old| old.bytes);
        let takes = |bytes| mounted::on_disk(bytes, self.cluster);
        self.managed = self
            .managed
            .saturating_sub(takes(old))
            .saturating_add(takes(new));
        self.copied.done += 1;
        self.copied.bytes += new;
        if expected.is_some() {
            self.copied.written.push(ObjectKey::Path(path.clone()));
        }
        let (done, bytes, rate) = (self.copied.done, self.copied.bytes, self.rate());
        if let Some(live) = &mut self.run.device.state().run {
            live.actions_done = done;
            live.bytes_done = bytes;
            // What was planned may have been a little less than it came to.
            live.bytes_total = live
                .bytes_total
                .saturating_sub(todo.action.size.bytes.min(new))
                .saturating_add(new);
            live.in_hand = 0;
            live.rate = rate;
            let this = ritornel_engine::sync::run_row_id(self.run.run, todo.action.id);
            live.working.retain(|row| row.action_id != this);
        }
        self.run.core.synced().changed(
            self.run.device,
            &[SyncDeviceChange::State, SyncDeviceChange::Actions],
        );
    }

    /// Works out what became of an action the device did not say it did, by
    /// what is on the device now.
    fn failed(
        &mut self,
        todo: &Todo,
        path: &ObjectPath,
        expected: Option<Expected>,
        failed: DeviceError,
    ) -> Result<(), Ended> {
        if matches!(failed, DeviceError::Detached) {
            // It stays issued: the next read of the device settles it.
            return Err(Ended::CutOff);
        }
        let action = &todo.action;
        let looked = self.look(path, expected).and_then(|new| {
            let old = match &action.old {
                Some((_, old)) if old != path.as_str() => match ObjectPath::new(old) {
                    Some(old) => self.look(&old, None)?,
                    None => None,
                },
                _ => new,
            };
            Ok((new, old))
        });
        let Ok((new, old)) = looked else {
            return Err(Ended::CutOff);
        };
        let issued = Issued {
            kind: match action.kind {
                Kind::Remove => IssuedKind::Remove,
                Kind::Replace => IssuedKind::Replace,
                _ => IssuedKind::Add,
            },
            same_path: action
                .old
                .as_ref()
                .is_none_or(|(_, old)| old == path.as_str()),
            expect_old: action.expect_old,
            expect_new: expected,
        };
        let how = settle(&issued, ritornel_engine::sync::Found { new, old });
        if matches!(how, Settled::Done { .. }) {
            self.did(todo, path, expected, how);
            return Ok(());
        }
        let code = match &failed {
            DeviceError::NoSpace => "no_space",
            DeviceError::Conflict(_) if action.kind == Kind::Add => "path_taken",
            DeviceError::Conflict(_) => "changed_on_device",
            DeviceError::DigestMismatch => "digest_mismatch",
            DeviceError::Cancelled => "stopped",
            DeviceError::NotAuthorised => "not_authorised",
            _ => "write_failed",
        };
        let state = match (&failed, how) {
            (DeviceError::Cancelled, Settled::NotDone) => "skipped",
            (_, Settled::Conflict(_)) => "conflict",
            _ => "failed",
        };
        let said = matches!(
            failed,
            DeviceError::Io(_) | DeviceError::DigestMismatch | DeviceError::Unsupported
        )
        .then(|| failed.to_string());
        self.results.push(WindowResult {
            ordinal: todo.ordinal,
            settled: Some(how),
            failed: Some((state, code, said.clone())),
        });
        if matches!(failed, DeviceError::Cancelled) {
            return match self.run.go_on() {
                Err(ended) => Err(ended),
                Ok(()) => Err(Ended::Stopped),
            };
        }
        self.copied.in_part = true;
        self.copied.failed += 1;
        warn!(run = %self.run.run, code, error = %failed, "an action was not done");
        match failed {
            DeviceError::NotAuthorised => {
                return Err(Ended::Failed("not_authorised", None));
            }
            // What is left is left whole, so that the last of what is wanted
            // is what goes without: what is of this window too.
            DeviceError::NoSpace if action.kind == Kind::Add => {
                self.full = true;
                let left: Vec<Todo> = self
                    .todo
                    .iter()
                    .filter(|todo| todo.action.kind == Kind::Add)
                    .cloned()
                    .collect();
                self.todo.retain(|todo| todo.action.kind != Kind::Add);
                for one in left {
                    self.left_out(&one, "skipped", "no_space", None);
                }
            }
            DeviceError::NoSpace | DeviceError::Conflict(_) => {}
            _ => {
                self.in_a_row += 1;
                if self.in_a_row >= FAILED_IN_A_ROW {
                    return Err(Ended::Failed("write_failed", said));
                }
            }
        }
        Ok(())
    }

    /// What is at a path, as far as it tells what was `meant` to be there.
    fn look(
        &mut self,
        path: &ObjectPath,
        meant: Option<Expected>,
    ) -> Result<Option<Expected>, DeviceError> {
        read::whole_if(
            self.open.session.as_mut(),
            &ObjectKey::Path(path.clone()),
            meant,
        )
    }
}

/// Says how far a put is, and gives it up when the run is asked to stop.
struct Telling<'a> {
    core: &'a Arc<Core>,
    device: &'a Device,
    cancel: &'a JobCancel,
    action: Id,
    expected: u64,
    before: u64,
    rate: Option<u64>,
    told: Mutex<Instant>,
}

impl DeviceProgress for Telling<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.stopped().is_some() || self.core.synced().stopping.load(Ordering::SeqCst)
    }

    fn written(&self, bytes: u64) {
        {
            let mut told = super::lock(&self.told);
            if bytes < self.expected && told.elapsed() < Duration::from_millis(100) {
                return;
            }
            *told = Instant::now();
        }
        if let Some(live) = &mut self.device.state().run {
            live.bytes_done = self.before;
            live.in_hand = bytes;
            live.rate = self.rate;
            for row in &mut live.working {
                if row.action_id == self.action {
                    row.bytes_done = bytes;
                    if bytes >= self.expected {
                        row.state = SyncDeviceActionState::Verifying;
                    }
                }
            }
        }
        self.core
            .synced()
            .changed(self.device, &[SyncDeviceChange::State]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Four minutes at MP3 V0's nominal 245 kbps.
    const MP3: (u64, u64) = (7_350_000, 240_000);
    const POOL: NonZeroUsize = NonZeroUsize::new(16).unwrap();

    #[test]
    fn warm_workers_follow_device_write_speed() {
        for (bps, workers) in [
            (1_000_000, 1),
            (5_000_000, 4),
            (80_000_000, 16),
            (200_000_000, 16),
        ] {
            assert_eq!(
                warm_workers(POOL, bps, std::iter::repeat(MP3)).get(),
                workers
            );
        }
        let larger_pool = NonZeroUsize::new(32).unwrap();
        assert_eq!(
            warm_workers(larger_pool, 200_000_000, std::iter::repeat(MP3)),
            larger_pool
        );
    }

    #[test]
    fn cached_tracks_still_take_time_to_write() {
        let mixed = [MP3, (MP3.0, 0)].into_iter().cycle();
        assert_eq!(warm_workers(POOL, 5_000_000, mixed).get(), 2);
    }

    #[test]
    fn larger_files_give_each_worker_more_time_to_encode() {
        let flac_cd = (30_625_000, MP3.1);
        assert_eq!(
            warm_workers(POOL, 5_000_000, std::iter::repeat(flac_cd)).get(),
            1
        );
    }

    #[test]
    fn warm_workers_stay_in_range_at_the_extremes() {
        for (bps, files, workers) in [
            (0, vec![MP3], 1),
            (u64::MAX, vec![], 1),
            (u64::MAX, vec![(0, 0)], 1),
            (1, vec![(u64::MAX, u64::MAX); 32], 1),
            (u64::MAX, vec![(0, u64::MAX)], 16),
        ] {
            assert_eq!(warm_workers(POOL, bps, files.into_iter()).get(), workers);
        }
    }

    #[test]
    fn write_speed_uses_the_device_then_its_history_then_this_run() {
        let default = 5_000_000;
        let saved = Some(3_000_000);
        let live = Some(2_000_000);
        assert_eq!(current_write_bps(default, None, 0, None), default);
        assert_eq!(
            current_write_bps(default, saved, MEASURED_BYTES - 1, live),
            3_000_000
        );
        assert_eq!(
            current_write_bps(default, saved, MEASURED_BYTES, live),
            2_000_000
        );
        for rate in [None, Some(0)] {
            assert_eq!(
                current_write_bps(default, saved, MEASURED_BYTES, rate),
                3_000_000
            );
        }
        assert_eq!(current_write_bps(0, None, 0, None), 1);
    }

    #[tokio::test]
    async fn a_finished_batch_lasts_until_less_than_one_window_remains() {
        let (finish, wait) = tokio::sync::oneshot::channel::<()>();
        let mut warming = Warming {
            task: tokio::spawn(async move { wait.await.unwrap() }),
            through: 10,
        };
        assert!(!warming.needs_refill(8, std::iter::empty::<u64>()));
        finish.send(()).unwrap();
        (&mut warming.task).await.unwrap();
        assert!(!warming.needs_refill(4, 0..SYNC_WINDOW));
        assert!(warming.needs_refill(8, 0..SYNC_WINDOW - 1));
    }
}
