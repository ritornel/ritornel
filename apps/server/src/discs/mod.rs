//! The CD drives of this machine: offline-safe discovery, drive profiles,
//! generational workspaces, durable jobs, and push events.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ritornel_contract::{
    BootId, DiscDetail, DiscDriveDetail, DiscDriveState, DiscDriveSummary, DiscDrives,
    DiscEffectiveOptions, DiscListParams, DiscLookupState, DiscManualMetadata, DiscPhase,
    DiscTrackDetail, DiscsEvent, Event, Id, JobId, MAX_DISC_DETAIL_BYTES, MAX_DISC_LIST_BYTES,
    MAX_EDITIONS_PAGE, MAX_RECOVERABLE_RIPS_PAGE, RecoverableRipSummary, ReleaseId,
    RippingSettings,
};
use ritornel_rip::album::{self, Album};
use ritornel_rip::drive::{Drive, Fault, Model};
use ritornel_rip::extract::{Known, Options};
use ritornel_rip::lookup::{Cover, Lookup, LookupPolicy};
use ritornel_rip::real;
use ritornel_rip::toc::DiscToc;

use crate::discs_store::DiscsStore;
use crate::discs_store::profiles::{DriveKey, DriveProfile};
use crate::discs_store::workspace::{WorkspaceManifest, WorkspaceState};
use crate::dispatch::Core;

pub(crate) mod types;
pub(crate) mod worker;

#[cfg(test)]
mod tests;

pub(crate) use worker::{cancelled_unclaimed, is_disc_job, start_job, stopping};

/// The least time between two looks at the drives.
const LOOK: Duration = Duration::from_secs(2);
/// How long a disc must be gone before an idle slot empties.
const GONE: Duration = Duration::from_secs(6);
/// How long a drive must be absent before an idle slot is removed.
const DRIVE_GONE: Duration = Duration::from_secs(45);
/// Minimum interval between progress `Event::Discs` notifications (<= 4/s).
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);

/// What is said of a drive that this account may not use.
pub(crate) const DENIED: &str = "Ritornel doesn't have permission to read this drive. On Linux, \
    add the server's user to the cdrom or optical group, then restart that computer.";

/// A physical CD drive discovered on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FoundDrive {
    pub(crate) model: Model,
    pub(crate) disc: Option<String>,
    pub(crate) serial: Option<String>,
    pub(crate) stable_id: Option<String>,
}

/// What reaches the drives: the system, or a test's own.
pub(crate) trait Host: std::fmt::Debug + Send + Sync {
    /// Every drive, asking nothing of those whose disc is among `busy`.
    fn drives(&self, busy: &[String]) -> Vec<FoundDrive>;
    fn toc(&self, disc: &str) -> Result<DiscToc, Fault>;
    fn open(
        &self,
        disc_name: Option<&str>,
        model: &Model,
        stable_id: Option<&str>,
        serial: Option<&str>,
        toc: &DiscToc,
        waiting: &mut dyn FnMut(&Fault) -> bool,
    ) -> Result<Box<dyn Drive>, Fault>;
    fn eject(&self, disc: &str) -> Result<(), Fault>;

    /// Default extraction options for drives whose cache/offset aren't known.
    fn options(&self) -> Options {
        Options::default()
    }
}

#[derive(Debug)]
struct System;

impl Host for System {
    fn drives(&self, busy: &[String]) -> Vec<FoundDrive> {
        real::drives(busy)
            .into_iter()
            .map(|found| FoundDrive {
                model: found.model,
                disc: found.disc,
                serial: found.serial,
                stable_id: found.stable_id,
            })
            .collect()
    }

    fn toc(&self, disc: &str) -> Result<DiscToc, Fault> {
        real::toc(disc)
    }

    fn open(
        &self,
        disc_name: Option<&str>,
        model: &Model,
        stable_id: Option<&str>,
        serial: Option<&str>,
        toc: &DiscToc,
        waiting: &mut dyn FnMut(&Fault) -> bool,
    ) -> Result<Box<dyn Drive>, Fault> {
        const SPIN_UP: Duration = Duration::from_secs(60);
        const TURNED_AWAY: u32 = 5;
        let began = Instant::now();
        let mut denied = 0_u32;
        loop {
            let fault = match real::open_matching(disc_name, model, stable_id, serial, toc) {
                Ok(opened) => return Ok(opened),
                Err(fault) => fault,
            };
            denied = if fault == Fault::Denied {
                denied + 1
            } else {
                0
            };
            let may_pass = match fault {
                Fault::Unreadable | Fault::Gone => began.elapsed() < SPIN_UP,
                Fault::Denied => denied < TURNED_AWAY,
                _ => false,
            };
            if !(may_pass && waiting(&fault)) {
                return Err(fault);
            }
            // sleep: wait for the drive to become ready before retrying
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    fn eject(&self, disc: &str) -> Result<(), Fault> {
        real::eject(disc)
    }
}

/// How this run reaches CD drives, and where it puts what it rips.
#[derive(Debug, Clone, Default)]
pub struct DiscsRun {
    /// The folder rips are kept in. With none it is `Ritornel Rips` in the
    /// person's own music folder.
    pub folder: Option<PathBuf>,
    /// A disc read from a file, in a drive that is not there.
    #[cfg(any(test, feature = "test-hooks"))]
    pub image: Option<Image>,
    /// Custom test host injected in unit tests.
    #[cfg(test)]
    pub(crate) host: Option<Arc<dyn Host>>,
}

/// A disc of raw audio, for the tests.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Debug, Clone)]
pub struct Image {
    pub audio: PathBuf,
    /// Each track's start, then the lead-out.
    pub toc: Vec<u32>,
    /// What is wrong with it, the first time it is read. Each time after,
    /// it has been cleaned. `denied` is a drive the account may not use, and
    /// `in-use` one that another copy of Ritornel is reading.
    pub damage: Vec<String>,
}

/// Where rips go, and the source of the library that is.
#[derive(Debug, Clone)]
pub(crate) struct Place {
    pub(crate) folder: PathBuf,
    pub(crate) source_root: PathBuf,
    pub(crate) root: String,
    pub(crate) source: Id,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActiveOp {
    Job(Id),
    Immediate,
}

/// Exclusive reservation guard for a drive and/or `rip_id`. Releases its
/// immediate claim on drop unless promoted to a durable job via [`Self::commit_job`].
pub(crate) struct OpGuard<'a> {
    discs: &'a Discs,
    drive: Option<String>,
    rip_id: Option<String>,
    armed: bool,
}

impl OpGuard<'_> {
    pub(crate) fn commit_job(mut self, job_id: Id) {
        let mut seen = lock(&self.discs.state);
        if let Some(ref d) = self.drive {
            seen.active_drives.insert(d.clone(), ActiveOp::Job(job_id));
        }
        if let Some(ref r) = self.rip_id {
            seen.active_rips.insert(r.clone(), ActiveOp::Job(job_id));
        }
        self.armed = false;
    }
}

impl Drop for OpGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut seen = lock(&self.discs.state);
        if let Some(ref d) = self.drive
            && seen.active_drives.get(d) == Some(&ActiveOp::Immediate)
        {
            seen.active_drives.remove(d);
        }
        if let Some(ref r) = self.rip_id
            && seen.active_rips.get(r) == Some(&ActiveOp::Immediate)
        {
            seen.active_rips.remove(r);
        }
    }
}

#[cfg(test)]
type HookFn = Box<dyn FnOnce(Id) + Send>;

#[cfg(test)]
#[derive(Default)]
struct TestHook(Mutex<Option<HookFn>>);

#[cfg(test)]
impl std::fmt::Debug for TestHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestHook(..)")
    }
}

#[derive(Debug)]
pub(crate) struct Discs {
    host: Arc<dyn Host>,
    default_folder: Option<PathBuf>,
    store: DiscsStore,
    epoch_persisted: AtomicBool,
    boot_id: BootId,
    /// Made when first needed, backed by `store.cache_dir()`.
    lookup: OnceLock<Option<Lookup>>,
    state: Mutex<Seen>,
    /// Serializes `DriveProfile` read-modify-write updates (`setProfile` vs `calibrate`).
    profiles_lock: Mutex<()>,
    /// Live cancel flags keyed by job public ID.
    cancels: Mutex<HashMap<Id, Arc<AtomicBool>>>,
    /// Spawned disc worker threads joined on shutdown.
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// Test-only hook invoked right after `begin_publish` and before `publish_staged_dir`.
    #[cfg(test)]
    before_publish_hook: TestHook,
    /// Test-only hook invoked right before `trigger_and_confirm_import`.
    #[cfg(test)]
    before_import_hook: TestHook,
}

