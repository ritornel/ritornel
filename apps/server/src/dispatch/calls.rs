//! Library calls: sources, scans, jobs and what a scan produced. See
//! "Commands, playback, and jobs" in docs/internals/contract.md.

use std::path::Path;
use std::sync::{Arc, PoisonError};

use ritornel_contract::methods::{ImagesImport, JobsCancel, LibraryScan, Method, SourcesAdd};
use ritornel_contract::{
    CommandId, ErrorCode, Event, Id, ImageFolder, ImageFolders, ImagesImported, ImportImagesParams,
    Job, JobCancelParams, JobCancelled, JobDetail, JobGetParams, JobItem, JobState, JobTarget,
    JobsEvent, JobsList, LibraryStats, Receipt, ReviewList, RpcError, ScanStartParams, ScanStarted,
    Source, SourceAdded, SourceId, SourceKind, SourcesAddParams, SourcesList,
};
use ritornel_engine::{Command, LibraryStore, NewJob, ServerStore, WriteRequest, scan_summary};

use super::{Core, Stores, failed, fingerprint, lock, revision};
use crate::Error;
use crate::backup::Backups;
use crate::session::Session;

/// How many jobs `jobs.list` returns, and how many failed items `jobs.get`.
const LISTED: u32 = 100;

/// The longest a root's name may be, in characters.
const MAX_ROOT_NAME: usize = 100;

fn unsigned(number: i64) -> u64 {
    u64::try_from(number).unwrap_or(0)
}

/// A job's state as the contract carries it.
pub(crate) fn job_state(state: ritornel_engine::JobState) -> JobState {
    use ritornel_engine::JobState as Engine;
    match state {
        Engine::Queued => JobState::Queued,
        Engine::Running => JobState::Running,
        Engine::Cancelling => JobState::Cancelling,
        Engine::Succeeded => JobState::Succeeded,
        Engine::Failed => JobState::Failed,
        Engine::Cancelled => JobState::Cancelled,
    }
}

/// A job as the contract carries it. Its error and its label, which may
/// hold host filesystem paths, are omitted when `show_paths` is false.
pub(crate) fn job_for(job: &ritornel_engine::Job, show_paths: bool) -> Job {
    Job {
        job_id: job.public_id.into(),
        kind: job.kind.clone(),
        // A device's job names no source or server it changes.
        target: job
            .target
            .filter(|_| job.kind != ritornel_contract::methods::DevicesSync::NAME)
            .map(|id| {
                if job.target_kind.as_deref() == Some("account")
                    || job.kind == crate::lastfm::SYNC_JOB
                {
                    JobTarget::ServiceAccount {
                        service_account_id: id.into(),
                    }
                } else if job.target_kind.as_deref() == Some("server") {
                    JobTarget::Server {
                        server_id: id.into(),
                    }
                } else if job.target_kind.as_deref() == Some("import_run")
                    || [
                        crate::imports::DRY_RUN_JOB,
                        crate::imports::APPLY_JOB,
                        crate::imports::UNDO_JOB,
                    ]
                    .contains(&job.kind.as_str())
                {
                    JobTarget::ImportRun {
                        import_run_id: id.into(),
                    }
                } else {
                    JobTarget::Source {
                        source_id: id.into(),
                    }
                }
            }),
        state: job_state(job.state),
        done: unsigned(job.done),
        total: job.total.map(unsigned),
        bytes: unsigned(job.bytes),
        failed: unsigned(job.failed),
        skipped: unsigned(job.skipped),
        // A scan's progress names the file it is at.
        label: if show_paths { job.label.clone() } else { None },
        error: if show_paths { job.error.clone() } else { None },
        created_at_ms: job.created_at_ms,
        started_at_ms: job.started_at_ms,
        finished_at_ms: job.finished_at_ms,
        scan: scan_summary(job),
        sync: (job.kind == crate::lastfm::SYNC_JOB)
            .then(|| serde_json::from_str(job.checkpoint_json.as_deref()?).ok())
            .flatten(),
    }
}

/// The kinds of the jobs `transcode.run` starts, as they are stored.
pub(crate) const ENCODE_JOB: &str = "transcode.start";
pub(crate) const PRUNE_JOB: &str = "transcode.prune";
#[cfg(not(feature = "transcode"))]
pub(crate) const DISABLED_TRANSCODE_REASON: &str = "this server was built without transcoding";

