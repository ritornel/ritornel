//! What the next sync of a device would do: the plan, made from what was read
//! of it or from what it held when last seen, and the preview kept of it.

use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use ritornel_contract::transcode as wire;
use ritornel_contract::{
    Id, SyncDeviceActivity, SyncDeviceAmount, SyncDeviceAttentionCode, SyncDeviceAttentionLevel,
    SyncDeviceAttentionReason, SyncDeviceBasis, SyncDeviceChange, SyncDeviceFormat,
    SyncDeviceFormatOffer, SyncDeviceHiRes, SyncDeviceKind, SyncDeviceLogClock,
    SyncDeviceLossyTarget, SyncDeviceOnConnect, SyncDeviceOnLibraryChange, SyncDevicePlan,
    SyncDevicePurpose, SyncDeviceRoom, SyncDeviceSetup,
};
use ritornel_device::{
    Description, DeviceDriver, MetadataMode, ObjectKeyKind, ObjectPath, Storage,
};
use ritornel_engine::sync::{
    Breaker, Choice, Inputs, MarkerState, Master, Naming, Plan, PlanPreview, PlanRow, Seen, Speed,
    SyncInputs, SyncTarget, TargetCache, breakers, purpose_defaults,
};
use ritornel_engine::transcode::{Derivative, EncoderId, GainTags, Profile, Target};
use ritornel_engine::{Error, LibraryStore, ListError, ServerStore};
use serde::{Deserialize, Serialize};

use super::{Device, Logs, ReadNow, log_failed, read};
use crate::dispatch::{Core, Transcodes};

/// The folder Ritornel writes in, under a device's storage root.
pub(crate) const MUSIC_ROOT: &str = "Music";

/// How many times faster than it plays one worker encodes, before anything
/// says otherwise.
pub(super) const ENCODE_RATE: f64 = 40.0;

/// What is kept of a plan beside its rows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Summary {
    /// The plan, whose revision is the row's.
    pub(crate) plan: SyncDevicePlan,
    pub(crate) room: SyncDeviceRoom,
    /// What each rule comes to.
    pub(crate) wanted: Vec<(Id, SyncDeviceAmount)>,
    /// Plan-derived attention reasons surfaced in `device.attention`.
    #[serde(default)]
    pub(crate) attention: Vec<SyncDeviceAttentionReason>,
    /// How many of the files that are not Ritornel's are the system's own.
    pub(crate) sidecars: u64,
}

/// A plan, and what it was made from.
pub(crate) struct Planned {
    pub(crate) plan: Plan,
    pub(crate) inputs: SyncInputs,
    pub(crate) rows: Vec<PlanRow>,
    pub(crate) revision: u64,
    /// What a device's marker says of it. `None` for one that is away.
    pub(crate) state: Option<MarkerState>,
    /// Whether it has plays that could not be read.
    pub(crate) unread: bool,
    pub(crate) target: SyncTarget,
}

impl Planned {
    /// Whether a sync may start without anyone asking for it.
    pub(crate) fn may_start_itself(&self) -> bool {
        self.target.setup == SyncDeviceSetup::Ready
            && self.state.is_some_and(|state| !state.needs_adopting())
            && !self.unread
            && breakers(&self.plan, &self.inputs.settings.room).is_empty()
            && (self.plan.to_do(false).next().is_some() || !self.plan.close.is_empty())
    }
}

/// Why there is no plan.
#[derive(Debug)]
pub(crate) enum NoPlan {
    /// What is not known yet, as a word.
    NotYet(&'static str),
    /// A source or a format that cannot be.
    Wrong(String),
    /// The engine failed.
    Engine(Error),
}

impl std::fmt::Display for NoPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotYet(why) => f.write_str(why),
            Self::Wrong(why) => f.write_str(why),
            Self::Engine(error) => error.fmt(f),
        }
    }
}