#[derive(Debug)]
pub(crate) struct Seen {
    pub(crate) slots: Vec<Slot>,
    pub(crate) active_drives: HashMap<String, ActiveOp>,
    pub(crate) active_rips: HashMap<String, ActiveOp>,
    pub(crate) looked: Option<Instant>,
    pub(crate) looking: bool,
    pub(crate) revision: u64,
    pub(crate) next_media_rev: u64,
    pub(crate) last_progress_emit: Option<Instant>,
    pub(crate) closed: bool,
}

impl Default for Seen {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            active_drives: HashMap::new(),
            active_rips: HashMap::new(),
            looked: None,
            looking: false,
            revision: 1,
            next_media_rev: 0,
            last_progress_emit: None,
            closed: false,
        }
    }
}

/// `server_setting` key holding crash-safe outbox operations for
/// `discs.setProfile`, committed atomically with `command_receipt`.
pub(crate) const PROFILE_PENDING_SETTING: &str = "discs.profile_pending";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) enum PendingProfileOp {
    Save(Box<DriveProfile>),
    Delete,
}

/// Flushes any durable pending `discs.setProfile` mutations stored in
/// `server.db` into `<data-dir>/discs/profiles/` and clears the outbox.
pub(crate) fn flush_pending_profiles(
    profiles: &crate::discs_store::profiles::ProfileStore,
    server: &ritornel_engine::ServerStore,
) -> Result<(), crate::Error> {
    let Some(raw) = server.read_server_setting(PROFILE_PENDING_SETTING)? else {
        return Ok(());
    };
    let pending: BTreeMap<String, PendingProfileOp> = match serde_json::from_str(&raw) {
        Ok(map) => map,
        Err(err) => {
            tracing::warn!(%err, "ignoring malformed pending drive profile outbox");
            let _ = server.update_server_setting(PROFILE_PENDING_SETTING, |_| Ok(None));
            return Ok(());
        }
    };
    for (key_str, op) in pending {
        let Ok(key) = DriveKey::parse(&key_str) else {
            continue;
        };
        match op {
            PendingProfileOp::Save(profile) => {
                profiles.save(&profile).map_err(|source| crate::Error::Io {
                    doing: "save drive profile",
                    path: PathBuf::from(&key_str),
                    source,
                })?;
            }
            PendingProfileOp::Delete => match profiles.delete(&key) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(crate::Error::Io {
                        doing: "delete drive profile",
                        path: PathBuf::from(&key_str),
                        source,
                    });
                }
            },
        }
    }
    server.update_server_setting(PROFILE_PENDING_SETTING, |_| Ok(None))?;
    Ok(())
}

/// One physical drive tracked for this server boot.
#[derive(Debug)]
pub(crate) struct Slot {
    pub(crate) id: String,
    pub(crate) drive_key: DriveKey,
    pub(crate) model: Model,
    pub(crate) serial: Option<String>,
    pub(crate) stable_id: Option<String>,
    /// The OS name for the disc in it, if loaded.
    pub(crate) disc_name: Option<String>,
    pub(crate) seen: Instant,
    pub(crate) empty_since: Option<Instant>,
    pub(crate) media_rev: u64,
    pub(crate) state: DiscDriveState,
    pub(crate) away: bool,
    pub(crate) problem: Option<String>,
    pub(crate) disc: Option<Loaded>,
    pub(crate) rip_id: Option<String>,
    pub(crate) active_job_id: Option<JobId>,
    pub(crate) phase: Option<DiscPhase>,
    pub(crate) progress_percent: Option<u8>,
    pub(crate) speed_x100: Option<u32>,
    pub(crate) remaining: Option<Duration>,
    pub(crate) ejecting: bool,
}

/// What is known of a disc loaded in a drive.
#[derive(Debug, Clone)]
pub(crate) struct Loaded {
    pub(crate) toc: DiscToc,
    pub(crate) id: String,
    pub(crate) accurate_rip_id: String,
    pub(crate) cddb_id: String,
    pub(crate) ctdb_tocid: Option<String>,
    pub(crate) barcode: Option<String>,
    pub(crate) albums: Vec<Album>,
    pub(crate) edition: Option<String>,
    pub(crate) chosen: bool,
    pub(crate) manual_metadata: Option<DiscManualMetadata>,
    pub(crate) known: Known,
    pub(crate) accuraterip_status: DiscLookupState,
    pub(crate) ctdb_status: DiscLookupState,
    pub(crate) metadata_status: DiscLookupState,
    /// Cached covers by `edition_id`: `(raw_cover, scaled_jpeg)`.
    pub(crate) covers: HashMap<String, (Cover, Vec<u8>)>,
    pub(crate) in_library: bool,
    pub(crate) release_id: Option<ReleaseId>,
    pub(crate) submit_url: Option<String>,
    pub(crate) htoa: Option<DiscTrackDetail>,
    pub(crate) tracks: Vec<DiscTrackDetail>,
    pub(crate) destination_dir: Option<PathBuf>,
    pub(crate) log_available: bool,
    pub(crate) log_blake3: Option<String>,
    pub(crate) last_verify_ok: Option<bool>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn named(number: usize) -> String {
    format!("drive-{number}")
}

impl Seen {
    /// Returns a strictly increasing `media_rev` across all slots for this boot.
    pub(crate) fn bump_media_rev(&mut self) -> u64 {
        self.next_media_rev = self.next_media_rev.saturating_add(1);
        self.next_media_rev
    }

    pub(crate) fn load_slot(&mut self, idx: usize, toc: DiscToc, identifying: bool) -> u64 {
        let rev = self.bump_media_rev();
        if let Some(slot) = self.slots.get_mut(idx) {
            slot.load(toc, identifying, rev);
        }
        rev
    }

    pub(crate) fn empty_slot(&mut self, idx: usize) {
        let needs_bump = self
            .slots
            .get(idx)
            .is_some_and(|s| s.disc.is_some() || s.state != DiscDriveState::Empty);
        let rev = needs_bump.then(|| self.bump_media_rev());
        if let Some(slot) = self.slots.get_mut(idx) {
            slot.empty(rev);
        }
    }

