//! Hub-local transcode jobs and the cache served to linked clients.

use super::settings::set_by;
use super::{Core, Stores};
use crate::session::Session;
use ritornel_contract::methods::{Method, TranscodeRun};
use ritornel_contract::transcode::{
    EncoderCapability, JobStarted, TranscodeBlocked, TranscodeItem, TranscodeOutcome,
    TranscodeParams, TranscodeRunParams, TranscodeStatus,
};
use ritornel_contract::{ErrorCode, Id, Receipt, RpcError, Setting};
use ritornel_engine::transcode::{
    EncodeItem, Encoder, EncoderId, Encoding, FlacEncoder, LameEncoder, MasterChoice, OpusEncoder,
    Profile, Target, TranscodePool,
};
use ritornel_engine::{
    Command, Error, JobCancel, JobState, JobStop, LibraryStore, NewJob, Progress, ServerStore,
};
use std::path::PathBuf;
use std::sync::{Arc, Weak, atomic::AtomicBool};

/// The kinds of the jobs `transcode.run` starts, as they are stored.
pub(crate) const ENCODE_JOB: &str = "transcode.start";
pub(crate) const PRUNE_JOB: &str = "transcode.prune";

#[derive(Debug)]
pub(crate) struct Transcodes {
    pub(crate) pool: Arc<TranscodePool>,
    pub(crate) config: crate::TranscodeConfig,
    pub(crate) encoders: Vec<EncoderId>,
    pub(crate) origins: crate::Origins,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct BatchRequest {
    appearances: Vec<Id>,
    profile: Profile,
}

/// What came of one appearance of an encode batch, as `job.checkpoint_json`
/// keeps it: by its bare appearance ID, as it always has.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeptItem {
    appearance_id: Id,
    #[serde(flatten)]
    outcome: TranscodeOutcome,
}

impl From<KeptItem> for TranscodeItem {
    fn from(kept: KeptItem) -> Self {
        Self {
            track_id: kept.appearance_id.into(),
            outcome: kept.outcome,
        }
    }
}

/// What is to be done for one appearance of a batch.
enum Planned {
    Encode(EncodeItem),
    Settled(TranscodeOutcome),
}

impl Core {
    pub(crate) fn transcodes(&self) -> Option<Arc<Transcodes>> {
        self.services.transcodes.as_ref().and_then(Weak::upgrade)
    }

    pub(super) fn transcode_status(
        &self,
        stores: &Stores,
    ) -> Result<Option<TranscodeStatus>, RpcError> {
        let Some(s) = self.transcodes() else {
            return Ok(None);
        };
        let (used_bytes, derivatives) = s
            .pool
            .cache()
            .usage(stores.server())
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        Ok(Some(TranscodeStatus {
            used_bytes,
            derivatives,
            budget_bytes: Setting {
                value: s.config.budget,
                set_by: set_by(s.origins.transcode_cache_size),
            },
            workers: Setting {
                value: u32::try_from(s.config.workers.get())
                    .map_err(|_| RpcError::new(ErrorCode::Internal, "worker count out of range"))?,
                set_by: set_by(s.origins.transcode_workers),
            },
            profiles: Setting {
                value: s
                    .config
                    .profiles
                    .iter()
                    .map(|(name, profile)| (name.clone(), (*profile).into()))
                    .collect(),
                set_by: set_by(s.origins.transcode_profiles),
            },
            encoders: s
                .encoders
                .iter()
                .map(|e| EncoderCapability {
                    family: e.family.into(),
                    version: e.version.clone(),
                    formats: match e.family {
                        "lame" => vec!["mp3".into()],
                        "opusenc" => vec!["opus".into()],
                        "flac" => vec!["flac".into()],
                        _ => Vec::new(),
                    },
                })
                .collect(),
        }))
    }

    /// `transcode.run`: an encode or a prune, each a job.
    pub(super) fn transcode_run(
        &self,
        stores: &Stores,
        session: &Session,
        p: &TranscodeRunParams,
        show_paths: bool,
    ) -> Result<JobStarted, RpcError> {
        match p {
            TranscodeRunParams::Encode(encode) => {
                self.enqueue_transcode(stores, session, p, ENCODE_JOB, show_paths, || {
                    self.batch_request(encode)
                })
            }
            TranscodeRunParams::Prune(_) => self.enqueue_transcode(
                stores,
                session,
                p,
                PRUNE_JOB,
                show_paths,
                || Ok("{}".into()),
            ),
        }
    }

