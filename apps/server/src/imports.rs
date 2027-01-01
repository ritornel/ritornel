//! Runs of streams staged on the hub: the pieces a client read from an
//! archive and sent, kept in the data directory until they are dry run,
//! and the job that dry runs them. See "Spotify streams" in
//! docs/internals/history.md.
//!
//! ```text
//! <data-dir>/imports/<run>/
//!   run.json        how many pieces, when it was begun, and each piece's count
//!   piece-<n>.json  one piece's streams, as the contract's type
//!   report.json     the last dry run's report
//!   applied.json    the report of the apply, worked out in its write
//! ```
//!
//! Everything here is readable by the OS user alone, holds the kept fields
//! of each stream and nothing else, and is removed a day after its run was
//! begun and whenever the server starts. Nothing in it names the archive.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ritornel_contract::{
    Id, ImportProblem, ImportReport, ImportRun, MAX_CLIENT_TEXT, MAX_STREAMS_PER_PIECE,
    SpotifyStream,
};
use ritornel_engine::{JobCancel, JobState, JobStop, StoredStream};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::Error;
use crate::dispatch::{Core, lock};
use crate::error::io_error;
use crate::jobs::AskedBy;
use crate::platform::{create_private_dir, create_private_file};

/// The kind of the job that dry runs a staged run.
pub(crate) const DRY_RUN_JOB: &str = "imports.dryRun";

/// How long a staged run is kept after it was begun.
pub(crate) const KEEP_MS: i64 = 24 * 60 * 60 * 1000;

/// The most pieces one run may have: enough for about two million streams.
pub(crate) const MAX_PIECES: u32 = 2_000;

/// What `run.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    pieces: u32,
    begun_at: i64,
    /// What read the archive.
    reader: String,
    /// Each piece held, by its number, with its count of streams.
    received: BTreeMap<u32, u64>,
}

/// Why a piece was refused.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The piece does not fit the run: its number, its count of pieces, or
    /// its size.
    Invalid(&'static str),
    /// The same piece was sent before with other streams.
    Conflict,
    /// The disk failed.
    Disk(Error),
}

/// The staged runs, in the data directory's `imports/`.
#[derive(Debug)]
pub(crate) struct Staging {
    dir: PathBuf,
    /// Held while a run's files change, so that two pieces of one run
    /// stored at once both reach `run.json`.
    writing: Mutex<()>,
}

/// The kind of the job that applies a staged run.
pub(crate) const APPLY_JOB: &str = "imports.apply";

/// The kind of the job that undoes an applied run.
pub(crate) const UNDO_JOB: &str = "imports.undo";

/// A staged run as an apply reads it.
#[derive(Debug)]
pub(crate) struct Whole {
    pub(crate) streams: Vec<SpotifyStream>,
    pub(crate) begun_at: i64,
    pub(crate) reader: String,
    pub(crate) report: Option<ImportReport>,
}

/// The params of a run's job: the dry run, the apply or the undo.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RunJobParams {
    pub(crate) run_id: Id,
    /// Who asked, which the job's write is attributed to.
    #[serde(flatten)]
    pub(crate) asked_by: AskedBy,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, Error> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| Error::Io {
                doing: "read",
                path: path.to_owned(),
                source: std::io::Error::other(error.to_string()),
            }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error("read", path)(error)),
    }
}

/// Whether every word of a report is one this server knows: it keeps no
/// other.
fn known(report: &ImportReport) -> bool {
    report.problems.iter().all(ImportProblem::is_known)
        && report.tiers.iter().all(|joins| joins.tier.is_known())
        && report.samples.iter().all(|sample| sample.tier.is_known())
}