    /// Matches discovered physical drives to existing slots by:
    /// 1. `stable_id`
    /// 2. `serial` + model
    /// 3. `DriveKey`
    /// 4. `model` + `disc_name`
    /// 5. `model` without an active/held rip
    /// 6. `model` fallback
    pub(crate) fn places(&mut self, found: &[FoundDrive]) -> Vec<String> {
        let keys: Vec<DriveKey> = found
            .iter()
            .map(|d| {
                DriveKey::new(
                    d.stable_id.as_deref(),
                    &d.model.vendor,
                    &d.model.product,
                    d.serial.as_deref(),
                )
            })
            .collect();
        let mut places: Vec<Option<String>> = vec![None; found.len()];
        let mut claimed: HashSet<String> = HashSet::new();

        for pass in 0..6 {
            for (at, drive) in found.iter().enumerate() {
                if places.get(at).is_none_or(Option::is_some) {
                    continue;
                }
                let Some(drive_key) = keys.get(at) else {
                    continue;
                };
                let slot = self.slots.iter().find(|slot| {
                    if claimed.contains(&slot.id) {
                        return false;
                    }
                    if drive.stable_id.is_some()
                        && slot.stable_id.is_some()
                        && drive.stable_id != slot.stable_id
                    {
                        return false;
                    }
                    if drive.serial.is_some()
                        && slot.serial.is_some()
                        && drive.serial != slot.serial
                    {
                        return false;
                    }
                    match pass {
                        0 => {
                            drive.stable_id.is_some()
                                && slot.stable_id.is_some()
                                && slot.stable_id == drive.stable_id
                        }
                        1 => {
                            drive.serial.is_some()
                                && slot.serial.is_some()
                                && slot.serial == drive.serial
                                && slot.model == drive.model
                        }
                        2 => slot.drive_key == *drive_key && slot.disc_name == drive.disc,
                        3 => {
                            slot.model == drive.model
                                && slot.disc_name.is_some()
                                && slot.disc_name == drive.disc
                        }
                        4 => slot.drive_key == *drive_key && !slot.holds_rip() && !slot.busy(),
                        _ => slot.model == drive.model,
                    }
                });
                if let Some(slot) = slot {
                    claimed.insert(slot.id.clone());
                    if let Some(target) = places.get_mut(at) {
                        *target = Some(slot.id.clone());
                    }
                }
            }
        }

        found
            .iter()
            .zip(keys)
            .zip(places)
            .map(|((drive, key), place)| {
                place.unwrap_or_else(|| {
                    let mut number = 0;
                    while self.slots.iter().any(|slot| slot.id == named(number)) {
                        number += 1;
                    }
                    let id = named(number);
                    self.slots.push(Slot::new(
                        id.clone(),
                        key,
                        drive.model.clone(),
                        drive.serial.clone(),
                        drive.stable_id.clone(),
                        self.next_media_rev,
                    ));
                    id
                })
            })
            .collect()
    }
}

impl Slot {
    fn new(
        id: String,
        drive_key: DriveKey,
        model: Model,
        serial: Option<String>,
        stable_id: Option<String>,
        media_rev_base: u64,
    ) -> Self {
        Self {
            id,
            drive_key,
            model,
            serial,
            stable_id,
            disc_name: None,
            seen: Instant::now(),
            empty_since: None,
            media_rev: media_rev_base,
            state: DiscDriveState::Empty,
            away: false,
            problem: None,
            disc: None,
            rip_id: None,
            active_job_id: None,
            phase: None,
            progress_percent: None,
            speed_x100: None,
            remaining: None,
            ejecting: false,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.ejecting
            || self.active_job_id.is_some()
            || matches!(
                self.state,
                DiscDriveState::Ripping | DiscDriveState::Adding | DiscDriveState::Calibrating
            )
    }

    pub(crate) fn holds_rip(&self) -> bool {
        self.rip_id.is_some()
            && matches!(
                self.state,
                DiscDriveState::Held
                    | DiscDriveState::SavedUnimported
                    | DiscDriveState::Interrupted
            )
    }

    pub(crate) fn load(&mut self, toc: DiscToc, identifying: bool, media_rev: u64) {
        let (htoa, tracks) = types::initial_tracks_from_toc(&toc);
        let has_audio = !toc.audio().is_empty();
        self.media_rev = media_rev;
        self.rip_id = None;
        self.problem = None;
        self.phase = None;
        self.progress_percent = None;
        self.speed_x100 = None;
        self.remaining = None;
        self.state = if !has_audio {
            self.problem = Some("The disc holds no audio.".to_owned());
            DiscDriveState::Failed
        } else if identifying {
            DiscDriveState::Identifying
        } else {
            DiscDriveState::Ready
        };
        let lookup_state = if identifying {
            DiscLookupState::NotChecked
        } else {
            DiscLookupState::Offline
        };
        let disc_id = toc.musicbrainz().unwrap_or_default();
        self.disc = Some(Loaded {
            accurate_rip_id: types::format_accurate_rip_id(&toc),
            cddb_id: types::format_cddb_id(&toc),
            ctdb_tocid: toc.ctdb_id(),
            submit_url: album::musicbrainz_submit_url(&toc),
            toc,
            id: disc_id,
            barcode: None,
            albums: Vec::new(),
            edition: None,
            chosen: false,
            manual_metadata: None,
            known: Known::default(),
            accuraterip_status: lookup_state.clone(),
            ctdb_status: lookup_state.clone(),
            metadata_status: lookup_state,
            covers: HashMap::new(),
            in_library: false,
            release_id: None,
            htoa,
            tracks,
            destination_dir: None,
            log_available: false,
            log_blake3: None,
            last_verify_ok: None,
        });
    }

    pub(crate) fn empty(&mut self, next_rev: Option<u64>) {
        if let Some(rev) = next_rev {
            self.media_rev = rev;
        }
        self.state = DiscDriveState::Empty;
        self.disc = None;
        self.rip_id = None;
        self.problem = None;
        self.phase = None;
        self.progress_percent = None;
        self.speed_x100 = None;
        self.remaining = None;
        self.away = false;
    }

    pub(crate) fn summary(&self, calibrated: bool, show_paths: bool) -> DiscDriveSummary {
        let (title, artist, edition, disc_id, in_library, release_id, has_cover, uncertain) =
            match &self.disc {
                Some(disc) if !disc.tracks.is_empty() => {
                    let (t, a) = disc.display_title_artist();
                    let uncertain = types::count_uncertain(disc.htoa.as_ref(), &disc.tracks);
                    (
                        t.map(|s| types::truncate_utf8(&s, 256)),
                        a.map(|s| types::truncate_utf8(&s, 256)),
                        disc.edition.clone(),
                        (!disc.id.is_empty()).then(|| disc.id.clone()),
                        disc.in_library,
                        disc.release_id,
                        disc.has_any_cover(),
                        uncertain,
                    )
                }
                _ => (None, None, None, None, false, None, false, 0),
            };
        let known_paths: Vec<&Path> = self
            .disc
            .as_ref()
            .and_then(|d| d.destination_dir.as_deref())
            .into_iter()
            .collect();
        let problem = self
            .problem
            .as_deref()
            .map(|p| types::sanitize_problem(p, show_paths, &known_paths));
        DiscDriveSummary {
            drive: self.id.clone(),
            drive_key: self.drive_key.as_str().to_owned(),
            name: types::drive_display_name(&self.model),
            vendor: self.model.vendor.clone(),
            product: self.model.product.clone(),
            revision: self.model.revision.clone(),
            state: self.state.clone(),
            away: self.away,
            loaded: self.disc_name.is_some(),
            calibrated,
            problem,
            media_rev: self.media_rev,
            disc_id,
            title,
            artist,
            edition,
            in_library,
            release_id,
            rip_id: self.rip_id.clone(),
            active_job_id: self.active_job_id,
            phase: self.phase.clone(),
            progress_percent: self.progress_percent,
            speed_x100: self.speed_x100,
            remaining_duration_ms: self
                .remaining
                .and_then(|d| u64::try_from(d.as_millis()).ok()),
            uncertain_tracks: uncertain,
            has_cover,
        }
    }
}

impl Loaded {
    pub(crate) fn selected_album(&self) -> Option<&Album> {
        let wanted = self.edition.as_deref()?;
        let ids = types::edition_ids(&self.albums);
        self.albums
            .iter()
            .zip(ids)
            .find(|(_, id)| id == wanted)
            .map(|(album, _)| album)
    }

    pub(crate) fn find_album_by_edition(&self, edition_id: &str) -> Option<&Album> {
        let ids = types::edition_ids(&self.albums);
        self.albums
            .iter()
            .zip(ids)
            .find(|(_, id)| id == edition_id)
            .map(|(album, _)| album)
    }

    pub(crate) fn display_title_artist(&self) -> (Option<String>, Option<String>) {
        if let Some(ref manual) = self.manual_metadata {
            return (Some(manual.title.clone()), Some(manual.artist.clone()));
        }
        if let Some(album) = self.selected_album() {
            return (Some(album.title.clone()), Some(album.artist.text.clone()));
        }
        (None, None)
    }

    pub(crate) fn has_any_cover(&self) -> bool {
        if self.manual_metadata.is_some() {
            return false;
        }
        if let Some(ref ed) = self.edition {
            return self.covers.contains_key(ed);
        }
        !self.covers.is_empty()
    }

    pub(crate) fn to_stored_report(
        &self,
        effective_options: Option<DiscEffectiveOptions>,
    ) -> types::StoredRipReport {
        let (title, artist) = self.display_title_artist();
        let has_cover = self.has_any_cover();
        types::StoredRipReport {
            disc_id: self.id.clone(),
            accurate_rip_id: self.accurate_rip_id.clone(),
            cddb_id: self.cddb_id.clone(),
            ctdb_tocid: self.ctdb_tocid.clone(),
            barcode: self.barcode.clone(),
            title,
            artist,
            selected_edition: self.edition.clone(),
            manual_metadata: self.manual_metadata.clone(),
            editions: self.albums.clone(),
            accuraterip_status: self.accuraterip_status.clone(),
            ctdb_status: self.ctdb_status.clone(),
            metadata_status: self.metadata_status.clone(),
            known_rips: types::known_rips_count(&self.known),
            submit_url: self.submit_url.clone(),
            htoa: self.htoa.clone(),
            tracks: self.tracks.clone(),
            effective_options,
            has_cover,
            generation: None,
            cover_edition: has_cover.then(|| self.edition.clone()).flatten(),
            cover_cleared: false,
            published_cover_file: None,
            published_cover_mime: None,
            log_available: self.log_available,
            log_blake3: self.log_blake3.clone(),
            last_verify_ok: self.last_verify_ok,
        }
    }