impl From<Error> for NoPlan {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

impl From<ListError> for NoPlan {
    fn from(error: ListError) -> Self {
        match error {
            ListError::Invalid(why) | ListError::Unsupported(why) => Self::Wrong(why),
            ListError::Engine(error) => Self::Engine(error),
        }
    }
}

/// The codecs a folder is taken to play.
pub(crate) fn folder_plays(target: &SyncTarget) -> Vec<&'static str> {
    purpose_defaults(
        target
            .settings
            .folder_purpose
            .unwrap_or(SyncDevicePurpose::PlainCopy),
    )
    .plays
}

/// Static capability description for Zune targets when the server is compiled
/// without the optional `mtp` USB feature (for example, a headless hub), so
/// read-only views and settings validation still reflect Zune's real rules.
fn zune_fallback_description() -> Description {
    Description {
        family: "zune",
        icon: "player.zune",
        key_kind: ritornel_device::ObjectKeyKind::Persistent,
        metadata_mode: MetadataMode::OutOfBand,
        plays: vec!["mp3"],
        cover_px: vec![300, 500],
        play_source: ritornel_device::PlaySource::Counters {
            heart_rating: std::num::NonZeroU16::new(8),
        },
        max_path_bytes: None,
        write_bps: 8_000_000,
    }
}

/// What a registered or built-in family can do, and what its devices play.
/// `None` only when the target names a family unknown to this build.
pub(crate) fn known_description(core: &Core, target: &SyncTarget) -> Option<Description> {
    if target.kind == SyncDeviceKind::Folder {
        return Some(
            ritornel_engine::sync::FolderDriver::new(folder_plays(target), None).description(),
        );
    }
    core.synced()
        .families()
        .iter()
        .map(|family| family.description())
        .find(|description| description.family == target.family)
        .or_else(|| (target.family == "zune").then(zune_fallback_description))
}

/// What a target's family can do, and what its devices play, falling back to
/// Rockbox's display description only for read-only views of an unknown player
/// family.
pub(crate) fn description(core: &Core, target: &SyncTarget) -> Description {
    known_description(core, target)
        .unwrap_or_else(|| ritornel_device_rockbox::RockboxDriver::default().description())
}

/// The program a format is encoded with, if this hub has it.
fn encoder(transcodes: &Transcodes, target: Target) -> Option<&EncoderId> {
    let family = match target {
        Target::Mp3 { .. } => "lame",
        Target::Opus { .. } => "opusenc",
        Target::Flac {} => "flac",
    };
    transcodes.encoders.iter().find(|one| one.family == family)
}

/// The folders this server has, by name.
pub(crate) fn roots(server: &ServerStore) -> Result<HashMap<String, PathBuf>, Error> {
    Ok(server
        .roots()?
        .into_iter()
        .map(|(name, path)| (name, PathBuf::from(path)))
        .collect())
}

/// Lazily preloads `TranscodeCache::known_all` on the first encoded-track
/// lookup so pass-through plans make zero cache queries and encoding plans or
/// format offers read the cache in one snapshot instead of per track.
fn lazy_known<'a>(
    server: &'a ServerStore,
    transcodes: &'a Option<Arc<Transcodes>>,
) -> impl Fn(
    Profile,
    ritornel_engine::transcode::AudioAsset,
    GainTags,
) -> Result<Option<(u64, bool)>, Error>
+ 'a {
    let loaded = OnceCell::new();
    move |profile: Profile, asset, gain_tags: GainTags| {
        let Some(transcodes) = transcodes else {
            return Ok(None);
        };
        let Some(id) = encoder(transcodes, profile.target) else {
            return Ok(None);
        };
        let map = match loaded.get() {
            Some(map) => map,
            None => {
                let all = transcodes.pool.cache().known_all(server)?;
                loaded.get_or_init(|| all)
            }
        };
        let key = Derivative {
            asset,
            encoder: id,
            profile,
            gain_tags,
        }
        .key()?;
        Ok(map.get(&key).copied())
    }
}

/// What is read of the library for a plan of `target`, in `format` in place
/// of its own where one is given.
fn inputs(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    target: &SyncTarget,
    description: &Description,
    format: Option<SyncDeviceFormat>,
) -> Result<SyncInputs, NoPlan> {
    if description.metadata_mode != MetadataMode::OutOfBand && library.replay_gain_unread()? > 0 {
        return Err(NoPlan::NotYet("replay_gain_unread"));
    }
    let transcodes = core.transcodes();
    let known = lazy_known(server, &transcodes);
    Ok(library.sync_inputs_in(
        target.id,
        core.server_id(),
        &roots(server)?,
        description,
        format,
        known,
    )?)
}

