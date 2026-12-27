//! What the jobs that ask online services in the background share: how one
//! is started, handed over by the worker of `jobs.rs`, stopped and ended. A
//! job of theirs is carried by the async task that knows what is to be asked,
//! so that a scan never waits for a service. See "The background job" in
//! docs/internals/identification.md.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_engine::{
    Command, Error, Fingerprint, Id, Job, JobCancel, JobState, JobStop, LibraryStore, NewJob,
    Progress, ServerStore,
};
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{error, info, warn};

use crate::dispatch::{Core, lock, stopped};

/// How long after a job began or ended the task looks again, while something
/// is left to ask. The client has tried each lookup a few times by then,
/// so what is left is an outage or a lost connection, which last from minutes
/// to hours. Each time costs one read of the library, and
/// up to five unsuccessful lookups when nothing has changed.
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// How many lookups in a row may get no usable answer before a job ends: a
/// service that is down gives none to any. There is no usable answer when the
/// service cannot be reached, refuses or does not reply in time, once the
/// client has tried as often as it does, or when its reply cannot be read or
/// contradicts itself. That it has no such disc or release is an answer.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
pub(crate) const UNANSWERED_IN_A_ROW: u32 = 5;

/// How long until the end of a job is written again, where that failed.
const WRITE_AGAIN_AFTER: Duration = Duration::from_secs(60);

/// How often it looks for what sends no signal: a job asked to stop, and a
/// scan or a projection that has ended.
pub(crate) const LOOK_EVERY: Duration = Duration::from_millis(200);

/// Which job there is one of at a time.
const DEDUPE_KEY: &str = "library";

/// What a task that asks services does, besides a job. That is in the table of
/// jobs from when it is queued.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doing {
    /// It waits for something to change.
    #[default]
    Nothing,
    /// It tries again what failed, with no job.
    Asking,
    /// It asks again by itself then.
    WaitingUntil(Instant),
}

impl From<Option<Instant>> for Doing {
    fn from(asks_at: Option<Instant>) -> Self {
        asks_at.map_or(Self::Nothing, Self::WaitingUntil)
    }
}

/// Wakes a task that asks services, and hands it the jobs that the worker
/// claims for it.
#[derive(Debug, Default)]
pub(crate) struct Handover {
    pub(crate) wake: Notify,
    doing: Mutex<Doing>,
    /// The job the worker claimed, until the task takes it.
    claimed: Mutex<Option<(Job, Arc<AtomicBool>)>>,
}

impl Handover {
    /// Hands over a job that the worker claimed.
    pub(crate) fn claim(&self, job: Job, shutdown: &Arc<AtomicBool>) {
        *lock(&self.claimed) = Some((job, Arc::clone(shutdown)));
        self.wake.notify_one();
    }

    /// The job that was claimed, if there is one to carry.
    pub(crate) fn take(&self) -> Option<(Job, Arc<AtomicBool>)> {
        lock(&self.claimed).take()
    }

    pub(crate) fn doing(&self) -> Doing {
        *lock(&self.doing)
    }

    /// Notes what the task does from now on, and tells clients of a change.
    pub(crate) fn does(&self, core: &Core, doing: impl Into<Doing>) {
        let doing = doing.into();
        let before = std::mem::replace(&mut *lock(&self.doing), doing);
        if before != doing {
            core.lookups_changed();
        }
    }

    /// Notes what the task does once the job that it has now is over. Clients
    /// are told by [`finish`], as the job hides it until then.
    pub(crate) fn does_after_job(&self, doing: impl Into<Doing>) {
        *lock(&self.doing) = doing.into();
    }
}

/// Whether a job of this kind is queued or running.
pub(crate) fn has_job(server: &ServerStore, kind: &str) -> Result<bool, Error> {
    Ok(server.active_job(kind, DEDUPE_KEY)?.is_some())
}

/// Queues a job of this kind, unless one is queued or running.
pub(crate) fn start_job(core: &Core, kind: &'static str) -> Result<(), Error> {
    let started = core.with_stores(|stores| {
        let command = Command {
            id: core.new_id()?,
            fingerprint: Fingerprint::of(kind, &[]),
        };
        let new = NewJob {
            kind,
            dedupe_key: DEDUPE_KEY.to_owned(),
            target: core.server_id(),
            target_kind: "server",
            params_json: "{}".to_owned(),
            session: None,
        };
        let (job, created) = stores.server().start_job(command, kind, new)?;
        if created {
            core.publish_stored_job(stores, &job);
        }
        Ok::<_, Error>(created)
    });
    if started.transpose()? == Some(true) {
        core.lookups_changed();
    }
    core.jobs().wake();
    Ok(())
}

/// How a job ended.
#[derive(Debug)]
pub(crate) enum End {
    /// Every release was tried.
    Done,
    /// It has no job, and something was decided by an answer.
    Answered,
    /// It has no job, and there is new work, which is for one.
    Overtaken,
    /// It was asked to stop, or this run asks no service.
    Cancelled,
    /// The server is stopping. The next run takes the job up again.
    Stopping,
    /// It could not go on.
    Failed(String),
}

impl From<JobStop> for End {
    fn from(stop: JobStop) -> Self {
        match stop {
            JobStop::Cancelled => Self::Cancelled,
            JobStop::Shutdown => Self::Stopping,
        }
    }
}

