//! A run: Open, Read, Plan, Begin again, Copy, Finish. See "Sync runs" in
//! docs/internals/server.md.
//!
//! What a device is asked for is written down first, a window at a time, with
//! what it may destroy and what it must leave, in the transaction that
//! records what became of the window before. A run that ends between the two
//! leaves one window in doubt, which the next read of the device settles by
//! what is on it.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ritornel_contract::ErrorReason;
use ritornel_contract::methods::{DevicesSync, Method};
use ritornel_contract::{
    DeviceActivity, DeviceChange, DeviceKind, DeviceOutcome, DeviceSetup, DeviceWhenFull, Id,
    SyncActionErrorCode, SyncActionKind as Kind, SyncActionReason as Reason, SyncActionState,
    SyncRunError, SyncRunErrorCode, SyncStepName,
};
use ritornel_engine::sync::{
    Action, Destination, FrozenAction, FrozenRun, Issue, Issued, IssuedKind, Master, OpenRun,
    Settled, SyncInputs, WindowResult, check_adopt, delete_first, settle,
};
use ritornel_engine::{
    Command, Error, Fingerprint, Job, JobCancel, JobState, JobStop, NewJob, Progress, step_command,
};
use ritornel_sync::device::{
    Authority, CarryUsage, DeviceError, Digest, Expected, Marker, MetadataMode, Object, ObjectKey,
    ObjectKeyKind, PlaySource, Progress as DeviceProgress, Put, Replaces, RootMarker, Sidecars,
    Signature, Token, TrackMetadata, mounted,
};
use ritornel_transcode::{
    Cover, EncodeItem, Encoding, PreparedTransfer, SYNC_WINDOW, Sent, TransferAudio, TransferItem,
    encode_cover_jpeg,
};
use serde::{Deserialize, Serialize};
use tracing::{error, info, warn};

#[cfg(any(test, feature = "test-hooks"))]
use super::RunPoint;
use super::read::{self, ReadNow};
use super::{Device, Live, Logs, Open, log_failed, plan};
use crate::dispatch::{Core, Transcodes, track_row};
use crate::jobs::SAVE_EVERY;

fn expected_of(transfer: &PreparedTransfer) -> Expected {
    Expected {
        signature: Signature {
            bytes: transfer.bytes(),
            sampled: Digest(*transfer.sampled().as_bytes()),
        },
        digest: Digest(*transfer.digest().as_bytes()),
    }
}

mod warming;
use warming::{WarmWork, Warming};

/// The kind of a run's job.
pub(crate) const JOB: &str = DevicesSync::NAME;

/// The most removes in one window: they need no transfer.
const REMOVES: usize = 32;

/// Stop the run at this many consecutive systemic prepare or device write failures.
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
    pub(crate) begin_again: bool,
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
    /// Refused at preflight before freezing or writing anything.
    NotStarted(SyncRunErrorCode, Option<String>),
    /// It could not be done, for this reason, with what the system said.
    Failed(SyncRunErrorCode, Option<String>),
    /// A test ended it as a crash would.
    #[cfg(any(test, feature = "test-hooks"))]
    Crashed,
}

impl From<Error> for Ended {
    fn from(error: Error) -> Self {
        Self::Failed(SyncRunErrorCode::Engine, Some(error.to_string()))
    }
}

impl From<read::ReadFailed> for Ended {
    fn from(failed: read::ReadFailed) -> Self {
        match failed {
            read::ReadFailed::Device(DeviceError::Detached) | read::ReadFailed::Closed => {
                Self::CutOff
            }
            read::ReadFailed::Stopped => Self::Stopped,
            read::ReadFailed::Device(error) => {
                Self::Failed(SyncRunErrorCode::ReadFailed, Some(error.to_string()))
            }
            read::ReadFailed::Engine(error) => error.into(),
        }
    }
}

impl From<DeviceError> for Ended {
    fn from(error: DeviceError) -> Self {
        match error {
            DeviceError::Detached => Self::CutOff,
            DeviceError::Cancelled => Self::Stopped,
            error => Self::Failed(SyncRunErrorCode::Device, Some(error.to_string())),
        }
    }
}

fn run_error_text(error: &SyncRunError) -> String {
    let code = error.code.to_string();
    match error.detail.as_deref() {
        Some(detail) if !detail.is_empty() => format!("{code}: {detail}"),
        _ => code,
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
    let (job, run) = {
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
            // Sent twice at once: it is the other's, which has ended or the
            // claim would be its own.
            Ok((job, false)) => {
                drop(_starting);
                core.device_done_stores(stores, device);
                let run = run_of(job.public_id);
                return Ok((job, run));
            }
            Err(failed) => {
                drop(_starting);
                core.device_done_stores(stores, device);
                return Err(failed);
            }
        };
        let run = run_of(job.public_id);
        #[cfg(any(test, feature = "test-hooks"))]
        core.synced().at(RunPoint::Queued);
        device.state().run = Some(Live::new(run, job.public_id, params.begin_again));
        (job, run)
    };
    core.synced()
        .changed(device, &[DeviceChange::State, DeviceChange::Actions]);
    core.publish_stored_job(stores, &job);
    core.jobs().wake();
    // Cancelled as soon as it was there, before it was this device's.
    if let Ok(Some(now)) = stores.server().job(job.public_id)
        && now.state == JobState::Canceled
    {
        cancelled_unclaimed(core, stores, &now);
    }
    Ok((job, run))
}