/// Writes `value` to `path` whole or not at all: to a new file only the OS
/// user can read, renamed over the old.
///
/// It is not flushed to the disk, which took longer than all the rest. So a power loss can
/// leave it torn, and so can a write that fails only after this has returned. After the
/// first, a start removes every staged run or fails ([`Staging::start`]). As for the second,
/// a run is read only if each piece holds as many streams as were received.
fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), Error> {
    let bytes = serde_json::to_vec(value).map_err(|error| Error::Io {
        doing: "write",
        path: path.to_owned(),
        source: std::io::Error::other(error.to_string()),
    })?;
    let mut temporary = path.to_owned().into_os_string();
    temporary.push(".new");
    let temporary = PathBuf::from(temporary);
    let _ = std::fs::remove_file(&temporary);
    // The file is closed before it is renamed, which Windows needs, and
    // removed if anything fails.
    let written = create_private_file(&temporary)
        .and_then(|mut file| file.write_all(&bytes))
        .map_err(io_error("write", &temporary))
        .and_then(|()| std::fs::rename(&temporary, path).map_err(io_error("rename", path)));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

impl Staging {
    /// The staging folder of a data directory, removed: a run staged before
    /// the server started is not kept. It is made again when a run is first
    /// staged.
    pub(crate) fn start(dir: PathBuf) -> Result<Self, Error> {
        match std::fs::remove_dir_all(&dir) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(io_error("remove", &dir)(error));
            }
            _ => {}
        }
        Ok(Self {
            dir,
            writing: Mutex::default(),
        })
    }

    fn run_dir(&self, run: Id) -> PathBuf {
        self.dir.join(run.to_string())
    }

    fn meta(&self, run: Id) -> Result<Option<Meta>, Error> {
        read_json(&self.run_dir(run).join("run.json"))
    }

    /// Removes the runs begun more than a day before `now`, holding the
    /// lock: a run is never removed while a piece of it is stored or a
    /// report saved.
    pub(crate) fn sweep(&self, now: i64) {
        let _writing = lock(&self.writing);
        self.sweep_held(now);
    }

    fn sweep_held(&self, now: i64) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let begun = read_json::<Meta>(&path.join("run.json"))
                .ok()
                .flatten()
                .map(|meta| meta.begun_at);
            if begun.is_none_or(|begun| now.saturating_sub(begun) > KEEP_MS)
                && let Err(failed) = std::fs::remove_dir_all(&path)
            {
                warn!(error = %failed, "a staged run that has expired could not be removed");
            }
        }
    }

    /// Keeps one piece of a run. The same piece sent again with the same
    /// streams is kept once; with others it is refused.
    pub(crate) fn stage(
        &self,
        run: Id,
        piece: u32,
        pieces: u32,
        reader: &str,
        streams: &[SpotifyStream],
        now: i64,
    ) -> Result<ImportRun, Refused> {
        if reader.trim().is_empty()
            || reader.chars().count() > MAX_CLIENT_TEXT
            || reader.chars().any(char::is_control)
        {
            return Err(Refused::Invalid(
                "a run names what read it, in at most a hundred characters and none a control",
            ));
        }
        if pieces == 0 || pieces > MAX_PIECES || piece >= pieces {
            return Err(Refused::Invalid(
                "a piece's number is from 0 to one less than the run's pieces",
            ));
        }
        if streams.is_empty() || streams.len() > MAX_STREAMS_PER_PIECE {
            return Err(Refused::Invalid(
                "a piece holds from one stream to the most a piece may hold",
            ));
        }
        if streams.iter().any(|stream| stream.plausible().is_err()) {
            return Err(Refused::Invalid(
                "a stream names no track, artist or title, ends outside 1970 to 2100, or played \
                 longer than a day",
            ));
        }
        let _writing = lock(&self.writing);
        self.sweep_held(now);
        let dir = self.run_dir(run);
        let mut meta = match self.meta(run).map_err(Refused::Disk)? {
            Some(meta) if meta.pieces != pieces || meta.reader != reader => {
                return Err(Refused::Invalid(
                    "a run's pieces and reader are the same in every piece",
                ));
            }
            Some(meta) => meta,
            None => {
                create_private_dir(&self.dir).map_err(Refused::Disk)?;
                create_private_dir(&dir).map_err(Refused::Disk)?;
                Meta {
                    pieces,
                    begun_at: now,
                    reader: reader.to_owned(),
                    received: BTreeMap::new(),
                }
            }
        };
        let file = dir.join(format!("piece-{piece}.json"));
        match read_json::<Vec<StoredStream>>(&file).map_err(Refused::Disk)? {
            Some(held) if held.iter().map(|row| &row.0).ne(streams) => {
                return Err(Refused::Conflict);
            }
            Some(_) => {}
            None => write_json(&file, &streams).map_err(Refused::Disk)?,
        }
        // Said in run.json, if it is not: a piece written whole once before,
        // whose run.json was not, is said now.
        if meta.received.get(&piece) != Some(&(streams.len() as u64)) {
            meta.received.insert(piece, streams.len() as u64);
            write_json(&dir.join("run.json"), &meta).map_err(Refused::Disk)?;
            // A new piece makes the last report out of date.
            let _ = std::fs::remove_file(dir.join("report.json"));
        }
        Ok(ImportRun {
            report: self.report(run).map_err(Refused::Disk)?,
            ..Self::shown(run, &meta)
        })
    }

    /// A run as it is shown, without a report.
    fn shown(run: Id, meta: &Meta) -> ImportRun {
        ImportRun {
            import_run_id: run.into(),
            pieces: meta.pieces,
            received: u32::try_from(meta.received.len()).unwrap_or(u32::MAX),
            streams: meta.received.values().sum(),
            expires_at_ms: meta.begun_at + KEEP_MS,
            report: None,
            applied: None,
        }
    }

    /// A staged run that has not expired, without its report, so that one
    /// that cannot be read holds up nothing that does not need it.
    pub(crate) fn run(&self, run: Id, now: i64) -> Result<Option<ImportRun>, Error> {
        let meta = self.meta(run)?;
        Ok(meta
            .filter(|meta| now.saturating_sub(meta.begun_at) <= KEEP_MS)
            .map(|meta| Self::shown(run, &meta)))
    }

    /// The report of a run's last dry run, when one was kept. One that
    /// cannot be read is an error, never no report.
    pub(crate) fn report(&self, run: Id) -> Result<Option<ImportReport>, Error> {
        read_json(&self.run_dir(run).join("report.json"))
    }

    /// What an apply reads of a staged run, in one look under the lock:
    /// every stream, when it was begun, what read it, and its report.
    /// `None` when the run has expired or a piece is missing.
    pub(crate) fn whole(&self, run: Id, now: i64) -> Result<Option<Whole>, Error> {
        let _writing = lock(&self.writing);
        let Some(meta) = self.meta(run)? else {
            return Ok(None);
        };
        let Some((streams, begun_at)) = self.streams_held(run, now)? else {
            return Ok(None);
        };
        let report = self.report(run)?;
        Ok(Some(Whole {
            streams,
            begun_at,
            reader: meta.reader,
            report,
        }))
    }

    /// Every stream of a run whose every piece is held, in the order of its
    /// pieces, with when the run was begun, which tells it from a run
    /// staged again under its ID. `None` when the run is gone or a piece is
    /// missing or short.
    pub(crate) fn streams(
        &self,
        run: Id,
        now: i64,
    ) -> Result<Option<(Vec<SpotifyStream>, i64)>, Error> {
        let _writing = lock(&self.writing);
        self.streams_held(run, now)
    }

    /// [`Self::streams`], with the lock held by the caller.
    fn streams_held(&self, run: Id, now: i64) -> Result<Option<(Vec<SpotifyStream>, i64)>, Error> {
        let Some(meta) = self
            .meta(run)?
            .filter(|meta| now.saturating_sub(meta.begun_at) <= KEEP_MS)
        else {
            return Ok(None);
        };
        if meta.received.len() != meta.pieces as usize {
            return Ok(None);
        }
        let mut streams = Vec::new();
        for piece in 0..meta.pieces {
            let file = self.run_dir(run).join(format!("piece-{piece}.json"));
            match read_json::<Vec<StoredStream>>(&file)? {
                Some(held) if meta.received.get(&piece) == Some(&(held.len() as u64)) => {
                    streams.extend(held.into_iter().map(|row| row.0));
                }
                _ => return Ok(None),
            }
        }
        Ok(Some((streams, meta.begun_at)))
    }

    /// Keeps a dry run's report beside its run, if the run is still the one
    /// begun at `begun_at` and holds every piece the report read. Returns
    /// whether it was kept.
    #[cfg(test)]
    pub(crate) fn save_report(
        &self,
        run: Id,
        begun_at: i64,
        report: &ImportReport,
    ) -> Result<bool, Error> {
        self.save(run, begun_at, report, "report.json")
    }

    /// Keeps a dry run's report beside its run, if the run is still the one
    /// begun at `begun_at`, holds every piece the report read, and `cancel`
    /// has not asked the job to stop. Checks `cancel` under the staging lock
    /// before writing so a cancelled dry run never publishes a report.
    pub(crate) fn save_report_guarded(
        &self,
        run: Id,
        begun_at: i64,
        report: &ImportReport,
        cancel: &JobCancel,
    ) -> Result<Result<bool, JobStop>, Error> {
        let _writing = lock(&self.writing);
        if let Some(stop) = cancel.stopped() {
            return Ok(Err(stop));
        }
        self.save_held(run, begun_at, report, "report.json").map(Ok)
    }

    /// Keeps the report of a run's apply beside it, as
    /// [`Self::save_report_guarded`] keeps a dry run's, apart from it: an
    /// applied run shows this one, or none.
    pub(crate) fn save_applied(
        &self,
        run: Id,
        begun_at: i64,
        report: &ImportReport,
    ) -> Result<bool, Error> {
        self.save(run, begun_at, report, "applied.json")
    }

    /// The report of a run's apply, when one was kept.
    pub(crate) fn applied_report(&self, run: Id) -> Result<Option<ImportReport>, Error> {
        read_json(&self.run_dir(run).join("applied.json"))
    }

    fn save(
        &self,
        run: Id,
        begun_at: i64,
        report: &ImportReport,
        name: &str,
    ) -> Result<bool, Error> {
        let _writing = lock(&self.writing);
        self.save_held(run, begun_at, report, name)
    }

    fn save_held(
        &self,
        run: Id,
        begun_at: i64,
        report: &ImportReport,
        name: &str,
    ) -> Result<bool, Error> {
        match self.meta(run)? {
            Some(meta)
                if meta.begun_at == begun_at && meta.received.len() == meta.pieces as usize =>
            {
                let path = self.run_dir(run).join(name);
                if !known(report) {
                    let source = std::io::Error::other("a word this server does not know");
                    return Err(io_error("write", &path)(source));
                }
                write_json(&path, report)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// How often the staged runs are looked at for any that have expired.
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Removes the staged runs that have expired, once an hour, for as long as
/// the server runs: a run is not kept past its day because nothing else was
/// staged after it.
pub(crate) async fn sweep(core: std::sync::Arc<Core>) {
    let mut stop = core.shutdown_signal();
    while crate::dispatch::wait_or_stop(&mut stop, SWEEP_EVERY).await {
        let _ = core
            .run_in_flight(|core| core.staging().sweep(core.now_ms()))
            .await;
    }
}

/// Checks `cancel`; if the job was asked to stop or the server is
/// stopping, handles it and returns `true`.
fn stopped_early(core: &Core, job: &ritornel_engine::Job, cancel: &JobCancel) -> bool {
    match cancel.stopped() {
        Some(JobStop::Cancelled) => {
            finish(core, job, JobState::Canceled, None);
            true
        }
        Some(JobStop::Shutdown) => true,
        None => false,
    }
}

/// Ends a job after a pre-transaction preparation error, giving an
/// acknowledged cancel or shutdown precedence over the error.
fn fail_before_commit(core: &Core, job: &ritornel_engine::Job, cancel: &JobCancel, why: String) {
    if !stopped_early(core, job, cancel) {
        finish(core, job, JobState::Failed, Some(why));
    }
}

/// Carries a claimed dry run to its end: reads the run's streams, works
/// out what applying them would do, and keeps the report beside the run.
pub(crate) fn run_dry_run(core: &Core, job: ritornel_engine::Job, shutdown: &Arc<AtomicBool>) {
    dry_run_job(core, job, shutdown, || {});
}

#[cfg(test)]
pub(crate) fn run_dry_run_before_save(
    core: &Core,
    job: ritornel_engine::Job,
    shutdown: &Arc<AtomicBool>,
    before_save: impl FnOnce(),
) {
    dry_run_job(core, job, shutdown, before_save);
}

fn dry_run_job(
    core: &Core,
    job: ritornel_engine::Job,
    shutdown: &Arc<AtomicBool>,
    before_save: impl FnOnce(),
) {
    info!(job_id = %job.public_id, "a dry run of an import is claimed");
    let cancel = match crate::jobs::cancel_handle(core, job.id, shutdown) {
        Some(Ok(cancel)) => cancel,
        Some(Err(failed)) => return finish(core, &job, JobState::Failed, Some(failed.to_string())),
        None => return,
    };
    if stopped_early(core, &job, &cancel) {
        return;
    }
    let failed = |why: String| fail_before_commit(core, &job, &cancel, why);
    let Ok(params) = serde_json::from_str::<RunJobParams>(&job.params_json) else {
        return failed("the job's params are not a run".to_owned());
    };
    // A run applied keeps the report it was applied with: one applied
    // before this job began is not read at all, and one applied while it
    // ran keeps nothing of it.
    if let Some(Ok(Some(_))) =
        core.with_library(|_, library| library.history().stored_run(params.run_id))
    {
        return failed("the run is applied".to_owned());
    }
    let (streams, begun_at) = match core.staging().streams(params.run_id, core.now_ms()) {
        Ok(Some(found)) => found,
        Ok(None) => {
            return failed("the staged run is gone, or a piece of it is missing".to_owned());
        }
        Err(error) => return failed(error.to_string()),
    };
    if stopped_early(core, &job, &cancel) {
        return;
    }
    let report = core.with_library(|_, library| {
        let report = library.history().stream_dry_run(streams)?;
        Ok::<_, ritornel_engine::Error>(
            library
                .history()
                .stored_run(params.run_id)?
                .is_none()
                .then_some(report),
        )
    });
    match report {
        Some(Ok(None)) => failed("the run was applied while it was dry run".to_owned()),
        Some(Ok(Some(report))) => {
            before_save();
            match core
                .staging()
                .save_report_guarded(params.run_id, begun_at, &report, &cancel)
            {
                Ok(Err(JobStop::Cancelled)) => finish(core, &job, JobState::Canceled, None),
                Ok(Err(JobStop::Shutdown)) => {}
                Ok(Ok(true)) => finish(core, &job, JobState::Succeeded, None),
                Ok(Ok(false)) => failed(
                    "the staged run expired, or was staged again, while it was dry run".to_owned(),
                ),
                Err(error) => failed(error.to_string()),
            }
        }
        Some(Err(error)) => failed(error.to_string()),
        None if shutdown.load(Ordering::SeqCst) => {}
        None => failed("this server holds no library".to_owned()),
    }
}

/// Ends a run's job, and says so to its subscribers.
fn finish(core: &Core, job: &ritornel_engine::Job, state: JobState, failure: Option<String>) {
    crate::jobs::finish(core, (job.id, job.public_id), state, failure);
}

/// The library write of a run's job: its one step, whose command a crash
/// and a second claim of the job both find, made for the client that asked
/// for the job.
fn step(
    job: &ritornel_engine::Job,
    method: &'static str,
    params: &RunJobParams,
) -> ritornel_engine::WriteRequest {
    ritornel_engine::WriteRequest {
        method,
        command: Some(ritornel_engine::Command {
            id: ritornel_engine::step_command(job.public_id, 1),
            fingerprint: ritornel_engine::Fingerprint::of(method, params.run_id.as_bytes()),
        }),
        client: params.asked_by.client(),
    }
}

/// Why an apply cannot go ahead with the report it has, if it cannot: none
/// was made, or the matcher or the play rule has changed since.
pub(crate) fn stale(report: Option<&ImportReport>) -> Option<&'static str> {
    match report {
        None => Some("the run has no dry run: dry run it first"),
        Some(report)
            if report.grouper_version != ritornel_engine::GROUPER_VERSION
                || report.play_rule_version != ritornel_engine::PLAY_RULE_VERSION =>
        {
            Some("the grouper or the play rule has changed since the dry run: dry run it again")
        }
        Some(_) => None,
    }
}

/// Carries a claimed apply to its end: works out what applying the run does
/// once more, as the library is now, stores what is new and records the
/// run in one write, and keeps that report as the run's.
pub(crate) fn run_apply(core: &Core, job: ritornel_engine::Job, shutdown: &Arc<AtomicBool>) {
    apply_job(core, job, shutdown, || {});
}

#[cfg(test)]
pub(crate) fn run_apply_before_commit(
    core: &Core,
    job: ritornel_engine::Job,
    shutdown: &Arc<AtomicBool>,
    before_commit: impl FnOnce(),
) {
    apply_job(core, job, shutdown, before_commit);
}

fn apply_job(
    core: &Core,
    job: ritornel_engine::Job,
    shutdown: &Arc<AtomicBool>,
    before_commit: impl FnOnce(),
) {
    info!(job_id = %job.public_id, "an import is applied");
    let cancel = match crate::jobs::cancel_handle(core, job.id, shutdown) {
        Some(Ok(cancel)) => cancel,
        Some(Err(failed)) => return finish(core, &job, JobState::Failed, Some(failed.to_string())),
        None => return,
    };
    if stopped_early(core, &job, &cancel) {
        return;
    }
    let Ok(params) = serde_json::from_str::<RunJobParams>(&job.params_json) else {
        return fail_before_commit(
            core,
            &job,
            &cancel,
            "the job's params are not a run".to_owned(),
        );
    };
    let run = params.run_id;
    // A run this job applied before the server stopped, its job not yet
    // ended, is applied: its staged run is gone with the restart, and is
    // not needed.
    match core.with_library(|_, library| library.history().stored_run(run)) {
        Some(Ok(Some(_))) => return finish(core, &job, JobState::Succeeded, None),
        Some(Err(failed)) => return fail_before_commit(core, &job, &cancel, failed.to_string()),
        Some(Ok(None)) | None => {}
    }
    let staging = core.staging();
    let whole = match staging.whole(run, core.now_ms()) {
        Ok(Some(whole)) => whole,
        Ok(None) => {
            return fail_before_commit(
                core,
                &job,
                &cancel,
                "the staged run is gone, or a piece of it is missing".to_owned(),
            );
        }
        Err(failed) => return fail_before_commit(core, &job, &cancel, failed.to_string()),
    };
    if let Some(why) = stale(whole.report.as_ref()) {
        return fail_before_commit(core, &job, &cancel, why.to_owned());
    }
    let Whole {
        streams,
        begun_at,
        reader,
        ..
    } = whole;
    before_commit();
    let applied = core.with_library(|_, library| {
        library.history().apply_streams_with(
            step(&job, ritornel_engine::APPLY_METHOD, &params),
            run,
            streams,
            reader,
            Some(cancel.clone()),
        )
    });
    match applied {
        Some(Err(ritornel_engine::Error::JobStopped(JobStop::Cancelled))) => {
            finish(core, &job, JobState::Canceled, None)
        }
        Some(Err(ritornel_engine::Error::JobStopped(JobStop::Shutdown))) => {}
        Some(Ok((_, report))) => {
            // The run is applied whatever becomes of its report: one that
            // cannot be kept leaves the run with none to show.
            if let Some(report) = report
                && let Err(failed) = staging.save_applied(run, begun_at, &report)
            {
                warn!(error = %failed, "an applied run's report could not be kept");
            }
            finish(core, &job, JobState::Succeeded, None);
        }
        Some(Err(failed)) => finish(core, &job, JobState::Failed, Some(failed.to_string())),
        None if shutdown.load(Ordering::SeqCst) => {}
        None => fail_before_commit(
            core,
            &job,
            &cancel,
            "this server holds no library".to_owned(),
        ),
    }
}

/// Carries a claimed undo to its end: takes the run out of force in one
/// write.
pub(crate) fn run_undo(core: &Core, job: ritornel_engine::Job, shutdown: &Arc<AtomicBool>) {
    undo_job(core, job, shutdown, || {});
}

#[cfg(test)]
pub(crate) fn run_undo_before_commit(
    core: &Core,
    job: ritornel_engine::Job,
    shutdown: &Arc<AtomicBool>,
    before_commit: impl FnOnce(),
) {
    undo_job(core, job, shutdown, before_commit);
}

fn undo_job(
    core: &Core,
    job: ritornel_engine::Job,
    shutdown: &Arc<AtomicBool>,
    before_commit: impl FnOnce(),
) {
    info!(job_id = %job.public_id, "an import is undone");
    let cancel = match crate::jobs::cancel_handle(core, job.id, shutdown) {
        Some(Ok(cancel)) => cancel,
        Some(Err(failed)) => return finish(core, &job, JobState::Failed, Some(failed.to_string())),
        None => return,
    };
    if stopped_early(core, &job, &cancel) {
        return;
    }
    let Ok(params) = serde_json::from_str::<RunJobParams>(&job.params_json) else {
        return fail_before_commit(
            core,
            &job,
            &cancel,
            "the job's params are not a run".to_owned(),
        );
    };
    before_commit();
    let undone = core.with_library(|_, library| {
        library.history().undo_streams_with(
            step(&job, ritornel_engine::UNDO_METHOD, &params),
            params.run_id,
            Some(cancel.clone()),
        )
    });
    match undone {
        Some(Err(ritornel_engine::Error::JobStopped(JobStop::Cancelled))) => {
            finish(core, &job, JobState::Canceled, None)
        }
        Some(Err(ritornel_engine::Error::JobStopped(JobStop::Shutdown))) => {}
        Some(Ok(_)) => finish(core, &job, JobState::Succeeded, None),
        Some(Err(failed)) => finish(core, &job, JobState::Failed, Some(failed.to_string())),
        None if shutdown.load(Ordering::SeqCst) => {}
        None => fail_before_commit(
            core,
            &job,
            &cancel,
            "this server holds no library".to_owned(),
        ),
    }
}

#[cfg(test)]
mod tests {

    use ritornel_contract::{JoinSample, StreamTier, TierJoins};

    use super::*;
    use crate::platform::assert_private_mode;
    use crate::testing::Scratch;

    const NOW: i64 = 1_794_776_400_000;

    const READER: &str = "ritornelctl 0.1.0";

    fn stream(title: &str) -> SpotifyStream {
        SpotifyStream {
            ended_at_ms: 1_552_684_449_000,
            played_ms: 221_000,
            track_uri: "spotify:track:0000000000000000000001".to_owned(),
            title: title.to_owned(),
            artist: "Calla Brandt".to_owned(),
            album: Some("Glasshouse".to_owned()),
            reason_start: None,
            reason_end: None,
            shuffle: None,
            skipped: None,
            offline: None,
            offline_timestamp: None,
            incognito: None,
            platform: None,
            hardware_kind: None,
            via: None,
        }
    }

    fn run() -> Id {
        Id::from_bytes([0x5a; 16])
    }

    #[test]
    fn a_run_is_kept_piece_by_piece_and_read_whole_once_every_piece_is_held() {
        let scratch = Scratch::new();
        let staging = Staging::start(scratch.path().join("imports")).unwrap();
        let second = vec![stream("Paper Lanterns")];
        let shown = staging.stage(run(), 1, 2, READER, &second, NOW).unwrap();
        assert_eq!((shown.pieces, shown.received, shown.streams), (2, 1, 1));
        assert_eq!(staging.streams(run(), NOW).unwrap(), None);
        let first = vec![stream("Low Tide"), stream("Night Ferry")];
        let shown = staging.stage(run(), 0, 2, READER, &first, NOW).unwrap();
        assert_eq!(
            (shown.received, shown.streams, shown.expires_at_ms),
            (2, 3, NOW + KEEP_MS)
        );
        let (whole, _) = staging.streams(run(), NOW).unwrap().unwrap();
        let titles: Vec<&str> = whole.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Low Tide", "Night Ferry", "Paper Lanterns"]);
        // Only the OS user can read what was kept.
        let dir = scratch.path().join("imports").join(run().to_string());
        assert_private_mode(&dir);
        assert_private_mode(&dir.join("piece-0.json"));
    }

    fn stage_future_piece(scratch: &Scratch) -> (Staging, PathBuf, [SpotifyStream; 1]) {
        let staging = Staging::start(scratch.path().join("imports")).unwrap();
        let mut piece = [stream("Low Tide")];
        staging.stage(run(), 0, 1, READER, &piece, NOW).unwrap();
        let path = staging.run_dir(run()).join("piece-0.json");
        let mut raw: serde_json::Value = read_json(&path).unwrap().unwrap();
        raw[0]["platform"] = "future-platform".into();
        raw[0]["hardwareKind"] = "future-hardware".into();
        raw[0]["via"] = "future-route".into();
        raw[0]["futureKey"] = true.into();
        write_json(&path, &raw).unwrap();

        piece[0].platform = Some(ritornel_contract::Platform::Other);
        piece[0].hardware_kind = Some(ritornel_contract::HardwareKind::Other);
        piece[0].via = Some(ritornel_contract::PlayedVia::Other);
        (staging, path, piece)
    }

    #[test]
    fn staged_piece_reads_unknown_playback_words_as_other() {
        let scratch = Scratch::new();
        let (staging, _, expected) = stage_future_piece(&scratch);
        assert_eq!(staging.streams(run(), NOW).unwrap().unwrap().0, expected);
    }

    #[test]
    fn staged_piece_retry_preserves_original_bytes() {
        let scratch = Scratch::new();
        let (staging, path, piece) = stage_future_piece(&scratch);
        let original = std::fs::read(&path).unwrap();
        staging.stage(run(), 0, 1, READER, &piece, NOW).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    #[test]
    fn a_piece_sent_again_is_kept_once_and_one_that_differs_is_refused() {
        let scratch = Scratch::new();
        let staging = Staging::start(scratch.path().join("imports")).unwrap();
        let piece = vec![stream("Low Tide")];
        staging.stage(run(), 0, 1, READER, &piece, NOW).unwrap();
        let again = staging.stage(run(), 0, 1, READER, &piece, NOW).unwrap();
        assert_eq!((again.received, again.streams), (1, 1));
        assert!(matches!(
            staging.stage(run(), 0, 1, READER, &[stream("Night Ferry")], NOW),
            Err(Refused::Conflict)
        ));
        for (piece, pieces) in [(1, 1), (0, 0), (0, 2)] {
            assert!(matches!(
                staging.stage(run(), piece, pieces, READER, &[], NOW),
                Err(Refused::Invalid(_))
            ));
        }
        let many = vec![stream("Low Tide"); MAX_STREAMS_PER_PIECE + 1];
        assert!(matches!(
            staging.stage(Id::from_bytes([1; 16]), 0, 1, READER, &many, NOW),
            Err(Refused::Invalid(_))
        ));
    }

    #[test]
    fn a_piece_whose_run_was_not_said_is_said_when_it_is_sent_again() {
        let scratch = Scratch::new();
        let staging = Staging::start(scratch.path().join("imports")).unwrap();
        staging
            .stage(run(), 0, 2, READER, &[stream("Low Tide")], NOW)
            .unwrap();
        // Piece 1 reached the disk and run.json did not, as when the disk
        // filled between the two.
        let dir = scratch.path().join("imports").join(run().to_string());
        write_json(&dir.join("piece-1.json"), &vec![stream("Night Ferry")]).unwrap();
        assert_eq!(staging.run(run(), NOW).unwrap().unwrap().received, 1);
        let again = staging
            .stage(run(), 1, 2, READER, &[stream("Night Ferry")], NOW)
            .unwrap();
        assert_eq!((again.received, again.streams), (2, 2));
        assert!(staging.streams(run(), NOW).unwrap().is_some());
    }

    #[test]
    fn a_stream_whose_times_no_stream_can_have_is_refused() {
        let scratch = Scratch::new();
        let staging = Staging::start(scratch.path().join("imports")).unwrap();
        let mut long = stream("Low Tide");
        long.played_ms = i64::MAX;
        let mut late = stream("Low Tide");
        late.ended_at_ms = i64::MAX;
        for wrong in [long, late] {
            assert!(matches!(
                staging.stage(run(), 0, 1, READER, &[wrong], NOW),
                Err(Refused::Invalid(_))
            ));
        }
        // A piece holds a stream at least, and what read it is plain text.
        assert!(matches!(
            staging.stage(run(), 0, 1, READER, &[], NOW),
            Err(Refused::Invalid(_))
        ));
        assert!(matches!(
            staging.stage(
                run(),
                0,
                1,
                "ritornelctl\u{1b}[2J",
                &[stream("Low Tide")],
                NOW
            ),
            Err(Refused::Invalid(_))
        ));
    }

    #[test]
    fn a_report_is_kept_only_for_the_run_it_was_made_of() {
        let scratch = Scratch::new();
        let staging = Staging::start(scratch.path().join("imports")).unwrap();
        staging
            .stage(run(), 0, 1, READER, &[stream("Low Tide")], NOW)
            .unwrap();
        let (_, begun_at) = staging.streams(run(), NOW).unwrap().unwrap();
        assert!(staging.streams(run(), NOW + KEEP_MS + 1).unwrap().is_none());
        // Swept, and staged again under the same ID a day later: a report
        // of the first is not the second's.
        staging.sweep(NOW + KEEP_MS + 1);
        staging
            .stage(
                run(),
                0,
                1,
                READER,
                &[stream("Low Tide")],
                NOW + KEEP_MS + 2,
            )
            .unwrap();
        let report = report();
        assert!(!staging.save_report(run(), begun_at, &report).unwrap());
        let later = NOW + KEEP_MS + 2;
        assert!(staging.report(run()).unwrap().is_none());
        let (_, begun_again) = staging.streams(run(), later).unwrap().unwrap();
        assert!(staging.save_report(run(), begun_again, &report).unwrap());
        assert!(staging.report(run()).unwrap().is_some());
        // An apply's report is kept apart from the dry run's.
        assert!(staging.applied_report(run()).unwrap().is_none());
        assert!(staging.save_applied(run(), begun_again, &report).unwrap());
        assert_eq!(staging.applied_report(run()).unwrap(), Some(report));
    }

    fn report() -> ImportReport {
        ImportReport {
            made_at_ms: NOW,
            grouper_version: 1,
            play_rule_version: 1,
            streams: 1,
            events: 1,
            respelled: 0,
            scrobbles: 0,
            scrobbles_excluded: 0,
            scrobbles_echoes: 0,
            tiers: Vec::new(),
            years: Vec::new(),
            offline: 0,
            offline_timestamped: 0,
            offline_seconds: 0,
            offline_milliseconds: 0,
            paused: 0,
            problems: Vec::new(),
            samples: Vec::new(),
        }
    }

    #[test]
    fn report_with_unknown_word_is_not_kept_but_read_as_stored() {
        let scratch = Scratch::new();
        let staging = Staging::start(scratch.path().join("imports")).unwrap();
        staging
            .stage(run(), 0, 1, READER, &[stream("Low Tide")], NOW)
            .unwrap();
        let (_, begun_at) = staging.streams(run(), NOW).unwrap().unwrap();
        let tier = |tier| TierJoins {
            tier,
            joined: 1,
            second: 0,
        };
        let sample = |tier| JoinSample {
            tier,
            second: false,
            stream_artist: "Invented Artist".to_owned(),
            stream_title: "Low Tide".to_owned(),
            scrobble_artist: "Invented Artist".to_owned(),
            scrobble_title: "Low Tide".to_owned(),
            from_start_ms: 0,
            played_ms: 1_000,
        };
        let known = ImportReport {
            problems: vec![ImportProblem::NoTimeZone],
            tiers: vec![tier(StreamTier::Start)],
            samples: vec![sample(StreamTier::Start)],
            ..report()
        };
        assert!(super::known(&known));
        let unknown = [
            ImportReport {
                problems: vec![ImportProblem::parse("no_passport")],
                ..known.clone()
            },
            ImportReport {
                tiers: vec![tier(StreamTier::parse("d"))],
                ..known.clone()
            },
            ImportReport {
                samples: vec![sample(StreamTier::parse("d"))],
                ..known.clone()
            },
        ];
        for unknown in &unknown {
            assert!(!super::known(unknown));
            assert!(staging.save_report(run(), begun_at, unknown).is_err());
            assert!(staging.save_applied(run(), begun_at, unknown).is_err());
        }
        assert!(staging.report(run()).unwrap().is_none());
        assert!(staging.applied_report(run()).unwrap().is_none());
        for kept in unknown {
            for name in ["report.json", "applied.json"] {
                write_json(&staging.run_dir(run()).join(name), &kept).unwrap();
            }
            assert_eq!(staging.report(run()).unwrap().as_ref(), Some(&kept));
            assert_eq!(staging.applied_report(run()).unwrap(), Some(kept));
        }
    }

    #[test]
    fn a_run_is_gone_after_a_day_and_after_a_start() {
        let scratch = Scratch::new();
        let folder = scratch.path().join("imports");
        let staging = Staging::start(folder.clone()).unwrap();
        staging
            .stage(run(), 0, 1, READER, &[stream("Low Tide")], NOW)
            .unwrap();
        assert!(staging.run(run(), NOW + KEEP_MS).unwrap().is_some());
        assert!(staging.run(run(), NOW + KEEP_MS + 1).unwrap().is_none());
        // Staging another run a day later sweeps it away.
        let other = Id::from_bytes([2; 16]);
        staging
            .stage(
                other,
                0,
                1,
                READER,
                &[stream("Low Tide")],
                NOW + KEEP_MS + 1,
            )
            .unwrap();
        assert!(!folder.join(run().to_string()).exists());
        let staging = Staging::start(folder.clone()).unwrap();
        assert!(staging.run(other, NOW + KEEP_MS + 1).unwrap().is_none());
        assert!(!folder.exists());
    }

    /// Nothing staged is flushed, so none of it may be believed after a power loss.
    #[test]
    fn torn_piece_is_never_read_as_whole_and_start_removes_it_or_fails() {
        let scratch = Scratch::new();
        let folder = scratch.path().join("imports");
        let staging = Staging::start(folder.clone()).unwrap();
        let streams = [stream("Low Tide"), stream("High Tide")];
        staging.stage(run(), 0, 1, READER, &streams, NOW).unwrap();
        let file = folder.join(run().to_string()).join("piece-0.json");
        let whole = std::fs::read(&file).unwrap();
        for end in 0..whole.len() {
            let mut torn = whole[..end].to_vec();
            std::fs::write(&file, &torn).unwrap();
            assert!(staging.streams(run(), NOW).is_err(), "cut at {end}");
            torn.resize(whole.len(), 0);
            std::fs::write(&file, &torn).unwrap();
            assert!(staging.streams(run(), NOW).is_err(), "zeroes from {end}");
        }
        // One that can be read, and has lost a stream.
        std::fs::write(&file, serde_json::to_vec(&streams[..1]).unwrap()).unwrap();
        assert!(staging.streams(run(), NOW).unwrap().is_none());
        assert!(staging.whole(run(), NOW).unwrap().is_none());
        Staging::start(folder.clone()).unwrap();
        assert!(!folder.exists());
        // What cannot be removed as a folder stands for any removal that fails.
        std::fs::write(&folder, "").unwrap();
        assert!(Staging::start(folder).is_err());
    }
}
