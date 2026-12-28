//! Library calls: sources, scans, jobs and what a scan produced. See
//! "Commands, playback, and jobs" in docs/internals/contract.md.

use std::path::Path;
use std::sync::{Arc, PoisonError};

use ritornel_contract::methods::{ImagesImport, JobsCancel, LibraryScan, Method, SourcesAdd};
use ritornel_contract::{
    ErrorCode, ErrorReason, Event, ImageFolder, ImageFolders, ImagesImported, ImportImagesParams,
    Job, JobCancelParams, JobCanceled, JobDetail, JobGetParams, JobItem, JobState, JobTarget,
    JobsEvent, JobsList, LibraryStats, Receipt, ReviewList, RpcError, ScanStartParams, ScanStarted,
    Source, SourceAdded, SourceId, SourceKind, SourcesAddParams, SourcesList,
};
use ritornel_engine::{
    Command, LibraryStore, NewJob, ServerStore, WriteRequest, scan_summary, unsigned,
};

use super::{Core, Stores, failed, fingerprint, lock, revision};
use crate::Error;
use crate::session::Session;

/// How many jobs `jobs.list` returns besides the last scan of each folder, and
/// how many failed items `jobs.get` reads at once.
const LISTED: u32 = 100;

/// How many bytes the answer to `jobs.get` has at most, which leaves room for the frame.
const MOST_IN_A_DETAIL: usize = ritornel_contract::MAX_MESSAGE_BYTES - 4 * 1024;

fn json_bytes(of: &impl serde::Serialize) -> Result<usize, RpcError> {
    let text = serde_json::to_vec(of);
    let text = text.map_err(|error| RpcError::new(ErrorCode::Internal, error.to_string()))?;
    Ok(text.len())
}

/// The longest a root's name may be, in characters.
const MAX_ROOT_NAME: usize = 100;

/// A job as the contract carries it. Its error and its label, which may
/// hold host filesystem paths, are omitted when `show_paths` is false.
pub(crate) fn job_for(job: &ritornel_engine::Job, show_paths: bool) -> Job {
    Job {
        job_id: job.public_id.into(),
        kind: job.kind.clone(),
        // A device's or disc's job names no source or server it changes.
        target: job
            .target
            .filter(|_| {
                job.kind != ritornel_contract::methods::DevicesSync::NAME
                    && !matches!(
                        job.kind.as_str(),
                        "discs.rip"
                            | "discs.keep"
                            | "discs.lookup"
                            | "discs.calibrate"
                            | "discs.verify"
                    )
            })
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
                .into()
            }),
        state: job.state,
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
pub(crate) const ENCODE_JOB: &str = "transcode.encode";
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

/// What came of each appearance of an encode batch that has ended, as
/// `job.checkpoint_json` keeps it. Why one failed can name a path.
fn transcodes(
    job: &ritornel_engine::Job,
    show_paths: bool,
) -> Result<Vec<ritornel_contract::TranscodeItem>, RpcError> {
    use ritornel_contract::{TranscodeItem, TranscodeOutcome};
    if job.kind != ENCODE_JOB || job.state != JobState::Succeeded {
        return Ok(Vec::new());
    }
    let invalid = || RpcError::new(ErrorCode::Internal, "invalid transcode job result");
    let mut items: Vec<TranscodeItem> = job
        .checkpoint_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| invalid())?
        .unwrap_or_default();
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
    use ritornel_contract::methods::{
        DevicesSync, DiscsCalibrate, DiscsKeep, DiscsLookup, DiscsRip, DiscsVerify, ImportsRun,
        LastfmSync, TranscodeRun,
    };
    match kind {
        // Scans the watcher starts are the same kind as those a call does.
        "scan" => LibraryScan::NEEDS,
        crate::imports::DRY_RUN_JOB | crate::imports::APPLY_JOB | crate::imports::UNDO_JOB => {
            ImportsRun::NEEDS
        }
        crate::lastfm::SYNC_JOB => LastfmSync::NEEDS,
        ENCODE_JOB | PRUNE_JOB => TranscodeRun::NEEDS,
        DevicesSync::NAME => DevicesSync::NEEDS,
        "discs.rip" => DiscsRip::NEEDS,
        "discs.keep" => DiscsKeep::NEEDS,
        "discs.lookup" => DiscsLookup::NEEDS,
        "discs.calibrate" => DiscsCalibrate::NEEDS,
        "discs.verify" => DiscsVerify::NEEDS,
        _ => ritornel_contract::Permission::ALL,
    }
}

pub(super) fn no_library() -> RpcError {
    RpcError::new(
        ErrorCode::Unavailable,
        "this server holds no library: create one with library.create",
    )
    .with_reason(ErrorReason::NoLibrary)
}

