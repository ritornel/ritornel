//! The `devices.*` calls: the players and folders the library is synced to.
//! See "Devices" in docs/internals/contract.md.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{MutexGuard, RwLockReadGuard};

use ritornel_contract::methods::{
    DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget, DevicesFormats, DevicesGet,
    DevicesList, DevicesMusic, DevicesPlays, DevicesResolve, DevicesSet, DevicesSync,
    DevicesUnmanaged, Method,
};
use ritornel_contract::{
    AddSyncFolderParams, ErrorCode, Event, Id, ListKind, MAX_SYNC_DEVICE_ROWS, Permission, Receipt,
    ReceiptStatus, ResolveSyncDeviceParams, RpcError, SetSyncDeviceParams, SyncDevice,
    SyncDeviceActionError, SyncDeviceActionKind, SyncDeviceActionState, SyncDeviceActions,
    SyncDeviceActionsParams, SyncDeviceActivity, SyncDeviceAmount, SyncDeviceAttention,
    SyncDeviceAttentionCode, SyncDeviceAttentionLevel, SyncDeviceAttentionReason, SyncDeviceBasis,
    SyncDeviceCapabilities, SyncDeviceChange, SyncDeviceClock, SyncDeviceCommandParams,
    SyncDeviceConflict, SyncDeviceConflictSide, SyncDeviceConnection, SyncDeviceDetail,
    SyncDeviceDone, SyncDeviceFacts, SyncDeviceFamily, SyncDeviceFormats, SyncDeviceGroupBy,
    SyncDeviceGroupRow, SyncDeviceIcon, SyncDeviceKind, SyncDeviceLastSync, SyncDeviceLogClock,
    SyncDeviceLogging, SyncDeviceMode, SyncDeviceMusic, SyncDeviceMusicGroupRow,
    SyncDeviceMusicParams, SyncDeviceMusicRow, SyncDeviceMusicTrackRow, SyncDeviceOnConnect,
    SyncDeviceOutcome, SyncDevicePageParams, SyncDeviceParams, SyncDevicePendingChange,
    SyncDevicePlan, SyncDevicePlays, SyncDeviceProbe, SyncDeviceProbeNote, SyncDeviceProblem,
    SyncDeviceProblemReason, SyncDevicePurpose, SyncDeviceRole, SyncDeviceRoom, SyncDeviceRow,
    SyncDeviceRule, SyncDeviceRuleSpec, SyncDeviceRun, SyncDeviceRunError, SyncDeviceRunState,
    SyncDeviceSetup, SyncDeviceSpeed, SyncDeviceStart, SyncDeviceStarted, SyncDeviceSyncParams,
    SyncDeviceTrackRow, SyncDeviceUnmanaged, SyncDeviceUnmanagedFile, SyncDeviceUpdated,
    SyncDeviceWhenFull, SyncDevicesEvent, SyncDevicesList,
};
use ritornel_device::{
    Authority, Close, Description, InventoryScope, Marker, MetadataMode, ObjectKeyKind, ObjectPath,
    Token, Volume,
};
use ritornel_engine::sync::{
    ChooseSyncError, Eject, FolderRefused, MarkerState, NewTarget, Overlaps, PlanRow, Policy,
    StoredPlan, SyncMusicItem, SyncRun, SyncTarget, TargetChanges, TargetIdentity, check_adopt,
    check_folder, folders_overlap, purpose_defaults,
};
use ritornel_engine::{Command, LibraryStore, ServerStore, WriteRequest, Written};
use serde_json::Value;
use tracing::warn;

use super::{Core, Stores, failed, fingerprint, lock, revision, run};
use crate::Error;
use crate::backup::Backups;
use crate::devices::{
    Device, DiskHeld, Here, Logs, RunParams, SettledLive, Summary, description, steps,
};
use crate::session::Session;

/// The longest a device's name may be, in characters.
const MAX_NAME: usize = 100;
/// The most rules a device has.
const MAX_RULES: usize = 200;
/// The longest an icon's key may be.
const MAX_ICON_KEY: usize = 64;

fn invalid(field: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(ErrorCode::Invalid, message).with_detail("field", field)
}

fn no_device() -> RpcError {
    RpcError::new(ErrorCode::NotFound, "there is no such device")
}

fn busy() -> RpcError {
    RpcError::new(
        ErrorCode::Conflict,
        "something is being done with the device",
    )
    .with_detail("reason", "busy")
}

fn plan_stale() -> RpcError {
    RpcError::new(
        ErrorCode::PlanStale,
        "what a sync would do has changed: read it again",
    )
}

fn not_attached() -> RpcError {
    RpcError::new(ErrorCode::Unavailable, "the device is not attached")
        .with_detail("reason", "not_attached")
}

fn in_library(error: ritornel_engine::Error) -> RpcError {
    match error {
        ritornel_engine::Error::NotFound(_) => no_device(),
        ritornel_engine::Error::StaleSyncRules { current } => RpcError::new(
            ErrorCode::Conflict,
            "the device's rules have changed since that edit was decided: read them again",
        )
        .with_detail("reason", "rules_stale")
        .with_detail("currentRevision", current),
        error => failed(Error::Library(error)),
    }
}

fn stored(error: ritornel_engine::Error) -> RpcError {
    failed(Error::Store(error))
}

fn receipt(command: Id, status: ReceiptStatus, revision: Option<u64>) -> Receipt {
    Receipt {
        command_id: command,
        status,
        revision,
    }
}

fn no_plan(failed: crate::devices::NoPlan) -> RpcError {
    use crate::devices::NoPlan;
    match failed {
        NoPlan::NotYet(why) => RpcError::new(
            ErrorCode::Unavailable,
            "what a sync would do cannot be worked out yet",
        )
        .with_detail("reason", why),
        NoPlan::Wrong(why) => RpcError::new(ErrorCode::Invalid, why),
        NoPlan::Engine(error) => in_library(error),
    }
}

/// Where a row is, as a run keeps it.
fn state_of(row: &PlanRow) -> SyncDeviceActionState {
    match row.state.as_deref() {
        None | Some("planned") => SyncDeviceActionState::Waiting,
        Some("issued") if row.ended => SyncDeviceActionState::InDoubt,
        Some("issued") => SyncDeviceActionState::Copying,
        Some("done") => SyncDeviceActionState::Done,
        // A conflict that was there as the run was planned was left out.
        Some("conflict") if row.kind == SyncDeviceActionKind::Conflict => {
            SyncDeviceActionState::Skipped
        }
        Some("failed" | "conflict") => SyncDeviceActionState::Failed,
        Some(_) => SyncDeviceActionState::Skipped,
    }
}

/// A row as the contract has it. What the system said of an action may name a
/// path on the server, and is shown only where `show_paths`.
pub(crate) fn track_row(row: &PlanRow, show_paths: bool) -> SyncDeviceTrackRow {
    let state = state_of(row);
    SyncDeviceTrackRow {
        action_id: row.id,
        parent_id: None,
        kind: row.kind,
        reason: row.reason,
        rule_id: row.rule,
        title: row.detail.title.clone(),
        artist: row
            .detail
            .artist
            .clone()
            .or_else(|| row.detail.album_artist.clone()),
        art_id: row.detail.art,
        from: row.detail.from.clone(),
        to: row.detail.to.clone(),
        how: row.detail.how,
        bytes: row.bytes,
        state,
        bytes_done: if state == SyncDeviceActionState::Done {
            row.bytes
        } else {
            0
        },
        error: row
            .error
            .as_ref()
            .map(|(code, said)| SyncDeviceActionError {
                code: *code,
                detail: said.clone().filter(|_| show_paths).unwrap_or_default(),
            }),
        conflict: row
            .detail
            .conflict
            .as_ref()
            .map(|conflict| SyncDeviceConflict {
                library: conflict.library_bytes.map(|bytes| SyncDeviceConflictSide {
                    bytes,
                    format: row.detail.to.clone(),
                    at_ms: None,
                }),
                device: SyncDeviceConflictSide {
                    bytes: conflict.device_bytes,
                    format: None,
                    at_ms: conflict.device_ms,
                },
                signature: conflict.signature.clone(),
                choice: conflict.choice,
            }),
    }
}

/// The group a row is in, and what that is shown as.
fn group_of(row: &PlanRow, by: SyncDeviceGroupBy) -> (String, Option<String>, Option<String>) {
    let of = |kind: &str, id: Option<Id>| match id {
        Some(id) => format!("{kind}:{id}"),
        None => format!("{kind}:none"),
    };
    let artist = row
        .detail
        .album_artist
        .clone()
        .or_else(|| row.detail.artist.clone());
    match by {
        SyncDeviceGroupBy::Album => (
            of("album", row.album),
            row.detail.album.clone().filter(|_| row.album.is_some()),
            artist.filter(|_| row.album.is_some()),
        ),
        SyncDeviceGroupBy::Artist => (
            match &artist {
                Some(name) => format!("artist:{}", ritornel_engine::sync::group_key(name)),
                None => "artist:none".to_owned(),
            },
            artist.clone(),
            artist,
        ),
        SyncDeviceGroupBy::Rule => (of("rule", row.rule), None, None),
        SyncDeviceGroupBy::Track => ("track".to_owned(), None, None),
    }
}

/// What a group's rows come to: the state that asks most of whoever looks.
fn worst(states: impl Iterator<Item = SyncDeviceActionState>) -> SyncDeviceActionState {
    use SyncDeviceActionState::{
        Copying, Done, Failed, InDoubt, Preparing, Skipped, Verifying, Waiting,
    };
    let order = [
        Failed, InDoubt, Copying, Verifying, Preparing, Waiting, Done, Skipped,
    ];
    let place = |state| order.iter().position(|one| *one == state).unwrap_or(0);
    states.min_by_key(|state| place(*state)).unwrap_or(Waiting)
}

/// Chooses the picture shown for a group row: album cover for albums, canonical
/// artist portrait (falling back to the first track's cover) for artists, none
/// for rule or track groups.
fn group_art(
    by: SyncDeviceGroupBy,
    artist: Option<&str>,
    first_art: Option<Id>,
    any_art: impl FnOnce() -> Option<Id>,
    portraits: &HashMap<String, Id>,
) -> Option<Id> {
    match by {
        SyncDeviceGroupBy::Album => first_art,
        SyncDeviceGroupBy::Artist => artist
            .and_then(|name| portraits.get(name).copied())
            .or_else(any_art),
        SyncDeviceGroupBy::Rule | SyncDeviceGroupBy::Track => None,
    }
}

/// Loads artist portraits when building top-level artist group rows.
fn artist_portraits(
    at: &Shown<'_>,
    by: SyncDeviceGroupBy,
    parent_id: Option<&str>,
) -> Result<HashMap<String, Id>, RpcError> {
    if by == SyncDeviceGroupBy::Artist && parent_id.is_none() {
        at.library.artist_portraits_by_name().map_err(in_library)
    } else {
        Ok(HashMap::new())
    }
}