/// The room a device that is away had when last seen.
fn storage_seen(target: &SyncTarget) -> Option<Storage> {
    Some(Storage {
        total_bytes: target.capacity_bytes?,
        free_bytes: target.free_bytes?,
        cluster_bytes: target
            .probe
            .as_ref()
            .map_or(1, |probe| probe.cluster_bytes.max(1)),
    })
}

/// What a plan of a target is made from, where it has been seen.
struct Basis {
    seen: Seen,
    storage: Storage,
    state: Option<MarkerState>,
    basis: SyncDeviceBasis,
}

fn basis(
    library: &LibraryStore,
    target: &SyncTarget,
    key_kind: ObjectKeyKind,
    baselines: &[ritornel_engine::sync::Baseline],
    read: Option<&ReadNow>,
) -> Result<Basis, NoPlan> {
    if let Some(read) = read {
        return Ok(Basis {
            seen: read.seen.clone(),
            storage: read.storage,
            state: Some(read.state),
            basis: SyncDeviceBasis::Live,
        });
    }
    let storage = storage_seen(target).ok_or(NoPlan::NotYet("never_read"))?;
    let others = library.sync_unmanaged_objects(target.id, key_kind)?;
    Ok(Basis {
        seen: Seen::as_recorded(baselines, others),
        storage,
        state: None,
        basis: SyncDeviceBasis::LastSeen,
    })
}

/// Makes the plan of `target` that stands on `basis`.
fn plan_of(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    target: &SyncTarget,
    description: &Description,
    inputs: &SyncInputs,
    basis: &Basis,
) -> Result<Plan, Error> {
    let choices = server.sync_choices(library, target.id, &inputs.baselines)?;
    Ok(plan_with(
        core,
        target,
        description,
        inputs,
        basis,
        &choices,
        &|appearance| inputs.master(appearance),
    ))
}

fn plan_with(
    core: &Core,
    target: &SyncTarget,
    description: &Description,
    inputs: &SyncInputs,
    basis: &Basis,
    choices: &[Choice],
    master: &dyn Fn(i64) -> Master,
) -> Plan {
    let prefix = target
        .identities
        .first()
        .and_then(|identity| identity.relative_path.as_deref())
        .filter(|relative| !relative.is_empty())
        .map_or(0, |relative| relative.len() + 1);
    let workers = core
        .transcodes()
        .map_or(1, |transcodes| transcodes.config.workers.get());
    let baselines = match basis.state {
        Some(state) => inputs.baselines_for(state),
        None => &inputs.baselines,
    };
    Plan::of(&Inputs {
        target: target.id,
        key_kind: description.key_kind,
        metadata_mode: description.metadata_mode,
        naming: Naming {
            music_root: inputs
                .settings
                .music_root
                .as_ref()
                .map_or("", ObjectPath::as_str),
            prefix_bytes: prefix,
            max_bytes: description.max_path_bytes.unwrap_or(250),
        },
        units: &inputs.units,
        tracks: &inputs.tracks,
        baselines,
        seen: &basis.seen,
        basis: basis.basis,
        storage: basis.storage,
        settings: inputs.settings.room,
        choices,
        speed: Speed {
            write_bps: inputs.settings.write_bps.unwrap_or(description.write_bps),
            encode_rate: workers as f64 * ENCODE_RATE,
        },
        master,
    })
}

/// A computed plan in memory, before persisting to or consuming from
/// `sync_plan`.
pub(crate) struct Computed {
    pub(crate) plan: Plan,
    pub(crate) inputs: SyncInputs,
    pub(crate) rows: Vec<PlanRow>,
    pub(crate) fingerprint: [u8; 32],
    pub(crate) basis: SyncDeviceBasis,
    pub(crate) summary: Summary,
    pub(crate) cache: TargetCache,
    /// What a device's marker says of it. `None` for one that is away.
    pub(crate) state: Option<MarkerState>,
    /// Whether it has plays that could not be read.
    pub(crate) unread: bool,
    pub(crate) target: SyncTarget,
}

