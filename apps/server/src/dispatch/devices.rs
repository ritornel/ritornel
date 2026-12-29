//! The `devices.*` calls: the players and folders the library is synced to.
//! See "Devices" in docs/internals/contract.md.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::MutexGuard;

use ritornel_contract::methods::{
    DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget, DevicesFormats, DevicesGet,
    DevicesList, DevicesMusic, DevicesPlays, DevicesResolve, DevicesSet, DevicesSync,
    DevicesUnmanaged, Method,
};
use ritornel_contract::{
    AddDeviceFolderParams, Device as WireDevice, DeviceActivity, DeviceAmount, DeviceAttention,
    DeviceAttentionCode, DeviceAttentionLevel, DeviceAttentionReason, DeviceBasis,
    DeviceCapabilities, DeviceChange, DeviceClock, DeviceCommandParams, DeviceConflict,
    DeviceConflictSide, DeviceConnection, DeviceDetail, DeviceFacts, DeviceFamily, DeviceFormats,
    DeviceGroupBy, DeviceGroupRow, DeviceIcon, DeviceKind, DeviceLastSync, DeviceList,
    DeviceLogClock, DeviceLogging, DeviceMode, DeviceMusic, DeviceMusicGroupRow, DeviceMusicParams,
    DeviceMusicRow, DeviceMusicTrackRow, DeviceOnConnect, DeviceOutcome, DevicePageParams,
    DeviceParams, DevicePendingChange, DevicePlays, DeviceProbe, DeviceProbeNote, DeviceProblem,
    DeviceProblemReason, DevicePurpose, DeviceRole, DeviceRoom, DeviceRow, DeviceSetup,
    DeviceSpeed, DeviceStart, DeviceStarted, DeviceSyncParams, DeviceTrackRow, DeviceUnmanaged,
    DeviceUnmanagedFile, DeviceUpdated, DeviceWhenFull, ErrorCode, ErrorReason, Id, ListKind,
    MAX_SYNC_DEVICE_ROWS, Permission, Predicate, Receipt, ResolveDeviceParams, RpcError,
    SetDeviceParams, SyncActionError, SyncActionKind, SyncActionState, SyncActions,
    SyncActionsParams, SyncPlan, SyncRule, SyncRuleSpec, SyncRun, SyncRunError, SyncRunState,
};
use ritornel_engine::sync::{
    ChooseSyncError, Eject, FolderRefused, MarkerState, NewTarget, Overlaps, PlanRow, Policy,
    StoredPlan, SyncMusicItem, SyncRunRecord, SyncTarget, TargetChanges, TargetIdentity,
    check_adopt, check_folder, folders_overlap, purpose_defaults,
};
use ritornel_engine::{Command, LibraryStore, ServerStore, WriteRequest, Written};
use ritornel_sync::device::{
    Authority, Close, Description, InventoryScope, Marker, MetadataMode, ObjectKeyKind, ObjectPath,
    Token, Volume,
};
use serde_json::Value;
use tracing::warn;

use super::{Core, StoreHandles, Stores, failed, fingerprint, lock, revision, run};
use crate::Error;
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
    .with_reason(ErrorReason::Busy)
}

fn plan_stale() -> RpcError {
    RpcError::new(
        ErrorCode::PlanStale,
        "what a sync would do has changed: read it again",
    )
}

fn not_attached() -> RpcError {
    RpcError::new(ErrorCode::Unavailable, "the device is not attached")
        .with_reason(ErrorReason::NotAttached)
}

fn in_library(error: ritornel_engine::Error) -> RpcError {
    match error {
        ritornel_engine::Error::NotFound(_) => no_device(),
        ritornel_engine::Error::StaleSyncRules { current } => RpcError::new(
            ErrorCode::Conflict,
            "the device's rules have changed since that edit was decided: read them again",
        )
        .with_reason(ErrorReason::RulesStale)
        .with_detail("currentRevision", current),
        // In the words of the History reads, which name no file.
        error @ ritornel_engine::Error::HistoryRebuilding => {
            RpcError::new(ErrorCode::Unavailable, error.to_string())
        }
        error => failed(Error::Library(error)),
    }
}

fn stored(error: ritornel_engine::Error) -> RpcError {
    failed(Error::Store(error))
}

fn no_plan(failed: crate::devices::NoPlan) -> RpcError {
    use crate::devices::NoPlan;
    match failed {
        NoPlan::NotYet(why) => RpcError::new(
            ErrorCode::Unavailable,
            "what a sync would do cannot be worked out yet",
        )
        .with_reason(why),
        NoPlan::Wrong(why) => RpcError::new(ErrorCode::Invalid, why),
        NoPlan::Engine(error) => in_library(error),
    }
}

/// Where a row is, as a run keeps it.
fn state_of(row: &PlanRow) -> SyncActionState {
    match row.state.as_deref() {
        None | Some("planned") => SyncActionState::Waiting,
        Some("issued") if row.ended => SyncActionState::InDoubt,
        Some("issued") => SyncActionState::Copying,
        Some("done") => SyncActionState::Done,
        // A conflict that was there as the run was planned was left out.
        Some("conflict") if row.kind == SyncActionKind::Conflict => SyncActionState::Skipped,
        Some("failed" | "conflict") => SyncActionState::Failed,
        Some(_) => SyncActionState::Skipped,
    }
}

