//! The 12 Contract 23 `discs.*` RPC handlers. See [`crate::discs`].

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ritornel_contract::methods::{
    DiscsCalibrate, DiscsDiscard, DiscsEject, DiscsKeep, DiscsLookup, DiscsRip, DiscsSetProfile,
    DiscsVerify, Method,
};
use ritornel_contract::{
    CommandId, DiscCalibrateParams, DiscCover, DiscCoverParams, DiscDiscardParams, DiscDriveDetail,
    DiscDriveState, DiscDrives, DiscEjectParams, DiscGapMode, DiscGetParams, DiscJobStarted,
    DiscKeepExpectedState, DiscKeepParams, DiscListParams, DiscLogPage, DiscLogParams,
    DiscLookupAction, DiscLookupParams, DiscOutputFormat, DiscProfileSet, DiscRipParams,
    DiscSetProfileParams, DiscVerifyParams, DiscsParams, ErrorCode, ErrorReason, Id,
    MAX_DISC_LOG_PAGE_BYTES, MAX_EDITIONS_PAGE, OpsEntityKind, Patch, Permission, Receipt,
    RpcError, SourcesAddParams, hex,
};
use ritornel_engine::{Command, NewJob};
use ritornel_rip::accuraterip;
use ritornel_rip::log;
use ritornel_rip::lookup::LookupPolicy;

use super::calls::{in_library, no_library};
use super::{Core, Stores, fingerprint};
use crate::discs::types;
use crate::discs::worker::{
    CalibrateJobParams, JOB_CALIBRATE, JOB_KEEP, JOB_LOOKUP, JOB_RIP, JOB_VERIFY, KeepJobParams,
    LookupJobParams, RipJobParams, VerifyJobParams,
};
use crate::discs::{Discs, Place, holder, lock};
use crate::discs_store::profiles::{DriveKey, DriveOverrides, DriveProfile};
use crate::discs_store::workspace::WorkspaceState;
use crate::discs_store::{SCHEMA_VERSION, validate_id};
use crate::session::Session;

/// Default library source root name for CD rips.
const ROOT: &str = "Ritornel Rips";

fn command<M: Method>(id: CommandId, params: &M::Params) -> Result<Command, RpcError> {
    Ok(Command {
        id: id.into(),
        fingerprint: fingerprint::<M>(params)?,
    })
}

fn invalid(field: &'static str, msg: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::Invalid, msg).with_detail("field", field)
}

fn busy_error() -> RpcError {
    RpcError::new(
        ErrorCode::Conflict,
        "the drive is busy with another operation",
    )
    .with_reason(ErrorReason::Busy)
}

fn not_set_up() -> RpcError {
    RpcError::new(
        ErrorCode::Forbidden,
        "There is no folder for rips yet. Rip a first disc in Ritornel on the computer that \
         has the drive.",
    )
}

fn map_store_err(err: ritornel_engine::Error) -> RpcError {
    match err {
        ritornel_engine::Error::JobUnderWay => busy_error(),
        other => super::failed(crate::Error::Store(other)),
    }
}