/// The rows grouped, in the order each group is first met.
fn groups(
    rows: &[(&PlanRow, SyncDeviceTrackRow)],
    by: SyncDeviceGroupBy,
    portraits: &HashMap<String, Id>,
) -> Vec<SyncDeviceRow> {
    let mut order: Vec<String> = Vec::new();
    let mut held: BTreeMap<String, Vec<&(&PlanRow, SyncDeviceTrackRow)>> = BTreeMap::new();
    for pair in rows {
        let (group, ..) = group_of(pair.0, by);
        held.entry(group.clone())
            .or_insert_with(|| {
                order.push(group);
                Vec::new()
            })
            .push(pair);
    }
    order
        .into_iter()
        .filter_map(|group_id| {
            let rows = held.get(&group_id)?;
            let (first, _) = rows.first()?;
            let (_, title, artist) = group_of(first, by);
            let same_kind = rows.iter().all(|(row, _)| row.kind == first.kind);
            let same_reason = rows.iter().all(|(row, _)| row.reason == first.reason);
            let art_id = group_art(
                by,
                artist.as_deref(),
                first.detail.art,
                || rows.iter().find_map(|(row, _)| row.detail.art),
                portraits,
            );
            Some(SyncDeviceRow::Group(SyncDeviceGroupRow {
                group_id,
                parent_id: None,
                kind: same_kind.then_some(first.kind),
                reason: same_reason.then_some(first.reason),
                title,
                artist,
                art_id,
                tracks: rows.len() as u64,
                album_tracks: first
                    .detail
                    .album_tracks
                    .filter(|_| by == SyncDeviceGroupBy::Album && first.album.is_some()),
                bytes: rows.iter().map(|(row, _)| row.bytes).sum(),
                bytes_done: rows.iter().map(|(_, shown)| shown.bytes_done).sum(),
                state: worst(rows.iter().map(|(_, shown)| shown.state)),
            }))
        })
        .collect()
}

fn page<T>(rows: Vec<T>, offset: u64, limit: u64) -> (u64, Vec<T>) {
    let index = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    let total = rows.len() as u64;
    (
        total,
        rows.into_iter()
            .skip(index(offset))
            .take(index(limit))
            .collect(),
    )
}

/// Case-insensitive sort key for an optional display label, sorting `Some`
/// before `None`.
fn opt_text_key(text: Option<&str>) -> (bool, String) {
    match text {
        Some(text) => (false, text.to_lowercase()),
        None => (true, String::new()),
    }
}

/// Snapshot of a run's live in-memory overlay taken under `device.state()`.
struct LiveOverlay {
    run_id: Id,
    frozen: bool,
    working: Vec<SyncDeviceTrackRow>,
    settled: HashMap<Id, SettledLive>,
}

impl LiveOverlay {
    fn of(live: &crate::devices::Live) -> Self {
        Self {
            run_id: live.run,
            frozen: live.frozen,
            working: live.working.clone(),
            settled: live.settled.clone(),
        }
    }

    /// Applies any live in-window working or settled overlay onto `shown`,
    /// returning the resulting action state.
    fn apply(&self, row: &PlanRow, shown: &mut SyncDeviceTrackRow, show_paths: bool) {
        if let Some(now) = self.working.iter().find(|one| one.action_id == row.id) {
            shown.state = now.state;
            shown.bytes_done = now.bytes_done;
        } else if let Some(done) = self.settled.get(&row.id) {
            shown.state = done.state;
            shown.bytes_done = if done.state == SyncDeviceActionState::Done {
                row.bytes
            } else {
                0
            };
            if let Some((code, said)) = &done.error {
                shown.error = Some(SyncDeviceActionError {
                    code: *code,
                    detail: said.clone().filter(|_| show_paths).unwrap_or_default(),
                });
            }
        }
    }

    /// Effective action state for `row` under this overlay (matches [`Self::apply`]).
    fn state(&self, row: &PlanRow) -> SyncDeviceActionState {
        if let Some(now) = self.working.iter().find(|one| one.action_id == row.id) {
            return now.state;
        }
        if let Some(done) = self.settled.get(&row.id) {
            return done.state;
        }
        state_of(row)
    }
}

/// Stable alphabetical + disc/track ordering key for tracks on a device.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct MusicSortKey {
    artist: (bool, String),
    album: (bool, String),
    album_id: Option<[u8; 16]>,
    disc_number: u32,
    track_number: u32,
    title: (bool, String),
    appearance_id: [u8; 16],
}

fn music_sort_key(item: &SyncMusicItem) -> MusicSortKey {
    let artist = item.album_artist.as_deref().or(item.artist.as_deref());
    MusicSortKey {
        artist: opt_text_key(artist),
        album: opt_text_key(item.album.as_deref()),
        album_id: item.album_id.map(|id| *id.as_bytes()),
        disc_number: item.disc_number.unwrap_or(u32::MAX),
        track_number: item.track_number.unwrap_or(u32::MAX),
        title: opt_text_key(item.title.as_deref()),
        appearance_id: *item.appearance_id.as_bytes(),
    }
}

/// The group a music item belongs to, using the same identifiers as
/// `devices.actions`.
fn group_of_music(
    item: &SyncMusicItem,
    by: SyncDeviceGroupBy,
    claims: &HashMap<i64, Id>,
) -> (String, Option<String>, Option<String>) {
    let of = |kind: &str, id: Option<Id>| match id {
        Some(id) => format!("{kind}:{id}"),
        None => format!("{kind}:none"),
    };
    let artist = item.album_artist.clone().or_else(|| item.artist.clone());
    match by {
        SyncDeviceGroupBy::Album => (
            of("album", item.album_id),
            item.album.clone().filter(|_| item.album_id.is_some()),
            artist.filter(|_| item.album_id.is_some()),
        ),
        SyncDeviceGroupBy::Artist => (
            match &artist {
                Some(name) => format!("artist:{}", ritornel_engine::sync::group_key(name)),
                None => "artist:none".to_owned(),
            },
            artist.clone(),
            artist,
        ),
        SyncDeviceGroupBy::Rule => (
            of("rule", claims.get(&item.appearance_row).copied()),
            None,
            None,
        ),
        SyncDeviceGroupBy::Track => ("track".to_owned(), None, None),
    }
}

/// Summarizes pending `add`/`replace`/`remove` actions for a track or group.
fn summarize_pending(actions: &[&PlanRow]) -> Option<SyncDevicePendingChange> {
    let first = actions.first()?;
    let same_kind = actions.iter().all(|row| row.kind == first.kind);
    let same_reason = actions.iter().all(|row| row.reason == first.reason);
    let mut seen: HashSet<Id> = HashSet::new();
    let mut tracks: u64 = 0;
    for row in actions {
        match row.appearance {
            Some(id) if seen.insert(id) => tracks += 1,
            Some(_) => {}
            None => tracks += 1,
        }
    }
    Some(SyncDevicePendingChange {
        kind: same_kind.then_some(first.kind),
        reason: same_reason.then_some(first.reason),
        tracks,
    })
}

/// Groups music items by `by`, annotating each group with pending changes
/// matching that group (including pending adds for tracks not yet on device).
fn music_groups(
    items: &[SyncMusicItem],
    by: SyncDeviceGroupBy,
    claims: &HashMap<i64, Id>,
    rules: &[SyncDeviceRuleSpec],
    pending_rows: &[PlanRow],
    portraits: &HashMap<String, Id>,
) -> Vec<SyncDeviceMusicRow> {
    let mut held: BTreeMap<String, Vec<&SyncMusicItem>> = BTreeMap::new();
    let mut item_group: HashMap<Id, String> = HashMap::new();
    for item in items {
        let (group_id, ..) = group_of_music(item, by, claims);
        item_group.insert(item.appearance_id, group_id.clone());
        held.entry(group_id).or_default().push(item);
    }
    let mut pending_by_group: HashMap<String, Vec<&PlanRow>> = HashMap::new();
    for row in pending_rows {
        let group_id = row
            .appearance
            .and_then(|id| item_group.get(&id).cloned())
            .unwrap_or_else(|| group_of(row, by).0);
        pending_by_group.entry(group_id).or_default().push(row);
    }

    let rule_rank: HashMap<String, usize> = if by == SyncDeviceGroupBy::Rule {
        use SyncDeviceRole::{Always, InOrder};
        rules
            .iter()
            .filter(|spec| spec.role == Always)
            .chain(rules.iter().filter(|spec| spec.role == InOrder))
            .enumerate()
            .map(|(idx, spec)| (format!("rule:{}", spec.rule_id), idx))
            .collect()
    } else {
        HashMap::new()
    };

    let mut built: Vec<SyncDeviceMusicGroupRow> = held
        .into_iter()
        .filter_map(|(group_id, rows)| {
            let first = rows.first()?;
            let (_, title, artist) = group_of_music(first, by, claims);
            let pending = pending_by_group
                .get(&group_id)
                .and_then(|actions| summarize_pending(actions));
            let art_id = group_art(
                by,
                artist.as_deref(),
                first.art_id,
                || rows.iter().find_map(|item| item.art_id),
                portraits,
            );
            Some(SyncDeviceMusicGroupRow {
                group_id,
                parent_id: None,
                title,
                artist,
                art_id,
                tracks: rows.len() as u64,
                album_tracks: first
                    .album_tracks
                    .filter(|_| by == SyncDeviceGroupBy::Album && first.album_id.is_some()),
                bytes: rows.iter().map(|item| item.bytes).sum(),
                pending,
            })
        })
        .collect();

    match by {
        SyncDeviceGroupBy::Album => built.sort_by(|a, b| {
            opt_text_key(a.artist.as_deref())
                .cmp(&opt_text_key(b.artist.as_deref()))
                .then_with(|| {
                    opt_text_key(a.title.as_deref()).cmp(&opt_text_key(b.title.as_deref()))
                })
                .then_with(|| a.group_id.cmp(&b.group_id))
        }),
        SyncDeviceGroupBy::Artist => built.sort_by(|a, b| {
            opt_text_key(a.title.as_deref())
                .cmp(&opt_text_key(b.title.as_deref()))
                .then_with(|| a.group_id.cmp(&b.group_id))
        }),
        SyncDeviceGroupBy::Rule => built.sort_by(|a, b| {
            let rank = |id: &str| rule_rank.get(id).copied().unwrap_or(usize::MAX);
            rank(&a.group_id)
                .cmp(&rank(&b.group_id))
                .then_with(|| a.group_id.cmp(&b.group_id))
        }),
        SyncDeviceGroupBy::Track => {}
    }

    built.into_iter().map(SyncDeviceMusicRow::Group).collect()
}

fn limited(limit: u64) -> Result<(), RpcError> {
    if limit > MAX_SYNC_DEVICE_ROWS {
        return Err(
            invalid("limit", format!("at most {MAX_SYNC_DEVICE_ROWS} rows"))
                .with_detail("maxRows", MAX_SYNC_DEVICE_ROWS),
        );
    }
    Ok(())
}

/// A name, trimmed, after checking it.
fn name(name: &str) -> Result<String, RpcError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(invalid("name", "a device's name is 1 to 100 characters"));
    }
    Ok(name.to_owned())
}