/// What a use of the stores gave, or how it ends the job. They are closed
/// once the server is stopping.
pub(crate) fn ended_by<T>(done: Option<Result<T, Error>>) -> Result<T, End> {
    match done {
        Some(Ok(done)) => Ok(done),
        Some(Err(Error::JobStopped(stop))) => Err(stop.into()),
        Some(Err(failed)) => Err(End::Failed(failed.to_string())),
        None => Err(End::Stopping),
    }
}

/// What stops a claimed job, or nothing when the server is stopping.
pub(crate) async fn cancel_of(
    core: &Arc<Core>,
    job: i64,
    shutdown: Arc<AtomicBool>,
) -> Option<Result<JobCancel, Error>> {
    core.run_in_flight(move |core| crate::jobs::cancel_handle(core, job, &shutdown))
        .await
        .flatten()
}

/// Runs what a job does in a task of its own, so that one that panics ends as
/// failed and the next one runs.
pub(crate) async fn carried<T: Send + 'static>(
    work: impl Future<Output = (End, T)> + Send + 'static,
) -> (End, Option<T>) {
    let mut running = JoinSet::new();
    running.spawn(work);
    match running.join_next().await {
        Some(Ok((end, left))) => (end, Some(left)),
        Some(Err(failed)) => (End::Failed(failed.to_string()), None),
        None => (End::Stopping, None),
    }
}

/// Writes how a job ended, with what it could not look up and why, by the
/// names in its list. One that the server's stop cut off stays as it is.
pub(crate) async fn finish(
    core: &Arc<Core>,
    (row, job_id): (i64, Id),
    end: End,
    unanswered: Vec<(String, &'static str, String)>,
) {
    let (job_state, why) = match end {
        End::Stopping => return,
        // Only what has no job ends as the last two.
        End::Done | End::Answered | End::Overtaken => (JobState::Succeeded, None),
        End::Cancelled => (JobState::Canceled, None),
        End::Failed(why) => {
            warn!(job_id = %job_id, error = %why, "albums could not all be looked up");
            (JobState::Failed, Some(why))
        }
    };
    write_end(core, job_id, move |server| {
        server.add_job_items(row, unanswered.clone())?;
        Ok(None)
    })
    .await;
    write_end(core, job_id, move |server| {
        server.finish_job(row, job_state, why.clone()).map(Some)
    })
    .await;
    core.lookups_changed();
}

/// Writes part of a job's end, again and again until it is written or the
/// server stops: nothing else ends a job that this task claimed, and while it
/// runs no other can start.
async fn write_end(
    core: &Arc<Core>,
    job_id: Id,
    write: impl Fn(&ServerStore) -> Result<Option<Job>, Error> + Clone + Send + 'static,
) {
    let mut stop = core.shutdown_signal();
    loop {
        let write = write.clone();
        let written = core.run_in_flight(move |core| {
            core.with_stores(|stores| {
                let ended = write(stores.server())?;
                if let Some(job) = &ended {
                    core.publish_stored_job(stores, job);
                }
                Ok::<_, Error>(ended)
            })
        });
        match written.await.flatten() {
            Some(Ok(Some(job))) => {
                info!(job_id = %job_id, state = job.state.as_str(), "a job ended");
                return;
            }
            Some(Ok(None)) => return,
            Some(Err(failed)) => {
                error!(job_id = %job_id, error = %failed, "a job's end could not be saved yet");
            }
            // It panicked, or the stores are closed as the server stops.
            None => {}
        }
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            () = tokio::time::sleep(WRITE_AGAIN_AFTER) => {}
        }
    }
}

/// A job under way, or a try without one.
pub(crate) struct Running {
    pub(crate) core: Arc<Core>,
    /// Its row, and what stops it. There is none where something that failed is
    /// only tried again, which nobody is shown.
    pub(crate) job: Option<(i64, JobCancel)>,
    pub(crate) progress: Progress,
}

impl Running {
    pub(crate) async fn save_progress(&self) -> Result<(), End> {
        let Some((job, _)) = self.job else {
            return Ok(());
        };
        let progress = self.progress.clone();
        let saved = self
            .core
            .run_in_flight(move |core| {
                core.with_stores(|stores| {
                    let job = stores.server().save_progress(job, progress)?;
                    core.publish_stored_job(stores, &job);
                    Ok(())
                })
            })
            .await;
        ended_by(saved.flatten())
    }

    /// Runs `work` on the library, off the async workers.
    pub(crate) async fn library<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Core, &LibraryStore) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, End> {
        let done = self
            .core
            .run_in_flight(move |core| core.with_library(|_, library| work(core, library)));
        ended_by(done.await.flatten())
    }

    /// How this ends if the job is asked to stop, or the server is.
    pub(crate) fn is_stopped(&self) -> Option<End> {
        let job = self.job.as_ref().and_then(|(_, cancel)| cancel.stopped());
        let is_stopping = *self.core.shutdown_signal().borrow();
        job.map(End::from)
            .or_else(|| is_stopping.then_some(End::Stopping))
    }

    /// Resolves once it is to stop.
    pub(crate) async fn stopped(&self) -> End {
        let mut stop = self.core.shutdown_signal();
        loop {
            if let Some(end) = self.is_stopped() {
                return end;
            }
            tokio::select! {
                biased;
                () = stopped(&mut stop) => return End::Stopping,
                () = tokio::time::sleep(LOOK_EVERY) => {}
            }
        }
    }
}