    pub(crate) fn to_detail(
        &self,
        media_rev: Option<u64>,
        show_paths: bool,
        editions_limit: usize,
        editions_offset: usize,
    ) -> DiscDetail {
        let (editions, editions_total, next_editions_cursor) =
            types::paginate_editions(&self.albums, editions_limit, editions_offset);
        DiscDetail {
            media_rev,
            disc_id: self.id.clone(),
            accurate_rip_id: self.accurate_rip_id.clone(),
            cddb_id: self.cddb_id.clone(),
            ctdb_tocid: self.ctdb_tocid.clone(),
            barcode: self.barcode.clone(),
            in_library: self.in_library,
            release_id: self.release_id,
            known_rips: types::known_rips_count(&self.known),
            accuraterip_status: self.accuraterip_status.clone(),
            ctdb_status: self.ctdb_status.clone(),
            metadata_status: self.metadata_status.clone(),
            has_cover: self.has_any_cover(),
            editions,
            editions_total,
            next_editions_cursor,
            selected_edition: self.edition.clone(),
            manual_metadata: self.manual_metadata.clone(),
            submit_url: self.submit_url.clone(),
            htoa: self.htoa.clone(),
            tracks: self.tracks.clone(),
            destination_dir: if show_paths {
                self.destination_dir
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            },
            log_available: self.log_available,
            log_blake3: self.log_blake3.clone(),
            last_verify_ok: self.last_verify_ok,
        }
    }
}

/// Runs startup reconciliation on `discs/profiles` and `discs/work` before
/// generic job requeueing. Does nothing when `<data-dir>/discs/` does not yet
/// exist so servers that never use CD ripping leave the data directory clean.
pub(crate) fn reconcile_on_startup(
    data_dir: &Path,
    library_id: Option<Id>,
    now: &str,
) -> std::io::Result<()> {
    if !data_dir.join("discs").exists() {
        return Ok(());
    }
    let store = DiscsStore::new(data_dir)?;
    store.profiles().reconcile_on_startup()?;
    if let Some(lib_id) = library_id {
        let report = store
            .workspaces()
            .reconcile_on_startup(&lib_id.to_string(), now)?;
        if !report.interrupted.is_empty()
            || !report.promoted_to_saved_unimported.is_empty()
            || !report.reverted_to_held.is_empty()
            || !report.quarantined.is_empty()
        {
            tracing::info!(
                interrupted = report.interrupted.len(),
                promoted = report.promoted_to_saved_unimported.len(),
                reverted = report.reverted_to_held.len(),
                quarantined = report.quarantined.len(),
                "reconciled disc ripping workspaces on startup"
            );
        }
    }
    Ok(())
}

impl Discs {
    pub(crate) fn new(run: DiscsRun, data_dir: &Path, boot_id: Id) -> Result<Self, crate::Error> {
        let store = DiscsStore::open_lazy(data_dir);
        let (media_rev_base, epoch_persisted) = if store.exists() {
            let base = store
                .advance_media_rev_epoch()
                .map_err(|source| crate::Error::Io {
                    doing: "advance media_rev epoch",
                    path: data_dir.join("discs"),
                    source,
                })?;
            (base, true)
        } else {
            (0, false)
        };
        let host: Arc<dyn Host> = {
            #[cfg(test)]
            if let Some(custom) = run.host {
                custom
            } else if let Some(image) = run.image {
                Arc::new(simulated::Simulated::new(image))
            } else {
                Arc::new(System)
            }
            #[cfg(all(not(test), feature = "test-hooks"))]
            if let Some(image) = run.image {
                Arc::new(simulated::Simulated::new(image))
            } else {
                Arc::new(System)
            }
            #[cfg(not(any(test, feature = "test-hooks")))]
            {
                Arc::new(System)
            }
        };
        Ok(Self {
            host,
            default_folder: run.folder,
            store,
            epoch_persisted: AtomicBool::new(epoch_persisted),
            boot_id: BootId::from(boot_id),
            lookup: OnceLock::new(),
            state: Mutex::new(Seen {
                next_media_rev: media_rev_base,
                ..Seen::default()
            }),
            profiles_lock: Mutex::new(()),
            cancels: Mutex::default(),
            threads: Mutex::default(),
            #[cfg(test)]
            before_publish_hook: TestHook::default(),
            #[cfg(test)]
            before_import_hook: TestHook::default(),
        })
    }