fn replay_job_rip_id(job: &ritornel_engine::Job) -> Option<String> {
    let val: serde_json::Value = serde_json::from_str(&job.params_json).ok()?;
    val.get("ripId")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

impl Core {
    /// Who is asked which album a disc is, at the pace all of the server keeps.
    pub(crate) fn catalogue(&self) -> Option<Arc<dyn ritornel_source::Catalogue>> {
        self.services.catalogue.clone()
    }

    pub(crate) fn disc_source(&self) -> Option<Arc<dyn ritornel_source::DiscSource>> {
        self.services.disc_source.clone()
    }

    pub(crate) fn mb_details(&self) -> Option<Arc<dyn ritornel_source::ReleaseDetailsSource>> {
        self.services.mb_details.clone()
    }

    pub(crate) fn discogs_details(&self) -> Option<Arc<dyn ritornel_source::ReleaseDetailsSource>> {
        self.services.discogs_details.clone()
    }

    /// Central `LookupPolicy` enforced across AccurateRip, CTDB, MusicBrainz,
    /// Discogs, and Cover Art for all disc operations.
    pub(crate) fn disc_lookup_policy(&self, force_offline: bool) -> LookupPolicy {
        if force_offline || !self.services.lookups_flags.enabled {
            return LookupPolicy::offline();
        }
        LookupPolicy {
            online: true,
            musicbrainz: self.services.lookups_flags.musicbrainz,
            discogs: self.services.lookups_flags.discogs,
            accuraterip: true,
            ctdb: true,
            cover_art: self.services.lookups_flags.musicbrainz,
            drive_offsets: true,
        }
    }

    /// Whether `discs.list` discovery may trigger background online lookups.
    pub(crate) fn disc_auto_lookup_enabled(&self) -> bool {
        if !self.services.lookups_flags.enabled {
            return false;
        }
        self.with_stores(|stores| {
            self.effective_ripping_settings(stores, false)
                .map(|s| s.auto_lookup.value)
                .unwrap_or(false)
        })
        .unwrap_or(false)
    }

    pub(crate) fn discs(&self) -> &Discs {
        &self.discs
    }

    pub(super) fn offers_discs(&self) -> bool {
        true
    }

    fn whole(&self) -> Result<Arc<Self>, RpcError> {
        self.me
            .upgrade()
            .ok_or_else(|| RpcError::new(ErrorCode::Unavailable, "the server is stopping"))
    }

    /// Whether the library has a rip of a disc, by its MusicBrainz disc ID.
    pub(crate) fn has_disc(&self, disc_id: &str) -> bool {
        self.with_library(|_, library| {
            library
                .discs(&DiscsParams { folder: None })
                .is_ok_and(|found| found.discs.iter().any(|disc| disc.disc_id == disc_id))
        })
        .unwrap_or(false)
    }

    pub(super) fn discs_list(
        &self,
        params: &DiscListParams,
        show_paths: bool,
    ) -> Result<DiscDrives, RpcError> {
        Discs::list(&self.whole()?, params, show_paths)
    }

    pub(super) fn discs_get(
        &self,
        stores: &Stores,
        params: &DiscGetParams,
        show_paths: bool,
    ) -> Result<DiscDriveDetail, RpcError> {
        if params.drive.is_some() == params.rip_id.is_some() {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "supply exactly one of drive or ripId",
            ));
        }
        let editions_limit = match params.editions_limit {
            Some(0) => return Err(invalid("editionsLimit", "editionsLimit must be at least 1")),
            Some(n) => n.min(MAX_EDITIONS_PAGE) as usize,
            None => MAX_EDITIONS_PAGE as usize,
        };
        let editions_offset = match params.editions_cursor.as_deref() {
            Some(raw) => types::decode_cursor(raw)
                .ok_or_else(|| invalid("editionsCursor", "invalid editionsCursor"))?,
            None => 0,
        };
        let settings = self.effective_ripping_settings(stores, true)?;
        match (&params.drive, &params.rip_id) {
            (Some(drive), None) => self.discs.detail_for_drive(
                drive,
                &settings,
                show_paths,
                editions_limit,
                editions_offset,
            ),
            (None, Some(rip_id)) => {
                validate_id(rip_id).map_err(|_| invalid("ripId", "invalid ripId"))?;
                self.discs.detail_for_rip(
                    rip_id,
                    &settings,
                    show_paths,
                    editions_limit,
                    editions_offset,
                )
            }
            _ => Err(RpcError::new(
                ErrorCode::Invalid,
                "supply exactly one of drive or ripId",
            )),
        }
    }

    pub(super) fn discs_cover(&self, params: &DiscCoverParams) -> Result<DiscCover, RpcError> {
        let has_drive = params.drive.is_some() || params.media_rev.is_some();
        let has_rip = params.rip_id.is_some();
        if has_drive == has_rip {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "supply either drive with mediaRev, or ripId",
            ));
        }
        if let Some(ref rip_id) = params.rip_id {
            validate_id(rip_id).map_err(|_| invalid("ripId", "invalid ripId"))?;
            let info = self
                .discs
                .read_rip_cover_info(rip_id)
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no such rip exists"))?;
            if let Some(ref req_ed) = params.edition {
                if info.saved_edition.as_deref() == Some(req_ed.as_str())
                    && let Some(jpeg) = info.saved_jpeg
                {
                    return Ok(DiscCover {
                        disc_id: info.disc_id,
                        media_rev: None,
                        edition: Some(req_ed.clone()),
                        hex: hex::encode(&jpeg),
                    });
                }
                let album = info.report.as_ref().and_then(|r| {
                    let ids = types::edition_ids(&r.editions);
                    r.editions
                        .iter()
                        .zip(ids)
                        .find(|(_, id)| id == req_ed)
                        .map(|(a, _)| a.clone())
                });
                let policy = self.disc_lookup_policy(false);
                let fetched = album
                    .filter(|_| policy.online && policy.cover_art)
                    .and_then(|album| {
                        let lookup = self.discs.lookup_client()?;
                        let rt = self.runtime()?;
                        rt.block_on(lookup.cover_for_edition(&album, policy))
                            .into_matched()
                            .and_then(|cov| types::small_cover_jpeg(&cov.bytes))
                    });
                let Some(jpeg) = fetched else {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        "that rip has no cover for that edition",
                    ));
                };
                return Ok(DiscCover {
                    disc_id: info.disc_id,
                    media_rev: None,
                    edition: Some(req_ed.clone()),
                    hex: hex::encode(&jpeg),
                });
            }
            let Some(jpeg) = info.saved_jpeg else {
                return Err(RpcError::new(ErrorCode::NotFound, "that rip has no cover"));
            };
            return Ok(DiscCover {
                disc_id: info.disc_id,
                media_rev: None,
                edition: info.saved_edition,
                hex: hex::encode(&jpeg),
            });
        }
        let (Some(drive), Some(media_rev)) = (params.drive.as_deref(), params.media_rev) else {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "drive and mediaRev must both be supplied together",
            ));
        };
        let (disc_id, target_edition, cached_jpeg, album_to_fetch) = {
            let seen = lock(self.discs.state());
            let slot = seen.slots.iter().find(|s| s.id == drive).ok_or_else(|| {
                RpcError::new(ErrorCode::NotFound, "no such CD drive is attached")
            })?;
            if slot.media_rev != media_rev {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "the disc in the drive has changed",
                ));
            }
            let disc = slot
                .disc
                .as_ref()
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no disc is in that drive"))?;
            let ed = params.edition.clone().or_else(|| disc.edition.clone());
            let cached = ed
                .as_deref()
                .and_then(|e| disc.covers.get(e))
                .map(|(_, small)| small.clone());
            let fetch_album = if cached.is_none() {
                match ed.as_deref() {
                    Some(e) => match disc.find_album_by_edition(e) {
                        Some(a) => Some(a.clone()),
                        None if params.edition.is_some() => {
                            return Err(invalid(
                                "edition",
                                "the disc is not known to be of that edition",
                            ));
                        }
                        None => None,
                    },
                    None => None,
                }
            } else {
                None
            };
            (disc.id.clone(), ed, cached, fetch_album)
        };

        let jpeg = if let Some(jpeg) = cached_jpeg {
            jpeg
        } else if let Some(album) = album_to_fetch {
            let policy = self.disc_lookup_policy(false);
            let fetched = if policy.online && policy.cover_art {
                let lookup = self.discs.lookup_client();
                let rt = self.runtime();
                lookup.zip(rt).and_then(|(l, rt)| {
                    rt.block_on(l.cover_for_edition(&album, policy))
                        .into_matched()
                })
            } else {
                None
            };
            let Some(cov) = fetched else {
                return Err(RpcError::new(ErrorCode::NotFound, "that disc has no cover"));
            };
            let Some(small) = types::small_cover_jpeg(&cov.bytes) else {
                return Err(RpcError::new(
                    ErrorCode::NotFound,
                    "that disc cover could not be encoded",
                ));
            };
            if let Some(ref ed_id) = target_edition {
                self.discs.with(drive, |slot| {
                    if slot.media_rev == media_rev
                        && let Some(d) = &mut slot.disc
                    {
                        d.covers.insert(ed_id.clone(), (cov, small.clone()));
                    }
                });
            }
            small
        } else {
            return Err(RpcError::new(ErrorCode::NotFound, "that disc has no cover"));
        };

        Ok(DiscCover {
            disc_id,
            media_rev: Some(media_rev),
            edition: target_edition,
            hex: hex::encode(&jpeg),
        })
    }

    pub(super) fn discs_log(
        &self,
        params: &DiscLogParams,
        show_paths: bool,
    ) -> Result<DiscLogPage, RpcError> {
        validate_id(&params.rip_id).map_err(|_| invalid("ripId", "invalid ripId"))?;
        let raw_text = self.discs.read_rip_log(&params.rip_id).ok_or_else(|| {
            RpcError::new(ErrorCode::NotFound, "no log is available for that rip")
        })?;
        let integrity = types::map_log_integrity(log::verify_log(&raw_text));
        let text = if show_paths {
            raw_text
        } else {
            raw_text
                .split_inclusive('\n')
                .filter(|line| !types::contains_host_path(line))
                .collect()
        };
        let total_bytes = u32::try_from(text.len())
            .map_err(|_| RpcError::new(ErrorCode::Internal, "log exceeds supported byte size"))?;
        let offset = params.offset_bytes.unwrap_or(0) as usize;
        if offset > text.len() || !text.is_char_boundary(offset) {
            return Err(invalid(
                "offsetBytes",
                "offsetBytes must lie on a UTF-8 character boundary within the log",
            ));
        }
        let limit = match params.limit_bytes {
            Some(n) if n < 4 => {
                return Err(invalid("limitBytes", "limitBytes must be at least 4"));
            }
            Some(n) => n.min(MAX_DISC_LOG_PAGE_BYTES) as usize,
            None => MAX_DISC_LOG_PAGE_BYTES as usize,
        };
        let mut end = offset.saturating_add(limit).min(text.len());
        while end > offset && !text.is_char_boundary(end) {
            end -= 1;
        }
        let slice = text.get(offset..end).unwrap_or_default().to_owned();
        let next_offset_bytes = (end < text.len()).then_some(end as u32);
        let blake3 = blake3::hash(text.as_bytes()).to_hex().to_string();
        Ok(DiscLogPage {
            offset_bytes: offset as u32,
            text: slice,
            total_bytes,
            next_offset_bytes,
            blake3,
            integrity,
        })
    }

    pub(super) fn discs_lookup(
        &self,
        stores: &Stores,
        session: &Session,
        params: &DiscLookupParams,
    ) -> Result<DiscJobStarted, RpcError> {
        let cmd = command::<DiscsLookup>(params.command_id, params)?;
        if let Some(existing) = stores.server().job_of_command(cmd).map_err(map_store_err)? {
            return Ok(DiscJobStarted {
                receipt: Receipt::accepted(params.command_id, None),
                job_id: existing.public_id.into(),
                rip_id: None,
            });
        }

        // Strict action/source/release validation.
        match params.action {
            DiscLookupAction::ResolveRelease => {
                if params.source.is_none() {
                    return Err(invalid("source", "source is required for resolve_release"));
                }
                if params
                    .release
                    .as_deref()
                    .map(str::trim)
                    .is_none_or(str::is_empty)
                {
                    return Err(invalid(
                        "release",
                        "release is required for resolve_release",
                    ));
                }
            }
            DiscLookupAction::Identify | DiscLookupAction::Refresh | DiscLookupAction::Fuzzy => {
                if params.source.is_some() {
                    return Err(invalid(
                        "source",
                        "source is only allowed for resolve_release",
                    ));
                }
                if params.release.is_some() {
                    return Err(invalid(
                        "release",
                        "release is only allowed for resolve_release",
                    ));
                }
            }
        }

        let op_guard = self
            .discs
            .try_claim_drive(&params.drive)
            .map_err(|()| busy_error())?;

        let drive_key = {
            let seen = lock(self.discs.state());
            let slot = seen
                .slots
                .iter()
                .find(|s| s.id == params.drive)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::NotFound, "no such CD drive is attached")
                })?;
            if slot.media_rev != params.media_rev || slot.disc.is_none() {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "that disc is not in the drive any more",
                ));
            }
            if slot.holds_rip() {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "finish or discard the held rip before looking up this drive",
                ));
            }
            slot.drive_key.as_str().to_owned()
        };

        let job_params = LookupJobParams {
            drive: params.drive.clone(),
            media_rev: params.media_rev,
            action: params.action,
            source: params.source,
            release: params.release.as_deref().map(|s| s.trim().to_owned()),
        };
        let params_json = serde_json::to_string(&job_params)
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
        let target = self
            .new_id()
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        let (job, created) = stores
            .server()
            .start_job_of_its_own(
                cmd,
                DiscsLookup::NAME,
                NewJob {
                    kind: JOB_LOOKUP,
                    dedupe_key: drive_key,
                    target_kind: "disc",
                    target,
                    params_json,
                    session: session.public_id(),
                },
            )
            .map_err(map_store_err)?;
        if created {
            op_guard.commit_job(job.public_id);
            self.discs.with(&params.drive, |slot| {
                slot.active_job_id = Some(job.public_id.into());
                slot.state = DiscDriveState::Identifying;
                slot.problem = None;
            });
            self.discs.emit_now(self);
            self.publish_stored_job(stores, &job);
            self.jobs().wake();
        }
        Ok(DiscJobStarted {
            receipt: Receipt::accepted(params.command_id, None),
            job_id: job.public_id.into(),
            rip_id: None,
        })
    }

    pub(super) fn discs_rip(
        &self,
        stores: &Stores,
        session: &Session,
        params: &DiscRipParams,
    ) -> Result<DiscJobStarted, RpcError> {
        let cmd = command::<DiscsRip>(params.command_id, params)?;
        if let Some(existing) = stores.server().job_of_command(cmd).map_err(map_store_err)? {
            return Ok(DiscJobStarted {
                receipt: Receipt::accepted(params.command_id, None),
                job_id: existing.public_id.into(),
                rip_id: replay_job_rip_id(&existing),
            });
        }

        if params.edition.is_some() && params.manual_metadata.is_some() {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "edition and manualMetadata are mutually exclusive",
            ));
        }
        if let Some(ref manual) = params.manual_metadata {
            types::validate_manual_metadata(manual).map_err(|(f, m)| invalid(f, m))?;
        }

        let library_id = self
            .library(stores, |lib| lib.meta().map_err(in_library))?
            .library_id;
        let settings = self.effective_ripping_settings(stores, true)?;

        let (rip_id, retry) = if let Some(ref existing_rip_id) = params.rip_id {
            validate_id(existing_rip_id).map_err(|_| invalid("ripId", "invalid ripId"))?;
            (existing_rip_id.clone(), true)
        } else {
            let fresh = self
                .new_id()
                .map_err(|e| super::failed(crate::Error::Store(e)))?;
            (format!("rip_{}", hex::encode(fresh.as_bytes())), false)
        };

        let op_guard = self
            .discs
            .try_claim_rip(Some(&params.drive), &rip_id, false)
            .map_err(|()| busy_error())?;

        let (drive_key, model, has_edition, toc, audio_numbers) = {
            let seen = lock(self.discs.state());
            let slot = seen
                .slots
                .iter()
                .find(|s| s.id == params.drive)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::NotFound, "no such CD drive is attached")
                })?;
            if slot.media_rev != params.media_rev {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "the disc in the drive has changed",
                ));
            }
            let disc = slot
                .disc
                .as_ref()
                .filter(|d| d.id == params.disc_id)
                .ok_or_else(|| {
                    RpcError::new(
                        ErrorCode::Conflict,
                        "that disc is not in the drive any more",
                    )
                })?;
            if slot.state == DiscDriveState::Identifying || disc.toc.audio().is_empty() {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "the drive is not ready to rip",
                ));
            }
            let has_edition = retry
                || params
                    .edition
                    .as_deref()
                    .is_none_or(|ed| disc.find_album_by_edition(ed).is_some());
            let audio_numbers: Vec<u8> = disc.toc.audio().iter().map(|(e, _)| e.number).collect();
            (
                slot.drive_key.clone(),
                slot.model.clone(),
                has_edition,
                disc.toc.clone(),
                audio_numbers,
            )
        };

        if !has_edition {
            return Err(invalid(
                "edition",
                "the disc is not known to be of that edition",
            ));
        }

        let (
            effective,
            naming_template,
            selected_tracks,
            frozen_edition,
            frozen_manual,
            dest_override,
        ) = if retry {
            let manifest = self
                .discs
                .store()
                .workspaces()
                .load(&rip_id)
                .map_err(|_| RpcError::new(ErrorCode::NotFound, "no such rip exists"))?;
            if manifest.state != WorkspaceState::Held {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "only a held rip can be retried",
                ));
            }
            if manifest.plan.disc_id != params.disc_id {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "that held rip is for a different disc",
                ));
            }
            self.discs
                .store()
                .workspaces()
                .verify_active_generation(&rip_id)
                .map_err(|_| {
                    RpcError::new(ErrorCode::Conflict, "held rip checkpoint is damaged")
                })?;
            let committed = self.discs.load_workspace_report(&rip_id);
            let effective = types::effective_options_from_plan(
                &manifest,
                committed
                    .as_ref()
                    .and_then(|r| r.effective_options.as_ref()),
            );
            let manual: Option<ritornel_contract::DiscManualMetadata> = manifest
                .plan
                .manual_metadata
                .as_ref()
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .or_else(|| committed.as_ref().and_then(|r| r.manual_metadata.clone()));
            let edition = if manual.is_some() {
                None
            } else {
                manifest
                    .plan
                    .selected_edition
                    .clone()
                    .or_else(|| committed.as_ref().and_then(|r| r.selected_edition.clone()))
            };
            let retry_tracks = if let Some(ref requested) = params.tracks {
                if requested.is_empty() {
                    return Err(invalid("tracks", "tracks must not be empty"));
                }
                let mut seen_t = HashSet::new();
                let mut out = Vec::with_capacity(requested.len());
                for &num in requested {
                    let Ok(t8) = u8::try_from(num) else {
                        return Err(invalid("tracks", "track number is out of range"));
                    };
                    if t8 == 0 {
                        if toc.hidden_sectors() == 0 {
                            return Err(invalid(
                                "tracks",
                                "track 0 is only valid when the disc has a hidden track",
                            ));
                        }
                    } else if !audio_numbers.contains(&t8) {
                        return Err(invalid(
                            "tracks",
                            format!("track {num} is not an audio track on this disc"),
                        ));
                    } else if let Some(ref planned) = manifest.plan.selected_tracks
                        && !planned.contains(&t8)
                    {
                        return Err(invalid(
                            "tracks",
                            format!("track {num} was not part of this rip"),
                        ));
                    }
                    if !seen_t.insert(t8) {
                        return Err(invalid("tracks", "duplicate track number in tracks"));
                    }
                    out.push(t8);
                }
                out.sort_unstable();
                Some(out)
            } else {
                None
            };
            (
                effective,
                manifest.plan.naming_template.clone(),
                retry_tracks,
                edition,
                manual,
                Some(manifest.plan.destination_root),
            )
        } else {
            // Validate partial track selection for fresh rips.
            let selected_tracks = if let Some(ref requested) = params.tracks {
                if requested.is_empty() {
                    return Err(invalid("tracks", "tracks must not be empty"));
                }
                let mut seen_t = HashSet::new();
                let mut out = Vec::with_capacity(requested.len());
                for &num in requested {
                    let Ok(t8) = u8::try_from(num) else {
                        return Err(invalid("tracks", "track number is out of range"));
                    };
                    if !audio_numbers.contains(&t8) {
                        return Err(invalid(
                            "tracks",
                            format!("track {num} is not an audio track on this disc"),
                        ));
                    }
                    if !seen_t.insert(t8) {
                        return Err(invalid("tracks", "duplicate track number in tracks"));
                    }
                    out.push(t8);
                }
                out.sort_unstable();
                Some(out)
            } else {
                None
            };

            let profile = self.discs.load_profile(&drive_key);
            let db_offset = self.discs.cached_db_offset(&model);
            let mut effective =
                types::effective_options_for(&settings, profile.as_ref(), db_offset);
            if let Some(v) = params.rip_mode {
                effective.rip_mode = v;
            }
            if let Some(v) = params.output_format {
                effective.output_format = v;
            }
            if let Some(v) = params.flac_compression {
                effective.flac_compression = v;
            }
            if let Some(v) = params.gap_mode {
                effective.gap_mode = v;
            }
            if let Some(v) = params.compute_replaygain {
                effective.compute_replaygain = v;
            }
            if let Some(v) = params.deemphasize {
                effective.deemphasize = v;
            }
            if let Some(v) = params.write_cue {
                effective.write_cue = v;
            }
            if let Some(v) = params.write_log {
                effective.write_log = v;
            }
            if let Some(v) = params.strict_edges {
                effective.strict_edges = v;
            }
            if let Some(v) = params.eject_after_rip {
                effective.eject_after_rip = v;
            }

            let is_partial = selected_tracks
                .as_ref()
                .is_some_and(|sel| sel.len() < audio_numbers.len());
            if is_partial && effective.gap_mode == DiscGapMode::SingleFile {
                return Err(invalid(
                    "gapMode",
                    "single_file gap mode requires all audio tracks",
                ));
            }
            if is_partial && effective.gap_mode == DiscGapMode::Prepend {
                let audio = toc.audio();
                let first_audio = audio.first().map(|(e, _)| e.number);
                let sel = selected_tracks.as_deref().unwrap_or(&[]);
                let selected_audio: Vec<_> = audio
                    .into_iter()
                    .filter(|(e, _)| sel.contains(&e.number))
                    .collect();
                let missing_prev = selected_audio.iter().enumerate().any(|(at, (entry, _))| {
                    if Some(entry.number) == first_audio {
                        false
                    } else {
                        at.checked_sub(1)
                            .and_then(|i| selected_audio.get(i))
                            .is_none_or(|(_, prev_end)| *prev_end != entry.start)
                    }
                });
                if missing_prev {
                    return Err(invalid(
                        "tracks",
                        "prepend gap mode requires each selected track's preceding track \
                         to also be selected",
                    ));
                }
            }
            if effective.gap_mode == DiscGapMode::SingleFile
                && effective.output_format == DiscOutputFormat::Flac
                && toc.entries.first().is_some_and(|e| e.data)
            {
                return Err(invalid(
                    "gapMode",
                    "single_file FLAC is not supported for mixed-mode discs with a leading \
                     data track",
                ));
            }
            (
                effective,
                settings.naming_template.value.clone(),
                selected_tracks,
                params.edition.clone(),
                params.manual_metadata.clone(),
                None,
            )
        };

        let target_dir =
            dest_override.or_else(|| settings.output_dir.value.as_deref().map(PathBuf::from));
        let place = self.place_for_rips(stores, session, target_dir)?;

        let job_params = RipJobParams {
            drive: params.drive.clone(),
            drive_key: drive_key.as_str().to_owned(),
            media_rev: params.media_rev,
            disc_id: params.disc_id.clone(),
            rip_id: rip_id.clone(),
            retry,
            offline: params.offline.unwrap_or(false),
            edition: frozen_edition,
            manual_metadata: frozen_manual,
            tracks: selected_tracks,
            options: effective,
            naming_template,
            dest_folder: place.folder,
            dest_source_root: place.source_root,
            dest_root: place.root,
            dest_source: place.source,
            library_id: library_id.to_string(),
        };
        let params_json = serde_json::to_string(&job_params)
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
        let target = self
            .new_id()
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        let (job, created) = stores
            .server()
            .start_job_of_its_own(
                cmd,
                DiscsRip::NAME,
                NewJob {
                    kind: JOB_RIP,
                    dedupe_key: drive_key.as_str().to_owned(),
                    target_kind: "disc",
                    target,
                    params_json,
                    session: session.public_id(),
                },
            )
            .map_err(map_store_err)?;
        if created {
            op_guard.commit_job(job.public_id);
            {
                let mut seen = lock(self.discs.state());
                // Enforce exclusive slot ownership: at most one live drive slot
                // may own `rip_id`. Atomically detach any other idle/ejected slot
                // as ownership transfers to `params.drive`.
                let mut to_empty = Vec::new();
                for (idx, slot) in seen.slots.iter_mut().enumerate() {
                    if slot.id != params.drive && slot.rip_id.as_deref() == Some(rip_id.as_str()) {
                        slot.rip_id = None;
                        if !slot.busy() {
                            slot.problem = None;
                            slot.phase = None;
                            slot.progress_percent = None;
                            slot.speed_x100 = None;
                            slot.remaining = None;
                            if slot.disc_name.is_some() {
                                slot.state = DiscDriveState::Ready;
                                if let Some(d) = &mut slot.disc {
                                    let (htoa, tracks) = types::initial_tracks_from_toc(&d.toc);
                                    d.htoa = htoa;
                                    d.tracks = tracks;
                                }
                            } else {
                                to_empty.push(idx);
                            }
                        }
                    }
                }
                for idx in to_empty {
                    seen.empty_slot(idx);
                }
                if let Some(slot) = seen.slots.iter_mut().find(|s| s.id == params.drive) {
                    slot.active_job_id = Some(job.public_id.into());
                    slot.rip_id = Some(rip_id.clone());
                    slot.state = DiscDriveState::Ripping;
                    slot.problem = None;
                }
            }
            self.discs.emit_now(self);
            self.publish_stored_job(stores, &job);
            self.jobs().wake();
        }
        Ok(DiscJobStarted {
            receipt: Receipt::accepted(params.command_id, None),
            job_id: job.public_id.into(),
            rip_id: Some(rip_id),
        })
    }

    pub(super) fn discs_keep(
        &self,
        stores: &Stores,
        session: &Session,
        params: &DiscKeepParams,
    ) -> Result<DiscJobStarted, RpcError> {
        let cmd = command::<DiscsKeep>(params.command_id, params)?;
        if let Some(existing) = stores.server().job_of_command(cmd).map_err(map_store_err)? {
            return Ok(DiscJobStarted {
                receipt: Receipt::accepted(params.command_id, None),
                job_id: existing.public_id.into(),
                rip_id: replay_job_rip_id(&existing).or_else(|| Some(params.rip_id.clone())),
            });
        }

        validate_id(&params.rip_id).map_err(|_| invalid("ripId", "invalid ripId"))?;
        match params.expected_state {
            DiscKeepExpectedState::SavedUnimported => {
                if params.edition.is_some() || params.manual_metadata.is_some() {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        "edition and manualMetadata are not allowed \
                         when expectedState is saved_unimported",
                    ));
                }
            }
            DiscKeepExpectedState::Held => {
                if params.edition.is_some() && params.manual_metadata.is_some() {
                    return Err(RpcError::new(
                        ErrorCode::Invalid,
                        "edition and manualMetadata are mutually exclusive",
                    ));
                }
                if let Some(ref manual) = params.manual_metadata {
                    types::validate_manual_metadata(manual).map_err(|(f, m)| invalid(f, m))?;
                }
            }
        }

        let library_id = self
            .library(stores, |lib| lib.meta().map_err(in_library))?
            .library_id;
        let op_guard = self
            .discs
            .try_claim_rip(None, &params.rip_id, true)
            .map_err(|()| busy_error())?;

        let manifest = self
            .discs
            .store()
            .workspaces()
            .load(&params.rip_id)
            .map_err(|_| RpcError::new(ErrorCode::NotFound, "no such rip exists"))?;
        let matches_state = match params.expected_state {
            DiscKeepExpectedState::Held => manifest.state == WorkspaceState::Held,
            DiscKeepExpectedState::SavedUnimported => {
                manifest.state == WorkspaceState::SavedUnimported
            }
        };
        if !matches_state {
            return Err(RpcError::new(
                ErrorCode::Conflict,
                "the rip is not in the expected state",
            ));
        }

        if let Some(ref ed) = params.edition {
            let valid_ed = self
                .discs
                .load_workspace_report(&params.rip_id)
                .is_some_and(|r| types::edition_ids(&r.editions).iter().any(|id| id == ed));
            if !valid_ed {
                return Err(invalid(
                    "edition",
                    "the rip is not known to be of that edition",
                ));
            }
        }

        let place = self.place_for_rips(
            stores,
            session,
            Some(manifest.plan.destination_root.clone()),
        )?;
        let job_params = KeepJobParams {
            rip_id: params.rip_id.clone(),
            expected_state: params.expected_state,
            edition: params.edition.clone(),
            manual_metadata: params.manual_metadata.clone(),
            naming_template: manifest.plan.naming_template.clone(),
            dest_folder: place.folder,
            dest_source_root: place.source_root,
            dest_root: place.root,
            dest_source: place.source,
            library_id: library_id.to_string(),
        };
        let params_json = serde_json::to_string(&job_params)
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
        let target = self
            .new_id()
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        let (job, created) = stores
            .server()
            .start_job_of_its_own(
                cmd,
                DiscsKeep::NAME,
                NewJob {
                    kind: JOB_KEEP,
                    dedupe_key: params.rip_id.clone(),
                    target_kind: "disc",
                    target,
                    params_json,
                    session: session.public_id(),
                },
            )
            .map_err(map_store_err)?;
        if created {
            op_guard.commit_job(job.public_id);
            {
                let mut seen = lock(self.discs.state());
                for slot in &mut seen.slots {
                    if slot.rip_id.as_deref() == Some(params.rip_id.as_str()) {
                        slot.active_job_id = Some(job.public_id.into());
                        slot.state = DiscDriveState::Adding;
                        slot.problem = None;
                    }
                }
            }
            self.discs.emit_now(self);
            self.publish_stored_job(stores, &job);
            self.jobs().wake();
        }
        Ok(DiscJobStarted {
            receipt: Receipt::accepted(params.command_id, None),
            job_id: job.public_id.into(),
            rip_id: Some(params.rip_id.clone()),
        })
    }

    pub(super) fn discs_discard(
        &self,
        stores: &Stores,
        params: &DiscDiscardParams,
    ) -> Result<Receipt, RpcError> {
        let cmd = command::<DiscsDiscard>(params.command_id, params)?;
        let mut replaying = stores
            .server()
            .command_receipt(cmd)
            .map_err(map_store_err)?
            .is_some();

        validate_id(&params.rip_id).map_err(|_| invalid("ripId", "invalid ripId"))?;
        let _op_guard = self
            .discs
            .try_claim_rip(None, &params.rip_id, true)
            .map_err(|()| busy_error())?;

        // Re-check receipt under the exclusive workspace claim in case of a race.
        if !replaying {
            replaying = stores
                .server()
                .command_receipt(cmd)
                .map_err(map_store_err)?
                .is_some();
        }

        let workspaces = self.discs.store().workspaces();
        if replaying {
            // Complete any interrupted discard cleanly, propagating non-NotFound
            // I/O errors and never removing `work/<rip_id>/` when `results/<rip_id>.json`
            // already records a different terminal outcome.
            match workspaces.load_result(&params.rip_id) {
                Ok(result) if result.state != WorkspaceState::Discarded => {
                    return Ok(Receipt::done(params.command_id, None));
                }
                Ok(_) => {
                    workspaces
                        .remove_work_if_present(&params.rip_id)
                        .map_err(|e| {
                            RpcError::new(ErrorCode::Internal, format!("discard failed: {e}"))
                        })?;
                    self.clear_discarded_rip_slots(&params.rip_id);
                    return Ok(Receipt::done(params.command_id, None));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(RpcError::new(
                        ErrorCode::Internal,
                        format!("discard replay failed: {e}"),
                    ));
                }
            }
            match workspaces.load(&params.rip_id) {
                Ok(manifest)
                    if matches!(
                        manifest.state,
                        WorkspaceState::Held | WorkspaceState::Interrupted | WorkspaceState::Failed
                    ) =>
                {
                    let summary = self
                        .discs
                        .load_workspace_report(&params.rip_id)
                        .and_then(|r| serde_json::to_value(r).ok());
                    let now = crate::logs::utc(self.now_ms());
                    match workspaces.discard(&params.rip_id, summary, &now) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => {
                            return Err(RpcError::new(
                                ErrorCode::Internal,
                                format!("discard failed: {e}"),
                            ));
                        }
                    }
                    self.clear_discarded_rip_slots(&params.rip_id);
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    self.clear_discarded_rip_slots(&params.rip_id);
                }
                Err(e) => {
                    return Err(RpcError::new(
                        ErrorCode::Internal,
                        format!("discard replay failed: {e}"),
                    ));
                }
            }
            return Ok(Receipt::done(params.command_id, None));
        }

        let manifest = match workspaces.load(&params.rip_id) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(RpcError::new(ErrorCode::NotFound, "no such rip exists"));
            }
            Err(e) => {
                return Err(RpcError::new(
                    ErrorCode::Internal,
                    format!("could not read rip workspace: {e}"),
                ));
            }
        };
        if !matches!(
            manifest.state,
            WorkspaceState::Held | WorkspaceState::Interrupted | WorkspaceState::Failed
        ) {
            return Err(RpcError::new(
                ErrorCode::Conflict,
                "this rip cannot be discarded in its current state",
            ));
        }

        let summary = self
            .discs
            .load_workspace_report(&params.rip_id)
            .and_then(|r| serde_json::to_value(r).ok());
        let now = crate::logs::utc(self.now_ms());

        // Persist the command receipt BEFORE deleting `work/<rip_id>/` so a crash
        // right after deletion still replays `Receipt::done`; any failure during
        // deletion propagates cleanly and retries on replay.
        stores
            .server()
            .record_command_receipt(cmd, DiscsDiscard::NAME, "true".to_owned())
            .map_err(map_store_err)?;

        workspaces
            .discard(&params.rip_id, summary, &now)
            .map_err(|e| RpcError::new(ErrorCode::Internal, format!("discard failed: {e}")))?;

        self.clear_discarded_rip_slots(&params.rip_id);
        Ok(Receipt::done(params.command_id, None))
    }

    fn clear_discarded_rip_slots(&self, rip_id: &str) {
        let mut changed = false;
        {
            let mut seen = lock(self.discs.state());
            let mut to_empty = Vec::new();
            for (idx, slot) in seen.slots.iter_mut().enumerate() {
                if slot.rip_id.as_deref() == Some(rip_id) {
                    changed = true;
                    slot.rip_id = None;
                    slot.problem = None;
                    slot.phase = None;
                    slot.progress_percent = None;
                    slot.speed_x100 = None;
                    slot.remaining = None;
                    if slot.disc_name.is_some() {
                        slot.state = DiscDriveState::Ready;
                        if let Some(d) = &mut slot.disc {
                            let (htoa, tracks) = types::initial_tracks_from_toc(&d.toc);
                            d.htoa = htoa;
                            d.tracks = tracks;
                        }
                    } else {
                        to_empty.push(idx);
                    }
                }
            }
            for idx in to_empty {
                seen.empty_slot(idx);
            }
        }
        if changed {
            self.discs.emit_now(self);
        }
    }

    pub(super) fn discs_eject(
        &self,
        stores: &Stores,
        params: &DiscEjectParams,
    ) -> Result<Receipt, RpcError> {
        let cmd = command::<DiscsEject>(params.command_id, params)?;
        if stores
            .server()
            .command_receipt(cmd)
            .map_err(map_store_err)?
            .is_some()
        {
            return Ok(Receipt::done(params.command_id, None));
        }

        let _op_guard = self
            .discs
            .try_claim_drive(&params.drive)
            .map_err(|()| busy_error())?;

        if stores
            .server()
            .command_receipt(cmd)
            .map_err(map_store_err)?
            .is_some()
        {
            return Ok(Receipt::done(params.command_id, None));
        }

        let disc_name = {
            let mut seen = lock(self.discs.state());
            let slot = seen
                .slots
                .iter_mut()
                .find(|s| s.id == params.drive)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::NotFound, "no such CD drive is attached")
                })?;
            if slot.media_rev != params.media_rev {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "the disc in the drive has changed",
                ));
            }
            let disc = slot.disc_name.clone().ok_or_else(|| {
                RpcError::new(ErrorCode::Conflict, "there is no disc in that drive")
            })?;
            slot.ejecting = true;
            disc
        };

        let ejected = self.discs.host().eject(&disc_name);
        {
            let mut seen = lock(self.discs.state());
            if let Some(idx) = seen.slots.iter().position(|s| s.id == params.drive) {
                let holds_rip = if let Some(slot) = seen.slots.get_mut(idx) {
                    slot.ejecting = false;
                    if ejected.is_ok() {
                        slot.disc_name = None;
                    }
                    slot.holds_rip()
                } else {
                    false
                };
                if ejected.is_ok() {
                    if !holds_rip {
                        seen.empty_slot(idx);
                    } else {
                        let rev = seen.bump_media_rev();
                        if let Some(slot) = seen.slots.get_mut(idx) {
                            slot.media_rev = rev;
                        }
                    }
                }
            }
        }
        if let Err(fault) = ejected {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                format!("the disc could not be ejected: {fault}"),
            ));
        }
        let _ = self.discs.ensure_epoch_persisted();
        // Hardware eject is non-transactional: emit the updated drive state now
        // and propagate any receipt persistence error cleanly.
        self.discs.emit_now(self);
        stores
            .server()
            .record_command_receipt(cmd, DiscsEject::NAME, "true".to_owned())
            .map_err(map_store_err)?;
        Ok(Receipt::done(params.command_id, None))
    }

    pub(super) fn discs_calibrate(
        &self,
        stores: &Stores,
        session: &Session,
        params: &DiscCalibrateParams,
    ) -> Result<DiscJobStarted, RpcError> {
        let cmd = command::<DiscsCalibrate>(params.command_id, params)?;
        if let Some(existing) = stores.server().job_of_command(cmd).map_err(map_store_err)? {
            return Ok(DiscJobStarted {
                receipt: Receipt::accepted(params.command_id, None),
                job_id: existing.public_id.into(),
                rip_id: None,
            });
        }
        if params.checks.is_empty() {
            return Err(invalid("checks", "select at least one calibration check"));
        }

        let op_guard = self
            .discs
            .try_claim_drive(&params.drive)
            .map_err(|()| busy_error())?;

        let drive_key = {
            let seen = lock(self.discs.state());
            let slot = seen
                .slots
                .iter()
                .find(|s| s.id == params.drive)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::NotFound, "no such CD drive is attached")
                })?;
            if slot.media_rev != params.media_rev || slot.disc.is_none() {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "that disc is not in the drive any more",
                ));
            }
            if slot.holds_rip() {
                return Err(RpcError::new(
                    ErrorCode::Conflict,
                    "finish or discard the held rip before calibrating this drive",
                ));
            }
            slot.drive_key.as_str().to_owned()
        };

        let job_params = CalibrateJobParams {
            drive: params.drive.clone(),
            drive_key: drive_key.clone(),
            media_rev: params.media_rev,
            checks: params.checks.clone(),
        };
        let params_json = serde_json::to_string(&job_params)
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
        let target = self
            .new_id()
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        let (job, created) = stores
            .server()
            .start_job_of_its_own(
                cmd,
                DiscsCalibrate::NAME,
                NewJob {
                    kind: JOB_CALIBRATE,
                    dedupe_key: drive_key,
                    target_kind: "disc",
                    target,
                    params_json,
                    session: session.public_id(),
                },
            )
            .map_err(map_store_err)?;
        if created {
            op_guard.commit_job(job.public_id);
            self.discs.with(&params.drive, |slot| {
                slot.active_job_id = Some(job.public_id.into());
                slot.state = DiscDriveState::Calibrating;
                slot.problem = None;
            });
            self.discs.emit_now(self);
            self.publish_stored_job(stores, &job);
            self.jobs().wake();
        }
        Ok(DiscJobStarted {
            receipt: Receipt::accepted(params.command_id, None),
            job_id: job.public_id.into(),
            rip_id: None,
        })
    }

    pub(super) fn discs_set_profile(
        &self,
        stores: &Stores,
        params: &DiscSetProfileParams,
    ) -> Result<DiscProfileSet, RpcError> {
        let cmd = command::<DiscsSetProfile>(params.command_id, params)?;
        // Serialize all profile reads/writes and receipt checks so an earlier
        // command_id replay can never overwrite a newer profile edit or collide
        // with calibration persistence.
        let _profile_guard = self.discs.lock_profiles();
        let profiles = self.discs.store().profiles();
        // Materialize any durable outbox entry committed by a previous crashed
        // call before reading receipts or applying a new mutation.
        crate::discs::flush_pending_profiles(&profiles, stores.server()).map_err(|e| {
            RpcError::new(
                ErrorCode::Internal,
                format!("could not apply pending drive profile: {e}"),
            )
        })?;
        if let Some(stored) = stores
            .server()
            .command_receipt(cmd)
            .map_err(map_store_err)?
        {
            return serde_json::from_str(&stored).map_err(|e| {
                RpcError::new(
                    ErrorCode::Internal,
                    format!("stored discs.setProfile receipt invalid: {e}"),
                )
            });
        }

        let key = DriveKey::parse(&params.drive_key)
            .map_err(|_| invalid("driveKey", "invalid driveKey"))?;
        let any_patch = !params.read_offset.is_omit()
            || !params.c2_mode.is_omit()
            || !params.defeat_cache.is_omit()
            || !params.overread_lead_in.is_omit()
            || !params.overread_lead_out.is_omit()
            || !params.speed_limit.is_omit()
            || !params.gap_mode.is_omit()
            || !params.rip_mode.is_omit();

        let (result, to_save, do_delete) = if params.reset == Some(true) {
            if any_patch {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "reset cannot be combined with any override field",
                ));
            }
            (
                DiscProfileSet {
                    receipt: Receipt::done(params.command_id, None),
                    profile: None,
                },
                None,
                true,
            )
        } else {
            if !any_patch {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "provide at least one override to change, or reset: true",
                ));
            }
            if let Patch::Set(offset) = params.read_offset
                && offset.unsigned_abs() as usize > accuraterip::REACH
            {
                return Err(invalid(
                    "readOffset",
                    format!("readOffset must be within ±{}", accuraterip::REACH),
                ));
            }
            if let Patch::Set(speed) = params.speed_limit
                && (speed == 0 || speed > 100)
            {
                return Err(invalid(
                    "speedLimit",
                    "speedLimit must be between 1 and 100",
                ));
            }

            let now = crate::logs::utc(self.now_ms());
            let mut profile = match profiles.load(&key) {
                Ok(p) => p,
                Err(_) => {
                    let attached = {
                        let seen = lock(self.discs.state());
                        seen.slots
                            .iter()
                            .find(|s| s.drive_key == key)
                            .map(|s| (s.model.clone(), s.serial.clone(), s.stable_id.clone()))
                    };
                    let Some((model, serial, stable_id)) = attached else {
                        return Err(RpcError::new(
                            ErrorCode::NotFound,
                            "no such drive profile exists",
                        ));
                    };
                    DriveProfile {
                        schema_version: SCHEMA_VERSION,
                        drive_key: key.clone(),
                        vendor: model.vendor,
                        product: model.product,
                        revision: model.revision,
                        serial,
                        stable_id,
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
                    }
                }
            };

            apply_patch(&mut profile.overrides.read_offset, params.read_offset);
            apply_patch(
                &mut profile.overrides.c2_mode,
                map_patch(params.c2_mode, types::map_c2_to_store),
            );
            apply_patch(&mut profile.overrides.defeat_cache, params.defeat_cache);
            apply_patch(
                &mut profile.overrides.overread_lead_in,
                params.overread_lead_in,
            );
            apply_patch(
                &mut profile.overrides.overread_lead_out,
                params.overread_lead_out,
            );
            apply_patch(&mut profile.overrides.speed_limit, params.speed_limit);
            apply_patch(
                &mut profile.overrides.gap_handling,
                map_patch(params.gap_mode, |g| types::gap_mode_str(g).to_owned()),
            );
            apply_patch(
                &mut profile.overrides.rip_mode,
                map_patch(params.rip_mode, |r| types::rip_mode_str(r).to_owned()),
            );
            profile.updated_at = now;
            let wire = types::profile_to_wire(&profile);
            (
                DiscProfileSet {
                    receipt: Receipt::done(params.command_id, None),
                    profile: Some(wire),
                },
                Some(profile),
                false,
            )
        };

        let result_json = serde_json::to_string(&result)
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;

        // 1. Pre-stage / verify writability BEFORE committing SQLite so
        //    permission or ENOSPC failures never leave a receipt behind.
        let staged = if do_delete {
            profiles.check_writable_for_delete(&key).map_err(|e| {
                RpcError::new(
                    ErrorCode::Internal,
                    format!("could not delete drive profile: {e}"),
                )
            })?;
            None
        } else if let Some(ref profile) = to_save {
            Some(profiles.stage_save(profile).map_err(|e| {
                RpcError::new(
                    ErrorCode::Internal,
                    format!("could not save drive profile: {e}"),
                )
            })?)
        } else {
            None
        };

        // 2. Atomically record BOTH the receipt and durable pending op in
        //    `server.db` so a crash before rename/delete finishes on startup
        //    or next call, and an old retry never overwrites a newer profile.
        let key_str = key.as_str().to_owned();
        let pending_op = if do_delete {
            crate::discs::PendingProfileOp::Delete
        } else if let Some(profile) = to_save {
            crate::discs::PendingProfileOp::Save(Box::new(profile))
        } else {
            crate::discs::PendingProfileOp::Delete
        };
        let key_for_tx = key_str.clone();
        let replay = stores
            .server()
            .record_receipt_with_setting(
                cmd,
                DiscsSetProfile::NAME,
                result_json,
                crate::discs::PROFILE_PENDING_SETTING,
                move |current| {
                    let mut map: std::collections::BTreeMap<
                        String,
                        crate::discs::PendingProfileOp,
                    > = current
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_default();
                    map.insert(key_for_tx, pending_op);
                    serde_json::to_string(&map)
                        .map(Some)
                        .map_err(|_| ritornel_engine::Error::Invalid("pending profile encode"))
                },
            )
            .map_err(map_store_err)?;
        if let Some(stored) = replay {
            drop(staged);
            return serde_json::from_str(&stored).map_err(|e| {
                RpcError::new(
                    ErrorCode::Internal,
                    format!("stored discs.setProfile receipt invalid: {e}"),
                )
            });
        }

        // 3. Apply the staged mutation on disk and clear the outbox entry.
        if do_delete {
            match profiles.delete(&key) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(RpcError::new(
                        ErrorCode::Internal,
                        format!("could not delete drive profile: {e}"),
                    ));
                }
            }
        } else if let Some(staged_file) = staged {
            profiles.commit_staged(&key, staged_file).map_err(|e| {
                RpcError::new(
                    ErrorCode::Internal,
                    format!("could not save drive profile: {e}"),
                )
            })?;
        }

        let _ = stores.server().update_server_setting(
            crate::discs::PROFILE_PENDING_SETTING,
            move |current| {
                let mut map: std::collections::BTreeMap<String, crate::discs::PendingProfileOp> =
                    current
                        .as_deref()
                        .and_then(|s| serde_json::from_str(s).ok())
                        .unwrap_or_default();
                map.remove(&key_str);
                if map.is_empty() {
                    Ok(None)
                } else {
                    serde_json::to_string(&map)
                        .map(Some)
                        .map_err(|_| ritornel_engine::Error::Invalid("pending profile encode"))
                }
            },
        );
        drop(_profile_guard);
        self.discs.emit_now(self);
        Ok(result)
    }

    pub(super) fn discs_verify(
        &self,
        stores: &Stores,
        session: &Session,
        params: &DiscVerifyParams,
    ) -> Result<DiscJobStarted, RpcError> {
        let cmd = command::<DiscsVerify>(params.command_id, params)?;
        if let Some(existing) = stores.server().job_of_command(cmd).map_err(map_store_err)? {
            return Ok(DiscJobStarted {
                receipt: Receipt::accepted(params.command_id, None),
                job_id: existing.public_id.into(),
                rip_id: replay_job_rip_id(&existing).or_else(|| params.rip_id.clone()),
            });
        }

        let (directories, dedupe_key, op_guard) = match (&params.rip_id, params.release_id) {
            (Some(rip_id), None) => {
                validate_id(rip_id).map_err(|_| invalid("ripId", "invalid ripId"))?;
                let guard = self
                    .discs
                    .try_claim_rip(None, rip_id, false)
                    .map_err(|()| busy_error())?;
                let dir = if let Ok(manifest) = self.discs.store().workspaces().load(rip_id) {
                    manifest.publish.map(|p| p.destination_dir).ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::Conflict,
                            "that rip has not been saved to disk yet",
                        )
                    })?
                } else if let Ok(result) = self.discs.store().workspaces().load_result(rip_id) {
                    result.destination_dir.ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::Conflict,
                            "that rip has no saved folder to verify",
                        )
                    })?
                } else {
                    return Err(RpcError::new(ErrorCode::NotFound, "no such rip exists"));
                };
                (vec![dir], format!("rip:{rip_id}"), Some(guard))
            }
            (None, Some(release_id)) => {
                let roots: HashMap<String, String> = stores
                    .server()
                    .roots()
                    .map_err(map_store_err)?
                    .into_iter()
                    .collect();
                let provenance = self
                    .library(stores, |lib| {
                        lib.inspect_entity(
                            OpsEntityKind::Release,
                            release_id.into(),
                            self.server_id(),
                            Some(roots),
                        )
                        .map_err(in_library)
                    })?
                    .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "no such release exists"))?;
                let mut dirs: Vec<PathBuf> = provenance
                    .source_items
                    .iter()
                    .filter_map(|si| si.abs_path.as_deref())
                    .filter_map(|p| Path::new(p).parent())
                    .map(Path::to_path_buf)
                    .collect();
                dirs.sort();
                dirs.dedup();
                if dirs.is_empty() {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        "that release has no local files on this server",
                    ));
                }
                (dirs, format!("release:{release_id}"), None)
            }
            _ => {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "supply exactly one of ripId or releaseId",
                ));
            }
        };

        if !directories.iter().all(|dir| dir.is_dir()) {
            return Err(RpcError::new(
                ErrorCode::NotFound,
                "the saved album folder is not present on disk",
            ));
        }

        let job_params = VerifyJobParams {
            rip_id: params.rip_id.clone(),
            release_id: params.release_id,
            directories,
            offline: params.offline.unwrap_or(false),
        };
        let params_json = serde_json::to_string(&job_params)
            .map_err(|e| RpcError::new(ErrorCode::Internal, e.to_string()))?;
        let target = self
            .new_id()
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        let (job, created) = stores
            .server()
            .start_job_of_its_own(
                cmd,
                DiscsVerify::NAME,
                NewJob {
                    kind: JOB_VERIFY,
                    dedupe_key,
                    target_kind: "disc",
                    target,
                    params_json,
                    session: session.public_id(),
                },
            )
            .map_err(map_store_err)?;
        if created {
            if let Some(guard) = op_guard {
                guard.commit_job(job.public_id);
            }
            self.publish_stored_job(stores, &job);
            self.jobs().wake();
        }
        Ok(DiscJobStarted {
            receipt: Receipt::accepted(params.command_id, None),
            job_id: job.public_id.into(),
            rip_id: params.rip_id.clone(),
        })
    }

    /// Ensures the rip destination folder exists and is registered as a library
    /// folder root on this hub.
    fn place_for_rips(
        &self,
        stores: &Stores,
        session: &Session,
        override_dir: Option<PathBuf>,
    ) -> Result<Place, RpcError> {
        if self.library_in(stores).is_none() {
            return Err(no_library());
        }
        let unusable = |why: String| {
            RpcError::new(
                ErrorCode::Unavailable,
                format!("The folder for rips cannot be used: {why}"),
            )
        };
        let folder = override_dir
            .or_else(|| self.discs.default_folder())
            .ok_or_else(|| unusable("this account has no home folder.".to_owned()))?;
        let sets_up = session.has(&Permission::FoldersManage);
        if !sets_up && !folder.is_dir() {
            return Err(not_set_up());
        }
        std::fs::create_dir_all(&folder).map_err(|error| unusable(error.to_string()))?;
        let path = folder
            .to_str()
            .ok_or_else(|| unusable("its path is not valid UTF-8.".to_owned()))?
            .to_owned();
        let find = || -> Result<Option<Place>, RpcError> {
            let sources = self.sources_list(stores, true)?.sources;
            let held = holder(
                &folder,
                sources
                    .iter()
                    .filter_map(|s| Some((s.name.as_str(), Path::new(s.path.as_deref()?)))),
            );
            Ok(sources
                .iter()
                .find(|source| Some(source.name.as_str()) == held)
                .and_then(|source| {
                    let source_root = PathBuf::from(source.path.as_deref()?);
                    Some(Place {
                        folder: folder.clone(),
                        source_root,
                        root: source.name.clone(),
                        source: source.source_id.into(),
                    })
                }))
        };
        if let Some(place) = find()? {
            return Ok(place);
        }
        if !sets_up {
            return Err(not_set_up());
        }
        let command_id: Id =
            ritornel_engine::new_id(self.now_ms(), &*self.entropy).map_err(in_library)?;
        // Pick a unique source root name if "Ritornel Rips" is already taken by another path.
        let existing_names: HashSet<String> = self
            .sources_list(stores, false)?
            .sources
            .into_iter()
            .map(|s| s.name)
            .collect();
        let mut name = ROOT.to_owned();
        let mut n = 2_u32;
        while existing_names.contains(&name) {
            name = format!("{ROOT} ({n})");
            n += 1;
        }
        self.sources_add(
            stores,
            session,
            &SourcesAddParams {
                command_id: command_id.into(),
                name,
                path,
            },
        )?;
        self.wake_watch();
        find()?.ok_or_else(|| unusable("the library did not accept it.".to_owned()))
    }
}

fn apply_patch<T>(slot: &mut Option<T>, patch: Patch<T>) {
    match patch {
        Patch::Omit => {}
        Patch::Clear => *slot = None,
        Patch::Set(v) => *slot = Some(v),
    }
}

fn map_patch<A, B>(patch: Patch<A>, f: impl FnOnce(A) -> B) -> Patch<B> {
    match patch {
        Patch::Omit => Patch::Omit,
        Patch::Clear => Patch::Clear,
        Patch::Set(a) => Patch::Set(f(a)),
    }
}