/// Whether `key` is a short lowercase word path.
fn is_icon_key(key: &str) -> bool {
    key.len() <= MAX_ICON_KEY
        && key.split('.').all(|word| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        })
}

/// What a device does, as it was before anything kept of it was read: what it
/// was idle after is in what is then read.
struct Now {
    attached: bool,
    read: bool,
    read_state: Option<MarkerState>,
    logs_read: Option<Logs>,
    since_ms: Option<i64>,
    problem: Option<SyncDeviceProblemReason>,
    speed: Option<SyncDeviceSpeed>,
    activity: SyncDeviceActivity,
    trouble: Option<(SyncDeviceAttentionCode, i64)>,
    run: Option<SyncDeviceRun>,
    revision: u64,
}

impl Now {
    fn of(device: &Device) -> Self {
        let state = device.state();
        let speed = state.here.as_ref().and_then(Here::usb_speed);
        let attached = state.here.is_some();
        let read = state.read.as_deref().filter(|_| attached);
        Self {
            attached,
            read: read.is_some(),
            read_state: read.map(|r| r.state),
            logs_read: read.map(|r| r.logs_read),
            since_ms: state.since_ms,
            problem: state.problem,
            speed: match speed {
                Some("full") => Some(SyncDeviceSpeed::Full),
                Some("high") => Some(SyncDeviceSpeed::High),
                Some("super") => Some(SyncDeviceSpeed::Super),
                _ => None,
            },
            activity: state.activity(),
            trouble: state.trouble,
            run: state.run.as_ref().map(crate::devices::Live::wire),
            revision: state.revision(),
        }
    }
}

/// What a read of a target is shown with: the databases and what is known of
/// it while the server runs.
struct Shown<'a> {
    core: &'a Core,
    server: &'a ServerStore,
    library: &'a LibraryStore,
}

impl Shown<'_> {
    fn plan(&self, target: Id) -> Result<Option<(StoredPlan, Summary)>, RpcError> {
        let Some(plan) = self.server.sync_plan(target).map_err(stored)? else {
            return Ok(None);
        };
        // One an earlier build kept is made again.
        Ok(serde_json::from_str(&plan.summary_json)
            .ok()
            .map(|summary| (plan, summary)))
    }

    /// The target `id`, with what it does now.
    fn target(&self, id: Id) -> Result<(Now, SyncTarget), RpcError> {
        let known = self.core.synced().get(id);
        let now = match &known {
            Some(device) => Now::of(device),
            // One that is not there is not known from now on.
            None => {
                self.library
                    .sync_target(id)
                    .map_err(in_library)?
                    .ok_or_else(no_device)?;
                Now::of(&self.core.synced().known(id))
            }
        };
        let target = self
            .library
            .sync_target(id)
            .map_err(in_library)?
            .ok_or_else(no_device)?;
        Ok((now, target))
    }

    fn device(&self, id: Id) -> Result<SyncDevice, RpcError> {
        let (now, target) = self.target(id)?;
        let plan = self.plan(id)?;
        self.with_plan(&now, &target, plan.as_ref())
    }

    fn with_plan(
        &self,
        now: &Now,
        target: &SyncTarget,
        plan: Option<&(StoredPlan, Summary)>,
    ) -> Result<SyncDevice, RpcError> {
        let description = description(self.core, target);
        let last = self.library.last_sync(target.id).map_err(in_library)?;
        let attention = self.attention(now, target, plan, last);
        let connect_by_ms = self
            .library
            .device_connect_by(target.id)
            .map_err(in_library)?;
        let attached = now.attached;
        let host = attached.then(|| self.core.server_id()).or_else(|| {
            target
                .identities
                .first()
                .and_then(|identity| identity.host)
                .or_else(|| target.probe.as_ref().map(|_| self.core.server_id()))
        });
        let probe = target.probe.as_ref().filter(|_| attached);
        let family = match target.family.as_str() {
            "rockbox" => SyncDeviceFamily::Rockbox,
            "zune" => SyncDeviceFamily::Zune,
            "folder" => SyncDeviceFamily::Folder,
            other => {
                return Err(RpcError::new(
                    ErrorCode::Internal,
                    format!("unknown sync device family: {other}"),
                ));
            }
        };
        Ok(SyncDevice {
            device_id: target.id,
            kind: target.kind,
            family,
            name: target.name.clone(),
            icon: SyncDeviceIcon {
                key: target.icon_key.clone(),
                default: description.icon.to_owned(),
            },
            setup: target.setup,
            connection: SyncDeviceConnection {
                attached,
                host_server_id: host,
                since_ms: now.since_ms,
                ejected_at_ms: if attached {
                    None
                } else {
                    self.library
                        .sync_ejected_at(target.id)
                        .map_err(in_library)?
                },
                mode: probe
                    .and_then(|probe| probe.mode.as_deref())
                    .and_then(|mode| match mode {
                        "rockbox_usb" => Some(SyncDeviceMode::RockboxUsb),
                        "disk_mode" => Some(SyncDeviceMode::DiskMode),
                        "mtpz" => Some(SyncDeviceMode::Mtpz),
                        _ => None,
                    }),
                speed: now.speed,
                problem: now.problem.map(|reason| SyncDeviceProblem { reason }),
            },
            activity: now.activity,
            attention,
            to_copy_bytes: plan.map(|(_, summary)| summary.plan.figures.to_copy_bytes),
            counts: plan.map(|(_, summary)| summary.plan.counts),
            last_sync: last,
            connect_by_ms,
            device_revision: now.revision,
        })
    }

    /// What a device asks for.
    fn attention(
        &self,
        now: &Now,
        target: &SyncTarget,
        plan: Option<&(StoredPlan, Summary)>,
        last: Option<SyncDeviceLastSync>,
    ) -> SyncDeviceAttention {
        use SyncDeviceAttentionCode as Code;
        use SyncDeviceAttentionLevel::{Failed, NeedsYou, None as Nothing};
        let (mut went_wrong, mut asks, mut neutral) = (Vec::new(), Vec::new(), Vec::new());
        let item = |reason: Code, level: SyncDeviceAttentionLevel, since_ms: Option<i64>| {
            SyncDeviceAttentionReason {
                reason,
                level,
                since_ms,
            }
        };
        if target.setup == SyncDeviceSetup::Ignored {
            return SyncDeviceAttention {
                level: Nothing,
                reasons: Vec::new(),
            };
        }
        if now.run.is_none()
            && let Some(last) = last
        {
            let reason = match last.outcome {
                SyncDeviceOutcome::CutOff => Some(Code::SyncCutOff),
                SyncDeviceOutcome::FailedInPart => Some(Code::SyncFailedInPart),
                SyncDeviceOutcome::Failed => Some(Code::SyncFailed),
                SyncDeviceOutcome::Complete
                | SyncDeviceOutcome::Stopped
                | SyncDeviceOutcome::NotStarted => None,
            };
            went_wrong.extend(reason.map(|reason| item(reason, Failed, Some(last.at_ms))));
        }
        if let Some((why, since)) = now.trouble {
            if why == Code::ReplayGainUnread {
                neutral.push(item(why, Nothing, Some(since)));
            } else {
                went_wrong.push(item(why, Failed, Some(since)));
            }
        }
        if let Some(probe) = &target.probe
            && probe.logging == SyncDeviceLogging::Off
            && target.settings.read_plays
        {
            asks.push(item(Code::LoggingOff, NeedsYou, None));
        }
        if now.problem == Some(SyncDeviceProblemReason::RootUnbound) {
            asks.push(item(Code::RootUnbound, NeedsYou, None));
        }
        if now.problem == Some(SyncDeviceProblemReason::UnsupportedDriver) {
            asks.push(item(Code::UnsupportedDriver, NeedsYou, None));
        }
        if let Some((_, summary)) = plan {
            asks.extend(summary.attention.iter().cloned());
            let work = summary.plan.figures.to_copy_bytes > 0
                || summary.plan.counts.remove.tracks > 0
                || summary.plan.counts.retag.tracks > 0;
            if now.attached
                && now.run.is_none()
                && target.setup == SyncDeviceSetup::Ready
                && target.settings.on_connect == Some(SyncDeviceOnConnect::Ask)
                && work
            {
                asks.push(item(Code::AskToSync, NeedsYou, now.since_ms));
            }
        }
        if !now.attached
            && let Some(days) = target.settings.remind_after_days
            && let Some(read) = target.probe.as_ref().map(|probe| probe.read_at_ms)
        {
            let due = read.saturating_add(i64::from(days).saturating_mul(24 * 60 * 60 * 1000));
            if due <= self.core.now_ms() {
                asks.push(item(Code::Connect, NeedsYou, Some(due)));
            }
        }
        let level = if !went_wrong.is_empty() {
            Failed
        } else if !asks.is_empty() {
            NeedsYou
        } else {
            Nothing
        };
        went_wrong.extend(asks);
        went_wrong.extend(neutral);
        SyncDeviceAttention {
            level,
            reasons: went_wrong,
        }
    }

    /// Where a folder target was last bound on this machine.
    fn folder_of(&self, target: &SyncTarget) -> Result<Option<PathBuf>, RpcError> {
        match target.identities.first().and_then(|identity| identity.root) {
            Some(root) => self.server.sync_folder(target.id, root).map_err(stored),
            None => Ok(None),
        }
    }

    /// What a target holds of this machine now: a folder that is always
    /// there, or what is on one of the `volumes` there are, whether or not it
    /// was looked for since it came. Another card may be where one was.
    fn occupied_by(
        &self,
        target: &SyncTarget,
        volumes: &[Volume],
    ) -> Result<Option<PathBuf>, RpcError> {
        if !target.removable {
            return self.folder_of(target);
        }
        let found = target.identities.iter().find_map(|identity| {
            if identity.mtp.is_some() {
                return None;
            }
            let volume = volumes
                .iter()
                .find(|volume| volume.identity == identity.volume)?;
            match identity.relative_path.as_deref() {
                None | Some("") => Some(volume.root.clone()),
                Some(relative) => ObjectPath::new(relative)?.under(&volume.root),
            }
        });
        // One that is not listed may be there still, as it was found.
        Ok(found.or_else(|| {
            let device = self.core.synced().get(target.id)?;
            let state = device.state();
            Some(state.here.as_ref()?.volume()?.root.clone())
        }))
    }

    /// Where a folder is, for a session that may know.
    fn path(&self, target: &SyncTarget, show_paths: bool) -> Result<Option<String>, RpcError> {
        if !show_paths || target.kind != SyncDeviceKind::Folder {
            return Ok(None);
        }
        Ok(self
            .folder_of(target)?
            .map(|path| crate::platform::plain_path(&path).display().to_string()))
    }

    fn detail(&self, id: Id, show_paths: bool) -> Result<SyncDeviceDetail, RpcError> {
        let (now, target) = self.target(id)?;
        let target = &target;
        let plan = self.plan(id)?;
        let description = description(self.core, target);
        let sending = crate::devices::sending(self.server).map_err(stored)?;
        let plays = if description.reads_plays() {
            Some(
                self.library
                    .device_play_counts(target.id, sending)
                    .map_err(in_library)?,
            )
        } else {
            None
        };
        // What was measured is of a session that may have ended since.
        let basis = |plan: &StoredPlan| {
            if now.read {
                plan.basis
            } else {
                SyncDeviceBasis::LastSeen
            }
        };
        let sidecars = plan.as_ref().map_or(0, |(_, summary)| summary.sidecars);
        let effective_log_clock = if description.has_play_log() {
            Some(
                target
                    .settings
                    .log_clock
                    .or_else(|| target.probe.as_ref().and_then(|probe| probe.log_clock))
                    .unwrap_or(SyncDeviceLogClock::Local),
            )
        } else {
            None
        };
        let probe = match target.probe.as_ref() {
            Some(probe) => {
                let clock = match probe.device_ms.zip(probe.host_ms) {
                    Some((device_ms, host_ms)) => {
                        let skew_ms = self
                            .library
                            .device_clock_skew_ms(
                                target.id,
                                effective_log_clock.unwrap_or(SyncDeviceLogClock::Local),
                                device_ms,
                                host_ms,
                                probe.host_zone.as_deref(),
                            )
                            .map_err(in_library)?;
                        Some(SyncDeviceClock {
                            device_ms,
                            host_ms,
                            skew_ms,
                        })
                    }
                    None => None,
                };
                let mut notes: Vec<SyncDeviceProbeNote> = probe
                    .notes
                    .iter()
                    .filter_map(|note| match note.as_str() {
                        "database_manual" => Some(SyncDeviceProbeNote::DatabaseManual),
                        "sidecars_present" => Some(SyncDeviceProbeNote::SidecarsPresent),
                        _ => None,
                    })
                    .collect();
                if sidecars > 0 && !notes.contains(&SyncDeviceProbeNote::SidecarsPresent) {
                    notes.push(SyncDeviceProbeNote::SidecarsPresent);
                }
                Some(SyncDeviceProbe {
                    read_at_ms: probe.read_at_ms,
                    logging: probe.logging,
                    clock,
                    notes,
                })
            }
            None => None,
        };
        let mut settings = target.settings.clone();
        settings.log_clock = effective_log_clock;
        // When `sync_plan` is absent (consumed by a run or conflict resolution),
        // read `sync_target_cache` for steady `room.now` (`LastSeen`, without
        // stale `after`/`over_bytes`) and per-rule `wanted` amounts.
        let (room, cached_wanted) = match plan.as_ref() {
            Some((stored, summary)) => (
                Some(SyncDeviceRoom {
                    basis: basis(stored),
                    ..summary.room
                }),
                None,
            ),
            None => match self.server.sync_target_cache(target.id).map_err(stored)? {
                Some(cache) => {
                    let room = serde_json::from_str::<SyncDeviceRoom>(&cache.room_json)
                        .ok()
                        .map(|room| SyncDeviceRoom {
                            basis: SyncDeviceBasis::LastSeen,
                            after: None,
                            over_bytes: None,
                            ..room
                        });
                    let wanted =
                        serde_json::from_str::<Vec<(Id, SyncDeviceAmount)>>(&cache.wanted_json)
                            .ok();
                    (room, wanted)
                }
                None => (None, None),
            },
        };
        let wanted = plan
            .as_ref()
            .map(|(_, summary)| summary.wanted.as_slice())
            .or(cached_wanted.as_deref());
        let rules = target
            .rules
            .iter()
            .map(|spec| rule(spec, wanted, plan.as_ref().map(|(_, summary)| summary)))
            .collect();
        let requires_begin_again = target.setup == SyncDeviceSetup::New
            || now.read_state.is_some_and(MarkerState::needs_adopting);
        let log_blocks = (target.settings.read_plays || requires_begin_again)
            && now.logs_read == Some(Logs::TooLong);
        let start = SyncDeviceStart {
            can_sync: now.attached
                && now.read
                && plan.is_some()
                && target.setup != SyncDeviceSetup::Ignored
                && now.activity == SyncDeviceActivity::Idle
                && !log_blocks,
            requires_begin_again,
            requires_accept_cut: plan.as_ref().is_some_and(|(stored, _)| !stored.fits)
                && target.settings.when_full == SyncDeviceWhenFull::Ask,
        };
        Ok(SyncDeviceDetail {
            device: self.with_plan(&now, target, plan.as_ref())?,
            facts: SyncDeviceFacts {
                model: target.probe.as_ref().and_then(|probe| probe.model.clone()),
                firmware: target
                    .probe
                    .as_ref()
                    .and_then(|probe| probe.firmware.clone()),
                filesystem: target
                    .probe
                    .as_ref()
                    .and_then(|probe| probe.filesystem.clone()),
                capacity_bytes: target.capacity_bytes,
                tracks: target.tracks,
                albums: target.albums,
                path: self.path(target, show_paths)?,
                music_root: target.music_root.clone(),
            },
            capabilities: SyncDeviceCapabilities {
                plays: description.reads_plays(),
                scrobble: description.has_play_log(),
                id3v1: description.metadata_mode == MetadataMode::Embedded,
                embedded_cover: description.metadata_mode == MetadataMode::Embedded,
                removable: target.removable,
                eject: is_ejectable(target, &description),
                cover_sizes: description.cover_px,
            },
            probe,
            room,
            settings,
            rules,
            rules_revision: target.rules_revision,
            start,
            plan: plan.map(|(stored, summary)| {
                let basis = basis(&stored);
                SyncDevicePlan {
                    plan_revision: stored.revision,
                    basis,
                    ..summary.plan
                }
            }),
            run: now
                .run
                .or_else(|| target.last_run.as_ref().map(|r| ended_run(r, show_paths))),
            plays,
        })
    }
}