/// A row as the contract has it. What the system said of an action may name a
/// path on the server, and is shown only where `show_paths`.
pub(crate) fn track_row(row: &PlanRow, show_paths: bool) -> DeviceTrackRow {
    let state = state_of(row);
    DeviceTrackRow {
        sync_action_id: row.id.into(),
        parent_key: None,
        kind: row.kind,
        reason: row.reason.clone(),
        sync_rule_id: row.rule.map(Into::into),
        title: row.detail.title.clone(),
        artist: row
            .detail
            .artist
            .clone()
            .or_else(|| row.detail.album_artist.clone()),
        image_id: row.detail.art.map(Into::into),
        from: row.detail.from.clone(),
        to: row.detail.to.clone(),
        how: row.detail.how,
        bytes: row.bytes,
        state,
        bytes_done: if state == SyncActionState::Done {
            row.bytes
        } else {
            0
        },
        error: row.error.as_ref().map(|(code, said)| SyncActionError {
            code: code.clone(),
            detail: said.clone().filter(|_| show_paths).unwrap_or_default(),
        }),
        conflict: row.detail.conflict.as_ref().map(|conflict| DeviceConflict {
            library: conflict.library_bytes.map(|bytes| DeviceConflictSide {
                bytes,
                format: row.detail.to.clone(),
                at_ms: None,
            }),
            device: DeviceConflictSide {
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
fn group_of(row: &PlanRow, by: DeviceGroupBy) -> (String, Option<String>, Option<String>) {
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
        DeviceGroupBy::Album => (
            of("album", row.album),
            row.detail.album.clone().filter(|_| row.album.is_some()),
            artist.filter(|_| row.album.is_some()),
        ),
        DeviceGroupBy::Artist => (
            match &artist {
                Some(name) => format!("artist:{}", ritornel_engine::sync::group_key(name)),
                None => "artist:none".to_owned(),
            },
            artist.clone(),
            artist,
        ),
        DeviceGroupBy::Rule => (of("rule", row.rule), None, None),
        DeviceGroupBy::Track => ("track".to_owned(), None, None),
    }
}

/// What a group's rows come to: the state that asks most of whoever looks.
fn worst(states: impl Iterator<Item = SyncActionState>) -> SyncActionState {
    use SyncActionState::{Copying, Done, Failed, InDoubt, Preparing, Skipped, Verifying, Waiting};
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
    by: DeviceGroupBy,
    artist: Option<&str>,
    first_art: Option<Id>,
    any_art: impl FnOnce() -> Option<Id>,
    portraits: &HashMap<String, Id>,
) -> Option<Id> {
    match by {
        DeviceGroupBy::Album => first_art,
        DeviceGroupBy::Artist => artist
            .and_then(|name| portraits.get(name).copied())
            .or_else(any_art),
        DeviceGroupBy::Rule | DeviceGroupBy::Track => None,
    }
}

/// Loads artist portraits when building top-level artist group rows.
fn artist_portraits(
    at: &Shown<'_>,
    by: DeviceGroupBy,
    parent_id: Option<&str>,
) -> Result<HashMap<String, Id>, RpcError> {
    if by == DeviceGroupBy::Artist && parent_id.is_none() {
        at.library.artist_portraits_by_name().map_err(in_library)
    } else {
        Ok(HashMap::new())
    }
}

/// The rows grouped, in the order each group is first met.
fn groups(
    rows: &[(&PlanRow, DeviceTrackRow)],
    by: DeviceGroupBy,
    portraits: &HashMap<String, Id>,
) -> Vec<DeviceRow> {
    let mut order: Vec<String> = Vec::new();
    let mut held: BTreeMap<String, Vec<&(&PlanRow, DeviceTrackRow)>> = BTreeMap::new();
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
            Some(DeviceRow::Group(DeviceGroupRow {
                group_key: group_id,
                parent_key: None,
                kind: same_kind.then_some(first.kind),
                reason: same_reason.then(|| first.reason.clone()),
                title,
                artist,
                image_id: art_id.map(Into::into),
                tracks: rows.len() as u64,
                album_tracks: first
                    .detail
                    .album_tracks
                    .filter(|_| by == DeviceGroupBy::Album && first.album.is_some()),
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
    working: Vec<DeviceTrackRow>,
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
    fn apply(&self, row: &PlanRow, shown: &mut DeviceTrackRow, show_paths: bool) {
        if let Some(now) = self
            .working
            .iter()
            .find(|one| one.sync_action_id == row.id.into())
        {
            shown.state = now.state;
            shown.bytes_done = now.bytes_done;
        } else if let Some(done) = self.settled.get(&row.id) {
            shown.state = done.state;
            shown.bytes_done = if done.state == SyncActionState::Done {
                row.bytes
            } else {
                0
            };
            if let Some((code, said)) = &done.error {
                shown.error = Some(SyncActionError {
                    code: code.clone(),
                    detail: said.clone().filter(|_| show_paths).unwrap_or_default(),
                });
            }
        }
    }

    /// Effective action state for `row` under this overlay (matches [`Self::apply`]).
    fn state(&self, row: &PlanRow) -> SyncActionState {
        if let Some(now) = self
            .working
            .iter()
            .find(|one| one.sync_action_id == row.id.into())
        {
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
    by: DeviceGroupBy,
    claims: &HashMap<i64, Id>,
) -> (String, Option<String>, Option<String>) {
    let of = |kind: &str, id: Option<Id>| match id {
        Some(id) => format!("{kind}:{id}"),
        None => format!("{kind}:none"),
    };
    let artist = item.album_artist.clone().or_else(|| item.artist.clone());
    match by {
        DeviceGroupBy::Album => (
            of("album", item.album_id),
            item.album.clone().filter(|_| item.album_id.is_some()),
            artist.filter(|_| item.album_id.is_some()),
        ),
        DeviceGroupBy::Artist => (
            match &artist {
                Some(name) => format!("artist:{}", ritornel_engine::sync::group_key(name)),
                None => "artist:none".to_owned(),
            },
            artist.clone(),
            artist,
        ),
        DeviceGroupBy::Rule => (
            of("rule", claims.get(&item.appearance_row).copied()),
            None,
            None,
        ),
        DeviceGroupBy::Track => ("track".to_owned(), None, None),
    }
}

/// Summarizes pending `add`/`replace`/`remove` actions for a track or group.
fn summarize_pending(actions: &[&PlanRow]) -> Option<DevicePendingChange> {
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
    Some(DevicePendingChange {
        kind: same_kind.then_some(first.kind),
        reason: same_reason.then(|| first.reason.clone()),
        tracks,
    })
}

/// Groups music items by `by`, annotating each group with pending changes
/// matching that group (including pending adds for tracks not yet on device).
fn music_groups(
    items: &[SyncMusicItem],
    by: DeviceGroupBy,
    claims: &HashMap<i64, Id>,
    rules: &[SyncRuleSpec],
    pending_rows: &[PlanRow],
    portraits: &HashMap<String, Id>,
) -> Vec<DeviceMusicRow> {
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

    let rule_rank: HashMap<String, usize> = if by == DeviceGroupBy::Rule {
        use DeviceRole::{Always, InOrder};
        rules
            .iter()
            .filter(|spec| spec.role == Always)
            .chain(rules.iter().filter(|spec| spec.role == InOrder))
            .enumerate()
            .map(|(idx, spec)| (format!("rule:{}", spec.sync_rule_id), idx))
            .collect()
    } else {
        HashMap::new()
    };

    let mut built: Vec<DeviceMusicGroupRow> = held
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
            Some(DeviceMusicGroupRow {
                group_key: group_id,
                parent_key: None,
                title,
                artist,
                image_id: art_id.map(Into::into),
                tracks: rows.len() as u64,
                album_tracks: first
                    .album_tracks
                    .filter(|_| by == DeviceGroupBy::Album && first.album_id.is_some()),
                bytes: rows.iter().map(|item| item.bytes).sum(),
                pending,
            })
        })
        .collect();

    match by {
        DeviceGroupBy::Album => built.sort_by(|a, b| {
            opt_text_key(a.artist.as_deref())
                .cmp(&opt_text_key(b.artist.as_deref()))
                .then_with(|| {
                    opt_text_key(a.title.as_deref()).cmp(&opt_text_key(b.title.as_deref()))
                })
                .then_with(|| a.group_key.cmp(&b.group_key))
        }),
        DeviceGroupBy::Artist => built.sort_by(|a, b| {
            opt_text_key(a.title.as_deref())
                .cmp(&opt_text_key(b.title.as_deref()))
                .then_with(|| a.group_key.cmp(&b.group_key))
        }),
        DeviceGroupBy::Rule => built.sort_by(|a, b| {
            let rank = |id: &str| rule_rank.get(id).copied().unwrap_or(usize::MAX);
            rank(&a.group_key)
                .cmp(&rank(&b.group_key))
                .then_with(|| a.group_key.cmp(&b.group_key))
        }),
        DeviceGroupBy::Track => {}
    }

    built.into_iter().map(DeviceMusicRow::Group).collect()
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
    problem: Option<DeviceProblemReason>,
    speed: Option<DeviceSpeed>,
    activity: DeviceActivity,
    trouble: Option<(DeviceAttentionCode, i64)>,
    run: Option<SyncRun>,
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
            problem: state.problem.clone(),
            speed: match speed {
                Some("full") => Some(DeviceSpeed::Full),
                Some("high") => Some(DeviceSpeed::High),
                Some("super") => Some(DeviceSpeed::Super),
                _ => None,
            },
            activity: state.activity(),
            trouble: state.trouble.clone(),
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
        self.read(id).map_err(in_library)?.ok_or_else(no_device)
    }

    /// The target `id`, with what it does now, or `None` if it is not stored
    /// or is forgotten, which is never made known again. What it does is read
    /// first: a change moves the revision once it is stored, so the revision
    /// may be older than what the answer shows but never newer, and a client
    /// then sees a later event and reads again.
    fn read(&self, id: Id) -> Result<Option<(Now, SyncTarget)>, ritornel_engine::Error> {
        let synced = self.core.synced();
        let held = match synced.held(id) {
            Some(held) => held,
            // One not held is known from now on only once it is found stored.
            None => {
                if self.library.sync_target(id)?.is_none() {
                    return Ok(None);
                }
                let Some(held) = synced.known_still(id) else {
                    return Ok(None);
                };
                held
            }
        };
        let now = Now::of(&held);
        Ok(self.library.sync_target(id)?.map(|target| (now, target)))
    }

    fn device(&self, id: Id) -> Result<WireDevice, RpcError> {
        let (now, target) = self.target(id)?;
        self.shown(&now, &target)
    }

    fn shown(&self, now: &Now, target: &SyncTarget) -> Result<WireDevice, RpcError> {
        let plan = self.plan(target.id)?;
        self.with_plan(now, target, plan.as_ref())
    }

    fn with_plan(
        &self,
        now: &Now,
        target: &SyncTarget,
        plan: Option<&(StoredPlan, Summary)>,
    ) -> Result<WireDevice, RpcError> {
        let description = description(self.core, target);
        let last = self.library.last_sync(target.id).map_err(in_library)?;
        let attention = self.attention(now, target, plan, last);
        let connect_by_ms = self
            .library
            .history()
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
        Ok(WireDevice {
            device_id: target.id.into(),
            kind: target.kind,
            family: DeviceFamily::parse(&target.family),
            name: target.name.clone(),
            icon: DeviceIcon {
                key: target.icon_key.clone(),
                default: description.icon.to_owned(),
            },
            setup: target.setup,
            connection: DeviceConnection {
                attached,
                host_server_id: host.map(Into::into),
                since_at_ms: now.since_ms,
                ejected_at_ms: if attached {
                    None
                } else {
                    self.library
                        .sync_ejected_at(target.id)
                        .map_err(in_library)?
                },
                mode: probe
                    .and_then(|probe| probe.mode.as_deref())
                    .map(DeviceMode::parse),
                speed: now.speed.clone(),
                problem: now.problem.clone().map(|reason| DeviceProblem { reason }),
            },
            activity: now.activity,
            attention,
            to_copy_bytes: plan.map(|(_, summary)| summary.plan.figures.to_copy_bytes),
            counts: plan.map(|(_, summary)| summary.plan.counts),
            last_sync: last,
            connect_by_at_ms: connect_by_ms,
            device_revision: now.revision,
        })
    }

    /// What a device asks for.
    fn attention(
        &self,
        now: &Now,
        target: &SyncTarget,
        plan: Option<&(StoredPlan, Summary)>,
        last: Option<DeviceLastSync>,
    ) -> DeviceAttention {
        use DeviceAttentionCode as Code;
        use DeviceAttentionLevel::{Failed, NeedsYou, None as Nothing};
        let (mut went_wrong, mut asks, mut neutral) = (Vec::new(), Vec::new(), Vec::new());
        let item = |reason: Code, level: DeviceAttentionLevel, since_ms: Option<i64>| {
            DeviceAttentionReason {
                reason,
                level,
                since_at_ms: since_ms,
            }
        };
        if target.setup == DeviceSetup::Ignored {
            return DeviceAttention {
                level: Nothing,
                reasons: Vec::new(),
            };
        }
        if now.run.is_none()
            && let Some(last) = last
        {
            let reason = match last.outcome {
                DeviceOutcome::CutOff => Some(Code::SyncCutOff),
                DeviceOutcome::FailedInPart => Some(Code::SyncFailedInPart),
                DeviceOutcome::Failed => Some(Code::SyncFailed),
                DeviceOutcome::Complete | DeviceOutcome::Stopped | DeviceOutcome::NotStarted => {
                    None
                }
            };
            went_wrong.extend(reason.map(|reason| item(reason, Failed, Some(last.at_ms))));
        }
        if let Some((why, since)) = now.trouble.clone() {
            if why == Code::ReplayGainUnread {
                neutral.push(item(why, Nothing, Some(since)));
            } else {
                went_wrong.push(item(why, Failed, Some(since)));
            }
        }
        if let Some(probe) = &target.probe
            && probe.logging == DeviceLogging::Off
            && target.settings.read_plays
        {
            asks.push(item(Code::LoggingOff, NeedsYou, None));
        }
        if now.problem == Some(DeviceProblemReason::RootUnbound) {
            asks.push(item(Code::RootUnbound, NeedsYou, None));
        }
        if now.problem == Some(DeviceProblemReason::UnsupportedDriver) {
            asks.push(item(Code::UnsupportedDriver, NeedsYou, None));
        }
        if let Some((_, summary)) = plan {
            asks.extend(summary.attention.iter().cloned());
            let work = summary.plan.figures.to_copy_bytes > 0
                || summary.plan.counts.remove.tracks > 0
                || summary.plan.counts.retag.tracks > 0;
            if now.attached
                && now.run.is_none()
                && target.setup == DeviceSetup::Ready
                && target.settings.on_connect == Some(DeviceOnConnect::Ask)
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
        DeviceAttention {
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
        if !show_paths || target.kind != DeviceKind::Folder {
            return Ok(None);
        }
        Ok(self
            .folder_of(target)?
            .map(|path| crate::platform::plain_path(&path).display().to_string()))
    }

    fn detail(&self, id: Id, show_paths: bool) -> Result<DeviceDetail, RpcError> {
        let (now, target) = self.target(id)?;
        let target = &target;
        let plan = self.plan(id)?;
        let description = description(self.core, target);
        let sending = crate::devices::sending(self.server).map_err(stored)?;
        let plays = if description.reads_plays() {
            Some(
                self.library
                    .history()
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
                DeviceBasis::LastSeen
            }
        };
        let sidecars = plan.as_ref().map_or(0, |(_, summary)| summary.sidecars);
        let effective_log_clock = if description.has_play_log() {
            Some(
                target
                    .settings
                    .log_clock
                    .or_else(|| target.probe.as_ref().and_then(|probe| probe.log_clock))
                    .unwrap_or(DeviceLogClock::Local),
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
                                effective_log_clock.unwrap_or(DeviceLogClock::Local),
                                device_ms,
                                host_ms,
                                probe.host_zone.as_deref(),
                            )
                            .map_err(in_library)?;
                        Some(DeviceClock {
                            device_at_ms: device_ms,
                            host_at_ms: host_ms,
                            skew_ms,
                        })
                    }
                    None => None,
                };
                let mut notes: Vec<DeviceProbeNote> = probe
                    .notes
                    .iter()
                    .filter_map(|note| match note.as_str() {
                        "database_manual" => Some(DeviceProbeNote::DatabaseManual),
                        "sidecars_present" => Some(DeviceProbeNote::SidecarsPresent),
                        _ => None,
                    })
                    .collect();
                if sidecars > 0 && !notes.contains(&DeviceProbeNote::SidecarsPresent) {
                    notes.push(DeviceProbeNote::SidecarsPresent);
                }
                Some(DeviceProbe {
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
                Some(DeviceRoom {
                    basis: basis(stored),
                    ..summary.room
                }),
                None,
            ),
            None => self
                .server
                .sync_target_cache(target.id)
                .map(|cache| (Some(cache.room), Some(cache.wanted)))
                .unwrap_or_default(),
        };
        let wanted = plan
            .as_ref()
            .map(|(_, summary)| summary.wanted.as_slice())
            .or(cached_wanted.as_deref());
        let rules = target
            .rules
            .iter()
            .map(|spec| rule(spec, wanted, plan.as_ref().map(|(_, summary)| summary)).into())
            .collect();
        let requires_begin_again = target.setup == DeviceSetup::New
            || now.read_state.is_some_and(MarkerState::needs_adopting);
        let log_blocks = (target.settings.read_plays || requires_begin_again)
            && now.logs_read == Some(Logs::TooLong);
        let start = DeviceStart {
            can_sync: now.attached
                && now.read
                && plan.is_some()
                && target.setup != DeviceSetup::Ignored
                && now.activity == DeviceActivity::Idle
                && !log_blocks,
            requires_begin_again,
            requires_accept_cut: plan.as_ref().is_some_and(|(stored, _)| !stored.fits)
                && target.settings.when_full == DeviceWhenFull::Ask,
        };
        Ok(DeviceDetail {
            device: self.with_plan(&now, target, plan.as_ref())?,
            facts: DeviceFacts {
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
            capabilities: DeviceCapabilities {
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
                SyncPlan {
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
    spec: &SyncRuleSpec,
    wanted: Option<&[(Id, DeviceAmount)]>,
    summary: Option<&Summary>,
) -> SyncRule {
    let of = |amounts: Option<DeviceAmount>| amounts.unwrap_or_default();
    SyncRule {
        spec: spec.clone(),
        amount: of(wanted.and_then(|wanted| {
            wanted
                .iter()
                .find(|(id, _)| *id == spec.sync_rule_id.into())
                .map(|(_, amount)| *amount)
        })),
        cut: of(summary.and_then(|summary| {
            summary
                .plan
                .by_rule
                .iter()
                .find(|one| one.sync_rule_id == spec.sync_rule_id)
                .map(|one| one.cut)
        })),
    }
}

/// A run that has ended, as the contract has it.
fn ended_run(run: &SyncRunRecord, show_paths: bool) -> SyncRun {
    let error = run.error.as_ref().map(|err| SyncRunError {
        code: err.code.clone(),
        detail: show_paths.then(|| err.detail.clone()).flatten(),
    });
    SyncRun {
        sync_run_id: run.id.into(),
        job_id: run.job.into(),
        state: SyncRunState::Ended,
        steps: steps(run.begin_again, run.last_step.as_ref(), run.outcome),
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

fn no_devices_hub() -> RpcError {
    RpcError::new(
        ErrorCode::Unsupported,
        "this server syncs no devices: it holds no library",
    )
    .with_reason(ErrorReason::NoDevices)
}

impl Core {
    fn ensure_hub(&self) -> Result<(), RpcError> {
        if !self.is_hub() {
            return Err(no_devices_hub());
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
            self.library(stores, |library| {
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
        let show_paths = session.has(&Permission::FoldersManage);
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
                self.writing_both_stores(|| {
                    self.on_the_hub::<DevicesAddFolder>(stores, params, |at, p| {
                        self.devices_add_folder(at, &registering, session, &p)
                    })
                })
            }
            DeviceMethod::Resolve => self.on_the_hub::<DevicesResolve>(stores, params, |at, p| {
                self.devices_resolve(at, session, &p)
            }),
            DeviceMethod::Sync => self.on_the_hub::<DevicesSync>(stores, params, |at, p| {
                self.devices_sync(at, stores, session, p, show_paths)
            }),
        }
    }

    fn target(&self, at: &Shown<'_>, id: Id) -> Result<SyncTarget, RpcError> {
        if self.synced().is_gone(id) {
            return Err(no_device());
        }
        at.library
            .sync_target(id)
            .map_err(in_library)?
            .ok_or_else(no_device)
    }

    /// Every device. One forgotten since the list was read is left out, and
    /// one whose stored JSON does not read is left out with a warning, rather
    /// than fail the list.
    fn devices_list(&self, at: &Shown<'_>) -> Result<DeviceList, RpcError> {
        let mut devices = Vec::new();
        for id in at.library.sync_target_ids().map_err(in_library)? {
            match at.read(id) {
                Ok(Some((now, target))) => devices.push(at.shown(&now, &target)?),
                Ok(None) => {}
                Err(error @ ritornel_engine::Error::Json(_)) => {
                    tracing::warn!(device = %id, %error, "leaving out a device it cannot read");
                }
                Err(error) => return Err(in_library(error)),
            }
        }
        Ok(DeviceList { devices })
    }

    fn devices_get(
        &self,
        at: &Shown<'_>,
        params: DeviceParams,
        show_paths: bool,
    ) -> Result<DeviceDetail, RpcError> {
        at.detail(params.device_id.into(), show_paths)
    }

    fn devices_formats(
        &self,
        at: &Shown<'_>,
        params: DeviceParams,
    ) -> Result<DeviceFormats, RpcError> {
        let target = self.target(at, params.device_id.into())?;
        let device = self.synced().known_still(target.id).ok_or_else(no_device)?;
        Ok(DeviceFormats {
            formats: crate::devices::format_offers(self, at.server, at.library, &device)
                .map_err(no_plan)?,
        })
    }

    fn devices_actions(
        &self,
        at: &Shown<'_>,
        params: &SyncActionsParams,
        show_paths: bool,
    ) -> Result<SyncActions, RpcError> {
        limited(params.limit)?;
        let target = self.target(at, params.device_id.into())?;
        let mut overlay = None;
        let rows = match (params.plan_revision, params.sync_run_id) {
            (Some(plan), None) => at
                .server
                .sync_plan_rows(target.id, plan)
                .ok_or_else(plan_stale)?,
            (None, Some(run)) => {
                let expired = || {
                    RpcError::new(
                        ErrorCode::NotFound,
                        "a later run's rows have taken their place",
                    )
                    .with_reason(ErrorReason::ActionsExpired)
                };
                at.library
                    .sync_run(target.id, run.into())
                    .map_err(in_library)?
                    .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "there is no such run"))?;
                if let Some(device) = self.synced().held(target.id)
                    && let Some(live) = &device.state().run
                    && live.run == run.into()
                {
                    overlay = Some(LiveOverlay::of(live));
                }
                at.library
                    .sync_run_rows(run.into())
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
        let shown: Vec<(&PlanRow, DeviceTrackRow)> = rows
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
                    && (!params.exclude_done || shown.state != SyncActionState::Done)
                    && params
                        .sync_rule_id
                        .is_none_or(|rule| row.rule == Some(rule.into()))
            })
            .collect();
        let by = params.group_by.unwrap_or(DeviceGroupBy::Track);
        let portraits = artist_portraits(at, by, params.parent_key.as_deref())?;
        let found: Vec<DeviceRow> = match (&params.parent_key, by) {
            (None, DeviceGroupBy::Track) => shown
                .into_iter()
                .map(|(_, row)| DeviceRow::Track(Box::new(row)))
                .collect(),
            (None, by) => groups(&shown, by, &portraits),
            (Some(parent), by) => shown
                .into_iter()
                .filter(|(row, _)| group_of(row, by).0 == *parent)
                .map(|(_, mut row)| {
                    row.parent_key = Some(parent.clone());
                    DeviceRow::Track(Box::new(row))
                })
                .collect(),
        };
        let (total, rows) = page(found, params.offset, params.limit);
        Ok(SyncActions {
            total,
            offset: params.offset,
            rows,
        })
    }

    fn devices_music(
        &self,
        at: &Shown<'_>,
        params: &DeviceMusicParams,
    ) -> Result<DeviceMusic, RpcError> {
        limited(params.limit)?;
        let by = params.group_by.unwrap_or(DeviceGroupBy::Track);
        if params.parent_key.is_some() && by == DeviceGroupBy::Track {
            return Err(invalid("parentKey", "parentKey requires groupBy"));
        }
        let target = self.target(at, params.device_id.into())?;
        let (device_revision, overlay) = {
            let device = self.synced().known_still(target.id).ok_or_else(no_device)?;
            let state = device.state();
            (state.revision(), state.run.as_ref().map(LiveOverlay::of))
        };
        let with_album_counts = by == DeviceGroupBy::Album && params.parent_key.is_none();
        let mut items = at
            .library
            .sync_music(target.id, with_album_counts)
            .map_err(in_library)?;
        if items.is_empty() {
            return Ok(DeviceMusic {
                device_revision,
                total: 0,
                offset: params.offset,
                rows: Vec::new(),
            });
        }
        items.sort_by_cached_key(music_sort_key);

        let pending_rows = self.pending_for_music(at, overlay.as_ref(), target.id)?;
        let claims = if by == DeviceGroupBy::Rule {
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
            DeviceMusicRow::Track(Box::new(DeviceMusicTrackRow {
                track_id: item.appearance_id.into(),
                parent_key: parent_id,
                title: item.title.clone(),
                artist: item.artist.clone().or_else(|| item.album_artist.clone()),
                album: item.album.clone(),
                image_id: item.art_id.map(Into::into),
                disc_number: item.disc_number,
                track_number: item.track_number,
                bytes: item.bytes,
                written_at_ms: item.written_at_ms,
                pending,
            }))
        };

        let portraits = artist_portraits(at, by, params.parent_key.as_deref())?;
        let found: Vec<DeviceMusicRow> = match (&params.parent_key, by) {
            (None, DeviceGroupBy::Track) => items.iter().map(|item| to_track(item, None)).collect(),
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
        Ok(DeviceMusic {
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
        let is_change = |kind: SyncActionKind| {
            matches!(
                kind,
                SyncActionKind::Add
                    | SyncActionKind::Replace
                    | SyncActionKind::Retag
                    | SyncActionKind::Remove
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
                                    SyncActionState::Waiting
                                        | SyncActionState::Preparing
                                        | SyncActionState::Copying
                                        | SyncActionState::Verifying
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
            .unwrap_or_default();
        Ok(rows.into_iter().filter(|row| is_change(row.kind)).collect())
    }

    fn devices_unmanaged(
        &self,
        at: &Shown<'_>,
        params: DevicePageParams,
    ) -> Result<DeviceUnmanaged, RpcError> {
        limited(params.limit)?;
        let target = self.target(at, params.device_id.into())?;
        let (total, files) = if target.setup == DeviceSetup::Ready {
            at.library
                .sync_unmanaged(target.id, params.offset, params.limit)
                .map_err(in_library)?
        } else {
            // Nothing is kept of a device that is not set up: what is on it
            // is as it was just read.
            let read = self
                .synced()
                .held(target.id)
                .and_then(|device| device.state().read.clone());
            let files = read
                .iter()
                .flat_map(|read| &read.seen.objects)
                .map(|object| DeviceUnmanagedFile {
                    path: object.path.clone(),
                    bytes: object.bytes,
                    modified_at_ms: object.modified_ms,
                })
                .collect();
            page(files, params.offset, params.limit)
        };
        Ok(DeviceUnmanaged {
            total,
            offset: params.offset,
            files,
        })
    }

    fn devices_plays(
        &self,
        at: &Shown<'_>,
        params: DevicePageParams,
    ) -> Result<DevicePlays, RpcError> {
        limited(params.limit)?;
        let target = self.target(at, params.device_id.into())?;
        let sending = crate::devices::sending(at.server).map_err(stored)?;
        let (total, plays) = at
            .library
            .history()
            .device_plays(target.id, sending, params.offset, params.limit)
            .map_err(in_library)?;
        Ok(DevicePlays {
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
    ) -> Result<DeviceUpdated, RpcError> {
        Ok(DeviceUpdated {
            receipt: Receipt::done(command.into(), rev.map(revision)),
            device: at.device(target)?,
        })
    }

    /// Works out again what a sync would do, once nothing is done with the
    /// device. What cannot be yet is said of it.
    fn replan_device(&self, at: &Shown<'_>, device: &Device) {
        {
            let mut state = device.state();
            if state.activity() != DeviceActivity::Idle {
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
        params: &SetDeviceParams,
    ) -> Result<DeviceUpdated, RpcError> {
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<DevicesSet>(params)?,
        };
        if let Some(written) = at.library.replay(&command).map_err(in_library)? {
            return self.changed_device(
                at,
                command.id,
                Some(written.revision),
                params.device_id.into(),
            );
        }
        let target = self.target(at, params.device_id.into())?;
        let device = self.synced().known_still(target.id).ok_or_else(no_device)?;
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
        let mut kinds = vec![DeviceChange::Settings];
        if changes.rules.is_some() {
            kinds.push(DeviceChange::Music);
        }
        if changes.log_clock.is_some()
            || changes.scrobble_plays.is_some()
            || changes.read_plays.is_some()
            || changes.setup.is_some()
        {
            kinds.push(DeviceChange::Plays);
        }
        self.synced().changed(&device, &kinds);
        if changes.log_clock.is_some()
            || changes.scrobble_plays == Some(true)
            || changes.read_plays == Some(true)
            || changes.setup == Some(DeviceSetup::Ready)
        {
            self.wake_scrobbler();
        }
        let mut comes_again = false;
        if changes.setup.is_some() {
            // It is looked at as if it had just come, and is read and planned
            // for then.
            let mut state = device.state();
            if state.activity() == DeviceActivity::Idle {
                comes_again = state.here.take().is_some();
                state.read = None;
            }
            drop(state);
            self.look_at_devices();
        }
        if !comes_again && changes.setup != Some(DeviceSetup::Ignored) {
            self.replan_device(at, &device);
        }
        self.changed_device(at, command.id, Some(written.revision), target.id)
    }

    /// What `devices.set` changes, checked against the device.
    fn changes(
        &self,
        at: &Shown<'_>,
        target: &SyncTarget,
        params: &SetDeviceParams,
    ) -> Result<TargetChanges, RpcError> {
        let folder = target.kind == DeviceKind::Folder;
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
            let was = target.setup == DeviceSetup::Ignored;
            if ignored != was {
                changes.setup = Some(match (ignored, target.epoch) {
                    (true, _) => DeviceSetup::Ignored,
                    (false, Some(_)) => DeviceSetup::Ready,
                    (false, None) => DeviceSetup::New,
                });
            }
        }
        let mut described = target.clone();
        if let Some(purpose) = params.folder_purpose {
            if !folder {
                return Err(invalid("folderPurpose", "only a folder has a purpose"));
            }
            // Its defaults are brought in the write, only if it is new there.
            changes.purpose = Some(purpose);
            described.settings.folder_purpose = Some(purpose);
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
            // What an ID names may be another album once the first scan has read the rest.
            let added = rules.iter().filter(|rule| !target.rules.contains(rule));
            let mut filters = added.filter_map(|rule| rule.query.filter.as_ref());
            if filters.any(|filter| goes_by_id(&filter.predicate))
                && at.server.is_first_scan_running().map_err(stored)?
            {
                return Err(super::corrections::scan_is_running());
            }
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
        params: &AddDeviceFolderParams,
    ) -> Result<DeviceUpdated, RpcError> {
        let command = Command {
            id: params.command_id.into(),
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
        let targets = at.library.sync_target_places().map_err(in_library)?;
        let of_marker = |token: Token| {
            targets
                .iter()
                .find(|target| *target.id.as_bytes() == token.0)
        };
        let mut places = Vec::new();
        for target in targets.iter() {
            if target.kind == DeviceKind::Folder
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
        let others = |kind: DeviceKind| -> Vec<PathBuf> {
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
            targets: &others(DeviceKind::Folder),
        };
        let path = check_folder(std::path::Path::new(&params.path), &overlaps, |token| {
            of_marker(token).and_then(place)
        })
        .map_err(refused)?;
        let on_a_player = others(DeviceKind::Portable)
            .iter()
            .any(|player| folders_overlap(&path, player));
        let known = marker_of(&path).and_then(of_marker);
        if on_a_player || known.is_some_and(|known| known.kind == DeviceKind::Portable) {
            return Err(refused(FolderRefused::AnotherTarget));
        }
        let taken = folders.iter().any(|(target, there)| {
            known.is_none_or(|known| known.id != target.id)
                && std::fs::canonicalize(there).is_ok_and(|there| there == path)
        });
        if taken {
            return Err(
                RpcError::new(ErrorCode::Conflict, "the folder is a device already")
                    .with_reason(ErrorReason::FolderTaken),
            );
        }
        // Its stored rule is read before anything is written for it.
        if let Some(known) = known {
            self.target(at, known.id)?;
        }
        let held = known
            .map(|known| self.synced().known_still(known.id).ok_or_else(no_device))
            .transpose()?;
        if let Some(held) = &held
            && !self.synced().claim(held, DeviceActivity::Reading)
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
        let device = self.synced().known_still(id).ok_or_else(no_device)?;
        self.synced()
            .changed(&device, &[DeviceChange::State, DeviceChange::Settings]);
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
        for target in library.sync_target_places().map_err(in_library)? {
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
                volume: ritornel_sync::device::VolumeIdentity::default(),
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
        params: &ResolveDeviceParams,
    ) -> Result<DeviceUpdated, RpcError> {
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<DevicesResolve>(params)?,
        };
        if let Some(written) = at.library.replay(&command).map_err(in_library)? {
            return self.changed_device(
                at,
                command.id,
                Some(written.revision),
                params.device_id.into(),
            );
        }
        if at.server.device_command_done(&command).map_err(stored)? {
            return self.changed_device(at, command.id, None, params.device_id.into());
        }
        let target = self.target(at, params.device_id.into())?;
        let device = self.synced().known_still(target.id).ok_or_else(no_device)?;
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
                    .with_reason(ErrorReason::Signature)
                    .with_detail(
                        "syncActionId",
                        ritornel_contract::SyncActionId::from(action_id).to_string(),
                    ));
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
        params: DeviceSyncParams,
        show_paths: bool,
    ) -> Result<DeviceStarted, RpcError> {
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<DevicesSync>(&params)?,
        };
        let started = |job: &ritornel_engine::Job| DeviceStarted {
            receipt: Receipt::accepted(command.id.into(), None),
            sync_run_id: crate::devices::run_of(job.public_id).into(),
            job: super::calls::job_for(job, show_paths),
        };
        if let Some(job) = at.server.job_of_command(command).map_err(stored)? {
            return Ok(started(&job));
        }
        let target = self.target(at, params.device_id.into())?;
        if target.setup == DeviceSetup::Ignored {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "the device is ignored: say that it is wanted first",
            )
            .with_reason(ErrorReason::Ignored));
        }
        let device = self.synced().known_still(target.id).ok_or_else(no_device)?;
        let boot = self.synced().boot().ok_or_else(not_attached)?;
        // Held from here on: whatever is checked stays so until it begins.
        if !self.synced().claim(&device, DeviceActivity::Syncing) {
            return Err(busy());
        }
        let checked = self.may_sync(at, &target, &device, params);
        if let Err(refused) = checked {
            self.device_done_in(at.server, at.library, &device);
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
        params: DeviceSyncParams,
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
                .with_reason(ErrorReason::NotRead)
        })?;
        let set_up = target.setup == DeviceSetup::Ready;
        let needs_logs = target.settings.read_plays || !set_up || read.state.needs_adopting();
        if needs_logs && read.logs_read == Logs::TooLong {
            return Err(RpcError::new(
                ErrorCode::Unavailable,
                "a log of the device is too long to be read, and its plays would be lost: move \
                 it away, or say that its plays are not read",
            )
            .with_reason(ErrorReason::LogTooLong));
        }
        let plan = at
            .server
            .sync_plan(target.id)
            .map_err(stored)?
            .filter(|plan| plan.revision == params.plan_revision)
            .ok_or_else(plan_stale)?;
        check_adopt(params.begin_again, set_up, read.state)
            .map_err(|bad| invalid("beginAgain", bad.to_string()))?;
        if !plan.fits && target.settings.when_full == DeviceWhenFull::Ask && !params.accept_cut {
            return Err(invalid(
                "acceptCut",
                "what is wanted does not fit: agree to the cut",
            ));
        }
        Ok(())
    }

    pub(super) fn devices_eject(
        &self,
        handles: &StoreHandles,
        params: DeviceCommandParams,
    ) -> Result<Receipt, RpcError> {
        let library = handles.library.as_deref().ok_or_else(no_devices_hub)?;
        let server = &handles.server;
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<DevicesEject>(&params)?,
        };
        let done = Receipt::done(command.id.into(), None);
        // What an eject came to, where it is known to be over.
        let over = |came_to: &Eject| match came_to {
            Eject::Done => Some(Ok(done)),
            Eject::Refused => Some(Err(attached_again())),
            Eject::Begun { .. } => None,
        };
        // Hold the paired-write guard only around the paired `Done` +
        // `ejected_at_ms` write, never across the slow OS eject call
        // (`eject_claimed`), preserving `writing_both` lock ordering.
        let end_eject_guarded =
            |came_to: Option<Eject>, stamp_at: Option<i64>| -> Result<Option<Eject>, RpcError> {
                let paired = matches!(came_to, Some(Eject::Done)) && stamp_at.is_some();
                let run_end = || {
                    server
                        .end_eject(library, command, came_to, stamp_at)
                        .map_err(stored)
                };
                if paired {
                    self.writing_both_stores(run_end)
                } else {
                    run_end()
                }
            };
        let refuse = |fallback: fn() -> RpcError| -> Result<Receipt, RpcError> {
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
        let target = library
            .sync_target(params.device_id.into())
            .map_err(in_library)?
            .ok_or_else(no_device)?;
        let device = self.synced().known_still(target.id).ok_or_else(no_device)?;
        if !target.removable {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "the device is always attached, and cannot be ejected",
            )
            .with_reason(ErrorReason::NotRemovable));
        }
        let description = description(self, &target);
        if !is_ejectable(&target, &description) {
            return Err(RpcError::new(
                ErrorCode::Invalid,
                "the device does not use a mounted volume and cannot be ejected",
            )
            .with_reason(ErrorReason::NotEjectable));
        }
        let boot = self.synced().boot().ok_or_else(not_attached)?;
        let Some(claimed) = self.claim_device(&device, DeviceActivity::Ejecting) else {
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
                .with_reason(ErrorReason::DiskUnknown));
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

    pub(super) fn devices_forget(
        &self,
        handles: &StoreHandles,
        session: &Session,
        params: DeviceCommandParams,
    ) -> Result<Receipt, RpcError> {
        let library = handles.library.as_deref().ok_or_else(no_devices_hub)?;
        let at = Shown {
            core: self,
            server: &handles.server,
            library,
        };
        let command = Command {
            id: params.command_id.into(),
            fingerprint: fingerprint::<DevicesForget>(&params)?,
        };
        let done = |rev: i64| Receipt::done(command.id.into(), Some(revision(rev)));
        if let Some(written) = at.library.replay(&command).map_err(in_library)? {
            return Ok(done(written.revision));
        }
        let target = self.target(&at, params.device_id.into())?;
        let device = self.synced().known_still(target.id).ok_or_else(no_device)?;
        if !self.synced().claim(&device, DeviceActivity::Reading) {
            return Err(busy());
        }
        // Said before it is so: a look in between finds no new player.
        let Some(forgotten) = self.synced().forgetting(&target) else {
            self.device_idle(&device);
            return Err(no_device());
        };
        // Both databases are written under the paired-write guard so no backup
        // holds one half of the forget; the guard drops before touching the
        // attached device marker.
        let written = self.writing_both_stores(|| {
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
                    // Defensive guard: if the row is already absent from the
                    // library, keep the tombstone rather than clearing `gone`.
                    if matches!(error, ritornel_engine::Error::NotFound(_)) {
                        self.synced().forget(&device);
                    } else {
                        self.synced().not_forgotten(&target, forgotten);
                        self.device_idle(&device);
                    }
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
            Ok(written)
        })?;
        if let Err(failed) = self.remove_marker(&target, &device) {
            // The device is another time's to clear: its marker names a
            // target that is forgotten.
            warn!(device = %target.id, error = %failed, "a forgotten device keeps its marker");
        }
        // It is sent now: no event is of a device that is not known.
        self.synced().forget_and_publish(self, &device);
        self.look_at_devices();
        Ok(done(written.revision))
    }

    /// Removes the marker of a device that is attached.
    fn remove_marker(
        &self,
        target: &SyncTarget,
        device: &Device,
    ) -> Result<(), ritornel_sync::device::DeviceError> {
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
    purpose: Option<DevicePurpose>,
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
            let defaults = purpose_defaults(purpose.unwrap_or(DevicePurpose::PlainCopy));
            at.library.add_sync_target(
                request,
                NewTarget {
                    kind: DeviceKind::Folder,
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
    let files = ritornel_sync::device::mounted::Files::under(path).ok()?;
    let text = files.text(Marker::Root.path(), 64 * 1024).ok()??;
    Some(ritornel_sync::device::RootMarker::parse(&text).ok()?.target)
}

/// A command that ejects a device ejects what it was asked of alone.
fn attached_again() -> RpcError {
    RpcError::new(
        ErrorCode::Conflict,
        "the device may have come again since: eject it as it is now",
    )
    .with_reason(ErrorReason::AttachedAgain)
}

/// Why a device was not ejected.
fn refused(failed: ritornel_sync::device::DeviceError) -> RpcError {
    use ritornel_sync::device::DeviceError;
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
        .with_reason(ErrorReason::Busy);
    }
    if matches!(failed, DeviceError::Detached | DeviceError::NotFound) {
        return not_attached();
    }
    warn!(error = %failed, "a device was not ejected");
    RpcError::new(
        ErrorCode::Unavailable,
        "the system did not eject the device: it is not safe to unplug",
    )
    .with_reason(ErrorReason::EjectFailed)
}

/// Whether a condition names an artist, an album or a song by its ID.
fn goes_by_id(condition: &Predicate) -> bool {
    use Predicate as P;
    match condition {
        P::All { of } => of.iter().any(goes_by_id),
        P::ByArtist { .. } | P::WithArtist { .. } | P::Artists { .. } => true,
        P::Albums { .. } | P::Tracks { .. } => true,
        P::NoRecord | P::RatedAtLeast { .. } | P::AddedWithin { .. } => false,
        P::PlayedWithin { .. } | P::Plays { .. } | P::PlayedDuring { .. } => false,
        P::Released { .. } | P::OfKind { .. } | P::Match { .. } => false,
    }
}

/// Checks the rules of a device: each a list of albums or songs that the
/// library can read.
fn check_rules(library: &LibraryStore, rules: &[SyncRuleSpec]) -> Result<(), RpcError> {
    if rules.len() > MAX_RULES {
        return Err(invalid("rules", format!("at most {MAX_RULES} rules")));
    }
    let mut seen = HashSet::new();
    for rule in rules {
        if !seen.insert(rule.sync_rule_id) {
            return Err(invalid("rules", "each rule has an ID of its own"));
        }
        if rule.list == ListKind::Artists {
            return Err(invalid("rules", "a rule is a list of albums or of songs"));
        }
        if rule.limit == Some(0) {
            return Err(invalid("rules", "a limit is at least one row"));
        }
        if rule
            .query
            .filter
            .as_ref()
            .is_some_and(|f| f.predicate.list_only())
        {
            return Err(invalid(
                "rules",
                "this filter is available only when browsing the library",
            ));
        }
        library
            .validate_query(rule.list.clone(), &rule.query)
            .map_err(|error| match error {
                ritornel_engine::ListError::Invalid(why)
                | ritornel_engine::ListError::NotFound(why)
                | ritornel_engine::ListError::Unsupported(why) => invalid("rules", why),
                ritornel_engine::ListError::PageTooLarge => invalid("rules", error.to_string()),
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
        use SyncActionState::{Copying, Done, Failed, Skipped, Waiting};
        assert_eq!(worst([Done, Failed, Waiting].into_iter()), Failed);
        assert_eq!(worst([Done, Copying].into_iter()), Copying);
        assert_eq!(worst([Done, Waiting].into_iter()), Waiting);
        assert_eq!(worst([Skipped, Done].into_iter()), Done);
    }

    /// A server with a library and a folder device, called as a client does.
    mod rig {
        use std::sync::Arc;

        use ritornel_contract::{
            CONTRACT_VERSION, CommandId, DeviceDetail, DeviceFormat, DeviceId, Frame, Id,
            MIN_CONTRACT_VERSION, Request, RequestId, RpcError,
        };
        use serde_json::{Value, json};

        use crate::dispatch::Core;
        use crate::session::{Session, SessionGrant};
        use crate::testing::Scratch;

        fn outcome(
            core: &Core,
            session: &Session,
            method: &str,
            params: Value,
        ) -> Result<Value, RpcError> {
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
            outcome(core, session, method, params)
                .unwrap_or_else(|error| panic!("{method}: {error}"))
        }

        fn key(byte: u8) -> Value {
            json!(CommandId::from(Id::from_bytes([byte; 16])))
        }

        pub(super) struct Folder {
            pub(super) core: Arc<Core>,
            session: Arc<Session>,
            pub(super) device: DeviceId,
            pub(super) scratch: Scratch,
            keys: std::cell::Cell<u8>,
        }

        impl Folder {
            pub(super) fn new() -> Self {
                let (core, scratch) = crate::testing::core();
                let session = core.open_session(SessionGrant::OWNER).unwrap();
                let hello = json!({
                    "name": "test", "kind": "cli", "version": "1.2.3",
                    "contractVersion": CONTRACT_VERSION,
                    "minContractVersion": MIN_CONTRACT_VERSION,
                });
                call(&core, &session, "server.hello", hello);
                call(
                    &core,
                    &session,
                    "library.create",
                    json!({ "commandId": key(1) }),
                );
                let mut folder = Self {
                    core,
                    session,
                    device: DeviceId::from(Id::from_bytes([0; 16])),
                    scratch,
                    keys: std::cell::Cell::new(2),
                };
                folder.device = folder.add("folder");
                folder
            }

            /// Adds another folder device, named `name`.
            pub(super) fn add(&self, name: &str) -> DeviceId {
                let path = self.scratch.path().join(name);
                std::fs::create_dir_all(&path).unwrap();
                let added = self.call(
                    "devices.addFolder",
                    json!({ "commandId": self.key(), "path": path, "name": name,
                        "purpose": "plain_copy" }),
                );
                serde_json::from_value(added["device"]["deviceId"].clone()).unwrap()
            }

            fn key(&self) -> Value {
                key(self.keys.replace(self.keys.get() + 1))
            }

            pub(super) fn outcome(&self, method: &str, params: Value) -> Result<Value, RpcError> {
                outcome(&self.core, &self.session, method, params)
            }

            pub(super) fn call(&self, method: &str, params: Value) -> Value {
                call(&self.core, &self.session, method, params)
            }

            /// Sets the folder device as `params` say, and gives the params
            /// it was set with, to replay.
            pub(super) fn set(&self, params: Value) -> Value {
                self.set_of(self.device, params)
            }

            /// Sets `device` as `params` say, as [`Self::set`] does.
            pub(super) fn set_of(&self, device: DeviceId, mut params: Value) -> Value {
                params["commandId"] = self.key();
                params["deviceId"] = json!(device);
                self.call("devices.set", params.clone());
                params
            }

            pub(super) fn settings(&self) -> (DeviceFormat, Option<u32>) {
                let got = self.call("devices.get", json!({ "deviceId": self.device }));
                let detail: DeviceDetail = serde_json::from_value(got).unwrap();
                (
                    *detail.settings.format.known().unwrap(),
                    detail.settings.cover_px,
                )
            }
        }
    }

    #[test]
    fn devices_set_refuses_calendar_filters_before_saving() {
        use ritornel_contract::{CommandId, ErrorCode, Id, SyncRuleId};
        use serde_json::json;
        let folder = rig::Folder::new();
        let result = folder.outcome(
            "devices.set",
            json!({
                "deviceId":folder.device,
                "commandId":CommandId::from(Id::from_bytes([0x68;16])),
                "rules":[{
                    "syncRuleId":SyncRuleId::from(Id::from_bytes([0x53;16])),
                    "role":"in_order","list":"albums","unit":"albums",
                    "query":{"filter":{"version":1,"where":{"type":"all","of":[
                        {"type":"played_during","year":2023}
                    ]}}}
                }]
            }),
        );
        let error = result.unwrap_err();
        assert_eq!(error.kind(), ErrorCode::Invalid);
        assert_eq!(error.data.details["field"], "rules");
        let detail = folder.call("devices.get", json!({"deviceId":folder.device}));
        assert_eq!(detail["rules"], json!([]));
    }

    #[test]
    fn conditions_that_hold_an_id_go_by_it() {
        use serde_json::json;
        let id = Id::from_bytes([7; 16]);
        let artist = json!(ritornel_contract::ArtistId::from(id));
        let album = json!(ritornel_contract::ReleaseGroupId::from(id));
        let track = json!(ritornel_contract::TrackId::from(id));
        let albums = json!([{ "type": "release_group", "id": album }]);
        for (condition, holds_id) in [
            (json!({ "type": "by_artist", "artistId": artist }), true),
            (json!({ "type": "with_artist", "artistId": artist }), true),
            (json!({ "type": "artists", "artistIds": [artist] }), true),
            (json!({ "type": "albums", "albums": albums }), true),
            (json!({ "type": "tracks", "trackIds": [track] }), true),
            (json!({ "type": "added_within", "days": 7 }), false),
        ] {
            let all = json!({ "type": "all", "of": [{ "type": "no_record" }, condition] });
            for condition in [condition, all] {
                let read = serde_json::from_value(condition.clone()).unwrap();
                assert_eq!(goes_by_id(&read), holds_id, "{condition}");
            }
        }
    }

    #[test]
    fn rule_by_an_id_waits_for_the_first_scan_alone() {
        use ritornel_contract::{CommandId, SyncRuleId};
        use ritornel_engine::{JobState, NewJob};
        use serde_json::json;
        let id = |byte| Id::from_bytes([byte; 16]);
        let folder = rig::Folder::new();
        let rule = |byte, condition: Value| {
            json!({
                "syncRuleId": SyncRuleId::from(id(byte)),
                "role": "in_order", "list": "albums", "unit": "albums",
                "query": { "filter": { "version": 1, "where": condition } },
            })
        };
        let album = |byte| {
            let album = ritornel_contract::ReleaseGroupId::from(id(byte));
            let albums = json!([{ "type": "release_group", "id": album }]);
            let of = json!([{ "type": "albums", "albums": albums }]);
            rule(byte, json!({ "type": "all", "of": of }))
        };
        let recent = || rule(0x50, json!({ "type": "added_within", "days": 7 }));
        let send = |key, rules: Value| {
            let params = json!({
                "deviceId": folder.device, "commandId": CommandId::from(id(key)), "rules": rules,
            });
            folder.outcome("devices.set", params)
        };
        let keys = std::cell::Cell::new(0x80);
        let set = |rules: Value| {
            let refused = send(keys.replace(keys.get() + 1), rules).err()?;
            Some(refused.reason())
        };
        let scan = |byte| {
            let scan = NewJob {
                kind: "scan",
                dedupe_key: "music".to_owned(),
                target_kind: "source",
                target: id(1),
                params_json: "{}".to_owned(),
                session: None,
            };
            let command = Command {
                id: id(byte),
                fingerprint: ritornel_engine::Fingerprint::of("scan", &[byte]),
            };
            let job = folder.core.with_stores(|stores| {
                let started = stores.server().start_job(command, "library.scan", scan);
                started.unwrap();
                stores.server().claim_job(id(byte)).unwrap().unwrap().id
            });
            job.unwrap()
        };
        let receipt = || {
            let mut done = send(0x70, json!([album(0x51)])).unwrap();
            done.as_object_mut().unwrap().remove("device");
            done
        };
        let done = receipt();
        assert!(done["commandId"].is_string(), "{done}");
        let first = scan(0xb0);
        let running = Some(Some(ErrorReason::ScanRunning));
        assert_eq!(set(json!([album(0x51), album(0x52)])), running);
        let mut changed = album(0x51);
        changed["limit"] = json!(3);
        assert_eq!(set(json!([changed])), running);
        // Those that are there stay, others are added, and any is taken away.
        assert_eq!(set(json!([recent(), album(0x51)])), None);
        assert_eq!(set(json!([])), None);
        // The command that was carried out before the scan is answered again.
        assert_eq!(receipt(), done);
        let ended = folder.core.with_stores(|stores| {
            let server = stores.server();
            server.finish_job(first, JobState::Succeeded, None)
        });
        ended.unwrap().unwrap();
        scan(0xb1);
        assert_eq!(set(json!([album(0x52)])), None);
    }

    #[test]
    fn detail_answers_during_history_rebuild() {
        use ritornel_contract::{DeviceId, ErrorCode, Id, SyncRuleId};
        use ritornel_sync::device::VolumeIdentity;
        use serde_json::json;
        let folder = rig::Folder::new();
        let request = |method| WriteRequest {
            method,
            command: None,
            client: None,
        };
        let player: Id = folder
            .core
            .with_library(|_, library| {
                library.add_sync_target(
                    request("test.player"),
                    NewTarget {
                        kind: DeviceKind::Portable,
                        family: "rockbox".to_owned(),
                        removable: true,
                        name: "Invented player".to_owned(),
                        format: purpose_defaults(DevicePurpose::PlainCopy).format,
                        purpose: None,
                        cover_px: None,
                        layout: "artist_album".to_owned(),
                        music_root: "Music".to_owned(),
                        identity: TargetIdentity {
                            volume: VolumeIdentity {
                                serial: Some("invented".to_owned()),
                                bytes: Some(1_000),
                                ..VolumeIdentity::default()
                            },
                            ..TargetIdentity::default()
                        },
                    },
                )
            })
            .unwrap()
            .unwrap()
            .result_json
            .parse()
            .unwrap();
        let get = || folder.call("devices.get", json!({ "deviceId": DeviceId::from(player) }));
        let before = get();
        assert_eq!(before["plays"]["count"], json!(0));
        // What the folder holds hangs on when it was played.
        folder.set(json!({ "rules": [{
            "syncRuleId": SyncRuleId::from(Id::from_bytes([0x53; 16])),
            "role": "in_order", "list": "tracks", "unit": "tracks",
            "query": { "filter": { "version": 1,
                "where": { "type": "played_within", "days": 30 } } },
        }] }));

        folder
            .core
            .with_library(|_, library| {
                library.start_history_rebuild(request("history.rebuild.start"), None)
            })
            .unwrap()
            .unwrap();
        let refused = |method, params| folder.outcome(method, params).unwrap_err();
        let history = refused("history.recent", json!({ "limit": 1 }));
        assert_eq!(history.kind(), ErrorCode::Unavailable);
        let page = json!({ "deviceId": DeviceId::from(player), "offset": 0, "limit": 1 });
        assert_eq!(refused("devices.plays", page), history);
        let formats = json!({ "deviceId": folder.device });
        assert_eq!(refused("devices.formats", formats), history);
        assert_eq!(get(), before);
    }

    /// `devices.set`'s `folderPurpose`, on a folder added as a plain copy.
    mod folder_purpose {
        use ritornel_contract::transcode::Mp3;
        use ritornel_contract::{DeviceFormat, DeviceHiRes, DeviceLossyTarget};
        use serde_json::json;

        use super::rig::Folder;

        fn mp3(mode: Mp3) -> DeviceFormat {
            DeviceFormat::Encode {
                target: DeviceLossyTarget::Mp3 { mode },
            }
        }

        #[test]
        fn unchanged_keeps_format_and_cover() {
            let folder = Folder::new();
            folder.set(json!({ "format": mp3(Mp3::V2), "coverPx": 300 }));
            folder.set(json!({ "folderPurpose": "plain_copy" }));
            assert_eq!(folder.settings(), (mp3(Mp3::V2), Some(300)));
        }

        #[test]
        fn changed_applies_its_defaults() {
            let folder = Folder::new();
            let plain = DeviceFormat::Lossless {
                hi_res: DeviceHiRes::AsIs,
            };
            assert_eq!(folder.settings(), (plain, Some(500)));
            folder.set(json!({ "folderPurpose": "car_stereo" }));
            assert_eq!(folder.settings(), (mp3(Mp3::V0), Some(300)));
        }

        #[test]
        fn changed_with_explicit_settings_keeps_them() {
            let folder = Folder::new();
            folder.set(json!({
                "folderPurpose": "car_stereo", "format": mp3(Mp3::V2), "coverPx": null,
            }));
            assert_eq!(folder.settings(), (mp3(Mp3::V2), None));
        }

        #[test]
        fn unchanged_with_explicit_format_keeps_that_format() {
            let folder = Folder::new();
            folder.set(json!({ "coverPx": 300 }));
            folder.set(json!({ "folderPurpose": "plain_copy", "format": mp3(Mp3::V2) }));
            assert_eq!(folder.settings(), (mp3(Mp3::V2), Some(300)));
        }
    }

    /// A device forgotten while a read of it is under way: the forget is
    /// said, and the device let go, before the library is told.
    mod forgotten {
        use ritornel_contract::{
            Device, DeviceFamily, DeviceId, DeviceList, DeviceOutcome, ErrorCode, Id, SyncRuleId,
        };
        use serde_json::{Value, json};

        use super::rig::Folder;

        /// Forgets `device` as far as a forget goes before the library is
        /// told, and gives its ID.
        fn forgetting(folder: &Folder, device: DeviceId) -> Id {
            let id = Id::from(device);
            let read = folder
                .core
                .with_library(|_, library| library.sync_target(id));
            let target = read.unwrap().unwrap().unwrap();
            let synced = folder.core.synced();
            assert!(synced.forgetting(&target).is_some());
            synced.forget(&synced.get(id).unwrap());
            id
        }

        fn not_found(answer: Result<Value, ritornel_contract::RpcError>) -> bool {
            answer.is_err_and(|error| error.kind() == ErrorCode::NotFound)
        }

        #[test]
        fn read_is_not_found_and_device_not_known_again() {
            let folder = Folder::new();
            let id = forgetting(&folder, folder.device);
            let got = folder.outcome("devices.get", json!({ "deviceId": folder.device }));
            assert!(not_found(got));
            assert!(folder.core.synced().get(id).is_none());
        }

        #[test]
        fn rpcs_on_tombstoned_device_do_not_resurrect_or_clear_tombstone() {
            let folder = Folder::new();
            let id = forgetting(&folder, folder.device);
            let cmd = |b: u8| ritornel_contract::CommandId::from(Id::from_bytes([b; 16]));

            assert!(not_found(folder.outcome(
                "devices.formats",
                json!({ "deviceId": folder.device })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.music",
                json!({ "deviceId": folder.device, "offset": 0, "limit": 10 })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.unmanaged",
                json!({ "deviceId": folder.device, "offset": 0, "limit": 10 })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.actions",
                json!({ "deviceId": folder.device, "planRevision": 1, "offset": 0, "limit": 10 })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.plays",
                json!({ "deviceId": folder.device, "offset": 0, "limit": 10 })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.set",
                json!({ "commandId": cmd(0x91), "deviceId": folder.device, "name": "zombie" })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.resolve",
                json!({
                    "commandId": cmd(0x92),
                    "deviceId": folder.device,
                    "planRevision": 1,
                    "all": "keep_library",
                })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.sync",
                json!({ "commandId": cmd(0x93), "deviceId": folder.device, "planRevision": 1 })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.eject",
                json!({ "commandId": cmd(0x94), "deviceId": folder.device })
            )));
            assert!(folder.core.synced().get(id).is_none());

            assert!(not_found(folder.outcome(
                "devices.forget",
                json!({ "commandId": cmd(0x95), "deviceId": folder.device })
            )));
            assert!(folder.core.synced().get(id).is_none());
            assert!(folder.core.synced().known_still(id).is_none());
            assert!(folder.core.synced().is_gone(id));
        }

        #[test]
        fn forgetting_rejects_duplicate_tombstone_and_rollback_restores_access() {
            let folder = Folder::new();
            let id = Id::from(folder.device);
            let target = folder
                .core
                .with_library(|_, library| library.sync_target(id))
                .unwrap()
                .unwrap()
                .unwrap();
            let synced = folder.core.synced();
            let device = synced.known_still(id).expect("device is known");
            assert!(synced.claim(&device, ritornel_contract::DeviceActivity::Reading));
            let mark = synced
                .forgetting(&target)
                .expect("first forget owns tombstone");
            assert!(
                synced.forgetting(&target).is_none(),
                "second forget must not acquire or overwrite an active tombstone"
            );
            assert!(synced.is_gone(id));
            assert!(synced.known_still(id).is_none());

            synced.not_forgotten(&target, mark);
            folder.core.device_idle(&device);
            assert!(!synced.is_gone(id));
            assert!(synced.known_still(id).is_some());
            folder.call(
                "devices.forget",
                json!({
                    "commandId": ritornel_contract::CommandId::from(Id::from_bytes([0x97; 16])),
                    "deviceId": folder.device,
                }),
            );
            assert!(synced.is_gone(id));
            assert!(synced.get(id).is_none());
        }

        #[test]
        fn extracted_outbox_event_cannot_overtake_completed_forget() {
            let folder = Folder::new();
            let id = Id::from(folder.device);
            let stale_rev = folder
                .core
                .synced()
                .held(id)
                .expect("device is known")
                .state()
                .revision();
            let stale_event = ritornel_contract::DevicesEvent {
                device_id: folder.device,
                device_revision: stale_rev,
                changed: vec![ritornel_contract::DeviceChange::State],
                run: None,
            };

            let observer = folder
                .core
                .open_session(crate::session::SessionGrant::OWNER)
                .unwrap();
            observer.subscribe(&[ritornel_contract::Topic::Devices]);

            folder.call(
                "devices.forget",
                json!({
                    "commandId": ritornel_contract::CommandId::from(Id::from_bytes([0x96; 16])),
                    "deviceId": folder.device,
                }),
            );

            // Drain the terminal forget event so queue coalescing cannot hide a
            // late outbox event.
            let drained = observer.drain();
            assert_eq!(drained.len(), 1, "expected terminal forget event");
            let ritornel_contract::Frame::Notification(note) = &drained[0] else {
                panic!("expected notification frame");
            };
            let terminal_rev = note.params.as_ref().unwrap()["deviceRevision"]
                .as_u64()
                .unwrap();
            assert!(terminal_rev > stale_rev);

            // Simulate the outbox sender resuming with an event extracted before
            // `devices.forget` ran.
            crate::devices::publish_outbox_event(&folder.core, stale_event);
            assert!(
                observer.drain().is_empty(),
                "stale outbox event must not be published after terminal forget"
            );
        }

        #[test]
        fn replayed_change_is_not_found_and_device_not_known_again() {
            let folder = Folder::new();
            let set = folder.set(json!({ "name": "renamed" }));
            let id = forgetting(&folder, folder.device);
            assert!(not_found(folder.outcome("devices.set", set)));
            assert!(folder.core.synced().get(id).is_none());
        }

        #[test]
        fn device_never_stored_is_not_known() {
            let folder = Folder::new();
            let never = DeviceId::from(Id::from_bytes([0x77; 16]));
            let got = folder.outcome("devices.get", json!({ "deviceId": never }));
            assert!(not_found(got));
            assert!(folder.core.synced().get(Id::from(never)).is_none());
        }

        /// Gives a new device called `name` a rule.
        fn ruled(folder: &Folder, name: &str) -> DeviceId {
            let device = folder.add(name);
            let rule = json!({
                "syncRuleId": SyncRuleId::from(Id::from_bytes([0x51; 16])),
                "role": "in_order", "list": "albums", "query": {}, "unit": "albums",
            });
            folder.set_of(device, json!({ "rules": [rule] }));
            device
        }

        fn library_db(folder: &Folder) -> rusqlite::Connection {
            let data = folder.scratch.path().join("data");
            rusqlite::Connection::open(data.join("library.db")).unwrap()
        }

        fn listed(folder: &Folder) -> Vec<Device> {
            let listed = folder.call("devices.list", json!({}));
            serde_json::from_value::<DeviceList>(listed)
                .unwrap()
                .devices
        }

        /// A device whose rule's filter does not read is left out, as is one
        /// forgotten since the list was read, and the healthy one is listed.
        #[test]
        fn list_leaves_out_forgotten_and_unreadable_devices() {
            let folder = Folder::new();
            let gone = folder.add("gone");
            let spoiled = ruled(&folder, "spoiled");
            let spoil = r#"UPDATE sync_rule SET query_json = json_set(
                query_json, '$.query.filter', json('{"version":1,"where":{"type":"by_mood"}}'))"#;
            assert_eq!(library_db(&folder).execute(spoil, []).unwrap(), 1);
            let got = folder.outcome("devices.get", json!({ "deviceId": spoiled }));
            assert!(got.is_err());
            forgetting(&folder, gone);
            let listed: Vec<_> = listed(&folder).iter().map(|d| d.device_id).collect();
            assert_eq!(listed, [folder.device]);
            assert!(folder.core.synced().get(Id::from(gone)).is_none());
        }

        /// Words this server does not know, in a device's family, its rule
        /// and its last run, are shown as they are stored.
        #[test]
        fn unknown_stored_words_are_shown_as_stored() {
            let folder = Folder::new();
            let melted = ruled(&folder, "melted");
            let db = library_db(&folder);
            db.execute_batch(
                r#"UPDATE device SET family = 'minidisc' WHERE name = 'melted';
                UPDATE sync_rule SET query_json = replace(query_json, '"albums"', '"playlists"');
                INSERT INTO sync_run (public_uuid, device_id, command_uuid, job_uuid,
                    host_server_id, plan_revision, library_revision, begin_again, accept_cut,
                    skip_retags, outcome, error_code, opened_at_ms, ended_at_ms, rev)
                SELECT randomblob(16), d.id, randomblob(16), randomblob(16),
                    (SELECT id FROM server LIMIT 1), 1, 1, 0, 0, 0, 'failed', 'melted', 1, 2, 1
                FROM device d WHERE d.name = 'melted';"#,
            )
            .unwrap();
            let listed = listed(&folder);
            assert_eq!(listed.len(), 2);
            let shown = listed.iter().find(|d| d.device_id == melted).unwrap();
            assert_eq!(shown.family, DeviceFamily::parse("minidisc"));
            let last = shown.last_sync.as_ref().unwrap();
            assert_eq!(last.outcome, DeviceOutcome::Failed);
            let got = folder.call("devices.get", json!({ "deviceId": melted }));
            assert_eq!(got["rules"][0]["list"], "playlists");
        }
    }
}
