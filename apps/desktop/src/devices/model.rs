//! What is known of the devices: the list, the one chosen, and what is asked
//! of them. It lives for the app's life alongside `Link`, so that the title
//! bar's badge and a run's progress need no page open and stay in sync across
//! a main-window close and reopen ("Devices" in docs/internals/desktop.md).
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
    AlbumsList, ArtistsList, DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget,
    DevicesFormats, DevicesGet, DevicesList, DevicesMusic, DevicesPlays, DevicesResolve,
    DevicesSet, DevicesSync, DevicesUnmanaged, JobsCancel, Method, TracksList,
};
use ritornel_contract::{
    AddDeviceFolderParams, Device, DeviceActivity, DeviceAmount, DeviceAttentionLevel,
    DeviceChange, DeviceChoice, DeviceCommandParams, DeviceDetail, DeviceFigures,
    DeviceFormatOffer, DeviceGroupBy, DeviceIcon, DeviceKind, DeviceMusicParams, DeviceMusicRow,
    DeviceMusicTrackRow, DeviceOutcome, DevicePageParams, DeviceParams, DevicePlay, DevicePurpose,
    DeviceResolution, DeviceRole, DeviceRow, DeviceSettings, DeviceSetup, DeviceSpace,
    DeviceSyncParams, DeviceTrackRow, DeviceUnmanagedFile, DevicesEvent, ErrorCode, ErrorReason,
    Event, Id, JobCancelParams, ListKind, ListParams, NoParams, OpenValue, Patch, Predicate,
    ResolveDeviceParams, SetDeviceParams, SyncActionKind, SyncActionState, SyncActionsParams,
    SyncPlan, SyncRule, SyncRuleSpec, SyncRun, SyncRunState, SyncStepName, SyncStepState, Topic,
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

/// A rule as it is shown.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ShownRule<'a> {
    /// One this version reads, as it is set or was just changed to, with
    /// what it comes to where that is known.
    Read(SyncRuleSpec, Option<&'a SyncRule>),
    /// One a newer hub holds that this version cannot read, with what it
    /// does where this version knows that.
    Unreadable(Option<DeviceRole>),
}

impl<'a> ShownRule<'a> {
    /// A rule as the hub holds it.
    pub(crate) fn of(rule: &'a OpenValue<SyncRule>) -> Self {
        match rule {
            OpenValue::Known(rule) => Self::Read(rule.spec.clone(), Some(rule)),
            OpenValue::Unrecognized(rule) => {
                let role = rule.get("role").cloned().map(serde_json::from_value);
                Self::Unreadable(role.and_then(Result::ok))
            }
        }
    }

    /// What it does, where this version knows that.
    pub(crate) fn role(&self) -> Option<DeviceRole> {
        match self {
            Self::Read(spec, _) => Some(spec.role),
            Self::Unreadable(role) => *role,
        }
    }

    /// The rule as it is set, where this version reads it.
    pub(crate) fn into_spec(self) -> Option<SyncRuleSpec> {
        match self {
            Self::Read(spec, _) => Some(spec),
            Self::Unreadable(_) => None,
        }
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
    Kind(SyncActionKind),
    /// Of the last run: what failed, or what is not known to have been done.
    State(SyncActionState),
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

/// The rows and open groups of a grouped list, as last read.
#[derive(Debug, Clone)]
pub(crate) struct GroupData<R, T, M = ()> {
    pub(crate) meta: M,
    pub(crate) total: u64,
    pub(crate) rows: Vec<R>,
    pub(crate) groups: BTreeMap<String, Group<T>>,
}

impl<R, T, M> GroupData<R, T, M> {
    fn empty(meta: M) -> Self {
        Self {
            meta,
            total: 0,
            rows: Vec::new(),
            groups: BTreeMap::new(),
        }
    }
}

/// The actions listed, as last read.
pub(crate) type Rows = GroupData<DeviceRow, DeviceTrackRow, Whose>;

impl Rows {
    pub(crate) fn whose(&self) -> Whose {
        self.meta
    }
}

/// The music on a device, as last read.
pub(crate) type Music = GroupData<DeviceMusicRow, DeviceMusicTrackRow>;

/// A grouped list read a page at a time, with expandable groups.
pub(crate) struct Grouped<R, T, M = ()> {
    pub(crate) data: Option<GroupData<R, T, M>>,
    pub(crate) problem: Option<Problem>,
    reading: Reading,
    pub(crate) by: DeviceGroupBy,
    want: u64,
    pub(crate) expanded: BTreeSet<String>,
}

impl<R, T, M> Default for Grouped<R, T, M> {
    fn default() -> Self {
        Self {
            data: None,
            problem: None,
            reading: Reading::default(),
            by: DeviceGroupBy::Album,
            want: PAGE,
            expanded: BTreeSet::new(),
        }
    }
}

impl<R, T, M> Grouped<R, T, M> {
    fn clear_list(&mut self) {
        self.data = None;
        self.want = PAGE;
        self.expanded.clear();
    }

    fn reset(&mut self) {
        self.clear_list();
        self.problem = None;
        self.reading = Reading::default();
    }

    fn needs_read(&self) -> bool {
        self.data.is_none() && self.problem.is_none() && self.reading.under_way.is_none()
    }

    fn toggle(&mut self, group: &str) -> bool {
        if self.expanded.remove(group) {
            false
        } else {
            self.expanded.insert(group.to_owned());
            true
        }
    }

    fn finish(&mut self, data: GroupData<R, T, M>, group_id: impl Fn(&R) -> Option<&str>) {
        // A group that is no longer there is not asked for again.
        self.expanded.retain(|group| {
            data.rows
                .iter()
                .any(|row| group_id(row) == Some(group.as_str()))
        });
        self.data = Some(data);
        self.problem = None;
    }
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
    folder_purpose: Option<DevicePurpose>,
    room: Option<(u64, DeviceSpace)>,
    wanted: Option<DeviceAmount>,
}

/// What each format would come to, as last read, and the inputs it was read
/// beside: another plan's or room's are not this one's.
struct Formats {
    of: FormatKey,
    read: Result<Vec<DeviceFormatOffer>, String>,
}

/// What is done with the formats once they are read.
type Offered = Box<dyn FnOnce(Vec<DeviceFormatOffer>, &mut gpui::AsyncApp)>;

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

impl<T> Pages<T> {
    fn needs_read(&self) -> bool {
        self.read.is_none() && self.problem.is_none() && self.reading.under_way.is_none()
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
    fn of(&self, state: SyncActionState) -> u64 {
        match state {
            SyncActionState::InDoubt => self.in_doubt,
            _ => self.failed,
        }
    }
}

/// A run as the last event had it.
#[derive(Debug, Clone)]
struct Live {
    revision: u64,
    run: SyncRun,
    /// Whether the device has been read since and said less.
    behind: bool,
}

/// The device chosen.
pub(crate) struct Open {
    pub(crate) id: Id,
    pub(crate) detail: Option<DeviceDetail>,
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
    pub(crate) rows: Grouped<DeviceRow, DeviceTrackRow, Whose>,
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
    pub(crate) music: Grouped<DeviceMusicRow, DeviceMusicTrackRow>,
    /// Whether the files that are not Ritornel's are listed in its place.
    pub(crate) other_files: bool,
    pub(crate) plays: Pages<DevicePlay>,
    /// The files on it that are not Ritornel's, once they are looked at.
    pub(crate) unmanaged: Option<Pages<DeviceUnmanagedFile>>,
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
    queue: VecDeque<SetDeviceParams>,
    sending: bool,
    /// Moves with every change made, so that a read begun before one, and
    /// landing after it was answered, is not taken for what came of it.
    made: u64,
    /// Expected `rules_revision` for the next rule edit queued on top of this
    /// local overlay, pinned when the first rule edit is created so an
    /// intermediate refresh cannot silently overwrite concurrent server edits.
    rules_revision: Option<u64>,
    settings: Option<DeviceSettings>,
    rules: Option<Vec<SyncRuleSpec>>,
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
            rows: Grouped::default(),
            gone: None,
            left: None,
            skip_retags: None,
            plan_changed: false,
            music: Grouped::default(),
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
    pub(crate) fn for_tests(detail: DeviceDetail) -> Self {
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
                DeviceActivity::Syncing | DeviceActivity::Reading
            )
            && (self.ran || (self.auto.is_none() && detail.device.setup == DeviceSetup::Ready));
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
    pub(crate) fn formats(&self) -> Option<&[DeviceFormatOffer]> {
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
            .and_then(|detail| detail.run.as_ref().map(|run| run.sync_run_id));
        Some((plan, run.map(Into::into)))
    }

    /// Whether retags are skipped for the plan currently shown.
    pub(crate) fn skips_retags(&self) -> bool {
        self.skip_retags_key()
            .is_some_and(|key| self.skip_retags == Some(key))
    }

    /// The plan's figures as shown, respecting whether retags are skipped.
    pub(crate) fn figures<'a>(&self, plan: &'a SyncPlan) -> &'a DeviceFigures {
        if self.skips_retags() {
            &plan.figures_skipping_retags
        } else {
            &plan.figures
        }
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
            room: room.map(|room| (room.capacity_bytes, room.now)),
            wanted: plan.map(|plan| plan.wanted),
        }
    }

    /// Whether the rows listed leave out what a run has done: while one is
    /// under way, what is done is no longer a change to come.
    fn leaves_out_done(&self) -> bool {
        self.running().is_some() && !matches!(self.shown, Shown::State(_))
    }

    /// What the actions are grouped by. A choice is made, and a reason said,
    /// for one track at a time.
    pub(crate) fn grouped(&self) -> DeviceGroupBy {
        match self.shown {
            Shown::Kind(SyncActionKind::Conflict) | Shown::State(_) => DeviceGroupBy::Track,
            _ => self.rows.by,
        }
    }

    /// The run under way.
    pub(crate) fn running(&self) -> Option<&SyncRun> {
        self.detail.as_ref().and_then(active_run)
    }

    /// Takes in a run as an event has it, unless what is shown is newer: an
    /// event may be taken up after a read that was answered later. Returns
    /// whether it was taken.
    fn hear(&mut self, revision: u64, run: &SyncRun) -> bool {
        let Some(detail) = &mut self.detail else {
            return false;
        };
        let older = self.read_here && revision < detail.device.device_revision
            || self
                .live
                .as_ref()
                .is_some_and(|live| revision < live.revision);
        let over = detail.run.as_ref().is_some_and(|now| {
            now.sync_run_id == run.sync_run_id && now.state == SyncRunState::Ended
        });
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
            return detail
                .run
                .as_ref()
                .map(|run| Whose::Run(run.sync_run_id.into()));
        }
        // A run has rows of its own once it has settled on them.
        if let Some(run) = self.running()
            && run.steps.iter().any(|step| {
                matches!(step.step, SyncStepName::Copy | SyncStepName::Finish)
                    && step.state != SyncStepState::ToCome
            })
        {
            return Some(Whose::Run(run.sync_run_id.into()));
        }
        detail
            .plan
            .as_ref()
            .map(|plan| Whose::Plan(plan.plan_revision))
    }
}