/// Whether `target` uses a removable mounted volume that the host can eject.
/// USB MTP players (persistent keys / MTP identities) are unplugged directly.
fn is_ejectable(target: &SyncTarget, description: &Description) -> bool {
    target.removable
        && description.key_kind == ObjectKeyKind::Path
        && target.identities.iter().all(|id| id.mtp.is_none())
}

fn rule(
    spec: &SyncDeviceRuleSpec,
    wanted: Option<&[(Id, SyncDeviceAmount)]>,
    summary: Option<&Summary>,
) -> SyncDeviceRule {
    let of = |amounts: Option<SyncDeviceAmount>| amounts.unwrap_or_default();
    SyncDeviceRule {
        spec: spec.clone(),
        amount: of(wanted.and_then(|wanted| {
            wanted
                .iter()
                .find(|(id, _)| *id == spec.rule_id)
                .map(|(_, amount)| *amount)
        })),
        cut: of(summary.and_then(|summary| {
            summary
                .plan
                .by_rule
                .iter()
                .find(|one| one.rule_id == spec.rule_id)
                .map(|one| one.cut)
        })),
    }
}

/// A run that has ended, as the contract has it.
fn ended_run(run: &SyncRun, show_paths: bool) -> SyncDeviceRun {
    let error = run.error.as_ref().map(|err| SyncDeviceRunError {
        code: err.code,
        detail: show_paths.then(|| err.detail.clone()).flatten(),
    });
    SyncDeviceRun {
        run_id: run.id,
        job_id: run.job,
        state: SyncDeviceRunState::Ended,
        steps: steps(run.begin_again, run.last_step, run.outcome),
        outcome: run.outcome,
        error,
        actions_done: run.actions_done,
        actions_total: run.actions_total,
        actions_failed: run.actions_failed,
        bytes_done: run.bytes_done,
        bytes_total: run.bytes_total,
        rate_bytes_per_sec: None,
        eta_ms: None,
        working: Vec::new(),
    }
}

