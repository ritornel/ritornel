//! Dedicated drive worker execution for durable `discs.*` jobs.

use std::collections::{BTreeSet, HashMap};
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ritornel_contract::{
    AutoTrigger, DiscC2Mode, DiscCalibrateCheck, DiscDriveState, DiscEffectiveOptions,
    DiscKeepExpectedState, DiscLookupAction, DiscLookupSource, DiscManualMetadata, DiscPhase,
    DiscTrackDetail, DiscTrackState, Id, ReleaseId,
};
use ritornel_engine::{Job, JobState, JobStop};
use ritornel_rip::accuraterip::Pressing;
use ritornel_rip::album::{self, Album};
use ritornel_rip::calibrate::{
    self, AccurateStreamResult, CacheProfile, CalibratedOffset, OffsetCalibration,
};
use ritornel_rip::cdtext;
use ritornel_rip::drive::{Fault, Model};
use ritornel_rip::extract::{self, Event, Options, Phase, Rip, State, Watch};
use ritornel_rip::log::LookupSummary;
use ritornel_rip::lookup::{Cover, KnownWithStatus, LookupOutcome, LookupPolicy};
use ritornel_rip::toc::DiscToc;
use ritornel_rip::verify::{self, DatabaseVerificationStatus, VerifyReport};
use ritornel_rip::write::{
    self, About, DriveLogInfo, WriteOptions, next_free_destination, publish_staged_dir,
    stage_to_dir,
};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use super::types::{self, StoredRipReport};
use super::{DENIED, Discs, Loaded, Place, lock};
use crate::discs_store::SCHEMA_VERSION;
use crate::discs_store::profiles::{DriveKey, DriveOverrides, DriveProfile, KeyDiscProof};
use crate::discs_store::workspace::{
    ArtifactHash, FrozenPlan, PublishTarget, WorkspaceState, clean_owned_stage_for_rip,
};
use crate::dispatch::Core;
use crate::watch::Rescan;

pub(crate) const JOB_RIP: &str = "discs.rip";
pub(crate) const JOB_KEEP: &str = "discs.keep";
pub(crate) const JOB_LOOKUP: &str = "discs.lookup";
pub(crate) const JOB_CALIBRATE: &str = "discs.calibrate";
pub(crate) const JOB_VERIFY: &str = "discs.verify";

pub(crate) const ALL_JOBS: [&str; 5] = [JOB_RIP, JOB_KEEP, JOB_LOOKUP, JOB_CALIBRATE, JOB_VERIFY];

