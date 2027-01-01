//! The worker that runs jobs: one thread that claims a queued job under
//! this run's boot ID and carries it a step at a time. See "Jobs and
//! outbox" in docs/internals/server.md.
//!
//! A job never depends on a connected client. The worker holds a database
//! only for the half of a step that writes, so a stop waits for no more
//! than the file in hand, and a job that was stopped is taken up again by
//! the next run from what it had committed.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ritornel_contract::Id;
use ritornel_engine::{
    Client, Error, JobCancel, JobState, JobStop, Progress, ScanRun, ScanSettings, SubjectKind,
};
use serde::{Deserialize, Serialize};
use tracing::{error, info};

use crate::dispatch::{Core, ENCODE_JOB, PRUNE_JOB};

/// How often a job's counters are saved, and sent to subscribers, while it
/// reads files. Each step's end is saved and sent as well.
pub(crate) const SAVE_EVERY: Duration = Duration::from_secs(1);

/// The jobs that a server before this one made of its own lookups. One that it left is
/// ended, as what it was to look up is worked out from the library now.
const AUTOMATIC_LOOKUPS: [&str; 2] = ["identify", "credits"];

/// How this run does its jobs.
#[derive(Debug, Clone, Default)]
pub struct Run {
    /// The devices to probe by their descriptions, besides those a hub on the private network
    /// finds. With none of either, as in most tests, nothing is discovered.
    pub external_players: Option<Vec<url::Url>>,
    pub transcode: crate::TranscodeConfig,
    /// What names this run of the server on every job it claims. A job
    /// claimed under another is one a dead run left.
    pub boot_id: Option<Id>,
    /// How a scan runs.
    pub scan: ScanSettings,
    /// How this run plays.
    pub playback: crate::playback::PlaybackRun,
    /// How this run reaches Last.fm.
    pub lastfm: crate::lastfm::LastfmRun,
    /// The MusicBrainz server this run asks, by its settings.
    pub musicbrainz: crate::MusicBrainzServer,
    /// How this run reaches Discogs.
    pub discogs: crate::DiscogsRun,
    /// Whether and how this run watches the hub's folders.
    pub watch: crate::watch::WatchRun,
    /// The folder backups are written to, outside the data directory.
    /// With none there is no backup, and a database is migrated with a
    /// copy kept in the data directory's `backups/` as its way back.
    pub backup_dir: Option<std::path::PathBuf>,
    /// The computer's name, which a server still called by the default
    /// name takes. `serve` reads it; a server in a test keeps the default.
    pub computer_name: Option<String>,
    /// What the server is called by its settings, which replaces the stored
    /// name at every start. With none, the stored name stands, or the
    /// computer's in place of the default.
    pub name: Option<String>,
    /// The most a satellite's cache of masters pulled from its hub holds,
    /// in bytes, by the `cache_budget` setting. With none it is 2 GiB.
    pub cache_bytes: Option<u64>,
    /// What this run may ask online services, by its settings.
    pub lookups: crate::Lookups,
    /// How this run identifies its library's albums, by its settings.
    pub identification: crate::Identification,
    /// How this run looks for pictures, by its settings.
    pub artwork: crate::ArtworkRun,
    /// What it asks for pictures of artists with.
    pub artist_keys: crate::ArtistKeys,
    /// The credentials of providers that its environment has.
    pub credential_variables: crate::CredentialVariables,
    /// For the tests alone: how long the audio route waits before each
    /// chunk of a master it sends, so that a satellite's pull can be held
    /// open.
    #[cfg(any(test, feature = "test-hooks"))]
    pub audio_pace: Option<std::time::Duration>,
    /// The level this run logs at, which `serve` has set up already. With
    /// none it is `info`. `server.settings` reports it.
    pub log_level: Option<tracing::Level>,
    /// Where `serve` was given each setting: the flag, the environment or
    /// `config.toml`. `server.settings` reports it. A value given here with
    /// no origin, as by a test, is reported as the default.
    pub origins: crate::Origins,
    /// Whether this run asks the system to keep the machine awake when its
    /// wake setting says to. `serve` does. A server in a test does not, so
    /// that a test neither changes the machine's power settings nor starts
    /// a helper process, which holds a copy of every open file for an
    /// instant, another server's lock among them.
    pub keep_awake: bool,
    /// How this run reaches the players and folders the library is synced to.
    #[cfg(feature = "portable-sync")]
    pub devices: crate::devices::DevicesRun,
}

/// The running worker.
#[derive(Debug)]
pub(crate) struct Worker {
    core: Arc<Core>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Starts the worker for the run `boot`.
    pub(crate) fn start(core: Arc<Core>, boot: Id, scan: ScanSettings) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (core, stop) = (Arc::clone(&core), Arc::clone(&stop));
            std::thread::Builder::new()
                .name("ritornel-jobs".to_owned())
                .spawn(move || work(&core, boot, scan, &stop))?
        };
        // Whatever the last run left is waiting.
        core.jobs().wake();
        Ok(Self {
            core,
            stop,
            thread: Some(thread),
        })
    }

    /// Stops the worker and waits for it: it ends after the file it is
    /// reading, or the write it is making.
    pub(crate) fn stop(mut self) {
        self.signal();
        if let Some(thread) = self.thread.take() {
            // A job that panicked was caught, and the log has it.
            let _ = thread.join();
        }
    }

    fn signal(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.core.jobs().wake();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // A server that is dropped and was never stopped: the thread is
        // told, and not waited for.
        self.signal();
    }
}