impl Core {
    fn ensure_hub(&self) -> Result<(), RpcError> {
        if !self.is_hub() {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server syncs no devices: it holds no library",
            )
            .with_detail("reason", "no_devices"));
        }
        Ok(())
    }

    /// One call, on the hub: its params are read first, so that a wrong call
    /// is told so whoever answers it.
    fn on_the_hub<M: Method>(
        &self,
        stores: &Stores,
        params: Option<Value>,
        work: impl FnOnce(&Shown<'_>, M::Params) -> Result<M::Result, RpcError>,
    ) -> Result<Value, RpcError> {
        run::<M>(params, |params| {
            self.ensure_hub()?;
            Self::library(stores, |library| {
                let at = Shown {
                    core: self,
                    server: stores.server(),
                    library,
                };
                work(&at, params)
            })
        })
    }

    /// Any `devices.*` call, on the hub it is answered by.
    pub(super) fn devices_call(
        &self,
        stores: &Stores,
        session: &Session,
        method: super::DeviceMethod,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        use super::DeviceMethod;
        let show_paths = session.has(Permission::FoldersManage);
        match method {
            DeviceMethod::List => {
                self.on_the_hub::<DevicesList>(stores, params, |at, _| self.devices_list(at))
            }
            DeviceMethod::Get => self.on_the_hub::<DevicesGet>(stores, params, |at, p| {
                self.devices_get(at, p, show_paths)
            }),
            DeviceMethod::Formats => self
                .on_the_hub::<DevicesFormats>(stores, params, |at, p| self.devices_formats(at, p)),
            DeviceMethod::Actions => self.on_the_hub::<DevicesActions>(stores, params, |at, p| {
                self.devices_actions(at, &p, show_paths)
            }),
            DeviceMethod::Music => {
                self.on_the_hub::<DevicesMusic>(stores, params, |at, p| self.devices_music(at, &p))
            }
            DeviceMethod::Unmanaged => {
                self.on_the_hub::<DevicesUnmanaged>(stores, params, |at, p| {
                    self.devices_unmanaged(at, p)
                })
            }
            DeviceMethod::Plays => {
                self.on_the_hub::<DevicesPlays>(stores, params, |at, p| self.devices_plays(at, p))
            }
            DeviceMethod::Set => self.on_the_hub::<DevicesSet>(stores, params, |at, p| {
                self.devices_set(at, session, &p)
            }),
            DeviceMethod::AddFolder => {
                // Before the library, as `sources.add` takes the two: one
                // folder is registered at a time, for a device or as a
                // source, and what it is checked against stays so until it
                // is recorded.
                let registering = lock(&stores.registering);
                let _both = self.backups().map(Backups::writing_both);
                self.on_the_hub::<DevicesAddFolder>(stores, params, |at, p| {
                    self.devices_add_folder(at, &registering, session, &p)
                })
            }
            DeviceMethod::Resolve => self.on_the_hub::<DevicesResolve>(stores, params, |at, p| {
                self.devices_resolve(at, session, &p)
            }),
            DeviceMethod::Sync => self.on_the_hub::<DevicesSync>(stores, params, |at, p| {
                self.devices_sync(at, stores, session, p, show_paths)
            }),
            DeviceMethod::Eject => run::<DevicesEject>(params, |p| self.devices_eject(stores, p)),
            DeviceMethod::Forget => {
                let both = self.backups().map(Backups::writing_both);
                self.on_the_hub::<DevicesForget>(stores, params, |at, p| {
                    self.devices_forget(at, both, session, p)
                })
            }
        }
    }

    fn target(&self, at: &Shown<'_>, id: Id) -> Result<SyncTarget, RpcError> {
        at.library
            .sync_target(id)
            .map_err(in_library)?
            .ok_or_else(no_device)
    }

    fn devices_list(&self, at: &Shown<'_>) -> Result<SyncDevicesList, RpcError> {
        let devices = at
            .library
            .sync_targets()
            .map_err(in_library)?
            .iter()
            .map(|target| at.device(target.id))
            .collect::<Result<_, _>>()?;
        Ok(SyncDevicesList { devices })
    }

    fn devices_get(
        &self,
        at: &Shown<'_>,
        params: SyncDeviceParams,
        show_paths: bool,
    ) -> Result<SyncDeviceDetail, RpcError> {
        at.detail(params.device_id, show_paths)
    }

    fn devices_formats(
        &self,
        at: &Shown<'_>,
        params: SyncDeviceParams,
    ) -> Result<SyncDeviceFormats, RpcError> {
        let target = self.target(at, params.device_id)?;
        let device = self.synced().known(target.id);
        Ok(SyncDeviceFormats {
            formats: crate::devices::format_offers(self, at.server, at.library, &device)
                .map_err(no_plan)?,
        })
    }

    fn devices_actions(
        &self,
        at: &Shown<'_>,
        params: &SyncDeviceActionsParams,
        show_paths: bool,
    ) -> Result<SyncDeviceActions, RpcError> {
        limited(params.limit)?;
        let target = self.target(at, params.device_id)?;
        let mut overlay = None;
        let rows = match (params.plan_revision, params.run_id) {
            (Some(plan), None) => at
                .server
                .sync_plan_rows(target.id, plan)
                .map_err(stored)?
                .ok_or_else(plan_stale)?,
            (None, Some(run)) => {
                let expired = || {
                    RpcError::new(
                        ErrorCode::NotFound,
                        "a later run's rows have taken their place",
                    )
                    .with_detail("reason", "actions_expired")
                };
                at.library
                    .sync_run(target.id, run)
                    .map_err(in_library)?
                    .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "there is no such run"))?;
                if let Some(live) = &self.synced().known(target.id).state().run
                    && live.run == run
                {
                    overlay = Some(LiveOverlay::of(live));
                }
                at.library
                    .sync_run_rows(run)
                    .map_err(in_library)?
                    .ok_or_else(expired)?
            }
            _ => {
                return Err(invalid(
                    "planRevision",
                    "give exactly one of planRevision and runId",
                ));
            }
        };
        let shown: Vec<(&PlanRow, SyncDeviceTrackRow)> = rows
            .iter()
            .map(|row| {
                let mut shown = track_row(row, show_paths);
                if let Some(overlay) = overlay.as_ref() {
                    overlay.apply(row, &mut shown, show_paths);
                }
                (row, shown)
            })
            .filter(|(row, shown)| {
                params.kind.is_none_or(|kind| row.kind == kind)
                    && params.state.is_none_or(|state| shown.state == state)
                    && (!params.exclude_done || shown.state != SyncDeviceActionState::Done)
                    && params.rule_id.is_none_or(|rule| row.rule == Some(rule))
            })
            .collect();
        let by = params.group_by.unwrap_or(SyncDeviceGroupBy::Track);
        let portraits = artist_portraits(at, by, params.parent_id.as_deref())?;
        let found: Vec<SyncDeviceRow> = match (&params.parent_id, by) {
            (None, SyncDeviceGroupBy::Track) => shown
                .into_iter()
                .map(|(_, row)| SyncDeviceRow::Track(Box::new(row)))
                .collect(),
            (None, by) => groups(&shown, by, &portraits),
            (Some(parent), by) => shown
                .into_iter()
                .filter(|(row, _)| group_of(row, by).0 == *parent)
                .map(|(_, mut row)| {
                    row.parent_id = Some(parent.clone());
                    SyncDeviceRow::Track(Box::new(row))
                })
                .collect(),
        };
        let (total, rows) = page(found, params.offset, params.limit);
        Ok(SyncDeviceActions {
            total,
            offset: params.offset,
            rows,
        })
    }

    fn devices_music(
        &self,
        at: &Shown<'_>,
        params: &SyncDeviceMusicParams,
    ) -> Result<SyncDeviceMusic, RpcError> {
        limited(params.limit)?;
        let by = params.group_by.unwrap_or(SyncDeviceGroupBy::Track);
        if params.parent_id.is_some() && by == SyncDeviceGroupBy::Track {
            return Err(invalid("parentId", "parentId requires groupBy"));
        }
        let target = self.target(at, params.device_id)?;
        let (device_revision, overlay) = {
            let device = self.synced().known(target.id);
            let state = device.state();
            (state.revision(), state.run.as_ref().map(LiveOverlay::of))
        };
        let with_album_counts = by == SyncDeviceGroupBy::Album && params.parent_id.is_none();
        let mut items = at
            .library
            .sync_music(target.id, with_album_counts)
            .map_err(in_library)?;
        if items.is_empty() {
            return Ok(SyncDeviceMusic {
                device_revision,
                total: 0,
                offset: params.offset,
                rows: Vec::new(),
            });
        }
        items.sort_by_cached_key(music_sort_key);

        let pending_rows = self.pending_for_music(at, overlay.as_ref(), target.id)?;
        let claims = if by == SyncDeviceGroupBy::Rule {
            at.library.sync_rule_claims(target.id).map_err(in_library)?
        } else {
            HashMap::new()
        };

        let mut pending_by_track: HashMap<Id, Vec<&PlanRow>> = HashMap::new();
        for row in &pending_rows {
            if let Some(appearance) = row.appearance {
                pending_by_track.entry(appearance).or_default().push(row);
            }
        }
        let to_track = |item: &SyncMusicItem, parent_id: Option<String>| {
            let pending = pending_by_track
                .get(&item.appearance_id)
                .and_then(|rows| summarize_pending(rows));
            SyncDeviceMusicRow::Track(Box::new(SyncDeviceMusicTrackRow {
                appearance_id: item.appearance_id,
                parent_id,
                title: item.title.clone(),
                artist: item.artist.clone().or_else(|| item.album_artist.clone()),
                album: item.album.clone(),
                art_id: item.art_id,
                disc_number: item.disc_number,
                track_number: item.track_number,
                bytes: item.bytes,
                written_at_ms: item.written_at_ms,
                pending,
            }))
        };

        let portraits = artist_portraits(at, by, params.parent_id.as_deref())?;
        let found: Vec<SyncDeviceMusicRow> = match (&params.parent_id, by) {
            (None, SyncDeviceGroupBy::Track) => {
                items.iter().map(|item| to_track(item, None)).collect()
            }
            (None, by) => music_groups(
                &items,
                by,
                &claims,
                &target.rules,
                &pending_rows,
                &portraits,
            ),
            (Some(parent), by) => items
                .iter()
                .filter(|item| group_of_music(item, by, &claims).0 == *parent)
                .map(|item| to_track(item, Some(parent.clone())))
                .collect(),
        };
        let (total, rows) = page(found, params.offset, params.limit);
        Ok(SyncDeviceMusic {
            device_revision,
            total,
            offset: params.offset,
            rows,
        })
    }

    /// Pending `add`, `replace` or `remove` actions from the frozen run under
    /// way, or from the current plan when no frozen run is under way.
    fn pending_for_music(
        &self,
        at: &Shown<'_>,
        overlay: Option<&LiveOverlay>,
        target: Id,
    ) -> Result<Vec<PlanRow>, RpcError> {
        let is_change = |kind: SyncDeviceActionKind| {
            matches!(
                kind,
                SyncDeviceActionKind::Add
                    | SyncDeviceActionKind::Replace
                    | SyncDeviceActionKind::Retag
                    | SyncDeviceActionKind::Remove
            )
        };
        if let Some(live) = overlay.filter(|live| live.frozen) {
            match at.library.sync_run_rows(live.run_id) {
                Ok(Some(rows)) => {
                    return Ok(rows
                        .into_iter()
                        .filter(|row| {
                            is_change(row.kind)
                                && matches!(
                                    live.state(row),
                                    SyncDeviceActionState::Waiting
                                        | SyncDeviceActionState::Preparing
                                        | SyncDeviceActionState::Copying
                                        | SyncDeviceActionState::Verifying
                                )
                        })
                        .collect());
                }
                Ok(None) | Err(ritornel_engine::Error::NotFound(_)) => {}
                Err(error) => return Err(in_library(error)),
            }
        }
        let Some((plan, _)) = at.plan(target)? else {
            return Ok(Vec::new());
        };
        let rows = at
            .server
            .sync_plan_rows(target, plan.revision)
            .map_err(stored)?
            .unwrap_or_default();
        Ok(rows.into_iter().filter(|row| is_change(row.kind)).collect())
    }

    fn devices_unmanaged(
        &self,
        at: &Shown<'_>,
        params: SyncDevicePageParams,
    ) -> Result<SyncDeviceUnmanaged, RpcError> {
        limited(params.limit)?;
        let target = self.target(at, params.device_id)?;
        let (total, files) = if target.setup == SyncDeviceSetup::Ready {
            at.library
                .sync_unmanaged(target.id, params.offset, params.limit)
                .map_err(in_library)?
        } else {
            // Nothing is kept of a device that is not set up: what is on it
            // is as it was just read.
            let read = self.synced().known(target.id).state().read.clone();
            let files = read
                .iter()
                .flat_map(|read| &read.seen.objects)
                .map(|object| SyncDeviceUnmanagedFile {
                    path: object.path.clone(),
                    bytes: object.bytes,
                    modified_ms: object.modified_ms,
                })
                .collect();
            page(files, params.offset, params.limit)
        };
        Ok(SyncDeviceUnmanaged {
            total,
            offset: params.offset,
            files,
        })
    }

    fn devices_plays(
        &self,
        at: &Shown<'_>,
        params: SyncDevicePageParams,
    ) -> Result<SyncDevicePlays, RpcError> {
        limited(params.limit)?;
        let target = self.target(at, params.device_id)?;
        let sending = crate::devices::sending(at.server).map_err(stored)?;
        let (total, plays) = at
            .library
            .device_plays(target.id, sending, params.offset, params.limit)
            .map_err(in_library)?;
        Ok(SyncDevicePlays {
            total,
            offset: params.offset,
            plays,
        })
    }

    /// What a command that changed a device answers, as the device then is.
    fn changed_device(
        &self,
        at: &Shown<'_>,
        command: Id,
        rev: Option<i64>,
        target: Id,
    ) -> Result<SyncDeviceUpdated, RpcError> {
        Ok(SyncDeviceUpdated {
            receipt: receipt(command, ReceiptStatus::Done, rev.map(revision)),
            device: at.device(target)?,
        })
    }

    /// Works out again what a sync would do, once nothing is done with the
    /// device. What cannot be yet is said of it.
    fn replan_device(&self, at: &Shown<'_>, device: &Device) {
        {
            let mut state = device.state();
            if state.activity() != SyncDeviceActivity::Idle {
                state.unplanned = true;
                return;
            }
        }
        if let Err(failed) = crate::devices::replan(self, at.server, at.library, device) {
            warn!(device = %device.id, error = %failed, "a sync could not be planned");
        }
    }

    fn devices_set(
        &self,
        at: &Shown<'_>,
        session: &Session,
        params: &SetSyncDeviceParams,
    ) -> Result<SyncDeviceUpdated, RpcError> {
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<DevicesSet>(params)?,
        };
        if let Some(written) = at.library.replay(&command).map_err(in_library)? {
            return self.changed_device(at, command.id, Some(written.revision), params.device_id);
        }
        let target = self.target(at, params.device_id)?;
        let device = self.synced().known(target.id);
        let changes = self.changes(at, &target, params)?;
        if changes == TargetChanges::default() && params.ignored.is_none() {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "nothing is to be changed",
            ));
        }
        if (changes.setup.is_some() || changes.read_plays == Some(true))
            && device.state().run.is_some()
        {
            return Err(busy());
        }
        let written = at
            .library
            .change_sync_target(
                WriteRequest {
                    method: DevicesSet::NAME,
                    command: Some(command),
                    client: session.client(),
                },
                target.id,
                changes.clone(),
            )
            .map_err(in_library)?;
        let mut kinds = vec![SyncDeviceChange::Settings];
        if changes.rules.is_some() {
            kinds.push(SyncDeviceChange::Music);
        }
        if changes.log_clock.is_some()
            || changes.scrobble_plays.is_some()
            || changes.read_plays.is_some()
            || changes.setup.is_some()
        {
            kinds.push(SyncDeviceChange::Plays);
        }
        self.synced().changed(&device, &kinds);
        if changes.log_clock.is_some()
            || changes.scrobble_plays == Some(true)
            || changes.read_plays == Some(true)
            || changes.setup == Some(SyncDeviceSetup::Ready)
        {
            self.wake_scrobbler();
        }
        let mut comes_again = false;
        if changes.setup.is_some() {
            // It is looked at as if it had just come, and is read and planned
            // for then.
            let mut state = device.state();
            if state.activity() == SyncDeviceActivity::Idle {
                comes_again = state.here.take().is_some();
                state.read = None;
            }
            drop(state);
            self.look_at_devices();
        }
        if !comes_again && changes.setup != Some(SyncDeviceSetup::Ignored) {
            self.replan_device(at, &device);
        }
        self.changed_device(at, command.id, Some(written.revision), target.id)
    }

    /// What `devices.set` changes, checked against the device.
    fn changes(
        &self,
        at: &Shown<'_>,
        target: &SyncTarget,
        params: &SetSyncDeviceParams,
    ) -> Result<TargetChanges, RpcError> {
        let folder = target.kind == SyncDeviceKind::Folder;
        let mut changes = TargetChanges {
            id3v1: params.id3v1,
            reserve_bytes: params.reserve_bytes.into_change(),
            when_full: params.when_full,
            ..TargetChanges::default()
        };
        changes.name = params.name.as_deref().map(name).transpose()?;
        if let Some(icon) = params.icon_key.as_change() {
            if icon.is_some_and(|key| !is_icon_key(key)) {
                return Err(invalid("iconKey", "an icon's key is a lowercase word path"));
            }
            changes.icon_key = Some(icon.cloned());
        }
        if let Some(ignored) = params.ignored {
            let was = target.setup == SyncDeviceSetup::Ignored;
            if ignored != was {
                changes.setup = Some(match (ignored, target.epoch) {
                    (true, _) => SyncDeviceSetup::Ignored,
                    (false, Some(_)) => SyncDeviceSetup::Ready,
                    (false, None) => SyncDeviceSetup::New,
                });
            }
        }
        let mut described = target.clone();
        if let Some(purpose) = params.folder_purpose {
            if !folder {
                return Err(invalid("folderPurpose", "only a folder has a purpose"));
            }
            changes.purpose = Some(purpose);
            described.settings.folder_purpose = Some(purpose);
            let defaults = purpose_defaults(purpose);
            changes.format = Some(defaults.format);
            changes.cover_px = Some(Some(defaults.cover_px));
        }
        let known = crate::devices::known_description(self, &described);
        let family_edit = params.format.is_some()
            || params.id3v1.is_some()
            || !params.cover_px.is_omit()
            || params.read_plays.is_some()
            || params.scrobble_plays.is_some()
            || params.log_clock.is_some();
        if family_edit && known.is_none() {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server does not know this device family's capabilities",
            ));
        }
        let description = known.unwrap_or_else(|| description(self, &described));
        if params.id3v1 == Some(true) && description.metadata_mode == MetadataMode::OutOfBand {
            return Err(invalid(
                "id3v1",
                "the device stores track metadata outside the audio file",
            ));
        }
        if let Some(format) = params.format {
            changes.format = Some(format);
        }
        if let Some(format) = &changes.format {
            Policy::of(format, &description.plays)
                .map_err(|bad| invalid("format", bad.to_string()))?;
        }
        if let Some(px) = params.cover_px.into_change() {
            if px.is_some_and(|px| !description.cover_px.contains(&px)) {
                return Err(invalid(
                    "coverPx",
                    "the device offers no picture of that size",
                ));
            }
            changes.cover_px = Some(px);
        }
        if let Some(limit) = params.limit_bytes.into_change() {
            if target.removable {
                return Err(invalid(
                    "limitBytes",
                    "only an always-present folder has a cap",
                ));
            }
            if limit == Some(0) {
                return Err(invalid("limitBytes", "a cap is at least one byte"));
            }
            changes.limit_bytes = Some(limit);
        }
        if let Some(on_connect) = params.on_connect {
            if !target.removable {
                return Err(invalid("onConnect", "the device is always attached"));
            }
            changes.on_connect = Some(on_connect);
        }
        if let Some(on_change) = params.on_library_change {
            if target.removable {
                return Err(invalid(
                    "onLibraryChange",
                    "only an always-present folder is synced when the library changes",
                ));
            }
            changes.on_library_change = Some(on_change);
        }
        if params.read_plays == Some(true) && !description.reads_plays() {
            return Err(invalid("readPlays", "the device has no plays to read"));
        }
        if params.scrobble_plays == Some(true) && !description.has_play_log() {
            return Err(invalid(
                "scrobblePlays",
                "the device has no timestamped plays to scrobble",
            ));
        }
        changes.read_plays = params.read_plays;
        changes.scrobble_plays = params.scrobble_plays;
        if let Some(clock) = params.log_clock {
            if !description.has_play_log() {
                return Err(invalid("logClock", "the device has no play log"));
            }
            changes.log_clock = Some(clock);
        }
        if let Some(days) = params.remind_after_days.into_change() {
            if days == Some(0) {
                return Err(invalid("remindAfterDays", "it is at least one day"));
            }
            changes.remind_after_days = Some(days);
        }
        if let Some(rules) = &params.rules {
            check_rules(at.library, rules)?;
            changes.rules = Some(rules.clone());
        }
        if let Some(expected) = params.expected_rules_revision {
            if params.rules.is_none() {
                return Err(invalid(
                    "expectedRulesRevision",
                    "expectedRulesRevision only applies when updating rules",
                ));
            }
            changes.expected_rules_revision = Some(expected);
        }
        Ok(changes)
    }

    fn devices_add_folder(
        &self,
        at: &Shown<'_>,
        _registering: &MutexGuard<'_, ()>,
        session: &Session,
        params: &AddSyncFolderParams,
    ) -> Result<SyncDeviceUpdated, RpcError> {
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<DevicesAddFolder>(params)?,
        };
        let given = |json: &str| {
            json.parse::<Id>()
                .map_err(|_| RpcError::new(ErrorCode::Internal, "a stored result is no ID"))
        };
        if let Some(written) = at.library.replay(&command).map_err(in_library)? {
            let id = given(&written.result_json)?;
            return self.changed_device(at, command.id, Some(written.revision), id);
        }
        let name = name(&params.name)?;
        let targets = at.library.sync_targets().map_err(in_library)?;
        let of_marker = |token: Token| {
            targets
                .iter()
                .find(|target| *target.id.as_bytes() == token.0)
        };
        let mut places = Vec::new();
        for target in targets.iter() {
            if target.kind == SyncDeviceKind::Folder
                && let Some(path) = at.folder_of(target)?
            {
                places.push((target.id, path));
            }
        }
        let place = |target: &SyncTarget| {
            let (_, path) = places.iter().find(|(id, _)| *id == target.id)?;
            Some(path.clone())
        };
        let volumes = self.synced().volumes();
        let mut folders = Vec::new();
        for target in &targets {
            if let Some(path) = at.occupied_by(target, &volumes)? {
                folders.push((target, path));
            }
        }
        let others = |kind: SyncDeviceKind| -> Vec<PathBuf> {
            folders
                .iter()
                .filter(|(target, _)| target.kind == kind)
                .map(|(_, path)| path.clone())
                .collect()
        };
        let library_roots: Vec<PathBuf> = at
            .server
            .roots()
            .map_err(stored)?
            .into_iter()
            .map(|(_, path)| PathBuf::from(path))
            .collect();
        let refused = |refused: FolderRefused| invalid("path", refused.to_string());
        let overlaps = Overlaps {
            library_roots: &library_roots,
            data_dir: self.data_dir(),
            targets: &others(SyncDeviceKind::Folder),
        };
        let path = check_folder(std::path::Path::new(&params.path), &overlaps, |token| {
            of_marker(token).and_then(place)
        })
        .map_err(refused)?;
        let on_a_player = others(SyncDeviceKind::Player)
            .iter()
            .any(|player| folders_overlap(&path, player));
        let known = marker_of(&path).and_then(of_marker);
        if on_a_player || known.is_some_and(|known| known.kind == SyncDeviceKind::Player) {
            return Err(refused(FolderRefused::AnotherTarget));
        }
        let taken = folders.iter().any(|(target, there)| {
            known.is_none_or(|known| known.id != target.id)
                && std::fs::canonicalize(there).is_ok_and(|there| there == path)
        });
        if taken {
            return Err(
                RpcError::new(ErrorCode::Conflict, "the folder is a device already")
                    .with_detail("reason", "folder_taken"),
            );
        }
        let held = known.map(|known| self.synced().known(known.id));
        if let Some(held) = &held
            && !self.synced().claim(held, SyncDeviceActivity::Reading)
        {
            return Err(busy());
        }
        let request = WriteRequest {
            method: DevicesAddFolder::NAME,
            command: Some(command),
            client: session.client(),
        };
        let root = match known.and_then(|target| target.identities.first()?.root) {
            Some(root) => Ok(root),
            None => self.new_token().map_err(stored),
        };
        let written = root.and_then(|root| {
            let identity = self.identity_of(&path, root, &volumes);
            // A browsable volume already has a relative path. Check the rest
            // before recording a folder on a hidden removable volume as fixed.
            if identity.relative_path.is_none() && self.synced().is_hidden_removable(&path) {
                return Err(invalid(
                    "path",
                    "the folder is on a removable volume that Finder hides",
                ));
            }
            register_folder(at, request, known, name, &path, params.purpose, identity)
        });
        if let Some(held) = held {
            self.device_idle(&held);
        }
        let written = written?;
        let id = given(&written.result_json)?;
        let device = self.synced().known(id);
        self.synced().changed(
            &device,
            &[SyncDeviceChange::State, SyncDeviceChange::Settings],
        );
        self.look_at_devices();
        self.changed_device(at, command.id, Some(written.revision), id)
    }

    /// Checks that a new music source is separate from every device folder.
    pub(super) fn check_source_folder(
        &self,
        server: &ServerStore,
        library: &LibraryStore,
        folder: &std::path::Path,
    ) -> Result<(), RpcError> {
        let at = Shown {
            core: self,
            server,
            library,
        };
        let volumes = self.synced().volumes();
        for target in library.sync_targets().map_err(in_library)? {
            if let Some(path) = at.occupied_by(&target, &volumes)?
                && folders_overlap(folder, &path)
            {
                return Err(invalid(
                    "path",
                    "This folder overlaps a device the library is synced to. Choose a separate music folder.",
                ));
            }
        }
        Ok(())
    }

    /// How a folder is known again: by its volume and its place on it, where
    /// that can be taken away, and otherwise by this server.
    fn identity_of(
        &self,
        path: &std::path::Path,
        root: Token,
        volumes: &[Volume],
    ) -> TargetIdentity {
        let on = volumes
            .iter()
            .filter(|volume| {
                volume.removable
                    && volume.identity.serial.is_some()
                    && volume.identity.bytes.is_some()
            })
            .filter_map(|volume| {
                let mounted = std::fs::canonicalize(&volume.root).ok()?;
                let relative = path.strip_prefix(&mounted).ok()?;
                let parts: Option<Vec<&str>> = relative
                    .components()
                    .map(|part| part.as_os_str().to_str())
                    .collect();
                Some((
                    mounted.components().count(),
                    volume.identity.clone(),
                    parts?.join("/"),
                ))
            })
            .max_by_key(|(depth, ..)| *depth);
        match on {
            Some((_, volume, relative)) => TargetIdentity {
                volume,
                mtp: None,
                host: None,
                root: Some(root),
                relative_path: Some(relative),
            },
            None => TargetIdentity {
                volume: ritornel_device::VolumeIdentity::default(),
                mtp: None,
                host: Some(self.server_id()),
                root: Some(root),
                relative_path: None,
            },
        }
    }

    fn devices_resolve(
        &self,
        at: &Shown<'_>,
        session: &Session,
        params: &ResolveSyncDeviceParams,
    ) -> Result<SyncDeviceUpdated, RpcError> {
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<DevicesResolve>(params)?,
        };
        if let Some(written) = at.library.replay(&command).map_err(in_library)? {
            return self.changed_device(at, command.id, Some(written.revision), params.device_id);
        }
        if at.server.device_command_done(&command).map_err(stored)? {
            return self.changed_device(at, command.id, None, params.device_id);
        }
        let target = self.target(at, params.device_id)?;
        let device = self.synced().known(target.id);
        if device.state().run.is_some() {
            return Err(busy());
        }
        if params.choices.is_empty() == params.all.is_none() {
            return Err(invalid("choices", "give either choices or all"));
        }
        let library_revision = {
            // Serialize conflict resolution against concurrent `make_plan` and
            // `for_run` for this device, dropping the guard before `replan_device`.
            let _planning = device.planning();
            match at.server.choose_sync(
                at.library,
                WriteRequest {
                    method: DevicesResolve::NAME,
                    command: Some(command),
                    client: session.client(),
                },
                target.id,
                params.plan_revision,
                params.all,
                &params.choices,
            ) {
                Ok(rev) => rev,
                Err(ChooseSyncError::PlanStale) => return Err(plan_stale()),
                Err(ChooseSyncError::NotFound) => {
                    return Err(RpcError::new(
                        ErrorCode::NotFound,
                        "there is no such conflict",
                    ));
                }
                Err(ChooseSyncError::Signature(action_id)) => {
                    return Err(RpcError::new(
                        ErrorCode::Conflict,
                        "the device's file is not the one that was shown",
                    )
                    .with_detail("reason", "signature")
                    .with_detail("actionId", action_id.to_string()));
                }
                Err(ChooseSyncError::Engine(error)) => {
                    drop(_planning);
                    // `choose_sync` cleared the reserved preview before attempting
                    // the database write; replan so a transient failure never
                    // leaves the device without a plan for the client's retry.
                    self.replan_device(at, &device);
                    return Err(stored(error));
                }
            }
        };
        self.replan_device(at, &device);
        self.changed_device(at, command.id, library_revision, target.id)
    }

    fn devices_sync(
        &self,
        at: &Shown<'_>,
        stores: &Stores,
        session: &Session,
        params: SyncDeviceSyncParams,
        show_paths: bool,
    ) -> Result<SyncDeviceStarted, RpcError> {
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<DevicesSync>(&params)?,
        };
        let started = |job: &ritornel_engine::Job| SyncDeviceStarted {
            receipt: receipt(command.id, ReceiptStatus::Accepted, None),
            run_id: crate::devices::run_of(job.public_id),
            job: super::calls::job_for(job, show_paths),
        };
        if let Some(job) = at.server.job_of_command(command).map_err(stored)? {
            return Ok(started(&job));
        }
        let target = self.target(at, params.device_id)?;
        if target.setup == SyncDeviceSetup::Ignored {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "the device is ignored: say that it is wanted first",
            )
            .with_detail("reason", "ignored"));
        }
        let device = self.synced().known(target.id);
        let boot = self.synced().boot().ok_or_else(not_attached)?;
        // Held from here on: whatever is checked stays so until it begins.
        if !self.synced().claim(&device, SyncDeviceActivity::Syncing) {
            return Err(busy());
        }
        let checked = self.may_sync(at, &target, &device, params);
        if let Err(refused) = checked {
            self.device_idle(&device);
            return Err(refused);
        }
        let (job, _) = crate::devices::start_job(
            self,
            stores,
            &device,
            command,
            RunParams {
                device_id: target.id,
                plan_revision: params.plan_revision,
                begin_again: params.begin_again,
                accept_cut: params.accept_cut,
                skip_retags: params.skip_retags,
                boot,
            },
            session.public_id(),
        )
        .map_err(|failed| match failed {
            // Its end could not be saved: nothing is done with the device,
            // and that run is no one's.
            ritornel_engine::Error::JobUnderWay => busy(),
            failed => stored(failed),
        })?;
        Ok(started(&job))
    }

    /// Whether a sync of a device may begin as it was asked for. The run
    /// checks each again, on what it reads.
    fn may_sync(
        &self,
        at: &Shown<'_>,
        target: &SyncTarget,
        device: &Device,
        params: SyncDeviceSyncParams,
    ) -> Result<(), RpcError> {
        let read = {
            let state = device.state();
            if state.here.is_none() {
                return Err(not_attached());
            }
            state.read.clone()
        };
        let read = read.ok_or_else(|| {
            RpcError::new(ErrorCode::Unavailable, "the device has not been read")
                .with_detail("reason", "not_read")
        })?;
        let set_up = target.setup == SyncDeviceSetup::Ready;
        let needs_logs = target.settings.read_plays || !set_up || read.state.needs_adopting();
        if needs_logs && read.logs_read == Logs::TooLong {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "a log of the device is too long to be read, and its plays would be lost: move \
                 it away, or say that its plays are not read",
            )
            .with_detail("reason", "log_too_long"));
        }
        let plan = at
            .server
            .sync_plan(target.id)
            .map_err(stored)?
            .filter(|plan| plan.revision == params.plan_revision)
            .ok_or_else(plan_stale)?;
        check_adopt(params.begin_again, set_up, read.state)
            .map_err(|bad| invalid("beginAgain", bad.to_string()))?;
        if !plan.fits && target.settings.when_full == SyncDeviceWhenFull::Ask && !params.accept_cut
        {
            return Err(invalid(
                "acceptCut",
                "what is wanted does not fit: agree to the cut",
            ));
        }
        Ok(())
    }

    fn devices_eject(
        &self,
        stores: &Stores,
        params: SyncDeviceCommandParams,
    ) -> Result<SyncDeviceDone, RpcError> {
        self.ensure_hub()?;
        let server = stores.server();
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<DevicesEject>(&params)?,
        };
        let done = SyncDeviceDone {
            receipt: receipt(command.id, ReceiptStatus::Done, None),
        };
        // What an eject came to, where it is known to be over.
        let over = |came_to: &Eject| match came_to {
            Eject::Done => Some(Ok(done)),
            Eject::Refused => Some(Err(attached_again())),
            Eject::Begun { .. } => None,
        };
        // Hold `Backups::writing_both` (and `stores.library`) only around the
        // paired `Done` + `ejected_at_ms` write, never across the slow OS
        // eject call (`eject_claimed`), preserving `writing_both` -> library
        // lock ordering.
        let end_eject_guarded =
            |came_to: Option<Eject>, stamp_at: Option<i64>| -> Result<Option<Eject>, RpcError> {
                let _both = if matches!(came_to, Some(Eject::Done)) && stamp_at.is_some() {
                    self.backups().map(Backups::writing_both)
                } else {
                    None
                };
                Self::library(stores, |library| {
                    server
                        .end_eject(library, command, came_to, stamp_at)
                        .map_err(stored)
                })
            };
        let refuse = |fallback: fn() -> RpcError| -> Result<SyncDeviceDone, RpcError> {
            let held = end_eject_guarded(Some(Eject::Refused), None)?;
            held.as_ref()
                .and_then(over)
                .unwrap_or_else(|| Err(fallback()))
        };
        if let Some(over) = server
            .eject(&command)
            .map_err(stored)?
            .as_ref()
            .and_then(over)
        {
            return over;
        }
        let target = Self::library(stores, |library| {
            library
                .sync_target(params.device_id)
                .map_err(in_library)?
                .ok_or_else(no_device)
        })?;
        let device = self.synced().known(target.id);
        if !target.removable {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "the device is always attached, and cannot be ejected",
            )
            .with_detail("reason", "not_removable"));
        }
        let description = description(self, &target);
        if !is_ejectable(&target, &description) {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "the device does not use a mounted volume and cannot be ejected",
            )
            .with_detail("reason", "not_ejectable"));
        }
        let boot = self.synced().boot().ok_or_else(not_attached)?;
        let Some(claimed) = self.claim_device(&device, SyncDeviceActivity::Ejecting) else {
            // A cut-short eject from an older boot or an earlier arrival in
            // this boot cannot be in flight here; refuse it now so a later
            // unplug cannot turn `Begun` into `Done`. `at_arrival < arrival`
            // avoids racing an eject started on a newer arrival after `state`
            // is read.
            let (here, arrival) = {
                let state = device.state();
                (state.here.is_some(), state.arrivals)
            };
            if here
                && let Some(Eject::Begun {
                    boot: in_boot,
                    arrival: at_arrival,
                    ..
                }) = server.eject(&command).map_err(stored)?
                && (in_boot != boot || at_arrival < arrival)
            {
                return refuse(busy);
            }
            return Err(busy());
        };
        // Re-read the receipt while the device is claimed so no concurrent
        // eject on it can be in flight between `begin_eject` and `end_eject`.
        let before = server.eject(&command).map_err(stored)?;
        if let Some(over) = before.as_ref().and_then(over) {
            return over;
        }
        let (here, looked, arrival) = {
            let state = device.state();
            (state.here.clone(), state.looked, state.arrivals)
        };
        let Some(here) = here else {
            // Begun before, and cut short before it was known to be over:
            // where the device has been looked for and is away, it was
            // ejected. Any device that reattached or was forgotten since
            // `Begun` has already been pruned from `Begun.devices`, so only
            // devices continuously absent since the eject are stamped.
            if let Some(Eject::Begun { at_ms, .. }) = &before
                && looked
            {
                let stamp_at = (*at_ms > 0).then_some(*at_ms);
                let held = end_eject_guarded(Some(Eject::Done), stamp_at)?;
                return held
                    .as_ref()
                    .and_then(over)
                    .unwrap_or_else(|| Err(not_attached()));
            }
            return Err(not_attached());
        };
        // A cut-short eject retried against a newer boot or arrival is refused
        // before asking for the disk, so a busy sibling cannot leave `Begun`
        // open to become `Done` if the device is later unplugged.
        if let Some(Eject::Begun {
            boot: in_boot,
            arrival: at_arrival,
            ..
        }) = before
            && (in_boot, at_arrival) != (boot, arrival)
        {
            return refuse(attached_again);
        }
        // It goes with every other device on its disk, so that nothing is
        // done with any of them. Its claim goes with the disk from here on.
        let disk = match self.hold_disk(claimed, &here) {
            Ok(disk) => disk,
            Err(DiskHeld::Busy) => return Err(busy()),
            Err(DiskHeld::Unknown(error)) => {
                warn!(device = %target.id, %error, "the disk of a device is not known");
                return Err(RpcError::new(
                    ErrorCode::Unavailable,
                    "what else is on the device's disk is not known, and would go with it",
                )
                .with_detail("reason", "disk_unknown"));
            }
        };
        // It left or came again before its disk was held.
        {
            let state = device.state();
            if state.here.is_none() {
                return Err(not_attached());
            }
            if state.arrivals != arrival {
                return Err(busy());
            }
        }
        // Another that was sent with this one may be over, or have been begun
        // at another arrival: this one ejects what it was asked of alone.
        let on_disk: Vec<Id> = disk.devices.iter().map(|one| one.id).collect();
        let begun = server
            .begin_eject(command, DevicesEject::NAME, boot, arrival, on_disk)
            .map_err(stored)?;
        if let Some(over) = over(&begun) {
            return over;
        }
        let ejected = Self::eject_claimed(&device, &here);
        let ejected_at = ejected.is_ok().then(|| self.now_ms());
        let ended = end_eject_guarded(ejected.is_ok().then_some(Eject::Done), ejected_at);
        if let Some(ejected_at) = ejected_at {
            for one in &disk.devices {
                let mut state = one.state();
                state.here = None;
                state.read = None;
                state.since_ms = Some(ejected_at);
            }
        }
        drop(disk);
        ejected?;
        ended?;
        Ok(done)
    }

    fn eject_claimed(device: &Device, here: &Here) -> Result<(), RpcError> {
        let session = here
            .driver
            .open_attachment(&here.attachment)
            .map_err(refused)?;
        device.state().read = None;
        session.close(Close::Eject).map_err(refused)
    }

    fn devices_forget(
        &self,
        at: &Shown<'_>,
        both: Option<RwLockReadGuard<'_, ()>>,
        session: &Session,
        params: SyncDeviceCommandParams,
    ) -> Result<SyncDeviceDone, RpcError> {
        let command = Command {
            id: params.idempotency_key,
            fingerprint: fingerprint::<DevicesForget>(&params)?,
        };
        let done = |rev: i64| SyncDeviceDone {
            receipt: receipt(command.id, ReceiptStatus::Done, Some(revision(rev))),
        };
        if let Some(written) = at.library.replay(&command).map_err(in_library)? {
            return Ok(done(written.revision));
        }
        let target = self.target(at, params.device_id)?;
        let device = self.synced().known(target.id);
        if !self.synced().claim(&device, SyncDeviceActivity::Reading) {
            return Err(busy());
        }
        // Said before it is so: a look in between finds no new player.
        let forgotten = self.synced().forgetting(&target);
        let written = at.library.forget_sync_target(
            WriteRequest {
                method: DevicesForget::NAME,
                command: Some(command),
                client: session.client(),
            },
            target.id,
        );
        let written = match written {
            Ok(written) => written,
            Err(error) => {
                self.synced().not_forgotten(&target, forgotten);
                self.device_idle(&device);
                return Err(in_library(error));
            }
        };
        // Forgotten already: what is left of it here says nothing.
        let roots = target
            .identities
            .iter()
            .filter_map(|identity| identity.root);
        let left = roots
            .map(|root| at.server.unbind_sync_root(root))
            .chain([at.server.delete_sync_plan(target.id)])
            .find_map(Result::err);
        if let Some(failed) = left {
            warn!(device = %target.id, error = %failed, "some of a forgotten device is left");
        }
        // Both are written: a backup need not wait for the device.
        drop(both);
        if let Err(failed) = self.remove_marker(&target, &device) {
            // The device is another time's to clear: its marker names a
            // target that is forgotten.
            warn!(device = %target.id, error = %failed, "a forgotten device keeps its marker");
        }
        // It is sent now: no event is of a device that is not known.
        let device_revision = device.state().revision() + 1;
        self.synced().forget(&device);
        self.publish(&Event::Devices(Box::new(SyncDevicesEvent {
            device_id: target.id,
            device_revision,
            changed: vec![SyncDeviceChange::State, SyncDeviceChange::Music],
            run: None,
        })));
        self.look_at_devices();
        Ok(done(written.revision))
    }

    /// Removes the marker of a device that is attached.
    fn remove_marker(
        &self,
        target: &SyncTarget,
        device: &Device,
    ) -> Result<(), ritornel_device::DeviceError> {
        let Some(here) = device.state().here.clone() else {
            return Ok(());
        };
        let Some((epoch, root)) = target.epoch else {
            return Ok(());
        };
        let mut session = here.driver.open_attachment(&here.attachment)?;
        let inventory = self
            .new_token()
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        let scope = InventoryScope {
            inventory,
            music_root: ObjectPath::new(&target.music_root),
        };
        let mut cursor = None;
        loop {
            cursor = session
                .inventory(&scope, cursor, &|| self.synced().stopping())?
                .next;
            if cursor.is_none() {
                break;
            }
        }
        session.remove_marker(
            &Authority {
                inventory,
                root,
                epoch,
                reserve_bytes: 0,
            },
            Marker::Root,
        )
    }
}