/// What was read of a device, if it is still attached.
fn live_read(device: &Device) -> Result<Option<Arc<ReadNow>>, NoPlan> {
    let state = device.state();
    if state.here.is_some() {
        return state
            .read
            .clone()
            .map(Some)
            .ok_or(NoPlan::NotYet("not_read"));
    }
    Ok(None)
}

/// Computes the plan of a device from its current library state and latest
/// read without writing `sync_plan`. Used by both `make_plan` and the runner's
/// preflight check (`for_run`).
fn compute(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    device: &Device,
) -> Result<Computed, NoPlan> {
    let read = live_read(device)?;
    let target = library
        .sync_target(device.id)?
        .ok_or(NoPlan::NotYet("forgotten"))?;
    let description = known_description(core, &target).ok_or(NoPlan::NotYet("unknown_family"))?;
    let inputs = inputs(core, server, library, &target, &description, None)?;
    let basis = basis(
        library,
        &target,
        description.key_kind,
        &inputs.baselines,
        read.as_deref(),
    )?;
    let plan = plan_of(
        core,
        server,
        library,
        &target,
        &description,
        &inputs,
        &basis,
    )?;
    // What a device held before it was set up is not kept.
    if basis.basis == SyncDeviceBasis::Live && target.setup == SyncDeviceSetup::Ready {
        library.record_sync_unmanaged(target.id, &plan.unmanaged)?;
    }
    let appearances: Vec<i64> = plan
        .actions
        .iter()
        .filter_map(|action| action.appearance)
        .collect();
    let labels = library.sync_labels(&appearances)?;
    let rows = PlanRow::all(&plan, &labels);
    let needs_adopt = target.setup == SyncDeviceSetup::New
        || basis.state.is_some_and(MarkerState::needs_adopting);
    let unread = (target.settings.read_plays || needs_adopt)
        && read
            .as_ref()
            .is_some_and(|read| read.logs_read == Logs::TooLong);
    let unattended = target.settings.on_connect == Some(SyncDeviceOnConnect::Sync)
        || target.settings.on_library_change == Some(SyncDeviceOnLibraryChange::Sync);
    let mut attention = plan_attention(&plan, &inputs, basis.state, target.setup, unattended);
    if unread {
        attention.push(SyncDeviceAttentionReason {
            reason: SyncDeviceAttentionCode::LogTooLong,
            level: SyncDeviceAttentionLevel::NeedsYou,
            since_ms: None,
        });
    }
    let fingerprint = preview_fingerprint(&plan, &target, basis.state, unread);
    let summary = Summary {
        plan: SyncDevicePlan {
            plan_revision: 0,
            basis: basis.basis,
            figures: plan.figures,
            figures_skipping_retags: plan.figures_skipping_retags,
            wanted: plan.wanted_total,
            fits: plan.fits,
            cut: plan.cut,
            counts: plan.counts,
            encodes_needed: plan.encodes_needed,
            encodes_cached: plan.encodes_cached,
            by_rule: plan.by_rule.clone(),
        },
        room: plan.room,
        wanted: plan.wanted.clone(),
        attention,
        sidecars: plan.sidecars,
    };
    let cached_room = SyncDeviceRoom {
        basis: SyncDeviceBasis::LastSeen,
        after: None,
        over_bytes: None,
        ..plan.room
    };
    let cache = TargetCache {
        room_json: serde_json::to_string(&cached_room).map_err(Error::Json)?,
        wanted_json: serde_json::to_string(&plan.wanted).map_err(Error::Json)?,
    };
    Ok(Computed {
        plan,
        inputs,
        rows,
        fingerprint,
        basis: basis.basis,
        summary,
        cache,
        state: basis.state,
        unread,
        target,
    })
}

/// Computes the plan for an open run's preflight check without saving to
/// `sync_plan`.
pub(crate) fn for_run(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    device: &Device,
) -> Result<Computed, NoPlan> {
    let _planning = super::lock(&device.planning);
    compute(core, server, library, device)
}