pub(crate) fn is_disc_job(kind: &str) -> bool {
    ALL_JOBS.contains(&kind)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RipJobParams {
    pub(crate) drive: String,
    pub(crate) drive_key: String,
    pub(crate) media_rev: u64,
    pub(crate) disc_id: String,
    pub(crate) rip_id: String,
    pub(crate) retry: bool,
    pub(crate) offline: bool,
    pub(crate) edition: Option<String>,
    pub(crate) manual_metadata: Option<DiscManualMetadata>,
    pub(crate) tracks: Option<Vec<u8>>,
    pub(crate) options: DiscEffectiveOptions,
    pub(crate) naming_template: String,
    pub(crate) dest_folder: PathBuf,
    #[serde(default)]
    pub(crate) dest_source_root: PathBuf,
    pub(crate) dest_root: String,
    pub(crate) dest_source: Id,
    pub(crate) library_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeepJobParams {
    pub(crate) rip_id: String,
    pub(crate) expected_state: DiscKeepExpectedState,
    pub(crate) edition: Option<String>,
    pub(crate) manual_metadata: Option<DiscManualMetadata>,
    pub(crate) naming_template: String,
    pub(crate) dest_folder: PathBuf,
    #[serde(default)]
    pub(crate) dest_source_root: PathBuf,
    pub(crate) dest_root: String,
    pub(crate) dest_source: Id,
    pub(crate) library_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LookupJobParams {
    pub(crate) drive: String,
    pub(crate) media_rev: u64,
    pub(crate) action: DiscLookupAction,
    pub(crate) source: Option<DiscLookupSource>,
    pub(crate) release: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CalibrateJobParams {
    pub(crate) drive: String,
    pub(crate) drive_key: String,
    pub(crate) media_rev: u64,
    pub(crate) checks: Vec<DiscCalibrateCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VerifyJobParams {
    pub(crate) rip_id: Option<String>,
    pub(crate) release_id: Option<ReleaseId>,
    pub(crate) directories: Vec<PathBuf>,
    pub(crate) offline: bool,
}

/// Hands a claimed disc job off to a dedicated worker thread so disc I/O never
/// blocks library scans or other jobs.
pub(crate) fn start_job(core: &Arc<Core>, job: Job, shutdown: &Arc<AtomicBool>) {
    let job_id = job.public_id;
    let stop_flag = Arc::new(AtomicBool::new(false));
    core.discs().register_cancel(job_id, Arc::clone(&stop_flag));

    let worker_core = Arc::clone(core);
    let worker_shutdown = Arc::clone(shutdown);
    let worker_stop = Arc::clone(&stop_flag);
    let job_row = job.id;
    let kind = job.kind.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("ritornel-{kind}"))
        .spawn(move || {
            crate::jobs::caught(&worker_core, job, |claimed| {
                dispatch_worker(&worker_core, claimed, &worker_shutdown, &worker_stop);
            });
            worker_core.discs().release_job_ops(job_id);
            worker_core.discs().unregister_cancel(job_id);
        });
    match spawned {
        Ok(handle) => core.discs().track_thread(handle),
        Err(error) => {
            core.discs().release_job_ops(job_id);
            core.discs().unregister_cancel(job_id);
            let msg = format!("the disc worker thread could not start: {error}");
            finish_job(core, (job_row, job_id), JobState::Failed, Some(msg), None);
        }
    }
}

/// Signals a running disc job to stop promptly.
pub(crate) fn stopping(core: &Core, job: &Job) {
    core.discs().trigger_cancel(job.public_id);
}

/// Reverts slot/workspace state when a queued disc job is canceled before being
/// claimed by the worker. Restores `Held`/`SavedUnimported`/`Interrupted` slot
/// states BEFORE `release_job_ops` clears `active_job_id`.
pub(crate) fn cancelled_unclaimed(core: &Core, job: &Job) {
    let discs = core.discs();
    let workspaces = discs.store().workspaces();
    let now = crate::logs::utc(core.now_ms());
    let wire_id = job.public_id.into();
    match job.kind.as_str() {
        JOB_RIP => {
            if let Ok(params) = serde_json::from_str::<RipJobParams>(&job.params_json) {
                if params.retry {
                    let _ = workspaces.revert_to_held(&params.rip_id, None, &now);
                }
                let restored_state = if params.retry {
                    workspaces
                        .load(&params.rip_id)
                        .ok()
                        .map(|m| types::map_workspace_state(m.state))
                        .unwrap_or(DiscDriveState::Held)
                } else {
                    DiscDriveState::Ready
                };
                let mut seen = lock(discs.state());
                for slot in &mut seen.slots {
                    if slot.active_job_id == Some(wire_id) {
                        slot.active_job_id = None;
                        slot.phase = None;
                        slot.progress_percent = None;
                        slot.speed_x100 = None;
                        slot.remaining = None;
                        slot.away = false;
                        if params.retry {
                            slot.state = restored_state.clone();
                        } else {
                            if slot.rip_id.as_deref() == Some(params.rip_id.as_str()) {
                                slot.rip_id = None;
                            }
                            slot.state = if slot.disc.is_some() {
                                DiscDriveState::Ready
                            } else {
                                DiscDriveState::Empty
                            };
                        }
                    }
                }
                drop(seen);
                discs.release_job_ops(job.public_id);
                discs.emit_now(core);
                return;
            }
        }
        JOB_KEEP => {
            if let Ok(params) = serde_json::from_str::<KeepJobParams>(&job.params_json) {
                let fallback = match params.expected_state {
                    DiscKeepExpectedState::Held => DiscDriveState::Held,
                    DiscKeepExpectedState::SavedUnimported => DiscDriveState::SavedUnimported,
                };
                let restored_state = workspaces
                    .load(&params.rip_id)
                    .ok()
                    .map(|m| types::map_workspace_state(m.state))
                    .filter(|s| {
                        matches!(
                            s,
                            DiscDriveState::Held
                                | DiscDriveState::SavedUnimported
                                | DiscDriveState::Interrupted
                        )
                    })
                    .unwrap_or(fallback);
                let mut seen = lock(discs.state());
                for slot in &mut seen.slots {
                    if slot.active_job_id == Some(wire_id) {
                        slot.active_job_id = None;
                        slot.phase = None;
                        slot.progress_percent = None;
                        slot.speed_x100 = None;
                        slot.remaining = None;
                        slot.away = false;
                        slot.state = restored_state.clone();
                    }
                }
                drop(seen);
                discs.release_job_ops(job.public_id);
                discs.emit_now(core);
                return;
            }
        }
        JOB_LOOKUP | JOB_CALIBRATE => {
            let mut seen = lock(discs.state());
            for slot in &mut seen.slots {
                if slot.active_job_id == Some(wire_id) {
                    slot.active_job_id = None;
                    slot.phase = None;
                    slot.away = false;
                    let held_state = slot.rip_id.as_deref().and_then(|rip_id| {
                        let m = workspaces.load(rip_id).ok()?;
                        let mapped = types::map_workspace_state(m.state);
                        matches!(
                            mapped,
                            DiscDriveState::Held
                                | DiscDriveState::SavedUnimported
                                | DiscDriveState::Interrupted
                        )
                        .then_some(mapped)
                    });
                    slot.state = held_state.unwrap_or_else(|| {
                        if slot.disc.is_some() {
                            DiscDriveState::Ready
                        } else {
                            DiscDriveState::Empty
                        }
                    });
                }
            }
            drop(seen);
            discs.release_job_ops(job.public_id);
            discs.emit_now(core);
            return;
        }
        _ => {}
    }
    discs.release_job_ops(job.public_id);
}

fn dispatch_worker(core: &Arc<Core>, job: Job, shutdown: &Arc<AtomicBool>, stop: &Arc<AtomicBool>) {
    let job_key = (job.id, job.public_id);
    let cancel = match crate::jobs::cancel_handle(core, job.id, shutdown) {
        Some(Ok(handle)) => handle,
        Some(Err(err)) => {
            return finish_job(core, job_key, JobState::Failed, Some(err.to_string()), None);
        }
        None => return,
    };
    if is_canceled(&cancel, stop) {
        cancelled_unclaimed(core, &job);
        return finish_job(core, job_key, JobState::Canceled, None, None);
    }
    match job.kind.as_str() {
        JOB_RIP => run_rip_job(core, job, &cancel, stop),
        JOB_KEEP => run_keep_job(core, job, &cancel, stop),
        JOB_LOOKUP => run_lookup_job(core, job, &cancel, stop),
        JOB_CALIBRATE => run_calibrate_job(core, job, &cancel, stop),
        JOB_VERIFY => run_verify_job(core, job, &cancel, stop),
        other => {
            finish_job(
                core,
                job_key,
                JobState::Failed,
                Some(format!("unknown disc job kind: {other}")),
                None,
            );
        }
    }
}

fn is_canceled(cancel: &ritornel_engine::JobCancel, stop: &Arc<AtomicBool>) -> bool {
    stop.load(Ordering::Acquire) || cancel.stopped() == Some(JobStop::Cancelled)
}

fn is_stopping(cancel: &ritornel_engine::JobCancel, stop: &Arc<AtomicBool>) -> bool {
    stop.load(Ordering::Acquire) || cancel.stopped().is_some()
}

fn finish_job(
    core: &Core,
    (row, job_id): (i64, Id),
    state: JobState,
    error: Option<String>,
    checkpoint_json: Option<String>,
) {
    if let Some(checkpoint) = checkpoint_json {
        crate::jobs::until_saved(core, job_id, "a disc job's result", || {
            core.with_stores(|stores| {
                stores.server().save_progress(
                    row,
                    ritornel_engine::Progress {
                        step: 1,
                        checkpoint_json: Some(checkpoint.clone()),
                        done: i64::from(state == JobState::Succeeded),
                        total: Some(1),
                        bytes: 0,
                        failed: i64::from(state == JobState::Failed),
                        skipped: 0,
                        label: None,
                    },
                )
            })
        });
    }
    let ended = crate::jobs::until_saved(core, job_id, "a disc job's end", || {
        core.with_stores(|stores| stores.server().finish_job(row, state, error.clone()))
    });
    if let Some(job) = ended {
        core.discs().release_job_ops(job_id);
        info!(%job_id, kind = %job.kind, state = job.state.as_str(), "disc job ended");
        core.publish_job(&job);
    }
}

/// Lookup results produced by `perform_lookup`.
pub(crate) struct LookupOutcomeBundle {
    pub(crate) known: Option<KnownWithStatus>,
    pub(crate) albums: Option<LookupOutcome<Vec<Album>>>,
    pub(crate) cover: Option<(String, Cover, Vec<u8>)>,
    pub(crate) replace_albums: bool,
}

/// Ask the same archive client as the library, so pauses and request limits
/// also hold for rips. Only a front from this exact release may be written.
#[cfg(feature = "musicbrainz")]
pub(crate) fn edition_cover(core: &Core, album: &Album, policy: LookupPolicy) -> Option<Cover> {
    use ritornel_engine::credit_sources::RELEASE;
    use ritornel_source::{ExternalId, PictureKey, Priority};

    if !policy.online
        || !policy.cover_art
        || !album.has_cover
        || album.source != album::MetadataSource::MusicBrainz
    {
        return None;
    }
    let providers = core.providers();
    let source = providers
        .artwork
        .as_ref()?
        .sources
        .iter()
        .find(|source| source.description().key == "coverartarchive")?;
    let key = PictureKey::Id(ExternalId::new(RELEASE, &album.release_id));
    let rt = core.runtime()?;
    let priority = Priority::Interactive;
    let offers = rt.block_on(source.offers(&key, priority)).ok()?;
    let download = rt
        .block_on(source.download(offers.first()?, priority))
        .ok()??;
    let picture = download.decode().ok()?;
    Some(Cover {
        bytes: picture.bytes,
        mime: picture.media_type.to_owned(),
    })
}

#[cfg(not(feature = "musicbrainz"))]
pub(crate) fn edition_cover(_: &Core, _: &Album, _: LookupPolicy) -> Option<Cover> {
    None
}

fn first_cover(
    core: &Core,
    albums: &[Album],
    policy: LookupPolicy,
) -> Option<(String, Cover, Vec<u8>)> {
    let cover = edition_cover(core, albums.first()?, policy)?;
    let small = types::small_cover_jpeg(&cover.bytes)?;
    let id = types::edition_ids(albums).into_iter().next()?;
    Some((id, cover, small))
}

/// Runs a policy-enforcing lookup (never hits network when `policy.online == false`).
pub(crate) fn perform_lookup(
    core: &Core,
    toc: &DiscToc,
    policy: LookupPolicy,
    action: DiscLookupAction,
    source: Option<DiscLookupSource>,
    release: Option<&str>,
) -> LookupOutcomeBundle {
    let Some(lookup) = core.discs().lookup_client() else {
        return LookupOutcomeBundle {
            known: Some(KnownWithStatus::default()),
            albums: Some(LookupOutcome::Disabled),
            cover: None,
            replace_albums: false,
        };
    };
    let Some(rt) = core.runtime() else {
        return LookupOutcomeBundle {
            known: Some(KnownWithStatus::default()),
            albums: Some(LookupOutcome::Disabled),
            cover: None,
            replace_albums: false,
        };
    };
    let providers = core.providers();
    let audio_tracks = toc.audio().len();
    let disc_id = toc.musicbrainz();

    match action {
        DiscLookupAction::Identify | DiscLookupAction::Refresh => {
            let catalogue = &providers.catalogue;
            let (known, mut albums_outcome) = rt.block_on(async {
                tokio::join!(
                    lookup.known_with_policy(toc, policy),
                    lookup.albums_with_policy(catalogue.as_deref(), toc, policy),
                )
            });
            let cover = if let LookupOutcome::Matched(ref mut albums) = albums_outcome {
                album::rank(albums, None);
                first_cover(core, albums, policy)
            } else {
                None
            };
            LookupOutcomeBundle {
                known: Some(known),
                albums: Some(albums_outcome),
                cover,
                replace_albums: action == DiscLookupAction::Refresh,
            }
        }
        DiscLookupAction::Fuzzy => {
            let disc_source = providers.online.as_ref().map(|of| &*of.discs);
            let mut albums_outcome = rt.block_on(lookup.fuzzy_albums(disc_source, toc, policy));
            if let LookupOutcome::Matched(ref mut albums) = albums_outcome {
                album::rank(albums, None);
            }
            LookupOutcomeBundle {
                known: None,
                albums: Some(albums_outcome),
                cover: None,
                replace_albums: false,
            }
        }
        DiscLookupAction::ResolveRelease => {
            let details_source = match source {
                Some(DiscLookupSource::MusicBrainz) => {
                    providers.online.as_ref().map(|of| &*of.details)
                }
                Some(DiscLookupSource::Discogs) => providers.discogs_details.as_deref(),
                None => None,
            };
            let rel_id = release.unwrap_or_default();
            let albums_outcome = rt.block_on(lookup.release_details(
                details_source,
                rel_id,
                audio_tracks,
                disc_id.as_deref(),
                policy,
            ));
            let cover = if let LookupOutcome::Matched(ref albums) = albums_outcome {
                first_cover(core, albums, policy)
            } else {
                None
            };
            LookupOutcomeBundle {
                known: None,
                albums: Some(albums_outcome),
                cover,
                replace_albums: false,
            }
        }
    }
}

pub(crate) fn apply_lookup_outcome(
    disc: &mut Loaded,
    bundle: LookupOutcomeBundle,
    in_library: bool,
    select_new: bool,
) {
    if let Some(known) = bundle.known {
        disc.accuraterip_status = types::map_lookup_outcome(&known.ar_outcome);
        disc.ctdb_status = types::map_lookup_outcome(&known.ctdb_outcome);
        if !known.known.pressings.is_empty() {
            disc.known.pressings = known.known.pressings;
        }
        if !known.known.entries.is_empty() {
            disc.known.entries = known.known.entries;
        }
    }
    if let Some(albums_outcome) = bundle.albums {
        disc.metadata_status = types::map_lookup_outcome(&albums_outcome);
        if let LookupOutcome::Matched(new_albums) = albums_outcome {
            if bundle.replace_albums {
                disc.albums = new_albums;
            } else {
                for album in new_albums {
                    if !disc
                        .albums
                        .iter()
                        .any(|a| a.release_id == album.release_id && a.disc == album.disc)
                    {
                        disc.albums.push(album);
                    }
                }
            }
            let ids = types::edition_ids(&disc.albums);
            if select_new || disc.selected_album().is_none() {
                disc.edition = ids.first().cloned();
            }
        }
    }
    if let Some((ed_id, cov, small)) = bundle.cover {
        disc.covers.insert(ed_id, (cov, small));
    }
    disc.in_library = in_library;
}

fn run_lookup_job(
    core: &Arc<Core>,
    job: Job,
    cancel: &ritornel_engine::JobCancel,
    stop: &Arc<AtomicBool>,
) {
    let job_key = (job.id, job.public_id);
    let params: LookupJobParams = match serde_json::from_str(&job.params_json) {
        Ok(p) => p,
        Err(e) => {
            return finish_job(core, job_key, JobState::Failed, Some(e.to_string()), None);
        }
    };
    let discs = core.discs();
    let snap = discs.with(&params.drive, |slot| {
        if slot.media_rev != params.media_rev {
            return None;
        }
        let restore_state = if slot.holds_rip() {
            slot.state.clone()
        } else {
            slot.state = DiscDriveState::Identifying;
            DiscDriveState::Ready
        };
        slot.problem = None;
        slot.disc.as_ref().map(|d| (d.toc.clone(), restore_state))
    });
    let Some(Some((toc, restore_state))) = snap else {
        clear_slot_job(discs, &params.drive, job.public_id, None);
        discs.emit_now(core);
        return finish_job(
            core,
            job_key,
            JobState::Failed,
            Some("the disc is no longer in the drive".to_owned()),
            None,
        );
    };
    discs.emit_now(core);

    if is_canceled(cancel, stop) {
        clear_slot_job(discs, &params.drive, job.public_id, Some(restore_state));
        discs.emit_now(core);
        return finish_job(core, job_key, JobState::Canceled, None, None);
    }

    let policy = core.disc_lookup_policy(false);
    let bundle = perform_lookup(
        core,
        &toc,
        policy,
        params.action,
        params.source,
        params.release.as_deref(),
    );

    if is_canceled(cancel, stop) {
        clear_slot_job(discs, &params.drive, job.public_id, Some(restore_state));
        discs.emit_now(core);
        return finish_job(core, job_key, JobState::Canceled, None, None);
    }

    let in_library = toc.musicbrainz().is_some_and(|id| core.has_disc(&id));
    let select_new = params.action == DiscLookupAction::ResolveRelease;
    discs.with(&params.drive, |slot| {
        if slot.media_rev == params.media_rev
            && let Some(disc) = slot.disc.as_mut()
            && disc.toc == toc
        {
            apply_lookup_outcome(disc, bundle, in_library, select_new);
        }
        if slot.active_job_id == Some(job.public_id.into()) {
            slot.active_job_id = None;
            slot.phase = None;
            if slot.state == DiscDriveState::Identifying {
                slot.state = restore_state.clone();
            }
        }
    });
    discs.emit_now(core);
    finish_job(core, job_key, JobState::Succeeded, None, None);
}

fn run_rip_job(
    core: &Arc<Core>,
    job: Job,
    cancel: &ritornel_engine::JobCancel,
    stop: &Arc<AtomicBool>,
) {
    let job_key = (job.id, job.public_id);
    let params: RipJobParams = match serde_json::from_str(&job.params_json) {
        Ok(p) => p,
        Err(e) => {
            return finish_job(core, job_key, JobState::Failed, Some(e.to_string()), None);
        }
    };
    let discs = core.discs();
    let workspaces = discs.store().workspaces();
    let now = crate::logs::utc(core.now_ms());

    // Snapshot drive & disc info.
    let snap = discs.with(&params.drive, |slot| {
        if slot.media_rev != params.media_rev {
            return None;
        }
        let disc = slot.disc.clone()?;
        slot.state = DiscDriveState::Ripping;
        slot.rip_id = Some(params.rip_id.clone());
        slot.problem = None;
        slot.phase = Some(DiscPhase::Reading);
        slot.progress_percent = Some(0);
        slot.speed_x100 = None;
        slot.remaining = None;
        Some((
            slot.disc_name.clone(),
            slot.model.clone(),
            slot.stable_id.clone(),
            slot.serial.clone(),
            disc,
        ))
    });
    let Some(Some((disc_name, model, stable_id, serial, mut disc))) = snap else {
        clear_slot_job(discs, &params.drive, job.public_id, None);
        discs.emit_now(core);
        return finish_job(
            core,
            job_key,
            JobState::Failed,
            Some("the disc is no longer in the drive".to_owned()),
            None,
        );
    };

    // Prepare workspace: either load held checkpoint for retry (reconstructing
    // options and album metadata strictly from FrozenPlan + committed report),
    // or create fresh.
    let mut effective_opts = params.options.clone();
    let mut naming_template = params.naming_template.clone();
    let mut prior_cover: Option<Cover> = None;

    let (prior_held, next_generation) = if params.retry {
        let loaded = (|| -> std::io::Result<(
            crate::discs_store::workspace::WorkspaceManifest,
            Rip,
            StoredRipReport,
            Option<Cover>,
            u32,
        )> {
            let manifest = workspaces.load(&params.rip_id)?;
            let active_gen = manifest.active_generation.as_ref().map(|g| g.generation);
            let next_gen = active_gen.unwrap_or(0) + 1;
            let mut loaded = workspaces.load_active_generation_files(&params.rip_id)?;
            let mut cover = loaded.cover.map(|(bytes, mime)| Cover { bytes, mime });
            let prior_report: StoredRipReport = match workspaces
                .load_published_report(&params.rip_id)
                .ok()
                .flatten()
                .and_then(|bytes| serde_json::from_slice::<StoredRipReport>(&bytes).ok())
                .filter(|persisted| persisted.generation == active_gen)
            {
                Some(persisted) => {
                    if persisted.cover_cleared {
                        cover = None;
                    } else if let Some(ref fname) = persisted.published_cover_file
                        && let Ok(Some(bytes)) =
                            workspaces.load_published_cover_file(&params.rip_id, fname)
                    {
                        let mime = persisted
                            .published_cover_mime
                            .clone()
                            .unwrap_or_else(|| types::sniff_image_mime(&bytes).to_owned());
                        cover = Some(Cover { bytes, mime });
                    }
                    persisted
                }
                None => serde_json::from_slice(&loaded.report).unwrap_or_default(),
            };
            // Copy into a writable working spool so the committed generation on
            // disk stays immutable if the retry fails or is canceled.
            let mut working_spool = tempfile::tempfile()?;
            std::io::copy(&mut loaded.spool, &mut working_spool)?;
            working_spool.seek(SeekFrom::Start(0))?;
            let rip = Rip::from_checkpoint(working_spool, &loaded.evidence)?;
            workspaces.mark_reading(&params.rip_id, &now)?;
            Ok((manifest, rip, prior_report, cover, next_gen))
        })();
        match loaded {
            Ok((manifest, rip, prior_report, cover, next_gen)) => {
                effective_opts = types::effective_options_from_plan(
                    &manifest,
                    prior_report.effective_options.as_ref(),
                );
                naming_template = manifest.plan.naming_template.clone();
                // Restore frozen album metadata & editions STRICTLY from FrozenPlan +
                // committed report — never prefer live slot albums, never inherit a
                // newly selected live edition, and never resurrect manual_metadata
                // that a prior keep(edition) superseded in FrozenPlan!
                disc.albums = prior_report.editions.clone();
                disc.covers.clear();
                disc.barcode = prior_report.barcode.clone();
                let frozen_manual: Option<DiscManualMetadata> = manifest
                    .plan
                    .manual_metadata
                    .as_ref()
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                if let Some(manual) = frozen_manual {
                    disc.manual_metadata = Some(manual);
                    disc.edition = None;
                    disc.chosen = true;
                } else if let Some(ed) = manifest.plan.selected_edition.clone() {
                    disc.edition = Some(ed.clone());
                    disc.manual_metadata = None;
                    disc.chosen = true;
                    let saved_cov_ed = if prior_report.cover_cleared {
                        None
                    } else {
                        prior_report.cover_edition.as_deref().or_else(|| {
                            prior_report
                                .has_cover
                                .then_some(prior_report.selected_edition.as_deref())
                                .flatten()
                        })
                    };
                    if saved_cov_ed == Some(ed.as_str())
                        && let Some(cov) = cover
                    {
                        if let Some(small) = types::small_cover_jpeg(&cov.bytes) {
                            disc.covers.insert(ed, (cov.clone(), small));
                        }
                        prior_cover = Some(cov);
                    }
                } else {
                    // Original rip was unidentified: stay strictly unidentified
                    // even if the live slot later fetched editions.
                    disc.manual_metadata = None;
                    disc.edition = None;
                    disc.chosen = true;
                }
                discs.with(&params.drive, |slot| {
                    if let Some(d) = &mut slot.disc {
                        d.albums.clone_from(&disc.albums);
                        d.edition.clone_from(&disc.edition);
                        d.manual_metadata.clone_from(&disc.manual_metadata);
                        d.chosen = disc.chosen;
                        d.covers.clone_from(&disc.covers);
                    }
                });
                (Some(rip), next_gen)
            }
            Err(err) => {
                warn!(%err, rip_id = %params.rip_id, "held rip could not be restored");
                let msg = "The held rip could not be restored.".to_owned();
                restore_slot_after_rip_end(
                    discs,
                    &params.drive,
                    job.public_id,
                    DiscDriveState::Held,
                    Some(msg.clone()),
                );
                discs.emit_now(core);
                return finish_job(core, job_key, JobState::Failed, Some(msg), None);
            }
        }
    } else {
        // Apply edition or manual metadata choice for fresh rips.
        if let Some(ref ed) = params.edition {
            disc.edition = Some(ed.clone());
            disc.chosen = true;
            disc.manual_metadata = None;
        } else if let Some(ref manual) = params.manual_metadata {
            disc.manual_metadata = Some(manual.clone());
            disc.edition = None;
            disc.chosen = true;
        }
        discs.with(&params.drive, |slot| {
            if let Some(d) = &mut slot.disc {
                d.edition.clone_from(&disc.edition);
                d.chosen = disc.chosen;
                d.manual_metadata.clone_from(&disc.manual_metadata);
                for track in &mut d.tracks {
                    if !track.is_data {
                        let selected = params
                            .tracks
                            .as_ref()
                            .is_none_or(|sel| sel.contains(&(track.number as u8)));
                        track.read_duration_ms = 0;
                        track.state = if selected {
                            DiscTrackState::Waiting
                        } else {
                            DiscTrackState::Skipped
                        };
                    }
                }
            }
        });
        discs.emit_now(core);

        let plan = FrozenPlan {
            library_id: params.library_id.clone(),
            destination_root: params.dest_folder.clone(),
            drive_key: params.drive_key.clone(),
            disc_id: params.disc_id.clone(),
            selected_edition: disc.edition.clone(),
            manual_metadata: disc
                .manual_metadata
                .as_ref()
                .and_then(|m| serde_json::to_value(m).ok()),
            rip_mode: types::rip_mode_str(effective_opts.rip_mode).to_owned(),
            output_format: types::output_format_str(effective_opts.output_format).to_owned(),
            flac_compression: types::flac_compression_str(effective_opts.flac_compression)
                .to_owned(),
            gap_mode: types::gap_mode_str(effective_opts.gap_mode).to_owned(),
            compute_replaygain: effective_opts.compute_replaygain,
            deemphasize: effective_opts.deemphasize,
            write_cue: effective_opts.write_cue,
            write_log: effective_opts.write_log,
            strict_edges: effective_opts.strict_edges,
            eject_after_rip: effective_opts.eject_after_rip,
            naming_template: naming_template.clone(),
            selected_tracks: params.tracks.clone(),
        };
        if let Err(err) = workspaces.create(&params.rip_id, plan, &now) {
            warn!(%err, rip_id = %params.rip_id, "rip workspace could not be created");
            let msg = "The rip workspace could not be created.".to_owned();
            restore_slot_after_rip_end(
                discs,
                &params.drive,
                job.public_id,
                DiscDriveState::Failed,
                Some(msg.clone()),
            );
            discs.emit_now(core);
            return finish_job(core, job_key, JobState::Failed, Some(msg), None);
        }
        (None, 1)
    };

    if params.retry {
        discs.with(&params.drive, |slot| {
            if let Some(d) = &mut slot.disc {
                for track in &mut d.tracks {
                    if !track.is_data
                        && track.state == DiscTrackState::Uncertain
                        && params
                            .tracks
                            .as_ref()
                            .is_none_or(|sel| sel.contains(&(track.number as u8)))
                    {
                        track.read_duration_ms = 0;
                        track.state = DiscTrackState::Waiting;
                    }
                }
            }
        });
        discs.emit_now(core);
    }

    // Enforce LookupPolicy centrally (offline: true suppresses all HTTP!).
    let policy = core.disc_lookup_policy(params.offline);

    // Resolve drive offset (preferring calibrated/override, else cached or policy-gated AR DB).
    if effective_opts.offset_source == "unknown"
        && let Some(lookup) = discs.lookup_client()
        && let Some(rt) = core.runtime()
    {
        let res = rt.block_on(lookup.offset_with_policy(&model, policy));
        if let Some(samples) = res.samples {
            effective_opts.read_offset = i32::from(samples);
            effective_opts.offset_source = "accuraterip_db".to_owned();
        }
    }

    // Open drive and extract.
    let extract_result = read_disc_with_progress(
        core,
        &params,
        &model,
        &mut disc,
        &effective_opts,
        ReadContext {
            disc_name,
            stable_id,
            serial,
            policy,
            prior_held,
            cancel,
            stop,
        },
    );

    let now_end = crate::logs::utc(core.now_ms());
    match extract_result {
        Err(extract::Error::Stopped) => {
            if workspaces
                .revert_to_held(&params.rip_id, None, &now_end)
                .is_ok()
            {
                restore_slot_after_rip_end(
                    discs,
                    &params.drive,
                    job.public_id,
                    DiscDriveState::Held,
                    None,
                );
            } else {
                let _ = workspaces.mark_interrupted(&params.rip_id, &now_end);
                restore_slot_after_rip_end(
                    discs,
                    &params.drive,
                    job.public_id,
                    DiscDriveState::Interrupted,
                    None,
                );
            }
            discs.emit_now(core);
            let final_state = if is_canceled(cancel, stop) {
                JobState::Canceled
            } else {
                JobState::Failed
            };
            finish_job(core, job_key, final_state, None, None);
        }
        Err(err) => {
            let problem = ended_text(&err);
            if workspaces
                .revert_to_held(&params.rip_id, Some(&problem), &now_end)
                .is_ok()
            {
                restore_slot_after_rip_end(
                    discs,
                    &params.drive,
                    job.public_id,
                    DiscDriveState::Held,
                    Some(problem.clone()),
                );
            } else {
                let _ = workspaces.mark_failed(&params.rip_id, &problem, &now_end);
                restore_slot_after_rip_end(
                    discs,
                    &params.drive,
                    job.public_id,
                    DiscDriveState::Failed,
                    Some(problem.clone()),
                );
            }
            discs.emit_now(core);
            finish_job(core, job_key, JobState::Failed, Some(problem), None);
        }
        Ok((mut rip, drive_info)) => {
            // Re-rank editions if barcode was read from subcode and user did not pin an edition.
            if !params.retry && !disc.chosen && rip.barcode.is_some() {
                disc.barcode.clone_from(&rip.barcode);
                album::rank(&mut disc.albums, rip.barcode.as_deref());
                let ids = types::edition_ids(&disc.albums);
                disc.edition = ids.first().cloned();
            } else if rip.barcode.is_some() && disc.barcode.is_none() {
                disc.barcode.clone_from(&rip.barcode);
            }
            // Add CD-Text edition if present and not already present (fresh rips only).
            if !params.retry
                && let Some(raw_ct) = rip.cd_text_raw.as_deref()
                && let Some(parsed) = cdtext::parse(raw_ct)
                && let Some(ct_album) = types::cdtext_to_album(&parsed, disc.toc.audio().len())
                && !disc
                    .albums
                    .iter()
                    .any(|a| a.source == ritornel_rip::album::MetadataSource::CdText)
            {
                disc.albums.push(ct_album);
            }

            let empty_hdcd = HashMap::new();
            let (htoa, tracks) = types::judged_tracks_from_rip(&rip, &empty_hdcd);
            disc.htoa = htoa;
            disc.tracks = tracks;

            // Fetch edition-specific cover if online & not cached yet, normalizing
            // WebP covers to JPEG so persistence and publishing always succeed.
            let cover_for_gen = if disc.manual_metadata.is_some() {
                None
            } else {
                resolve_cover_for_rip(core, &mut disc, policy)
                    .or(prior_cover)
                    .and_then(types::normalize_cover_for_publish)
            };

            // Persist generational workspace durably BEFORE deciding Held vs Auto-Add!
            let mut report = disc.to_stored_report(Some(effective_opts.clone()));
            report.generation = Some(next_generation);
            report.has_cover = cover_for_gen.is_some();
            report.cover_edition = cover_for_gen.as_ref().and_then(|_| disc.edition.clone());
            let persisted = persist_generation(
                &workspaces,
                &params.rip_id,
                next_generation,
                &mut rip,
                &report,
                cover_for_gen.as_ref(),
                &now_end,
            );
            if let Err(err) = persisted {
                warn!(%err, rip_id = %params.rip_id, "rip checkpoint could not be persisted");
                let msg = "The rip checkpoint could not be persisted.".to_owned();
                if workspaces
                    .revert_to_held(&params.rip_id, Some(&msg), &now_end)
                    .is_ok()
                {
                    restore_slot_after_rip_end(
                        discs,
                        &params.drive,
                        job.public_id,
                        DiscDriveState::Held,
                        Some(msg.clone()),
                    );
                } else {
                    let _ = workspaces.mark_failed(&params.rip_id, &msg, &now_end);
                    restore_slot_after_rip_end(
                        discs,
                        &params.drive,
                        job.public_id,
                        DiscDriveState::Failed,
                        Some(msg.clone()),
                    );
                }
                discs.emit_now(core);
                return finish_job(core, job_key, JobState::Failed, Some(msg), None);
            }

            // Sync judged tracks & metadata back onto live slot.
            discs.with(&params.drive, |slot| {
                if let Some(d) = &mut slot.disc {
                    d.albums.clone_from(&disc.albums);
                    d.edition.clone_from(&disc.edition);
                    d.manual_metadata.clone_from(&disc.manual_metadata);
                    d.chosen = disc.chosen;
                    d.barcode.clone_from(&disc.barcode);
                    d.htoa.clone_from(&disc.htoa);
                    d.tracks.clone_from(&disc.tracks);
                    d.covers.clone_from(&disc.covers);
                }
            });

            if is_canceled(cancel, stop) {
                restore_slot_after_rip_end(
                    discs,
                    &params.drive,
                    job.public_id,
                    DiscDriveState::Held,
                    None,
                );
                discs.emit_now(core);
                return finish_job(core, job_key, JobState::Canceled, None, None);
            }

            // Strict auto-add gate!
            if !types::can_auto_add(&rip) {
                restore_slot_after_rip_end(
                    discs,
                    &params.drive,
                    job.public_id,
                    DiscDriveState::Held,
                    None,
                );
                discs.emit_now(core);
                return finish_job(core, job_key, JobState::Succeeded, None, None);
            }

            // Proceed to crash-safe atomic publication + truthful import confirmation!
            let source_root = resolve_source_root(
                core,
                &params.dest_source_root,
                &params.dest_root,
                &params.dest_folder,
            );
            let place = Place {
                folder: params.dest_folder.clone(),
                source_root,
                root: params.dest_root.clone(),
                source: params.dest_source,
            };
            let eject_after = effective_opts.eject_after_rip;
            let publish_ctx = PublishContext {
                rip_id: params.rip_id.clone(),
                library_id: params.library_id.clone(),
                drive: Some(params.drive.clone()),
                job_id: job.public_id,
                job_row: job.id,
                model,
                effective_options: effective_opts,
                naming_template,
                place,
                drive_info: Some(drive_info),
                eject_after,
            };
            publish_and_import(core, publish_ctx, rip, report, cover_for_gen, cancel, stop);
        }
    }
}

struct ReadContext<'a> {
    disc_name: Option<String>,
    stable_id: Option<String>,
    serial: Option<String>,
    policy: LookupPolicy,
    prior_held: Option<Rip>,
    cancel: &'a ritornel_engine::JobCancel,
    stop: &'a Arc<AtomicBool>,
}

fn read_disc_with_progress(
    core: &Arc<Core>,
    params: &RipJobParams,
    model: &Model,
    disc: &mut Loaded,
    effective: &DiscEffectiveOptions,
    ctx: ReadContext<'_>,
) -> Result<(Rip, DriveLogInfo), extract::Error> {
    let ReadContext {
        disc_name,
        stable_id,
        serial,
        policy,
        prior_held,
        cancel,
        stop,
    } = ctx;
    let discs = core.discs();
    let drive_name = params.drive.clone();
    let mut drive = discs
        .host()
        .open(
            disc_name.as_deref(),
            model,
            stable_id.as_deref(),
            serial.as_deref(),
            &disc.toc,
            &mut |fault| {
                let away = *fault == Fault::Gone;
                discs.with(&drive_name, |slot| slot.away = away);
                discs.emit_progress(core);
                !is_stopping(cancel, stop)
            },
        )
        .map_err(|fault| {
            if is_stopping(cancel, stop) {
                extract::Error::Stopped
            } else {
                extract::Error::Drive(fault)
            }
        })?;
    discs.with(&drive_name, |slot| {
        slot.away = false;
        if let Some(pid) = drive.physical_id() {
            slot.stable_id = Some(pid);
        }
    });

    let drive_info = DriveLogInfo {
        physical_id: Some(params.drive_key.clone()),
        accurate_stream: drive
            .capabilities()
            .map(|c| AccurateStreamResult::Inconclusive {
                advertised: Some(c.accurate_stream),
            }),
        cache_profile: None,
        silent_c2_disagreements: 0,
    };

    let mut parity = |entry: &ritornel_rip::ctdb::Entry| -> Option<Vec<u8>> {
        if !policy.online || !policy.ctdb {
            return None;
        }
        let lookup = discs.lookup_client()?;
        let rt = core.runtime()?;
        rt.block_on(lookup.parity_with_policy(entry, policy))
            .into_matched()
    };

    let mut progress = RipProgress::new(core, &params.drive, disc, cancel, stop);
    let rip = if let Some(held) = prior_held {
        extract::again_tracks(
            drive.as_mut(),
            held,
            &disc.known,
            &mut parity,
            &mut progress,
            params.tracks.as_deref(),
        )
        .map_err(|fault| {
            if is_stopping(cancel, stop) {
                extract::Error::Stopped
            } else {
                extract::Error::Drive(fault)
            }
        })?
    } else {
        let host_defaults = discs.host().options();
        let cache = if !effective.defeat_cache {
            0
        } else if let Ok(key) = DriveKey::parse(&params.drive_key)
            && let Some(profile) = discs.load_profile(&key)
            && let Some(sectors) = profile.cache_sectors
        {
            sectors
        } else {
            host_defaults.cache
        };
        let offset = if effective.offset_source == "unknown" {
            host_defaults.offset
        } else {
            effective.read_offset
        };
        let options = Options {
            offset,
            cache,
            mode: types::map_rip_mode_to_rip(effective.rip_mode),
            c2_mode: types::map_c2_to_rip(effective.c2_mode),
            c2_force: effective.c2_mode == DiscC2Mode::ForceOn,
            overread_lead_in: effective.overread_lead_in,
            overread_lead_out: effective.overread_lead_out,
            max_speed: effective.speed_limit.and_then(|s| u16::try_from(s).ok()),
            selected_tracks: params.tracks.clone(),
            strict_edges: effective.strict_edges,
            ..host_defaults
        };
        extract::rip(
            drive.as_mut(),
            &disc.toc,
            options,
            &disc.known,
            &mut parity,
            &mut progress,
        )?
    };
    Ok((rip, drive_info))
}

fn persist_generation(
    workspaces: &crate::discs_store::workspace::WorkspaceStore,
    rip_id: &str,
    generation: u32,
    rip: &mut Rip,
    report: &StoredRipReport,
    cover: Option<&Cover>,
    now: &str,
) -> std::io::Result<()> {
    let evidence = rip.export_checkpoint()?;
    let mut temp_spool = tempfile::tempfile()?;
    rip.spool.copy_to_file(&mut temp_spool)?;
    temp_spool.seek(SeekFrom::Start(0))?;
    let cover_ref = cover.map(|c| (c.bytes.as_slice(), c.mime.as_str()));
    let staged = workspaces.stage_generation(rip_id, generation)?;
    let files = staged.write(temp_spool, &evidence, report, cover_ref)?;
    workspaces.commit_generation(rip_id, files, WorkspaceState::Held, now)?;
    Ok(())
}

fn resolve_cover_for_rip(core: &Core, disc: &mut Loaded, policy: LookupPolicy) -> Option<Cover> {
    let ed_id = disc.edition.clone()?;
    if let Some((cov, _)) = disc.covers.get(&ed_id) {
        return Some(cov.clone());
    }
    let album = disc.find_album_by_edition(&ed_id)?.clone();
    let cov = edition_cover(core, &album, policy)?;
    if let Some(small) = types::small_cover_jpeg(&cov.bytes) {
        disc.covers.insert(ed_id, (cov.clone(), small));
    }
    Some(cov)
}

fn run_keep_job(
    core: &Arc<Core>,
    job: Job,
    cancel: &ritornel_engine::JobCancel,
    stop: &Arc<AtomicBool>,
) {
    let job_key = (job.id, job.public_id);
    let params: KeepJobParams = match serde_json::from_str(&job.params_json) {
        Ok(p) => p,
        Err(e) => {
            return finish_job(core, job_key, JobState::Failed, Some(e.to_string()), None);
        }
    };
    let discs = core.discs();
    let workspaces = discs.store().workspaces();
    let now = crate::logs::utc(core.now_ms());

    // Find attached drive slot (if any) owning this rip_id.
    let attached_drive = {
        let mut seen = lock(discs.state());
        let mut found = None;
        for slot in &mut seen.slots {
            if slot.rip_id.as_deref() == Some(params.rip_id.as_str()) {
                slot.state = DiscDriveState::Adding;
                slot.problem = None;
                slot.phase = Some(match params.expected_state {
                    DiscKeepExpectedState::Held => DiscPhase::Encoding,
                    DiscKeepExpectedState::SavedUnimported => DiscPhase::Scanning,
                });
                found = Some(slot.id.clone());
            }
        }
        found
    };
    discs.emit_now(core);

    let source_root = resolve_source_root(
        core,
        &params.dest_source_root,
        &params.dest_root,
        &params.dest_folder,
    );
    let place = Place {
        folder: params.dest_folder.clone(),
        source_root,
        root: params.dest_root.clone(),
        source: params.dest_source,
    };

    match params.expected_state {
        DiscKeepExpectedState::SavedUnimported => {
            let manifest = match workspaces.load(&params.rip_id) {
                Ok(m) if m.state == WorkspaceState::SavedUnimported => m,
                Ok(_) => {
                    let msg = "the rip is no longer in saved_unimported state".to_owned();
                    release_slots_for_job(
                        discs,
                        job.public_id,
                        Some(&params.rip_id),
                        attached_drive.as_deref(),
                        None,
                        None,
                    );
                    discs.emit_now(core);
                    return finish_job(core, job_key, JobState::Failed, Some(msg), None);
                }
                Err(err) => {
                    warn!(%err, rip_id = %params.rip_id, "saved rip could not be loaded");
                    let msg = "The saved rip could not be loaded.".to_owned();
                    release_slots_for_job(
                        discs,
                        job.public_id,
                        Some(&params.rip_id),
                        attached_drive.as_deref(),
                        None,
                        None,
                    );
                    discs.emit_now(core);
                    return finish_job(core, job_key, JobState::Failed, Some(msg), None);
                }
            };
            let Some(pub_target) = manifest.publish.as_ref() else {
                let msg = "the saved rip has no destination directory".to_owned();
                release_slots_for_job(
                    discs,
                    job.public_id,
                    Some(&params.rip_id),
                    attached_drive.as_deref(),
                    Some(DiscDriveState::SavedUnimported),
                    Some(msg.clone()),
                );
                discs.emit_now(core);
                return finish_job(core, job_key, JobState::Failed, Some(msg), None);
            };
            let report = discs
                .load_workspace_report(&params.rip_id)
                .unwrap_or_default();
            let expected_audio_files: Vec<String> = pub_target
                .expected_artifacts
                .iter()
                .filter(|a| types::is_audio_artifact(&a.rel_path))
                .map(|a| a.rel_path.clone())
                .collect();
            import_saved_rip(
                core,
                ImportContext {
                    rip_id: &params.rip_id,
                    drive: attached_drive.as_deref(),
                    job_id: job.public_id,
                    job_row: job.id,
                    place: &place,
                    destination_dir: &pub_target.destination_dir,
                    expected_audio_files: &expected_audio_files,
                    eject_after: false,
                    published_in_this_job: false,
                },
                report,
                cancel,
                stop,
            );
        }
        DiscKeepExpectedState::Held => {
            let loaded = (|| -> std::io::Result<(
                crate::discs_store::workspace::WorkspaceManifest,
                Rip,
                StoredRipReport,
                Option<Cover>,
            )> {
                let mut manifest = workspaces.load(&params.rip_id)?;
                if manifest.state != WorkspaceState::Held {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "the rip is no longer held",
                    ));
                }
                if params.edition.is_some() || params.manual_metadata.is_some() {
                    let manual_val = params
                        .manual_metadata
                        .as_ref()
                        .and_then(|m| serde_json::to_value(m).ok());
                    manifest = workspaces.update_held_metadata(
                        &params.rip_id,
                        params.edition.clone(),
                        manual_val,
                        &now,
                    )?;
                }
                let loaded = workspaces.load_active_generation_files(&params.rip_id)?;
                let active_gen = manifest.active_generation.as_ref().map(|g| g.generation);
                let mut cover_opt = loaded.cover.map(|(bytes, mime)| Cover { bytes, mime });
                let rip = Rip::from_checkpoint(loaded.spool, &loaded.evidence)?;
                let mut report: StoredRipReport = match workspaces
                    .load_published_report(&params.rip_id)
                    .ok()
                    .flatten()
                    .and_then(|bytes| serde_json::from_slice::<StoredRipReport>(&bytes).ok())
                    .filter(|persisted| persisted.generation == active_gen)
                {
                    Some(persisted) => {
                        if persisted.cover_cleared {
                            cover_opt = None;
                        } else if let Some(ref fname) = persisted.published_cover_file
                            && let Ok(Some(bytes)) =
                                workspaces.load_published_cover_file(&params.rip_id, fname)
                        {
                            let mime = persisted
                                .published_cover_mime
                                .clone()
                                .unwrap_or_else(|| types::sniff_image_mime(&bytes).to_owned());
                            cover_opt = Some(Cover { bytes, mime });
                        }
                        persisted
                    }
                    None => serde_json::from_slice(&loaded.report).unwrap_or_default(),
                };
                let saved_cover_edition = if report.cover_cleared {
                    None
                } else {
                    report.cover_edition.clone().or_else(|| {
                        report
                            .has_cover
                            .then(|| report.selected_edition.clone())
                            .flatten()
                    })
                };
                let cover = if let Some(ref manual) = params.manual_metadata {
                    report.selected_edition = None;
                    report.manual_metadata = Some(manual.clone());
                    report.title = Some(manual.title.clone());
                    report.artist = Some(manual.artist.clone());
                    report.has_cover = false;
                    report.cover_edition = None;
                    report.cover_cleared = true;
                    None
                } else if let Some(ref ed) = params.edition {
                    report.selected_edition = Some(ed.clone());
                    report.manual_metadata = None;
                    let ids = types::edition_ids(&report.editions);
                    let matched_album = report
                        .editions
                        .iter()
                        .zip(ids)
                        .find(|(_, id)| id == ed)
                        .map(|(album, _)| album.clone());
                    if let Some(ref album) = matched_album {
                        report.title = Some(album.title.clone());
                        report.artist = Some(album.artist.text.clone());
                    }
                    let resolved = if saved_cover_edition.as_deref() == Some(ed.as_str())
                        && cover_opt.is_some()
                    {
                        cover_opt
                    } else {
                        let cached = attached_drive.as_deref().and_then(|d| {
                            discs.with(d, |slot| {
                                slot.disc
                                    .as_ref()
                                    .and_then(|loaded| loaded.covers.get(ed))
                                    .map(|(cov, _)| cov.clone())
                            })?
                        });
                        cached.or_else(|| {
                            let policy = core.disc_lookup_policy(false);
                            edition_cover(core, &matched_album?, policy)
                        })
                    };
                    report.has_cover = resolved.is_some();
                    report.cover_edition = resolved.as_ref().map(|_| ed.clone());
                    report.cover_cleared = resolved.is_none();
                    resolved
                } else if report.manual_metadata.is_some() {
                    report.has_cover = false;
                    report.cover_edition = None;
                    report.cover_cleared = true;
                    None
                } else if saved_cover_edition == report.selected_edition && cover_opt.is_some() {
                    report.has_cover = true;
                    report.cover_edition = report.selected_edition.clone();
                    report.cover_cleared = false;
                    cover_opt
                } else {
                    report.has_cover = false;
                    report.cover_edition = None;
                    report.cover_cleared = true;
                    None
                };
                let cover = cover.and_then(types::normalize_cover_for_publish);
                if cover.is_none() {
                    report.has_cover = false;
                    report.cover_edition = None;
                    report.cover_cleared = true;
                }
                report.generation = active_gen;
                if params.edition.is_some() || params.manual_metadata.is_some() {
                    persist_publish_metadata_atomic(
                        &workspaces,
                        &params.rip_id,
                        &mut report,
                        cover.as_ref(),
                    )?;
                }
                Ok((manifest, rip, report, cover))
            })();
            let (manifest, rip, report, cover) = match loaded {
                Ok(v) => v,
                Err(err) => {
                    warn!(%err, rip_id = %params.rip_id, "held rip could not be opened");
                    let msg = "The held rip could not be opened.".to_owned();
                    release_slots_for_job(
                        discs,
                        job.public_id,
                        Some(&params.rip_id),
                        attached_drive.as_deref(),
                        Some(DiscDriveState::Held),
                        Some(msg.clone()),
                    );
                    discs.emit_now(core);
                    return finish_job(core, job_key, JobState::Failed, Some(msg), None);
                }
            };
            let profile = DriveKey::parse(&manifest.plan.drive_key)
                .ok()
                .and_then(|k| discs.load_profile(&k));
            let model = profile
                .as_ref()
                .map(|p| Model {
                    vendor: p.vendor.clone(),
                    product: p.product.clone(),
                    revision: p.revision.clone(),
                })
                .unwrap_or(Model {
                    vendor: String::new(),
                    product: manifest.plan.drive_key.clone(),
                    revision: String::new(),
                });
            let effective_options =
                types::effective_options_from_plan(&manifest, report.effective_options.as_ref());
            let ctx = PublishContext {
                rip_id: params.rip_id.clone(),
                library_id: params.library_id.clone(),
                drive: attached_drive,
                job_id: job.public_id,
                job_row: job.id,
                model,
                effective_options,
                naming_template: manifest.plan.naming_template.clone(),
                place,
                drive_info: None,
                eject_after: false,
            };
            publish_and_import(core, ctx, rip, report, cover, cancel, stop);
        }
    }
}

struct PublishContext {
    rip_id: String,
    library_id: String,
    drive: Option<String>,
    job_id: Id,
    job_row: i64,
    model: Model,
    effective_options: DiscEffectiveOptions,
    naming_template: String,
    place: Place,
    drive_info: Option<DriveLogInfo>,
    eject_after: bool,
}

/// Stages content-addressed cover bytes (if any), updates `report`'s
/// `generation` and `published_cover_file` / `published_cover_mime` fields,
/// and atomically swaps `published_report.json` so report + cover can never
/// mix across a crash or stale generation and exact MIME is preserved.
fn persist_publish_metadata_atomic(
    workspaces: &crate::discs_store::workspace::WorkspaceStore,
    rip_id: &str,
    report: &mut StoredRipReport,
    cover: Option<&Cover>,
) -> std::io::Result<()> {
    report.generation = workspaces
        .load(rip_id)?
        .active_generation
        .map(|g| g.generation);
    match cover {
        Some(cov) => {
            let file_name = workspaces.stage_published_cover(rip_id, &cov.bytes)?;
            report.published_cover_file = Some(file_name);
            report.published_cover_mime = Some(cov.mime.clone());
        }
        None => {
            report.published_cover_file = None;
            report.published_cover_mime = None;
        }
    }
    workspaces.commit_published_report(rip_id, report, report.published_cover_file.as_deref())
}

fn publish_and_import(
    core: &Arc<Core>,
    ctx: PublishContext,
    mut rip: Rip,
    mut report: StoredRipReport,
    cover: Option<Cover>,
    cancel: &ritornel_engine::JobCancel,
    stop: &Arc<AtomicBool>,
) {
    let job_key = (ctx.job_row, ctx.job_id);
    let cover = cover.and_then(types::normalize_cover_for_publish);
    let discs = core.discs();
    let workspaces = discs.store().workspaces();

    if is_canceled(cancel, stop) {
        release_slots_for_job(
            discs,
            ctx.job_id,
            Some(&ctx.rip_id),
            ctx.drive.as_deref(),
            Some(DiscDriveState::Held),
            None,
        );
        discs.emit_now(core);
        return finish_job(core, job_key, JobState::Canceled, None, None);
    }

    if let Some(ref drive_id) = ctx.drive {
        discs.with(drive_id, |slot| {
            slot.state = DiscDriveState::Adding;
            slot.phase = Some(DiscPhase::Encoding);
            slot.progress_percent = Some(100);
            slot.remaining = None;
        });
        discs.emit_now(core);
    }

    // Resolve Album for tagging (manual_metadata > selected_edition > None).
    let manual_album = report
        .manual_metadata
        .as_ref()
        .map(|m| types::manual_to_album(m, &rip.toc));
    let selected_album = if manual_album.is_some() {
        manual_album.as_ref()
    } else if let Some(ref ed_id) = report.selected_edition {
        let ids = types::edition_ids(&report.editions);
        report
            .editions
            .iter()
            .zip(ids)
            .find(|(_, id)| id == ed_id)
            .map(|(a, _)| a)
    } else {
        None
    };

    let when = write::now();
    let about = About {
        album: selected_album,
        cover: cover.as_ref(),
        drive: &ctx.model,
        when: &when,
    };
    let write_options = WriteOptions {
        output_format: types::map_output_format_to_rip(ctx.effective_options.output_format),
        flac_compression: types::map_flac_compression_to_rip(
            ctx.effective_options.flac_compression,
        ),
        flac_padding_bytes: 8192,
        gap_mode: types::map_gap_mode_to_rip(ctx.effective_options.gap_mode),
        write_cue: ctx.effective_options.write_cue,
        write_log: ctx.effective_options.write_log,
        compute_replaygain: ctx.effective_options.compute_replaygain,
        deemphasize: ctx.effective_options.deemphasize,
        naming: types::parse_naming_template(&ctx.naming_template),
        rip_id: Some(ctx.rip_id.clone()),
        library_id: Some(ctx.library_id.clone()),
        lookup_summary: LookupSummary {
            accuraterip: types::lookup_state_to_log_status(&report.accuraterip_status),
            ctdb: types::lookup_state_to_log_status(&report.ctdb_status),
            metadata: types::lookup_state_to_log_status(&report.metadata_status),
        },
        offset_source: Some(ctx.effective_options.offset_source.clone()),
        drive_caps_summary: ctx.drive_info.clone(),
    };

    // Clean any leftover owned staging directory from an earlier crash mid-encode.
    clean_owned_stage_for_rip(&ctx.place.folder, &ctx.rip_id, &ctx.library_id);

    let staged = match stage_to_dir(&mut rip, &about, &ctx.place.folder, &write_options) {
        Ok(staged) => staged,
        Err(err) => {
            warn!(
                folder = %ctx.place.folder.display(),
                rip_id = %ctx.rip_id,
                %err,
                "could not stage rip to destination root"
            );
            let problem = format!("The rip could not be saved: {}.", safe_io_reason(&err));
            release_slots_for_job(
                discs,
                ctx.job_id,
                Some(&ctx.rip_id),
                ctx.drive.as_deref(),
                Some(DiscDriveState::Held),
                Some(problem.clone()),
            );
            discs.emit_now(core);
            return finish_job(core, job_key, JobState::Failed, Some(problem), None);
        }
    };

    // Strict cancellation gate BEFORE journaling or publishing files on disk!
    if is_canceled(cancel, stop) {
        staged.abort();
        release_slots_for_job(
            discs,
            ctx.job_id,
            Some(&ctx.rip_id),
            ctx.drive.as_deref(),
            Some(DiscDriveState::Held),
            None,
        );
        discs.emit_now(core);
        return finish_job(core, job_key, JobState::Canceled, None, None);
    }

    // Update HDCD flags and log metadata from the staging outcome.
    let mut hdcd_map: HashMap<u8, bool> = HashMap::new();
    for tr in &staged.outcome().track_reports {
        hdcd_map.insert(tr.track_number, tr.hdcd.detected);
    }
    let (htoa, tracks) = types::judged_tracks_from_rip(&rip, &hdcd_map);
    // Close the checkpoint spool file handle before `mark_completed` deletes
    // `work/<rip-id>/generations/`, which Windows refuses while open.
    drop(rip);
    report.htoa = htoa;
    report.tracks = tracks;
    if !staged.outcome().log_text.is_empty() {
        report.log_available = true;
        report.log_blake3 = Some(staged.outcome().log_blake3.clone());
    }

    // Durably persist the finalized publication report & cover disposition
    // BEFORE `begin_publish` (content-addressed cover staged first, then
    // `published_report.json` swapped atomically) so `SavedUnimported`
    // recovery and detached `discs.cover` never mix versions or lose MIME.
    if let Err(err) =
        persist_publish_metadata_atomic(&workspaces, &ctx.rip_id, &mut report, cover.as_ref())
    {
        warn!(%err, rip_id = %ctx.rip_id, "could not persist publication metadata");
        staged.abort();
        let problem = "Could not persist rip publication metadata.".to_owned();
        release_slots_for_job(
            discs,
            ctx.job_id,
            Some(&ctx.rip_id),
            ctx.drive.as_deref(),
            Some(DiscDriveState::Held),
            Some(problem.clone()),
        );
        discs.emit_now(core);
        return finish_job(core, job_key, JobState::Failed, Some(problem), None);
    }

    let expected_artifacts: Vec<ArtifactHash> = staged
        .outcome()
        .artifacts
        .iter()
        .map(|a| ArtifactHash {
            rel_path: a.rel_path.clone(),
            size: a.size,
            blake3: a.blake3.clone(),
        })
        .collect();
    let expected_audio_files: Vec<String> = expected_artifacts
        .iter()
        .filter(|a| types::is_audio_artifact(&a.rel_path))
        .map(|a| a.rel_path.clone())
        .collect();
    let base = ctx.place.folder.join(staged.target_rel());
    let started_at = crate::logs::utc(core.now_ms());

    // Crash-safe journaled publication loop: commit `begin_publish` BEFORE rename,
    // reusing `next_free_destination(&base)` and `update_publish_destination` on
    // `AlreadyExists`.
    let mut published_dir: Option<PathBuf> = None;
    let mut journaled = false;
    for _ in 0..1000_u32 {
        if is_canceled(cancel, stop) {
            let now_cancel = crate::logs::utc(core.now_ms());
            if journaled {
                let _ = workspaces.abort_publish_to_held(&ctx.rip_id, &now_cancel);
            }
            staged.abort();
            release_slots_for_job(
                discs,
                ctx.job_id,
                Some(&ctx.rip_id),
                ctx.drive.as_deref(),
                Some(DiscDriveState::Held),
                None,
            );
            discs.emit_now(core);
            return finish_job(core, job_key, JobState::Canceled, None, None);
        }

        let candidate = match next_free_destination(&base) {
            Ok(c) => c,
            Err(err) => {
                warn!(%err, rip_id = %ctx.rip_id, "no free destination folder");
                let problem = "No free destination folder was available for the rip.".to_owned();
                if journaled {
                    let _ = workspaces.abort_publish_to_held(&ctx.rip_id, &started_at);
                }
                staged.abort();
                release_slots_for_job(
                    discs,
                    ctx.job_id,
                    Some(&ctx.rip_id),
                    ctx.drive.as_deref(),
                    Some(DiscDriveState::Held),
                    Some(problem.clone()),
                );
                discs.emit_now(core);
                return finish_job(core, job_key, JobState::Failed, Some(problem), None);
            }
        };
        let now_pub = crate::logs::utc(core.now_ms());
        let journal_res = if !journaled {
            let target = PublishTarget {
                stage_dir: staged.stage_dir().to_path_buf(),
                destination_dir: candidate.clone(),
                expected_artifacts: expected_artifacts.clone(),
                started_at: started_at.clone(),
            };
            workspaces.begin_publish(&ctx.rip_id, target, &now_pub)
        } else {
            workspaces.update_publish_destination(&ctx.rip_id, candidate.clone(), &now_pub)
        };
        if let Err(err) = journal_res {
            warn!(%err, rip_id = %ctx.rip_id, "could not journal rip publication");
            let problem = "Could not journal rip publication.".to_owned();
            if journaled {
                let _ = workspaces.abort_publish_to_held(&ctx.rip_id, &now_pub);
            }
            staged.abort();
            release_slots_for_job(
                discs,
                ctx.job_id,
                Some(&ctx.rip_id),
                ctx.drive.as_deref(),
                Some(DiscDriveState::Held),
                Some(problem.clone()),
            );
            discs.emit_now(core);
            return finish_job(core, job_key, JobState::Failed, Some(problem), None);
        }
        journaled = true;

        #[cfg(test)]
        discs.run_before_publish_hook(ctx.job_id);

        // Recheck cancellation IMMEDIATELY before renaming the staged directory
        // into the library destination.
        if is_canceled(cancel, stop) {
            let now_cancel = crate::logs::utc(core.now_ms());
            let _ = workspaces.abort_publish_to_held(&ctx.rip_id, &now_cancel);
            staged.abort();
            release_slots_for_job(
                discs,
                ctx.job_id,
                Some(&ctx.rip_id),
                ctx.drive.as_deref(),
                Some(DiscDriveState::Held),
                None,
            );
            discs.emit_now(core);
            return finish_job(core, job_key, JobState::Canceled, None, None);
        }

        match publish_staged_dir(staged.stage_dir(), &candidate) {
            Ok(()) => {
                published_dir = Some(candidate);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                warn!(%err, rip_id = %ctx.rip_id, "could not publish rip folder");
                let now_fail = crate::logs::utc(core.now_ms());
                let _ = workspaces.abort_publish_to_held(&ctx.rip_id, &now_fail);
                staged.abort();
                let problem = format!("Could not publish the rip: {}.", safe_io_reason(&err));
                release_slots_for_job(
                    discs,
                    ctx.job_id,
                    Some(&ctx.rip_id),
                    ctx.drive.as_deref(),
                    Some(DiscDriveState::Held),
                    Some(problem.clone()),
                );
                discs.emit_now(core);
                return finish_job(core, job_key, JobState::Failed, Some(problem), None);
            }
        }
    }

    let Some(destination_dir) = published_dir else {
        let now_fail = crate::logs::utc(core.now_ms());
        let _ = workspaces.abort_publish_to_held(&ctx.rip_id, &now_fail);
        staged.abort();
        let problem = "No free destination folder name was found.".to_owned();
        release_slots_for_job(
            discs,
            ctx.job_id,
            Some(&ctx.rip_id),
            ctx.drive.as_deref(),
            Some(DiscDriveState::Held),
            Some(problem.clone()),
        );
        discs.emit_now(core);
        return finish_job(core, job_key, JobState::Failed, Some(problem), None);
    };

    let outcome = staged.disarm();
    if !outcome.log_text.is_empty() {
        let _ = workspaces.save_log(&ctx.rip_id, &outcome.log_text);
    }

    let now_saved = crate::logs::utc(core.now_ms());
    if let Err(err) = workspaces.mark_saved_unimported(&ctx.rip_id, &destination_dir, &now_saved) {
        warn!(%err, rip_id = %ctx.rip_id, "mark_saved_unimported failed after publish");
        let problem = "The album was saved, but state update failed.".to_owned();
        release_slots_for_job(
            discs,
            ctx.job_id,
            Some(&ctx.rip_id),
            ctx.drive.as_deref(),
            Some(DiscDriveState::SavedUnimported),
            Some(problem.clone()),
        );
        discs.emit_now(core);
        return finish_job(core, job_key, JobState::Failed, Some(problem), None);
    }
    info!(
        folder = %destination_dir.display(),
        rip_id = %ctx.rip_id,
        "rip published; scanning into library"
    );

    // Update live slot with published metadata, edition/cover, destination_dir & log info.
    if let Some(ref drive_id) = ctx.drive {
        let small_cover = cover
            .as_ref()
            .and_then(|c| types::small_cover_jpeg(&c.bytes).map(|s| (c.clone(), s)));
        discs.with(drive_id, |slot| {
            if let Some(d) = &mut slot.disc {
                d.edition.clone_from(&report.selected_edition);
                d.manual_metadata.clone_from(&report.manual_metadata);
                if report.selected_edition.is_some() || report.manual_metadata.is_some() {
                    d.chosen = true;
                }
                if report.manual_metadata.is_some() {
                    d.covers.clear();
                } else if let (Some(ed), Some(pair)) = (&report.selected_edition, small_cover) {
                    d.covers.insert(ed.clone(), pair);
                } else if let Some(ed) = &report.selected_edition
                    && !report.has_cover
                {
                    d.covers.remove(ed);
                }
                d.htoa.clone_from(&report.htoa);
                d.tracks.clone_from(&report.tracks);
                d.destination_dir = Some(destination_dir.clone());
                d.log_available = report.log_available;
                d.log_blake3.clone_from(&report.log_blake3);
            }
        });
    }

    import_saved_rip(
        core,
        ImportContext {
            rip_id: &ctx.rip_id,
            drive: ctx.drive.as_deref(),
            job_id: ctx.job_id,
            job_row: ctx.job_row,
            place: &ctx.place,
            destination_dir: &destination_dir,
            expected_audio_files: &expected_audio_files,
            eject_after: ctx.eject_after,
            published_in_this_job: true,
        },
        report,
        cancel,
        stop,
    );
}

struct ImportContext<'a> {
    rip_id: &'a str,
    drive: Option<&'a str>,
    job_id: Id,
    job_row: i64,
    place: &'a Place,
    destination_dir: &'a Path,
    expected_audio_files: &'a [String],
    eject_after: bool,
    published_in_this_job: bool,
}