fn work(core: &Arc<Core>, boot: Id, scan: ScanSettings, stop: &Arc<AtomicBool>) {
    loop {
        core.jobs().wait_forever();
        while !stop.load(Ordering::SeqCst) {
            // Not while an answer is between its check that no scan runs
            // and its write: the gate is taken inside the stores' lock, in
            // the order an answer takes the two.
            let claimed = core.with_stores(|stores| {
                let _answering = core
                    .answering
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                stores.server().claim_job(boot)
            });
            match claimed {
                Some(Ok(Some(job))) => {
                    if job.kind == "scan"
                        && let Some(watching) = core.watching()
                    {
                        watching.scan_claimed(job.public_id, watching.mono_ms());
                    }
                    caught(core, job, |job| run(core, job, scan, stop));
                }
                Some(Ok(None)) => break,
                Some(Err(failed)) => {
                    error!(error = %failed, "no job could be claimed");
                    break;
                }
                // The databases are closed: the server is stopping.
                None => return,
            }
        }
        if stop.load(Ordering::SeqCst) {
            return;
        }
    }
}

/// Runs `body` on a claimed job, and ends the job as failed if it panics,
/// as a reader may on a file it cannot make sense of. The worker lives on
/// to run the jobs after it, and the job is not left running for ever.
pub(crate) fn caught(
    core: &Core,
    job: ritornel_engine::Job,
    body: impl FnOnce(ritornel_engine::Job),
) {
    let job_key = (job.id, job.public_id);
    let Err(panicked) = std::panic::catch_unwind(AssertUnwindSafe(|| body(job))) else {
        return;
    };
    let why = panicked
        .downcast_ref::<&str>()
        .map(|why| (*why).to_owned())
        .or_else(|| panicked.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no reason given".to_owned());
    let failure = format!("the job stopped on an error it did not expect: {why}");
    error!(job_id = %job_key.1, error = %failure, "a job panicked");
    finish(core, job_key, JobState::Failed, Some(failure));
    // Changes that waited for this job to end may go now.
    core.wake_watch();
    core.wake_search_warm();
}

/// Ends a job that this run claimed, by its row and its ID.
pub(crate) fn finish(
    core: &Core,
    (row, job_id): (i64, Id),
    state: JobState,
    failure: Option<String>,
) {
    let ended = until_saved(core, job_id, "a job's end", || {
        core.with_stores(|stores| stores.server().finish_job(row, state, failure.clone()))
    });
    if let Some(job) = ended {
        info!(job_id = %job_id, state = job.state.as_str(), "a job ended");
        core.publish_job(&job);
    }
}

/// How long until an end that could not be saved is written again.
const WRITE_AGAIN_AFTER: Duration = Duration::from_secs(1);

/// Writes the end of a job or of its run, again and again until it is saved
/// or the server stops: nothing else ends what this run claimed, and until
/// it has ended no other like it can start. `what` it is goes in the log.
/// `None` where it was not saved, or had ended already.
pub(crate) fn until_saved<T>(
    core: &Core,
    job_id: Id,
    what: &str,
    write: impl Fn() -> Option<Result<T, Error>>,
) -> Option<T> {
    let mut is_logged = false;
    loop {
        match write()? {
            Ok(saved) => return Some(saved),
            Err(Error::Invalid(_)) => return None,
            Err(failed) if !is_logged => {
                error!(job_id = %job_id, error = %failed, "{what} could not be saved yet");
                is_logged = true;
            }
            Err(_) => {}
        }
        if !core.is_stopping() {
            std::thread::sleep(WRITE_AGAIN_AFTER);
        }
        // What a stop leaves is the next run's, which may have begun by now
        // where this server was only dropped.
        if core.is_stopping() {
            return None;
        }
    }
}

/// Carries one claimed job to its end, or until the server stops.
fn run(
    core: &Arc<Core>,
    job: ritornel_engine::Job,
    settings: ScanSettings,
    shutdown: &Arc<AtomicBool>,
) {
    #[cfg(feature = "portable-sync")]
    if job.kind == crate::devices::JOB {
        // It goes on on a thread of its own, and this one takes the next.
        return crate::devices::start_run(core, job, shutdown);
    }
    if AUTOMATIC_LOOKUPS.contains(&job.kind.as_str()) {
        return finish(core, (job.id, job.public_id), JobState::Canceled, None);
    }
    if matches!(job.kind.as_str(), ENCODE_JOB | PRUNE_JOB) {
        return core.run_transcode(job, shutdown);
    }
    if job.kind == crate::lastfm::SYNC_JOB {
        return sync(core, job, shutdown);
    }
    if job.kind == crate::imports::DRY_RUN_JOB {
        return crate::imports::run_dry_run(core, job, shutdown);
    }
    if job.kind == crate::imports::APPLY_JOB {
        return crate::imports::run_apply(core, job, shutdown);
    }
    if job.kind == crate::imports::UNDO_JOB {
        return crate::imports::run_undo(core, job, shutdown);
    }
    scan(core, job, settings, shutdown);
}

/// Carries a claimed sync of a Last.fm history on.
#[cfg(feature = "lastfm")]
fn sync(core: &Core, job: ritornel_engine::Job, shutdown: &Arc<AtomicBool>) {
    let Some(runtime) = core.runtime() else {
        let why = "this server cannot reach the network".to_owned();
        return finish(core, (job.id, job.public_id), JobState::Failed, Some(why));
    };
    runtime.block_on(crate::lastfm::run_sync(core, job, shutdown));
}

/// A sync of a Last.fm history, on a server built without Last.fm: it
/// fails, and says why.
#[cfg(not(feature = "lastfm"))]
fn sync(core: &Core, job: ritornel_engine::Job, _shutdown: &Arc<AtomicBool>) {
    let why = "this server was built without Last.fm".to_owned();
    finish(core, (job.id, job.public_id), JobState::Failed, Some(why));
}

/// Opens a live cancel/shutdown handle for `job`.
pub(crate) fn cancel_handle(
    core: &Core,
    job: i64,
    shutdown: &Arc<AtomicBool>,
) -> Option<Result<JobCancel, Error>> {
    core.with_stores(|stores| stores.server().job_cancel(job, Arc::clone(shutdown)))
}

/// Carries one claimed scan to its end, or until the server stops.
fn scan(
    core: &Core,
    job: ritornel_engine::Job,
    settings: ScanSettings,
    shutdown: &Arc<AtomicBool>,
) {
    scan_with(core, job, settings, shutdown, |_| {});
}

fn scan_with(
    core: &Core,
    job: ritornel_engine::Job,
    settings: ScanSettings,
    shutdown: &Arc<AtomicBool>,
    mut before_commit: impl FnMut(&ScanRun),
) {
    let (row, job_id) = (job.id, job.public_id);
    let _scanning = core.enter_scan();
    #[cfg(feature = "portable-sync")]
    let is_awaited = core.awaits_first_scan();
    info!(job_id = %job_id, kind = %job.kind, step = job.step, "a job is claimed");
    let finish = |state, failure| {
        finish(core, (row, job_id), state, failure);
        // No device was synced by itself before.
        #[cfg(feature = "portable-sync")]
        if is_awaited && state == JobState::Succeeded {
            core.synced().lines().library_changed();
        }
        // Changes that waited for this scan to end may go now.
        core.wake_watch();
        core.wake_search_warm();
    };
    let cancel = match cancel_handle(core, row, shutdown) {
        Some(Ok(cancel)) => cancel,
        Some(Err(failed)) => return finish(JobState::Failed, Some(failed.to_string())),
        None => return,
    };
    match cancel.stopped() {
        Some(JobStop::Cancelled) => return finish(JobState::Canceled, None),
        Some(JobStop::Shutdown) => return,
        None => {}
    }
    let opened = core.with_library(|server, library| {
        ScanRun::open(job, server, library, settings).map(|run| run.with_cancel(cancel.clone()))
    });
    let mut scan = match opened {
        Some(Ok(scan)) => scan,
        Some(Err(failed)) => return finish(JobState::Failed, Some(failed.to_string())),
        None => return,
    };
    let mut saved = Instant::now();
    loop {
        match cancel.stopped() {
            Some(JobStop::Cancelled) => return finish(JobState::Canceled, None),
            Some(JobStop::Shutdown) => {
                // The job stays claimed by this run, and the next run takes it
                // back from what it has committed.
                return;
            }
            None => {}
        }
        // Reading files: no database is held. The counters are saved, and
        // sent to subscribers, about once a second.
        let mut tick = |progress: Progress| {
            let now = Instant::now();
            if now.duration_since(saved) >= SAVE_EVERY {
                saved = now;
                if let Some(Ok(job)) =
                    core.with_stores(|stores| stores.server().save_progress(row, progress))
                {
                    core.publish_job(&job);
                }
            }
        };
        match scan.prepare(shutdown, &mut tick) {
            Ok(true) => {}
            Ok(false) => {
                if cancel.stopped() == Some(JobStop::Cancelled) {
                    finish(JobState::Canceled, None);
                }
                return;
            }
            Err(failed) => {
                return match cancel.stopped() {
                    Some(JobStop::Cancelled) => finish(JobState::Canceled, None),
                    Some(JobStop::Shutdown) => {}
                    None => finish(JobState::Failed, Some(failed.to_string())),
                };
            }
        }
        before_commit(&scan);
        // Hold the paired lock across the database half of each step so an
        // online backup never snapshots `server.db` (job creation, walk totals,
        // failed-file rows, or replaced-file verdicts) behind `library.db`.
        // File walking and audio reads already ran outside it in `prepare`.
        let step = core.writing_both(|server, library| {
            let finished = scan.commit(library)?;
            server.add_job_items(row, scan.take_items())?;
            Ok::<_, Error>((finished, scan.save_progress(server)?))
        });
        let (finished, job) = match step {
            Some(Ok(step)) => step,
            Some(Err(Error::JobStopped(JobStop::Cancelled))) => {
                return finish(JobState::Canceled, None);
            }
            Some(Err(Error::JobStopped(JobStop::Shutdown))) => return,
            // A crash test asked for the server to die here, between a
            // step's commit and its checkpoint. Only a build with fail points
            // can be asked; in any other this is a failure like the rest.
            #[cfg(any(test, feature = "test-hooks"))]
            Some(Err(Error::FailPoint)) => crate::fail_point(),
            Some(Err(failed)) => return finish(JobState::Failed, Some(failed.to_string())),
            None => return,
        };
        core.publish_job(&job);
        saved = Instant::now();
        if job.cancel_requested || cancel.stopped() == Some(JobStop::Cancelled) {
            // Committed steps stay.
            return finish(JobState::Canceled, None);
        }
        if finished.is_some() {
            let recheck =
                |library: &_| crate::server::recheck_plays(library, || core.is_stopping());
            if cancel.stopped().is_none()
                && let Some(Err(failed)) = core.with_library(|_, library| recheck(library))
            {
                error!(job_id = %job_id, error = %failed, "the plays could not be checked");
            }
            return finish(JobState::Succeeded, None);
        }
    }
}

/// Who asked for a job, as its params keep it, so that what the worker
/// writes for it is attributed to them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AskedBy {
    #[serde(default)]
    session: Option<Id>,
    #[serde(default)]
    session_kind: Option<SubjectKind>,
}