/// Makes the plan of a device now and keeps its preview. Refuses while an open
/// run exists for the device so a live run's consumed preview is never
/// overwritten. The databases are the caller's, which holds them.
pub(crate) fn make_plan(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    device: &Device,
) -> Result<Planned, NoPlan> {
    let _planning = super::lock(&device.planning);
    if device.state().run.is_some() || library.has_open_sync_run(device.id)? {
        return Err(NoPlan::NotYet("syncing"));
    }
    device.state().unplanned = false;
    let choice_generation = server.sync_choice_generation(device.id);
    let computed = compute(core, server, library, device)?;
    let revision = server.save_sync_plan(
        computed.target.id,
        PlanPreview {
            fingerprint: computed.fingerprint,
            library_revision: computed.inputs.revision,
            basis: computed.basis,
            fits: computed.plan.fits,
            summary_json: serde_json::to_string(&computed.summary).map_err(Error::Json)?,
            cache: Some(computed.cache),
            rows: computed.rows.clone(),
            choice_generation: Some(choice_generation),
        },
    )?;
    Ok(Planned {
        plan: computed.plan,
        inputs: computed.inputs,
        rows: computed.rows,
        revision,
        state: computed.state,
        unread: computed.unread,
        target: computed.target,
    })
}

/// Combines the file-transfer plan fingerprint with setup/play-log approval
/// inputs so changing `readPlays`, `scrobblePlays`, `logClock`, or marker
/// adoption state advances `planRevision`.
fn preview_fingerprint(
    plan: &Plan,
    target: &SyncTarget,
    state: Option<MarkerState>,
    unread: bool,
) -> [u8; 32] {
    let mut data = Vec::with_capacity(64);
    data.extend_from_slice(plan.fingerprint().as_bytes());
    let setup_tag = match target.setup {
        SyncDeviceSetup::New => 0u8,
        SyncDeviceSetup::Ready => 1u8,
        SyncDeviceSetup::Ignored => 2u8,
    };
    // Both `Current` and `Finished(_)` identify verified current storage:
    // reading `Finished(_)` closes that prior run, so the next run's read sees
    // `Current` and must not spuriously invalidate the preview revision.
    let state_tag = match state {
        None => 0u8,
        Some(MarkerState::Current | MarkerState::Finished(_)) => 1u8,
        Some(MarkerState::New) => 3u8,
        Some(MarkerState::EpochEnded) => 4u8,
        Some(MarkerState::RecordBehind) => 5u8,
        Some(MarkerState::Foreign(_)) => 6u8,
    };
    data.extend_from_slice(&[setup_tag, state_tag, u8::from(unread)]);
    if target.setup == SyncDeviceSetup::New {
        let clock_tag = match target
            .settings
            .log_clock
            .or_else(|| target.probe.as_ref().and_then(|probe| probe.log_clock))
            .unwrap_or(SyncDeviceLogClock::Local)
        {
            SyncDeviceLogClock::Local => 0u8,
            SyncDeviceLogClock::Utc => 1u8,
        };
        data.extend_from_slice(&[
            u8::from(target.settings.read_plays),
            u8::from(target.settings.scrobble_plays),
            clock_tag,
        ]);
    }
    *ritornel_engine::Fingerprint::of("ritornel-sync-preview-v1", &data).as_bytes()
}

/// Plan-derived attention reasons surfaced on `SyncDevice.attention`.
fn plan_attention(
    plan: &Plan,
    inputs: &SyncInputs,
    state: Option<MarkerState>,
    setup: SyncDeviceSetup,
    unattended: bool,
) -> Vec<SyncDeviceAttentionReason> {
    let ask = |reason: SyncDeviceAttentionCode| SyncDeviceAttentionReason {
        reason,
        level: SyncDeviceAttentionLevel::NeedsYou,
        since_ms: None,
    };
    let mut reasons: Vec<_> = breakers(plan, &inputs.settings.room)
        .into_iter()
        .filter(|breaker| unattended || *breaker != Breaker::ManyChanges)
        .map(|breaker| ask(breaker.as_code()))
        .collect();
    if plan.has_path_taken() {
        reasons.push(ask(SyncDeviceAttentionCode::PathsBlocked));
    }
    if setup == SyncDeviceSetup::Ready {
        reasons.extend(match state {
            Some(MarkerState::RecordBehind) => Some(ask(SyncDeviceAttentionCode::RecordBehind)),
            Some(MarkerState::EpochEnded | MarkerState::New) => {
                Some(ask(SyncDeviceAttentionCode::StorageChanged))
            }
            Some(MarkerState::Foreign(_)) => Some(ask(SyncDeviceAttentionCode::AnotherDevices)),
            Some(MarkerState::Current | MarkerState::Finished(_)) | None => None,
        });
    }
    reasons
}