/// Truthfully scans, projects, and verifies every written audio file exists
/// under the exact source-relative path in `library.db` with a non-empty
/// `ReleaseId` BEFORE calling `mark_completed` and transitioning to `Added`.
/// Stays honestly in `SavedUnimported` if scan/import fails or cannot confirm.
fn import_saved_rip(
    core: &Arc<Core>,
    ctx: ImportContext<'_>,
    report: StoredRipReport,
    cancel: &ritornel_engine::JobCancel,
    stop: &Arc<AtomicBool>,
) {
    let job_key = (ctx.job_row, ctx.job_id);
    let discs = core.discs();
    let workspaces = discs.store().workspaces();

    if let Some(drive_id) = ctx.drive {
        discs.with(drive_id, |slot| {
            slot.state = DiscDriveState::Adding;
            slot.phase = Some(DiscPhase::Scanning);
            slot.problem = None;
        });
        discs.emit_now(core);
    }

    #[cfg(test)]
    discs.run_before_import_hook(ctx.job_id);

    match trigger_and_confirm_import(
        core,
        ctx.place,
        ctx.destination_dir,
        ctx.expected_audio_files,
        cancel,
        stop,
    ) {
        Ok(release_id) => {
            let now = crate::logs::utc(core.now_ms());
            let rel_wire = ReleaseId::from(release_id);
            let rel_str = rel_wire.to_string();
            let summary = serde_json::to_value(&report).ok();
            if let Err(err) =
                workspaces.mark_completed(ctx.rip_id, &rel_str, ctx.destination_dir, summary, &now)
            {
                warn!(%err, rip_id = ctx.rip_id, "could not archive completed rip result");
            }
            let disc_to_eject = {
                let mut seen = lock(discs.state());
                let mut eject_name = None;
                for slot in &mut seen.slots {
                    let is_primary = ctx.drive == Some(slot.id.as_str());
                    let matches_job = slot.active_job_id == Some(ctx.job_id.into());
                    let matches_rip = slot.rip_id.as_deref() == Some(ctx.rip_id);
                    if is_primary || matches_job || matches_rip {
                        if matches_job {
                            slot.active_job_id = None;
                        }
                        slot.phase = None;
                        slot.progress_percent = None;
                        slot.speed_x100 = None;
                        slot.remaining = None;
                        slot.problem = None;
                        slot.away = false;
                        slot.state = DiscDriveState::Added;
                        if let Some(d) = &mut slot.disc {
                            d.in_library = true;
                            d.release_id = Some(rel_wire);
                            d.edition.clone_from(&report.selected_edition);
                            d.manual_metadata.clone_from(&report.manual_metadata);
                            d.destination_dir = Some(ctx.destination_dir.to_path_buf());
                            d.log_available = report.log_available;
                            d.log_blake3.clone_from(&report.log_blake3);
                        }
                        if is_primary && ctx.eject_after {
                            eject_name.clone_from(&slot.disc_name);
                        }
                    }
                }
                eject_name
            };
            discs.emit_now(core);
            if let (Some(drive_id), Some(disc_name)) = (ctx.drive, disc_to_eject)
                && discs.host().eject(&disc_name).is_ok()
            {
                discs.with(drive_id, |slot| {
                    slot.disc_name = None;
                });
                discs.emit_now(core);
            }
            finish_job(core, job_key, JobState::Succeeded, None, None);
        }
        Err(why) => {
            let now = crate::logs::utc(core.now_ms());
            let _ = workspaces.record_saved_unimported_error(ctx.rip_id, &why, &now);
            release_slots_for_job(
                discs,
                ctx.job_id,
                Some(ctx.rip_id),
                ctx.drive,
                Some(DiscDriveState::SavedUnimported),
                Some(why.clone()),
            );
            discs.emit_now(core);
            // Never finish as Canceled after publishing files to disk in this job!
            let final_state = if !ctx.published_in_this_job && is_canceled(cancel, stop) {
                JobState::Canceled
            } else {
                JobState::Failed
            };
            finish_job(core, job_key, final_state, Some(why), None);
        }
    }
}