/// The active (non-ended) run on a device, if any.
pub(crate) fn active_run(detail: &DeviceDetail) -> Option<&SyncRun> {
    detail
        .run
        .as_ref()
        .filter(|run| run.state != SyncRunState::Ended)
}

/// The part a device opens on, where the work is: Changes while a run is under
/// way, its rules before it is set up, Changes while anything is to be done,
/// went wrong, or the plan is absent after an unfinished run, and otherwise
/// what is on it.
fn opens_on(detail: &DeviceDetail) -> View {
    if active_run(detail).is_some() {
        return View::Changes;
    }
    if detail.device.setup == DeviceSetup::New {
        return View::Rules;
    }
    let pending = detail
        .plan
        .as_ref()
        .is_some_and(|plan| super::changes::all(&plan.counts) > 0);
    let asks = detail.device.attention.level != DeviceAttentionLevel::None;
    let unfinished = detail.plan.is_none()
        && detail.run.as_ref().is_some_and(|run| {
            !matches!(
                run.outcome,
                Some(DeviceOutcome::Complete | DeviceOutcome::NotStarted)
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
    pub(crate) fn of(detail: &DeviceDetail, doing: Option<Doing>, skip_retags: bool) -> Self {
        if let Some(run) = active_run(detail) {
            let stopping = run.state == SyncRunState::Stopping || doing == Some(Doing::Stopping);
            return Self {
                does: Primary::Stop,
                enabled: doing.is_none() && !stopping,
                busy: stopping,
            };
        }
        if detail.device.setup == DeviceSetup::Ignored {
            return Self {
                does: Primary::Use,
                enabled: doing.is_none(),
                busy: false,
            };
        }
        let does = if detail.device.setup == DeviceSetup::New {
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
                && !detail.start.requires_accept_cut
                && !nothing_left,
            busy: doing == Some(Doing::Starting),
        }
    }
}

/// Whether a sync of the plan shown may be asked for.
pub(crate) fn may_sync(detail: &DeviceDetail) -> bool {
    detail.start.can_sync && detail.device.connection.problem.is_none()
}

/// Whether a device can be ejected now. `None` where it never is.
pub(crate) fn may_eject(detail: &DeviceDetail, doing: Option<Doing>) -> Option<bool> {
    detail
        .capabilities
        .eject
        .then(|| detail.device.connection.attached && may_let_go(detail, doing))
}

/// Whether a device can be ignored or forgotten now.
pub(crate) fn may_let_go(detail: &DeviceDetail, doing: Option<Doing>) -> bool {
    doing.is_none()
        && detail.device.activity == DeviceActivity::Idle
        && active_run(detail).is_none()
}

/// Whether an event only says how far a run already shown has come: the
/// same run, at the same step, and nothing else of its device. A read would
/// say no more.
fn only_progress(event: &DevicesEvent, device: &Device, run: Option<&SyncRun>) -> bool {
    let Some(said) = &event.run else {
        return false;
    };
    device.activity == DeviceActivity::Syncing
        && event
            .changed
            .iter()
            .all(|what| matches!(what, DeviceChange::State | DeviceChange::Actions))
        && run.is_none_or(|run| {
            run.sync_run_id == said.sync_run_id
                && run.state == said.state
                && run.steps == said.steps
        })
}

/// The devices as the column has them: players, then folders, and those
/// ignored last, each by name.
pub(crate) fn in_order(devices: &[Device]) -> Vec<&Device> {
    let mut sorted: Vec<&Device> = devices.iter().collect();
    sorted.sort_by_cached_key(|device| {
        (
            device.setup == DeviceSetup::Ignored,
            device.kind == DeviceKind::Folder,
            device.name.to_lowercase(),
            device.device_id,
        )
    });
    sorted
}

/// The worst of what the devices ask for, for the tab's badge. One that is
/// only new is announced by its place in the list, not by a badge.
pub(crate) fn badge(devices: &[Device]) -> Option<Status> {
    let mut worst = None;
    for device in devices {
        match device.attention.level {
            DeviceAttentionLevel::Failed => return Some(Status::Fail),
            DeviceAttentionLevel::NeedsYou => worst = Some(Status::Need),
            DeviceAttentionLevel::None => {}
        }
    }
    worst
}

/// Keeps that a device's last run wrote something since it was connected.
fn note_written(written: &mut HashMap<Id, i64>, device: &Device) {
    if let (Some(since), Some(last)) = (device.connection.since_at_ms, device.last_sync)
        && device.connection.attached
        && last.actions_done > 0
        && since <= last.at_ms
    {
        written.insert(device.device_id.into(), since);
    }
}

pub(crate) struct Devices {
    link: Entity<Link>,
    notices: Entity<Notices>,
    net: Option<Arc<Net>>,
    pub(crate) list: Option<Vec<Device>>,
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
    /// Ordered `Topic::Devices` subscription state for the active session so
    /// gaining and losing portable sync cannot reorder subscribe/unsubscribe.
    devices_topic: Option<(Arc<Client>, tokio::sync::watch::Sender<bool>)>,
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
                    devices.devices_topic = None;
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
            devices_topic: None,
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

    pub(super) fn notices(&self) -> &Entity<Notices> {
        &self.notices
    }

    pub(crate) fn net(&self) -> Option<&Arc<Net>> {
        self.net.as_ref()
    }

    fn device_net(&self) -> Option<Arc<Net>> {
        self.net.clone().filter(|net| net.devices)
    }

    fn open_net(&mut self) -> Option<(Arc<Net>, &mut Open)> {
        let net = self.device_net()?;
        let open = self.open.as_mut()?;
        Some((net, open))
    }

    pub(crate) fn open_id(&self) -> Option<Id> {
        self.open.as_ref().map(|open| open.id)
    }

    pub(crate) fn detail(&self) -> Option<&DeviceDetail> {
        self.open.as_ref().and_then(|open| open.detail.as_ref())
    }

    /// Whether the server syncs devices. With no session, what was last
    /// known of it: the tab does not come and go with the connection.
    pub(crate) fn offered(&self) -> bool {
        self.offered
    }

    /// The hub a device is on, where this server is not it.
    pub(crate) fn host_name(&self, device: &Device) -> Option<String> {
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
                    || reading(&open.rows.reading)
                    || reading(&open.music.reading)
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

    /// The live session's client, for tests that push events onto it.
    #[cfg(test)]
    pub(crate) fn client(&self) -> Option<Arc<ritornel_client::Client>> {
        self.net.as_ref().map(|net| Arc::clone(&net.client))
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
    pub(crate) fn settings(&self) -> Option<&DeviceSettings> {
        let open = self.open.as_ref()?;
        self.sets
            .get(&open.id)
            .and_then(|sets| sets.settings.as_ref())
            .or(open.detail.as_ref().map(|detail| &detail.settings))
    }

    /// Its rules as they are shown, in order.
    pub(crate) fn rules(&self) -> Vec<ShownRule<'_>> {
        let Some((id, detail)) = self
            .open
            .as_ref()
            .and_then(|open| Some((open.id, open.detail.as_ref()?)))
        else {
            return Vec::new();
        };
        let changed = self.sets.get(&id).and_then(|sets| sets.rules.as_ref());
        let Some(specs) = changed else {
            return detail.rules.iter().map(ShownRule::of).collect();
        };
        // What a rule came to is not what it comes to once it is changed.
        specs
            .iter()
            .map(|spec| {
                let mut read = detail.rules.iter().filter_map(OpenValue::known);
                ShownRule::Read(spec.clone(), read.find(|rule| rule.spec == *spec))
            })
            .collect()
    }

    /// Whether the authoritative hub for this session speaks a contract
    /// version newer than this build, so whole-list rule replacement could
    /// strip fields this version cannot read.
    fn hub_is_newer(&self) -> bool {
        self.net
            .as_ref()
            .and_then(|net| net.client.descriptor())
            .is_some_and(|desc| desc.hub_is_newer())
    }

    /// Its rules as they are shown, to change and send back whole, or `None`
    /// while it holds one this version cannot read or the authoritative hub
    /// speaks a newer contract: the list is sent whole, so it is not changed
    /// over rules or fields this build may not know.
    pub(crate) fn rule_specs(&self) -> Option<Vec<SyncRuleSpec>> {
        if self.hub_is_newer() {
            return None;
        }
        let open = self.open.as_ref()?;
        let changed = self.sets.get(&open.id).and_then(|sets| sets.rules.clone());
        changed.or_else(|| open.detail.as_ref()?.rule_specs())
    }

    /// Whether [`Self::rule_specs`] has the rules to change: it holds none
    /// this version cannot read, and the authoritative hub does not speak a
    /// newer contract version.
    pub(crate) fn rules_readable(&self) -> bool {
        if self.hub_is_newer() {
            return false;
        }
        let Some(open) = &self.open else {
            return false;
        };
        let changed = self
            .sets
            .get(&open.id)
            .is_some_and(|sets| sets.rules.is_some());
        let read = |detail: &DeviceDetail| detail.rules.iter().all(|rule| rule.known().is_some());
        changed || open.detail.as_ref().is_some_and(read)
    }

    /// A device's name as it is shown.
    pub(crate) fn name(&self, device: &Device) -> String {
        self.sets
            .get(&Id::from(device.device_id))
            .and_then(|sets| sets.name.clone())
            .unwrap_or_else(|| device.name.clone())
    }

    /// A device's drawing as it is shown.
    pub(crate) fn icon(&self, device: &Device) -> DeviceIcon {
        let mut icon = device.icon.clone();
        let sets = self.sets.get(&Id::from(device.device_id));
        if let Some(key) = sets.and_then(|sets| sets.icon.clone()) {
            icon.key = key;
        }
        icon
    }

    fn start_devices_topic(&mut self, net: &Net, initial: bool) {
        let (tx, mut rx) = tokio::sync::watch::channel(initial);
        let client = Arc::clone(&net.client);
        let worker_client = Arc::clone(&client);
        net.rt().spawn(async move {
            let mut subscribed = initial;
            loop {
                let want = *rx.borrow_and_update();
                if want != subscribed {
                    let ok = if want {
                        worker_client.subscribe(&[Topic::Devices]).await.is_ok()
                    } else {
                        worker_client.unsubscribe(&[Topic::Devices]).await.is_ok()
                    };
                    if ok {
                        subscribed = want;
                    }
                }
                if rx.changed().await.is_err() {
                    break;
                }
            }
        });
        self.devices_topic = Some((client, tx));
    }

    fn set_devices_topic(&mut self, net: &Net, want: bool) {
        let same_client = self
            .devices_topic
            .as_ref()
            .is_some_and(|(client, _)| Arc::ptr_eq(client, &net.client));
        if !same_client {
            self.start_devices_topic(net, !want);
        }
        if let Some((_, tx)) = &self.devices_topic {
            tx.send_replace(want);
        }
    }

    fn cancel_reads(&mut self) {
        self.list_here = false;
        self.list_reading = Reading::default();
        if let Some(open) = &mut self.open {
            open.reading = Reading::default();
            open.rows.reading = Reading::default();
            open.music.reading = Reading::default();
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
    }

    fn clear_unavailable(&mut self) {
        self.cancel_reads();
        self.doing.clear();
        self.progress.clear();
        self.sets.clear();
        self.adding = false;
        self.missed = false;
        self.list = None;
        self.list_problem = None;
        self.open = None;
    }

    fn connected(&mut self, net: Arc<Net>, cx: &mut Context<Self>) {
        let devices = net.devices;
        self.offered = devices;
        self.start_devices_topic(&net, devices);
        self.net = Some(net);
        self.doing.clear();
        self.progress.clear();
        self.sets.clear();
        self.adding = false;
        // Nothing read through the last session is taken now.
        self.cancel_reads();
        if devices {
            self.read_all(cx);
        } else {
            self.list = None;
            self.list_problem = None;
            self.open = None;
        }
        cx.notify();
    }

    /// The same server, with what it now says of itself: its descriptor may
    /// have gained or lost `devices` (with or without a role change), and a
    /// hub that is back is asked again.
    fn restated(&mut self, net: Arc<Net>, cx: &mut Context<Self>) {
        let before = self.net.replace(Arc::clone(&net));
        self.offered = net.devices;
        let began = net.devices && before.as_ref().is_some_and(|before| !before.devices);
        let ended = !net.devices && before.as_ref().is_some_and(|before| before.devices);
        let back = before
            .as_ref()
            .is_some_and(|before| crate::away::back(before, &net));
        if began || ended {
            self.set_devices_topic(&net, net.devices);
        }
        if !net.devices {
            self.clear_unavailable();
            cx.notify();
            return;
        }
        if back {
            // The hub may have begun again while it was away.
            self.cancel_reads();
        }
        if self.hub_is_newer() {
            for sets in self.sets.values_mut() {
                sets.queue.retain(|params| params.rules.is_none());
                sets.rules = None;
                sets.rules_revision = None;
            }
        }
        if began || back {
            self.read_all(cx);
        }
        cx.notify();
    }

    /// Something of a device changed.
    pub(crate) fn heard(&mut self, event: &DevicesEvent, cx: &mut Context<Self>) {
        if self.device_net().is_none() {
            return;
        }
        let before = self.percent(event.device_id.into());
        match event
            .run
            .as_ref()
            .filter(|run| run.state != SyncRunState::Ended)
        {
            Some(run) => {
                let progress = words::run_progress(run);
                self.progress.insert(event.device_id.into(), progress);
            }
            None => drop(self.progress.remove(&Id::from(event.device_id))),
        }
        let progress_changed = self.percent(event.device_id.into()) != before;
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
        let Some(open) = self
            .open
            .as_mut()
            .filter(|open| open.id == event.device_id.into())
        else {
            if progress_changed {
                cx.notify();
            }
            return;
        };
        let changed = |what| event.changed.contains(&what);
        let (actions, music, plays, plan) = (
            changed(DeviceChange::Actions),
            changed(DeviceChange::Music),
            changed(DeviceChange::Plays),
            changed(DeviceChange::Plan),
        );
        if plan {
            open.formats_epoch = open.formats_epoch.wrapping_add(1);
        }
        if let Some(run) = &event.run
            && open
                .skip_retags
                .is_some_and(|(_, seen)| seen != Some(run.sync_run_id.into()))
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
        if plan {
            self.read_unmanaged_if_seen(cx);
        }
        if !progress {
            self.read_detail(cx);
        }
    }

    fn read_unmanaged_if_seen(&mut self, cx: &mut Context<Self>) {
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.unmanaged.is_some())
        {
            self.read_unmanaged(cx);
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
        self.read_unmanaged_if_seen(cx);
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
        let Some(net) = self.device_net() else {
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
        self.follow(
            cx,
            read,
            |devices| Some(&mut devices.list_reading),
            |devices, answer, cx| match flat(answer) {
                Ok(list) => devices.listed(list.devices, cx),
                Err(detail) => fail(&mut devices.list_problem, detail),
            },
            Self::read_list,
        );
    }

    /// The devices there are. The one chosen stays, or else the first is.
    fn listed(&mut self, mut list: Vec<Device>, cx: &mut Context<Self>) {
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
            .retain(|id, _| list.iter().any(|device| device.device_id == (*id).into()));
        self.progress.retain(|id, _| {
            list.iter().any(|device| {
                device.device_id == (*id).into() && device.activity == DeviceActivity::Syncing
            })
        });
        self.written
            .retain(|id, _| list.iter().any(|device| device.device_id == (*id).into()));
        for device in &list {
            note_written(&mut self.written, device);
        }
        let chosen = self.open_id();
        let kept = chosen.filter(|id| list.iter().any(|device| device.device_id == (*id).into()));
        let first = in_order(&list).first().map(|device| device.device_id);
        self.list = Some(list);
        if kept.is_none() {
            match first {
                Some(id) => self.choose(id.into(), cx),
                None => self.open = None,
            }
        }
    }

    /// Opens a device's page.
    pub(crate) fn choose(&mut self, id: Id, cx: &mut Context<Self>) {
        if self.open_id() == Some(id) {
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
        let Some((net, open)) = self.open_net() else {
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
                .call::<DevicesGet>(&DeviceParams {
                    device_id: id.into(),
                })
                .await?;
            let left = left_by(&client, &detail, before).await;
            Ok::<_, Error>((detail, left))
        });
        self.follow(
            cx,
            read,
            move |devices| devices.opened(id).map(|open| &mut open.reading),
            move |devices, answer, cx| match answer {
                Ok(Ok((detail, left))) => devices.have(id, detail, left, settled, cx),
                Ok(Err(error)) if code(&error) == Some(ErrorCode::NotFound) => {
                    devices.read_list(cx);
                }
                answer => {
                    if let (Err(detail), Some(open)) = (flat(answer), devices.opened(id)) {
                        fail(&mut open.problem, detail);
                    }
                }
            },
            Self::read_detail,
        );
    }

    /// The device chosen, if it is `id` still.
    fn opened(&mut self, id: Id) -> Option<&mut Open> {
        self.open.as_mut().filter(|open| open.id == id)
    }

    /// Takes in what was read of the device chosen.
    fn have(
        &mut self,
        id: Id,
        detail: DeviceDetail,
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
            .find(|device| device.device_id == id.into())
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
        let skip_key =
            revision.map(|plan| (plan, detail.run.as_ref().map(|run| run.sync_run_id.into())));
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
                open.rows.clear_list();
            }
        }
        let same_spec = |a: &OpenValue<SyncRule>, b: &OpenValue<SyncRule>| match (a, b) {
            (OpenValue::Known(a), OpenValue::Known(b)) => a.spec == b.spec,
            (a, b) => a == b,
        };
        if open.detail.as_ref().is_some_and(|prev| {
            prev.rules.len() != detail.rules.len()
                || prev
                    .rules
                    .iter()
                    .zip(&detail.rules)
                    .any(|(a, b)| !same_spec(a, b))
        }) {
            open.formats_epoch = open.formats_epoch.wrapping_add(1);
        }
        open.detail = Some(detail);
        open.settle();
        let whose = open.whose();
        let stale = open.rows.problem.is_some()
            || match &open.rows.data {
                Some(rows) => whose.is_some_and(|whose| whose != rows.whose()),
                None => true,
            };
        if whose.is_none() {
            open.rows.data = None;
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
                let music = open.music.needs_read();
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
            View::History if open.plays.needs_read() => self.read_plays(cx),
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

    pub(crate) fn group(&mut self, by: DeviceGroupBy, cx: &mut Context<Self>) {
        self.relist(cx, |open| open.rows.by = by);
    }

    /// Lists the actions otherwise: from the first again.
    fn relist(&mut self, cx: &mut Context<Self>, how: impl FnOnce(&mut Open)) {
        let Some(open) = &mut self.open else {
            return;
        };
        how(open);
        open.rows.reset();
        self.read_rows(cx);
        cx.notify();
    }

    pub(crate) fn toggle_skip_retags(&mut self, cx: &mut Context<Self>) {
        if !self.may_change() {
            return;
        }
        if let Some(open) = &mut self.open {
            let key = open.skip_retags_key();
            open.skip_retags = if open.skips_retags() { None } else { key };
            cx.notify();
        }
    }

    pub(crate) fn more_rows(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.open {
            open.rows.want += PAGE;
        }
        self.read_rows(cx);
    }

    /// Opens a group, or closes it.
    pub(crate) fn toggle_group(&mut self, group: &str, cx: &mut Context<Self>) {
        if self
            .open
            .as_mut()
            .is_some_and(|open| open.rows.toggle(group))
        {
            self.read_rows(cx);
        }
        cx.notify();
    }

    pub(crate) fn read_rows(&mut self, cx: &mut Context<Self>) {
        let Some((net, open)) = self.open_net() else {
            return;
        };
        let Some(whose) = open.whose() else {
            return;
        };
        if matches!(whose, Whose::Plan(revision) if open.gone == Some(revision))
            || !open.rows.reading.begins()
        {
            return;
        }
        retrying(&mut open.rows.problem);
        let id = open.id;
        let base = action_params(
            id,
            whose,
            open.shown,
            open.leaves_out_done(),
            open.grouped(),
        );
        let want = open.rows.want;
        let expanded: Vec<String> = open.rows.expanded.iter().cloned().collect();
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            let rows = fetch_grouped(
                whose,
                want,
                expanded,
                move |parent_id, offset, limit| {
                    let client = Arc::clone(&client);
                    let params = SyncActionsParams {
                        parent_key: parent_id,
                        offset,
                        limit,
                        ..base.clone()
                    };
                    async move {
                        let page = client.call::<DevicesActions>(&params).await?;
                        Ok(Page::new(page.total, None, page.rows))
                    }
                },
                |row| match row {
                    DeviceRow::Track(track) => Some(*track),
                    DeviceRow::Group(_) => None,
                },
            )
            .await?
            .unwrap_or_else(|| GroupData::empty(whose));
            Ok::<_, Error>(rows)
        });
        self.follow(
            cx,
            read,
            move |devices| devices.opened(id).map(|open| &mut open.rows.reading),
            move |devices, answer, cx| devices.have_rows(id, whose, answer, cx),
            Self::read_rows,
        );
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
                open.rows.finish(rows, |row| match row {
                    DeviceRow::Group(group) => Some(group.group_key.as_str()),
                    DeviceRow::Track(_) => None,
                });
                // The plan moved, or the run settled, while they were read.
                if open.whose().is_some_and(|now| now != whose) {
                    open.rows.reading.again = true;
                }
            }
            // The plan has moved: the device says to which. What was shown
            // stays until then.
            Ok(Err(error)) if code(&error) == Some(ErrorCode::PlanStale) => {
                open.rows.problem = None;
                if let Whose::Plan(revision) = whose {
                    open.gone = Some(revision);
                }
                self.read_detail(cx);
            }
            // A later run's rows took the place of this one's, or it has
            // none yet.
            Ok(Err(error)) if words::refused_for(&error) == Some(ErrorReason::ActionsExpired) => {
                open.rows.problem = None;
                if matches!(open.shown, Shown::State(_)) {
                    open.shown = Shown::All;
                    open.left = None;
                    open.rows.data = None;
                    open.rows.reading.again = true;
                }
            }
            answer => {
                if let Err(detail) = flat(answer) {
                    fail(&mut open.rows.problem, detail);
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
            .is_some_and(|open| open.music.data.is_some() || open.view() == View::OnDevice)
        {
            self.read_music(cx);
        }
    }

    pub(crate) fn read_music(&mut self, cx: &mut Context<Self>) {
        let Some((net, open)) = self.open_net() else {
            return;
        };
        if !open.music.reading.begins() {
            return;
        }
        retrying(&mut open.music.problem);
        let id = open.id;
        let by = open.music.by;
        let want = open.music.want;
        let expanded: Vec<String> = open.music.expanded.iter().cloned().collect();
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            fetch_grouped(
                (),
                want,
                expanded,
                move |parent_id, offset, limit| {
                    let client = Arc::clone(&client);
                    let params = DeviceMusicParams {
                        device_id: id.into(),
                        group_by: Some(by),
                        parent_key: parent_id,
                        offset,
                        limit,
                    };
                    async move {
                        let page = client.call::<DevicesMusic>(&params).await?;
                        Ok(Page::new(page.total, Some(page.device_revision), page.rows))
                    }
                },
                |row| match row {
                    DeviceMusicRow::Track(track) => Some(*track),
                    DeviceMusicRow::Group(_) => None,
                },
            )
            .await
        });
        self.follow(
            cx,
            read,
            move |devices| devices.opened(id).map(|open| &mut open.music.reading),
            move |devices, answer, _| {
                let Some(open) = devices.opened(id) else {
                    return;
                };
                match flat(answer) {
                    Ok(Some(music)) => {
                        open.music.finish(music, |row| match row {
                            DeviceMusicRow::Group(group) => Some(group.group_key.as_str()),
                            DeviceMusicRow::Track(_) => None,
                        });
                    }
                    // The device moved between pages or open groups: keep
                    // the last coherent list and read again.
                    Ok(None) => {
                        open.music.problem = None;
                        open.music.reading.again = true;
                    }
                    Err(detail) => fail(&mut open.music.problem, detail),
                }
            },
            Self::read_music,
        );
    }

    /// Groups the music on it otherwise: from the first again.
    pub(crate) fn group_music(&mut self, by: DeviceGroupBy, cx: &mut Context<Self>) {
        let Some(open) = &mut self.open else {
            return;
        };
        open.music.by = by;
        open.music.reset();
        self.read_music(cx);
        cx.notify();
    }

    pub(crate) fn more_music(&mut self, cx: &mut Context<Self>) {
        if let Some(open) = &mut self.open {
            open.music.want += PAGE;
        }
        self.read_music(cx);
    }

    /// Opens a group of the music on it, or closes it.
    pub(crate) fn toggle_music_group(&mut self, group: &str, cx: &mut Context<Self>) {
        if self
            .open
            .as_mut()
            .is_some_and(|open| open.music.toggle(group))
        {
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
            |client, params| async move {
                let page = client.call::<DevicesPlays>(&params).await?;
                Ok((page.total, page.plays))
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
            |client, params| async move {
                let page = client.call::<DevicesUnmanaged>(&params).await?;
                Ok((page.total, page.files))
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
    fn read_pages<T, Fut>(
        &mut self,
        cx: &mut Context<Self>,
        pages: fn(&mut Open) -> Option<&mut Pages<T>>,
        call: fn(Arc<Client>, DevicePageParams) -> Fut,
        again: fn(&mut Self, &mut Context<Self>),
    ) where
        T: Send + 'static,
        Fut: Future<Output = Result<(u64, Vec<T>), Error>> + Send + 'static,
    {
        let Some((net, open)) = self.open_net() else {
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
            let page = fetch_pages(want, move |offset, limit| {
                let client = Arc::clone(&client);
                let params = DevicePageParams {
                    device_id: id.into(),
                    offset,
                    limit,
                };
                async move {
                    let (total, rows) = call(client, params).await?;
                    Ok(Page::new(total, None, rows))
                }
            })
            .await?
            .unwrap_or_else(|| Page::new(0, None, Vec::new()));
            Ok::<_, Error>((page.total, page.rows))
        });
        self.follow(
            cx,
            read,
            move |devices| {
                devices
                    .opened(id)
                    .and_then(pages)
                    .map(|list| &mut list.reading)
            },
            move |devices, answer, _| {
                let Some(list) = devices.opened(id).and_then(pages) else {
                    return;
                };
                match flat(answer) {
                    Ok(read) => {
                        list.read = Some(read);
                        list.problem = None;
                    }
                    Err(detail) => fail(&mut list.problem, detail),
                }
            },
            again,
        );
    }

    /// Waits for `read`, hands its result to `apply`, and if another refresh
    /// was requested while it was in flight waits [`SPACING`] before calling
    /// `reread`.
    fn follow<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        read: tokio::task::JoinHandle<T>,
        reading: impl Fn(&mut Self) -> Option<&mut Reading> + 'static,
        apply: impl FnOnce(&mut Self, Result<T, tokio::task::JoinError>, &mut Context<Self>) + 'static,
        reread: fn(&mut Self, &mut Context<Self>),
    ) {
        if let Some(slot) = reading(self) {
            slot.under_way = Some(cx.spawn(async move |this, cx| {
                let answer = read.await;
                let again = this
                    .update(cx, |devices, cx| {
                        apply(devices, answer, cx);
                        cx.notify();
                        reading(devices).is_some_and(|reading| reading.again)
                    })
                    .unwrap_or(false);
                if again {
                    cx.background_executor().timer(SPACING).await;
                }
                this.update(cx, |devices, cx| {
                    if reading(devices).is_some_and(Reading::ends) {
                        reread(devices, cx);
                    }
                })
                .ok();
            }));
        }
        cx.notify();
    }

    // -------------------------------------------------------- what is asked

    /// Sends a command, and hands what came of it to `done`.
    fn send<M: Method + 'static>(
        &mut self,
        timeout: Option<Duration>,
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
        let timeout = timeout.unwrap_or(Client::DEFAULT_CALL_TIMEOUT);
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
                    .is_some_and(|now| now.same_session(&net) && now.devices);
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

    /// Sends an exclusive device command, marking `id` busy with `doing` until
    /// it finishes and refreshing afterward.
    fn send_doing<M: Method + 'static>(
        &mut self,
        id: Id,
        doing: Doing,
        timeout: Option<Duration>,
        cx: &mut Context<Self>,
        params: impl FnOnce(Id) -> M::Params,
        done: impl FnOnce(&mut Self, Result<M::Result, Error>, &mut Context<Self>) + 'static,
    ) where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        self.doing.insert(id, doing);
        self.send::<M>(timeout, cx, params, move |devices, answer, cx| {
            devices.doing.remove(&id);
            done(devices, answer, cx);
            devices.read_after(id, cx);
        });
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
        self.send_doing::<DevicesSync>(
            id,
            Doing::Starting,
            None,
            cx,
            |idempotency_key| DeviceSyncParams {
                command_id: idempotency_key.into(),
                device_id: id.into(),
                plan_revision: revision,
                begin_again,
                accept_cut,
                skip_retags,
            },
            move |devices, answer, cx| match answer {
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
        self.send_doing::<JobsCancel>(
            id,
            Doing::Stopping,
            None,
            cx,
            |idempotency_key| JobCancelParams {
                command_id: idempotency_key.into(),
                job_id: job,
            },
            move |devices, answer, cx| {
                if let Err(error) = answer {
                    devices.say_failed(&error, cx);
                }
            },
        );
    }

    /// Whether a run was seen to write something to a device since it was
    /// connected, as long as it is.
    pub(crate) fn wrote(&self, device: &Device) -> bool {
        device.connection.attached
            && device.connection.since_at_ms.is_some()
            && self.written.get(&Id::from(device.device_id)).copied()
                == device.connection.since_at_ms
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
        self.send_doing::<DevicesEject>(
            id,
            Doing::Ejecting,
            Some(DEVICE_IO_TIMEOUT),
            cx,
            |idempotency_key| DeviceCommandParams {
                command_id: idempotency_key.into(),
                device_id: id.into(),
            },
            move |devices, answer, cx| match answer {
                Ok(_) => {
                    let safe = format!("{name} is safe to unplug");
                    let said = match then {
                        Some(then) => format!("{safe}. {then}"),
                        None => safe,
                    };
                    devices.say(said, cx);
                }
                Err(error) => devices.say_wrong(words::eject_refusal(&name, &error), cx),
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
        self.send_doing::<DevicesForget>(
            id,
            Doing::Forgetting,
            Some(DEVICE_IO_TIMEOUT),
            cx,
            |idempotency_key| DeviceCommandParams {
                command_id: idempotency_key.into(),
                device_id: id.into(),
            },
            move |devices, answer, cx| match answer {
                Ok(_) => {
                    devices.say(format!("{name} is forgotten"), cx);
                    if let Some(list) = devices.list.take() {
                        let rest = list
                            .into_iter()
                            .filter(|device| device.device_id != id.into())
                            .collect();
                        devices.listed(rest, cx);
                    } else if devices.opened(id).is_some() {
                        devices.open = None;
                    }
                }
                Err(error) => devices.say_failed(&error, cx),
            },
        );
    }

    /// Makes a choice on one conflict, as it was shown, or on every one.
    pub(crate) fn resolve(
        &mut self,
        one: Option<(Id, String)>,
        choice: DeviceChoice,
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
        let Some(Whose::Plan(plan_revision)) = open.rows.data.as_ref().map(Rows::whose) else {
            return;
        };
        let id = open.id;
        let (choices, all) = match one {
            Some((action_id, signature)) => (
                vec![DeviceResolution {
                    sync_action_id: action_id.into(),
                    signature,
                    choice,
                }],
                None,
            ),
            None => (Vec::new(), Some(choice)),
        };
        self.send_doing::<DevicesResolve>(
            id,
            Doing::Resolving,
            None,
            cx,
            move |idempotency_key| ResolveDeviceParams {
                command_id: idempotency_key.into(),
                device_id: id.into(),
                plan_revision,
                choices,
                all,
            },
            move |devices, answer, cx| match answer {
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
            },
        );
    }

    // ------------------------------------------------------------- settings

    /// The device chosen, where this session may change it.
    fn changeable(&self) -> Option<Id> {
        self.open_id().filter(|_| self.may_change())
    }

    /// Changes settings of the device chosen, shown as changed at once.
    pub(crate) fn set(
        &mut self,
        cx: &mut Context<Self>,
        shown: impl FnOnce(&mut DeviceSettings),
        change: impl FnOnce(&mut SetDeviceParams),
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
        shown: impl FnOnce(&mut DeviceSettings),
        change: impl FnOnce(&mut SetDeviceParams),
    ) {
        if self.open_id() == Some(id) {
            self.set(cx, shown, change);
        }
    }

    /// Sets `id`'s reserve or space limit (`reserve = true` for keep-free) if
    /// `id` is still the device open.
    pub(crate) fn set_room_bound(
        &mut self,
        id: Id,
        reserve: bool,
        bytes: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        if reserve {
            self.set_on(
                id,
                cx,
                |s| s.reserve_bytes = bytes,
                |p| p.reserve_bytes = Patch::from_option(bytes),
            );
        } else {
            self.set_on(
                id,
                cx,
                |s| s.limit_bytes = bytes,
                |p| p.limit_bytes = Patch::from_option(bytes),
            );
        }
    }

    /// Changes what goes on the device chosen.
    pub(crate) fn set_rules(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Vec<SyncRuleSpec>),
    ) {
        let Some(id) = self.changeable().filter(|_| self.detail().is_some()) else {
            return;
        };
        let Some(before) = self.rule_specs() else {
            return;
        };
        let mut rules = before.clone();
        change(&mut rules);
        if rules == before {
            return;
        }
        let base_rev = self.detail().map(|detail| detail.rules_revision);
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
            .detail()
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
            .detail()
            .is_some_and(|detail| may_let_go(detail, doing));
        if let Some(id) = self.changeable().filter(|_| may) {
            self.queue(id, |params| params.ignored = Some(ignored), cx);
        }
    }

    fn queue(&mut self, id: Id, change: impl FnOnce(&mut SetDeviceParams), cx: &mut Context<Self>) {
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
        let newer = self.hub_is_newer();
        let Some(sets) = self.sets.get_mut(&id).filter(|sets| !sets.sending) else {
            return;
        };
        let mut params = loop {
            let Some(next) = sets.queue.pop_front() else {
                return;
            };
            if newer && next.rules.is_some() {
                sets.rules = None;
                sets.rules_revision = None;
                continue;
            }
            break next;
        };
        sets.sending = true;
        self.send::<DevicesSet>(
            None,
            cx,
            |key| {
                params.command_id = key.into();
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
        purpose: Option<DevicePurpose>,
        cx: &mut Context<Self>,
    ) {
        if !self.may_add() || self.adding {
            return;
        }
        self.adding = true;
        let name = crate::settings::words::folder_name(&path, "Folder");
        self.send::<DevicesAddFolder>(
            None,
            cx,
            |idempotency_key| AddDeviceFolderParams {
                command_id: idempotency_key.into(),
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
                            device.setup == DeviceSetup::New && device.icon.key.is_none()
                        });
                        let mut list = devices.list.take().unwrap_or_default();
                        list.retain(|one| one.device_id != id);
                        list.push(device);
                        devices.list = Some(list);
                        devices.choose(id.into(), cx);
                        if icon.is_some() {
                            devices.set_icon(icon, cx);
                        }
                        devices.read_after(id.into(), cx);
                    }
                    Err(error) => devices.say_failed(&error, cx),
                }
            },
        );
    }

    /// Says that the system's folder chooser failed.
    pub(crate) fn chooser_failed(&self, error: &str, cx: &mut Context<Self>) {
        self.say_wrong(format!("The folder chooser failed ({error})."), cx);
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
        let Some((net, open)) = self.open_net() else {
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
                    &DeviceParams {
                        device_id: id.into(),
                    },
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
        then: impl FnOnce(Vec<DeviceFormatOffer>, &mut gpui::AsyncApp) + 'static,
    ) {
        let Some(id) = self.open_id() else {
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
        let Some(net) = self.device_net() else {
            return;
        };
        let rules = self.rules();
        let Some(open) = &self.open else {
            return;
        };
        let id = open.id;
        let unnamed: Vec<SyncRuleSpec> = rules
            .into_iter()
            .filter_map(ShownRule::into_spec)
            .filter(|spec| {
                names_things(spec)
                    && !open.names.contains_key(&Id::from(spec.sync_rule_id))
                    && !open.naming.contains_key(&Id::from(spec.sync_rule_id))
            })
            .collect();
        for spec in unnamed {
            let client = Arc::clone(&net.client);
            let rule_id = spec.sync_rule_id;
            let read = net.rt().spawn(async move { name_of(&client, spec).await });
            let task = cx.spawn(async move |this, cx| {
                let answer = read.await;
                this.update(cx, |devices, cx| {
                    let Some(open) = devices.opened(id) else {
                        return;
                    };
                    match answer {
                        Ok(Ok(Some(name))) => {
                            open.names.insert(rule_id.into(), name);
                            cx.notify();
                        }
                        // It has none, and is not asked for again.
                        Ok(Ok(None)) => {}
                        // It is, with the device.
                        _ => drop(open.naming.remove(&Id::from(rule_id))),
                    }
                })
                .ok();
            });
            if let Some(open) = self.opened(id) {
                open.naming.insert(rule_id.into(), task);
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

/// A change of a device's settings that changes nothing yet.
fn changes(device_id: Id) -> SetDeviceParams {
    SetDeviceParams {
        command_id: device_id.into(),
        device_id: device_id.into(),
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

/// One page returned by a paged device RPC, with an optional device revision
/// that must remain stable across multi-page reads.
struct Page<R> {
    total: u64,
    revision: Option<u64>,
    rows: Vec<R>,
}

impl<R> Page<R> {
    fn new(total: u64, revision: Option<u64>, rows: Vec<R>) -> Self {
        Self {
            total,
            revision,
            rows,
        }
    }
}

/// Builds a `devices.actions` parameter set from UI filter/scope state.
fn action_params(
    device_id: Id,
    whose: Whose,
    shown: Shown,
    exclude_done: bool,
    group_by: DeviceGroupBy,
) -> SyncActionsParams {
    let (plan_revision, run_id) = match whose {
        Whose::Plan(revision) => (Some(revision), None),
        Whose::Run(run) => (None, Some(run)),
    };
    let (kind, state) = match shown {
        Shown::All => (None, None),
        Shown::Kind(kind) => (Some(kind), None),
        Shown::State(state) => (None, Some(state)),
    };
    SyncActionsParams {
        device_id: device_id.into(),
        plan_revision,
        sync_run_id: run_id.map(Into::into),
        kind,
        state,
        exclude_done,
        sync_rule_id: None,
        group_by: Some(group_by),
        parent_key: None,
        offset: 0,
        limit: 0,
    }
}

/// Fetches pages of rows from offset 0 until `want` or `total` is reached,
/// returning `Ok(None)` when a revisioned list moves between calls.
async fn fetch_pages<R, Fut>(
    want: u64,
    mut page: impl FnMut(u64, u64) -> Fut,
) -> Result<Option<Page<R>>, Error>
where
    Fut: Future<Output = Result<Page<R>, Error>>,
{
    let mut rows = Vec::new();
    let mut pinned: Option<u64> = None;
    loop {
        let offset = rows.len() as u64;
        let next = page(offset, (want - offset).min(MOST)).await?;
        if let Some(revision) = next.revision {
            if pinned.is_some_and(|first| first != revision) {
                return Ok(None);
            }
            pinned = Some(revision);
        }
        let empty = next.rows.is_empty();
        rows.extend(next.rows);
        if empty || rows.len() as u64 >= want.min(next.total) {
            return Ok(Some(Page {
                total: next.total,
                revision: pinned,
                rows,
            }));
        }
    }
}

/// Fetches a grouped list's top-level pages and the tracks of each open group.
async fn fetch_grouped<R, T, M, Fut>(
    meta: M,
    want: u64,
    expanded: Vec<String>,
    mut page: impl FnMut(Option<String>, u64, u64) -> Fut,
    track: fn(R) -> Option<T>,
) -> Result<Option<GroupData<R, T, M>>, Error>
where
    Fut: Future<Output = Result<Page<R>, Error>>,
{
    let Some(top) = fetch_pages(want, |offset, limit| page(None, offset, limit)).await? else {
        return Ok(None);
    };
    let mut groups = BTreeMap::new();
    for group in expanded {
        let next = page(Some(group.clone()), 0, MOST).await?;
        if let Some(revision) = next.revision
            && top.revision.is_some_and(|first| first != revision)
        {
            return Ok(None);
        }
        groups.insert(
            group,
            Group {
                rows: next.rows.into_iter().filter_map(track).collect(),
                total: next.total,
            },
        );
    }
    Ok(Some(GroupData {
        meta,
        total: top.total,
        rows: top.rows,
        groups,
    }))
}

/// How many actions the last run left failed or in doubt, where it did not
/// do everything. One counted before is not counted again.
async fn left_by(client: &Client, detail: &DeviceDetail, before: Option<Left>) -> Option<Left> {
    let run = detail
        .run
        .as_ref()
        .filter(|run| run.state == SyncRunState::Ended)?;
    if matches!(
        run.outcome,
        None | Some(DeviceOutcome::Complete | DeviceOutcome::NotStarted)
    ) {
        return None;
    }
    let before = before.filter(|before| before.run == run.sync_run_id.into());
    if before.is_some_and(|before| before.counted) {
        return before;
    }
    let count = async |state| {
        let params = SyncActionsParams {
            limit: 1,
            ..action_params(
                detail.device.device_id.into(),
                Whose::Run(run.sync_run_id.into()),
                Shown::State(state),
                false,
                DeviceGroupBy::Track,
            )
        };
        match client.call::<DevicesActions>(&params).await {
            Ok(page) => Some(page.total),
            // Its rows are gone: there is nothing to look through.
            Err(error) if code(&error) == Some(ErrorCode::NotFound) => Some(0),
            Err(_) => None,
        }
    };
    let failed = count(SyncActionState::Failed).await;
    let in_doubt = count(SyncActionState::InDoubt).await;
    Some(Left {
        run: run.sync_run_id.into(),
        failed: failed.unwrap_or_else(|| before.map_or(0, |before| before.failed)),
        in_doubt: in_doubt.unwrap_or_else(|| before.map_or(0, |before| before.in_doubt)),
        counted: failed.is_some() && in_doubt.is_some(),
    })
}

/// Whether a rule is of things named one by one.
fn names_things(spec: &SyncRuleSpec) -> bool {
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
async fn name_of(client: &Client, spec: SyncRuleSpec) -> Result<Option<String>, Error> {
    let artist = spec.query.filter.as_ref().is_some_and(|filter| {
        matches!(
            filter.predicate,
            Predicate::ByArtist { .. } | Predicate::WithArtist { .. } | Predicate::Artists { .. }
        )
    });
    let sort = spec
        .query
        .sort
        .and_then(|s| s.into_iter().next())
        .map(|s| s.key);
    let params = ListParams {
        text: spec.query.text,
        filter: spec.query.filter,
        sort,
        limit: Some(1),
        ..ListParams::default()
    };
    let pick = |c: Option<ritornel_contract::Credit>, t| if artist { c.map(|c| c.text) } else { t };
    Ok(match spec.list {
        ListKind::Albums => client
            .call::<AlbumsList>(&params)
            .await?
            .items
            .pop()
            .and_then(|t| pick(t.artist_credit, t.title)),
        ListKind::Tracks => client
            .call::<TracksList>(&params)
            .await?
            .items
            .pop()
            .and_then(|s| pick(s.artist_credit, s.title)),
        ListKind::Artists => client
            .call::<ArtistsList>(&params)
            .await?
            .items
            .pop()
            .and_then(|r| r.name),
        // A list of a kind this app does not know names nothing it can show.
        ListKind::Unrecognized(_) => None,
    })
}

fn code(error: &Error) -> Option<ErrorCode> {
    match error {
        Error::Call(rpc) => Some(rpc.known_kind()),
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