/// Makes the plan of a device again, and says so.
pub(crate) fn replan(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    device: &Device,
) -> Result<Planned, NoPlan> {
    let planned = make_plan(core, server, library, device);
    if matches!(planned, Err(NoPlan::NotYet("syncing"))) {
        return planned;
    }
    let trouble = match &planned {
        Err(NoPlan::NotYet("replay_gain_unread")) => {
            Some(SyncDeviceAttentionCode::ReplayGainUnread)
        }
        Err(NoPlan::Wrong(_)) => Some(SyncDeviceAttentionCode::BadRule),
        _ => None,
    };
    {
        let now = core.now_ms();
        let mut state = device.state();
        match trouble {
            Some(why) if state.trouble.is_none_or(|(was, _)| was != why) => {
                state.trouble = Some((why, now));
            }
            Some(_) => {}
            None => {
                if state.trouble.is_some_and(|(was, _)| {
                    matches!(
                        was,
                        SyncDeviceAttentionCode::ReplayGainUnread
                            | SyncDeviceAttentionCode::BadRule
                    )
                }) {
                    state.trouble = None;
                }
            }
        }
    }
    core.synced().changed(
        device,
        &[
            SyncDeviceChange::State,
            SyncDeviceChange::Plan,
            SyncDeviceChange::Actions,
            SyncDeviceChange::Music,
        ],
    );
    planned
}

/// The library changed: what a sync of each device would do is worked out
/// again, and a folder that is synced when it does is read first, so that
/// the plan is of what is there now.
pub(super) fn library_changed(core: &Arc<Core>) {
    for device in core.synced().all() {
        if core.synced().stopping() {
            return;
        }
        let busy = {
            let mut state = device.state();
            let busy = state.activity() != SyncDeviceActivity::Idle;
            state.stale |= busy;
            busy
        };
        if busy {
            continue;
        }
        let target = core.with_library(|_, library| library.sync_target(device.id));
        let Some(Ok(Some(target))) = target else {
            continue;
        };
        if target.setup == SyncDeviceSetup::Ignored {
            continue;
        }
        let here = device.state().here.is_some();
        if here
            && target.settings.on_library_change == Some(SyncDeviceOnLibraryChange::Sync)
            && target.setup == SyncDeviceSetup::Ready
        {
            read::start(core, &device, read::Trigger::Library);
            continue;
        }
        let _ = core.with_library(|server, library| {
            if let Err(failed) = replan(core, server, library, &device)
                && !matches!(failed, NoPlan::NotYet("not_read"))
            {
                log_failed(device.id, "a sync could not be planned again", &failed);
            }
        });
    }
}

/// Every format a device of these codecs can be given, as the contract has
/// it.
fn offered(plays: &[&str]) -> Vec<SyncDeviceFormat> {
    let mut formats = Vec::new();
    if plays.contains(&"flac") {
        formats.extend(
            [SyncDeviceHiRes::AsIs, SyncDeviceHiRes::Cd]
                .map(|hi_res| SyncDeviceFormat::Lossless { hi_res }),
        );
    }
    let mut targets = Vec::new();
    if plays.contains(&"opus") {
        targets.extend(
            [160, 128, 96].map(|bitrate_kbps| SyncDeviceLossyTarget::Opus {
                bitrate_kbps,
                complexity: 10,
                vbr: wire::Vbr::Variable,
            }),
        );
    }
    if plays.contains(&"mp3") {
        targets.extend(
            [wire::Mp3::Cbr(320), wire::Mp3::V0, wire::Mp3::V2]
                .map(|mode| SyncDeviceLossyTarget::Mp3 { mode }),
        );
    }
    formats.extend(
        targets
            .into_iter()
            .map(|target| SyncDeviceFormat::Encode { target }),
    );
    formats
}