/// Starts a run of a device that nothing keeps from starting by itself.
pub(super) fn start_unattended(core: &Arc<Core>, device: &Arc<Device>, planned: &plan::Planned) {
    if core.synced().stopping() || !core.synced().claim(device, DeviceActivity::Syncing) {
        return;
    }
    let Some(boot) = core.synced().boot() else {
        return core.device_idle(device);
    };
    let params = RunParams {
        device_id: device.id,
        plan_revision: planned.revision,
        begin_again: false,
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
    #[cfg(any(test, feature = "test-hooks"))]
    core.synced().at(RunPoint::Claimed);
    if let Some(device) = &device {
        // Whatever becomes of it here, it is the device's by then.
        drop(super::lock(&device.starting));
    }
    let spawn = || {
        #[cfg(any(test, feature = "test-hooks"))]
        if !core.synced().at(RunPoint::Spawning) {
            return Err(std::io::Error::other("a test refuses the thread"));
        }
        let (core_, device) = (Arc::clone(core), device.clone());
        let shutdown = Arc::clone(shutdown);
        core.synced().spawn("ritornel-device-sync", move || {
            crate::jobs::caught(&core_, job, |job| carry(&core_, job, &shutdown));
            if let Some(device) = device {
                let_go(&core_, &device, job_id);
            }
        })
    };
    if let Err(failed) = spawn() {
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
    let (was_frozen, last_step) = match state.run.as_ref() {
        #[cfg(any(test, feature = "test-hooks"))]
        Some(live) if live.crashed => return,
        Some(live) if live.job == job => (live.frozen, live.step.clone()),
        _ => return,
    };
    state.run = None;
    state.read = None;
    drop(state);
    let _ = core.with_library(|_, library| {
        library.close_sync_run(
            run_of(job),
            DeviceOutcome::CutOff,
            Some(SyncRunError {
                code: SyncRunErrorCode::CutOff,
                detail: None,
            }),
            last_step,
            None,
        )
    });
    if was_frozen {
        core.synced().changed(
            device,
            &[
                DeviceChange::Plan,
                DeviceChange::Actions,
                DeviceChange::Music,
            ],
        );
    }
    core.device_idle(device);
    core.look_at_devices();
}

/// A job of a run that was cancelled before it was claimed: its device is
/// let go after replanning any change recorded while it was queued.
pub(crate) fn cancelled_unclaimed(core: &Core, stores: &crate::dispatch::Stores, job: &Job) {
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
        core.device_done_stores(stores, &device);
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
    core.synced().changed(&device, &[DeviceChange::State]);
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
        Some((DeviceOutcome::Complete | DeviceOutcome::FailedInPart, _)) => {
            (JobState::Succeeded, None)
        }
        Some((DeviceOutcome::Stopped, _)) => (JobState::Canceled, None),
        Some((_, why)) => (JobState::Failed, why),
    };
    // What is on the device now is read before the device is let go, so that
    // what the next sync would do is said as soon as this one has ended.
    let (here, was_frozen) = {
        let mut state = device.state();
        let frozen = state.run.as_ref().is_some_and(|live| live.frozen);
        state.run = None;
        (state.here.is_some(), frozen)
    };
    if here && !core.synced().stopping() {
        device.turn(Some(DeviceActivity::Reading));
        let mut changed = vec![DeviceChange::State];
        if was_frozen {
            changed.push(DeviceChange::Plan);
        }
        changed.extend([DeviceChange::Actions, DeviceChange::Music]);
        core.synced().changed(&device, &changed);
        #[cfg(any(test, feature = "test-hooks"))]
        core.synced().at(RunPoint::AfterRun);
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
    core.device_done(&device, None);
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
    last_step: Option<SyncStepName>,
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
            last_step: None,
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

    #[cfg(any(test, feature = "test-hooks"))]
    fn at(&self, point: RunPoint) -> Result<(), Ended> {
        if self.core.synced().at(point) {
            Ok(())
        } else {
            Err(Ended::Crashed)
        }
    }

    fn step(&mut self, step: SyncStepName) {
        self.last_step = Some(step.clone());
        if let Some(live) = &mut self.device.state().run {
            live.step = Some(step);
        }
        self.core
            .synced()
            .changed(self.device, &[DeviceChange::State]);
    }

    /// Opens the run, carries it out and closes it. `None` where a test ended
    /// it as a crash would.
    fn carry_out(mut self) -> Option<(DeviceOutcome, Option<String>)> {
        // Guard opening the run under `writing_both` so an online backup that
        // snapshotted `server.db` before this sync job was queued cannot
        // capture a `sync_run` row referencing a missing `jobId`.
        let opened = self
            .core
            .writing_both(|_, library| {
                library.open_sync_run(OpenRun {
                    run: self.run,
                    command: step_command(self.job.public_id, 0),
                    job: self.job.public_id,
                    target: self.device.id,
                    host: self.core.server_id(),
                    plan_revision: self.params.plan_revision,
                    begin_again: self.params.begin_again,
                    accept_cut: self.params.accept_cut,
                    skip_retags: self.params.skip_retags,
                })
            })
            .ok_or(Ended::CutOff)
            .and_then(|res| res.map_err(Ended::from));
        if let Err(failed) = opened {
            let why = match failed {
                Ended::Failed(_, Some(why)) => why,
                _ => "the server is stopping".to_owned(),
            };
            return Some((DeviceOutcome::Failed, Some(why)));
        }
        info!(device = %self.device.id, run = %self.run, "a sync begins");
        let done = self.carry_steps();
        let (outcome, run_error) = match done {
            Ok(outcome) => (outcome, None),
            Err(Ended::Stopped) => (DeviceOutcome::Stopped, None),
            Err(Ended::CutOff) => (
                DeviceOutcome::CutOff,
                Some(SyncRunError {
                    code: SyncRunErrorCode::CutOff,
                    detail: None,
                }),
            ),
            Err(Ended::NotStarted(code, detail)) => (
                DeviceOutcome::NotStarted,
                Some(SyncRunError { code, detail }),
            ),
            Err(Ended::Failed(code, detail)) => {
                (DeviceOutcome::Failed, Some(SyncRunError { code, detail }))
            }
            #[cfg(any(test, feature = "test-hooks"))]
            Err(Ended::Crashed) => {
                if let Some(live) = &mut self.device.state().run {
                    live.crashed = true;
                }
                return None;
            }
        };
        if matches!(outcome, DeviceOutcome::CutOff) {
            self.device.state().read = None;
        }
        let why = run_error.as_ref().map(run_error_text);
        match outcome {
            // Recorded with the last of what it did.
            DeviceOutcome::Complete | DeviceOutcome::FailedInPart => {}
            _ => {
                let closed = self.library(|_, library| {
                    library.close_sync_run(
                        self.run,
                        outcome,
                        run_error.clone(),
                        self.last_step.clone(),
                        self.write_bps,
                    )
                });
                if let Err(Ended::Failed(_, Some(failed))) = closed {
                    error!(run = %self.run, error = %failed, "a run could not be closed");
                }
            }
        }
        info!(device = %self.device.id, run = %self.run, ?outcome, why, "a sync has ended");
        Some((outcome, why))
    }

    fn carry_steps(&mut self) -> Result<DeviceOutcome, Ended> {
        self.go_on()?;
        self.step(SyncStepName::Read);
        let (read, mut open) = self.read()?;
        let open = &mut open;
        self.go_on()?;
        self.step(SyncStepName::Plan);
        let planned = self.planned()?;
        self.set_up(&planned)?;
        self.freeze(&read, &planned)?;
        let (root, epoch) = match planned.inputs.epoch {
            Some((epoch, root)) if !self.params.begin_again => (root, epoch),
            _ => {
                self.step(SyncStepName::BeginAgain);
                self.begin_again(open, &read, &planned)?
            }
        };
        self.step(SyncStepName::Copy);
        let authority = Authority {
            inventory: read.inventory,
            root,
            epoch,
            reserve_bytes: planned.inputs.settings.room.reserve(&read.storage),
        };
        open.session.clear_partial(&authority)?;
        // Before a file is recorded where one of these was.
        if !planned.plan.close.is_empty() {
            self.library(|_, library| {
                library.sync_close(self.device.id, planned.plan.close.clone())
            })?;
            self.core
                .synced()
                .changed(self.device, &[DeviceChange::Music]);
        }
        let transcodes = self.core.transcodes();
        let mut copying = Copying::new(self, open, &planned, &read, transcodes, authority)?;
        let copied = copying.all();
        let done = copying.ended();
        self.write_bps = done.write_bps;
        copied?;
        self.step(SyncStepName::Finish);
        self.finish(open, &authority, &done)
    }

    /// What is on the device now: every write stands on what its own session
    /// read.
    fn read(&self) -> Result<(Arc<ReadNow>, Open), Ended> {
        let read = read::read(self.core, self.device, Some(self.run), &|| {
            self.go_on().is_err()
        });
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
                .changed(self.device, &[DeviceChange::Plays]);
        }
    }

    /// Sets up a device that is new, now that its plan stands, and records its
    /// unmanaged files before anything on it changes. Pre-existing play logs
    /// are baselined when `begin_again` starts the first epoch immediately
    /// afterward.
    fn set_up(&self, planned: &plan::Planned) -> Result<(), Ended> {
        if planned.target.setup == DeviceSetup::Ready {
            return Ok(());
        }
        self.library(|_, library| {
            library.sync_set_up(self.run)?;
            library.record_sync_unmanaged(self.device.id, &planned.plan.unmanaged)?;
            Ok(())
        })?;
        self.core
            .synced()
            .changed(self.device, &[DeviceChange::Settings]);
        Ok(())
    }

    /// The plan, if it is the one that was asked for and may be carried out.
    /// Atomically deletes `sync_plan` as the final preflight gate before
    /// `set_up` and `freeze`.
    fn planned(&self) -> Result<plan::Planned, Ended> {
        let computed = self
            .core
            .with_library(|server, library| plan::for_run(self.core, server, library, self.device))
            .ok_or(Ended::CutOff)?
            .map_err(|failed| match failed {
                plan::NoPlan::NotYet(ErrorReason::ReplayGainUnread) => {
                    Ended::NotStarted(SyncRunErrorCode::ReplayGainUnread, None)
                }
                plan::NoPlan::NotYet(ErrorReason::NeverRead) => {
                    Ended::NotStarted(SyncRunErrorCode::NeverRead, None)
                }
                plan::NoPlan::NotYet(ErrorReason::Forgotten) => {
                    Ended::NotStarted(SyncRunErrorCode::Forgotten, None)
                }
                plan::NoPlan::NotYet(other) => {
                    Ended::NotStarted(SyncRunErrorCode::PlanStale, Some(other.to_string()))
                }
                plan::NoPlan::Wrong(why) => Ended::NotStarted(SyncRunErrorCode::BadRule, Some(why)),
                plan::NoPlan::Engine(error) => error.into(),
            })?;
        let set_up = computed.target.setup == DeviceSetup::Ready;
        let Some(state) = computed.state else {
            return Err(Ended::CutOff);
        };
        // Check an oversized play log before consuming the plan so a log that
        // grew since preview reports `log_too_long` instead of `plan_stale`
        // (including on adoption when `readPlays` is off, since adoption must
        // baseline the raw log bytes).
        let needs_logs = computed.target.settings.read_plays || !set_up || state.needs_adopting();
        let logs = self.device.state().read.as_ref().map(|read| read.logs_read);
        if needs_logs {
            match logs {
                Some(Logs::Read) | None => {}
                Some(Logs::TooLong) => {
                    return Err(Ended::NotStarted(SyncRunErrorCode::LogTooLong, None));
                }
                // Its plays were wanted only once it had been read.
                Some(Logs::NotAsked) => {
                    return Err(Ended::NotStarted(SyncRunErrorCode::PlanStale, None));
                }
            }
        }
        check_adopt(self.params.begin_again, set_up, state).map_err(|bad| {
            Ended::NotStarted(SyncRunErrorCode::BeginAgain, Some(bad.to_string()))
        })?;
        if !computed.plan.fits
            && computed.inputs.settings.room.when_full == DeviceWhenFull::Ask
            && !self.params.accept_cut
        {
            return Err(Ended::NotStarted(SyncRunErrorCode::DoesNotFit, None));
        }
        // Final preflight gate: atomically delete the stored preview at
        // `plan_revision` if its inputs hash still matches. Any concurrent
        // `devices.resolve` or input change fails cleanly with `plan_stale`.
        let consumed = self
            .core
            .with_stores(|stores| {
                stores.server().consume_sync_plan(
                    self.device.id,
                    self.params.plan_revision,
                    Some(computed.fingerprint),
                    Some(computed.cache),
                )
            })
            .ok_or(Ended::CutOff)??;
        if !consumed {
            return Err(Ended::NotStarted(SyncRunErrorCode::PlanStale, None));
        }
        Ok(plan::Planned {
            plan: computed.plan,
            inputs: computed.inputs,
            rows: computed.rows,
            revision: self.params.plan_revision,
            state: computed.state,
            unread: computed.unread,
            target: computed.target,
        })
    }

    fn freeze(&self, read: &ReadNow, planned: &plan::Planned) -> Result<(), Ended> {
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
                    .filter(|_| matches!(action.kind, Kind::Add | Kind::Replace | Kind::Retag))
                    .map(|file| (file.item, file.revision)),
                object: action.old.as_ref().map(|(object, _)| *object),
                key: action.file.as_ref().map(|file| file.key),
                expect_old: action.expect_old,
                left_out: match action.kind {
                    Kind::Conflict => Some(SyncActionErrorCode::Undecided),
                    Kind::Blocked => Some(SyncActionErrorCode::Blocked),
                    _ if retag(action) => Some(SyncActionErrorCode::SkipRetags),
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
                    actions,
                },
            )
        })?;
        {
            let mut state = self.device.state();
            if let Some(live) = &mut state.run {
                live.frozen = true;
                live.actions_total = total;
                live.bytes_total = bytes;
            }
        }
        self.core.synced().changed(
            self.device,
            &[
                DeviceChange::State,
                DeviceChange::Plan,
                DeviceChange::Actions,
                DeviceChange::Music,
            ],
        );
        Ok(())
    }

    /// Begins a new epoch of the device's storage: baselines any pre-existing
    /// raw play log bytes with zero observations regardless of `read_plays`,
    /// records the new epoch, and writes the marker that names it.
    fn begin_again(
        &self,
        open: &mut Open,
        read: &ReadNow,
        planned: &plan::Planned,
    ) -> Result<(Token, u64), Ended> {
        if !read.logs.is_empty() {
            self.library(|_, library| {
                read::baseline(self.core, library, self.device.id, &read.probe, &read.logs)
            })?;
        }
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
            DeviceKind::Folder => Some(self.device.state().here.clone().ok_or(Ended::CutOff)?),
            DeviceKind::Portable => None,
        };
        let held = planned
            .target
            .identities
            .first()
            .and_then(|identity| identity.root);
        // The epoch in the library and the folder bound by its root here are
        // written under one hold, so no backup holds one without the other.
        let (root, epoch) = self
            .core
            .writing_both(|server, library| -> Result<_, Ended> {
                let root = match held {
                    Some(root) if !library.sync_root_used(root)? => root,
                    _ => Token(*server.fresh_id()?.as_bytes()),
                };
                if let Some(held) = held.filter(|held| *held != root && here.is_some()) {
                    server.expect_sync_root(self.device.id, held, root)?;
                }
                let epoch = library.begin_sync_epoch(self.run, beyond, root)?;
                #[cfg(any(test, feature = "test-hooks"))]
                self.at(RunPoint::EpochBegun)?;
                if let Some(volume) = here.as_ref().and_then(|here| here.volume()) {
                    server.bind_sync_root(root, &volume.root)?;
                }
                Ok((root, epoch))
            })
            .ok_or(Ended::CutOff)??;
        self.core
            .synced()
            .changed(self.device, &[DeviceChange::State, DeviceChange::Music]);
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
    ) -> Result<DeviceOutcome, Ended> {
        open.session.flush()?;
        let mounted = open.session.mounted();
        let cleared = mounted.map_or(Ok(Sidecars::default()), |files| {
            files.clear_sidecars(authority, &done.written)
        });
        match cleared {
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
        #[cfg(any(test, feature = "test-hooks"))]
        self.at(RunPoint::MarkerExpected)?;
        open.session
            .write_marker(authority, Marker::Root, &marker)?;
        #[cfg(any(test, feature = "test-hooks"))]
        self.at(RunPoint::MarkerWritten)?;
        let outcome = if done.in_part {
            DeviceOutcome::FailedInPart
        } else {
            DeviceOutcome::Complete
        };
        self.library(|server, library| {
            library.close_sync_run(
                self.run,
                outcome,
                None,
                Some(SyncStepName::Finish),
                self.write_bps,
            )?;
            if outcome == DeviceOutcome::Complete {
                server.choices_carried_out(self.device.id);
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
    metadata: Option<TrackMetadata>,
}

/// Outcome of looking up carried usage counters for a counter-based player.
enum CarryLookup {
    /// Known carried values (or `None` when none apply, such as a normal `Add`).
    Value(Option<CarryUsage>),
    /// Live counters could not be read before a `Replace`; fail the action
    /// safely instead of overwriting the device object with zeroed counters.
    Unavailable(String),
}

/// A failed prepare stays in action order with the writes for the failure cutoff.
type WindowAction = Result<Asked, (Todo, Arc<Error>)>;

/// Where a [`Copying::put`] failure happened.
enum PutError {
    /// Failed before [`ritornel_sync::device::DeviceSession::put`] was called, so
    /// nothing on the device could have changed.
    PreCall(DeviceError),
    /// Returned by the device session itself.
    Session(DeviceError),
}

/// The Copy step.
struct Copying<'r, 'a> {
    run: &'r mut Run<'a>,
    open: &'r mut Open,
    authority: Authority,
    key_kind: ObjectKeyKind,
    metadata_mode: MetadataMode,
    play_source: PlaySource,
    /// Whether this run's pre-sync read already read the device's plays/counters.
    counters_read: bool,
    inputs: &'r SyncInputs,
    /// Objects already on the device before this run started writing.
    pre_objects: &'r [Object],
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
    /// The JPEG-encoded cover written last for out-of-band album objects.
    encoded_cover: Option<(Id, u32, Option<Vec<u8>>)>,
    /// Lazily fetched live usage counters for carrying counts/ratings across
    /// replacements on counter-based players.
    live_usage: Option<Option<HashMap<ObjectKey, CarryUsage>>>,
    warming: Option<Warming<EncodeItem>>,
    warm_boost: usize,
    warmed_windows: usize,
    in_a_row: u32,
    /// Whether one more file did not fit.
    full: bool,
    /// What Ritornel's files take on the device.
    managed: u64,
    cluster: u64,
    writes: WriteSpeed,
}

struct WriteSpeed {
    initial_bps: u64,
    bytes: u64,
    spent: Duration,
}

impl WriteSpeed {
    fn new(driver_bps: u64, saved_bps: Option<u64>) -> Self {
        Self {
            initial_bps: saved_bps.unwrap_or(driver_bps).max(1),
            bytes: 0,
            spent: Duration::ZERO,
        }
    }

    fn rate_after(&self, min_bytes: u64) -> Option<u64> {
        let ms = self.spent.as_millis();
        if self.bytes < min_bytes || ms == 0 {
            return None;
        }
        let bps = u64::try_from(u128::from(self.bytes) * 1000 / ms).unwrap_or(u64::MAX);
        (bps > 0).then_some(bps)
    }
}

impl<'r, 'a> Copying<'r, 'a> {
    fn new(
        run: &'r mut Run<'a>,
        open: &'r mut Open,
        planned: &'r plan::Planned,
        read: &'r ReadNow,
        transcodes: Option<Arc<Transcodes>>,
        authority: Authority,
    ) -> Result<Self, Ended> {
        let todo = planned
            .plan
            .actions
            .iter()
            .enumerate()
            .filter(|(_, action)| {
                matches!(
                    action.kind,
                    Kind::Add | Kind::Replace | Kind::Remove | Kind::Retag
                ) && !(run.params.skip_retags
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
        let description =
            plan::known_description(run.core, &planned.target).ok_or(Ended::CutOff)?;
        let writes = WriteSpeed::new(description.write_bps, planned.inputs.settings.write_bps);
        Ok(Self {
            run,
            open,
            authority,
            key_kind: description.key_kind,
            metadata_mode: description.metadata_mode,
            play_source: description.play_source,
            counters_read: read.logs_read == Logs::Read,
            inputs: &planned.inputs,
            pre_objects: &read.seen.objects,
            roots,
            transcodes,
            runtime,
            todo,
            rows: &planned.rows,
            results: Vec::new(),
            copied: Copied::default(),
            cover: None,
            encoded_cover: None,
            live_usage: read.live_usage.clone().map(Some),
            warming: None,
            warm_boost: 0,
            warmed_windows: 0,
            in_a_row: 0,
            full: false,
            managed: planned.plan.room.now.managed_bytes,
            cluster: read.storage.cluster_bytes,
            writes,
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
        #[cfg(any(test, feature = "test-hooks"))]
        if matches!(copied, Err(Ended::Crashed)) {
            return copied;
        }
        // What became of the last window, whichever way this ended.
        let recorded = self.record(Vec::new());
        self.run.save(&self.copied, true);
        copied.and(recorded)
    }

    fn measured_bps(&self) -> Option<u64> {
        self.writes.rate_after(MEASURED_BYTES)
    }

    fn ended(mut self) -> Copied {
        self.copied.write_bps = self.measured_bps();
        self.copied
    }

    /// The next few actions whose transfers are prepared. What cannot be
    /// asked for is left out, and said.
    fn window(&mut self) -> Result<Vec<WindowAction>, Ended> {
        if matches!(self.todo.front(), Some(one) if one.action.kind == Kind::Remove) {
            return self.removes();
        }
        if matches!(self.todo.front(), Some(one) if one.action.kind == Kind::Retag) {
            return self.retags();
        }
        let base_limit = self.warm();
        let mut picked: Vec<(Todo, TransferItem, Option<TrackMetadata>)> = Vec::new();
        while picked.len() < SYNC_WINDOW {
            if !matches!(
                self.todo.front(),
                Some(one) if matches!(one.action.kind, Kind::Add | Kind::Replace)
            ) {
                break;
            }
            let Some(next) = self.todo.pop_front() else {
                break;
            };
            let carry = match self.carry_for(&next.action)? {
                CarryLookup::Value(carry) => carry,
                CarryLookup::Unavailable(why) => {
                    self.left_out(&next, "failed", SyncActionErrorCode::ReadFailed, Some(why));
                    continue;
                }
            };
            let metadata = if self.metadata_mode == MetadataMode::OutOfBand {
                match self.metadata(&next.action, true) {
                    Ok(mut meta) => {
                        meta.carry = carry;
                        Some(meta)
                    }
                    Err((code, said)) => {
                        self.left_out(&next, "failed", code, said);
                        continue;
                    }
                }
            } else {
                None
            };
            match self.item(&next.action) {
                Ok(item) => picked.push((next, item, metadata)),
                Err((code, said)) => self.left_out(&next, "failed", code, said),
            }
        }
        if picked.is_empty() {
            return Ok(Vec::new());
        }
        self.working(
            picked.iter().map(|(todo, ..)| todo.ordinal),
            SyncActionState::Preparing,
        );
        let Some(transcodes) = self.transcodes.clone() else {
            return Err(Ended::CutOff);
        };
        if self.warmed_windows > 0
            && let Some(warming) = &self.warming
            && warming.waiting_for(picked.iter().map(|(todo, ..)| todo.ordinal))
        {
            let workers = transcodes.config.workers.get();
            self.warm_boost = self.warm_boost.saturating_add(1).min(workers);
            warming.set_budget(base_limit.saturating_add(self.warm_boost).min(workers));
        }
        self.warmed_windows += 1;
        let items: Vec<TransferItem> = picked.iter().map(|(_, item, _)| item.clone()).collect();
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
                for (todo, ..) in picked.into_iter().rev() {
                    self.todo.push_front(todo);
                }
                return Err(ended);
            }
        };
        let mut window = Vec::new();
        let mut made = prepared.into_iter();
        let mut rest = Vec::new();
        for (todo, _, metadata) in picked {
            match made.next() {
                Some(Ok(transfer)) => window.push(Ok(Asked {
                    todo,
                    transfer: Some(transfer),
                    metadata,
                })),
                Some(Err(failed)) => window.push(Err((todo, failed))),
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
    fn removes(&mut self) -> Result<Vec<WindowAction>, Ended> {
        let mut window = Vec::new();
        while window.len() < REMOVES
            && matches!(self.todo.front(), Some(one) if one.action.kind == Kind::Remove)
        {
            let Some(next) = self.todo.pop_front() else {
                break;
            };
            match self.keeps(&next.action)? {
                Some((state, code)) => self.left_out(&next, state, code, None),
                None => window.push(Ok(Asked {
                    todo: next,
                    transfer: None,
                    metadata: None,
                })),
            }
        }
        Ok(window)
    }

    /// The next in-place out-of-band metadata retags: they need no transfer.
    fn retags(&mut self) -> Result<Vec<WindowAction>, Ended> {
        let mut window = Vec::new();
        while window.len() < REMOVES
            && matches!(self.todo.front(), Some(one) if one.action.kind == Kind::Retag)
        {
            let Some(next) = self.todo.pop_front() else {
                break;
            };
            match self.metadata(&next.action, false) {
                Ok(meta) => window.push(Ok(Asked {
                    todo: next,
                    transfer: None,
                    metadata: Some(meta),
                })),
                Err((code, said)) => self.left_out(&next, "failed", code, said),
            }
        }
        Ok(window)
    }

    /// What keeps a file from being removed now, if anything does: the state
    /// and the reason its action ends with.
    fn keeps(&self, action: &Action) -> Result<Option<(&'static str, SyncActionErrorCode)>, Ended> {
        let Some(appearance) = action.appearance_id else {
            return Ok(Some(("failed", SyncActionErrorCode::NoTrack)));
        };
        let (server_id, roots) = (self.run.core.server_id(), &self.roots);
        let check_counters = self.play_source.is_counters() && !self.counters_read;
        let device_id = self.run.device.id;
        let (master, read_plays_enabled) = self.run.library(|_, library| {
            let read_plays_enabled = check_counters
                && library.sync_target(device_id)?.is_some_and(|target| {
                    target.setup == DeviceSetup::Ready && target.settings.read_plays
                });
            let master = library.sync_master(appearance, server_id, roots)?;
            Ok((master, read_plays_enabled))
        })?;
        if read_plays_enabled {
            return Err(Ended::Failed(
                SyncRunErrorCode::PlanStale,
                Some("play reading was enabled before unread tracks were removed".to_owned()),
            ));
        }
        let chosen = matches!(action.reason, Reason::MasterGone | Reason::ChangedOnDevice);
        Ok(match master {
            Master::Here => None,
            Master::Gone if chosen => None,
            Master::Gone => Some(("conflict", SyncActionErrorCode::MasterGone)),
            Master::Unreachable => Some(("skipped", SyncActionErrorCode::MasterUnavailable)),
        })
    }

    /// What an action's file is made from.
    fn item(
        &mut self,
        action: &Action,
    ) -> Result<TransferItem, (SyncActionErrorCode, Option<String>)> {
        let appearance = action
            .appearance
            .ok_or((SyncActionErrorCode::NoTrack, None))?;
        let (master, sent, tags, art) = self
            .inputs
            .recipe(appearance)
            .ok_or((SyncActionErrorCode::MasterUnavailable, None))?;
        let file = action
            .file
            .as_ref()
            .ok_or((SyncActionErrorCode::NoTrack, None))?;
        let out_of_band = self.metadata_mode == MetadataMode::OutOfBand;
        let cover = if out_of_band {
            None
        } else {
            match (art, self.inputs.settings.cover_px) {
                (Some(art), Some(px)) => Some(
                    self.cover_of(art)
                        .map(|bytes| Cover::new(bytes, px))
                        // Its key is of the picture, so it is not sent without.
                        .ok_or((SyncActionErrorCode::CoverUnavailable, None))?,
                ),
                _ => None,
            }
        };
        let audio = match sent {
            Sent::AsIs(codec) => TransferAudio::PassThrough(codec),
            Sent::Encoded(profile) => {
                let (backend, id) = self
                    .transcodes
                    .as_ref()
                    .and_then(|transcodes| transcodes.encoder(profile.target))
                    .ok_or((SyncActionErrorCode::NoEncoder, None))?;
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
            packaging: Arc::new(ritornel_transcode::Packaging {
                tags,
                cover,
                id3v1: !out_of_band
                    && self.inputs.settings.id3v1
                    && file.codec == ritornel_transcode::Codec::Mp3,
                minimal_id3: out_of_band,
            }),
        })
    }

    /// Out-of-band track metadata and optional album JPEG cover for devices
    /// whose metadata lives outside the audio file.
    fn metadata(
        &mut self,
        action: &Action,
        include_duration: bool,
    ) -> Result<TrackMetadata, (SyncActionErrorCode, Option<String>)> {
        let appearance = action
            .appearance
            .ok_or((SyncActionErrorCode::NoTrack, None))?;
        let recipe = self
            .inputs
            .metadata(appearance)
            .ok_or((SyncActionErrorCode::MasterUnavailable, None))?;
        let cover_jpeg = match (recipe.art, self.inputs.settings.cover_px) {
            (Some(art), Some(px)) => Some(
                self.encoded_cover_of(art, px)
                    .ok_or((SyncActionErrorCode::CoverUnavailable, None))?,
            ),
            _ => None,
        };
        Ok(TrackMetadata {
            title: recipe.tags.title,
            artist: recipe.tags.artist,
            album: recipe.tags.album,
            album_artist: recipe.tags.album_artist,
            track: recipe.tags.track,
            disc: recipe.tags.disc,
            year: recipe.tags.year,
            genre: recipe.tags.genre,
            duration_ms: include_duration.then_some(recipe.duration_ms),
            cover_jpeg,
            album_token: recipe.album.map(|id| Token(*id.as_bytes())),
            carry: None,
        })
    }

    fn encoded_cover_of(&mut self, art: Id, px: u32) -> Option<Vec<u8>> {
        if let Some((held_art, held_px, bytes)) = &self.encoded_cover
            && *held_art == art
            && *held_px == px
        {
            return bytes.clone();
        }
        let encoded = self
            .cover_of(art)
            .and_then(|raw| encode_cover_jpeg(&raw, px).ok());
        self.encoded_cover = Some((art, px, encoded.clone()));
        encoded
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

    /// Tops up the rolling queue and returns the number of workers the write rate calls for.
    fn warm(&mut self) -> usize {
        let Some(transcodes) = &self.transcodes else {
            return 1;
        };
        let write_bps = self.measured_bps().unwrap_or(self.writes.initial_bps);
        let warming = self.warming.get_or_insert_with(|| {
            Warming::for_run(
                &self.runtime,
                transcodes,
                self.run.cancel.clone(),
                self.run.core.enter_in_flight(),
            )
        });
        let upcoming = self.todo.iter().filter_map(|todo| {
            if !matches!(todo.action.kind, Kind::Add | Kind::Replace) {
                return None;
            }
            let file = todo.action.file.as_ref()?;
            Some((
                todo.ordinal,
                WarmWork {
                    bytes: file.size.bytes,
                    encode_ms: file.encode_ms,
                },
            ))
        });
        let workers = transcodes.config.workers;
        let base = warming.base_limit(workers, write_bps, upcoming).get();
        let limit = base.saturating_add(self.warm_boost).min(workers.get());
        warming.set_budget(limit);
        let uncached = self.todo.iter().filter_map(|todo| {
            let file = todo.action.file.as_ref()?;
            (file.encode_ms > 0).then_some((todo.ordinal, &todo.action))
        });
        warming.fill(warming::lookahead(limit), uncached, |action| {
            let (master, sent, ..) = self.inputs.recipe(action.appearance?)?;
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
        });
        base
    }

    /// Ends what is being made ahead, and waits until it holds nothing.
    fn stop_warming(&mut self) {
        if let Some(warming) = self.warming.take() {
            self.runtime.block_on(warming.stop());
        }
    }

    /// Says what is being done with the actions of a window.
    fn working(&self, ordinals: impl Iterator<Item = u64>, state: SyncActionState) {
        let working = ordinals
            .filter_map(|ordinal| {
                let row = self.rows.get(usize::try_from(ordinal).ok()?)?;
                let mut shown = track_row(row, false);
                shown.sync_action_id =
                    (ritornel_engine::sync::run_row_id(self.run.run, row.id)).into();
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
            &[DeviceChange::State, DeviceChange::Actions],
        );
    }

    /// Moves a finished action out of `live.working` into `live.settled`, syncs
    /// `live.actions_failed`, and emits `State`, `Actions`, and `Music`.
    fn settle_live(
        &self,
        todo: &Todo,
        state: SyncActionState,
        error: Option<(SyncActionErrorCode, Option<String>)>,
    ) {
        if let Some(live) = &mut self.run.device.state().run {
            live.actions_failed = self.copied.failed;
            let this = ritornel_engine::sync::run_row_id(self.run.run, todo.action.id);
            live.working.retain(|row| row.sync_action_id != this.into());
            live.settled
                .insert(this, crate::devices::SettledLive { state, error });
        }
        self.run.core.synced().changed(
            self.run.device,
            &[
                DeviceChange::State,
                DeviceChange::Actions,
                DeviceChange::Music,
            ],
        );
    }

    fn left_out(
        &mut self,
        todo: &Todo,
        state: &'static str,
        code: SyncActionErrorCode,
        said: Option<String>,
    ) {
        if let Some(said) = &said {
            warn!(run = %self.run.run, ?code, error = %said, "an action was not done");
        }
        self.results.push(WindowResult {
            ordinal: todo.ordinal,
            settled: None,
            written_key: None,
            failed: Some((state, code.clone(), said.clone())),
        });
        self.copied.in_part = true;
        self.copied.failed += u64::from(state != "skipped");
        self.settle_live(todo, live_failed_state(state), Some((code, said)));
    }

    /// Looks up the live play count and rating of the object being replaced on
    /// a counter-based player, or recovers persisted carry for a retry `Add`
    /// after an interrupted delete-first `Replace` (`Settled::OldGone`).
    ///
    /// Returns [`CarryLookup::Unavailable`] when a `Replace` cannot observe
    /// the old object's live counters so the runner leaves the old track
    /// untouched rather than overwriting it with zeroed counters.
    fn carry_for(&mut self, action: &Action) -> Result<CarryLookup, Ended> {
        if !self.play_source.is_counters() {
            return Ok(CarryLookup::Value(None));
        }
        if action.kind == Kind::Add {
            let Some(appearance) = action.appearance_id else {
                return Ok(CarryLookup::Value(None));
            };
            let target_id = self.run.device.id;
            let pending = self
                .run
                .library(|_, library| library.pending_replace_carry(target_id, appearance))?;
            return Ok(CarryLookup::Value(
                pending.map(|(play_count, rating)| CarryUsage { play_count, rating }),
            ));
        }
        if action.kind != Kind::Replace {
            return Ok(CarryLookup::Value(None));
        }
        let Some((_, old_key)) = action.old.as_ref() else {
            return Ok(CarryLookup::Unavailable(
                "missing replaced object key".to_owned(),
            ));
        };
        if self.live_usage.is_none() {
            let counters = self.open.session.play_counters();
            let usage = counters.map_or(Err(DeviceError::Unsupported), |c| c.read_usage());
            let fetched = match usage {
                Ok(list) => Some(
                    list.into_iter()
                        .map(|usage| {
                            (
                                usage.key,
                                CarryUsage {
                                    play_count: usage.play_count,
                                    rating: usage.rating,
                                },
                            )
                        })
                        .collect(),
                ),
                Err(DeviceError::Detached) => return Err(Ended::CutOff),
                Err(failed) => {
                    warn!(
                        run = %self.run.run,
                        error = %failed,
                        "could not read live usage counters before replacing; skipping replace to preserve device state"
                    );
                    None
                }
            };
            self.live_usage = Some(fetched);
        }
        if let Some(Some(live)) = &self.live_usage
            && let Some(usage) = live.get(old_key)
        {
            return Ok(CarryLookup::Value(Some(*usage)));
        }
        Ok(CarryLookup::Unavailable(
            "could not read device play count and rating before replacing".to_owned(),
        ))
    }

    /// Writes down what became of the window before, and that this one is
    /// asked for.
    fn issue(&mut self, window: &[WindowAction]) -> Result<(), Ended> {
        let mut issue = Vec::with_capacity(window.len());
        for asked in window.iter().flatten() {
            let carry = asked.metadata.as_ref().and_then(|meta| meta.carry);
            let expect_new = asked.transfer.as_ref().map(expected_of);
            let mut exclude_keys: Vec<ObjectKey> =
                match (&asked.todo.action.destination, expect_new) {
                    (Some(Destination::Assigned(_)), Some(expected)) => self
                        .pre_objects
                        .iter()
                        .filter(|object| object.bytes == expected.signature.bytes)
                        .map(|object| object.key.clone())
                        .collect(),
                    _ => Vec::new(),
                };
            exclude_keys.sort();
            exclude_keys.dedup();
            issue.push(Issue {
                ordinal: asked.todo.ordinal,
                expect_new,
                exclude_keys,
                carry: carry.map(|c| (c.play_count, c.rating)),
            });
        }
        self.record(issue)
    }

    fn record(&mut self, issue: Vec<Issue>) -> Result<(), Ended> {
        let results = std::mem::take(&mut self.results);
        let settled = !results.is_empty();
        let (key_kind, play_source) = (self.key_kind, self.play_source);
        self.run.library(|_, library| {
            library.sync_window(self.run.run, key_kind, play_source, results, issue)
        })?;
        if settled {
            if let Some(live) = &mut self.run.device.state().run {
                live.settled.clear();
            }
            self.run.core.synced().changed(
                self.run.device,
                &[
                    DeviceChange::State,
                    DeviceChange::Actions,
                    DeviceChange::Music,
                ],
            );
        }
        Ok(())
    }

    /// Asks the device for each action of a window.
    fn carry_out(&mut self, window: Vec<WindowAction>) -> Result<(), Ended> {
        self.working(
            window.iter().flatten().map(|asked| asked.todo.ordinal),
            SyncActionState::Waiting,
        );
        let mut window = window.into_iter();
        loop {
            let went = match self.run.go_on() {
                Err(ended) => Err(ended),
                Ok(()) => match window.next() {
                    None => return Ok(()),
                    Some(Err((todo, failed))) => {
                        let detail = failed.to_string();
                        self.left_out(
                            &todo,
                            "failed",
                            SyncActionErrorCode::PrepareFailed,
                            Some(detail.clone()),
                        );
                        // Transcoding uses InvalidData for a master this transfer cannot use.
                        match failed.as_ref() {
                            Error::Io(e) if e.kind() == std::io::ErrorKind::InvalidData => Ok(()),
                            _ => self.count_failure(SyncRunErrorCode::Engine, Some(detail)),
                        }
                    }
                    Some(Ok(next)) if self.full && next.todo.action.kind == Kind::Add => {
                        self.not_asked(&next.todo, "skipped", SyncActionErrorCode::NoSpace);
                        self.copied.in_part = true;
                        continue;
                    }
                    Some(Ok(next)) => self.one(next),
                },
            };
            if let Err(ended) = went {
                if matches!(ended, Ended::Stopped) {
                    for left in window.flatten() {
                        self.not_asked(&left.todo, "skipped", SyncActionErrorCode::Stopped);
                    }
                }
                return Err(ended);
            }
            self.run.save(&self.copied, false);
        }
    }

    /// What was issued and the device was not asked for: it is as it was.
    fn not_asked(&mut self, todo: &Todo, state: &'static str, code: SyncActionErrorCode) {
        self.results.push(WindowResult {
            ordinal: todo.ordinal,
            settled: Some(Settled::NotDone),
            written_key: None,
            failed: Some((state, code.clone(), None)),
        });
        self.settle_live(todo, live_failed_state(state), Some((code, None)));
    }

    /// Asks the device for one action, and works out what became of it.
    fn one(&mut self, asked: Asked) -> Result<(), Ended> {
        let Asked {
            todo,
            transfer,
            metadata,
        } = asked;
        #[cfg(any(test, feature = "test-hooks"))]
        self.run.at(RunPoint::BeforeAction(todo.ordinal))?;
        // A master may have gone since its window was made.
        if todo.action.kind == Kind::Remove
            && let Some((state, code)) = self.keeps(&todo.action)?
        {
            self.copied.in_part = true;
            self.copied.failed += u64::from(state != "skipped");
            self.not_asked(&todo, state, code);
            return Ok(());
        }
        let expected = transfer.as_ref().map(expected_of);
        let began = Instant::now();
        let done: Result<Option<ObjectKey>, PutError> = match todo.action.kind {
            Kind::Remove => self
                .remove(&todo.action)
                .map(|()| None)
                .map_err(PutError::Session),
            Kind::Retag => self.retag(&todo.action, metadata.as_ref()).map(Some),
            Kind::Add | Kind::Replace => match &transfer {
                Some(transfer) => self
                    .put(&todo, transfer, metadata.as_ref())
                    .map(|object| Some(object.key)),
                None => Err(PutError::PreCall(DeviceError::NotAuthorized)),
            },
            _ => Err(PutError::PreCall(DeviceError::NotAuthorized)),
        };
        drop(transfer);
        #[cfg(any(test, feature = "test-hooks"))]
        self.run.at(RunPoint::AfterAction(todo.ordinal))?;
        match done {
            Ok(written_key) => {
                if let Some(expected) = expected {
                    self.writes.spent += began.elapsed();
                    self.writes.bytes = self.writes.bytes.saturating_add(expected.signature.bytes);
                }
                self.did(
                    &todo,
                    written_key,
                    expected,
                    Settled::Done { old_remains: false },
                );
                Ok(())
            }
            Err(PutError::PreCall(failed)) => self.failed(&todo, expected, failed, true),
            Err(PutError::Session(failed)) => self.failed(&todo, expected, failed, false),
        }
    }

    fn remove(&mut self, action: &Action) -> Result<(), DeviceError> {
        let Some(old) = action.expect_old else {
            return Err(DeviceError::NotAuthorized);
        };
        let Some((_, key)) = action.old.as_ref() else {
            return Err(DeviceError::NotAuthorized);
        };
        self.open.session.delete(&self.authority, key, old)
    }

    fn retag(
        &mut self,
        action: &Action,
        metadata: Option<&TrackMetadata>,
    ) -> Result<ObjectKey, PutError> {
        let Some(old) = action.expect_old else {
            return Err(PutError::PreCall(DeviceError::NotAuthorized));
        };
        let Some((_, key)) = action.old.as_ref() else {
            return Err(PutError::PreCall(DeviceError::NotAuthorized));
        };
        let Some(metadata) = metadata else {
            return Err(PutError::PreCall(DeviceError::NotAuthorized));
        };
        let Some(db) = self.open.session.object_db() else {
            return Err(PutError::PreCall(DeviceError::Unsupported));
        };
        db.retag(&self.authority, key, old, metadata)
            .map_err(PutError::Session)?;
        Ok(key.clone())
    }

    fn put(
        &mut self,
        todo: &Todo,
        transfer: &PreparedTransfer,
        metadata: Option<&TrackMetadata>,
    ) -> Result<Object, PutError> {
        let action = &todo.action;
        let Some(path) = action
            .destination
            .as_ref()
            .and_then(Destination::upload_path)
        else {
            return Err(PutError::PreCall(DeviceError::NotAuthorized));
        };
        let expected = expected_of(transfer);
        let storage = self.open.session.storage().map_err(PutError::PreCall)?;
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
            return Err(PutError::PreCall(DeviceError::NoSpace));
        }
        let mut reader = self.runtime.block_on(transfer.reader()).map_err(|failed| {
            PutError::PreCall(DeviceError::Io(std::io::Error::other(failed.to_string())))
        })?;
        let old = action
            .old
            .as_ref()
            .filter(|_| action.kind == Kind::Replace)
            .map(|(_, key)| key)
            .zip(action.expect_old);
        if let Some(live) = &mut self.run.device.state().run {
            live.in_hand = 0;
            for row in &mut live.working {
                let this = ritornel_engine::sync::run_row_id(self.run.run, action.id);
                if row.sync_action_id == this.into() {
                    row.state = SyncActionState::Copying;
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
            rate: self.writes.rate_after(1),
            told: Mutex::new(Instant::now()),
        };
        self.open
            .session
            .put(
                &self.authority,
                Put {
                    path,
                    expected,
                    replaces: old.map(|(key, signature)| Replaces {
                        key,
                        signature,
                        delete_first: delete_first(
                            &storage,
                            self.authority.reserve_bytes,
                            expected.signature.bytes,
                        ),
                    }),
                    metadata,
                    reader: &mut reader,
                },
                &telling,
            )
            .map_err(PutError::Session)
    }

    /// What became of an action the device was asked for and did.
    fn did(
        &mut self,
        todo: &Todo,
        written_key: Option<ObjectKey>,
        expected: Option<Expected>,
        how: Settled,
    ) {
        self.in_a_row = 0;
        self.results.push(WindowResult {
            ordinal: todo.ordinal,
            settled: Some(how),
            written_key: written_key.clone(),
            failed: None,
        });
        let new = expected.map_or(0, |expected| expected.signature.bytes);
        if todo.action.kind != Kind::Retag {
            let old = todo.action.expect_old.map_or(0, |old| old.bytes);
            let takes = |bytes| mounted::on_disk(bytes, self.cluster);
            self.managed = self
                .managed
                .saturating_sub(takes(old))
                .saturating_add(takes(new));
        }
        self.copied.done += 1;
        self.copied.bytes += new;
        if let Some(key) = written_key {
            self.copied.written.push(key);
        }
        let (done, bytes, rate) = (
            self.copied.done,
            self.copied.bytes,
            self.writes.rate_after(1),
        );
        if let Some(live) = &mut self.run.device.state().run {
            live.actions_done = done;
            live.bytes_done = bytes;
            if expected.is_some() {
                live.bytes_total = live
                    .bytes_total
                    .saturating_sub(todo.action.size.bytes)
                    .saturating_add(new);
            }
            live.in_hand = 0;
            live.rate = rate;
        }
        self.settle_live(todo, SyncActionState::Done, None);
    }

    /// Works out what became of an action the device did not say it did, by
    /// what is on the device now.
    fn failed(
        &mut self,
        todo: &Todo,
        expected: Option<Expected>,
        failed: DeviceError,
        pre_call: bool,
    ) -> Result<(), Ended> {
        if matches!(failed, DeviceError::Detached) {
            // It stays issued: the next read of the device settles it.
            return Err(Ended::CutOff);
        }
        let action = &todo.action;
        let device_assigned = matches!(action.kind, Kind::Add | Kind::Replace)
            && matches!(action.destination, Some(Destination::Assigned(_)));
        // On a persistent-key write, only errors guaranteed strictly
        // pre-publish by `DeviceSession::put` prove nothing landed. Every
        // other session error leaves the action issued so the post-run read
        // settles it against a fresh inventory.
        if device_assigned
            && !pre_call
            && !matches!(
                failed,
                DeviceError::NotAuthorized | DeviceError::NoSpace | DeviceError::Unsupported
            )
        {
            if matches!(failed, DeviceError::Cancelled) {
                return match self.run.go_on() {
                    Err(ended) => Err(ended),
                    Ok(()) => Err(Ended::Stopped),
                };
            }
            let code = match &failed {
                DeviceError::Conflict(_) if action.kind == Kind::Add => {
                    SyncActionErrorCode::PathTaken
                }
                DeviceError::Conflict(_) => SyncActionErrorCode::ChangedOnDevice,
                DeviceError::DigestMismatch => SyncActionErrorCode::DigestMismatch,
                _ => SyncActionErrorCode::WriteFailed,
            };
            let state = if matches!(failed, DeviceError::Conflict(_)) {
                "conflict"
            } else {
                "failed"
            };
            let said = matches!(failed, DeviceError::Io(_) | DeviceError::DigestMismatch)
                .then(|| failed.to_string());
            self.copied.in_part = true;
            self.copied.failed += 1;
            self.settle_live(
                todo,
                live_failed_state(state),
                Some((code.clone(), said.clone())),
            );
            warn!(
                run = %self.run.run,
                ?code,
                error = %failed,
                "an action was not confirmed; leaving it issued for the next read to settle"
            );
            if !matches!(failed, DeviceError::Conflict(_)) {
                self.in_a_row += 1;
                if self.in_a_row >= FAILED_IN_A_ROW {
                    return Err(Ended::Failed(SyncRunErrorCode::WriteFailed, said));
                }
            }
            return Ok(());
        }
        let how = if pre_call {
            Settled::NotDone
        } else {
            let looked: Result<(Option<Expected>, Option<Expected>, bool), DeviceError> =
                if matches!(action.kind, Kind::Remove | Kind::Retag) {
                    let Some((_, old_key)) = action.old.as_ref() else {
                        return Err(Ended::CutOff);
                    };
                    self.look(old_key, None).map(|old| (None, old, true))
                } else if device_assigned {
                    // `NotAuthorized`, `NoSpace`, and `Unsupported` are
                    // guaranteed strictly pre-publish by `DeviceSession::put`.
                    let old = match &action.old {
                        Some((_, old_key)) => self.look(old_key, None),
                        None => Ok(None),
                    };
                    old.map(|old| (None, old, false))
                } else {
                    let Some(dest_key) = action.destination.as_ref().and_then(Destination::key)
                    else {
                        return Err(Ended::CutOff);
                    };
                    self.look(dest_key, expected).and_then(|new| {
                        let old = match &action.old {
                            Some((_, old_key)) if old_key != dest_key => {
                                self.look(old_key, None)?
                            }
                            _ => new,
                        };
                        let same_key = action
                            .old
                            .as_ref()
                            .is_none_or(|(_, old_key)| old_key == dest_key);
                        Ok((new, old, same_key))
                    })
                };
            let Ok((new, old, same_key)) = looked else {
                return Err(Ended::CutOff);
            };
            let issued = Issued {
                kind: match action.kind {
                    Kind::Remove => IssuedKind::Remove,
                    Kind::Retag => IssuedKind::Retag,
                    Kind::Replace => IssuedKind::Replace,
                    _ => IssuedKind::Add,
                },
                same_key,
                expect_old: action.expect_old,
                expect_new: expected,
            };
            settle(&issued, ritornel_engine::sync::Found { new, old })
        };
        if matches!(how, Settled::Done { .. }) {
            let written_key = (action.kind != Kind::Remove)
                .then(|| {
                    action
                        .destination
                        .as_ref()
                        .and_then(Destination::key)
                        .cloned()
                })
                .flatten();
            self.did(todo, written_key, expected, how);
            return Ok(());
        }
        let code = match &failed {
            DeviceError::NoSpace => SyncActionErrorCode::NoSpace,
            DeviceError::Conflict(_) if action.kind == Kind::Add => SyncActionErrorCode::PathTaken,
            DeviceError::Conflict(_) => SyncActionErrorCode::ChangedOnDevice,
            DeviceError::DigestMismatch => SyncActionErrorCode::DigestMismatch,
            DeviceError::Cancelled => SyncActionErrorCode::Stopped,
            DeviceError::NotAuthorized => SyncActionErrorCode::NotAuthorized,
            _ => SyncActionErrorCode::WriteFailed,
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
            written_key: None,
            failed: Some((state, code.clone(), said.clone())),
        });
        if matches!(failed, DeviceError::Cancelled) {
            self.settle_live(todo, live_failed_state(state), Some((code, said)));
            return match self.run.go_on() {
                Err(ended) => Err(ended),
                Ok(()) => Err(Ended::Stopped),
            };
        }
        self.copied.in_part = true;
        self.copied.failed += 1;
        self.settle_live(
            todo,
            live_failed_state(state),
            Some((code.clone(), said.clone())),
        );
        warn!(run = %self.run.run, ?code, error = %failed, "an action was not done");
        match failed {
            DeviceError::NotAuthorized => {
                return Err(Ended::Failed(SyncRunErrorCode::NotAuthorized, None));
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
                    self.left_out(&one, "skipped", SyncActionErrorCode::NoSpace, None);
                }
            }
            DeviceError::NoSpace | DeviceError::Conflict(_) => {}
            _ => self.count_failure(SyncRunErrorCode::WriteFailed, said)?,
        }
        Ok(())
    }

    fn count_failure(
        &mut self,
        code: SyncRunErrorCode,
        detail: Option<String>,
    ) -> Result<(), Ended> {
        self.in_a_row += 1;
        if self.in_a_row >= FAILED_IN_A_ROW {
            return Err(Ended::Failed(code, detail));
        }
        Ok(())
    }

    /// What is at a key, as far as it tells what was `meant` to be there.
    fn look(
        &mut self,
        key: &ObjectKey,
        meant: Option<Expected>,
    ) -> Result<Option<Expected>, DeviceError> {
        read::whole_if(self.open.session.as_mut(), key, meant)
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
                if row.sync_action_id == self.action.into() {
                    row.bytes_done = bytes;
                    if bytes >= self.expected {
                        row.state = SyncActionState::Verifying;
                    }
                }
            }
        }
        self.core
            .synced()
            .changed(self.device, &[DeviceChange::State]);
    }
}

fn live_failed_state(state: &'static str) -> SyncActionState {
    if state == "skipped" {
        SyncActionState::Skipped
    } else {
        SyncActionState::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_driver_or_saved_rate_feeds_the_warmer_until_eight_mib_are_timed() {
        assert_eq!(WriteSpeed::new(5_000_000, None).initial_bps, 5_000_000);
        assert_eq!(WriteSpeed::new(0, None).initial_bps, 1);
        let mut writes = WriteSpeed::new(5_000_000, Some(3_000_000));
        assert_eq!(writes.initial_bps, 3_000_000);
        writes.bytes = MEASURED_BYTES - 1;
        writes.spent = Duration::from_secs(2);
        assert_eq!(writes.rate_after(MEASURED_BYTES), None);
        writes.bytes += 1;
        assert_eq!(writes.rate_after(MEASURED_BYTES), Some(MEASURED_BYTES / 2));
        writes.spent = Duration::ZERO;
        assert_eq!(writes.rate_after(MEASURED_BYTES), None);
        writes.spent = Duration::MAX;
        assert_eq!(writes.rate_after(MEASURED_BYTES), None);
    }
}