impl AskedBy {
    /// The client that asked: `None` for a job the server started itself.
    pub(crate) fn client(self) -> Option<Client> {
        self.session
            .zip(self.session_kind)
            .map(|(session, kind)| Client { session, kind })
    }
}

impl From<Option<Client>> for AskedBy {
    fn from(client: Option<Client>) -> Self {
        Self {
            session: client.map(|client| client.session),
            session_kind: client.map(|client| client.kind),
        }
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::CommandId;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use ritornel_contract::{
        CONTRACT_VERSION, ErrorReason, Frame, Id, ReleaseId, Request, RequestId, RpcError,
    };
    use ritornel_engine::{JobState, ScanSettings};
    use serde_json::{Value, json};

    use super::scan_with;
    use crate::dispatch::Core;
    use crate::session::{Session, SessionGrant};

    fn ask(core: &Core, session: &Session, method: &str, params: Value) -> Result<Value, RpcError> {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = core.dispatch(session, request) else {
            panic!("a request gets a response");
        };
        response.outcome
    }

    fn call(core: &Core, session: &Session, method: &str, params: Value) -> Value {
        ask(core, session, method, params).unwrap()
    }

    fn id(byte: u8) -> Id {
        Id::from_bytes([byte; 16])
    }

    fn start_scan(core: &Core, root: &std::path::Path) -> (Arc<Session>, String) {
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        call(
            core,
            &session,
            "server.hello",
            json!({
                "name": "test",
                "kind": "cli",
                "version": "1",
                "contractVersion": CONTRACT_VERSION,
                "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
            }),
        );
        call(
            core,
            &session,
            "library.create",
            json!({ "commandId": CommandId::from(id(1)) }),
        );
        let added = call(
            core,
            &session,
            "sources.add",
            json!({
                "commandId": CommandId::from(id(2)),
                "name": "main",
                "path": root.to_str().unwrap(),
            }),
        );
        let source_id = added["source"]["sourceId"].as_str().unwrap();
        let started = call(
            core,
            &session,
            "library.scan",
            json!({ "commandId": CommandId::from(id(3)), "sourceId": source_id }),
        );
        let job_id = started["job"]["jobId"].as_str().unwrap().to_owned();
        (session, job_id)
    }

    #[test]
    fn edits_wait_for_the_first_scan_alone() {
        let (core, scratch) = crate::testing::core();
        let root = scratch.path().join("music");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("track.flac"), b"not real audio").unwrap();
        let (session, _) = start_scan(&core, &root);
        // No such album: an edit that is let through finds none.
        let is_refused = |byte| {
            let edit = json!({
                "commandId": CommandId::from(id(byte)),
                "target": { "type": "release", "releaseId": ReleaseId::from(id(0x77)) },
                "field": "album",
                "value": "Edited",
            });
            let refused = ask(&core, &session, "library.editMetadata", edit).unwrap_err();
            refused.reason() == Some(ErrorReason::ScanRunning)
        };
        let scan = |boot, command: u8| {
            let claimed = core.with_stores(|stores| stores.server().claim_job(id(boot)).unwrap());
            let mut refused = Vec::new();
            let stop = Arc::new(AtomicBool::new(false));
            let settings = ScanSettings::default();
            scan_with(&core, claimed.flatten().unwrap(), settings, &stop, |_| {
                refused.push(is_refused(command));
            });
            refused
        };
        assert!(scan(0xb0, 0x40).into_iter().all(|refused| refused));
        assert!(!is_refused(0x41));
        let sources = call(&core, &session, "sources.list", json!({}));
        let again = json!({
            "commandId": CommandId::from(id(0x42)),
            "sourceId": sources["sources"][0]["sourceId"],
        });
        call(&core, &session, "library.scan", again);
        assert!(!scan(0xb1, 0x43).into_iter().any(|refused| refused));
    }