/// Replays an existing `transcode.run` receipt from `server.db` or rejects
/// conflicting parameters with `IdempotencyMismatch`, even in builds where
/// transcoding is compiled out.
pub(super) fn transcode_replay(
    stores: &Stores,
    p: &ritornel_contract::transcode::TranscodeRunParams,
    show_paths: bool,
) -> Result<(Command, Option<ritornel_contract::transcode::JobStarted>), RpcError> {
    let key = p.command_id();
    let command = Command {
        id: key.into(),
        fingerprint: super::fingerprint::<ritornel_contract::methods::TranscodeRun>(p)?,
    };
    let job = stores
        .server()
        .job_of_command(command)
        .map_err(|e| super::failed(crate::Error::Store(e)))?;
    let started = job.map(|job| ritornel_contract::transcode::JobStarted {
        receipt: Receipt::accepted(key, None),
        job: job_for(&job, show_paths),
    });
    Ok((command, started))
}

/// What came of one appearance of an encode batch, as `job.checkpoint_json`
/// keeps it: by its bare appearance ID, as it always has.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct KeptItem {
    pub(super) appearance_id: Id,
    #[serde(flatten)]
    pub(super) outcome: ritornel_contract::TranscodeOutcome,
}

impl From<KeptItem> for ritornel_contract::TranscodeItem {
    fn from(kept: KeptItem) -> Self {
        Self {
            track_id: kept.appearance_id.into(),
            outcome: kept.outcome,
        }
    }
}

/// What came of each appearance of an encode batch that has ended. Why one
/// failed can name a path.
fn transcodes(
    job: &ritornel_engine::Job,
    show_paths: bool,
) -> Result<Vec<ritornel_contract::TranscodeItem>, RpcError> {
    use ritornel_contract::{TranscodeItem, TranscodeOutcome};
    if job.kind != ENCODE_JOB || job.state != ritornel_engine::JobState::Succeeded {
        return Ok(Vec::new());
    }
    let kept: Vec<KeptItem> = job
        .checkpoint_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| RpcError::new(ErrorCode::Internal, "invalid transcode job result"))?
        .unwrap_or_default();
    let mut items: Vec<TranscodeItem> = kept.into_iter().map(Into::into).collect();
    if !show_paths {
        for item in &mut items {
            if let TranscodeOutcome::Failed { reason } = &mut item.outcome {
                *reason = "the track could not be encoded".to_owned();
            }
        }
    }
    Ok(items)
}

/// What a session needs to cancel a job of `kind`: what starting one needs,
/// so a transcode needs `server:manage` to cancel as it does to start. A
/// kind no call here starts is cancelled only by a session that holds every
/// permission.
fn needed_to_cancel(kind: &str) -> &'static [ritornel_contract::Permission] {
    use ritornel_contract::methods::{DevicesSync, ImportsRun, LastfmSync, TranscodeRun};
    match kind {
        // Scans the watcher starts are the same kind as those a call does.
        "scan" => LibraryScan::NEEDS,
        crate::imports::DRY_RUN_JOB | crate::imports::APPLY_JOB | crate::imports::UNDO_JOB => {
            ImportsRun::NEEDS
        }
        crate::lastfm::SYNC_JOB => LastfmSync::NEEDS,
        ENCODE_JOB | PRUNE_JOB => TranscodeRun::NEEDS,
        DevicesSync::NAME => DevicesSync::NEEDS,
        _ => ritornel_contract::Permission::ALL,
    }
}

fn no_library() -> RpcError {
    RpcError::new(
        ErrorCode::Unavailable,
        "this server holds no library: create one with library.create",
    )
    .with_detail("reason", "no_library")
}

/// What an import stored as its result, read back.
fn stored_result<T: serde::de::DeserializeOwned>(
    method: &str,
    written: &ritornel_engine::Written,
) -> Result<T, RpcError> {
    kept_result(&written.result_json).map_err(|error| {
        RpcError::new(
            ErrorCode::Internal,
            format!("the stored result of {method} could not be read: {error}"),
        )
    })
}

/// A result as the library keeps it: its command and source named bare and
/// its revision as `revision`, the form results have always been kept in.
fn kept<T: serde::Serialize>(result: &T) -> String {
    let mut value = serde_json::to_value(result).unwrap_or_default();
    if let Some(result) = value.as_object_mut() {
        name_ids(result, true);
        if let Some(revision) = result.remove("libraryRevision") {
            result.insert("revision".to_owned(), revision);
        }
    }
    value.to_string()
}

