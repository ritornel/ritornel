//! What is known of the devices: the list, the one chosen, and what is asked
//! of them. It lives as long as the window, so that the title bar's badge
//! and a run's progress need no page open ("Devices" in
//! docs/internals/desktop.md).
//!
//! Events are hints. What one names is read again, one read of a kind at a
//! time: a hint that comes during a read has it made once more when it ends,
//! and choosing another device drops the reads of the last, so that no late
//! answer is shown as another's. What was read stays until the next read
//! lands, and a read that failed says so beside it.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use gpui::{Context, Entity, Subscription, Task};
use ritornel_client::{Client, Error, idempotency_key};
use ritornel_contract::methods::{
    DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget, DevicesFormats, DevicesGet,
    DevicesList, DevicesMusic, DevicesPlays, DevicesResolve, DevicesSet, DevicesSync,
    DevicesUnmanaged, JobsCancel, ListClose, ListOpen, Method,
};
use ritornel_contract::{
    AddSyncFolderParams, ErrorCode, Event, Id, JobCancelParams, ListOpenParams, NoParams, Patch,
    Predicate, ResolveSyncDeviceParams, Row, SetSyncDeviceParams, SyncDevice, SyncDeviceActionKind,
    SyncDeviceActionState, SyncDeviceActionsParams, SyncDeviceActivity, SyncDeviceAttentionLevel,
    SyncDeviceChange, SyncDeviceChoice, SyncDeviceCommandParams, SyncDeviceDetail,
    SyncDeviceFormatOffer, SyncDeviceGroupBy, SyncDeviceIcon, SyncDeviceKind,
    SyncDeviceMusicParams, SyncDeviceMusicRow, SyncDeviceMusicTrackRow, SyncDeviceOutcome,
    SyncDevicePageParams, SyncDeviceParams, SyncDevicePlay, SyncDevicePurpose,
    SyncDeviceResolution, SyncDeviceRow, SyncDeviceRule, SyncDeviceRuleSpec, SyncDeviceRun,
    SyncDeviceRunState, SyncDeviceSettings, SyncDeviceSetup, SyncDeviceStepName,
    SyncDeviceStepState, SyncDeviceSyncParams, SyncDeviceTrackRow, SyncDeviceUnmanagedFile,
    SyncDevicesEvent, Topic, ViewParams, Window as ListRows,
};

use super::words;
use crate::link::{Link, LinkEvent};
use crate::net::Net;
use crate::notices::Notices;
use crate::problem::Problem;
use crate::theme::Status;

/// Ejecting, forgetting, or probing formats on a USB/MTP device can stall while
/// the OS flushes I/O. Leaves headroom over the satellite's 90s hub wait.
const DEVICE_IO_TIMEOUT: Duration = Duration::from_secs(95);

/// How many rows are read at first, and more each time they are asked for.
pub(crate) const PAGE: u64 = 100;
/// The most rows one call is asked for.
const MOST: u64 = ritornel_contract::MAX_SYNC_DEVICE_ROWS;
/// How long a read that was hinted at during the last one waits, so that a
/// run's progress is read a few times a second at most.
const SPACING: Duration = Duration::from_millis(250);

/// What a test lets run out for such a read to be made.
#[cfg(test)]
pub(crate) const PAGE_SPACING_FOR_TESTS: Duration = SPACING;

/// A read made one at a time: while one is under way, another asked for is
/// made when it ends. Dropped, its answer is never taken.
#[derive(Default)]
struct Reading {
    under_way: Option<Task<()>>,
    again: bool,
}

impl Reading {
    /// Whether one may begin now. One under way is made again instead.
    fn begins(&mut self) -> bool {
        self.again = self.under_way.is_some();
        !self.again
    }

    /// The one under way has ended: whether it is to be made again.
    fn ends(&mut self) -> bool {
        self.under_way = None;
        std::mem::take(&mut self.again)
    }
}

/// The parts of a device's page: each has a tile that says how it stands,
/// and the one chosen is listed under them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    /// What a sync would do, or while one runs, what is left of it.
    Changes,
    /// The music on it, and the files that are not Ritornel's.
    OnDevice,
    /// What decides the music, and the form it is sent in.
    Rules,
    /// What was played on it.
    History,
}

/// Which actions are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Shown {
    All,
    Kind(SyncDeviceActionKind),
    /// Of the last run: what failed, or what is not known to have been done.
    State(SyncDeviceActionState),
}

/// Whose actions are listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Whose {
    Plan(u64),
    Run(Id),
}

/// The tracks of an open group.
#[derive(Debug, Clone)]
pub(crate) struct Group<T> {
    pub(crate) rows: Vec<T>,
    pub(crate) total: u64,
}

/// The actions listed, as last read.
#[derive(Debug, Clone)]
pub(crate) struct Rows {
    pub(crate) whose: Whose,
    pub(crate) total: u64,
    pub(crate) rows: Vec<SyncDeviceRow>,
    pub(crate) groups: BTreeMap<String, Group<SyncDeviceTrackRow>>,
}

/// The music on a device, as last read.
#[derive(Debug, Clone)]
pub(crate) struct Music {
    pub(crate) total: u64,
    pub(crate) rows: Vec<SyncDeviceMusicRow>,
    pub(crate) groups: BTreeMap<String, Group<SyncDeviceMusicTrackRow>>,
}

/// The inputs that decide what each format comes to: the plan and its
/// room/settings inputs, plus a counter bumped on every `Plan` event so even a
/// same-revision replan refreshes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FormatKey {
    plan: Option<u64>,
    epoch: u64,
    cover_px: Option<u32>,
    id3v1: bool,
    reserve_bytes: Option<u64>,
    limit_bytes: Option<u64>,
    folder_purpose: Option<SyncDevicePurpose>,
    capacity_bytes: Option<u64>,
    managed_bytes: Option<u64>,
    unmanaged_bytes: Option<u64>,
    free_bytes: Option<u64>,
    wanted_tracks: Option<u64>,
    wanted_bytes: Option<u64>,
}

/// What each format would come to, as last read, and the inputs it was read
/// beside: another plan's or room's are not this one's.
struct Formats {
    of: FormatKey,
    read: Result<Vec<SyncDeviceFormatOffer>, String>,
}

/// What is done with the formats once they are read.
type Offered = Box<dyn FnOnce(Vec<SyncDeviceFormatOffer>, &mut gpui::AsyncApp)>;

/// A list read a page at a time from its start.
pub(crate) struct Pages<T> {
    pub(crate) read: Option<(u64, Vec<T>)>,
    pub(crate) problem: Option<Problem>,
    /// How many are wanted.
    want: u64,
    reading: Reading,
}

impl<T> Default for Pages<T> {
    fn default() -> Self {
        Self {
            read: None,
            problem: None,
            want: PAGE,
            reading: Reading::default(),
        }
    }
}

/// What is being asked of a device, which then takes no other command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doing {
    Starting,
    Stopping,
    Ejecting,
    Forgetting,
    Resolving,
}

/// What the last run of a device left that can be looked through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Left {
    run: Id,
    pub(crate) failed: u64,
    pub(crate) in_doubt: u64,
    /// Whether both could be counted. Otherwise they are counted again with
    /// the next read.
    counted: bool,
}

impl Left {
    fn of(&self, state: SyncDeviceActionState) -> u64 {
        match state {
            SyncDeviceActionState::InDoubt => self.in_doubt,
            _ => self.failed,
        }
    }
}

/// A run as the last event had it.
#[derive(Debug, Clone)]
struct Live {
    revision: u64,
    run: SyncDeviceRun,
    /// Whether the device has been read since and said less.
    behind: bool,
}

/// The device chosen.
pub(crate) struct Open {
    pub(crate) id: Id,
    pub(crate) detail: Option<SyncDeviceDetail>,
    /// Whether that was read through this session, so that its revision
    /// tells what is newer.
    read_here: bool,
    /// The run of the last event heard through this session, and the
    /// revision it was said at.
    live: Option<Live>,
    pub(crate) problem: Option<Problem>,
    reading: Reading,
    /// The part chosen by its tile.
    view: Option<View>,
    /// The part a device opens on, where the work is: settled as it is first
    /// read, and again as a run begins or ends.
    auto: Option<View>,
    /// Whether a run was under way when that was settled.
    ran: bool,
    pub(crate) shown: Shown,
    pub(crate) group_by: SyncDeviceGroupBy,
    pub(crate) rows: Option<Rows>,
    pub(crate) rows_problem: Option<Problem>,
    rows_reading: Reading,
    /// How many rows are wanted.
    want: u64,
    /// The groups that are open.
    pub(crate) expanded: BTreeSet<String>,
    /// A plan whose rows the server said it no longer has: they are not
    /// asked for again until it names another.
    gone: Option<u64>,
    pub(crate) left: Option<Left>,
    /// The plan revision and last observed run for which retags are skipped,
    /// if the person chose so.
    skip_retags: Option<(u64, Option<Id>)>,
    /// Whether the plan changed under the person as they acted on it.
    pub(crate) plan_changed: bool,
    /// The music on it, once it is looked at.
    pub(crate) music: Option<Music>,
    pub(crate) music_problem: Option<Problem>,
    music_reading: Reading,
    /// What it is grouped by, how many rows are wanted, and the groups open.
    pub(crate) music_by: SyncDeviceGroupBy,
    music_want: u64,
    pub(crate) music_expanded: BTreeSet<String>,
    /// Whether the files that are not Ritornel's are listed in its place.
    pub(crate) other_files: bool,
    pub(crate) plays: Pages<SyncDevicePlay>,
    /// The files on it that are not Ritornel's, once they are looked at.
    pub(crate) unmanaged: Option<Pages<SyncDeviceUnmanagedFile>>,
    /// What each format comes to, read ahead of its menu.
    formats: Option<Formats>,
    /// Bumped on every `Plan` event so even a same-revision replan refreshes
    /// the offered formats.
    formats_epoch: u64,
    formats_reading: Reading,
    /// The menu that waits for them.
    formats_then: Option<Offered>,
    /// What the one thing each source names is called.
    pub(crate) names: HashMap<Id, String>,
    /// The names being read, or that were read and are not there.
    naming: HashMap<Id, Task<()>>,
}

/// Changes to one device's settings: sent one at a time in order, and shown
/// as made until what the server then has is read. They are the device's,
/// whichever is chosen meanwhile.
#[derive(Default)]
struct Sets {
    queue: VecDeque<SetSyncDeviceParams>,
    sending: bool,
    /// Moves with every change made, so that a read begun before one, and
    /// landing after it was answered, is not taken for what came of it.
    made: u64,
    /// Expected `rules_revision` for the next rule edit queued on top of this
    /// local overlay, pinned when the first rule edit is created so an
    /// intermediate refresh cannot silently overwrite concurrent server edits.
    rules_revision: Option<u64>,
    settings: Option<SyncDeviceSettings>,
    rules: Option<Vec<SyncDeviceRuleSpec>>,
    name: Option<String>,
    icon: Option<Option<String>>,
}

impl Sets {
    /// Which changes a read begun now shows the outcome of: all so far, or
    /// `None` while one is yet to be answered.
    fn settled(&self) -> Option<u64> {
        (!self.sending && self.queue.is_empty()).then_some(self.made)
    }

    /// Nothing is shown as changed any more.
    fn shown(&mut self) {
        self.rules_revision = None;
        self.settings = None;
        self.rules = None;
        self.name = None;
        self.icon = None;
    }
}

