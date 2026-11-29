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
use std::sync::Arc;
use std::time::Duration;

use gpui::{Context, Entity, Subscription, Task};
use ritornel_client::{Client, Error, idempotency_key};
use ritornel_contract::methods::{
    DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget, DevicesFormats, DevicesGet,
    DevicesList, DevicesPlays, DevicesResolve, DevicesSet, DevicesSync, DevicesUnmanaged,
    JobsCancel, ListClose, ListOpen, Method,
};
use ritornel_contract::{
    AddSyncFolderParams, ErrorCode, Event, Id, JobCancelParams, ListOpenParams, NoParams,
    Predicate, ResolveSyncDeviceParams, Row, SetSyncDeviceParams, SyncDevice, SyncDeviceActionKind,
    SyncDeviceActionState, SyncDeviceActionsParams, SyncDeviceActivity, SyncDeviceAttentionLevel,
    SyncDeviceBasis, SyncDeviceChange, SyncDeviceChoice, SyncDeviceCommandParams, SyncDeviceDetail,
    SyncDeviceFormatOffer, SyncDeviceGroupBy, SyncDeviceKind, SyncDeviceOutcome,
    SyncDevicePageParams, SyncDeviceParams, SyncDevicePlay, SyncDevicePurpose,
    SyncDeviceResolution, SyncDeviceRow, SyncDeviceRun, SyncDeviceRunState, SyncDeviceSettings,
    SyncDeviceSetup, SyncDeviceSource, SyncDeviceSourceSpec, SyncDeviceStepName,
    SyncDeviceStepState, SyncDeviceSyncParams, SyncDeviceTrackRow, SyncDeviceUnmanagedFile,
    SyncDeviceWhenFull, SyncDevicesEvent, Topic, ViewParams, Window as ListRows,
};

use super::words;
use crate::link::{Link, LinkEvent};
use crate::net::Net;
use crate::notices::Notices;
use crate::problem::Problem;
use crate::theme::Status;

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

/// The views of a device's page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    Sync,
    Music,
    Plays,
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
#[derive(Debug, Clone, Default)]
pub(crate) struct Group {
    pub(crate) rows: Vec<SyncDeviceTrackRow>,
    pub(crate) total: u64,
}

/// The actions listed, as last read.
#[derive(Debug, Clone)]
pub(crate) struct Rows {
    pub(crate) whose: Whose,
    pub(crate) total: u64,
    pub(crate) rows: Vec<SyncDeviceRow>,
    pub(crate) groups: BTreeMap<String, Group>,
}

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
}

/// The device chosen.
pub(crate) struct Open {
    pub(crate) id: Id,
    pub(crate) detail: Option<SyncDeviceDetail>,
    pub(crate) problem: Option<Problem>,
    reading: Reading,
    /// The view chosen, or the one a device opens on.
    view: Option<View>,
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
    pub(crate) skip_retags: bool,
    /// Whether the plan changed under the person as they acted on it.
    pub(crate) plan_changed: bool,
    pub(crate) plays: Pages<SyncDevicePlay>,
    /// The files on it that are not Ritornel's, once they are looked at.
    pub(crate) unmanaged: Option<Pages<SyncDeviceUnmanagedFile>>,
    pub(crate) formats_reading: bool,
    sets: Sets,
    /// What the one thing each source names is called.
    pub(crate) names: HashMap<Id, String>,
    naming: BTreeSet<Id>,
    /// What is read meanwhile: names and formats.
    asides: Vec<Task<()>>,
}

/// Changes to a device's settings: sent one at a time in order, and shown
/// as made until what the server then has is read.
#[derive(Default)]
struct Sets {
    queue: VecDeque<SetSyncDeviceParams>,
    sending: bool,
    settings: Option<SyncDeviceSettings>,
    sources: Option<Vec<SyncDeviceSourceSpec>>,
}

impl Sets {
    fn settled(&self) -> bool {
        !self.sending && self.queue.is_empty()
    }
}

impl Open {
    fn new(id: Id) -> Self {
        Self {
            id,
            detail: None,
            problem: None,
            reading: Reading::default(),
            view: None,
            shown: Shown::All,
            group_by: SyncDeviceGroupBy::Album,
            rows: None,
            rows_problem: None,
            rows_reading: Reading::default(),
            want: PAGE,
            expanded: BTreeSet::new(),
            gone: None,
            left: None,
            skip_retags: false,
            plan_changed: false,
            plays: Pages::default(),
            unmanaged: None,
            formats_reading: false,
            sets: Sets::default(),
            names: HashMap::new(),
            naming: BTreeSet::new(),
            asides: Vec::new(),
        }
    }