/// Each format on offer for a device, and what its rules come to in it.
pub(crate) fn format_offers(
    core: &Core,
    server: &ServerStore,
    library: &LibraryStore,
    device: &Device,
) -> Result<Vec<SyncDeviceFormatOffer>, NoPlan> {
    let read = {
        let state = device.state();
        state.here.as_ref().and(state.read.clone())
    };
    let target = library
        .sync_target(device.id)?
        .ok_or(NoPlan::NotYet("forgotten"))?;
    let description = known_description(core, &target).ok_or(NoPlan::NotYet("unknown_family"))?;
    let transcodes = core.transcodes();
    let mut candidates = Vec::new();
    for format in offered(&description.plays) {
        let policy = ritornel_engine::sync::Policy::of(&format, &description.plays)
            .map_err(|bad| NoPlan::Wrong(bad.to_string()))?;
        let id = transcodes
            .as_ref()
            .and_then(|transcodes| encoder(transcodes, policy.profile().target));
        let needs_encoder = matches!(
            format,
            SyncDeviceFormat::Encode { .. }
                | SyncDeviceFormat::Lossless {
                    hi_res: SyncDeviceHiRes::Cd,
                }
        );
        // One the hub cannot make is not on offer. FLAC as it is needs its
        // encoder only for what is not FLAC, or is brought down.
        if id.is_none() && needs_encoder {
            continue;
        }
        candidates.push((format, id.cloned()));
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    if description.metadata_mode != MetadataMode::OutOfBand && library.replay_gain_unread()? > 0 {
        return Err(NoPlan::NotYet("replay_gain_unread"));
    }
    let snapshot =
        library.sync_snapshot(target.id, core.server_id(), &roots(server)?, &description)?;
    let basis = basis(
        library,
        &target,
        description.key_kind,
        snapshot.baselines(),
        read.as_deref(),
    )?;
    let choices = server.sync_choices(library, target.id, snapshot.baselines())?;
    let known = lazy_known(server, &transcodes);
    let master_cache: RefCell<HashMap<i64, Master>> = RefCell::new(HashMap::new());
    let mut offers = Vec::with_capacity(candidates.len());
    for (format, id) in candidates {
        let inputs = snapshot.inputs_for(&description.plays, format, &known)?;
        let master = |appearance: i64| -> Master {
            if let Some(&state) = master_cache.borrow().get(&appearance) {
                return state;
            }
            let state = inputs.master(appearance);
            master_cache.borrow_mut().insert(appearance, state);
            state
        };
        let plan = plan_with(
            core,
            &target,
            &description,
            &inputs,
            &basis,
            &choices,
            &master,
        );
        offers.push(SyncDeviceFormatOffer {
            format,
            encoder: id.map(|id| ritornel_contract::SyncDeviceEncoder {
                family: id.family.to_owned(),
                version: id.version,
            }),
            estimated_bytes: plan.wanted_total.bytes,
            fits: plan.fits,
            over_bytes: plan.room.over_bytes,
            estimated_ms: plan.figures.estimated_ms,
        });
    }
    Ok(offers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_formats_a_device_plays_are_on_offer_and_each_is_one_it_can_be_given() {
        for plays in [&["mp3"][..], &["flac", "mp3"], &["flac", "mp3", "opus"]] {
            let formats = offered(plays);
            assert!(!formats.is_empty());
            for format in formats {
                assert!(ritornel_engine::sync::Policy::of(&format, plays).is_ok());
            }
        }
        assert_eq!(offered(&["mp3"]).len(), 3);
    }

    #[cfg(feature = "mtp")]
    #[test]
    fn zune_fallback_description_matches_driver_description() {
        use ritornel_device::DeviceDriver;
        assert_eq!(
            zune_fallback_description(),
            ritornel_device_zune::ZuneDriver.description()
        );
    }
}