    fn batch_request(&self, p: &TranscodeParams) -> Result<String, RpcError> {
        let service = self.transcodes().ok_or_else(|| {
            RpcError::new(ErrorCode::Unavailable, "transcode pool is unavailable")
        })?;
        if p.track_ids.is_empty() || p.track_ids.len() > 128 {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "select 1 to 128 appearances",
            ));
        }
        let profile = *service
            .config
            .profiles
            .get(&p.profile)
            .ok_or_else(|| RpcError::new(ErrorCode::Invalid, "unknown transcode profile"))?;
        let request = BatchRequest {
            appearances: p.track_ids.iter().map(|&id| id.into()).collect::<Vec<_>>(),
            profile,
        };
        serde_json::to_string(&request)
            .map_err(|_| RpcError::new(ErrorCode::Internal, "cannot serialize transcode request"))
    }

    fn enqueue_transcode(
        &self,
        stores: &Stores,
        session: &Session,
        p: &TranscodeRunParams,
        kind: &'static str,
        show_paths: bool,
        request: impl FnOnce() -> Result<String, RpcError>,
    ) -> Result<JobStarted, RpcError> {
        let key = p.command_id();
        let command = Command {
            id: key.into(),
            fingerprint: super::fingerprint::<TranscodeRun>(p)?,
        };
        let response = |job: &ritornel_engine::Job| JobStarted {
            receipt: Receipt::accepted(key, None),
            job: super::calls::job_for(job, show_paths),
        };
        // A retry can arrive after a startup profile was renamed or removed.
        if let Some(job) = stores
            .server()
            .job_of_command(command)
            .map_err(|e| super::failed(crate::Error::Store(e)))?
        {
            return Ok(response(&job));
        }
        Self::library(stores, |_| Ok(()))?;
        let json = request()?;
        let (saved, created) = stores
            .server()
            .start_job(
                command,
                TranscodeRun::NAME,
                NewJob {
                    kind,
                    dedupe_key: Id::from(key).to_string(),
                    params_json: json,
                    target_kind: "server",
                    target: self.server_id,
                    session: session.public_id(),
                },
            )
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        if created {
            self.publish_stored_job(stores, &saved)
        }
        self.jobs.wake();
        Ok(response(&saved))
    }

    pub(crate) fn run_transcode(&self, job: ritornel_engine::Job, shutdown: &Arc<AtomicBool>) {
        let Some(result) = crate::jobs::cancel_handle(self, job.id, shutdown) else {
            return;
        };
        let outcome = result.map_err(Arc::new).and_then(|cancel| {
            let s = self.transcodes().ok_or(Error::WriterStopped)?;
            if let Some(stop) = cancel.stopped() {
                return Err(Arc::new(Error::JobStopped(stop)));
            }
            if job.kind == PRUNE_JOB {
                self.with_stores(|stores| s.pool.cache().prune_unpinned(stores.server()))
                    .ok_or(Error::WriterStopped)??;
                return Ok(());
            }
            let request: BatchRequest =
                serde_json::from_str(&job.params_json).map_err(Error::Json)?;
            let planned = self
                .with_library(|store, lib| s.plan(lib, store, self.server_id, &request, &cancel))
                .ok_or(Error::NoLibrary)??;
            let mut outcomes: Vec<Option<TranscodeOutcome>> = Vec::new();
            let (mut at, mut items) = (Vec::new(), Vec::new());
            for (index, one) in planned.into_iter().enumerate() {
                outcomes.push(match one {
                    Planned::Settled(outcome) => Some(outcome),
                    Planned::Encode(item) => {
                        at.push(index);
                        items.push(item);
                        None
                    }
                });
            }
            let total = outcomes.len() as i64;
            let runtime = self.runtime.as_ref().ok_or(Error::WriterStopped)?;
            let mut progress = Progress {
                done: total - items.len() as i64,
                total: Some(total),
                failed: outcomes.iter().flatten().filter(|o| unsent(o)).count() as i64,
                ..Default::default()
            };
            let mut saved = std::time::Instant::now();
            // Each encode is let go as soon as it is known of: the cache
            // keeps what its budget has room for.
            runtime.block_on(s.pool.encode_batch(items, &cancel, |index, result| {
                let outcome = match result {
                    Ok(encoded) => {
                        let entry = encoded.entry();
                        progress.bytes = progress
                            .bytes
                            .saturating_add(i64::try_from(entry.size_bytes).unwrap_or(i64::MAX));
                        TranscodeOutcome::Encoded {
                            key: entry.key().to_hex().to_string(),
                            size_bytes: entry.size_bytes,
                            file_hash: entry.file_hash.to_hex().to_string(),
                            sampled_hash: entry.sampled_hash.to_hex().to_string(),
                        }
                    }
                    Err(error) => TranscodeOutcome::Failed {
                        reason: error.to_string(),
                    },
                };
                progress.done += 1;
                progress.failed += i64::from(unsent(&outcome));
                if let Some(slot) = at.get(index).and_then(|place| outcomes.get_mut(*place)) {
                    *slot = Some(outcome);
                }
                if saved.elapsed() >= crate::jobs::SAVE_EVERY {
                    saved = std::time::Instant::now();
                    if let Some(Ok(job)) =
                        self.with_stores(|s| s.server().save_progress(job.id, progress.clone()))
                    {
                        self.publish_job(&job);
                    }
                }
            }))?;
            let items: Vec<_> = request
                .appearances
                .into_iter()
                .zip(outcomes.into_iter().flatten())
                .map(|(appearance_id, outcome)| KeptItem {
                    appearance_id,
                    outcome,
                })
                .collect();
            progress.step = 1;
            progress.checkpoint_json = Some(serde_json::to_string(&items).map_err(Error::Json)?);
            self.with_stores(|stores| stores.server().save_progress(job.id, progress))
                .ok_or(Error::WriterStopped)??;
            Ok(())
        });
        let (state, error) = match outcome {
            Ok(()) => (JobState::Succeeded, None),
            Err(e) => match e.as_ref() {
                Error::JobStopped(JobStop::Shutdown) => return,
                Error::JobStopped(JobStop::Cancelled) => (JobState::Cancelled, None),
                e => (JobState::Failed, Some(e.to_string())),
            },
        };
        if let Some(Ok(job)) = self.with_stores(|s| s.server().finish_job(job.id, state, error)) {
            self.publish_job(&job);
        }
    }
}