impl Open {
    fn new(id: Id) -> Self {
        Self {
            id,
            detail: None,
            read_here: false,
            live: None,
            problem: None,
            reading: Reading::default(),
            view: None,
            auto: None,
            ran: false,
            shown: Shown::All,
            group_by: SyncDeviceGroupBy::Album,
            rows: None,
            rows_problem: None,
            rows_reading: Reading::default(),
            want: PAGE,
            expanded: BTreeSet::new(),
            gone: None,
            left: None,
            skip_retags: None,
            plan_changed: false,
            music: None,
            music_problem: None,
            music_reading: Reading::default(),
            music_by: SyncDeviceGroupBy::Album,
            music_want: PAGE,
            music_expanded: BTreeSet::new(),
            other_files: false,
            plays: Pages::default(),
            unmanaged: None,
            formats: None,
            formats_epoch: 0,
            formats_reading: Reading::default(),
            formats_then: None,
            names: HashMap::new(),
            naming: HashMap::new(),
        }
    }

    /// A device as it was read, with nothing else known of it, for tests of
    /// what is said of one.
    #[cfg(test)]
    pub(crate) fn for_tests(detail: SyncDeviceDetail) -> Self {
        Self {
            detail: Some(detail),
            ..Self::new(Id::from_bytes([0; 16]))
        }
    }

    /// The part shown: the one chosen, or the one the device opened on. A
    /// folder has no history.
    pub(crate) fn view(&self) -> View {
        let plays = self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.capabilities.plays);
        let auto = self
            .auto
            .unwrap_or_else(|| self.detail.as_ref().map_or(View::OnDevice, opens_on));
        match self.view.unwrap_or(auto) {
            View::History if !plays => auto,
            view => view,
        }
    }

    /// Settles the part a device opens on, as it is first read and as a run
    /// begins or ends. Between those it stays, whatever else changes, so that
    /// nothing moves under the person.
    fn settle(&mut self) {
        let Some(detail) = &self.detail else {
            return;
        };
        let running = self.running().is_some();
        if running {
            self.skip_retags = None;
        }
        // Right after a run ends, or while a ready device is being read with
        // no plan yet, hold the automatic view choice until the fresh plan
        // lands or the device returns to Idle so a stopped or partial run
        // never bounces to On device and choosing a device mid-read still
        // settles on Changes once its plan arrives.
        let waiting_for_plan = !running
            && detail.plan.is_none()
            && matches!(
                detail.device.activity,
                SyncDeviceActivity::Syncing | SyncDeviceActivity::Reading
            )
            && (self.ran || (self.auto.is_none() && detail.device.setup == SyncDeviceSetup::Ready));
        if waiting_for_plan {
            return;
        }
        if self.auto.is_none() || running != self.ran {
            self.auto = Some(opens_on(detail));
        }
        self.ran = running;
    }

    /// What each format would come to, where that was read beside the current
    /// plan and its room/settings inputs.
    pub(crate) fn formats(&self) -> Option<&[SyncDeviceFormatOffer]> {
        let key = self.format_key();
        let formats = self.formats.as_ref().filter(|formats| formats.of == key)?;
        formats.read.as_deref().ok()
    }

    /// Whether the formats' menu waits for them to be read.
    pub(crate) fn formats_awaited(&self) -> bool {
        self.formats_then.is_some()
    }

    /// The revision of the plan shown.
    fn plan(&self) -> Option<u64> {
        let plan = self.detail.as_ref()?.plan.as_ref()?;
        Some(plan.plan_revision)
    }

    /// The plan revision and latest observed run that `skip_retags` is bound to.
    fn skip_retags_key(&self) -> Option<(u64, Option<Id>)> {
        let plan = self.plan()?;
        let run = self
            .detail
            .as_ref()
            .and_then(|detail| detail.run.as_ref().map(|run| run.run_id));
        Some((plan, run))
    }

    /// Whether retags are skipped for the plan currently shown.
    pub(crate) fn skips_retags(&self) -> bool {
        self.skip_retags_key()
            .is_some_and(|key| self.skip_retags == Some(key))
    }

    /// The inputs that decide what each format comes to.
    fn format_key(&self) -> FormatKey {
        let detail = self.detail.as_ref();
        let settings = detail.map(|detail| &detail.settings);
        let room = detail.and_then(|detail| detail.room.as_ref());
        let plan = detail.and_then(|detail| detail.plan.as_ref());
        FormatKey {
            plan: plan.map(|plan| plan.plan_revision),
            epoch: self.formats_epoch,
            cover_px: settings.and_then(|settings| settings.cover_px),
            id3v1: settings.is_some_and(|settings| settings.id3v1),
            reserve_bytes: settings.and_then(|settings| settings.reserve_bytes),
            limit_bytes: settings.and_then(|settings| settings.limit_bytes),
            folder_purpose: settings.and_then(|settings| settings.folder_purpose),
            capacity_bytes: room.map(|room| room.capacity_bytes),
            managed_bytes: room.map(|room| room.now.managed_bytes),
            unmanaged_bytes: room.map(|room| room.now.unmanaged_bytes),
            free_bytes: room.map(|room| room.now.free_bytes),
            wanted_tracks: plan.map(|plan| plan.wanted.tracks),
            wanted_bytes: plan.map(|plan| plan.wanted.bytes),
        }
    }

    /// Whether the rows listed leave out what a run has done: while one is
    /// under way, what is done is no longer a change to come.
    fn leaves_out_done(&self) -> bool {
        self.running().is_some() && !matches!(self.shown, Shown::State(_))
    }

    /// What the actions are grouped by. A choice is made, and a reason said,
    /// for one track at a time.
    pub(crate) fn grouped(&self) -> SyncDeviceGroupBy {
        match self.shown {
            Shown::Kind(SyncDeviceActionKind::Conflict) | Shown::State(_) => {
                SyncDeviceGroupBy::Track
            }
            _ => self.group_by,
        }
    }

    /// The run under way.
    pub(crate) fn running(&self) -> Option<&SyncDeviceRun> {
        self.detail
            .as_ref()?
            .run
            .as_ref()
            .filter(|run| run.state != SyncDeviceRunState::Ended)
    }

    /// Takes in a run as an event has it, unless what is shown is newer: an
    /// event may be taken up after a read that was answered later. Returns
    /// whether it was taken.
    fn hear(&mut self, revision: u64, run: &SyncDeviceRun) -> bool {
        let Some(detail) = &mut self.detail else {
            return false;
        };
        let older = self.read_here && revision < detail.device.device_revision
            || self
                .live
                .as_ref()
                .is_some_and(|live| revision < live.revision);
        let over = detail
            .run
            .as_ref()
            .is_some_and(|now| now.run_id == run.run_id && now.state == SyncDeviceRunState::Ended);
        if older || over {
            return false;
        }
        detail.run = Some(run.clone());
        self.live = Some(Live {
            revision,
            run: run.clone(),
            behind: false,
        });
        // One that has begun is where the work is. One that has ended is
        // settled with the read that follows, which says how it then stands.
        if self.running().is_some() {
            self.settle();
        }
        true
    }

    /// Whose actions are to be listed.
    pub(crate) fn whose(&self) -> Option<Whose> {
        let detail = self.detail.as_ref()?;
        if let Shown::State(_) = self.shown {
            return detail.run.as_ref().map(|run| Whose::Run(run.run_id));
        }
        // A run has rows of its own once it has settled on them.
        if let Some(run) = self.running()
            && run.steps.iter().any(|step| {
                matches!(
                    step.step,
                    SyncDeviceStepName::Copy | SyncDeviceStepName::Finish
                ) && step.state != SyncDeviceStepState::ToCome
            })
        {
            return Some(Whose::Run(run.run_id));
        }
        detail
            .plan
            .as_ref()
            .map(|plan| Whose::Plan(plan.plan_revision))
    }
}

/// The part a device opens on, where the work is: Changes while a run is under
/// way, its rules before it is set up, Changes while anything is to be done,
/// went wrong, or the plan is absent after an unfinished run, and otherwise
/// what is on it.
fn opens_on(detail: &SyncDeviceDetail) -> View {
    let running = detail
        .run
        .as_ref()
        .is_some_and(|run| run.state != SyncDeviceRunState::Ended);
    if running {
        return View::Changes;
    }
    if detail.device.setup == SyncDeviceSetup::New {
        return View::Rules;
    }
    let pending = detail
        .plan
        .as_ref()
        .is_some_and(|plan| super::changes::all(&plan.counts) > 0);
    let asks = detail.device.attention.level != SyncDeviceAttentionLevel::None;
    let unfinished = detail.plan.is_none()
        && detail.run.as_ref().is_some_and(|run| {
            !matches!(
                run.outcome,
                Some(SyncDeviceOutcome::Complete | SyncDeviceOutcome::NotStarted)
            )
        });
    if pending || asks || unfinished {
        View::Changes
    } else {
        View::OnDevice
    }
}

/// What the page's main button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Primary {
    /// First-time setup and sync of a new device.
    SetUp,
    /// Re-initialise storage on an existing device whose marker is behind,
    /// replaced, or foreign.
    StartFresh,
    Sync,
    Stop,
    /// Stop ignoring it.
    Use,
}

/// The main button, whether it can be pressed, and whether it is at work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MainButton {
    pub(crate) does: Primary,
    pub(crate) enabled: bool,
    pub(crate) busy: bool,
}

impl MainButton {
    pub(crate) fn label(self) -> &'static str {
        match self.does {
            Primary::SetUp => "Set up and sync",
            Primary::StartFresh => "Start fresh",
            Primary::Sync => "Sync",
            Primary::Stop => "Stop",
            Primary::Use => "Stop ignoring",
        }
    }

    /// The button of a device being asked to do `doing`. A sync is only
    /// asked for on a plan made from the device as it is now, while nothing
    /// else is done with it.
    pub(crate) fn of(detail: &SyncDeviceDetail, doing: Option<Doing>, skip_retags: bool) -> Self {
        let run = detail
            .run
            .as_ref()
            .filter(|run| run.state != SyncDeviceRunState::Ended);
        if let Some(run) = run {
            let stopping =
                run.state == SyncDeviceRunState::Stopping || doing == Some(Doing::Stopping);
            return Self {
                does: Primary::Stop,
                enabled: doing.is_none() && !stopping,
                busy: stopping,
            };
        }
        if detail.device.setup == SyncDeviceSetup::Ignored {
            return Self {
                does: Primary::Use,
                enabled: doing.is_none(),
                busy: false,
            };
        }
        let does = if detail.device.setup == SyncDeviceSetup::New {
            Primary::SetUp
        } else if detail.start.requires_begin_again {
            Primary::StartFresh
        } else {
            Primary::Sync
        };
        let nothing_left = skip_retags
            && !detail.start.requires_begin_again
            && detail
                .plan
                .as_ref()
                .is_some_and(|plan| super::changes::only_retags(&plan.counts));
        Self {
            does,
            enabled: doing.is_none()
                && may_sync(detail)
                && !asks_about_cut(detail)
                && !nothing_left,
            busy: doing == Some(Doing::Starting),
        }
    }
}

/// Whether a sync of the plan shown may be asked for.
pub(crate) fn may_sync(detail: &SyncDeviceDetail) -> bool {
    detail.start.can_sync && detail.device.connection.problem.is_none()
}

/// Whether what is wanted does not fit, and the person is asked before only
/// what fits is synced.
pub(crate) fn asks_about_cut(detail: &SyncDeviceDetail) -> bool {
    detail.start.requires_accept_cut
}