    /// The view shown: the one chosen, or Music for a device that is not set
    /// up and Sync for one that is. A folder has no plays.
    pub(crate) fn view(&self) -> View {
        let plays = self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.capabilities.plays);
        match self.view {
            Some(View::Plays) if !plays => View::Sync,
            Some(view) => view,
            None if self
                .detail
                .as_ref()
                .is_some_and(|detail| detail.device.setup == SyncDeviceSetup::New) =>
            {
                View::Music
            }
            None => View::Sync,
        }
    }

    /// The settings as they are shown: with what was just changed.
    pub(crate) fn settings(&self) -> Option<&SyncDeviceSettings> {
        self.sets
            .settings
            .as_ref()
            .or(self.detail.as_ref().map(|detail| &detail.settings))
    }

    /// The sources as they are shown, with what each comes to where that is
    /// known.
    pub(crate) fn sources(&self) -> Vec<(SyncDeviceSourceSpec, Option<&SyncDeviceSource>)> {
        let Some(detail) = &self.detail else {
            return Vec::new();
        };
        let Some(specs) = &self.sets.sources else {
            return detail
                .sources
                .iter()
                .map(|source| (source.spec.clone(), Some(source)))
                .collect();
        };
        // What a source came to is not what it comes to once it is changed.
        specs
            .iter()
            .map(|spec| {
                let read = detail.sources.iter().find(|source| source.spec == *spec);
                (spec.clone(), read)
            })
            .collect()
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

    /// Whose actions are to be listed.
    fn whose(&self) -> Option<Whose> {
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

/// What the page's main button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Primary {
    /// Set up and sync, or set up again.
    SetUp,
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
            Primary::Sync => "Sync",
            Primary::Stop => "Stop",
            Primary::Use => "Stop ignoring",
        }
    }

    /// The button of a device being asked to do `doing`. A sync is only
    /// asked for on a plan made from the device as it is now, while nothing
    /// else is done with it.
    pub(crate) fn of(detail: &SyncDeviceDetail, doing: Option<Doing>) -> Self {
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
        let does = if words::needs_adopting(detail) {
            Primary::SetUp
        } else {
            Primary::Sync
        };
        Self {
            does,
            enabled: doing.is_none() && may_sync(detail) && !asks_about_cut(detail),
            busy: doing == Some(Doing::Starting),
        }
    }
}

/// Whether a sync of the plan shown may be asked for.
pub(crate) fn may_sync(detail: &SyncDeviceDetail) -> bool {
    detail.device.connection.attached
        && detail.device.connection.problem.is_none()
        && detail.device.activity == SyncDeviceActivity::Idle
        && detail
            .plan
            .as_ref()
            .is_some_and(|plan| plan.basis == SyncDeviceBasis::Live)
}