/// Whether an outcome leaves its track with nothing to send.
fn unsent(outcome: &TranscodeOutcome) -> bool {
    matches!(
        outcome,
        TranscodeOutcome::Blocked { .. } | TranscodeOutcome::Failed { .. }
    )
}

impl Transcodes {
    /// The encoder a profile is encoded with, if this server has it.
    pub(crate) fn encoder(&self, target: Target) -> Option<(Arc<dyn Encoder>, &EncoderId)> {
        let (backend, family): (Arc<dyn Encoder>, &str) = match target {
            Target::Mp3 { .. } => (Arc::new(LameEncoder), "lame"),
            Target::Opus { .. } => (Arc::new(OpusEncoder), "opusenc"),
            Target::Flac {} => (Arc::new(FlacEncoder), "flac"),
        };
        let id = self.encoders.iter().find(|e| e.family == family)?;
        Some((backend, id))
    }

    /// What is to be done for each appearance, in order. No master is opened.
    fn plan(
        &self,
        library: &LibraryStore,
        store: &ServerStore,
        server: Id,
        request: &BatchRequest,
        cancel: &JobCancel,
    ) -> Result<Vec<Planned>, Error> {
        let roots = store.roots()?;
        let paths = roots
            .iter()
            .map(|(n, p)| (n.clone(), PathBuf::from(p)))
            .collect();
        let encoder = self.encoder(request.profile.target);
        let mut planned = Vec::new();
        for id in &request.appearances {
            if let Some(stop) = cancel.stopped() {
                return Err(Error::JobStopped(stop));
            }
            // Whoever sends it says what it plays: here, all that can be
            // sent as it is.
            let choice =
                library.transcode_master(*id, server, &paths, request.profile, |_| true)?;
            planned.push(match (choice, &encoder) {
                (MasterChoice::Encode(master), Some((backend, id))) => {
                    Planned::Encode(EncodeItem {
                        master,
                        encoding: Encoding {
                            backend: backend.clone(),
                            id: (*id).clone(),
                            profile: request.profile,
                        },
                    })
                }
                (MasterChoice::Encode(_), None) => Planned::Settled(TranscodeOutcome::Blocked {
                    reason: TranscodeBlocked::NoEncoder,
                }),
                (MasterChoice::PassThrough(..), _) => {
                    Planned::Settled(TranscodeOutcome::PassedThrough)
                }
                (MasterChoice::Blocked(reason), _) => {
                    Planned::Settled(TranscodeOutcome::Blocked { reason })
                }
            });
        }
        Ok(planned)
    }
}