/// Whether a device can be ejected now. `None` where it never is.
pub(crate) fn may_eject(detail: &SyncDeviceDetail, doing: Option<Doing>) -> Option<bool> {
    detail.capabilities.eject.then(|| {
        doing.is_none()
            && detail.device.connection.attached
            && detail.device.activity == SyncDeviceActivity::Idle
            && detail
                .run
                .as_ref()
                .is_none_or(|run| run.state == SyncDeviceRunState::Ended)
    })
}

/// Whether a device can be ignored or forgotten now.
pub(crate) fn may_let_go(detail: &SyncDeviceDetail, doing: Option<Doing>) -> bool {
    doing.is_none()
        && detail.device.activity == SyncDeviceActivity::Idle
        && detail
            .run
            .as_ref()
            .is_none_or(|run| run.state == SyncDeviceRunState::Ended)
}

/// Whether an event only says how far a run already shown has come: the
/// same run, at the same step, and nothing else of its device. A read would
/// say no more.
fn only_progress(
    event: &SyncDevicesEvent,
    device: &SyncDevice,
    run: Option<&SyncDeviceRun>,
) -> bool {
    let Some(said) = &event.run else {
        return false;
    };
    device.activity == SyncDeviceActivity::Syncing
        && event
            .changed
            .iter()
            .all(|what| matches!(what, SyncDeviceChange::State | SyncDeviceChange::Actions))
        && run.is_none_or(|run| {
            run.run_id == said.run_id && run.state == said.state && run.steps == said.steps
        })
}

/// The devices as the column has them: players, then folders, and those
/// ignored last, each by name.
pub(crate) fn in_order(devices: &[SyncDevice]) -> Vec<&SyncDevice> {
    let mut sorted: Vec<&SyncDevice> = devices.iter().collect();
    sorted.sort_by_cached_key(|device| {
        (
            device.setup == SyncDeviceSetup::Ignored,
            device.kind == SyncDeviceKind::Folder,
            device.name.to_lowercase(),
            device.device_id,
        )
    });
    sorted
}

/// The worst of what the devices ask for, for the tab's badge. One that is
/// only new is announced by its place in the list, not by a badge.
pub(crate) fn badge(devices: &[SyncDevice]) -> Option<Status> {
    let mut worst = None;
    for device in devices {
        match device.attention.level {
            SyncDeviceAttentionLevel::Failed => return Some(Status::Fail),
            SyncDeviceAttentionLevel::NeedsYou => worst = Some(Status::Need),
            SyncDeviceAttentionLevel::None => {}
        }
    }
    worst
}

/// Keeps that a device's last run wrote something since it was connected.
fn note_written(written: &mut HashMap<Id, i64>, device: &SyncDevice) {
    if let (Some(since), Some(last)) = (device.connection.since_ms, device.last_sync)
        && device.connection.attached
        && last.actions_done > 0
        && since <= last.at_ms
    {
        written.insert(device.device_id, since);
    }
}

pub(crate) struct Devices {
    link: Entity<Link>,
    notices: Entity<Notices>,
    net: Option<Arc<Net>>,
    pub(crate) list: Option<Vec<SyncDevice>>,
    /// Whether `list` was read through the current session, so its revisions
    /// can be compared against `devices.get` answers.
    list_here: bool,
    pub(crate) list_problem: Option<Problem>,
    list_reading: Reading,
    pub(crate) open: Option<Open>,
    /// Whether the page is on screen: behind another, or closed, it reads
    /// nothing but the list.
    watched: bool,
    /// Whether the chosen device changed while it was not.
    missed: bool,
    doing: HashMap<Id, Doing>,
    /// How far each device's run has come, as its last event had it: the
    /// bytes written and those there are to write.
    progress: HashMap<Id, (u64, u64)>,
    /// The connection of each device that a run was last seen to have written
    /// in, by when that began: a later run that wrote nothing is then the
    /// last, and what was written is still there.
    written: HashMap<Id, i64>,
    /// The changes of settings on their way, by device.
    sets: HashMap<Id, Sets>,
    /// Whether the server last known syncs devices.
    offered: bool,
    /// Whether a folder is being added.
    pub(crate) adding: bool,
    /// How many commands are yet to be answered, of sessions that have ended
    /// too, for tests to wait for.
    #[cfg(test)]
    sent: usize,
    _link: Subscription,
}

impl Devices {
    pub(crate) fn new(
        link: &Entity<Link>,
        notices: Entity<Notices>,
        cx: &mut Context<Self>,
    ) -> Self {
        let followed = cx.subscribe(
            link,
            |devices: &mut Self, _, event: &LinkEvent, cx| match event {
                LinkEvent::Connected(net) => devices.connected(Arc::clone(net), cx),
                LinkEvent::Restated(net) => devices.restated(Arc::clone(net), cx),
                LinkEvent::Away => {
                    devices.net = None;
                    devices.doing.clear();
                    devices.adding = false;
                    cx.notify();
                }
                LinkEvent::Server(Event::Devices(event)) => devices.heard(event, cx),
                LinkEvent::Server(_) => {}
            },
        );
        let net = link.read(cx).net();
        let mut devices = Self {
            link: link.clone(),
            notices,
            net: None,
            list: None,
            list_here: false,
            list_problem: None,
            list_reading: Reading::default(),
            open: None,
            watched: false,
            missed: false,
            doing: HashMap::new(),
            progress: HashMap::new(),
            written: HashMap::new(),
            sets: HashMap::new(),
            offered: true,
            adding: false,
            #[cfg(test)]
            sent: 0,
            _link: followed,
        };
        if let Some(net) = net {
            devices.connected(net, cx);
        }
        devices
    }

    pub(crate) fn link(&self) -> &Entity<Link> {
        &self.link
    }

    pub(crate) fn net(&self) -> Option<&Arc<Net>> {
        self.net.as_ref()
    }

    /// Whether the server syncs devices. With no session, what was last
    /// known of it: the tab does not come and go with the connection.
    pub(crate) fn offered(&self) -> bool {
        self.offered
    }

    /// The hub a device is on, where this server is not it.
    pub(crate) fn host_name(&self, device: &SyncDevice) -> Option<String> {
        let hub = self.net.as_ref()?.hub.as_ref()?;
        (device.connection.attached && device.connection.host_server_id == Some(hub.server_id))
            .then(|| hub.name.clone())
    }

    /// Whether this session may change anything.
    pub(crate) fn may_change(&self) -> bool {
        self.net.as_ref().is_some_and(|net| net.changes_library)
    }

    /// Whether a folder can be added from here: it is on the server called,
    /// and a satellite adds none.
    pub(crate) fn may_add(&self) -> bool {
        self.net.as_ref().is_some_and(|net| {
            net.devices
                && net.changes_library
                && net.manages_folders
                && net.role != ritornel_contract::ServerRole::Satellite
        })
    }

    pub(crate) fn badge(&self) -> Option<Status> {
        if !self.offered() {
            return None;
        }
        badge(self.list.as_deref()?)
    }

    /// Whether anything asked of the server is yet to be taken in.
    #[cfg(test)]
    pub(crate) fn waits(&self) -> bool {
        let reading = |reading: &Reading| reading.under_way.is_some();
        self.sent > 0
            || !self.doing.is_empty()
            || self.adding
            || reading(&self.list_reading)
            || self.open.as_ref().is_some_and(|open| {
                reading(&open.reading)
                    || reading(&open.rows_reading)
                    || reading(&open.music_reading)
                    || reading(&open.formats_reading)
                    || reading(&open.plays.reading)
                    || open
                        .unmanaged
                        .as_ref()
                        .is_some_and(|pages| reading(&pages.reading))
            })
            || self.changing()
    }

    /// Whether changes of a device's settings are kept.
    #[cfg(test)]
    pub(crate) fn keeps_changes(&self, id: Id) -> bool {
        self.sets.contains_key(&id)
    }

    /// Whether a change of settings is yet to be answered.
    #[cfg(test)]
    pub(crate) fn changing(&self) -> bool {
        self.sets.values().any(|sets| sets.settled().is_none())
    }

    /// What is being asked of the device chosen.
    pub(crate) fn doing(&self) -> Option<Doing> {
        self.doing.get(&self.open.as_ref()?.id).copied()
    }

    /// How far a device's sync has come, from 0 to 100, once it is known how
    /// much there is to write or change.
    pub(crate) fn percent(&self, device: Id) -> Option<u64> {
        let open = self.open.as_ref().filter(|open| open.id == device);
        let (done, total) = match open.and_then(Open::running) {
            Some(run) => words::run_progress(run),
            None => self.progress.get(&device).copied()?,
        };
        (total > 0).then(|| (done.min(total) as f64 / total as f64 * 100.).floor() as u64)
    }

    /// The settings of the device chosen as they are shown: with what was
    /// just changed.
    pub(crate) fn settings(&self) -> Option<&SyncDeviceSettings> {
        let open = self.open.as_ref()?;
        self.sets
            .get(&open.id)
            .and_then(|sets| sets.settings.as_ref())
            .or(open.detail.as_ref().map(|detail| &detail.settings))
    }

    /// Its rules as they are shown, with what each comes to where that is
    /// known.
    pub(crate) fn rules(&self) -> Vec<(SyncDeviceRuleSpec, Option<&SyncDeviceRule>)> {
        let Some((id, detail)) = self
            .open
            .as_ref()
            .and_then(|open| Some((open.id, open.detail.as_ref()?)))
        else {
            return Vec::new();
        };
        let changed = self.sets.get(&id).and_then(|sets| sets.rules.as_ref());
        let Some(specs) = changed else {
            return detail
                .rules
                .iter()
                .map(|rule| (rule.spec.clone(), Some(rule)))
                .collect();
        };
        // What a rule came to is not what it comes to once it is changed.
        specs
            .iter()
            .map(|spec| {
                let read = detail.rules.iter().find(|rule| rule.spec == *spec);
                (spec.clone(), read)
            })
            .collect()
    }

    /// A device's name as it is shown.
    pub(crate) fn name(&self, device: &SyncDevice) -> String {
        self.sets
            .get(&device.device_id)
            .and_then(|sets| sets.name.clone())
            .unwrap_or_else(|| device.name.clone())
    }

    /// A device's drawing as it is shown.
    pub(crate) fn icon(&self, device: &SyncDevice) -> SyncDeviceIcon {
        let mut icon = device.icon.clone();
        let sets = self.sets.get(&device.device_id);
        if let Some(key) = sets.and_then(|sets| sets.icon.clone()) {
            icon.key = key;
        }
        icon
    }

    fn connected(&mut self, net: Arc<Net>, cx: &mut Context<Self>) {
        let devices = net.devices;
        self.offered = devices;
        self.net = Some(net);
        self.doing.clear();
        self.progress.clear();
        self.sets.clear();
        self.adding = false;
        // Nothing read through the last session is taken now.
        self.list_here = false;
        self.list_reading = Reading::default();
        if let Some(open) = &mut self.open {
            open.reading = Reading::default();
            open.rows_reading = Reading::default();
            open.music_reading = Reading::default();
            open.plays.reading = Reading::default();
            if let Some(unmanaged) = &mut open.unmanaged {
                unmanaged.reading = Reading::default();
            }
            open.naming.clear();
            open.formats = None;
            open.formats_reading = Reading::default();
            open.formats_then = None;
            open.gone = None;
            // Another server, or the same begun again, counts from elsewhere.
            open.read_here = false;
            open.live = None;
        }
        if devices {
            self.read_all(cx);
        } else {
            self.list = None;
            self.list_problem = None;
            self.open = None;
        }
        cx.notify();
    }