/// What an import stored as its result, read back.
fn stored_result<T: serde::de::DeserializeOwned>(
    method: &str,
    written: &ritornel_engine::Written,
) -> Result<T, RpcError> {
    serde_json::from_str(&written.result_json).map_err(|error| {
        RpcError::new(
            ErrorCode::Internal,
            format!("the stored result of {method} could not be read: {error}"),
        )
    })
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

    /// The same, to open another core on.
    #[cfg(all(test, feature = "musicbrainz"))]
    pub(crate) fn server_handle(&self) -> Arc<ServerStore> {
        Arc::clone(&self.server)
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
        self.with_stores(|stores| {
            let library = self.library_in(stores)?;
            Some(work(stores.server(), &library))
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
        // `library.coverage` says whether any scan is due, which is neither while one runs.
        if changed.kind == "scan" && changed.state != ritornel_engine::JobState::Running {
            self.provider_hints().changed();
        }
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
            let show_paths = session.has(&ritornel_contract::Permission::FoldersManage);
            session.publish(Event::Jobs(Box::new(JobsEvent {
                job: job_for(changed, show_paths),
            })));
        }
    }

    /// Runs `work` on the library, or says this server holds none.
    pub(super) fn library<T>(
        &self,
        stores: &Stores,
        work: impl FnOnce(&Arc<LibraryStore>) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let library = self.library_in(stores).ok_or_else(no_library)?;
        work(&library)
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
        let sources = self.library(stores, |library| library.sources().map_err(in_library))?;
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

    /// Records `(name, path)` in `server.db` and runs the paired `library.db`
    /// write under `writing_both_in`, rolling back a newly inserted root if
    /// the library write fails. Callers hold `stores.registering`.
    fn with_root_write(
        &self,
        stores: &Stores,
        method: &'static str,
        name: &str,
        path: &str,
        write_library: impl FnOnce(
            &LibraryStore,
        ) -> Result<ritornel_engine::Written, ritornel_engine::Error>,
    ) -> Result<ritornel_engine::Written, RpcError> {
        self.writing_both_in(stores, |server, library| {
            let inserted = server.add_root(name, path).map_err(stored)?;
            match write_library(library) {
                Ok(written) => Ok(written),
                Err(error) => {
                    if inserted && let Err(rollback) = server.remove_root(name, path) {
                        tracing::warn!(
                            %rollback,
                            root = %name,
                            method,
                            "could not roll back newly added root after library write failed"
                        );
                    }
                    Err(in_library(error))
                }
            }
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
        let replayed = self.library(stores, |library| {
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
        self.library(stores, |library| {
            self.check_source_folder(stores.server(), library, &resolved)
        })?;
        let request = WriteRequest {
            method: SourcesAdd::NAME,
            command: Some(command),
            client: session.client(),
        };
        let (command_id, name, path) = (params.command_id, name, params.path.clone());
        let written = self.with_root_write(stores, SourcesAdd::NAME, &name, &path, |library| {
            let receipt_path = path.clone();
            let receipt = move |source: &ritornel_engine::Source, rev: i64| {
                let added = SourceAdded {
                    receipt: Receipt::done(command_id, Some(revision(rev))),
                    source: Source {
                        source_id: source.public_id.into(),
                        name: source.name.clone(),
                        kind: SourceKind::Folder,
                        path: Some(receipt_path),
                    },
                };
                // Writing these few fields cannot fail. If it did, the
                // result would not read back, and the call would say so.
                serde_json::to_string(&added).unwrap_or_default()
            };
            library.add_source(request, &name, receipt)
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
        let (folders, last) = self.library(stores, |library| {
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
                .and_then(|json| serde_json::from_str(&json).ok()),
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
        let replayed = self.library(stores, |library| {
            library.replay(&command).map_err(in_library)
        })?;
        if let Some(written) = replayed {
            return stored_result(ImagesImport::NAME, &written);
        }
        let name = root(&params.name, &params.path)?;
        // Checked once, before the root is recorded, so a folder refused
        // leaves its name free and none is refused after. Run outside
        // `stores.registering` so slow or offline picture folders do not stall
        // `sources.add` or `devices.addFolder`.
        let folder =
            ritornel_engine::check_picture_folder(Path::new(&params.path)).map_err(|error| {
                RpcError::new(ErrorCode::Invalid, error.to_string()).with_detail("field", "path")
            })?;
        let request = WriteRequest {
            method: ImagesImport::NAME,
            command: Some(command),
            client: session.client(),
        };
        let command_id = params.command_id;
        // Serialize root registration and rollback with `sources.add` and
        // `devices.addFolder`, keeping `registering -> writing_both -> library`.
        let _registering = lock(&stores.registering);
        let written =
            self.with_root_write(stores, ImagesImport::NAME, &name, &params.path, |library| {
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
                    serde_json::to_string(&imported).unwrap_or_default()
                };
                library.import_artist_pictures(request, &name, &folder, receipt)
            })?;
        self.wake_color_fill();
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
        let source = self
            .library(stores, |library| {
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
            params_json: serde_json::json!({ "sourceId": SourceId::from(source.public_id) })
                .to_string(),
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
        // A folder shows how its last scan went, whatever has run since.
        let jobs = stores.server.jobs_keeping(LISTED, "scan").map_err(stored)?;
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
        let mut detail = JobDetail {
            transcodes: transcodes(&found, show_paths)?,
            job: job_for(&found, show_paths),
            failed_items: Vec::new(),
        };
        if !show_paths {
            return Ok(detail);
        }
        // Each of them, as far as one message has room.
        let mut left = MOST_IN_A_DETAIL.saturating_sub(json_bytes(&detail)?);
        let mut after = 0;
        loop {
            let items = stores.server.failed_job_items(found.id, after, LISTED);
            let items = items.map_err(stored)?;
            let is_last = items.len() < LISTED as usize;
            for (row, item, why) in items {
                after = row;
                let item = JobItem { item, detail: why };
                let bytes = json_bytes(&item)? + 1;
                if bytes > left {
                    return Ok(detail);
                }
                left -= bytes;
                detail.failed_items.push(item);
            }
            if is_last {
                return Ok(detail);
            }
        }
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
    ) -> Result<JobCanceled, RpcError> {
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
        let show_paths = session.has(&ritornel_contract::Permission::FoldersManage);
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
            if asked.state == JobState::Canceled {
                crate::devices::cancelled_unclaimed(self, stores, &asked);
            } else if !asked.state.ended() {
                crate::devices::stopping(self, &asked);
            }
        }
        #[cfg(feature = "discs")]
        if crate::discs::is_disc_job(&found.kind) {
            if asked.state == JobState::Canceled {
                crate::discs::cancelled_unclaimed(self, &asked);
            } else if !asked.state.ended() {
                crate::discs::stopping(self, &asked);
            }
        }
        Ok(JobCanceled {
            receipt: if asked.state.ended() {
                Receipt::done(params.command_id, None)
            } else {
                Receipt::accepted(params.command_id, None)
            },
            job: job_for(&asked, show_paths),
        })
    }

    pub(super) fn library_stats(&self, stores: &Stores) -> Result<LibraryStats, RpcError> {
        self.library(stores, |library| library.stats().map_err(in_library))
    }

    /// `ops.identityReview`: the bindings marked for review.
    pub(super) fn identity_review(&self, stores: &Stores) -> Result<ReviewList, RpcError> {
        self.library(stores, |library| library.review().map_err(in_library))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(kind: &str, state: JobState) -> ritornel_engine::Job {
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

    /// Each item that failed, as far as one message holds them.
    #[test]
    fn detail_has_every_failed_item_that_fits() {
        let (core, _scratch) = crate::testing::core();
        for (index, count, length) in [(1, 250, 20), (2, 300, 8_000)] {
            let id = ritornel_contract::Id::from_bytes([index; 16]);
            let detail = core.with_stores(|stores| {
                let command = Command {
                    id,
                    fingerprint: ritornel_engine::Fingerprint::of("test.scan", &[]),
                };
                let new = NewJob {
                    kind: "scan",
                    dedupe_key: index.to_string(),
                    target: core.server_id(),
                    target_kind: "server",
                    params_json: "{}".to_owned(),
                    session: None,
                };
                let (job, _) = stores.server.start_job(command, "test.scan", new).unwrap();
                let items = (0..count).map(|of| (of.to_string(), "failed", "x".repeat(length)));
                stores
                    .server
                    .add_job_items(job.id, items.collect())
                    .unwrap();
                let params = JobGetParams {
                    job_id: job.public_id.into(),
                };
                let hidden = core.jobs_get(stores, &params, false).unwrap();
                assert!(hidden.failed_items.is_empty());
                core.jobs_get(stores, &params, true).unwrap()
            });
            let detail = detail.unwrap();
            let items = detail
                .failed_items
                .iter()
                .map(|of| of.item.parse::<usize>());
            let items: Vec<usize> = items.map(Result::unwrap).collect();
            assert_eq!(items, (0..items.len()).collect::<Vec<_>>());
            let bytes = json_bytes(&detail).unwrap();
            assert!(bytes <= MOST_IN_A_DETAIL);
            let is_whole = items.len() == count;
            assert_eq!(is_whole, length == 20);
            // No more would fit.
            assert!(is_whole || bytes + length + 50 > MOST_IN_A_DETAIL);
        }
    }

    #[test]
    fn a_job_shows_no_path_to_a_session_without_folders() {
        let mut scanning = job("scan", JobState::Running);
        scanning.label = Some("Invented Artist/Invented Album/01 Song.flac".to_owned());
        scanning.error = Some("/srv/invented/music: permission denied".to_owned());
        let shown = job_for(&scanning, true);
        assert!(shown.label.is_some() && shown.error.is_some());
        let hidden = job_for(&scanning, false);
        assert_eq!((hidden.label, hidden.error), (None, None));
    }

    #[test]
    fn transcode_outcome_with_unknown_reason_is_read_as_stored() {
        use ritornel_contract::{TranscodeBlocked, TranscodeItem, TranscodeOutcome};
        let items = [TranscodeItem {
            track_id: ritornel_contract::Id::from_bytes([2; 16]).into(),
            outcome: TranscodeOutcome::Blocked {
                reason: TranscodeBlocked::parse("no_gpu"),
            },
        }];
        let mut done = job(ENCODE_JOB, JobState::Succeeded);
        done.checkpoint_json = Some(serde_json::to_string(&items).unwrap());
        assert_eq!(transcodes(&done, true).unwrap(), items);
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