/// Records a folder as the device that its marker names, or as a new one.
fn register_folder(
    at: &Shown<'_>,
    request: WriteRequest,
    known: Option<&SyncTarget>,
    name: String,
    path: &std::path::Path,
    purpose: Option<SyncDevicePurpose>,
    identity: TargetIdentity,
) -> Result<Written, RpcError> {
    if let Some(root) = identity.root {
        at.server.bind_sync_root(root, path).map_err(stored)?;
    }
    match known {
        Some(known) => at
            .library
            .rebind_sync_folder(request, known.id, Some(name), identity),
        None => {
            let defaults = purpose_defaults(purpose.unwrap_or(SyncDevicePurpose::PlainCopy));
            at.library.add_sync_target(
                request,
                NewTarget {
                    kind: SyncDeviceKind::Folder,
                    family: "folder".to_owned(),
                    removable: identity.relative_path.is_some(),
                    name,
                    format: defaults.format,
                    purpose,
                    cover_px: Some(defaults.cover_px),
                    layout: "artist_album".to_owned(),
                    music_root: crate::devices::MUSIC_ROOT.to_owned(),
                    identity,
                },
            )
        }
    }
    .map_err(in_library)
}

/// The target a folder's marker names.
fn marker_of(path: &std::path::Path) -> Option<Token> {
    let files = ritornel_device::mounted::Files::under(path).ok()?;
    let text = files.text(Marker::Root.path(), 64 * 1024).ok()??;
    Some(ritornel_device::RootMarker::parse(&text).ok()?.target)
}