    /// Ensures `<data-dir>/discs/` and `media_rev_epoch.json` are durably
    /// persisted BEFORE any `media_rev` is exposed to clients on a fresh boot,
    /// so subsequent boots always start strictly above observed revisions.
    pub(crate) fn ensure_epoch_persisted(&self) -> std::io::Result<()> {
        if !self.epoch_persisted.swap(true, Ordering::AcqRel)
            && let Err(error) = self.store.advance_media_rev_epoch()
        {
            self.epoch_persisted.store(false, Ordering::Release);
            tracing::warn!(%error, "could not persist media_rev epoch");
            return Err(error);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn set_before_publish_hook(&self, hook: impl FnOnce(Id) + Send + 'static) {
        *lock(&self.before_publish_hook.0) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_publish_hook(&self, job_id: Id) {
        let hook = lock(&self.before_publish_hook.0).take();
        if let Some(f) = hook {
            f(job_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_before_import_hook(&self, hook: impl FnOnce(Id) + Send + 'static) {
        *lock(&self.before_import_hook.0) = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn run_before_import_hook(&self, job_id: Id) {
        let hook = lock(&self.before_import_hook.0).take();
        if let Some(f) = hook {
            f(job_id);
        }
    }

    pub(crate) fn lock_profiles(&self) -> MutexGuard<'_, ()> {
        lock(&self.profiles_lock)
    }

    /// Atomically reserves exclusive access to `drive` (failing if any active
    /// job or immediate operation holds `drive` or its slot is busy).
    pub(crate) fn try_claim_drive(&self, drive: &str) -> Result<OpGuard<'_>, ()> {
        let mut seen = lock(&self.state);
        if seen.active_drives.contains_key(drive)
            || seen
                .slots
                .iter()
                .find(|s| s.id == drive)
                .is_some_and(Slot::busy)
        {
            return Err(());
        }
        seen.active_drives
            .insert(drive.to_owned(), ActiveOp::Immediate);
        Ok(OpGuard {
            discs: self,
            drive: Some(drive.to_owned()),
            rip_id: None,
            armed: true,
        })
    }

    /// Atomically reserves exclusive access to `rip_id` and (optionally) either
    /// an explicit `drive` or any attached slot currently holding `rip_id`.
    pub(crate) fn try_claim_rip(
        &self,
        drive: Option<&str>,
        rip_id: &str,
        claim_attached_drive: bool,
    ) -> Result<OpGuard<'_>, ()> {
        let mut seen = lock(&self.state);
        if seen.active_rips.contains_key(rip_id) {
            return Err(());
        }
        let target_drive = drive.map(str::to_owned).or_else(|| {
            if claim_attached_drive {
                seen.slots
                    .iter()
                    .find(|s| s.rip_id.as_deref() == Some(rip_id))
                    .map(|s| s.id.clone())
            } else {
                None
            }
        });
        if let Some(ref d) = target_drive
            && (seen.active_drives.contains_key(d)
                || seen
                    .slots
                    .iter()
                    .find(|s| s.id == *d)
                    .is_some_and(Slot::busy))
        {
            return Err(());
        }
        if !claim_attached_drive
            && seen.slots.iter().any(|s| {
                s.rip_id.as_deref() == Some(rip_id)
                    && (s.busy() || seen.active_drives.contains_key(&s.id))
            })
        {
            return Err(());
        }
        if let Some(ref d) = target_drive {
            seen.active_drives.insert(d.clone(), ActiveOp::Immediate);
        }
        seen.active_rips
            .insert(rip_id.to_owned(), ActiveOp::Immediate);
        Ok(OpGuard {
            discs: self,
            drive: target_drive,
            rip_id: Some(rip_id.to_owned()),
            armed: true,
        })
    }

    /// Releases every drive and workspace reservation held by `job_id`,
    /// clearing any stray `active_job_id` bindings on slots as a safety net.
    pub(crate) fn release_job_ops(&self, job_id: Id) {
        let mut seen = lock(&self.state);
        let needle = ActiveOp::Job(job_id);
        seen.active_drives.retain(|_, op| *op != needle);
        seen.active_rips.retain(|_, op| *op != needle);
        let wire_id = JobId::from(job_id);
        for slot in &mut seen.slots {
            if slot.active_job_id == Some(wire_id) {
                slot.active_job_id = None;
                slot.phase = None;
                slot.progress_percent = None;
                slot.speed_x100 = None;
                slot.remaining = None;
                slot.away = false;
                if matches!(
                    slot.state,
                    DiscDriveState::Ripping
                        | DiscDriveState::Adding
                        | DiscDriveState::Calibrating
                        | DiscDriveState::Identifying
                ) {
                    slot.state = if slot.disc_name.is_some() {
                        DiscDriveState::Ready
                    } else {
                        DiscDriveState::Empty
                    };
                }
            }
        }
    }

    pub(crate) fn store(&self) -> &DiscsStore {
        &self.store
    }

    pub(crate) fn host(&self) -> &Arc<dyn Host> {
        &self.host
    }

    pub(crate) fn state(&self) -> &Mutex<Seen> {
        &self.state
    }

    pub(crate) fn default_folder(&self) -> Option<PathBuf> {
        self.default_folder.clone().or_else(|| {
            let home = std::env::home_dir().filter(|home| home.is_absolute())?;
            Some(home.join("Music").join("Ritornel Rips"))
        })
    }

    /// Persistent `Lookup` client configured with `discs/cache` for
    /// `DriveOffsets.bin`.
    pub(crate) fn lookup_client(&self) -> Option<&Lookup> {
        self.lookup
            .get_or_init(|| {
                let _ = self.store.ensure_ready();
                Lookup::new()
                    .map(|l| l.with_cache_dir(self.store.cache_dir()))
                    .ok()
            })
            .as_ref()
    }

    /// Bumps the discs revision and immediately pushes `Event::Discs`.
    pub(crate) fn emit_now(&self, core: &Core) {
        let rev = {
            let mut seen = lock(&self.state);
            seen.revision = seen.revision.saturating_add(1);
            seen.last_progress_emit = Some(Instant::now());
            seen.revision
        };
        core.publish(&Event::Discs(DiscsEvent {
            boot_id: self.boot_id,
            revision: rev,
        }));
    }

    /// Throttled progress notification (<= 4 events/sec).
    pub(crate) fn emit_progress(&self, core: &Core) {
        let rev = {
            let mut seen = lock(&self.state);
            let now = Instant::now();
            if seen
                .last_progress_emit
                .is_some_and(|last| now.duration_since(last) < PROGRESS_EMIT_INTERVAL)
            {
                return;
            }
            seen.revision = seen.revision.saturating_add(1);
            seen.last_progress_emit = Some(now);
            seen.revision
        };
        core.publish(&Event::Discs(DiscsEvent {
            boot_id: self.boot_id,
            revision: rev,
        }));
    }

    pub(crate) fn register_cancel(&self, job_id: Id, flag: Arc<AtomicBool>) {
        lock(&self.cancels).insert(job_id, flag);
    }

    pub(crate) fn unregister_cancel(&self, job_id: Id) {
        lock(&self.cancels).remove(&job_id);
    }

    pub(crate) fn trigger_cancel(&self, job_id: Id) {
        if let Some(flag) = lock(&self.cancels).get(&job_id) {
            flag.store(true, Ordering::Release);
        }
    }

    pub(crate) fn track_thread(&self, handle: JoinHandle<()>) {
        let mut threads = lock(&self.threads);
        threads.retain(|h| !h.is_finished());
        threads.push(handle);
    }

    pub(crate) fn with<T>(&self, drive: &str, work: impl FnOnce(&mut Slot) -> T) -> Option<T> {
        lock(&self.state)
            .slots
            .iter_mut()
            .find(|slot| slot.id == drive)
            .map(work)
    }

    /// Stops every active disc job, refuses new work, and waits for worker
    /// threads up to `wait`.
    pub(crate) fn close(&self, wait: Duration) {
        let began = Instant::now();
        {
            lock(&self.state).closed = true;
            for flag in lock(&self.cancels).values() {
                flag.store(true, Ordering::Release);
            }
        }
        loop {
            let busy =
                lock(&self.state).slots.iter().any(Slot::busy) || !lock(&self.cancels).is_empty();
            if !busy || began.elapsed() >= wait {
                break;
            }
            // sleep: poll worker completion within the shutdown budget
            std::thread::sleep(Duration::from_millis(25));
        }
        let handles = std::mem::take(&mut *lock(&self.threads));
        for handle in handles {
            if handle.is_finished() || began.elapsed() < wait {
                let _ = handle.join();
            }
        }
    }

    /// Lists attached drives and one page of recoverable rips (bounded to
    /// `MAX_DISC_LIST_BYTES`). Discovery is strictly offline-safe.
    pub(crate) fn list(
        core: &Arc<Core>,
        params: &DiscListParams,
        show_paths: bool,
    ) -> Result<DiscDrives, ritornel_contract::RpcError> {
        let limit = match params.limit {
            Some(0) => {
                return Err(ritornel_contract::RpcError::new(
                    ritornel_contract::ErrorCode::Invalid,
                    "limit must be at least 1",
                )
                .with_detail("field", "limit"));
            }
            Some(n) => n.min(MAX_RECOVERABLE_RIPS_PAGE) as usize,
            None => MAX_RECOVERABLE_RIPS_PAGE as usize,
        };
        let offset = match params.cursor.as_deref() {
            Some(raw) => types::decode_cursor(raw).ok_or_else(|| {
                ritornel_contract::RpcError::new(
                    ritornel_contract::ErrorCode::Invalid,
                    "invalid discs.list cursor",
                )
                .with_detail("field", "cursor")
            })?,
            None => 0,
        };

        let discs = core.discs();
        let calibrated_keys: HashSet<String> = discs
            .store
            .profiles()
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(is_profile_calibrated)
            .map(|p| p.drive_key.as_str().to_owned())
            .collect();
        let (boot_id, revision, looking, drives) = {
            let mut seen = lock(&discs.state);
            if !seen.closed && !seen.looking && seen.looked.is_none_or(|at| at.elapsed() >= LOOK) {
                seen.looking = true;
                let looking_core = Arc::clone(core);
                let begun = std::thread::Builder::new()
                    .name("ritornel-discs".to_owned())
                    .spawn(move || looking_core.discs().look(&looking_core));
                seen.looking = begun.is_ok();
            }
            let drives = seen
                .slots
                .iter()
                .map(|slot| {
                    slot.summary(
                        calibrated_keys.contains(slot.drive_key.as_str()),
                        show_paths,
                    )
                })
                .collect::<Vec<_>>();
            (discs.boot_id, seen.revision, seen.looking, drives)
        };

        let all_recoverable = discs.collect_recoverable_rips(show_paths);
        let mut page_len = all_recoverable.len().saturating_sub(offset).min(limit);
        loop {
            let end = offset.saturating_add(page_len);
            let page = all_recoverable
                .get(offset..end)
                .unwrap_or_default()
                .to_vec();
            let next_cursor = (end < all_recoverable.len()).then(|| types::encode_cursor(end));
            let resp = DiscDrives {
                boot_id,
                revision,
                looking,
                drives: drives.clone(),
                recoverable_rips: page,
                next_cursor,
            };
            let size = serde_json::to_vec(&resp)
                .map(|b| b.len())
                .unwrap_or(usize::MAX);
            if size <= MAX_DISC_LIST_BYTES {
                return Ok(resp);
            }
            if page_len > 1 {
                page_len /= 2;
            } else {
                return types::shrink_list_to_fit(resp, MAX_DISC_LIST_BYTES);
            }
        }
    }

    pub(crate) fn collect_recoverable_rips(&self, show_paths: bool) -> Vec<RecoverableRipSummary> {
        let workspaces = self.store.workspaces().list().unwrap_or_default();
        let mut items: Vec<RecoverableRipSummary> = workspaces
            .into_iter()
            .filter(|m| {
                matches!(
                    m.state,
                    WorkspaceState::Held
                        | WorkspaceState::SavedUnimported
                        | WorkspaceState::Interrupted
                        | WorkspaceState::Failed
                        | WorkspaceState::Publishing
                )
            })
            .map(|m| self.workspace_summary(&m, show_paths))
            .collect();
        items.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.rip_id.cmp(&a.rip_id))
        });
        items
    }

    pub(crate) fn workspace_summary(
        &self,
        m: &WorkspaceManifest,
        show_paths: bool,
    ) -> RecoverableRipSummary {
        let report = self.load_workspace_report(&m.rip_id);
        let (title, artist, uncertain_tracks) = match &report {
            Some(r) => (
                r.title.clone(),
                r.artist.clone(),
                types::count_uncertain(r.htoa.as_ref(), &r.tracks),
            ),
            None => {
                let manual: Option<DiscManualMetadata> = m
                    .plan
                    .manual_metadata
                    .as_ref()
                    .and_then(|v| serde_json::from_value(v.clone()).ok());
                (
                    manual.as_ref().map(|mm| mm.title.clone()),
                    manual.as_ref().map(|mm| mm.artist.clone()),
                    0,
                )
            }
        };
        let destination_dir = if show_paths {
            m.publish
                .as_ref()
                .map(|p| p.destination_dir.to_string_lossy().into_owned())
        } else {
            None
        };
        let mut known_paths: Vec<&Path> = vec![m.plan.destination_root.as_path()];
        if let Some(ref p) = m.publish {
            known_paths.push(p.destination_dir.as_path());
        }
        let problem = m
            .error
            .as_deref()
            .map(|e| types::sanitize_problem(e, show_paths, &known_paths));
        RecoverableRipSummary {
            rip_id: m.rip_id.clone(),
            drive_key: m.plan.drive_key.clone(),
            disc_id: m.plan.disc_id.clone(),
            state: types::map_workspace_state(m.state),
            title: title.map(|s| types::truncate_utf8(&s, 256)),
            artist: artist.map(|s| types::truncate_utf8(&s, 256)),
            updated_at_ms: types::timestamp_ms(&m.updated_at),
            uncertain_tracks,
            destination_dir,
            release_id: types::parse_release_id(m.release_id.as_deref()),
            problem,
        }
    }

    pub(crate) fn load_workspace_report(&self, rip_id: &str) -> Option<types::StoredRipReport> {
        let active_gen = self
            .store
            .workspaces()
            .load(rip_id)
            .ok()
            .and_then(|m| m.active_generation.map(|g| g.generation));
        if let Ok(Some(bytes)) = self.store.workspaces().load_published_report(rip_id)
            && let Ok(report) = serde_json::from_slice::<types::StoredRipReport>(&bytes)
            && report.generation == active_gen
        {
            return Some(report);
        }
        let bytes = self.store.workspaces().load_active_report(rip_id).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Loads the profile for a `drive_key`, if saved on disk.
    pub(crate) fn load_profile(&self, key: &DriveKey) -> Option<DriveProfile> {
        self.store.profiles().load(key).ok()
    }

    /// Looks up a cached AccurateRip read offset without touching the network.
    pub(crate) fn cached_db_offset(&self, model: &Model) -> Option<i32> {
        let lookup = self.lookup_client()?;
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let res = tokio::task::block_in_place(|| {
            handle.block_on(lookup.offset_with_policy(model, LookupPolicy::offline()))
        });
        res.samples.map(i32::from)
    }

    /// Builds a bounded `DiscDriveDetail` for a live drive.
    pub(crate) fn detail_for_drive(
        &self,
        drive: &str,
        settings: &RippingSettings,
        show_paths: bool,
        editions_limit: usize,
        editions_offset: usize,
    ) -> Result<DiscDriveDetail, ritornel_contract::RpcError> {
        let (mut summary, drive_key, model, disc_snapshot, rip_id) = {
            let seen = lock(&self.state);
            let Some(slot) = seen.slots.iter().find(|s| s.id == drive) else {
                return Err(ritornel_contract::RpcError::new(
                    ritornel_contract::ErrorCode::NotFound,
                    "no such CD drive is attached",
                ));
            };
            (
                slot.summary(false, show_paths),
                slot.drive_key.clone(),
                slot.model.clone(),
                slot.disc.clone(),
                slot.rip_id.clone(),
            )
        };
        let profile = self.load_profile(&drive_key);
        summary.calibrated = profile.as_ref().is_some_and(is_profile_calibrated);
        let db_offset = self.cached_db_offset(&model);
        let effective_options = types::effective_options_for(settings, profile.as_ref(), db_offset);
        let workspace = rip_id
            .as_deref()
            .and_then(|id| self.store.workspaces().load(id).ok())
            .map(|m| self.workspace_summary(&m, show_paths));

        let mut limit = editions_limit.min(MAX_EDITIONS_PAGE as usize);
        loop {
            let disc = disc_snapshot
                .as_ref()
                .filter(|d| !d.tracks.is_empty())
                .map(|d| d.to_detail(Some(summary.media_rev), show_paths, limit, editions_offset));
            let detail = DiscDriveDetail {
                summary: Some(summary.clone()),
                profile: profile.as_ref().map(types::profile_to_wire),
                effective_options: effective_options.clone(),
                disc,
                workspace: workspace.clone(),
            };
            let size = serde_json::to_vec(&detail)
                .map(|b| b.len())
                .unwrap_or(usize::MAX);
            if size <= MAX_DISC_DETAIL_BYTES {
                return Ok(detail);
            }
            if limit > 1 && detail.disc.as_ref().is_some_and(|d| d.editions.len() > 1) {
                limit /= 2;
            } else {
                return types::shrink_detail_to_fit(detail, MAX_DISC_DETAIL_BYTES);
            }
        }
    }

    pub(crate) fn detail_for_rip(
        &self,
        rip_id: &str,
        settings: &RippingSettings,
        show_paths: bool,
        editions_limit: usize,
        editions_offset: usize,
    ) -> Result<DiscDriveDetail, ritornel_contract::RpcError> {
        // Check if any live attached drive currently owns this rip_id.
        let attached_drive = {
            let seen = lock(&self.state);
            seen.slots
                .iter()
                .find(|s| s.rip_id.as_deref() == Some(rip_id))
                .map(|s| s.id.clone())
        };
        if let Some(drive_id) = attached_drive {
            return self.detail_for_drive(
                &drive_id,
                settings,
                show_paths,
                editions_limit,
                editions_offset,
            );
        }

        // Detached rip: load from WorkspaceStore (active or terminal result).
        // Never fabricate live drive fields (summary = None, media_rev = None).
        if let Ok(manifest) = self.store.workspaces().load(rip_id) {
            let profile = DriveKey::parse(&manifest.plan.drive_key)
                .ok()
                .and_then(|k| self.load_profile(&k));
            let report = self.load_workspace_report(rip_id);
            let effective_options = types::effective_options_from_plan(
                &manifest,
                report.as_ref().and_then(|r| r.effective_options.as_ref()),
            );
            let workspace = Some(self.workspace_summary(&manifest, show_paths));
            let destination_dir = if show_paths {
                manifest
                    .publish
                    .as_ref()
                    .map(|p| p.destination_dir.to_string_lossy().into_owned())
            } else {
                None
            };
            let release_id = types::parse_release_id(manifest.release_id.as_deref());
            let in_library = release_id.is_some();
            let mut limit = editions_limit.min(MAX_EDITIONS_PAGE as usize);
            loop {
                let disc = report.as_ref().map(|r| {
                    types::disc_detail_from_report(
                        r,
                        types::ReportDetailContext {
                            media_rev: None,
                            in_library,
                            release_id,
                            destination_dir: destination_dir.clone(),
                            editions_limit: limit,
                            editions_offset,
                        },
                    )
                });
                let detail = DiscDriveDetail {
                    summary: None,
                    profile: profile.as_ref().map(types::profile_to_wire),
                    effective_options: effective_options.clone(),
                    disc,
                    workspace: workspace.clone(),
                };
                let size = serde_json::to_vec(&detail)
                    .map(|b| b.len())
                    .unwrap_or(usize::MAX);
                if size <= MAX_DISC_DETAIL_BYTES {
                    return Ok(detail);
                }
                if limit > 1 && detail.disc.as_ref().is_some_and(|d| d.editions.len() > 1) {
                    limit /= 2;
                } else {
                    return types::shrink_detail_to_fit(detail, MAX_DISC_DETAIL_BYTES);
                }
            }
        }

        if let Ok(result) = self.store.workspaces().load_result(rip_id) {
            let profile = DriveKey::parse(&result.drive_key)
                .ok()
                .and_then(|k| self.load_profile(&k));
            let report: Option<types::StoredRipReport> = result
                .summary
                .as_ref()
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let effective_options = report
                .as_ref()
                .and_then(|r| r.effective_options.clone())
                .unwrap_or_else(|| types::effective_options_for(settings, profile.as_ref(), None));
            let destination_dir = if show_paths {
                result
                    .destination_dir
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            };
            let release_id = types::parse_release_id(result.release_id.as_deref());
            let in_library = result.state == WorkspaceState::Completed;
            let mut limit = editions_limit.min(MAX_EDITIONS_PAGE as usize);
            loop {
                let disc = report.as_ref().map(|r| {
                    types::disc_detail_from_report(
                        r,
                        types::ReportDetailContext {
                            media_rev: None,
                            in_library,
                            release_id,
                            destination_dir: destination_dir.clone(),
                            editions_limit: limit,
                            editions_offset,
                        },
                    )
                });
                let detail = DiscDriveDetail {
                    summary: None,
                    profile: profile.as_ref().map(types::profile_to_wire),
                    effective_options: effective_options.clone(),
                    disc,
                    workspace: None,
                };
                let size = serde_json::to_vec(&detail)
                    .map(|b| b.len())
                    .unwrap_or(usize::MAX);
                if size <= MAX_DISC_DETAIL_BYTES {
                    return Ok(detail);
                }
                if limit > 1 && detail.disc.as_ref().is_some_and(|d| d.editions.len() > 1) {
                    limit /= 2;
                } else {
                    return types::shrink_detail_to_fit(detail, MAX_DISC_DETAIL_BYTES);
                }
            }
        }

        Err(ritornel_contract::RpcError::new(
            ritornel_contract::ErrorCode::NotFound,
            "no such rip exists",
        ))
    }

    /// Reads the full forensic rip log for `rip_id`, preferring the saved
    /// destination `.log` file and falling back to `results/<rip_id>.log`.
    pub(crate) fn read_rip_log(&self, rip_id: &str) -> Option<String> {
        let dest_dir = self
            .store
            .workspaces()
            .load(rip_id)
            .ok()
            .and_then(|m| m.publish.map(|p| p.destination_dir))
            .or_else(|| {
                self.store
                    .workspaces()
                    .load_result(rip_id)
                    .ok()
                    .and_then(|r| r.destination_dir)
            });
        if let Some(dir) = dest_dir
            && let Ok(entries) = std::fs::read_dir(&dir)
        {
            let mut log_files: Vec<PathBuf> = entries
                .flatten()
                .filter(|e| {
                    e.file_type().is_ok_and(|t| t.is_file())
                        && e.path()
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
                })
                .map(|e| e.path())
                .collect();
            log_files.sort();
            if let Some(path) = log_files.first()
                && let Ok(text) = std::fs::read_to_string(path)
            {
                return Some(text);
            }
        }
        self.store.workspaces().load_log(rip_id).ok().flatten()
    }

    /// Reads cover metadata & bytes for a detached `rip_id` from its persisted
    /// publication overrides, workspace generation, or published directory
    /// without rehashing `spool.pcm`.
    pub(crate) fn read_rip_cover_info(&self, rip_id: &str) -> Option<RipCoverInfo> {
        if let Ok(manifest) = self.store.workspaces().load(rip_id) {
            let report = self.load_workspace_report(rip_id);
            let cover_cleared = report.as_ref().is_some_and(|r| r.cover_cleared);
            let saved_edition = if cover_cleared {
                None
            } else {
                report.as_ref().and_then(|r| {
                    r.cover_edition
                        .clone()
                        .or_else(|| r.has_cover.then(|| r.selected_edition.clone()).flatten())
                })
            };
            let saved_jpeg = if cover_cleared {
                None
            } else if let Some(bytes) = report
                .as_ref()
                .and_then(|r| r.published_cover_file.as_deref())
                .and_then(|f| {
                    self.store
                        .workspaces()
                        .load_published_cover_file(rip_id, f)
                        .ok()
                        .flatten()
                })
            {
                types::small_cover_jpeg(&bytes)
            } else {
                self.store
                    .workspaces()
                    .load_active_cover(rip_id)
                    .ok()
                    .flatten()
                    .and_then(|(bytes, _)| types::small_cover_jpeg(&bytes))
                    .or_else(|| {
                        manifest
                            .publish
                            .as_ref()
                            .and_then(|p| find_dir_cover_jpeg(&p.destination_dir))
                    })
            };
            return Some(RipCoverInfo {
                disc_id: manifest.plan.disc_id,
                saved_edition,
                saved_jpeg,
                report,
            });
        }
        if let Ok(result) = self.store.workspaces().load_result(rip_id) {
            let report: Option<types::StoredRipReport> = result
                .summary
                .as_ref()
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let cover_cleared = report.as_ref().is_some_and(|r| r.cover_cleared);
            let saved_edition = if cover_cleared {
                None
            } else {
                report.as_ref().and_then(|r| {
                    r.cover_edition
                        .clone()
                        .or_else(|| r.has_cover.then(|| r.selected_edition.clone()).flatten())
                })
            };
            let saved_jpeg = if cover_cleared {
                None
            } else {
                result
                    .destination_dir
                    .as_deref()
                    .and_then(find_dir_cover_jpeg)
            };
            return Some(RipCoverInfo {
                disc_id: result.disc_id,
                saved_edition,
                saved_jpeg,
                report,
            });
        }
        None
    }

    /// Polls local drives and TOCs without contacting the network unless
    /// `auto_lookup` AND server lookups are both enabled.
    fn look(&self, core: &Arc<Core>) {
        let busy: Vec<String> = {
            let seen = lock(&self.state);
            seen.slots
                .iter()
                .filter(|slot| slot.busy() || seen.active_drives.contains_key(&slot.id))
                .filter_map(|slot| slot.disc_name.clone())
                .collect()
        };
        let found = self.host.drives(&busy);
        let places = lock(&self.state).places(&found);
        let tables: Vec<Option<Result<DiscToc, Fault>>> = found
            .iter()
            .zip(&places)
            .map(|(drive, place)| {
                let is_busy = {
                    let seen = lock(&self.state);
                    seen.active_drives.contains_key(place)
                        || seen
                            .slots
                            .iter()
                            .find(|slot| slot.id == *place)
                            .is_some_and(Slot::busy)
                };
                let disc = drive.disc.as_ref().filter(|_| !is_busy)?;
                Some(self.host.toc(disc))
            })
            .collect();

        // Persist the boot media_rev epoch BEFORE acquiring state and exposing
        // the first media revision, so a restart can never reuse an observed
        // revision. Skip creation when no disc TOC has been loaded yet.
        let will_expose_disc = tables.iter().any(|t| matches!(t, Some(Ok(_))));
        if will_expose_disc
            && !self.epoch_persisted.load(Ordering::Acquire)
            && self.ensure_epoch_persisted().is_err()
        {
            let mut seen = lock(&self.state);
            seen.looked = Some(Instant::now());
            seen.looking = false;
            return;
        }

        let auto_lookup = core.disc_auto_lookup_enabled();
        let mut to_identify = Vec::new();
        let mut to_check_in_library = Vec::new();
        let mut changed = false;

        let now = Instant::now();
        {
            let mut seen = lock(&self.state);
            let before_count = seen.slots.len();
            for ((drive, place), table) in found.into_iter().zip(places).zip(tables) {
                if seen.active_drives.contains_key(&place) {
                    if let Some(slot) = seen.slots.iter_mut().find(|slot| slot.id == place) {
                        slot.seen = now;
                    }
                    continue;
                }
                let Some(idx) = seen.slots.iter().position(|slot| slot.id == place) else {
                    continue;
                };
                enum SlotAction {
                    None,
                    Load {
                        toc: DiscToc,
                        will_identify: bool,
                        slot_id: String,
                    },
                    BumpHeld,
                    Empty,
                }
                let action = {
                    let Some(slot) = seen.slots.get_mut(idx) else {
                        continue;
                    };
                    slot.seen = now;
                    if slot.busy() {
                        continue;
                    }
                    let was_unloaded = slot.disc_name.is_none() || slot.empty_since.is_some();
                    if slot.disc_name != drive.disc {
                        slot.disc_name.clone_from(&drive.disc);
                        changed = true;
                    }
                    let denied = matches!(table, Some(Err(Fault::Denied)));
                    if slot.disc.is_none() {
                        let new_problem = denied.then(|| DENIED.to_owned());
                        if slot.problem != new_problem {
                            slot.problem = new_problem;
                            changed = true;
                        }
                    }
                    match table.and_then(Result::ok) {
                        Some(toc) => {
                            slot.empty_since = None;
                            let toc_changed = slot.disc.as_ref().is_none_or(|disc| disc.toc != toc);
                            if toc_changed {
                                let will_identify = auto_lookup && !toc.audio().is_empty();
                                SlotAction::Load {
                                    toc,
                                    will_identify,
                                    slot_id: slot.id.clone(),
                                }
                            } else if was_unloaded {
                                if slot.holds_rip() {
                                    SlotAction::BumpHeld
                                } else {
                                    let will_identify = auto_lookup && !toc.audio().is_empty();
                                    SlotAction::Load {
                                        toc,
                                        will_identify,
                                        slot_id: slot.id.clone(),
                                    }
                                }
                            } else {
                                SlotAction::None
                            }
                        }
                        None if drive.disc.is_none() => {
                            let since = *slot.empty_since.get_or_insert(now);
                            if since.elapsed() >= GONE && !slot.holds_rip() && slot.disc.is_some() {
                                SlotAction::Empty
                            } else {
                                SlotAction::None
                            }
                        }
                        None => SlotAction::None,
                    }
                };
                match action {
                    SlotAction::None => {}
                    SlotAction::Load {
                        toc,
                        will_identify,
                        slot_id,
                    } => {
                        let rev = seen.load_slot(idx, toc.clone(), will_identify);
                        if let Some(disc_id) = toc.musicbrainz() {
                            to_check_in_library.push((slot_id.clone(), rev, disc_id));
                        }
                        if will_identify {
                            to_identify.push((slot_id, rev, toc));
                        }
                        changed = true;
                    }
                    SlotAction::BumpHeld => {
                        // A disc was observed removed and reinserted (even with the
                        // exact same TOC): always increment media_rev monotonically!
                        let rev = seen.bump_media_rev();
                        if let Some(slot) = seen.slots.get_mut(idx) {
                            slot.media_rev = rev;
                        }
                        changed = true;
                    }
                    SlotAction::Empty => {
                        seen.empty_slot(idx);
                        changed = true;
                    }
                }
            }
            // Never drop busy, reserved, or held-rip slots on transient disconnect or empty poll.
            let active_drives = seen.active_drives.clone();
            seen.slots.retain(|slot| {
                slot.busy()
                    || slot.holds_rip()
                    || active_drives.contains_key(&slot.id)
                    || slot.seen.elapsed() < DRIVE_GONE
            });
            if seen.slots.len() != before_count {
                changed = true;
            }
            seen.looked = Some(now);
            seen.looking = false;
        }

        // Query library.db strictly outside the Discs mutex!
        for (drive, media_rev, disc_id) in to_check_in_library {
            if core.has_disc(&disc_id) {
                self.with(&drive, |slot| {
                    if slot.media_rev == media_rev
                        && let Some(d) = &mut slot.disc
                    {
                        d.in_library = true;
                    }
                });
                changed = true;
            }
        }

        if changed {
            self.emit_now(core);
        }

        for (drive, media_rev, toc) in to_identify {
            self.auto_identify(core, &drive, media_rev, &toc);
        }
    }

    /// Background identification invoked ONLY when `auto_lookup` AND server
    /// `lookups.enabled` are both true. Respects `LookupPolicy` centrally.
    fn auto_identify(&self, core: &Arc<Core>, drive: &str, media_rev: u64, toc: &DiscToc) {
        let policy = core.disc_lookup_policy(false);
        let outcome = worker::perform_lookup(
            core,
            toc,
            policy,
            ritornel_contract::DiscLookupAction::Identify,
            None,
            None,
        );
        let in_library = toc.musicbrainz().is_some_and(|id| core.has_disc(&id));
        let mut updated = false;
        self.with(drive, |slot| {
            if slot.busy() || slot.media_rev != media_rev {
                return;
            }
            let Some(disc) = slot.disc.as_mut().filter(|d| d.toc == *toc) else {
                return;
            };
            worker::apply_lookup_outcome(disc, outcome, in_library, false);
            if slot.state == DiscDriveState::Identifying {
                slot.state = DiscDriveState::Ready;
            }
            updated = true;
        });
        if updated {
            self.emit_now(core);
        }
    }
}

pub(crate) struct RipCoverInfo {
    pub(crate) disc_id: String,
    pub(crate) saved_edition: Option<String>,
    pub(crate) saved_jpeg: Option<Vec<u8>>,
    pub(crate) report: Option<types::StoredRipReport>,
}

fn is_profile_calibrated(p: &DriveProfile) -> bool {
    p.measured_offset.is_some() || p.overrides.read_offset.is_some() || p.accurate_stream.is_some()
}

fn find_dir_cover_jpeg(dir: &Path) -> Option<Vec<u8>> {
    for name in ["cover.jpg", "cover.jpeg", "cover.png", "folder.jpg"] {
        let path = dir.join(name);
        if let Ok(bytes) = std::fs::read(&path)
            && let Some(jpeg) = types::small_cover_jpeg(&bytes)
        {
            return Some(jpeg);
        }
    }
    None
}

/// The source of the library that holds a folder, if any does (preferring the
/// deepest matching source root when nested).
pub(crate) fn holder<'a>(
    folder: &Path,
    sources: impl IntoIterator<Item = (&'a str, &'a Path)>,
) -> Option<&'a str> {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let folder = real(folder);
    sources
        .into_iter()
        .filter_map(|(name, path)| {
            let root = real(path);
            folder
                .starts_with(&root)
                .then(|| (name, root.components().count()))
        })
        .max_by_key(|(_, depth)| *depth)
        .map(|(name, _)| name)
}

#[cfg(any(test, feature = "test-hooks"))]
mod simulated {
    use super::*;
    use ritornel_rip::sim::{IMAGE_OFFSET, SimDrive, table};