fn trigger_and_confirm_import(
    core: &Core,
    place: &Place,
    destination_dir: &Path,
    expected_audio_files: &[String],
    cancel: &ritornel_engine::JobCancel,
    stop: &Arc<AtomicBool>,
) -> Result<Id, String> {
    if expected_audio_files.is_empty() {
        return Err(
            "The album was saved, but no expected audio files were recorded for confirmation."
                .to_owned(),
        );
    }

    let deadline = Instant::now() + Duration::from_secs(120);
    let now_mono = core.watching().map(|w| w.mono_ms());

    // 1. Trigger a real scan that will observe our newly published folder.
    loop {
        if is_stopping(cancel, stop) {
            return Err("Import stopped before the library scan could start.".to_owned());
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for an active library scan to finish.".to_owned());
        }
        match core.auto_scan(&place.root, place.source, AutoTrigger::Change, now_mono) {
            // sleep: wait for the active scan to release the source
            Rescan::Busy => std::thread::sleep(Duration::from_millis(50)),
            Rescan::Failed(why) => {
                warn!(%why, "library scan could not start after rip publish");
                return Err("The album was saved, but the library scan could not start.".to_owned());
            }
            Rescan::Started(_) | Rescan::Joined | Rescan::NotDue => break,
        }
    }

    // 2. Wait for the active scan job on this root to finish.
    let active_id = core
        .with_stores(|stores| {
            stores
                .server()
                .active_job("scan", &place.root)
                .ok()
                .flatten()
        })
        .flatten()
        .map(|j| j.public_id);

    if let Some(scan_job_id) = active_id {
        loop {
            if is_stopping(cancel, stop) {
                return Err("Import stopped while waiting for the library scan.".to_owned());
            }
            if Instant::now() >= deadline {
                return Err("Timed out waiting for the library scan to finish.".to_owned());
            }
            let state = core
                .with_stores(|stores| stores.server().job(scan_job_id).ok().flatten())
                .flatten()
                .map(|j| (j.state, j.error));
            match state {
                Some((JobState::Succeeded, _)) => break,
                Some((JobState::Failed, err)) => {
                    warn!(?err, "library scan failed after rip publish");
                    return Err("The album was saved, but the library scan failed.".to_owned());
                }
                Some((JobState::Canceled, _)) => {
                    return Err(
                        "The album was saved, but the library scan was canceled.".to_owned()
                    );
                }
                // sleep: poll the scan that imports this rip
                Some(_) => std::thread::sleep(Duration::from_millis(25)),
                None => break,
            }
        }
    }

    // 3. Catch up catalog projection and verify EVERY expected audio file exists
    // under the exact source-root-relative path AND resolves a non-empty ReleaseId!
    let rel_prefix = relative_prefix(&place.source_root, destination_dir)
        .ok_or_else(|| "The album folder is outside the configured library root.".to_owned())?;
    let confirmed = core.with_library(|_, library| -> Result<Option<Id>, String> {
        library
            .catch_up_catalog_unbounded()
            .map_err(|e| format!("catalog projection failed: {e}"))?;
        let mut resolved_release: Option<Id> = None;
        for rel_file in expected_audio_files {
            let file_rel = if rel_prefix.is_empty() {
                rel_file.clone()
            } else {
                format!("{rel_prefix}/{rel_file}")
            };
            let tracks =
                ritornel_playback::folder_tracks(library, &place.root, &file_rel, core.server_id())
                    .map_err(|e| format!("could not inspect imported tracks: {e}"))?;
            if tracks.is_empty() {
                return Ok(None);
            }
            let Some(rel_id) = tracks.iter().find_map(|t| t.release) else {
                return Ok(None);
            };
            if resolved_release.is_none() {
                resolved_release = Some(rel_id);
            }
        }
        Ok(resolved_release)
    });
    match confirmed {
        Some(Ok(Some(release_id))) => Ok(release_id),
        Some(Ok(None)) => Err(
            "The album was saved, but the library scan did not confirm all tracks with a release."
                .to_owned(),
        ),
        Some(Err(err)) => {
            warn!(%err, "library confirmation failed after rip publish");
            Err("The album was saved, but library confirmation failed.".to_owned())
        }
        None => Err("The server is stopping before library import could be confirmed.".to_owned()),
    }
}