/// A result the library kept, read as it is shown now.
fn kept_result<T: serde::de::DeserializeOwned>(json: &str) -> Result<T, serde_json::Error> {
    let mut value: serde_json::Value = serde_json::from_str(json)?;
    if let Some(result) = value.as_object_mut() {
        name_ids(result, false);
        if let Some(revision) = result.remove("revision") {
            result.entry("libraryRevision").or_insert(revision);
        }
    }
    serde_json::from_value(value)
}

/// Names a result's command and source bare, or by their kind.
fn name_ids(result: &mut serde_json::Map<String, serde_json::Value>, bare: bool) {
    name_id::<CommandId>(result, "commandId", bare);
    if let Some(source) = result.get_mut("source").and_then(|s| s.as_object_mut()) {
        name_id::<SourceId>(source, "sourceId", bare);
    }
}

fn name_id<T>(object: &mut serde_json::Map<String, serde_json::Value>, field: &str, bare: bool)
where
    T: std::str::FromStr + std::fmt::Display + From<Id> + Into<Id>,
{
    let Some(text) = object.get(field).and_then(|id| id.as_str()) else {
        return;
    };
    let Ok(id) = (text.parse::<T>().map(Into::into)).or_else(|_| text.parse::<Id>()) else {
        return;
    };
    let named = if bare {
        id.to_string()
    } else {
        T::from(id).to_string()
    };
    object.insert(field.to_owned(), named.into());
}

/// A root's name, trimmed, after checking it and the folder's path.
fn root(name: &str, path: &str) -> Result<String, RpcError> {
    let invalid = |field: &str, message: &str| {
        RpcError::new(ErrorCode::Invalid, message).with_detail("field", field)
    };
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_ROOT_NAME
        || name.chars().any(|c| c == '/' || c.is_control())
    {
        return Err(invalid(
            "name",
            "a root's name is 1 to 100 characters with no slash",
        ));
    }
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(invalid("path", "a root's path is absolute"));
    }
    if !path.is_dir() {
        return Err(invalid(
            "path",
            "there is no folder at that path on this server",
        ));
    }
    Ok(name.to_owned())
}

fn stored(error: ritornel_engine::Error) -> RpcError {
    failed(Error::Store(error))
}

pub(super) fn in_library(error: ritornel_engine::Error) -> RpcError {
    failed(Error::Library(error))
}

impl Stores {
    /// `server.db`.
    pub(crate) fn server(&self) -> &ServerStore {
        &self.server
    }
}

impl Core {
    /// What wakes the worker that runs jobs.
    pub(crate) fn jobs(&self) -> &crate::playback::Wake {
        &self.jobs
    }

    /// Runs `work` with the databases, unless the server has closed them.
    pub(crate) fn with_stores<T>(&self, work: impl FnOnce(&Stores) -> T) -> Option<T> {
        let stores = self.stores.read().unwrap_or_else(PoisonError::into_inner);
        stores.as_ref().map(work)
    }

    /// Runs `work` with `server.db` and the library, unless the server has
    /// closed them or holds no library.
    pub(crate) fn with_library<T>(
        &self,
        work: impl FnOnce(&ServerStore, &LibraryStore) -> T,
    ) -> Option<T> {
        self.with_stores(|stores| stores.with_library(work))
            .flatten()
    }

    /// As [`Self::with_library`], for work that writes both files: a backup
    /// waits for it. That is taken before the library, as every call that
    /// does so takes the two.
    #[cfg(feature = "portable-sync")]
    pub(crate) fn writing_both<T>(
        &self,
        work: impl FnOnce(&ServerStore, &LibraryStore) -> T,
    ) -> Option<T> {
        self.with_stores(|stores| {
            let _both = self.backups().map(Backups::writing_both);
            stores.with_library(work)
        })
        .flatten()
    }

    pub(crate) fn publish(&self, event: &Event) {
        for session in lock(&self.sessions).open.values() {
            session.publish(event.clone());
        }
        #[cfg(feature = "media-session")]
        if self.media_events.receiver_count() > 0
            && matches!(event, Event::Playback(_) | Event::Players)
        {
            let _ = self.media_events.send(event.clone());
        }
    }

    /// Sends a job, whole, to every session subscribed to the `jobs` topic.
    pub(crate) fn publish_job(&self, changed: &ritornel_engine::Job) {
        self.with_stores(|stores| self.publish_stored_job(stores, changed));
    }