    /// A drive that holds one disc, read from a file.
    #[derive(Debug)]
    pub(super) struct Simulated {
        image: Image,
        opened: AtomicBool,
        ejected: AtomicBool,
    }

    impl Simulated {
        pub(super) fn new(image: Image) -> Self {
            Self {
                image,
                opened: AtomicBool::new(false),
                ejected: AtomicBool::new(false),
            }
        }

        fn is(&self, word: &str) -> bool {
            self.image.damage.iter().any(|damage| damage == word)
        }
    }

    impl Host for Simulated {
        fn drives(&self, _busy: &[String]) -> Vec<FoundDrive> {
            vec![FoundDrive {
                model: Model {
                    vendor: "Test".to_owned(),
                    product: "DVD+/-RW Z1".to_owned(),
                    revision: "1".to_owned(),
                },
                disc: (!self.ejected.load(Ordering::Acquire)).then(|| "disk0".to_owned()),
                serial: Some("SIM-001".to_owned()),
                stable_id: Some("sim-drive-0".to_owned()),
            }]
        }

        fn toc(&self, _disc: &str) -> Result<DiscToc, Fault> {
            if self.is("denied") {
                return Err(Fault::Denied);
            }
            table(&self.image.toc).ok_or(Fault::Unreadable)
        }

        fn open(
            &self,
            _disc_name: Option<&str>,
            _model: &Model,
            _stable_id: Option<&str>,
            _serial: Option<&str>,
            _toc: &DiscToc,
            _waiting: &mut dyn FnMut(&Fault) -> bool,
        ) -> Result<Box<dyn Drive>, Fault> {
            let again = self.opened.swap(true, Ordering::AcqRel);
            let damage: &[String] = if again { &[] } else { &self.image.damage };
            if !again && self.is("in-use") {
                return Err(Fault::InUse);
            }
            SimDrive::of_image(&self.image.audio, &self.image.toc, damage)
                .map(|drive| Box::new(drive) as Box<dyn Drive>)
                .map_err(|error| Fault::Refused(error.to_string()))
        }

        fn eject(&self, _disc: &str) -> Result<(), Fault> {
            self.ejected.store(true, Ordering::Release);
            Ok(())
        }

        fn options(&self) -> Options {
            Options {
                offset: IMAGE_OFFSET,
                cache: 100,
                ..Options::default()
            }
        }
    }
}