/// Whether what is wanted does not fit, and the person is asked before only
/// what fits is synced.
pub(crate) fn asks_about_cut(detail: &SyncDeviceDetail) -> bool {
    detail.settings.when_full == SyncDeviceWhenFull::Ask
        && detail.plan.as_ref().is_some_and(|plan| !plan.fits)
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

pub(crate) struct Devices {
    link: Entity<Link>,
    notices: Entity<Notices>,
    net: Option<Arc<Net>>,
    pub(crate) list: Option<Vec<SyncDevice>>,
    pub(crate) list_problem: Option<Problem>,
    list_reading: Reading,
    pub(crate) open: Option<Open>,
    /// Whether the page is on screen: behind another, or closed, it reads
    /// nothing but the list.
    watched: bool,
    /// Whether the chosen device changed while it was not.
    missed: bool,
    doing: HashMap<Id, Doing>,
    /// Whether a folder is being added.
    pub(crate) adding: bool,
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
            list_problem: None,
            list_reading: Reading::default(),
            open: None,
            watched: false,
            missed: false,
            doing: HashMap::new(),
            adding: false,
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
        self.net.as_ref().is_none_or(|net| net.devices)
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
        !self.doing.is_empty()
            || self.adding
            || reading(&self.list_reading)
            || self.open.as_ref().is_some_and(|open| {
                reading(&open.reading)
                    || reading(&open.rows_reading)
                    || reading(&open.plays.reading)
                    || open
                        .unmanaged
                        .as_ref()
                        .is_some_and(|pages| reading(&pages.reading))
                    || open.formats_reading
                    || open.sets.sending
            })
    }

    /// What is being asked of the device chosen.
    pub(crate) fn doing(&self) -> Option<Doing> {
        self.doing.get(&self.open.as_ref()?.id).copied()
    }

    fn connected(&mut self, net: Arc<Net>, cx: &mut Context<Self>) {
        let devices = net.devices;
        self.net = Some(net);
        self.doing.clear();
        self.adding = false;
        // Nothing read through the last session is taken now.
        self.list_reading = Reading::default();
        if let Some(open) = &mut self.open {
            open.reading = Reading::default();
            open.rows_reading = Reading::default();
            open.plays.reading = Reading::default();
            if let Some(unmanaged) = &mut open.unmanaged {
                unmanaged.reading = Reading::default();
            }
            open.sets = Sets::default();
            open.asides.clear();
            open.naming.clear();
            open.formats_reading = false;
            open.gone = None;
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
        if began || back {
            self.read_all(cx);
        }
        cx.notify();
    }

    /// Something of a device changed.
    fn heard(&mut self, event: &SyncDevicesEvent, cx: &mut Context<Self>) {
        self.read_list(cx);
        let watched = self.watched;
        let Some(open) = self.open.as_mut().filter(|open| open.id == event.device_id) else {
            return;
        };
        // A run is sent whole, so its progress needs no read.
        if let (Some(run), Some(detail)) = (&event.run, &mut open.detail) {
            detail.run = Some(run.clone());
            cx.notify();
        }
        if !watched {
            self.missed = true;
            return;
        }
        let changed = |what| event.changed.contains(&what);
        let (actions, plays, plan) = (
            changed(SyncDeviceChange::Actions),
            changed(SyncDeviceChange::Plays),
            changed(SyncDeviceChange::Plan),
        );
        if actions {
            // A run's own rows change in place. A plan's are read with the
            // device, which says which plan it is.
            if matches!(open.whose(), Some(Whose::Run(_))) {
                self.read_rows(cx);
            }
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
        self.read_detail(cx);
    }

    fn read_all(&mut self, cx: &mut Context<Self>) {
        self.read_list(cx);
        self.read_open(cx);
    }

    /// Everything shown of the device chosen, read again.
    fn read_open(&mut self, cx: &mut Context<Self>) {
        self.missed = false;
        self.read_detail(cx);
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
        if began {
            let unread = self.open.as_ref().is_some_and(|open| open.detail.is_none());
            if self.missed || unread {
                self.read_open(cx);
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
    fn listed(&mut self, list: Vec<SyncDevice>, cx: &mut Context<Self>) {
        self.list_problem = None;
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
        let settled = open.sets.settled();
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
        settled: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(listed) = self
            .list
            .iter_mut()
            .flatten()
            .find(|device| device.device_id == id)
        {
            *listed = detail.device.clone();
        }
        let Some(open) = self.opened(id) else {
            return;
        };
        if settled && open.sets.settled() {
            open.sets.settings = None;
            open.sets.sources = None;
        }
        open.problem = None;
        open.left = left;
        let revision = detail.plan.as_ref().map(|plan| plan.plan_revision);
        if open.gone.is_some() && open.gone != revision {
            open.gone = None;
        }
        // What failed is looked through for as long as there is any.
        if let Shown::State(state) = open.shown {
            let count = left.map_or(0, |left| match state {
                SyncDeviceActionState::InDoubt => left.in_doubt,
                _ => left.failed,
            });
            if count == 0 {
                open.shown = Shown::All;
                open.rows = None;
                open.expanded.clear();
                open.want = PAGE;
            }
        }
        open.detail = Some(detail);
        let whose = open.whose();
        let stale = match &open.rows {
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
    }

    pub(crate) fn show(&mut self, view: View, cx: &mut Context<Self>) {
        let Some(open) = &mut self.open else {
            return;
        };
        open.view = Some(view);
        if view == View::Plays && open.plays.read.is_none() {
            self.read_plays(cx);
        }
        cx.notify();
    }

    // ------------------------------------------------------------ actions

    /// Lists only some actions.
    pub(crate) fn filter(&mut self, shown: Shown, cx: &mut Context<Self>) {
        self.relist(cx, |open| {
            open.view = Some(View::Sync);
            open.shown = shown;
        });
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
            open.skip_retags = !open.skip_retags;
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

    // --------------------------------------------------- plays, unmanaged

    fn read_plays_if_seen(&mut self, cx: &mut Context<Self>) {
        if self
            .open
            .as_ref()
            .is_some_and(|open| open.plays.read.is_some() || open.view() == View::Plays)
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

    /// Shows the files that are not Ritornel's, or puts them away.
    pub(crate) fn review(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &mut self.open else {
            return;
        };
        if open.unmanaged.take().is_none() {
            open.unmanaged = Some(Pages::default());
            self.read_unmanaged(cx);
        }
        cx.notify();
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
            this.update(cx, |devices, cx| {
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
                if list.reading.ends() {
                    again(devices, cx);
                }
                cx.notify();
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
            .spawn(async move { client.call::<M>(&params).await });
        cx.spawn(async move |this, cx| {
            let answer = sent.await;
            this.update(cx, |devices, cx| {
                // A call that was dropped with its session says nothing.
                if let Ok(answer) = answer {
                    done(devices, answer, cx);
                }
                cx.notify();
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
        let text = words::refusal(error);
        self.notices
            .update(cx, |notices, cx| notices.say_status(Status::Fail, text, cx));
    }

    /// Does what the main button says.
    pub(crate) fn press(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.open.as_ref().and_then(|open| open.detail.as_ref()) else {
            return;
        };
        let button = MainButton::of(detail, self.doing());
        if !button.enabled {
            return;
        }
        match button.does {
            Primary::SetUp | Primary::Sync => self.sync(false, cx),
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
        let (adopt, skip_retags) = (words::needs_adopting(detail), open.skip_retags);
        open.plan_changed = false;
        self.doing.insert(id, Doing::Starting);
        self.send::<DevicesSync>(
            cx,
            |idempotency_key| SyncDeviceSyncParams {
                idempotency_key,
                device_id: id,
                plan_revision: revision,
                adopt,
                accept_cut,
                skip_retags,
            },
            move |devices, answer, cx| {
                devices.doing.remove(&id);
                match answer {
                    Ok(_) => {
                        // What goes on is on the Sync view.
                        if let Some(open) = devices.opened(id) {
                            open.view = Some(View::Sync);
                            open.shown = Shown::All;
                        }
                    }
                    // What was shown is no longer the plan. The new one is
                    // read, and is the person's to look over.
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

    /// Reads a device again after something was asked of it.
    fn read_after(&mut self, id: Id, cx: &mut Context<Self>) {
        self.read_list(cx);
        if self.opened(id).is_some() {
            self.read_detail(cx);
        }
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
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

    pub(crate) fn eject(&mut self, cx: &mut Context<Self>) {
        let doing = self.doing();
        let Some((id, name)) = self.open.as_ref().and_then(|open| {
            let detail = open.detail.as_ref()?;
            (may_eject(detail, doing) == Some(true)).then(|| (open.id, detail.device.name.clone()))
        }) else {
            return;
        };
        self.doing.insert(id, Doing::Ejecting);
        self.send::<DevicesEject>(
            cx,
            |idempotency_key| SyncDeviceCommandParams {
                idempotency_key,
                device_id: id,
            },
            move |devices, answer, cx| {
                devices.doing.remove(&id);
                match answer {
                    Ok(_) => devices.say(format!("{name} is safe to unplug"), cx),
                    Err(error) => devices.say_failed(&error, cx),
                }
                devices.read_after(id, cx);
            },
        );
    }

    pub(crate) fn forget(&mut self, cx: &mut Context<Self>) {
        if self.doing().is_some() {
            return;
        }
        let Some((id, name)) = self
            .open
            .as_ref()
            .and_then(|open| Some((open.id, open.detail.as_ref()?.device.name.clone())))
        else {
            return;
        };
        self.doing.insert(id, Doing::Forgetting);
        self.send::<DevicesForget>(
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
                    Ok(_) => {}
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

    /// Changes settings of the device chosen, shown as changed at once.
    pub(crate) fn set(
        &mut self,
        cx: &mut Context<Self>,
        shown: impl FnOnce(&mut SyncDeviceSettings),
        change: impl FnOnce(&mut SetSyncDeviceParams),
    ) {
        if !self.may_change() {
            return;
        }
        let Some(open) = &mut self.open else {
            return;
        };
        let Some(mut settings) = open.settings().cloned() else {
            return;
        };
        shown(&mut settings);
        open.sets.settings = Some(settings);
        self.queue(change, cx);
    }

    /// Changes what goes on the device chosen.
    pub(crate) fn set_sources(
        &mut self,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Vec<SyncDeviceSourceSpec>),
    ) {
        if !self.may_change() {
            return;
        }
        let Some(open) = &mut self.open else {
            return;
        };
        if open.detail.is_none() {
            return;
        }
        let before: Vec<SyncDeviceSourceSpec> =
            open.sources().into_iter().map(|(spec, _)| spec).collect();
        let mut sources = before.clone();
        change(&mut sources);
        if sources == before {
            return;
        }
        open.sets.sources = Some(sources.clone());
        self.queue(|params| params.sources = Some(sources), cx);
        self.read_names(cx);
    }

    pub(crate) fn rename(&mut self, name: &str, cx: &mut Context<Self>) {
        let name = name.trim().to_owned();
        let same = self
            .open
            .as_ref()
            .and_then(|open| open.detail.as_ref())
            .is_none_or(|detail| detail.device.name == name);
        if name.is_empty() || same {
            return;
        }
        if let Some(detail) = self.open.as_mut().and_then(|open| open.detail.as_mut()) {
            detail.device.name.clone_from(&name);
        }
        self.queue(|params| params.name = Some(name), cx);
    }

    pub(crate) fn set_icon(&mut self, key: Option<&'static str>, cx: &mut Context<Self>) {
        let key = key.map(str::to_owned);
        if let Some(detail) = self.open.as_mut().and_then(|open| open.detail.as_mut()) {
            detail.device.icon.key.clone_from(&key);
        }
        self.queue(|params| params.icon_key = Some(key), cx);
    }

    pub(crate) fn ignore(&mut self, ignored: bool, cx: &mut Context<Self>) {
        self.queue(|params| params.ignored = Some(ignored), cx);
    }

    fn queue(&mut self, change: impl FnOnce(&mut SetSyncDeviceParams), cx: &mut Context<Self>) {
        if !self.may_change() {
            return;
        }
        let Some(open) = &mut self.open else {
            return;
        };
        let mut params = changes(open.id);
        change(&mut params);
        open.sets.queue.push_back(params);
        self.send_next(cx);
        cx.notify();
    }

    /// Sends the next change, if none is on its way.
    fn send_next(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &mut self.open else {
            return;
        };
        if open.sets.sending {
            return;
        }
        let Some(mut params) = open.sets.queue.pop_front() else {
            return;
        };
        open.sets.sending = true;
        let id = open.id;
        self.send::<DevicesSet>(
            cx,
            |key| {
                params.idempotency_key = key;
                params
            },
            move |devices, answer, cx| {
                if let Some(open) = devices.opened(id) {
                    open.sets.sending = false;
                    if answer.is_err() {
                        // What was made after it stood on it.
                        open.sets = Sets::default();
                    }
                }
                if let Err(error) = &answer {
                    devices.say_failed(error, cx);
                }
                if devices.opened(id).is_some() {
                    devices.send_next(cx);
                }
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

    /// Reads what the device's sources come to in each format, and hands
    /// them to `then`. The server makes a plan for each, so they are read
    /// only as their menu opens.
    pub(crate) fn read_formats(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(Vec<SyncDeviceFormatOffer>, &mut gpui::AsyncApp) + 'static,
    ) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        let Some(open) = self.open.as_mut().filter(|open| !open.formats_reading) else {
            return;
        };
        open.formats_reading = true;
        let id = open.id;
        let client = Arc::clone(&net.client);
        let read = net.rt().spawn(async move {
            client
                .call::<DevicesFormats>(&SyncDeviceParams { device_id: id })
                .await
        });
        let task = cx.spawn(async move |this, cx| {
            let answer = read.await;
            let offers = this
                .update(cx, |devices, cx| {
                    let open = devices.opened(id)?;
                    open.formats_reading = false;
                    cx.notify();
                    match answer {
                        Ok(Ok(formats)) => Some(formats.formats),
                        Ok(Err(error)) => {
                            devices.say_failed(&error, cx);
                            None
                        }
                        Err(_) => None,
                    }
                })
                .ok()
                .flatten();
            if let Some(offers) = offers {
                then(offers, cx);
            }
        });
        open.asides.push(task);
        cx.notify();
    }

    // ---------------------------------------------------------------- names

    /// Reads what the things sources name are called: a query holds only
    /// their IDs.
    fn read_names(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|net| net.devices) else {
            return;
        };
        let Some(open) = &mut self.open else {
            return;
        };
        let id = open.id;
        let unnamed: Vec<SyncDeviceSourceSpec> = open
            .sources()
            .into_iter()
            .map(|(spec, _)| spec)
            .filter(|spec| {
                names_things(spec)
                    && !open.names.contains_key(&spec.source_id)
                    && !open.naming.contains(&spec.source_id)
            })
            .collect();
        for spec in unnamed {
            open.naming.insert(spec.source_id);
            let client = Arc::clone(&net.client);
            let source = spec.source_id;
            let read = net.rt().spawn(async move { name_of(&client, spec).await });
            let task = cx.spawn(async move |this, cx| {
                let Ok(Some(name)) = read.await else {
                    return;
                };
                this.update(cx, |devices, cx| {
                    if let Some(open) = devices.opened(id) {
                        open.names.insert(source, name);
                        cx.notify();
                    }
                })
                .ok();
            });
            open.asides.push(task);
        }
    }

    /// What a source just made names, which was chosen by its name.
    pub(crate) fn named(&mut self, source: Id, name: String) {
        if let Some(open) = &mut self.open {
            open.names.insert(source, name);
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
        icon_key: None,
        ignored: None,
        sources: None,
        format: None,
        folder_purpose: None,
        cover_px: None,
        id3v1: None,
        reserve_bytes: None,
        limit_bytes: None,
        when_full: None,
        on_connect: None,
        on_library_change: None,
        read_plays: None,
        scrobble_plays: None,
        remind_after_days: None,
    }
}

/// What the actions listed are read by.
struct Ask {
    device: Id,
    whose: Whose,
    shown: Shown,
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
            source_id: None,
            group_by: Some(self.by),
            parent_id: parent_id.map(str::to_owned),
            offset,
            limit,
        }
    }

    async fn read(&self, client: &Client) -> Result<Rows, Error> {
        let mut rows = Vec::new();
        let total = loop {
            let offset = rows.len() as u64;
            let params = self.params(None, offset, (self.want - offset).min(MOST));
            let page = client.call::<DevicesActions>(&params).await?;
            let empty = page.rows.is_empty();
            rows.extend(page.rows);
            if empty || rows.len() as u64 >= self.want.min(page.total) {
                break page.total;
            }
        };
        let mut groups = BTreeMap::new();
        for group in &self.expanded {
            let params = self.params(Some(group), 0, MOST);
            let page = client.call::<DevicesActions>(&params).await?;
            let tracks = page
                .rows
                .into_iter()
                .filter_map(|row| match row {
                    SyncDeviceRow::Track(track) => Some(*track),
                    SyncDeviceRow::Group(_) => None,
                })
                .collect();
            groups.insert(
                group.clone(),
                Group {
                    rows: tracks,
                    total: page.total,
                },
            );
        }
        Ok(Rows {
            whose: self.whose,
            total,
            rows,
            groups,
        })
    }
}

/// How many actions the last run left failed or in doubt, where it did not
/// do everything. One counted before is not counted again.
async fn left_by(client: &Client, detail: &SyncDeviceDetail, before: Option<Left>) -> Option<Left> {
    let run = detail
        .run
        .as_ref()
        .filter(|run| run.state == SyncDeviceRunState::Ended)?;
    if matches!(run.outcome, None | Some(SyncDeviceOutcome::Complete)) {
        return None;
    }
    if before.is_some_and(|before| before.run == run.run_id) {
        return before;
    }
    let count = async |state| {
        let ask = Ask {
            device: detail.device.device_id,
            whose: Whose::Run(run.run_id),
            shown: Shown::State(state),
            by: SyncDeviceGroupBy::Track,
            want: 1,
            expanded: Vec::new(),
        };
        let page = client.call::<DevicesActions>(&ask.params(None, 0, 1)).await;
        page.map(|page| page.total).ok()
    };
    Some(Left {
        run: run.run_id,
        failed: count(SyncDeviceActionState::Failed).await?,
        in_doubt: count(SyncDeviceActionState::InDoubt).await?,
    })
}

/// Whether a source is of things named one by one.
fn names_things(spec: &SyncDeviceSourceSpec) -> bool {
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

/// What the first thing a source names is called.
async fn name_of(client: &Client, spec: SyncDeviceSourceSpec) -> Option<String> {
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
        .await
        .ok()?;
    let _ = client
        .call::<ListClose>(&ViewParams { view: opened.view })
        .await;
    match opened.rows.into_iter().next()? {
        Row::Album(tile) if artist => tile.artist_credit.map(|credit| credit.text),
        Row::Album(tile) => tile.title,
        Row::Song(song) if artist => song.artist_credit.map(|credit| credit.text),
        Row::Song(song) => song.title,
        Row::Artist(row) => row.name,
        Row::Gone(_) => None,
    }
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