    /// `library.coverage` is provisional until then, and nothing else tells.
    #[test]
    fn scan_that_changes_nothing_has_coverage_read_again() {
        let (core, scratch) = crate::testing::core();
        let root = scratch.path().join("music");
        std::fs::create_dir_all(&root).unwrap();
        let (session, _) = start_scan(&core, &root);
        let is_provisional =
            || call(&core, &session, "library.coverage", json!({}))["provisional"] == true;
        let claimed = core.with_stores(|stores| stores.server().claim_job(id(5)).unwrap());
        core.provider_hints().take_owed();
        assert!(is_provisional());
        let stop = Arc::new(AtomicBool::new(false));
        scan_with(
            &core,
            claimed.flatten().unwrap(),
            ScanSettings::default(),
            &stop,
            |_| {},
        );
        assert!(!is_provisional());
        assert!(core.provider_hints().take_owed());
    }

    /// A rebuild of the plays can take minutes, which a stop would wait for.
    #[test]
    fn plays_are_not_checked_once_the_server_stops() {
        let (core, scratch) = crate::testing::core();
        let root = scratch.path().join("music");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::copy("../../fixtures/audio/a.flac", root.join("a.flac")).unwrap();
        let (session, _) = start_scan(&core, &root);
        // Runs the scan that is queued, and has the server begin to stop as its
        // step `stop_at` commits. The worker is told of that later, so that a scan
        // may still end. It returns how many steps it had.
        let run = |stop_at: usize| {
            let claimed = core.with_stores(|stores| stores.server().claim_job(id(5)).unwrap());
            let claimed = claimed.flatten().unwrap();
            let (row, mut steps) = (claimed.public_id, 0);
            let worker = Arc::new(AtomicBool::new(false));
            let settings = ScanSettings::default();
            scan_with(&core, claimed, settings, &worker, |_| {
                steps += 1;
                if steps == stop_at {
                    core.begin_shutdown();
                }
            });
            let ended = core.with_stores(|stores| stores.server().job(row).unwrap());
            assert_eq!(ended.flatten().unwrap().state, JobState::Succeeded);
            steps
        };
        let scan_again = |command: u8| {
            let sources = call(&core, &session, "sources.list", json!({}));
            let source = &sources["sources"][0]["sourceId"];
            let params = json!({ "commandId": CommandId::from(id(command)), "sourceId": source });
            call(&core, &session, "library.scan", params);
        };
        // A play of another rule, which a rebuild drops: nothing was heard.
        let add_stale_play = || {
            let request = ritornel_engine::WriteRequest {
                method: "test.stale_play",
                command: None,
                client: None,
            }
            .scoped(
                ritornel_store::WriteScope::NonCatalog,
                ritornel_store::InvalidationSet::NONE,
            );
            let insert = "INSERT INTO play_event
                (public_uuid, listener_id, source_item_id, time_anchor, clock_basis, zone_basis,
                 calendar_basis, evidence_class, outcome, counts, count_basis, play_rule_version,
                 grouper_version, is_ours, rev)
                SELECT randomblob(16), (SELECT min(id) FROM listener), id, 'none', 'none', 'none',
                       'none', 'observed', 'unknown', 0, 'play_rule', 1, 1, 0, ?1
                FROM source_item";
            core.with_library(|_, library| {
                library.write(request, move |write| {
                    write.connection().execute(insert, [write.rev()])?;
                    Ok(String::new())
                })
            })
            .unwrap()
            .unwrap();
        };
        let is_stale = || {
            core.with_library(|_, library| library.history().any_play_needs_rebuild().unwrap())
                .unwrap()
        };
        run(0);
        add_stale_play();
        assert!(is_stale());
        scan_again(6);
        let steps = run(0);
        assert!(!is_stale(), "a scan that ends has the plays checked");

        // A stop that comes before the plays are looked at, and one while they are.
        add_stale_play();
        for stops_at in [1, 2] {
            let asked = std::cell::Cell::new(0);
            let is_stopping = || {
                asked.set(asked.get() + 1);
                asked.get() == stops_at
            };
            core.with_library(|_, library| crate::server::recheck_plays(library, is_stopping))
                .unwrap()
                .unwrap();
            assert_eq!(asked.get(), stops_at);
            assert!(is_stale());
        }
        scan_again(7);
        assert_eq!(run(steps), steps);
        assert!(is_stale());
    }