    pub(crate) fn publish_stored_job(&self, stores: &Stores, changed: &ritornel_engine::Job) {
        let _sending = lock(&self.job_events);
        // Finished jobs cannot change again. For an earlier snapshot the
        // durable row tells us whether another publisher has overtaken it.
        if !changed.state.ended() {
            match stores.server.job(changed.public_id) {
                Ok(current) if current.as_ref() == Some(changed) => {}
                Ok(_) => return,
                Err(error) => {
                    tracing::warn!(%error, "could not check job progress");
                    return;
                }
            }
        }
        let sessions: Vec<_> = lock(&self.sessions).open.values().cloned().collect();
        for session in sessions {
            let show_paths = session.has(ritornel_contract::Permission::FoldersManage);
            session.publish(Event::Jobs(Box::new(JobsEvent {
                job: job_for(changed, show_paths),
            })));
        }
    }

    /// Runs `work` on the library, or says this server holds none.
    pub(super) fn library<T>(
        stores: &Stores,
        work: impl FnOnce(&Arc<LibraryStore>) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let library = stores
            .library
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        work(library.as_ref().ok_or_else(no_library)?)
    }

    pub(super) fn sources_list(
        &self,
        stores: &Stores,
        show_paths: bool,
    ) -> Result<SourcesList, RpcError> {
        let roots = if show_paths {
            stores.server.roots().map_err(stored)?
        } else {
            Vec::new()
        };
        let sources = Self::library(stores, |library| library.sources().map_err(in_library))?;
        Ok(SourcesList {
            // A folder is the one kind the contract has. The account a
            // history is imported from is a source too, and is no folder.
            sources: sources
                .into_iter()
                .filter(|source| source.kind == "folder")
                .map(|source| Source {
                    source_id: source.public_id.into(),
                    kind: SourceKind::Folder,
                    path: if show_paths {
                        roots
                            .iter()
                            .find(|(name, _)| source.on_this_server && *name == source.name)
                            .map(|(_, path)| path.clone())
                    } else {
                        None
                    },
                    name: source.name,
                })
                .collect(),
        })
    }