    /// The same server, with what it now says of itself: one that became a
    /// hub or a satellite syncs devices from now on, and a hub that is back
    /// is asked again.
    fn restated(&mut self, net: Arc<Net>, cx: &mut Context<Self>) {
        let before = self.net.replace(Arc::clone(&net));
        self.offered = net.devices;
        let began = net.devices && before.as_ref().is_some_and(|before| !before.devices);
        let back = before
            .as_ref()
            .is_some_and(|before| crate::away::back(before, &net));
        if began {
            // It was not followed as the session began.
            let client = Arc::clone(&net.client);
            net.rt().spawn(async move {
                let _ = client.subscribe(&[Topic::Devices]).await;
            });
        }
        if back {
            // The hub may have begun again while it was away.
            self.list_here = false;
            if let Some(open) = &mut self.open {
                open.read_here = false;
                open.live = None;
            }
        }
        if began || back {
            self.read_all(cx);
        }
        cx.notify();
    }

    /// Something of a device changed.
    pub(crate) fn heard(&mut self, event: &SyncDevicesEvent, cx: &mut Context<Self>) {
        let before = self.percent(event.device_id);
        match event
            .run
            .as_ref()
            .filter(|run| run.state != SyncDeviceRunState::Ended)
        {
            Some(run) => {
                let progress = words::run_progress(run);
                self.progress.insert(event.device_id, progress);
            }
            None => drop(self.progress.remove(&event.device_id)),
        }
        let progress_changed = self.percent(event.device_id) != before;
        let listed = self
            .list
            .iter()
            .flatten()
            .find(|device| device.device_id == event.device_id);
        if self.list_problem.is_some()
            || !listed.is_some_and(|device| only_progress(event, device, None))
        {
            self.read_list(cx);
        }
        let watched = self.watched;
        let Some(open) = self.open.as_mut().filter(|open| open.id == event.device_id) else {
            if progress_changed {
                cx.notify();
            }
            return;
        };
        let changed = |what| event.changed.contains(&what);
        let (actions, music, plays, plan) = (
            changed(SyncDeviceChange::Actions),
            changed(SyncDeviceChange::Music),
            changed(SyncDeviceChange::Plays),
            changed(SyncDeviceChange::Plan),
        );
        if plan {
            open.formats_epoch = open.formats_epoch.wrapping_add(1);
        }
        if let Some(run) = &event.run
            && open
                .skip_retags
                .is_some_and(|(_, seen)| seen != Some(run.run_id))
        {
            open.skip_retags = None;
        }
        if !watched {
            self.missed = true;
            if progress_changed {
                cx.notify();
            }
            return;
        }
        let progress = open.problem.is_none()
            && open.detail.as_ref().is_some_and(|detail| {
                detail.run.is_some() && only_progress(event, &detail.device, detail.run.as_ref())
            });
        // A run is sent whole, so its progress needs no read.
        if let Some(run) = &event.run
            && open.hear(event.device_revision, run)
        {
            cx.notify();
        }
        // A run's own rows change in place. A plan's are read with the
        // device, which says which plan it is.
        if actions && matches!(open.whose(), Some(Whose::Run(_))) {
            self.read_rows(cx);
        }
        // What is to be done to the music on it is the plan's to say too.
        if music || plan {
            self.read_music_if_seen(cx);
        }
        if plays {
            self.read_plays_if_seen(cx);
        }
        if plan
            && self
                .open
                .as_ref()
                .is_some_and(|open| open.unmanaged.is_some())
        {
            self.read_unmanaged(cx);
        }
        if !progress {
            self.read_detail(cx);
        }
    }

    fn read_all(&mut self, cx: &mut Context<Self>) {
        self.read_list(cx);
        self.read_open(cx);
    }