    /// The worker is told of a stop later than the rest of the server. A scan that ended
    /// by the word of the others would have failed, and not go on at the next start.
    #[test]
    fn scan_goes_by_its_own_stop() {
        let (core, scratch) = crate::testing::core();
        let root = scratch.path().join("music");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::copy("../../fixtures/audio/a.flac", root.join("a.flac")).unwrap();
        start_scan(&core, &root);
        core.begin_shutdown();
        let claimed = core.with_stores(|stores| stores.server().claim_job(id(5)).unwrap());
        let claimed = claimed.flatten().unwrap();
        let row = claimed.public_id;
        let worker = Arc::new(AtomicBool::new(false));
        scan_with(&core, claimed, ScanSettings::default(), &worker, |_| {});
        let ended = core.with_stores(|stores| stores.server().job(row).unwrap());
        assert_eq!(ended.flatten().unwrap().state, JobState::Succeeded);
    }

    #[test]
    fn a_scan_cancelled_before_commit_does_not_commit_the_prepared_step() {
        let (core, scratch) = crate::testing::core();
        let root = scratch.path().join("music");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("track.flac"), b"not real audio").unwrap();
        let (session, job_id) = start_scan(&core, &root);
        let before_revision = core
            .with_library(|_, library| library.meta().unwrap().revision)
            .unwrap();
        let claimed = core
            .with_stores(|stores| stores.server().claim_job(Id::from_bytes([0xb0; 16])))
            .unwrap()
            .unwrap()
            .unwrap();
        let mut cancelled_once = false;
        scan_with(
            &core,
            claimed,
            ScanSettings::default(),
            &Arc::new(AtomicBool::new(false)),
            |scan| {
                // Cancel once the walk has sorted the files and `prepare` has
                // read the first batch, right before the batch would commit.
                if !cancelled_once && scan.progress().total.is_some() {
                    cancelled_once = true;
                    let cancelled = call(
                        &core,
                        &session,
                        "jobs.cancel",
                        json!({ "commandId": CommandId::from(id(4)), "jobId": job_id }),
                    );
                    assert_eq!(cancelled["job"]["state"], "canceling");
                }
            },
        );
        assert!(cancelled_once);
        let ended = call(&core, &session, "jobs.get", json!({ "jobId": job_id }));
        assert_eq!(ended["job"]["state"], "canceled");
        // Neither the walk (read-only) nor the cancelled recording batch bumped the revision.
        assert_eq!(
            core.with_library(|_, library| library.meta().unwrap().revision)
                .unwrap(),
            before_revision
        );
        assert_eq!(
            core.with_library(|_, library| library.stats().unwrap().files)
                .unwrap(),
            0
        );
        let stored = core
            .with_stores(|stores| {
                stores
                    .server()
                    .job(job_id.parse::<ritornel_contract::JobId>().unwrap().into())
            })
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(stored.state, JobState::Canceled);
    }

    /// A library with a scan of a folder claimed.
    fn claimed_scan() -> (Arc<Core>, crate::testing::Scratch, ritornel_engine::Job) {
        let (core, scratch) = crate::testing::core();
        let root = scratch.path().join("music");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("track.flac"), b"not real audio").unwrap();
        start_scan(&core, &root);
        let claimed = core
            .with_stores(|stores| stores.server().claim_job(id(0xb0)))
            .unwrap()
            .unwrap()
            .unwrap();
        (core, scratch, claimed)
    }

    fn state_of(core: &Core, job: Id) -> JobState {
        core.with_stores(|stores| stores.server().job(job).unwrap().unwrap().state)
            .unwrap()
    }

    #[test]
    fn end_that_was_not_saved_is_written_again() {
        let (core, _scratch, job) = claimed_scan();
        let job_id = job.public_id;
        let tries = crate::testing::refuse_job_end(&core);
        let stop = Arc::new(AtomicBool::new(false));
        scan_with(&core, job, ScanSettings::default(), &stop, |_| {});
        assert_eq!(tries.load(Ordering::SeqCst), 2);
        assert_eq!(state_of(&core, job_id), JobState::Succeeded);
    }

    #[test]
    fn stop_leaves_an_end_that_was_not_saved_to_the_next_run() {
        let (core, _scratch, job) = claimed_scan();
        let tries = crate::testing::refuse_job_end(&core);
        core.begin_shutdown();
        super::finish(&core, (job.id, job.public_id), JobState::Succeeded, None);
        assert_eq!(tries.load(Ordering::SeqCst), 1);
        assert_eq!(state_of(&core, job.public_id), JobState::Running);
    }

    fn scan_backup_harness(
        scratch: &tempfile::TempDir,
    ) -> (
        Arc<Core>,
        crate::data_dir::DataDir,
        ritornel_engine::ServerIdentity,
        std::path::PathBuf,
    ) {
        use crate::backup::Backups;
        use crate::data_dir::DataDir;
        use crate::dispatch::{CoreServices, OpenedStores};
        use ritornel_engine::{OsEntropy, ServerStore, SystemClock};

        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let server =
            ServerStore::open(&dir.server_db(), Arc::new(SystemClock), Arc::new(OsEntropy))
                .unwrap();
        let (identity, issued) = server.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&server, &dir.credential(), issued).unwrap();
        let core = Core::new(
            OpenedStores::new(server, None),
            &identity,
            &dir,
            verifier,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            CoreServices {
                backups: Some(Backups::default()),
                ..Default::default()
            },
        )
        .unwrap();
        let root = scratch.path().join("music");
        std::fs::create_dir(&root).unwrap();
        (core, dir, identity, root)
    }

    fn synth_aiff(sectors: u32, seed: u32, tags: &[(&str, &str)]) -> Vec<u8> {
        let frames = sectors * 588;
        let mut id3_frames = Vec::new();
        for (id, text) in tags {
            id3_frames.extend_from_slice(id.as_bytes());
            id3_frames.extend_from_slice(&(text.len() as u32 + 1).to_be_bytes());
            id3_frames.extend_from_slice(&[0, 0, 0]);
            id3_frames.extend_from_slice(text.as_bytes());
        }
        let size = id3_frames.len() as u32;
        let synchsafe = [
            (size >> 21) & 0x7f,
            (size >> 14) & 0x7f,
            (size >> 7) & 0x7f,
            size & 0x7f,
        ]
        .map(|b| b as u8);
        let mut id3 = b"ID3\x03\x00\x00".to_vec();
        id3.extend_from_slice(&synchsafe);
        id3.extend_from_slice(&id3_frames);
        if id3.len() % 2 == 1 {
            id3.push(0);
        }
        let mut samples = Vec::with_capacity(frames as usize * 4);
        for frame in 0..frames {
            let sample = (frame.wrapping_mul(seed.wrapping_mul(2_654_435_761)) >> 16) as u16;
            samples.extend_from_slice(&sample.to_be_bytes());
            samples.extend_from_slice(&sample.to_be_bytes());
        }
        let mut chunks = Vec::new();
        chunks.extend_from_slice(b"COMM");
        chunks.extend_from_slice(&18u32.to_be_bytes());
        chunks.extend_from_slice(&2u16.to_be_bytes());
        chunks.extend_from_slice(&frames.to_be_bytes());
        chunks.extend_from_slice(&16u16.to_be_bytes());
        chunks.extend_from_slice(&[0x40, 0x0E, 0xAC, 0x44, 0, 0, 0, 0, 0, 0]);
        chunks.extend_from_slice(b"SSND");
        chunks.extend_from_slice(&(8 + samples.len() as u32).to_be_bytes());
        chunks.extend_from_slice(&[0; 8]);
        chunks.extend_from_slice(&samples);
        chunks.extend_from_slice(b"ID3 ");
        chunks.extend_from_slice(&(id3.len() as u32).to_be_bytes());
        chunks.extend_from_slice(&id3);
        let mut file = b"FORM".to_vec();
        file.extend_from_slice(&(4 + chunks.len() as u32).to_be_bytes());
        file.extend_from_slice(b"AIFF");
        file.extend_from_slice(&chunks);
        file
    }

    #[test]
    fn backup_preserves_an_uncheckpointed_scan_step() {
        use ritornel_engine::backup::{
            OnlineLibraryBackup, copy_durable_server, copy_online_library,
        };
        use ritornel_engine::{
            LibraryStore, OsEntropy, ServerStore, SystemClock, run_scan, step_command,
        };

        let scratch = tempfile::tempdir().unwrap();
        let (core, dir, identity, root) = scan_backup_harness(&scratch);
        let saved_server = scratch.path().join("server.db");
        let saved_library = scratch.path().join("library.db");
        let open = |path: &std::path::Path| {
            ServerStore::open(path, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap()
        };
        let fixtures = std::path::Path::new("../../fixtures/audio");
        for file in ["a.flac", "b.flac"] {
            std::fs::copy(fixtures.join(file), root.join(file)).unwrap();
        }
        start_scan(&core, &root);
        let settings = ScanSettings {
            batch_files: 1,
            ..Default::default()
        };
        // The first file committed just before a crash. Step zero in server.db
        // still needs that result to count it, even after the catalog settles.
        let job = core
            .with_library(|server, library| {
                let job = server.claim_job(id(5)).unwrap().unwrap();
                let crash = ScanSettings {
                    fail_after_step: Some(1),
                    ..settings
                };
                assert!(matches!(
                    run_scan(job, server, library, crash),
                    Err(ritornel_engine::Error::FailPoint)
                ));
                assert!(library.catch_up_catalog_unbounded().unwrap().projected);
                assert_eq!(server.requeue_jobs_of_other_runs(id(6)).unwrap(), 1);
                server.claim_job(id(6)).unwrap().unwrap()
            })
            .unwrap();
        assert_eq!(job.step, 0);
        let job_id = job.public_id;
        let first = step_command(job_id, 1);
        let second = step_command(job_id, 2);
        // Observe the lock at the actual file commit, even if the worker
        // isn't scheduled again until both copies are already complete.
        let (commit, guarded) = std::sync::mpsc::channel();
        core.with_library(|_, library| {
            let core = Arc::downgrade(&core);
            library.on_commit(Arc::new(move |change| {
                if change.method == "scan.step" {
                    let core = core.upgrade().unwrap();
                    commit
                        .send(core.backups().unwrap().paired_write_in_progress())
                        .unwrap();
                }
            }));
        })
        .unwrap();
        std::thread::scope(|scope| {
            let backup = core.backups().unwrap().alone();
            copy_durable_server(&dir.server_db(), &saved_server).unwrap();
            let (walked, prepared) = std::sync::mpsc::channel();
            let core = &core;
            scope.spawn(move || {
                let stop = Arc::new(AtomicBool::new(false));
                scan_with(core, job, settings, &stop, |scan| {
                    let progress = scan.progress();
                    if progress.total.is_none() {
                        walked.send(progress.step).unwrap();
                    }
                });
            });
            // The walk can finish during a backup. Its commits wait for the
            // backup's paired lock so server.db and library.db stay aligned.
            assert_eq!(
                prepared
                    .recv_timeout(std::time::Duration::from_secs(60))
                    .expect("the walk must finish while the backup holds both databases"),
                1
            );
            assert!(matches!(
                copy_online_library(&dir.library_db(), &saved_library, core.now_ms()).unwrap(),
                OnlineLibraryBackup::Copied(..)
            ));
            drop(backup);
        });
        assert!(
            guarded.try_recv().unwrap(),
            "file commit ran outside the paired lock"
        );
        core.with_library(|server, library| {
            let live = server.job(job_id).unwrap().unwrap();
            assert_eq!(live.state, JobState::Succeeded, "{live:?}");
            assert_eq!(live.done, 2);
            // Step receipts are retained rather than pruned mid-scan.
            assert!(library.command_result(first).unwrap().is_some());
            assert!(library.command_result(second).unwrap().is_some());
        })
        .unwrap();

        let server = open(&saved_server);
        let library = LibraryStore::open(
            &saved_library,
            identity.server_id,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        assert_eq!(server.requeue_jobs_of_other_runs(id(7)).unwrap(), 1);
        let job = server.claim_job(id(7)).unwrap().unwrap();
        assert_eq!((job.public_id, job.step), (job_id, 0));
        assert!(library.command_result(first).unwrap().is_some());
        std::fs::copy(fixtures.join("a.retagged.flac"), root.join("a.flac")).unwrap();
        let summary = run_scan(job, &server, &library, settings).unwrap();
        assert_eq!((summary.files, summary.new, summary.changed), (2, 2, 1));
    }

    #[test]
    fn backup_preserves_replaced_file_verdicts() {
        use ritornel_engine::backup::{
            OnlineLibraryBackup, copy_durable_server, copy_online_library,
        };
        use ritornel_engine::{
            LibraryStore, OsEntropy, ServerStore, SystemClock, run_scan, step_command,
        };

        let scratch = tempfile::tempdir().unwrap();
        let (core, dir, identity, root) = scan_backup_harness(&scratch);
        let saved_server = scratch.path().join("server.db");
        let saved_library = scratch.path().join("library.db");
        let put = |name: &str, secs: u32, seed: u32, title: &str, artist: &str| {
            let bytes = synth_aiff(secs * 75, seed, &[("TIT2", title), ("TPE1", artist)]);
            std::fs::write(root.join(name), bytes).unwrap();
        };
        put("a.aiff", 8, 3, "Lanterns", "Other Band");
        put("b.aiff", 16, 5, "Tide", "Ash Choir");

        let (session, _) = start_scan(&core, &root);
        let settings = ScanSettings {
            batch_files: 1,
            ..Default::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        let initial = core
            .with_stores(|stores| stores.server().claim_job(id(5)).unwrap().unwrap())
            .unwrap();
        scan_with(&core, initial, settings, &stop, |_| {});
        core.with_library(|_, library| {
            library.catch_up_catalog_unbounded().unwrap();
        })
        .unwrap();

        // Replace `a.aiff` with a shorter different song of the same title and
        // `b.aiff` with a fresh rip of its own song. Judging both together
        // keeps `b.aiff`'s item; judging `b.aiff` after `a.aiff` commits would
        // retire it.
        put("a.aiff", 11, 7, "Tide", "Ash Choir");
        put("b.aiff", 16, 9, "Tide", "Ash Choir");
        let sources = call(&core, &session, "sources.list", json!({}));
        let source_id = sources["sources"][0]["sourceId"].as_str().unwrap();
        call(
            &core,
            &session,
            "library.scan",
            json!({ "commandId": CommandId::from(id(33)), "sourceId": source_id }),
        );
        let job = core
            .with_stores(|stores| stores.server().claim_job(id(8)).unwrap().unwrap())
            .unwrap();
        let job_id = job.public_id;

        let (commit_tx, commit_rx) = std::sync::mpsc::channel();
        core.with_library(|_, library| {
            let core = Arc::downgrade(&core);
            library.on_commit(Arc::new(move |change| {
                if change.method == "scan.step" {
                    let core = core.upgrade().unwrap();
                    commit_tx
                        .send(core.backups().unwrap().paired_write_in_progress())
                        .unwrap();
                }
            }));
        })
        .unwrap();

        std::thread::scope(|scope| {
            let backup = core.backups().unwrap().alone();
            copy_durable_server(&dir.server_db(), &saved_server).unwrap();
            let (walked, prepared) = std::sync::mpsc::channel();
            let core = &core;
            let mut signaled = false;
            scope.spawn(move || {
                let stop = Arc::new(AtomicBool::new(false));
                scan_with(core, job, settings, &stop, |_| {
                    if !signaled {
                        signaled = true;
                        walked.send(()).unwrap();
                    }
                });
            });
            prepared
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("replaced-file walk must reach commit while backup holds lock");
            assert!(matches!(
                copy_online_library(&dir.library_db(), &saved_library, core.now_ms()).unwrap(),
                OnlineLibraryBackup::Copied(..)
            ));
            drop(backup);
        });

        let held: Vec<bool> = commit_rx.try_iter().collect();
        assert!(
            held.len() >= 2,
            "expected at least two replaced-file commits: {held:?}"
        );
        assert!(
            held.iter().all(|&paired| paired),
            "every scan commit must run under Backups::writing_both: {held:?}"
        );
        core.with_library(|server, library| {
            let live = server.job(job_id).unwrap().unwrap();
            assert_eq!(live.state, JobState::Succeeded, "{live:?}");
            assert!(
                library
                    .command_result(step_command(job_id, 1))
                    .unwrap()
                    .is_some()
            );
            assert!(
                library
                    .command_result(step_command(job_id, 2))
                    .unwrap()
                    .is_some()
            );
        })
        .unwrap();

        let items = |path: &std::path::Path| -> Vec<(i64, String, bool)> {
            let db = rusqlite::Connection::open(path).unwrap();
            let mut stmt = db
                .prepare(
                    "SELECT id, provider_key, retired_at_ms IS NOT NULL AS retired \
                     FROM source_item ORDER BY id",
                )
                .unwrap();
            stmt.query_map([], |row| {
                Ok((
                    row.get("id")?,
                    row.get::<_, String>("provider_key")?,
                    row.get("retired")?,
                ))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        let live = items(&dir.library_db());
        assert!(
            live.iter()
                .any(|(_, path, retired)| path == "b.aiff" && !retired),
            "live scan should keep b.aiff's original item: {live:?}"
        );

        let server =
            ServerStore::open(&saved_server, Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
        let library = LibraryStore::open(
            &saved_library,
            identity.server_id,
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap();
        assert_eq!(server.requeue_jobs_of_other_runs(id(9)).unwrap(), 1);
        let job = server.claim_job(id(9)).unwrap().unwrap();
        let summary = run_scan(job, &server, &library, settings).unwrap();
        assert_eq!((summary.files, summary.changed, summary.retired), (2, 1, 1));
        assert_eq!(items(&saved_library), live);
    }

    #[test]
    fn who_asked_for_a_job_is_read_back_as_they_were_and_half_of_them_is_no_one() {
        use super::AskedBy;
        use ritornel_engine::{Client, SubjectKind};
        let session = Id::from_bytes([7; 16]);
        for kind in [SubjectKind::Person, SubjectKind::Agent, SubjectKind::Server] {
            let client = Some(Client { session, kind });
            let written = serde_json::to_value(AskedBy::from(client)).unwrap();
            assert_eq!(
                written,
                json!({ "session": session, "sessionKind": kind.as_str() })
            );
            let read: AskedBy = serde_json::from_value(written).unwrap();
            assert_eq!(read.client(), client);
        }
        for half in [
            json!({}),
            json!({ "session": session }),
            json!({ "sessionKind": "person" }),
        ] {
            let read: AskedBy = serde_json::from_value(half).unwrap();
            assert_eq!(read.client(), None);
        }
    }
}