    /// `sources.add`: a named root on this server, and the folder that is
    /// the whole of it.
    ///
    /// Two files are written, this server's first. `server.db` gets where
    /// the root is; then `library.db` gets the root's name and its source,
    /// with the command's receipt, in one transaction. A server that stops
    /// between the two has a path for a root the library does not know,
    /// which changes nothing, and the call sent again finishes it. A backup
    /// waits for both, so none holds the source without its path.
    pub(super) fn sources_add(
        &self,
        stores: &Stores,
        session: &Session,
        params: &SourcesAddParams,
    ) -> Result<SourceAdded, RpcError> {
        let _registering = lock(&stores.registering);
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<SourcesAdd>(params)?,
        };
        // A call sent again answers from its receipt before the folder is
        // looked at or a root recorded, as `images.import` does:
        // the folder may have gone since, and a key sent with another root
        // must not leave that root behind. The write checks again, for one
        // sent twice at once.
        let replayed = Self::library(stores, |library| {
            library.replay(&command).map_err(in_library)
        })?;
        if let Some(written) = replayed {
            return stored_result(SourcesAdd::NAME, &written);
        }
        let name = root(&params.name, &params.path)?;
        let folder = Path::new(&params.path);
        let resolved = std::fs::canonicalize(folder).map_err(|_| {
            RpcError::new(
                ErrorCode::Invalid,
                "Cannot open that folder. Choose it again.",
            )
            .with_detail("field", "path")
        })?;
        let sources = self.sources_list(stores, true)?.sources;
        if let Some(source) = sources
            .iter()
            .find(|source| source.name == name && source.path.as_deref() == Some(&params.path))
        {
            return Err(in_library(ritornel_engine::Error::SourceExists {
                source: source.source_id.into(),
            }));
        }
        for source in sources {
            let Some(path) = source.path else { continue };
            let existing = Path::new(&path);
            let physical = std::fs::canonicalize(existing).ok();
            let (folder, existing) = match &physical {
                Some(path) => (resolved.as_path(), path.as_path()),
                None => (folder, existing),
            };
            let relation = if folder == existing {
                if source.name == name {
                    return Err(in_library(ritornel_engine::Error::SourceExists {
                        source: source.source_id.into(),
                    }));
                }
                "is already registered as"
            } else if folder.starts_with(existing) {
                "is inside"
            } else if existing.starts_with(folder) {
                "contains"
            } else {
                continue;
            };
            return Err(RpcError::new(
                ErrorCode::Invalid,
                format!(
                    "This folder {relation} {} ({}). Choose a separate music folder.",
                    source.name, path
                ),
            )
            .with_detail("field", "path"));
        }
        Self::library(stores, |library| {
            self.check_source_folder(stores.server(), library, &resolved)
        })?;
        let request = WriteRequest {
            method: SourcesAdd::NAME,
            command: Some(command),
            client: session.client(),
        };
        let (command_id, name, path) = (params.command_id, name, params.path.clone());
        let _both = self.backups().map(Backups::writing_both);
        let written = Self::library(stores, |library| {
            stores.server.add_root(&name, &path).map_err(stored)?;
            let receipt = move |source: &ritornel_engine::Source, rev: i64| {
                let added = SourceAdded {
                    receipt: Receipt::done(command_id, Some(revision(rev))),
                    source: Source {
                        source_id: source.public_id.into(),
                        name: source.name.clone(),
                        kind: SourceKind::Folder,
                        path: Some(path),
                    },
                };
                // Writing these few fields cannot fail. If it did, the
                // result would not read back, and the call would say so.
                kept(&added)
            };
            library
                .add_source(request, &name, receipt)
                .map_err(in_library)
        })?;
        // The library tells subscribers of the write itself, after it
        // commits (`lists::hook`).
        stored_result(SourcesAdd::NAME, &written)
    }

    /// `images.folders`: each picture folder, with its path where
    /// this server has one, and the last import.
    pub(super) fn artists_picture_folders(
        &self,
        stores: &Stores,
    ) -> Result<ImageFolders, RpcError> {
        let roots = stores.server.roots().map_err(stored)?;
        let (folders, last) = Self::library(stores, |library| {
            library
                .picture_folders_and_last_import()
                .map_err(in_library)
        })?;
        Ok(ImageFolders {
            folders: folders
                .into_iter()
                .map(|folder| ImageFolder {
                    path: roots
                        .iter()
                        .find(|(name, _)| folder.on_this_server && *name == folder.name)
                        .map(|(_, path)| path.clone()),
                    name: folder.name,
                    portraits: folder.portraits,
                })
                .collect(),
            last_import_at_ms: last.as_ref().map(|last| last.at_ms),
            // A receipt that will not read is as good as one pruned.
            last_import: last
                .and_then(|last| last.result_json)
                .and_then(|json| kept_result(&json).ok()),
        })
    }

    /// `images.import`: a picture folder as a named root on this
    /// server, and the portraits it chooses, as `sources.add` writes a
    /// root: `server.db` first, then the library with the receipt.
    pub(super) fn artists_import_pictures(
        &self,
        stores: &Stores,
        session: &Session,
        params: &ImportImagesParams,
    ) -> Result<ImagesImported, RpcError> {
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<ImagesImport>(params)?,
        };
        // An import sent again answers from its receipt before the folder
        // is looked at, as it may have changed since. The write checks
        // again, for one sent twice at once.
        let replayed = Self::library(stores, |library| {
            library.replay(&command).map_err(in_library)
        })?;
        if let Some(written) = replayed {
            return stored_result(ImagesImport::NAME, &written);
        }
        let name = root(&params.name, &params.path)?;
        // Checked once, before the root is recorded, so a folder refused
        // leaves its name free and none is refused after.
        let folder =
            ritornel_engine::check_picture_folder(Path::new(&params.path)).map_err(|error| {
                RpcError::new(ErrorCode::Invalid, error.to_string()).with_detail("field", "path")
            })?;
        let request = WriteRequest {
            method: super::watch::IMPORT_PICTURES,
            command: Some(command),
            client: session.client(),
        };
        let command_id = params.command_id;
        // As `sources.add` does, so that no backup holds one half of it.
        let _both = self.backups().map(Backups::writing_both);
        let written = Self::library(stores, |library| {
            stores
                .server
                .add_root(&name, &params.path)
                .map_err(stored)?;
            let receipt = move |counts: &ritornel_engine::ImagesImported, rev: i64| {
                let imported = ImagesImported {
                    receipt: Receipt::done(command_id, Some(revision(rev))),
                    artists: counts.artists,
                    by_mbid: counts.by_mbid,
                    by_name: counts.by_name,
                    without: counts.without,
                    unreadable: counts.unreadable,
                    dropped: counts.dropped,
                    ambiguous: counts.ambiguous,
                };
                kept(&imported)
            };
            library
                .import_artist_pictures(request, &name, &folder, receipt)
                .map_err(in_library)
        })?;
        stored_result(ImagesImport::NAME, &written)
    }

    /// `library.scan`: queues a scan of a source as a job, and wakes the
    /// worker. One root has one active scan: a source that is being scanned
    /// answers with the job that is running.
    pub(super) fn scan_start(
        &self,
        stores: &Stores,
        session: &Session,
        params: &ScanStartParams,
        show_paths: bool,
    ) -> Result<ScanStarted, RpcError> {
        let source = Self::library(stores, |library| {
            library.source(params.source_id.into()).map_err(in_library)
        })?
        .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "the library has no such source"))?;
        let roots = stores.server.roots().map_err(stored)?;
        if !source.on_this_server || !roots.iter().any(|(name, _)| *name == source.name) {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "this server has no path for that source's root",
            ));
        }
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<LibraryScan>(params)?,
        };
        let new = NewJob {
            kind: "scan",
            dedupe_key: source.name,
            target_kind: "source",
            target: source.public_id,
            // Kept bare, as `job` keeps every ID; nothing reads it back.
            params_json: serde_json::json!({ "sourceId": source.public_id }).to_string(),
            session: session.public_id(),
        };
        let (started, created) = stores
            .server
            .start_job(command, LibraryScan::NAME, new)
            .map_err(stored)?;
        if created {
            self.publish_stored_job(stores, &started);
        }
        self.jobs.wake();
        Ok(ScanStarted {
            receipt: Receipt::accepted(params.command_id, None),
            job: job_for(&started, show_paths),
        })
    }

    pub(super) fn jobs_list(
        &self,
        stores: &Stores,
        show_paths: bool,
    ) -> Result<JobsList, RpcError> {
        let jobs = stores.server.jobs(LISTED).map_err(stored)?;
        Ok(JobsList {
            jobs: jobs.iter().map(|j| job_for(j, show_paths)).collect(),
        })
    }

    fn no_job() -> RpcError {
        RpcError::new(ErrorCode::NotFound, "there is no such job")
    }

    pub(super) fn jobs_get(
        &self,
        stores: &Stores,
        params: &JobGetParams,
        show_paths: bool,
    ) -> Result<JobDetail, RpcError> {
        let found = stores
            .server
            .job(params.job_id.into())
            .map_err(stored)?
            .ok_or_else(Self::no_job)?;
        let items = stores
            .server
            .failed_job_items(found.id, LISTED)
            .map_err(stored)?;
        Ok(JobDetail {
            transcodes: transcodes(&found, show_paths)?,
            job: job_for(&found, show_paths),
            failed_items: if show_paths {
                items
                    .into_iter()
                    .map(|(item, detail)| JobItem { item, detail })
                    .collect()
            } else {
                Vec::new()
            },
        })
    }

    /// `jobs.cancel`: a request. A queued job is cancelled at once, and a
    /// running one stops after the step in flight.
    ///
    /// A session cancels only a job it could have started
    /// ([`needed_to_cancel`]).
    pub(super) fn jobs_cancel(
        &self,
        stores: &Stores,
        params: &JobCancelParams,
        session: &crate::session::Session,
    ) -> Result<JobCancelled, RpcError> {
        let found = stores
            .server
            .job(params.job_id.into())
            .map_err(stored)?
            .ok_or_else(Self::no_job)?;
        if !session.has_all(needed_to_cancel(&found.kind)) {
            return Err(RpcError::new(
                ErrorCode::Forbidden,
                format!(
                    "cancelling a {} job requires what starting one does",
                    found.kind
                ),
            ));
        }
        let show_paths = session.has(ritornel_contract::Permission::FoldersManage);
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<JobsCancel>(params)?,
        };
        let asked = stores
            .server
            .cancel_job(command, JobsCancel::NAME, params.job_id.into())
            .map_err(stored)?
            .ok_or_else(Self::no_job)?;
        self.publish_stored_job(stores, &asked);
        #[cfg(feature = "portable-sync")]
        if found.kind == crate::devices::JOB {
            if asked.state == ritornel_engine::JobState::Cancelled {
                crate::devices::cancelled_unclaimed(self, &asked);
            } else if !asked.state.ended() {
                crate::devices::stopping(self, &asked);
            }
        }
        Ok(JobCancelled {
            receipt: if asked.state.ended() {
                Receipt::done(params.command_id, None)
            } else {
                Receipt::accepted(params.command_id, None)
            },
            job: job_for(&asked, show_paths),
        })
    }

    pub(super) fn library_stats(&self, stores: &Stores) -> Result<LibraryStats, RpcError> {
        Self::library(stores, |library| library.stats().map_err(in_library))
    }

    /// `ops.identityReview`: the bindings marked for review.
    pub(super) fn identity_review(&self, stores: &Stores) -> Result<ReviewList, RpcError> {
        Self::library(stores, |library| library.review().map_err(in_library))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(kind: &str, state: ritornel_engine::JobState) -> ritornel_engine::Job {
        ritornel_engine::Job {
            id: 1,
            public_id: ritornel_contract::Id::from_bytes([1; 16]),
            kind: kind.to_owned(),
            target: None,
            target_kind: None,
            params_json: "{}".to_owned(),
            state,
            step: 0,
            checkpoint_json: None,
            cancel_requested: false,
            done: 0,
            total: None,
            bytes: 0,
            failed: 0,
            skipped: 0,
            label: None,
            error: None,
            created_at_ms: 0,
            started_at_ms: None,
            finished_at_ms: None,
        }
    }

    #[test]
    fn encode_result_kept_before_upgrade_reads() {
        let bare = Id::from_bytes([0x0b; 16]);
        let mut ended = job(super::ENCODE_JOB, ritornel_engine::JobState::Succeeded);
        ended.checkpoint_json = Some(format!(
            r#"[{{"appearanceId":"{bare}","outcome":"passed_through"}}]"#
        ));
        let items = transcodes(&ended, true).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(Id::from(items[0].track_id), bare);
        assert_eq!(
            items[0].outcome,
            ritornel_contract::TranscodeOutcome::PassedThrough
        );
    }

    #[test]
    fn import_receipt_kept_before_upgrade_reads() {
        let bare = Id::from_bytes([0x0c; 16]);
        let kept = format!(
            r#"{{"commandId":"{bare}","status":"done","revision":7,"artists":3,"byMbid":1,
                "byName":1,"without":1,"unreadable":0,"dropped":0,"ambiguous":0}}"#
        );
        let read: ImagesImported = kept_result(&kept).unwrap();
        assert_eq!(read.receipt.command_id, CommandId::from(bare));
        assert_eq!(read.receipt.library_revision, Some(7));
        assert_eq!(read.artists, 3);
    }

    #[test]
    fn source_added_is_kept_bare() {
        let (command, source) = (Id::from_bytes([0x0d; 16]), Id::from_bytes([0x0e; 16]));
        let added = SourceAdded {
            receipt: Receipt::done(command.into(), Some(4)),
            source: Source {
                source_id: source.into(),
                name: "Invented".to_owned(),
                kind: SourceKind::Folder,
                path: None,
            },
        };
        let stored: serde_json::Value = serde_json::from_str(&kept(&added)).unwrap();
        assert_eq!(stored["commandId"], command.to_string());
        assert_eq!(stored["source"]["sourceId"], source.to_string());
        assert_eq!(stored["revision"], 4);
        assert_eq!(
            kept_result::<SourceAdded>(&stored.to_string()).unwrap(),
            added
        );
    }

    #[test]
    fn a_job_shows_no_path_to_a_session_without_folders() {
        let mut scanning = job("scan", ritornel_engine::JobState::Running);
        scanning.label = Some("Invented Artist/Invented Album/01 Song.flac".to_owned());
        scanning.error = Some("/srv/invented/music: permission denied".to_owned());
        let shown = job_for(&scanning, true);
        assert!(shown.label.is_some() && shown.error.is_some());
        let hidden = job_for(&scanning, false);
        assert_eq!((hidden.label, hidden.error), (None, None));
    }

    #[test]
    fn a_job_is_cancelled_with_what_starts_it() {
        use ritornel_contract::Permission;
        assert_eq!(needed_to_cancel("scan"), [Permission::LibraryWrite]);
        assert_eq!(
            needed_to_cancel("transcode.prune"),
            [Permission::ServerManage]
        );
        assert_eq!(needed_to_cancel("library.wipe"), Permission::ALL);
    }
}