/// A command that ejects a device ejects what it was asked of alone.
fn attached_again() -> RpcError {
    RpcError::new(
        ErrorCode::Conflict,
        "the device may have come again since: eject it as it is now",
    )
    .with_detail("reason", "attached_again")
}

/// Why a device was not ejected.
fn refused(failed: ritornel_device::DeviceError) -> RpcError {
    use ritornel_device::DeviceError;
    let is_busy = match &failed {
        DeviceError::Busy => true,
        DeviceError::Io(error) => error.kind() == std::io::ErrorKind::ResourceBusy,
        _ => false,
    };
    if is_busy {
        return RpcError::new(
            ErrorCode::Conflict,
            "something else is using the device: close it and eject again",
        )
        .with_detail("reason", "busy");
    }
    if matches!(failed, DeviceError::Detached | DeviceError::NotFound) {
        return not_attached();
    }
    warn!(error = %failed, "a device was not ejected");
    RpcError::new(
        ErrorCode::Unavailable,
        "the system did not eject the device: it is not safe to unplug",
    )
    .with_detail("reason", "eject_failed")
}

/// Checks the rules of a device: each a list of albums or songs that the
/// library can read.
fn check_rules(library: &LibraryStore, rules: &[SyncDeviceRuleSpec]) -> Result<(), RpcError> {
    if rules.len() > MAX_RULES {
        return Err(invalid("rules", format!("at most {MAX_RULES} rules")));
    }
    let mut seen = HashSet::new();
    for rule in rules {
        if !seen.insert(rule.rule_id) {
            return Err(invalid("rules", "each rule has an ID of its own"));
        }
        if rule.list == ListKind::Artists {
            return Err(invalid("rules", "a rule is a list of albums or of songs"));
        }
        if rule.limit == Some(0) {
            return Err(invalid("rules", "a limit is at least one row"));
        }
        library
            .list_open(rule.list, &rule.query)
            .map_err(|error| match error {
                ritornel_engine::ListError::Invalid(why)
                | ritornel_engine::ListError::Unsupported(why) => invalid("rules", why),
                ritornel_engine::ListError::Engine(error) => in_library(error),
            })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_icons_key_is_a_lowercase_word_path() {
        for good in ["folder", "player.ipod_video.black", "a1.b_2"] {
            assert!(is_icon_key(good), "{good}");
        }
        for bad in ["", "Player", "player..black", ".a", "a b", &"a".repeat(65)] {
            assert!(!is_icon_key(bad), "{bad}");
        }
    }

    #[test]
    fn a_group_is_in_the_state_that_asks_most() {
        use SyncDeviceActionState::{Copying, Done, Failed, Skipped, Waiting};
        assert_eq!(worst([Done, Failed, Waiting].into_iter()), Failed);
        assert_eq!(worst([Done, Copying].into_iter()), Copying);
        assert_eq!(worst([Done, Waiting].into_iter()), Waiting);
        assert_eq!(worst([Skipped, Done].into_iter()), Done);
    }
}