    /// Everything shown of the device chosen, read again.
    fn read_open(&mut self, cx: &mut Context<Self>) {
        self.missed = false;
        self.read_detail(cx);
        if self
            .open
            .as_ref()
            .is_some_and(|open| matches!(open.whose(), Some(Whose::Run(_))))
        {
            self.read_rows(cx);
        }
        self.read_music_if_seen(cx);
        self.read_plays_if_seen(cx);
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.unmanaged.is_some())
        {
            self.read_unmanaged(cx);
        }
    }

    /// The page shown, or put behind another.
    pub(crate) fn watch(&mut self, watched: bool, cx: &mut Context<Self>) {
        let began = watched && !self.watched;
        self.watched = watched;
        if !watched {
            // A menu that waited is not opened over another page.
            self.drop_formats_menu();
        }
        if began {
            let unread = self.open.as_ref().is_some_and(|open| open.detail.is_none());
            if self.missed || unread {
                self.read_open(cx);
            } else {
                // Nothing was missed, but what was read while the page was
                // away read no formats ahead: Rules' menu has them by the
                // time it is asked for.
                self.read_formats_ahead(cx);
            }
            if self.list.is_none() {
                self.read_list(cx);
            }
        }
    }

    // ----------------------------------------------------------- the list

    pub(crate) fn read_list(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        if !self.list_reading.begins() {
            return;
        }
        retrying(&mut self.list_problem);
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { client.call::<DevicesList>(&NoParams {}).await });
        self.list_reading.under_way = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            let again = this
                .update(cx, |devices, cx| {
                    match flat(answer) {
                        Ok(list) => devices.listed(list.devices, cx),
                        Err(detail) => fail(&mut devices.list_problem, detail),
                    }
                    cx.notify();
                    devices.list_reading.again
                })
                .unwrap_or(false);
            if again {
                cx.background_executor().timer(SPACING).await;
            }
            this.update(cx, |devices, cx| {
                if devices.list_reading.ends() {
                    devices.read_list(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// The devices there are. The one chosen stays, or else the first is.
    fn listed(&mut self, mut list: Vec<SyncDevice>, cx: &mut Context<Self>) {
        self.list_here = true;
        self.list_problem = None;
        // The one read by itself may be newer than the list has it.
        if let Some(read) = self
            .open
            .as_ref()
            .filter(|open| open.read_here)
            .and_then(|open| open.detail.as_ref())
        {
            for device in &mut list {
                if device.device_id == read.device.device_id
                    && device.device_revision < read.device.device_revision
                {
                    device.clone_from(&read.device);
                }
            }
        }
        // What was being changed of one that is gone goes with it, and how
        // far a run had come with the run.
        self.sets
            .retain(|id, _| list.iter().any(|device| device.device_id == *id));
        self.progress.retain(|id, _| {
            list.iter().any(|device| {
                device.device_id == *id && device.activity == SyncDeviceActivity::Syncing
            })
        });
        self.written
            .retain(|id, _| list.iter().any(|device| device.device_id == *id));
        for device in &list {
            note_written(&mut self.written, device);
        }
        let chosen = self.open.as_ref().map(|open| open.id);
        let kept = chosen.filter(|id| list.iter().any(|device| device.device_id == *id));
        let first = in_order(&list).first().map(|device| device.device_id);
        self.list = Some(list);
        if kept.is_none() {
            match first {
                Some(id) => self.choose(id, cx),
                None => self.open = None,
            }
        }
    }

    /// Opens a device's page.
    pub(crate) fn choose(&mut self, id: Id, cx: &mut Context<Self>) {
        if self.open.as_ref().is_some_and(|open| open.id == id) {
            return;
        }
        self.open = Some(Open::new(id));
        self.missed = false;
        if self.watched {
            self.read_detail(cx);
        }
        cx.notify();
    }

    // ----------------------------------------------------------- a device

    pub(crate) fn read_detail(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        let Some(open) = &mut self.open else {
            return;
        };
        if !open.reading.begins() {
            return;
        }
        retrying(&mut open.problem);
        let id = open.id;
        let before = open.left;
        // Only what is read after the last change was made shows it.
        let settled = self.sets.get(&id).map_or(Some(0), Sets::settled);
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            let detail = client
                .call::<DevicesGet>(&SyncDeviceParams { device_id: id })
                .await?;
            let left = left_by(&client, &detail, before).await;
            Ok::<_, Error>((detail, left))
        });
        open.reading.under_way = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            let again = this
                .update(cx, |devices, cx| {
                    match answer {
                        Ok(Ok((detail, left))) => devices.have(id, detail, left, settled, cx),
                        Ok(Err(error)) if code(&error) == Some(ErrorCode::NotFound) => {
                            devices.read_list(cx);
                        }
                        answer => {
                            if let (Err(detail), Some(open)) = (flat(answer), devices.opened(id)) {
                                fail(&mut open.problem, detail);
                            }
                        }
                    }
                    cx.notify();
                    devices.opened(id).is_some_and(|open| open.reading.again)
                })
                .unwrap_or(false);
            if again {
                cx.background_executor().timer(SPACING).await;
            }
            this.update(cx, |devices, cx| {
                if devices.opened(id).is_some_and(|open| open.reading.ends()) {
                    devices.read_detail(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// The device chosen, if it is `id` still.
    fn opened(&mut self, id: Id) -> Option<&mut Open> {
        self.open.as_mut().filter(|open| open.id == id)
    }

    /// Takes in what was read of the device chosen.
    fn have(
        &mut self,
        id: Id,
        detail: SyncDeviceDetail,
        left: Option<Left>,
        settled: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if let Some(sets) = self.sets.get_mut(&id)
            && settled.is_some()
            && settled == sets.settled()
        {
            sets.shown();
        }
        if let Some(listed) = self
            .list
            .iter_mut()
            .flatten()
            .find(|device| device.device_id == id)
            && (!self.list_here || detail.device.device_revision >= listed.device_revision)
        {
            *listed = detail.device.clone();
        }
        note_written(&mut self.written, &detail.device);
        let Some(open) = self.opened(id) else {
            return;
        };
        let mut detail = detail;
        match &mut open.live {
            // Said by the server after it answered this: the run is further
            // on. It is read again, once, and that is then how it stands.
            Some(live) if live.revision > detail.device.device_revision && !live.behind => {
                live.behind = true;
                detail.run = Some(live.run.clone());
                open.reading.again = true;
            }
            _ => open.live = None,
        }
        open.read_here = true;
        open.problem = None;
        open.left = left;
        let revision = detail.plan.as_ref().map(|plan| plan.plan_revision);
        let skip_key = revision.map(|plan| (plan, detail.run.as_ref().map(|run| run.run_id)));
        if open.gone.is_some() && open.gone != revision {
            open.gone = None;
        }
        if open.skip_retags.is_some() && open.skip_retags != skip_key {
            open.skip_retags = None;
        }
        // What failed is looked through for as long as there is any.
        if let Shown::State(state) = open.shown {
            let gone = left.is_none_or(|left| left.counted && left.of(state) == 0);
            if gone {
                open.shown = Shown::All;
                open.rows = None;
                open.expanded.clear();
                open.want = PAGE;
            }
        }
        if open.detail.as_ref().is_some_and(|prev| {
            prev.rules.len() != detail.rules.len()
                || prev
                    .rules
                    .iter()
                    .zip(&detail.rules)
                    .any(|(a, b)| a.spec != b.spec)
        }) {
            open.formats_epoch = open.formats_epoch.wrapping_add(1);
        }
        open.detail = Some(detail);
        open.settle();
        let whose = open.whose();
        let stale = open.rows_problem.is_some()
            || match &open.rows {
                Some(rows) => whose.is_some_and(|whose| whose != rows.whose),
                None => true,
            };
        if whose.is_none() {
            open.rows = None;
        }
        if stale {
            self.read_rows(cx);
        }
        self.read_names(cx);
        self.read_shown(cx);
    }

    /// Shows a part of the page, as its tile does.
    pub(crate) fn show(&mut self, view: View, cx: &mut Context<Self>) {
        let Some(open) = &mut self.open else {
            return;
        };
        open.view = Some(view);
        self.read_shown(cx);
        cx.notify();
    }

    /// Reads what the part shown lists and has not yet been read.
    fn read_shown(&mut self, cx: &mut Context<Self>) {
        // Rules' menu of formats, and one that waits wherever it was asked.
        self.read_formats_ahead(cx);
        let Some(open) = &mut self.open else {
            return;
        };
        match open.view() {
            View::OnDevice => {
                let music = open.music.is_none()
                    && open.music_problem.is_none()
                    && open.music_reading.under_way.is_none();
                // How many files are not Ritornel's is said beside the
                // music, so they are read with it.
                let files = open.unmanaged.is_none();
                if files {
                    open.unmanaged = Some(Pages::default());
                }
                if music {
                    self.read_music(cx);
                }
                if files {
                    self.read_unmanaged(cx);
                }
            }
            View::History
                if open.plays.read.is_none()
                    && open.plays.problem.is_none()
                    && open.plays.reading.under_way.is_none() =>
            {
                self.read_plays(cx);
            }
            View::Changes | View::Rules | View::History => {}
        }
    }

    // ------------------------------------------------------------ actions

    /// Lists only some actions.
    pub(crate) fn filter(&mut self, shown: Shown, cx: &mut Context<Self>) {
        self.relist(cx, |open| {
            open.view = Some(View::Changes);
            open.shown = shown;
        });
        self.drop_formats_menu();
    }

    pub(crate) fn group(&mut self, by: SyncDeviceGroupBy, cx: &mut Context<Self>) {
        self.relist(cx, |open| open.group_by = by);
    }

    /// Lists the actions otherwise: from the first again.
    fn relist(&mut self, cx: &mut Context<Self>, how: impl FnOnce(&mut Open)) {
        let Some(open) = &mut self.open else {
            return;
        };
        how(open);
        open.rows = None;
        open.rows_problem = None;
        // What is under way answers for the old list.
        open.rows_reading = Reading::default();
        open.want = PAGE;
        open.expanded.clear();
        self.read_rows(cx);
        cx.notify();
    }

    pub(crate) fn toggle_skip_retags(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.open {
            let key = open.skip_retags_key();
            open.skip_retags = if open.skips_retags() { None } else { key };
            cx.notify();
        }
    }

    pub(crate) fn more_rows(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.open {
            open.want += PAGE;
        }
        self.read_rows(cx);
    }

    /// Opens a group, or closes it.
    pub(crate) fn toggle_group(&mut self, group: &str, cx: &mut Context<Self>) {
        let Some(open) = &mut self.open else {
            return;
        };
        if !open.expanded.remove(group) {
            open.expanded.insert(group.to_owned());
            self.read_rows(cx);
        }
        cx.notify();
    }

    pub(crate) fn read_rows(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        let Some(open) = &mut self.open else {
            return;
        };
        let Some(whose) = open.whose() else {
            return;
        };
        if matches!(whose, Whose::Plan(revision) if open.gone == Some(revision))
            || !open.rows_reading.begins()
        {
            return;
        }
        retrying(&mut open.rows_problem);
        let id = open.id;
        let ask = Ask {
            device: id,
            whose,
            shown: open.shown,
            exclude_done: open.leaves_out_done(),
            by: open.grouped(),
            want: open.want,
            expanded: open.expanded.iter().cloned().collect(),
        };
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move { ask.read(&client).await });
        open.rows_reading.under_way = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            let again = this
                .update(cx, |devices, cx| {
                    devices.have_rows(id, whose, answer, cx);
                    cx.notify();
                    devices
                        .opened(id)
                        .is_some_and(|open| open.rows_reading.again)
                })
                .unwrap_or(false);
            if again {
                cx.background_executor().timer(SPACING).await;
            }
            this.update(cx, |devices, cx| {
                if devices
                    .opened(id)
                    .is_some_and(|open| open.rows_reading.ends())
                {
                    devices.read_rows(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn have_rows(
        &mut self,
        id: Id,
        whose: Whose,
        answer: Result<Result<Rows, Error>, tokio::task::JoinError>,
        cx: &mut Context<Self>,
    ) {
        let Some(open) = self.opened(id) else {
            return;
        };
        match answer {
            Ok(Ok(rows)) => {
                // A group that is no longer there is not asked for again.
                open.expanded.retain(|group| {
                    rows.rows.iter().any(
                        |row| matches!(row, SyncDeviceRow::Group(row) if row.group_id == *group),
                    )
                });
                open.rows = Some(rows);
                open.rows_problem = None;
                // The plan moved, or the run settled, while they were read.
                if open.whose().is_some_and(|now| now != whose) {
                    open.rows_reading.again = true;
                }
            }
            // The plan has moved: the device says to which. What was shown
            // stays until then.
            Ok(Err(error)) if code(&error) == Some(ErrorCode::PlanStale) => {
                open.rows_problem = None;
                if let Whose::Plan(revision) = whose {
                    open.gone = Some(revision);
                }
                self.read_detail(cx);
            }
            // A later run's rows took the place of this one's, or it has
            // none yet.
            Ok(Err(error)) if words::refused_for(&error) == Some("actions_expired") => {
                open.rows_problem = None;
                if matches!(open.shown, Shown::State(_)) {
                    open.shown = Shown::All;
                    open.left = None;
                    open.rows = None;
                    open.rows_reading.again = true;
                }
            }
            answer => {
                if let Err(detail) = flat(answer) {
                    fail(&mut open.rows_problem, detail);
                }
            }
        }
    }

    // -------------------------------------------------------------- music

    /// Reads the music on it again, once it has been looked at.
    fn read_music_if_seen(&mut self, cx: &mut Context<Self>) {
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.music.is_some() || open.view() == View::OnDevice)
        {
            self.read_music(cx);
        }
    }

    pub(crate) fn read_music(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        let Some(open) = &mut self.open else {
            return;
        };
        if !open.music_reading.begins() {
            return;
        }
        retrying(&mut open.music_problem);
        let id = open.id;
        let ask = MusicAsk {
            device: id,
            by: open.music_by,
            want: open.music_want,
            expanded: open.music_expanded.iter().cloned().collect(),
        };
        let client = Arc::clone(&net.client);
        let read = net
            .rt()
            .spawn(async move { read_paged(&ask, &client).await });
        open.music_reading.under_way = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            let again = this
                .update(cx, |devices, cx| {
                    let open = devices.opened(id)?;
                    match flat(answer) {
                        Ok(Some((total, rows, groups))) => {
                            // A group that is no longer there is not asked
                            // for again.
                            open.music_expanded.retain(|group| {
                                rows.iter().any(|row| {
                                    matches!(row, SyncDeviceMusicRow::Group(row) if row.group_id == *group)
                                })
                            });
                            open.music = Some(Music {
                                total,
                                rows,
                                groups,
                            });
                            open.music_problem = None;
                        }
                        // The device moved between pages or open groups: keep
                        // the last coherent list and read again.
                        Ok(None) => {
                            open.music_problem = None;
                            open.music_reading.again = true;
                        }
                        Err(detail) => fail(&mut open.music_problem, detail),
                    }
                    cx.notify();
                    Some(open.music_reading.again)
                })
                .ok()
                .flatten()
                .unwrap_or(false);
            if again {
                cx.background_executor().timer(SPACING).await;
            }
            this.update(cx, |devices, cx| {
                if devices
                    .opened(id)
                    .is_some_and(|open| open.music_reading.ends())
                {
                    devices.read_music(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Groups the music on it otherwise: from the first again.
    pub(crate) fn group_music(&mut self, by: SyncDeviceGroupBy, cx: &mut Context<Self>) {
        let Some(open) = &mut self.open else {
            return;
        };
        open.music_by = by;
        open.music = None;
        open.music_problem = None;
        // What is under way answers for the old list.
        open.music_reading = Reading::default();
        open.music_want = PAGE;
        open.music_expanded.clear();
        self.read_music(cx);
        cx.notify();
    }

    pub(crate) fn more_music(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.open {
            open.music_want += PAGE;
        }
        self.read_music(cx);
    }

    /// Opens a group of the music on it, or closes it.
    pub(crate) fn toggle_music_group(&mut self, group: &str, cx: &mut Context<Self>) {
        let Some(open) = &mut self.open else {
            return;
        };
        if !open.music_expanded.remove(group) {
            open.music_expanded.insert(group.to_owned());
            self.read_music(cx);
        }
        cx.notify();
    }

    /// Lists the files that are not Ritornel's in the music's place, or the
    /// music again.
    pub(crate) fn list_other_files(&mut self, other: bool, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.open {
            open.other_files = other;
            cx.notify();
        }
    }

    // --------------------------------------------------- plays, unmanaged

    fn read_plays_if_seen(&mut self, cx: &mut Context<Self>) {
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.plays.read.is_some() || open.view() == View::History)
        {
            self.read_plays(cx);
        }
    }

    pub(crate) fn read_plays(&mut self, cx: &mut Context<Self>) {
        self.read_pages(
            cx,
            |open| Some(&mut open.plays),
            |client, params| {
                Box::pin(async move {
                    let page = client.call::<DevicesPlays>(&params).await?;
                    Ok((page.total, page.plays))
                })
            },
            Self::read_plays,
        );
    }

    pub(crate) fn more_plays(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.open {
            open.plays.want += PAGE;
        }
        self.read_plays(cx);
    }

    pub(crate) fn read_unmanaged(&mut self, cx: &mut Context<Self>) {
        self.read_pages(
            cx,
            |open| open.unmanaged.as_mut(),
            |client, params| {
                Box::pin(async move {
                    let page = client.call::<DevicesUnmanaged>(&params).await?;
                    Ok((page.total, page.files))
                })
            },
            Self::read_unmanaged,
        );
    }

    pub(crate) fn more_unmanaged(&mut self, cx: &mut Context<Self>) {
        if let Some(pages) = self.open.as_mut().and_then(|open| open.unmanaged.as_mut()) {
            pages.want += PAGE;
        }
        self.read_unmanaged(cx);
    }

    /// Reads a list's rows, as many as are wanted, in calls of its most.
    fn read_pages<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        pages: fn(&mut Open) -> Option<&mut Pages<T>>,
        call: fn(Arc<Client>, SyncDevicePageParams) -> PageCall<T>,
        again: fn(&mut Self, &mut Context<Self>),
    ) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        let Some(open) = &mut self.open else {
            return;
        };
        let id = open.id;
        let Some(list) = pages(open) else {
            return;
        };
        if !list.reading.begins() {
            return;
        }
        retrying(&mut list.problem);
        let want = list.want;
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            let mut rows = Vec::new();
            loop {
                let offset = rows.len() as u64;
                let params = SyncDevicePageParams {
                    device_id: id,
                    offset,
                    limit: (want - offset).min(MOST),
                };
                let (total, page) = call(Arc::clone(&client), params).await?;
                let empty = page.is_empty();
                rows.extend(page);
                if empty || rows.len() as u64 >= want.min(total) {
                    return Ok::<_, Error>((total, rows));
                }
            }
        });
        list.reading.under_way = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            let repeat = this
                .update(cx, |devices, cx| {
                    let list = devices.opened(id).and_then(pages)?;
                    match flat(answer) {
                        Ok(read) => {
                            list.read = Some(read);
                            list.problem = None;
                        }
                        Err(detail) => fail(&mut list.problem, detail),
                    }
                    cx.notify();
                    Some(list.reading.again)
                })
                .ok()
                .flatten()
                .unwrap_or(false);
            if repeat {
                cx.background_executor().timer(SPACING).await;
            }
            this.update(cx, |devices, cx| {
                let list = devices.opened(id).and_then(pages);
                if list.is_some_and(|list| list.reading.ends()) {
                    again(devices, cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    // -------------------------------------------------------- what is asked

    /// Sends a command, and hands what came of it to `done`.
    fn send<M: Method + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        params: impl FnOnce(Id) -> M::Params,
        done: impl FnOnce(&mut Self, Result<M::Result, Error>, &mut Context<Self>) + 'static,
    ) where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        self.send_within::<M>(Client::DEFAULT_CALL_TIMEOUT, cx, params, done);
    }

    fn send_within<M: Method + 'static>(
        &mut self,
        timeout: Duration,
        cx: &mut Context<Self>,
        params: impl FnOnce(Id) -> M::Params,
        done: impl FnOnce(&mut Self, Result<M::Result, Error>, &mut Context<Self>) + 'static,
    ) where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        let Some(net) = self.net.clone() else {
            return;
        };
        let key = match idempotency_key() {
            Ok(key) => key,
            Err(error) => return done(self, Err(error), cx),
        };
        let params = params(key);
        let client = Arc::clone(&net.client);
        let sent = net
            .rt()
            .spawn(async move { client.call_with_timeout::<M>(&params, Some(timeout)).await });
        #[cfg(test)]
        {
            self.sent += 1;
        }
        cx.spawn(async move |this, cx| {
            let answer = sent.await;
            this.update(cx, |devices, cx| {
                #[cfg(test)]
                {
                    devices.sent -= 1;
                }
                // What was asked through a session that has ended is not
                // this one's: what came of it is read with everything else.
                let here = devices
                    .net
                    .as_ref()
                    .is_some_and(|now| now.same_session(&net));
                if let Ok(answer) = answer
                    && here
                {
                    done(devices, answer, cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn say(&self, text: String, cx: &mut Context<Self>) {
        self.notices.update(cx, |notices, cx| notices.say(text, cx));
    }

    fn say_failed(&self, error: &Error, cx: &mut Context<Self>) {
        self.say_wrong(words::refusal(error), cx);
    }

    fn say_wrong(&self, text: String, cx: &mut Context<Self>) {
        self.notices
            .update(cx, |notices, cx| notices.say_status(Status::Fail, text, cx));
    }

    /// Does what the main button says.
    pub(crate) fn press(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.open.as_ref() else {
            return;
        };
        let Some(detail) = open.detail.as_ref() else {
            return;
        };
        let button = MainButton::of(detail, self.doing(), open.skips_retags());
        if !button.enabled {
            return;
        }
        match button.does {
            Primary::SetUp | Primary::StartFresh | Primary::Sync => self.sync(false, cx),
            Primary::Stop => self.stop(cx),
            Primary::Use => self.ignore(false, cx),
        }
    }

    /// Starts a sync of the plan shown. `accept_cut` agrees that only what
    /// fits is synced.
    pub(crate) fn sync(&mut self, accept_cut: bool, cx: &mut Context<Self>) {
        if self.doing().is_some() || !self.may_change() {
            return;
        }
        let Some(open) = &mut self.open else {
            return;
        };
        let Some(detail) = open.detail.as_ref().filter(|detail| may_sync(detail)) else {
            return;
        };
        let Some(revision) = detail.plan.as_ref().map(|plan| plan.plan_revision) else {
            return;
        };
        let id = open.id;
        let (begin_again, skip_retags) = (detail.start.requires_begin_again, open.skips_retags());
        open.plan_changed = false;
        open.formats_then = None;
        self.doing.insert(id, Doing::Starting);
        self.send::<DevicesSync>(
            cx,
            |idempotency_key| SyncDeviceSyncParams {
                idempotency_key,
                device_id: id,
                plan_revision: revision,
                begin_again,
                accept_cut,
                skip_retags,
            },
            move |devices, answer, cx| {
                devices.doing.remove(&id);
                match answer {
                    Ok(_) => {
                        // What goes on is under Changes, all of it, until
                        // the run ends and the device opens where it then
                        // stands.
                        if devices
                            .opened(id)
                            .is_some_and(|open| open.shown != Shown::All)
                        {
                            devices.filter(Shown::All, cx);
                        }
                        if let Some(open) = devices.opened(id) {
                            open.skip_retags = None;
                            open.view = None;
                            open.auto = Some(View::Changes);
                            open.formats_then = None;
                        }
                    }
                    // What was shown is no longer the plan. The new one is
                    // read, and is the person's to look over.
                    Err(error) if code(&error) == Some(ErrorCode::PlanStale) => {
                        if let Some(open) = devices.opened(id) {
                            open.plan_changed = true;
                            open.view = Some(View::Changes);
                            open.formats_then = None;
                        }
                    }
                    Err(error) => devices.say_failed(&error, cx),
                }
                devices.read_after(id, cx);
            },
        );
    }

    /// Reads a device again after something was asked of it.
    fn read_after(&mut self, id: Id, cx: &mut Context<Self>) {
        self.read_list(cx);
        if self.opened(id).is_some() {
            self.read_detail(cx);
        }
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if !self.may_change() {
            return;
        }
        let Some(open) = &self.open else {
            return;
        };
        let Some(job) = open.running().map(|run| run.job_id) else {
            return;
        };
        let id = open.id;
        self.doing.insert(id, Doing::Stopping);
        self.send::<JobsCancel>(
            cx,
            |idempotency_key| JobCancelParams {
                idempotency_key,
                job_id: job,
            },
            move |devices, answer, cx| {
                devices.doing.remove(&id);
                if let Err(error) = answer {
                    devices.say_failed(&error, cx);
                }
                devices.read_after(id, cx);
            },
        );
    }

    /// Whether a run was seen to write something to a device since it was
    /// connected, as long as it is.
    pub(crate) fn wrote(&self, device: &SyncDevice) -> bool {
        device.connection.attached
            && device.connection.since_ms.is_some()
            && self.written.get(&device.device_id).copied() == device.connection.since_ms
    }

    pub(crate) fn eject(&mut self, cx: &mut Context<Self>) {
        if !self.may_change() {
            return;
        }
        let doing = self.doing();
        let Some((id, name, then)) = self.open.as_ref().and_then(|open| {
            let detail = open.detail.as_ref()?;
            (may_eject(detail, doing) == Some(true)).then(|| {
                (
                    open.id,
                    self.name(&detail.device),
                    words::after_sync(detail, self.wrote(&detail.device)),
                )
            })
        }) else {
            return;
        };
        self.doing.insert(id, Doing::Ejecting);
        self.send_within::<DevicesEject>(
            DEVICE_IO_TIMEOUT,
            cx,
            |idempotency_key| SyncDeviceCommandParams {
                idempotency_key,
                device_id: id,
            },
            move |devices, answer, cx| {
                devices.doing.remove(&id);
                match answer {
                    Ok(_) => {
                        let safe = format!("{name} is safe to unplug");
                        let said = match then {
                            Some(then) => format!("{safe}. {then}"),
                            None => safe,
                        };
                        devices.say(said, cx);
                    }
                    Err(error) => devices.say_wrong(words::eject_refusal(&name, &error), cx),
                }
                devices.read_after(id, cx);
            },
        );
    }

    pub(crate) fn forget(&mut self, cx: &mut Context<Self>) {
        if !self.may_change() {
            return;
        }
        let doing = self.doing();
        let Some((id, name)) = self.open.as_ref().and_then(|open| {
            let detail = open.detail.as_ref()?;
            may_let_go(detail, doing).then(|| (open.id, self.name(&detail.device)))
        }) else {
            return;
        };
        self.doing.insert(id, Doing::Forgetting);
        self.send_within::<DevicesForget>(
            DEVICE_IO_TIMEOUT,
            cx,
            |idempotency_key| SyncDeviceCommandParams {
                idempotency_key,
                device_id: id,
            },
            move |devices, answer, cx| {
                devices.doing.remove(&id);
                match answer {
                    Ok(_) => {
                        devices.say(format!("{name} is forgotten"), cx);
                        if let Some(list) = devices.list.take() {
                            let rest = list
                                .into_iter()
                                .filter(|device| device.device_id != id)
                                .collect();
                            devices.listed(rest, cx);
                        }
                        devices.read_list(cx);
                    }
                    Err(error) => {
                        devices.say_failed(&error, cx);
                        devices.read_after(id, cx);
                    }
                }
            },
        );
    }

    /// Makes a choice on one conflict, as it was shown, or on every one.
    pub(crate) fn resolve(
        &mut self,
        one: Option<(Id, String)>,
        choice: SyncDeviceChoice,
        cx: &mut Context<Self>,
    ) {
        if self.doing().is_some() || !self.may_change() {
            return;
        }
        let Some(open) = &self.open else {
            return;
        };
        // The plan the rows on screen are of, so that a choice reaches what
        // the person saw and nothing else.
        let Some(Whose::Plan(plan_revision)) = open.rows.as_ref().map(|rows| rows.whose) else {
            return;
        };
        let id = open.id;
        let (choices, all) = match one {
            Some((action_id, signature)) => (
                vec![SyncDeviceResolution {
                    action_id,
                    signature,
                    choice,
                }],
                None,
            ),
            None => (Vec::new(), Some(choice)),
        };
        self.doing.insert(id, Doing::Resolving);
        self.send::<DevicesResolve>(
            cx,
            move |idempotency_key| ResolveSyncDeviceParams {
                idempotency_key,
                device_id: id,
                plan_revision,
                choices,
                all,
            },
            move |devices, answer, cx| {
                devices.doing.remove(&id);
                match answer {
                    Ok(_) => {
                        if let Some(open) = devices.opened(id) {
                            open.plan_changed = false;
                        }
                    }
                    Err(error) if code(&error) == Some(ErrorCode::PlanStale) => {
                        if let Some(open) = devices.opened(id) {
                            open.plan_changed = true;
                        }
                    }
                    Err(error) => devices.say_failed(&error, cx),
                }
                devices.read_after(id, cx);
            },
        );
    }

    // ------------------------------------------------------------- settings

    /// The device chosen, where this session may change it.
    fn changeable(&self) -> Option<Id> {
        self.open
            .as_ref()
            .map(|open| open.id)
            .filter(|_| self.may_change())
    }

    /// Changes settings of the device chosen, shown as changed at once.
    pub(crate) fn set(
        &mut self,
        cx: &mut Context<Self>,
        shown: impl FnOnce(&mut SyncDeviceSettings),
        change: impl FnOnce(&mut SetSyncDeviceParams),
    ) {
        let (Some(id), Some(mut settings)) = (self.changeable(), self.settings().cloned()) else {
            return;
        };
        shown(&mut settings);
        self.sets.entry(id).or_default().settings = Some(settings);
        self.queue(id, change, cx);
    }

    /// The same, of `id` alone: a menu opened on one device changes no
    /// other, should the one chosen have become another while it was open.
    pub(crate) fn set_on(
        &mut self,
        id: Id,
        cx: &mut Context<Self>,
        shown: impl FnOnce(&mut SyncDeviceSettings),
        change: impl FnOnce(&mut SetSyncDeviceParams),
    ) {
        if self.open.as_ref().is_some_and(|open| open.id == id) {
            self.set(cx, shown, change);
        }
    }

    /// Changes what goes on the device chosen.
    pub(crate) fn set_rules(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Vec<SyncDeviceRuleSpec>),
    ) {
        let read = self.open.as_ref().is_some_and(|open| open.detail.is_some());
        let Some(id) = self.changeable().filter(|_| read) else {
            return;
        };
        let before: Vec<SyncDeviceRuleSpec> =
            self.rules().into_iter().map(|(spec, _)| spec).collect();
        let mut rules = before.clone();
        change(&mut rules);
        if rules == before {
            return;
        }
        let base_rev = self
            .open
            .as_ref()
            .filter(|open| open.id == id)
            .and_then(|open| open.detail.as_ref())
            .map(|detail| detail.rules_revision);
        if let Some(open) = self.opened(id) {
            open.formats_epoch = open.formats_epoch.wrapping_add(1);
        }
        let sets = self.sets.entry(id).or_default();
        let expected_rev = sets.rules_revision.or(base_rev);
        sets.rules = Some(rules.clone());
        if let Some(rev) = expected_rev {
            sets.rules_revision = Some(rev.saturating_add(1));
        }
        self.queue(
            id,
            |params| {
                params.rules = Some(rules);
                params.expected_rules_revision = expected_rev;
            },
            cx,
        );
        self.read_names(cx);
    }

    pub(crate) fn rename(&mut self, name: &str, cx: &mut Context<Self>) {
        let name = name.trim().to_owned();
        let same = self
            .open
            .as_ref()
            .and_then(|open| open.detail.as_ref())
            .is_none_or(|detail| self.name(&detail.device) == name);
        let Some(id) = self.changeable().filter(|_| !name.is_empty() && !same) else {
            return;
        };
        self.sets.entry(id).or_default().name = Some(name.clone());
        self.queue(id, |params| params.name = Some(name), cx);
    }

    pub(crate) fn set_icon(&mut self, key: Option<&'static str>, cx: &mut Context<Self>) {
        let Some(id) = self.changeable() else {
            return;
        };
        let key = key.map(str::to_owned);
        self.sets.entry(id).or_default().icon = Some(key.clone());
        self.queue(id, |params| params.icon_key = Patch::from_option(key), cx);
    }

    pub(crate) fn ignore(&mut self, ignored: bool, cx: &mut Context<Self>) {
        let doing = self.doing();
        let may = self
            .open
            .as_ref()
            .and_then(|open| open.detail.as_ref())
            .is_some_and(|detail| may_let_go(detail, doing));
        if let Some(id) = self.changeable().filter(|_| may) {
            self.queue(id, |params| params.ignored = Some(ignored), cx);
        }
    }

    fn queue(
        &mut self,
        id: Id,
        change: impl FnOnce(&mut SetSyncDeviceParams),
        cx: &mut Context<Self>,
    ) {
        let mut params = changes(id);
        change(&mut params);
        if let Some(open) = self.opened(id) {
            // What a sync would do is now another thing again.
            open.plan_changed = false;
        }
        let sets = self.sets.entry(id).or_default();
        sets.made += 1;
        sets.queue.push_back(params);
        self.send_next(id, cx);
        cx.notify();
    }

    /// Sends a device's next change, if none of its is on its way.
    fn send_next(&mut self, id: Id, cx: &mut Context<Self>) {
        let Some(sets) = self.sets.get_mut(&id).filter(|sets| !sets.sending) else {
            return;
        };
        let Some(mut params) = sets.queue.pop_front() else {
            return;
        };
        sets.sending = true;
        self.send::<DevicesSet>(
            cx,
            |key| {
                params.idempotency_key = key;
                params
            },
            move |devices, answer, cx| {
                if let Some(sets) = devices.sets.get_mut(&id) {
                    sets.sending = false;
                    if answer.is_err() {
                        // What was made after it stood on it.
                        sets.queue.clear();
                        sets.shown();
                    }
                }
                if let Err(error) = &answer {
                    devices.say_failed(error, cx);
                }
                devices.send_next(id, cx);
                devices.read_after(id, cx);
            },
        );
    }

    // -------------------------------------------------------------- folders

    /// Makes a folder of this server's a device, or binds again one that is
    /// known by what Ritornel left in it.
    pub(crate) fn add_folder(
        &mut self,
        path: String,
        purpose: Option<SyncDevicePurpose>,
        cx: &mut Context<Self>,
    ) {
        if !self.may_add() || self.adding {
            return;
        }
        self.adding = true;
        let name = crate::settings::words::folder_name(&path, "Folder");
        self.send::<DevicesAddFolder>(
            cx,
            |idempotency_key| AddSyncFolderParams {
                idempotency_key,
                path,
                name,
                purpose,
            },
            move |devices, answer, cx| {
                devices.adding = false;
                match answer {
                    Ok(changed) => {
                        let device = changed.device;
                        let id = device.device_id;
                        // A new one is drawn as what it is for.
                        let icon = purpose.and_then(super::drawings::of_purpose).filter(|_| {
                            device.setup == SyncDeviceSetup::New && device.icon.key.is_none()
                        });
                        let mut list = devices.list.take().unwrap_or_default();
                        list.retain(|one| one.device_id != id);
                        list.push(device);
                        devices.list = Some(list);
                        devices.choose(id, cx);
                        if icon.is_some() {
                            devices.set_icon(icon, cx);
                        }
                        devices.read_after(id, cx);
                    }
                    Err(error) => devices.say_failed(&error, cx),
                }
            },
        );
    }

    /// Says that the system's folder chooser failed.
    pub(crate) fn chooser_failed(&self, error: &str, cx: &mut Context<Self>) {
        let text = format!("The folder chooser failed ({error}).");
        self.notices
            .update(cx, |notices, cx| notices.say_status(Status::Fail, text, cx));
    }

    // -------------------------------------------------------------- formats

    /// Whether local settings or rule edits that affect format offers have
    /// settled on the server and been read back.
    fn formats_settled(&self, id: Id) -> bool {
        self.sets
            .get(&id)
            .is_none_or(|sets| sets.settings.is_none() && sets.rules.is_none())
    }

    /// Reads what the device's sources come to in each format ahead of their
    /// menu, beside each plan and its room/settings inputs, so that the menu
    /// opens with its sizes at once. The server makes a plan for each, so it
    /// is asked only by a session that may choose one, once for each set of
    /// inputs, and only where the menu is: while Rules is on screen and no
    /// run is under way. A menu that waits for them is read for, run or
    /// not, for as long as Rules stays on screen.
    fn read_formats_ahead(&mut self, cx: &mut Context<Self>) {
        self.drop_formats_menu();
        let may_change = self.may_change();
        let Some(open) = &self.open else {
            return;
        };
        // What is not read is not asked for either.
        if open.detail.is_none() {
            return;
        }
        if !may_change || !self.formats_settled(open.id) {
            return;
        }
        let ahead = self.watched && open.view() == View::Rules && open.running().is_none();
        let stale = open.formats.as_ref().map(|formats| formats.of) != Some(open.format_key());
        if open.formats_then.is_some() || (ahead && stale) {
            self.read_formats(cx);
        }
    }

    /// Lets go of a menu of formats that waits, once Rules is no longer
    /// what is on screen: it is not opened over another part, and nothing
    /// is read for it again.
    fn drop_formats_menu(&mut self) {
        let watched = self.watched;
        if let Some(open) = &mut self.open
            && !(watched && open.view() == View::Rules)
        {
            open.formats_then = None;
        }
    }

    fn read_formats(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        let Some(open) = &mut self.open else {
            return;
        };
        if !open.formats_reading.begins() {
            return;
        }
        let (id, of) = (open.id, open.format_key());
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            client
                .call_with_timeout::<DevicesFormats>(
                    &SyncDeviceParams { device_id: id },
                    Some(DEVICE_IO_TIMEOUT),
                )
                .await
        });
        open.formats_reading.under_way = Some(cx.spawn(async move |this, cx| {
            let answer = read.await;
            let then = this
                .update(cx, |devices, cx| {
                    let watched = devices.watched;
                    let settled = devices.formats_settled(id);
                    let open = devices.opened(id)?;
                    let read = flat(answer).map(|formats| formats.formats);
                    open.formats = Some(Formats {
                        of,
                        read: read.clone(),
                    });
                    cx.notify();
                    // A local settings or source edit is still on its way:
                    // wait until it settles and is read back before serving a
                    // deferred menu.
                    if !settled {
                        return None;
                    }
                    // The plan or its room/settings inputs moved while they
                    // were read: these are not its.
                    if open.format_key() != of {
                        open.formats_reading.again = true;
                        return None;
                    }
                    // A menu opens only where it was asked for.
                    let then = open.formats_then.take()?;
                    let seen = watched && open.view() == View::Rules;
                    match read {
                        Ok(offers) => seen.then_some((then, offers)),
                        Err(why) => {
                            devices.say_wrong(why, cx);
                            None
                        }
                    }
                })
                .ok()
                .flatten();
            if let Some((then, offers)) = then {
                then(offers, cx);
            }
            this.update(cx, |devices, cx| {
                let rerun = devices
                    .opened(id)
                    .is_some_and(|open| open.formats_reading.ends());
                // Only if they are still wanted: the person may have left
                // Rules, or a run begun, while these were read.
                if rerun {
                    devices.read_formats_ahead(cx);
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Hands what each format comes to to `then`, which opens their menu: at
    /// once where they were read ahead, and otherwise once they are, one
    /// menu at a time.
    pub(crate) fn with_formats(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(Vec<SyncDeviceFormatOffer>, &mut gpui::AsyncApp) + 'static,
    ) {
        let Some(id) = self.open.as_ref().map(|open| open.id) else {
            return;
        };
        let settled = self.formats_settled(id);
        let Some(open) = &mut self.open else {
            return;
        };
        if settled && let Some(offers) = open.formats().map(<[_]>::to_vec) {
            cx.spawn(async move |_, cx| then(offers, cx)).detach();
            return;
        }
        if open.formats_then.is_some() {
            return;
        }
        open.formats_then = Some(Box::new(then));
        // What failed ahead of the menu is asked for again now. A read under
        // way is the one the menu waits for, and a pending local settings edit
        // defers reading until the server has taken it in.
        if settled && open.formats_reading.under_way.is_none() {
            self.read_formats(cx);
        }
        cx.notify();
    }

    // ---------------------------------------------------------------- names

    /// Reads what the things rules name are called: a query holds only
    /// their IDs.
    fn read_names(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        let rules = self.rules();
        let Some(open) = &self.open else {
            return;
        };
        let id = open.id;
        let unnamed: Vec<SyncDeviceRuleSpec> = rules
            .into_iter()
            .map(|(spec, _)| spec)
            .filter(|spec| {
                names_things(spec)
                    && !open.names.contains_key(&spec.rule_id)
                    && !open.naming.contains_key(&spec.rule_id)
            })
            .collect();
        for spec in unnamed {
            let client = Arc::clone(&net.client);
            let rule_id = spec.rule_id;
            let read = net.rt().spawn(async move { name_of(&client, spec).await });
            let task = cx.spawn(async move |this, cx| {
                let answer = read.await;
                this.update(cx, |devices, cx| {
                    let Some(open) = devices.opened(id) else {
                        return;
                    };
                    match answer {
                        Ok(Ok(Some(name))) => {
                            open.names.insert(rule_id, name);
                            cx.notify();
                        }
                        // It has none, and is not asked for again.
                        Ok(Ok(None)) => {}
                        // It is, with the device.
                        _ => drop(open.naming.remove(&rule_id)),
                    }
                })
                .ok();
            });
            if let Some(open) = self.opened(id) {
                open.naming.insert(rule_id, task);
            }
        }
    }

    /// What a rule just made names, which was chosen by its name.
    pub(crate) fn named(&mut self, rule_id: Id, name: String) {
        if let Some(open) = &mut self.open {
            open.names.insert(rule_id, name);
        }
    }
}

type PageCall<T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(u64, Vec<T>), Error>> + Send>>;

/// A change of a device's settings that changes nothing yet.
fn changes(device_id: Id) -> SetSyncDeviceParams {
    SetSyncDeviceParams {
        idempotency_key: device_id,
        device_id,
        name: None,
        icon_key: Patch::Omit,
        ignored: None,
        rules: None,
        expected_rules_revision: None,
        format: None,
        folder_purpose: None,
        cover_px: Patch::Omit,
        id3v1: None,
        reserve_bytes: Patch::Omit,
        limit_bytes: Patch::Omit,
        when_full: None,
        on_connect: None,
        on_library_change: None,
        read_plays: None,
        scrobble_plays: None,
        log_clock: None,
        remind_after_days: Patch::Omit,
    }
}

/// One page of a paged list: how many rows there are, an optional revision that
/// must hold across every page of one read, and those of the page.
struct Page<R> {
    total: u64,
    revision: Option<u64>,
    rows: Vec<R>,
}

/// A list the server pages from its start, of groups that open to their
/// tracks.
trait Paged: Sync {
    type Row: Send;
    type Track: Send;

    /// How many rows are wanted, and the groups that are open.
    fn want(&self) -> u64;
    fn expanded(&self) -> &[String];

    /// One page of the outermost rows, or of a group's.
    fn page(
        &self,
        client: &Client,
        parent: Option<&str>,
        offset: u64,
        limit: u64,
    ) -> impl Future<Output = Result<Page<Self::Row>, Error>> + Send;

    /// A group's row, which is a track.
    fn track(row: Self::Row) -> Option<Self::Track>;
}

/// A list as it was read: how many rows there are, those wanted, and the
/// tracks of the groups that are open.
type Listed<P> = (
    u64,
    Vec<<P as Paged>::Row>,
    BTreeMap<String, Group<<P as Paged>::Track>>,
);

/// Reads as many rows as are wanted, in calls of the most each takes, and
/// then the tracks of each open group. Returns `Ok(None)` when a revisioned
/// list moved between calls so the caller can keep the last coherent list and
/// read again.
async fn read_paged<P: Paged>(ask: &P, client: &Client) -> Result<Option<Listed<P>>, Error> {
    let want = ask.want();
    let mut rows = Vec::new();
    let mut pinned: Option<u64> = None;
    let total = loop {
        let offset = rows.len() as u64;
        let page = ask
            .page(client, None, offset, (want - offset).min(MOST))
            .await?;
        if let Some(revision) = page.revision {
            if pinned.is_some_and(|first| first != revision) {
                return Ok(None);
            }
            pinned = Some(revision);
        }
        let empty = page.rows.is_empty();
        rows.extend(page.rows);
        if empty || rows.len() as u64 >= want.min(page.total) {
            break page.total;
        }
    };
    let mut groups = BTreeMap::new();
    for group in ask.expanded() {
        let page = ask.page(client, Some(group), 0, MOST).await?;
        if let Some(revision) = page.revision
            && pinned.is_some_and(|first| first != revision)
        {
            return Ok(None);
        }
        let rows = page.rows.into_iter().filter_map(P::track).collect();
        groups.insert(
            group.clone(),
            Group {
                rows,
                total: page.total,
            },
        );
    }
    Ok(Some((total, rows, groups)))
}

/// What the actions listed are read by.
struct Ask {
    device: Id,
    whose: Whose,
    shown: Shown,
    /// Whether what a run has done is left out.
    exclude_done: bool,
    by: SyncDeviceGroupBy,
    want: u64,
    expanded: Vec<String>,
}

impl Ask {
    fn params(&self, parent_id: Option<&str>, offset: u64, limit: u64) -> SyncDeviceActionsParams {
        let (plan_revision, run_id) = match self.whose {
            Whose::Plan(revision) => (Some(revision), None),
            Whose::Run(run) => (None, Some(run)),
        };
        let (kind, state) = match self.shown {
            Shown::All => (None, None),
            Shown::Kind(kind) => (Some(kind), None),
            Shown::State(state) => (None, Some(state)),
        };
        SyncDeviceActionsParams {
            device_id: self.device,
            plan_revision,
            run_id,
            kind,
            state,
            exclude_done: self.exclude_done,
            rule_id: None,
            group_by: Some(self.by),
            parent_id: parent_id.map(str::to_owned),
            offset,
            limit,
        }
    }

    async fn read(&self, client: &Client) -> Result<Rows, Error> {
        let (total, rows, groups) = read_paged(self, client).await?.unwrap_or_default();
        Ok(Rows {
            whose: self.whose,
            total,
            rows,
            groups,
        })
    }
}

impl Paged for Ask {
    type Row = SyncDeviceRow;
    type Track = SyncDeviceTrackRow;

    fn want(&self) -> u64 {
        self.want
    }

    fn expanded(&self) -> &[String] {
        &self.expanded
    }

    async fn page(
        &self,
        client: &Client,
        parent: Option<&str>,
        offset: u64,
        limit: u64,
    ) -> Result<Page<SyncDeviceRow>, Error> {
        let params = self.params(parent, offset, limit);
        let page = client.call::<DevicesActions>(&params).await?;
        Ok(Page {
            total: page.total,
            revision: None,
            rows: page.rows,
        })
    }

    fn track(row: SyncDeviceRow) -> Option<SyncDeviceTrackRow> {
        match row {
            SyncDeviceRow::Track(track) => Some(*track),
            SyncDeviceRow::Group(_) => None,
        }
    }
}

/// What the music on a device is read by.
struct MusicAsk {
    device: Id,
    by: SyncDeviceGroupBy,
    want: u64,
    expanded: Vec<String>,
}

impl Paged for MusicAsk {
    type Row = SyncDeviceMusicRow;
    type Track = SyncDeviceMusicTrackRow;

    fn want(&self) -> u64 {
        self.want
    }

    fn expanded(&self) -> &[String] {
        &self.expanded
    }

    async fn page(
        &self,
        client: &Client,
        parent: Option<&str>,
        offset: u64,
        limit: u64,
    ) -> Result<Page<SyncDeviceMusicRow>, Error> {
        let params = SyncDeviceMusicParams {
            device_id: self.device,
            group_by: Some(self.by),
            parent_id: parent.map(str::to_owned),
            offset,
            limit,
        };
        let page = client.call::<DevicesMusic>(&params).await?;
        Ok(Page {
            total: page.total,
            revision: Some(page.device_revision),
            rows: page.rows,
        })
    }

    fn track(row: SyncDeviceMusicRow) -> Option<SyncDeviceMusicTrackRow> {
        match row {
            SyncDeviceMusicRow::Track(track) => Some(*track),
            SyncDeviceMusicRow::Group(_) => None,
        }
    }
}

/// How many actions the last run left failed or in doubt, where it did not
/// do everything. One counted before is not counted again.
async fn left_by(client: &Client, detail: &SyncDeviceDetail, before: Option<Left>) -> Option<Left> {
    let run = detail
        .run
        .as_ref()
        .filter(|run| run.state == SyncDeviceRunState::Ended)?;
    if matches!(
        run.outcome,
        None | Some(SyncDeviceOutcome::Complete | SyncDeviceOutcome::NotStarted)
    ) {
        return None;
    }
    let before = before.filter(|before| before.run == run.run_id);
    if before.is_some_and(|before| before.counted) {
        return before;
    }
    let count = async |state| {
        let ask = Ask {
            device: detail.device.device_id,
            whose: Whose::Run(run.run_id),
            shown: Shown::State(state),
            exclude_done: false,
            by: SyncDeviceGroupBy::Track,
            want: 1,
            expanded: Vec::new(),
        };
        match client.call::<DevicesActions>(&ask.params(None, 0, 1)).await {
            Ok(page) => Some(page.total),
            // Its rows are gone: there is nothing to look through.
            Err(error) if code(&error) == Some(ErrorCode::NotFound) => Some(0),
            Err(_) => None,
        }
    };
    let failed = count(SyncDeviceActionState::Failed).await;
    let in_doubt = count(SyncDeviceActionState::InDoubt).await;
    Some(Left {
        run: run.run_id,
        failed: failed.unwrap_or_else(|| before.map_or(0, |before| before.failed)),
        in_doubt: in_doubt.unwrap_or_else(|| before.map_or(0, |before| before.in_doubt)),
        counted: failed.is_some() && in_doubt.is_some(),
    })
}

/// Whether a rule is of things named one by one.
fn names_things(spec: &SyncDeviceRuleSpec) -> bool {
    spec.query.filter.as_ref().is_some_and(|filter| {
        matches!(
            filter.predicate,
            Predicate::ByArtist { .. }
                | Predicate::WithArtist { .. }
                | Predicate::Artists { .. }
                | Predicate::Albums { .. }
                | Predicate::Tracks { .. }
        )
    })
}

/// What the first thing a rule names is called.
async fn name_of(client: &Client, spec: SyncDeviceRuleSpec) -> Result<Option<String>, Error> {
    let artist = spec.query.filter.as_ref().is_some_and(|filter| {
        matches!(
            filter.predicate,
            Predicate::ByArtist { .. } | Predicate::WithArtist { .. } | Predicate::Artists { .. }
        )
    });
    let opened = client
        .call::<ListOpen>(&ListOpenParams {
            kind: spec.list,
            query: spec.query,
            window: Some(ListRows {
                offset: 0,
                limit: 1,
            }),
            replaces: None,
        })
        .await?;
    let _ = client
        .call::<ListClose>(&ViewParams { view: opened.view })
        .await;
    Ok(opened.rows.into_iter().next().and_then(|row| match row {
        Row::Album(tile) if artist => tile.artist_credit.map(|credit| credit.text),
        Row::Album(tile) => tile.title,
        Row::Song(song) if artist => song.artist_credit.map(|credit| credit.text),
        Row::Song(song) => song.title,
        Row::Artist(row) => row.name,
        Row::Gone(_) => None,
    }))
}

fn code(error: &Error) -> Option<ErrorCode> {
    match error {
        Error::Call(rpc) => Some(rpc.data.code),
        _ => None,
    }
}

/// What a call came to, or why it failed in words.
fn flat<T>(answer: Result<Result<T, Error>, tokio::task::JoinError>) -> Result<T, String> {
    match answer {
        Ok(Ok(read)) => Ok(read),
        Ok(Err(error)) => Err(words::refusal(&error)),
        Err(error) => Err(error.to_string()),
    }
}

fn retrying(problem: &mut Option<Problem>) {
    if let Some(problem) = problem {
        problem.retrying = true;
    }
}

fn fail(problem: &mut Option<Problem>, detail: String) {
    let now = crate::away::now_ms();
    *problem = Some(Problem::after(problem.as_ref(), detail, now));
}