fn resolve_source_root(
    core: &Core,
    stored_source_root: &Path,
    root_name: &str,
    fallback_folder: &Path,
) -> PathBuf {
    if !stored_source_root.as_os_str().is_empty() {
        return stored_source_root.to_path_buf();
    }
    core.with_stores(|stores| {
        stores.server().roots().ok().and_then(|roots| {
            roots
                .into_iter()
                .find(|(name, _)| name == root_name)
                .map(|(_, path)| PathBuf::from(path))
        })
    })
    .flatten()
    .unwrap_or_else(|| fallback_folder.to_path_buf())
}

fn safe_io_reason(err: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match err.kind() {
        PermissionDenied => "permission denied",
        NotFound => "folder not found",
        AlreadyExists => "target already exists",
        ReadOnlyFilesystem => "filesystem is read-only",
        StorageFull => "not enough free disk space",
        _ => "file system error",
    }
}

fn relative_prefix(root: &Path, target: &Path) -> Option<String> {
    let rel = target
        .strip_prefix(root)
        .ok()
        .map(Path::to_path_buf)
        .or_else(|| {
            let canon_root = std::fs::canonicalize(root).ok()?;
            let canon_target = std::fs::canonicalize(target).ok()?;
            canon_target
                .strip_prefix(&canon_root)
                .ok()
                .map(Path::to_path_buf)
        })?;
    Some(
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn run_calibrate_job(
    core: &Arc<Core>,
    job: Job,
    cancel: &ritornel_engine::JobCancel,
    stop: &Arc<AtomicBool>,
) {
    let job_key = (job.id, job.public_id);
    let params: CalibrateJobParams = match serde_json::from_str(&job.params_json) {
        Ok(p) => p,
        Err(e) => {
            return finish_job(core, job_key, JobState::Failed, Some(e.to_string()), None);
        }
    };
    let discs = core.discs();
    let snap = discs.with(&params.drive, |slot| {
        if slot.media_rev != params.media_rev {
            return None;
        }
        let disc = slot.disc.clone()?;
        slot.state = DiscDriveState::Calibrating;
        slot.phase = Some(DiscPhase::Calibrating);
        slot.problem = None;
        Some((
            slot.disc_name.clone(),
            slot.model.clone(),
            slot.serial.clone(),
            slot.stable_id.clone(),
            slot.drive_key.clone(),
            disc,
        ))
    });
    let Some(Some((disc_name, model, serial, stable_id, drive_key, disc))) = snap else {
        clear_slot_job(discs, &params.drive, job.public_id, None);
        discs.emit_now(core);
        return finish_job(
            core,
            job_key,
            JobState::Failed,
            Some("the disc is no longer in the drive".to_owned()),
            None,
        );
    };
    discs.emit_now(core);

    let mut drive = match discs.host().open(
        disc_name.as_deref(),
        &model,
        stable_id.as_deref(),
        serial.as_deref(),
        &disc.toc,
        &mut |_| !is_stopping(cancel, stop),
    ) {
        Ok(d) => d,
        Err(fault) => {
            let state = if is_canceled(cancel, stop) {
                JobState::Canceled
            } else {
                JobState::Failed
            };
            let msg = (state == JobState::Failed).then(|| format!("drive could not open: {fault}"));
            clear_slot_job(
                discs,
                &params.drive,
                job.public_id,
                Some(DiscDriveState::Ready),
            );
            discs.emit_now(core);
            return finish_job(core, job_key, state, msg, None);
        }
    };

    let now = crate::logs::utc(core.now_ms());
    let mut overread_lead_in: Option<bool> = None;
    let mut max_speed: Option<u32> = None;
    let mut cache_sectors: Option<u32> = None;
    let mut accurate_stream: Option<bool> = None;
    let mut c2_supported: Option<bool> = None;
    let mut measured_key_disc: Option<KeyDiscProof> = None;
    let detected_physical_id = drive.physical_id();

    if let Some(caps) = drive.capabilities() {
        overread_lead_in = Some(caps.lead_in_overread);
        if let Some(kbps) = caps.max_read_speed_kbps {
            max_speed = Some(u32::from(kbps) / 176);
        }
    }

    for check in &params.checks {
        if is_canceled(cancel, stop) {
            clear_slot_job(
                discs,
                &params.drive,
                job.public_id,
                Some(DiscDriveState::Ready),
            );
            discs.emit_now(core);
            return finish_job(core, job_key, JobState::Canceled, None, None);
        }
        match check {
            DiscCalibrateCheck::Cache => {
                match calibrate::analyze_cache(drive.as_mut(), &disc.toc) {
                    Ok(CacheProfile::NoCache) => cache_sectors = Some(0),
                    Ok(CacheProfile::Measured(sectors)) => cache_sectors = Some(sectors),
                    Ok(CacheProfile::Unknown) => {}
                    Err(err) => {
                        let msg = format!("cache calibration failed: {err}");
                        clear_slot_job(
                            discs,
                            &params.drive,
                            job.public_id,
                            Some(DiscDriveState::Ready),
                        );
                        discs.emit_now(core);
                        return finish_job(core, job_key, JobState::Failed, Some(msg), None);
                    }
                }
            }
            DiscCalibrateCheck::AccurateStream => {
                match calibrate::check_accurate_stream(drive.as_mut(), &disc.toc) {
                    Ok(res) => match res {
                        AccurateStreamResult::Accurate { .. } => {
                            accurate_stream = Some(true);
                        }
                        AccurateStreamResult::Jittered { .. } => {
                            accurate_stream = Some(false);
                        }
                        AccurateStreamResult::Inconclusive { advertised } => {
                            if advertised.is_some() {
                                accurate_stream = advertised;
                            }
                        }
                    },
                    Err(err) => {
                        let msg = format!("accurate stream check failed: {err}");
                        clear_slot_job(
                            discs,
                            &params.drive,
                            job.public_id,
                            Some(DiscDriveState::Ready),
                        );
                        discs.emit_now(core);
                        return finish_job(core, job_key, JobState::Failed, Some(msg), None);
                    }
                }
            }
            DiscCalibrateCheck::C2 => {
                let offered =
                    drive.extras().c2 || drive.capabilities().is_some_and(|c| c.c2_pointers);
                c2_supported = Some(offered);
            }
            DiscCalibrateCheck::Offset => {
                let ar_reply: Vec<Pressing> = if !disc.known.pressings.is_empty() {
                    disc.known.pressings.clone()
                } else {
                    let policy = core.disc_lookup_policy(false);
                    if let (Some(lookup), Some(rt)) = (discs.lookup_client(), core.runtime()) {
                        rt.block_on(lookup.known_with_policy(&disc.toc, policy))
                            .known
                            .pressings
                    } else {
                        Vec::new()
                    }
                };
                match calibrate::calibrate_offset(drive.as_mut(), &disc.toc, &ar_reply) {
                    OffsetCalibration::Found(cal) => {
                        if !cal.ambiguous {
                            measured_key_disc = Some(KeyDiscProof {
                                disc_id: cal.disc_id.clone(),
                                measured_offset: i32::from(cal.samples),
                                confidence: u32::try_from(cal.matching_tracks).unwrap_or(1),
                                verified_at: now.clone(),
                            });
                        }
                    }
                    OffsetCalibration::NotKeyDisc | OffsetCalibration::NoMatch => {}
                    OffsetCalibration::DriveError(err) => {
                        let msg = format!("offset calibration failed: {err}");
                        clear_slot_job(
                            discs,
                            &params.drive,
                            job.public_id,
                            Some(DiscDriveState::Ready),
                        );
                        discs.emit_now(core);
                        return finish_job(core, job_key, JobState::Failed, Some(msg), None);
                    }
                }
            }
        }
    }

    // Strict cancellation gate BEFORE saving calibration measurements to DriveProfile!
    if is_canceled(cancel, stop) {
        clear_slot_job(
            discs,
            &params.drive,
            job.public_id,
            Some(DiscDriveState::Ready),
        );
        discs.emit_now(core);
        return finish_job(core, job_key, JobState::Canceled, None, None);
    }

    // Serialize against concurrent `discs.setProfile`: reload latest profile
    // under lock and merge ONLY measured calibration fields, preserving overrides!
    let saved_profile = {
        let _profile_guard = discs.lock_profiles();
        if is_canceled(cancel, stop) {
            drop(_profile_guard);
            clear_slot_job(
                discs,
                &params.drive,
                job.public_id,
                Some(DiscDriveState::Ready),
            );
            discs.emit_now(core);
            return finish_job(core, job_key, JobState::Canceled, None, None);
        }
        let profiles = discs.store().profiles();
        match core
            .with_stores(|stores| crate::discs::flush_pending_profiles(&profiles, stores.server()))
        {
            Some(Ok(())) => {}
            Some(Err(err)) => {
                drop(_profile_guard);
                warn!(%err, "could not flush pending drive profiles before calibration save");
                let msg = "Could not flush pending drive profile updates.".to_owned();
                clear_slot_job(
                    discs,
                    &params.drive,
                    job.public_id,
                    Some(DiscDriveState::Ready),
                );
                discs.emit_now(core);
                return finish_job(core, job_key, JobState::Failed, Some(msg), None);
            }
            None => {
                drop(_profile_guard);
                clear_slot_job(
                    discs,
                    &params.drive,
                    job.public_id,
                    Some(DiscDriveState::Ready),
                );
                discs.emit_now(core);
                return finish_job(
                    core,
                    job_key,
                    JobState::Failed,
                    Some("The server is stopping.".to_owned()),
                    None,
                );
            }
        }
        let mut profile = profiles.load(&drive_key).unwrap_or_else(|_| DriveProfile {
            schema_version: SCHEMA_VERSION,
            drive_key: drive_key.clone(),
            vendor: model.vendor.clone(),
            product: model.product.clone(),
            revision: model.revision.clone(),
            serial: serial.clone(),
            stable_id: stable_id.clone().or(detected_physical_id.clone()),
            measured_offset: None,
            offset_source: None,
            offset_confidence: None,
            key_discs: Vec::new(),
            cache_sectors: None,
            accurate_stream: None,
            c2_supported: None,
            c2_empirically_verified: None,
            overread_lead_in: None,
            overread_lead_out: None,
            max_speed: None,
            overrides: DriveOverrides::default(),
            updated_at: now.clone(),
        });
        if let Some(v) = overread_lead_in {
            profile.overread_lead_in = Some(v);
        }
        if let Some(v) = max_speed {
            profile.max_speed = Some(v);
        }
        if let Some(v) = cache_sectors {
            profile.cache_sectors = Some(v);
        }
        if let Some(v) = accurate_stream {
            profile.accurate_stream = Some(v);
        }
        if let Some(v) = c2_supported {
            profile.c2_supported = Some(v);
        }
        if let Some(proof) = measured_key_disc {
            let samples = proof.measured_offset;
            profile.key_discs.retain(|k| k.disc_id != proof.disc_id);
            profile.key_discs.push(proof);
            let obs: Vec<CalibratedOffset> = profile
                .key_discs
                .iter()
                .map(|k| CalibratedOffset {
                    samples: k.measured_offset as i16,
                    matching_tracks: k.confidence as usize,
                    total_tracks: k.confidence as usize,
                    disc_id: k.disc_id.clone(),
                    ambiguous: false,
                })
                .collect();
            if let Some(corroborated) = calibrate::corroborate_calibration(&obs) {
                profile.measured_offset = Some(i32::from(corroborated));
                profile.offset_source = Some("key_disc".to_owned());
                profile.offset_confidence =
                    Some(u32::try_from(profile.key_discs.len()).unwrap_or(2));
            } else {
                profile.measured_offset = Some(samples);
                profile.offset_source = Some("key_disc_single".to_owned());
                profile.offset_confidence = Some(1);
            }
        }
        profile.updated_at = crate::logs::utc(core.now_ms());
        discs.store().profiles().save(&profile).map(|()| profile)
    };

    let profile = match saved_profile {
        Ok(p) => p,
        Err(err) => {
            warn!(%err, "could not save drive profile");
            let msg = "Could not save drive profile.".to_owned();
            clear_slot_job(
                discs,
                &params.drive,
                job.public_id,
                Some(DiscDriveState::Ready),
            );
            discs.emit_now(core);
            return finish_job(core, job_key, JobState::Failed, Some(msg), None);
        }
    };

    clear_slot_job(
        discs,
        &params.drive,
        job.public_id,
        Some(DiscDriveState::Ready),
    );
    discs.emit_now(core);
    let checkpoint = serde_json::to_string(&types::profile_to_wire(&profile)).ok();
    finish_job(core, job_key, JobState::Succeeded, None, checkpoint);
}

fn run_verify_job(
    core: &Arc<Core>,
    job: Job,
    cancel: &ritornel_engine::JobCancel,
    stop: &Arc<AtomicBool>,
) {
    let job_key = (job.id, job.public_id);
    let params: VerifyJobParams = match serde_json::from_str(&job.params_json) {
        Ok(p) => p,
        Err(e) => {
            return finish_job(core, job_key, JobState::Failed, Some(e.to_string()), None);
        }
    };
    if is_canceled(cancel, stop) {
        return finish_job(core, job_key, JobState::Canceled, None, None);
    }

    let policy = core.disc_lookup_policy(params.offline);
    let mut reports: Vec<VerifyReport> = Vec::with_capacity(params.directories.len());

    for directory in &params.directories {
        if is_canceled(cancel, stop) {
            return finish_job(core, job_key, JobState::Canceled, None, None);
        }
        // Pass 1: local read-only verification + layout reconstruction.
        let mut report: VerifyReport = match verify::verify_directory(directory, None) {
            Ok(r) => r,
            Err(err) => {
                warn!(%err, "rip verification failed");
                return finish_job(
                    core,
                    job_key,
                    JobState::Failed,
                    Some(format!("Verification failed: {}.", safe_io_reason(&err))),
                    None,
                );
            }
        };

        if is_canceled(cancel, stop) {
            return finish_job(core, job_key, JobState::Canceled, None, None);
        }

        // Pass 2: optional online AccurateRip/CTDB check when !offline & lookups enabled.
        // Only run online lookup when the physical TOC (including any Mixed-Mode
        // or Enhanced CD data tracks) could be reconstructed accurately.
        let physical_toc = report
            .toc
            .clone()
            .or_else(|| verify::reconstruct_toc(directory));
        if !params.offline
            && policy.online
            && let Some(toc) = physical_toc
            && let (Some(lookup), Some(rt)) = (core.discs().lookup_client(), core.runtime())
        {
            let known = rt.block_on(lookup.known_with_policy(&toc, policy));
            let has_known = !known.known.pressings.is_empty() || !known.known.entries.is_empty();
            if has_known
                && let Ok(online_report) = verify::verify_directory(directory, Some(&known.known))
            {
                report = online_report;
            }
        }
        reports.push(report);
    }

    // Strict cancellation gate BEFORE persisting `last_verify_ok`!
    if is_canceled(cancel, stop) {
        return finish_job(core, job_key, JobState::Canceled, None, None);
    }

    let all_ok = !reports.is_empty() && reports.iter().all(|r| r.ok);

    // Persist `last_verify_ok` on matching rip result, active workspace, & live slot.
    // Never overwrite a report with empty Default on read error, and surface
    // persistence failures cleanly.
    let discs = core.discs();
    if let Some(ref rip_id) = params.rip_id {
        let workspaces = discs.store().workspaces();
        let persist_err: Option<String> = if let Ok(result) = workspaces.load_result(rip_id) {
            match result
                .summary
                .as_ref()
                .and_then(|v| serde_json::from_value::<StoredRipReport>(v.clone()).ok())
            {
                Some(mut stored) => {
                    stored.last_verify_ok = Some(all_ok);
                    match serde_json::to_value(&stored)
                        .map_err(std::io::Error::other)
                        .and_then(|val| workspaces.update_result_summary(rip_id, val).map(|_| ()))
                    {
                        Ok(()) => None,
                        Err(err) => {
                            warn!(%err, %rip_id, "could not persist verify result summary");
                            Some("Could not save verification result.".to_owned())
                        }
                    }
                }
                None => {
                    warn!(%rip_id, "skipping verify persistence: stored rip summary unreadable");
                    Some("Could not load existing rip summary to save verification result.".into())
                }
            }
        } else if let Ok(manifest) = workspaces.load(rip_id) {
            match discs.load_workspace_report(rip_id) {
                Some(mut stored) => {
                    stored.generation = manifest.active_generation.as_ref().map(|g| g.generation);
                    stored.last_verify_ok = Some(all_ok);
                    let keep_cover = stored.published_cover_file.clone();
                    if let Err(err) =
                        workspaces.commit_published_report(rip_id, &stored, keep_cover.as_deref())
                    {
                        warn!(%err, %rip_id, "could not persist workspace verify result");
                        Some("Could not save verification result.".to_owned())
                    } else {
                        None
                    }
                }
                None => {
                    warn!(%rip_id, "skipping verify persistence: workspace report unreadable");
                    Some("Could not load existing rip report to save verification result.".into())
                }
            }
        } else {
            None
        };
        if let Some(err_msg) = persist_err {
            return finish_job(core, job_key, JobState::Failed, Some(err_msg), None);
        }
        let mut seen = lock(discs.state());
        for slot in &mut seen.slots {
            if slot.rip_id.as_deref() == Some(rip_id.as_str())
                && let Some(d) = &mut slot.disc
            {
                d.last_verify_ok = Some(all_ok);
            }
        }
        drop(seen);
        discs.emit_now(core);
    }

    let checkpoint = if reports.len() == 1 {
        reports.first().and_then(|r| serde_json::to_string(r).ok())
    } else {
        serde_json::to_string(&reports).ok()
    };
    if all_ok {
        finish_job(core, job_key, JobState::Succeeded, None, checkpoint);
    } else {
        let summary = verify_failure_summary(&reports);
        finish_job(core, job_key, JobState::Failed, Some(summary), checkpoint);
    }
}

fn verify_failure_summary(reports: &[VerifyReport]) -> String {
    let mut bad_files = 0_usize;
    let mut bad_logs = 0_usize;
    let mut missing = 0_usize;
    let mut decode_errs = 0_usize;
    let mut db_mismatch = false;
    for r in reports {
        bad_files += r.files.iter().filter(|f| !f.ok).count();
        bad_logs += r
            .logs
            .iter()
            .filter(|l| l.integrity == ritornel_rip::log::LogIntegrity::Invalid)
            .count()
            + r.oversized_logs.len();
        missing += r.missing_tracks.len();
        decode_errs += r.decode_errors.len();
        if matches!(
            r.database_status,
            DatabaseVerificationStatus::Mismatch | DatabaseVerificationStatus::Failed
        ) {
            db_mismatch = true;
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if bad_files > 0 {
        parts.push(format!("{bad_files} audio file(s) failed integrity checks"));
    }
    if bad_logs > 0 {
        parts.push(format!("{bad_logs} log file(s) failed checksum checks"));
    }
    if missing > 0 {
        parts.push(format!("{missing} track(s) missing"));
    }
    if decode_errs > 0 {
        parts.push(format!("{decode_errs} decode error(s)"));
    }
    if db_mismatch {
        parts.push("database checksum mismatch".to_owned());
    }
    if parts.is_empty() {
        "Verification failed: album integrity check did not pass.".to_owned()
    } else {
        format!("Verification failed: {}.", parts.join(", "))
    }
}

fn clear_slot_job(discs: &Discs, drive: &str, job_id: Id, fallback_state: Option<DiscDriveState>) {
    let mut seen = lock(discs.state());
    for slot in &mut seen.slots {
        if slot.id == drive || slot.active_job_id == Some(job_id.into()) {
            if slot.active_job_id == Some(job_id.into()) {
                slot.active_job_id = None;
            }
            slot.phase = None;
            slot.progress_percent = None;
            slot.speed_x100 = None;
            slot.remaining = None;
            slot.away = false;
            if let Some(ref st) = fallback_state {
                slot.state = st.clone();
            }
        }
    }
}

fn release_slots_for_job(
    discs: &Discs,
    job_id: Id,
    rip_id: Option<&str>,
    primary_drive: Option<&str>,
    new_state: Option<DiscDriveState>,
    problem: Option<String>,
) {
    let mut seen = lock(discs.state());
    for slot in &mut seen.slots {
        let matches_primary = primary_drive == Some(slot.id.as_str());
        let matches_job = slot.active_job_id == Some(job_id.into());
        let matches_rip = rip_id.is_some() && slot.rip_id.as_deref() == rip_id;
        if matches_primary || matches_job || matches_rip {
            if matches_job {
                slot.active_job_id = None;
            }
            slot.phase = None;
            slot.progress_percent = None;
            slot.speed_x100 = None;
            slot.remaining = None;
            slot.away = false;
            if let Some(ref st) = new_state {
                slot.state = st.clone();
            } else if matches!(
                slot.state,
                DiscDriveState::Ripping | DiscDriveState::Adding | DiscDriveState::Calibrating
            ) {
                slot.state = if slot.disc_name.is_some() {
                    DiscDriveState::Ready
                } else {
                    DiscDriveState::Empty
                };
            }
            slot.problem.clone_from(&problem);
        }
    }
}

fn restore_slot_after_rip_end(
    discs: &Discs,
    drive: &str,
    job_id: Id,
    new_state: DiscDriveState,
    problem: Option<String>,
) {
    release_slots_for_job(discs, job_id, None, Some(drive), Some(new_state), problem);
}

fn ended_text(error: &extract::Error) -> String {
    match error {
        extract::Error::Drive(Fault::InUse) => {
            "Another copy of Ritornel is using this drive. Try again when it is done.".to_owned()
        }
        extract::Error::Drive(Fault::Denied) => DENIED.to_owned(),
        error => format!("The rip failed: {error}."),
    }
}

/// Streams real-time extraction telemetry onto the drive slot and emits
/// throttled `Event::Discs` push events (<= 4/s).
struct RipProgress<'a> {
    core: &'a Core,
    drive: String,
    cancel: &'a ritornel_engine::JobCancel,
    stop: &'a Arc<AtomicBool>,
    /// `(track_number, start, end, selected)` for audio tracks.
    tracks: Vec<(u32, u32, u32, bool)>,
    doubted: BTreeSet<u32>,
    readings: u64,
    reading: Option<u64>,
    began: (Instant, f64),
    sectors_read: u64,
    speed_started: Instant,
}

impl<'a> RipProgress<'a> {
    fn new(
        core: &'a Core,
        drive: &str,
        disc: &Loaded,
        cancel: &'a ritornel_engine::JobCancel,
        stop: &'a Arc<AtomicBool>,
    ) -> Self {
        let tracks = disc
            .toc
            .audio()
            .into_iter()
            .map(|(entry, end)| {
                let num = u32::from(entry.number);
                let selected = disc
                    .tracks
                    .iter()
                    .find(|t| t.number == num)
                    .is_some_and(|t| t.state == DiscTrackState::Waiting);
                (num, entry.start, end, selected)
            })
            .collect();
        let unknown = disc.known.pressings.is_empty() && disc.known.entries.is_empty();
        let now = Instant::now();
        Self {
            core,
            drive: drive.to_owned(),
            cancel,
            stop,
            tracks,
            doubted: BTreeSet::new(),
            readings: if unknown { 2 } else { 1 },
            reading: Some(0),
            began: (now, 0.0),
            sectors_read: 0,
            speed_started: now,
        }
    }

    fn done_ratio(&self, tracks: &[DiscTrackDetail]) -> f64 {
        let mut read = 0_u64;
        let mut all = 0_u64;
        for &(num, _, _, own) in &self.tracks {
            if !own {
                continue;
            }
            if let Some(t) = tracks.iter().find(|t| t.number == num) {
                read += t.read_duration_ms;
                all += t.duration_ms;
            }
        }
        (read as f64 / all.max(1) as f64).clamp(0.0, 1.0)
    }

    fn enter(&mut self, phase: Phase) {
        let (reading, shown) = match phase {
            Phase::Reading => (Some(0), DiscPhase::Reading),
            Phase::ReadingAgain => (Some(1), DiscPhase::ReadingAgain),
            Phase::Settling => (None, DiscPhase::Settling),
            Phase::Repairing => (None, DiscPhase::Repairing),
        };
        if reading == Some(1) {
            self.readings = 2;
        }
        let mut done = 0.0;
        self.core.discs().with(&self.drive, |slot| {
            slot.phase = Some(shown);
            slot.remaining = None;
            if let Some(disc) = &mut slot.disc {
                for track in &mut disc.tracks {
                    if reading == Some(1) && track.state == DiscTrackState::Read {
                        track.read_duration_ms = track.duration_ms / 2;
                    }
                }
                done = self.done_ratio(&disc.tracks);
                slot.progress_percent = Some((done * 100.0).round().clamp(0.0, 100.0) as u8);
            }
        });
        if self.reading != reading || self.began.1 == 0.0 {
            self.began = (Instant::now(), done);
        }
        self.reading = reading;
        self.core.discs().emit_now(self.core);
    }

    fn read(&mut self, from: u32, states: &[State]) {
        let Some(reading) = self.reading else { return };
        let to = from + states.len() as u32;
        self.sectors_read = self.sectors_read.saturating_add(states.len() as u64);
        for &(num, start, end, _) in &self.tracks {
            let mut own = (from..)
                .zip(states)
                .filter(|(s, _)| (start..end).contains(s));
            if own.any(|(_, state)| *state == State::Suspect) {
                self.doubted.insert(num);
            }
        }
        let elapsed_speed = self.speed_started.elapsed().as_secs_f64();
        let speed_x100 = (elapsed_speed >= 0.25 && self.sectors_read > 0)
            .then(|| ((self.sectors_read as f64 / elapsed_speed) / 75.0 * 100.0).round() as u32);
        self.core.discs().with(&self.drive, |slot| {
            if let Some(disc) = &mut slot.disc {
                for &(num, start, end, own) in &self.tracks {
                    if !own || to <= start || from >= end {
                        continue;
                    }
                    let Some(track) = disc.tracks.iter_mut().find(|t| t.number == num) else {
                        continue;
                    };
                    if matches!(track.state, DiscTrackState::Verified) {
                        continue;
                    }
                    let read = types::ms(to.min(end) - start) + reading * track.duration_ms;
                    track.read_duration_ms = (read / self.readings).min(track.duration_ms);
                    track.state = if to < end {
                        DiscTrackState::Reading
                    } else if reading == 1 && !self.doubted.contains(&num) {
                        DiscTrackState::Consistent
                    } else {
                        DiscTrackState::Read
                    };
                }
                let done = self.done_ratio(&disc.tracks);
                slot.progress_percent = Some((done * 100.0).round().clamp(0.0, 100.0) as u8);
                slot.speed_x100 = speed_x100;
                let (began, before) = self.began;
                let elapsed = began.elapsed();
                slot.remaining = (elapsed > Duration::from_secs(2) && done > before)
                    .then(|| elapsed.mul_f64((1.0 - done).max(0.0) / (done - before)));
            }
        });
        self.core.discs().emit_progress(self.core);
    }
}

impl Watch for RipProgress<'_> {
    fn on(&mut self, event: Event<'_>) -> bool {
        match event {
            Event::Phase(phase) => self.enter(phase),
            Event::Sectors(from, states) => {
                if states.first() != Some(&State::Unread) {
                    self.read(from, states);
                }
            }
            Event::Proven(number, proof) => {
                self.core.discs().with(&self.drive, |slot| {
                    if let Some(disc) = &mut slot.disc
                        && let Some(track) = disc
                            .tracks
                            .iter_mut()
                            .find(|t| t.number == u32::from(number))
                    {
                        track.state = DiscTrackState::Verified;
                        track.read_duration_ms = track.duration_ms;
                        if let Some(m) = proof.accurate_rip {
                            track.accurate_rip_v1 = m.matched_v1.then_some(m.v1_confidence);
                            track.accurate_rip_v2 = m.matched_v2.then_some(m.v2_confidence);
                            track.accurate_rip_total = m.total_submissions;
                            track.accurate_rip_shift = Some(m.shift);
                        }
                        track.ctdb = proof.ctdb;
                    }
                });
                self.core.discs().emit_progress(self.core);
            }
            Event::Away(away) => {
                self.core.discs().with(&self.drive, |slot| slot.away = away);
                self.core.discs().emit_now(self.core);
            }
        }
        !is_stopping(self.cancel, self.stop)
    }
}
