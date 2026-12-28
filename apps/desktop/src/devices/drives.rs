//! CD drives and saved rips belong to the session. Only physical discovery
//! needs a timer, and only while the Devices page is visible.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, Context, Div, Entity, EventEmitter, FontWeight, Image, ImageFormat,
    InteractiveElement, IntoElement, KeyDownEvent, ObjectFit, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledImage as _, Subscription, Task, div, img, px,
};
use ritornel_client::{Client, Error, idempotency_key};
use ritornel_contract::methods::{
    DiscsCover, DiscsDiscard, DiscsEject, DiscsGet, DiscsKeep, DiscsList, DiscsLookup, DiscsRip,
    JobsCancel, Method, ServerSettingsCall,
};
use ritornel_contract::{
    BootId, CommandId, Credit, DiscCoverParams, DiscDetail, DiscDiscardParams, DiscDriveDetail,
    DiscDriveState as State, DiscDriveSummary, DiscDrives, DiscEdition, DiscEjectParams,
    DiscGetParams, DiscKeepExpectedState as Expected, DiscKeepParams, DiscListParams,
    DiscLookupAction as Lookup, DiscLookupParams, DiscLookupSource, DiscManualMetadata,
    DiscRipParams, DiscTrackState, Event, JobCancelParams, NoParams, RecoverableRipSummary,
    RippingSettings, Topic, hex,
};

use super::{DevicesPage, chrome, drawings};
use crate::button::{Button, Role};
use crate::controls::notice_with;
use crate::link::{Link, LinkEvent};
use crate::marks::{Mark, SAID, said};
use crate::net::Net;
use crate::notices::Notices;
use crate::theme::{self, Status};
use crate::wall::TileRow;
use crate::words::{clock, plural};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum View {
    #[default]
    Tracks,
    Edition,
    Verified,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Key {
    Drive(String, u64),
    Rip(String),
}

impl Key {
    fn get(&self) -> DiscGetParams {
        let mut params = DiscGetParams::default();
        match self {
            Self::Drive(id, _) => params.drive = Some(id.clone()),
            Self::Rip(id) => params.rip_id = Some(id.clone()),
        }
        params
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Item {
    Drive(DiscDriveSummary),
    Rip(RecoverableRipSummary),
}

impl Item {
    pub(super) fn key(&self) -> Key {
        match self {
            Self::Drive(d) => Key::Drive(d.drive.clone(), d.media_rev),
            Self::Rip(r) => Key::Rip(r.rip_id.clone()),
        }
    }

    pub(super) fn drive(&self) -> Option<&DiscDriveSummary> {
        match self {
            Self::Drive(d) => Some(d),
            Self::Rip(_) => None,
        }
    }

    pub(super) fn state(&self) -> &State {
        match self {
            Self::Drive(d) => &d.state,
            Self::Rip(r) => &r.state,
        }
    }

    pub(super) fn rip_id(&self) -> Option<&str> {
        match self {
            Self::Drive(d) => d.rip_id.as_deref(),
            Self::Rip(r) => Some(&r.rip_id),
        }
    }

    pub(super) fn loaded(&self) -> bool {
        self.drive().is_some_and(|d| d.loaded && !d.away)
    }

    pub(super) fn busy(&self) -> bool {
        self.drive().is_some_and(|d| d.active_job_id.is_some())
            || matches!(
                self.state(),
                State::Ripping | State::Adding | State::Calibrating
            )
    }

    pub(super) fn editable(&self) -> bool {
        self.loaded() && !self.busy() && matches!(self.state(), State::Ready | State::Failed)
    }

    pub(super) fn edit_key(&self) -> Key {
        if self.state() == &State::Held
            && let Some(id) = self.rip_id()
        {
            return Key::Rip(id.to_owned());
        }
        self.key()
    }

    fn problem(&self) -> Option<&str> {
        match self {
            Self::Drive(d) => d.problem.as_deref(),
            Self::Rip(r) => r.problem.as_deref(),
        }
    }

    fn uncertain(&self) -> u32 {
        match self {
            Self::Drive(d) => d.uncertain_tracks,
            Self::Rip(r) => r.uncertain_tracks,
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Drive(d) => d.name.clone(),
            Self::Rip(r) => r.title.clone().unwrap_or_else(|| "Unknown album".into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Cover(Key, Option<String>);

impl Cover {
    fn params(&self) -> DiscCoverParams {
        let target = self.0.get();
        DiscCoverParams {
            drive: target.drive,
            media_rev: match self.0 {
                Key::Drive(_, rev) => Some(rev),
                Key::Rip(_) => None,
            },
            rip_id: target.rip_id,
            edition: self.1.clone(),
        }
    }
}

enum CoverState {
    Loading,
    Missing,
    Loaded(Arc<Image>),
}

#[derive(Default)]
struct Snapshot {
    revision: Option<(BootId, u64)>,
    list: Vec<Item>,
    detail: Option<(Key, DiscDriveDetail)>,
    chosen: HashMap<Key, String>,
    manual: HashMap<Key, DiscManualMetadata>,
    covers: HashMap<Cover, CoverState>,
    open: Option<Key>,
    view: View,
}

impl Snapshot {
    fn accept(&mut self, read: DiscDrives) {
        if self.revision.is_some_and(|(boot, _)| boot != read.boot_id) {
            *self = Self::default();
        }
        self.revision = Some((read.boot_id, read.revision));
        let mut list: Vec<_> = read.drives.into_iter().map(Item::Drive).collect();
        let attached: HashSet<_> = list.iter().filter_map(Item::rip_id).collect();
        let detached: Vec<_> = read
            .recoverable_rips
            .into_iter()
            .filter(|r| !attached.contains(r.rip_id.as_str()))
            .map(Item::Rip)
            .collect();
        list.extend(detached);
        if self.list == list {
            return;
        }
        let current = |key: &Key| list.iter().any(|one| one.key() == *key);
        if let Some(key) = &self.open
            && !current(key)
        {
            // Follow an ejected workspace, then the drive if only the medium changed.
            let rip = self
                .list
                .iter()
                .find(|one| one.key() == *key)
                .and_then(Item::rip_id);
            self.open = list
                .iter()
                .find(|one| rip.is_some() && one.rip_id() == rip)
                .or_else(|| {
                    let Key::Drive(id, _) = key else { return None };
                    list.iter()
                        .find(|one| one.drive().is_some_and(|d| d.drive == *id))
                })
                .map(Item::key);
            self.view = View::Tracks;
        }
        self.chosen.retain(|key, _| {
            list.iter()
                .any(|one| one.key() == *key && one.drive().is_some_and(|d| d.loaded))
        });
        self.manual.retain(|key, _| {
            list.iter().any(|one| {
                (one.key() == *key && one.drive().is_some_and(|d| d.loaded))
                    || matches!(key, Key::Rip(id) if one.rip_id() == Some(id))
            })
        });
        self.covers.retain(|key, _| current(&key.0));
        if self.detail.as_ref().is_some_and(|(key, _)| !current(key)) {
            self.detail = None;
        }
        self.list = list;
    }

    fn cover_done(&mut self, key: Cover, result: Result<Vec<u8>, Error>) {
        let Some(slot) = self.covers.get_mut(&key) else {
            return;
        };
        match result {
            Ok(bytes) if !bytes.is_empty() => {
                *slot = CoverState::Loaded(Arc::new(Image::from_bytes(ImageFormat::Jpeg, bytes)));
            }
            Err(Error::Transport(_) | Error::Timeout { .. }) => {
                self.covers.remove(&key);
            }
            Err(Error::Call(error)) if error.known_kind().retryable() => {
                self.covers.remove(&key);
            }
            _ => *slot = CoverState::Missing,
        }
    }

    fn edition<'a>(&self, item: &Item, disc: &'a DiscDetail) -> Option<&'a DiscEdition> {
        let find = |id: &String| disc.editions.iter().find(|one| one.edition_id == *id);
        if item.editable()
            && let Some(local) = self.chosen.get(&item.key()).and_then(find)
        {
            return Some(local);
        }
        disc.selected_edition.as_ref().and_then(find)
    }
}

pub(crate) struct Drives {
    pub(super) net: Option<Arc<Net>>,
    notices: Entity<Notices>,
    data: Snapshot,
    pub(super) asking: HashMap<Key, Act>,
    pub(super) problem: Option<String>,
    pub(super) ripping: Option<RippingSettings>,
    topic: Option<tokio::sync::watch::Sender<bool>>,
    watching: Option<Task<()>>,
    no_devices: bool,
    reading: Option<Task<()>>,
    again: bool,
    _link: Subscription,
}

impl EventEmitter<Arc<TileRow>> for Drives {}

// A missing result means the snapshot changed between calls. Start again at page one.
async fn list(client: &Client) -> Result<Option<DiscDrives>, String> {
    let mut params = DiscListParams::default();
    let mut all = client
        .call::<DiscsList>(&params)
        .await
        .map_err(|e| e.to_string())?;
    let mut seen = HashSet::new();
    while let Some(cursor) = all.next_cursor.take() {
        if !seen.insert(cursor.clone()) {
            return Err("Repeated rip list page.".into());
        }
        params.cursor = Some(cursor);
        let page = client
            .call::<DiscsList>(&params)
            .await
            .map_err(|e| e.to_string())?;
        if page.boot_id != all.boot_id {
            return Ok(None);
        }
        all.recoverable_rips.extend(page.recoverable_rips);
        all.next_cursor = page.next_cursor;
    }
    Ok(Some(all))
}

async fn detail(client: &Client, key: &Key) -> Result<Option<DiscDriveDetail>, String> {
    let mut params = key.get();
    let mut all = client
        .call::<DiscsGet>(&params)
        .await
        .map_err(|e| e.to_string())?;
    if let Key::Drive(_, rev) = key
        && (all.summary.as_ref().is_none_or(|d| d.media_rev != *rev)
            || all.disc.as_ref().is_some_and(|d| d.media_rev != Some(*rev)))
    {
        return Ok(None);
    }
    let mut seen = HashSet::new();
    if let Some(disc) = &mut all.disc {
        while let Some(cursor) = disc.next_editions_cursor.take() {
            if !seen.insert(cursor.clone()) {
                return Err("Repeated edition page.".into());
            }
            params.editions_cursor = Some(cursor);
            let page = client
                .call::<DiscsGet>(&params)
                .await
                .map_err(|e| e.to_string())?;
            let Some(next) = page
                .disc
                .filter(|d| d.media_rev == disc.media_rev && d.disc_id == disc.disc_id)
            else {
                return Ok(None);
            };
            disc.editions.extend(next.editions);
            disc.next_editions_cursor = next.next_editions_cursor;
        }
    }
    Ok(Some(all))
}

impl Drives {
    pub(crate) fn new(
        link: &Entity<Link>,
        notices: Entity<Notices>,
        cx: &mut Context<Self>,
    ) -> Self {
        let followed = cx.subscribe(
            link,
            |drives: &mut Self, _, event: &LinkEvent, cx| match event {
                LinkEvent::Connected(net) | LinkEvent::Restated(net) => {
                    drives.connect(Arc::clone(net), cx);
                }
                LinkEvent::Away => {
                    drives.net = None;
                    drives.reading = None;
                    drives.topic = None;
                    drives.asking.clear();
                    drives.ripping = None;
                    if drives.ready() {
                        drives.problem = Some("Server disconnected.".into());
                    }
                    cx.notify();
                }
                LinkEvent::Server(Event::Discs(hint)) => {
                    if let Some((boot, rev)) = drives.data.revision {
                        if boot != hint.boot_id {
                            // discs.get carries no boot ID. Drop the old boot's pending read.
                            drives.reading = None;
                        } else if rev >= hint.revision {
                            return;
                        }
                    }
                    drives.refresh(cx);
                }
                LinkEvent::Server(_) => {}
            },
        );
        let mut drives = Self {
            net: None,
            notices,
            data: Snapshot::default(),
            asking: HashMap::new(),
            problem: None,
            ripping: None,
            topic: None,
            watching: None,
            no_devices: false,
            reading: None,
            again: false,
            _link: followed,
        };
        if let Some(net) = link.read(cx).net() {
            drives.connect(net, cx);
        }
        drives
    }

    fn connect(&mut self, net: Arc<Net>, cx: &mut Context<Self>) {
        let before = self.net.replace(net.clone());
        let same = before.as_ref().is_some_and(|old| old.same_session(&net));
        if !same {
            self.topic = Some(net.follow(Topic::Discs, net.discs));
        } else if let Some(tx) = &self.topic {
            tx.send_if_modified(|want| {
                let changed = *want != net.discs;
                *want = net.discs;
                changed
            });
        }
        let changed = before.as_ref().is_some_and(|old| {
            old.discs != net.discs
                || old.library_id != net.library_id
                || crate::away::back(old, &net)
        });
        if !same || !net.discs || before.is_some_and(|old| old.library_id != net.library_id) {
            self.data = Snapshot::default();
            self.asking.clear();
            self.reading = None;
            self.ripping = None;
            self.problem = None;
        }
        if !same || changed {
            self.refresh(cx);
        }
        cx.notify();
    }

    pub(super) fn watch(&mut self, visible: bool, cx: &mut Context<Self>) {
        if !visible {
            self.watching = None;
        } else if self.watching.is_none() {
            self.refresh(cx);
            self.watching = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(3)).await;
                    if this
                        .update(cx, |drives, cx| {
                            if drives.reading.is_none() {
                                drives.refresh(cx);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }));
        }
    }

    // One list/detail pair at a time. A hint during a read gets one more pass.
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.read(true, cx);
    }

    fn read(&mut self, retry: bool, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone().filter(|n| n.discs) else {
            return;
        };
        if self.reading.is_some() {
            self.again = true;
            return;
        }
        self.again = false;
        let client = net.client.clone();
        let read = net.rt().spawn(async move { list(&client).await });
        self.reading = Some(cx.spawn(async move |this, cx| {
            let result = read.await.map_err(|e| e.to_string()).and_then(|r| r);
            let Ok(key) = this.update(cx, |drives, cx| match result {
                Err(error) => {
                    drives.finish(Some(error), cx);
                    None
                }
                Ok(None) => {
                    drives.changed(retry, cx);
                    None
                }
                Ok(Some(snapshot)) => {
                    drives.data.accept(snapshot);
                    let key = drives.shown().map(Item::key);
                    if key.is_none() {
                        drives.finish(None, cx);
                    }
                    key
                }
            }) else {
                return;
            };
            let Some(key) = key else { return };
            let client = net.client.clone();
            let target = key.clone();
            let read_settings = super::drive_menu::manages(&net);
            let read = net.rt().spawn(async move {
                let detail = detail(&client, &target).await;
                let settings = if read_settings {
                    client
                        .call::<ServerSettingsCall>(&NoParams {})
                        .await
                        .ok()
                        .map(|s| s.ripping)
                } else {
                    None
                };
                (detail, settings)
            });
            let (result, settings) = match read.await {
                Ok((result, settings)) => (result, settings),
                Err(e) => (Err(e.to_string()), None),
            };
            let _ = this.update(cx, |drives, cx| {
                if let Some(ripping) = settings
                    && drives.net.as_ref().is_some_and(|n| n.same_session(&net))
                {
                    drives.ripping = ripping;
                }
                if drives.shown().is_none_or(|one| one.key() != key) {
                    drives.again = true;
                    drives.finish(None, cx);
                    return;
                }
                match result {
                    Ok(None) => drives.changed(retry, cx),
                    Ok(Some(detail)) => {
                        if let Some(disc) = &detail.disc
                            && let Some(id) = drives.data.chosen.get(&key)
                            && !disc.editions.iter().any(|e| e.edition_id == *id)
                        {
                            drives.data.chosen.remove(&key);
                        }
                        // The detail can already be one phase ahead of the list.
                        if let Some(entry) = drives.data.list.iter_mut().find(|i| i.key() == key) {
                            match (entry, &detail.summary, &detail.workspace) {
                                (Item::Drive(d), Some(now), _) => {
                                    d.clone_from(now);
                                    if d.state == State::Failed && detail.disc.is_none() {
                                        d.disc_id = None;
                                    }
                                }
                                (Item::Rip(r), _, Some(now)) => r.clone_from(now),
                                _ => {}
                            }
                        }
                        drives.data.detail = Some((key, detail));
                        drives.read_cover(cx);
                        drives.finish(None, cx);
                    }
                    Err(error) => drives.finish(Some(error), cx),
                }
            });
        }));
    }

    fn changed(&mut self, retry: bool, cx: &mut Context<Self>) {
        if retry {
            self.reading = None;
            self.read(false, cx);
        } else {
            // Leave further changes to the next hint or discovery tick.
            self.finish(None, cx);
        }
    }

    fn finish(&mut self, problem: Option<String>, cx: &mut Context<Self>) {
        self.reading = None;
        self.problem = problem;
        cx.notify();
        if self.again {
            self.refresh(cx);
        }
    }

    #[cfg(test)]
    pub(super) fn reading(&self) -> bool {
        self.reading.is_some() || !self.asking.is_empty()
    }

    pub(super) fn ready(&self) -> bool {
        self.data.revision.is_some() || self.problem.is_some()
    }

    pub(super) fn items(&self) -> &[Item] {
        &self.data.list
    }

    pub(super) fn sync_players(
        &mut self,
        devices: &Entity<super::Devices>,
        cx: &mut Context<Self>,
    ) {
        let devices = devices.read(cx);
        let empty = match &devices.list {
            Some(list) => list.is_empty(),
            None => devices.list_problem.is_some() || !devices.net().is_some_and(|n| n.devices),
        };
        if self.no_devices != empty {
            self.no_devices = empty;
            if empty && self.data.open.is_none() && self.watching.is_some() {
                self.refresh(cx);
            }
        }
    }

    pub(super) fn shown(&self) -> Option<&Item> {
        self.items()
            .iter()
            .find(|i| Some(i.key()) == self.data.open)
            .or_else(|| self.items().first().filter(|_| self.no_devices))
    }

    pub(super) fn select(&mut self, key: Option<Key>, cx: &mut Context<Self>) {
        if self.data.open != key {
            self.data.open = key;
            self.data.view = View::Tracks;
            self.refresh(cx);
            cx.notify();
        }
    }

    pub(super) fn detail(&self, key: &Key) -> Option<&DiscDriveDetail> {
        self.data
            .detail
            .as_ref()
            .filter(|(k, _)| k == key)
            .map(|(_, d)| d)
    }

    pub(super) fn manual<'a>(
        &'a self,
        item: &Item,
        disc: &'a DiscDetail,
    ) -> Option<&'a DiscManualMetadata> {
        if item.editable() || item.state() == &State::Held {
            if let Some(local) = self.data.manual.get(&item.edit_key()) {
                return Some(local);
            }
            if self.data.chosen.contains_key(&item.key()) && item.editable() {
                return None;
            }
        }
        disc.manual_metadata.as_ref()
    }

    pub(super) fn set_manual(
        &mut self,
        item: &Item,
        meta: DiscManualMetadata,
        cx: &mut Context<Self>,
    ) {
        self.data.chosen.remove(&item.key());
        self.data.manual.insert(item.edit_key(), meta);
        self.data.view = View::Tracks;
        cx.notify();
    }

    pub(super) fn edition<'a>(&self, item: &Item, disc: &'a DiscDetail) -> Option<&'a DiscEdition> {
        self.data.edition(item, disc)
    }

    pub(super) fn choose(&mut self, key: &Key, id: &str, cx: &mut Context<Self>) {
        if self.can_change(key) && self.items().iter().any(|i| i.key() == *key && i.editable()) {
            self.data.manual.remove(key);
            self.data.chosen.insert(key.clone(), id.to_owned());
            self.read_cover(cx);
            cx.notify();
        }
    }

    fn cover(&self, item: &Item, disc: &DiscDetail) -> Cover {
        let id = item
            .drive()
            .and_then(|_| self.edition(item, disc))
            .map(|e| e.edition_id.clone());
        Cover(item.key(), id)
    }

    fn read_cover(&mut self, cx: &mut Context<Self>) {
        let Some(net) = self.net.clone() else { return };
        let Some(item) = self.shown() else { return };
        let Some(disc) = self.detail(&item.key()).and_then(|d| d.disc.as_ref()) else {
            return;
        };
        let key = self.cover(item, disc);
        if self.data.covers.contains_key(&key)
            || !(disc.has_cover
                || self.edition(item, disc).is_some_and(|e| e.has_cover)
                || self.data.chosen.contains_key(&key.0))
        {
            return;
        }
        self.data.covers.insert(key.clone(), CoverState::Loading);
        let client = net.client.clone();
        let params = key.params();
        let read = net.rt().spawn(async move {
            let cover = client.call::<DiscsCover>(&params).await?;
            if cover.media_rev != params.media_rev
                || (params.edition.is_some() && cover.edition != params.edition)
            {
                return Err(Error::Protocol("Unexpected disc cover.".into()));
            }
            hex::decode(&cover.hex).ok_or_else(|| Error::Protocol("Invalid disc cover.".into()))
        });
        cx.spawn(async move |this, cx| {
            let bytes = read
                .await
                .unwrap_or_else(|e| Err(Error::Transport(e.to_string())));
            let _ = this.update(cx, |drives, cx| {
                if drives
                    .net
                    .as_ref()
                    .is_some_and(|now| now.same_session(&net))
                {
                    drives.data.cover_done(key, bytes);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn badge(&self, portable: Option<Status>) -> Option<Status> {
        if portable == Some(Status::Fail) || self.problem.is_some() {
            return Some(Status::Fail);
        }
        let mut badge = portable;
        for item in self.items() {
            if item.drive().is_some_and(|d| d.away)
                || matches!(
                    item.state(),
                    State::Held | State::Interrupted | State::SavedUnimported
                )
            {
                return Some(Status::Need);
            }
            if item.busy() {
                badge = badge.or(Some(Status::Working));
            }
        }
        badge
    }

    pub(super) fn can_change(&self, key: &Key) -> bool {
        self.problem.is_none()
            && self
                .net
                .as_ref()
                .is_some_and(|n| n.discs && n.changes_library)
            && !self.asking.contains_key(key)
    }

    pub(super) fn failed(&self, message: String, cx: &mut Context<Self>) {
        self.notices
            .update(cx, |n, cx| n.say_status(Status::Fail, message, cx));
    }

    pub(super) fn send<M: Method>(
        &mut self,
        key: Key,
        act: Act,
        params: impl FnOnce(CommandId) -> M::Params,
        cx: &mut Context<Self>,
    ) where
        M::Params: Send + Sync + 'static,
        M::Result: Send + 'static,
    {
        let Some(net) = self.net.clone().filter(|n| n.discs) else {
            return;
        };
        if self.asking.contains_key(&key) || self.problem.is_some() {
            return;
        }
        let command_id = match idempotency_key() {
            Ok(id) => id.into(),
            Err(error) => return self.failed(error.to_string(), cx),
        };
        let params = params(command_id);
        self.asking.insert(key.clone(), act);
        let client = net.client.clone();
        let sent = net.rt().spawn(async move {
            client
                .call_with_timeout::<M>(&params, Some(Duration::from_secs(60)))
                .await
        });
        cx.spawn(async move |this, cx| {
            let result = sent
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = this.update(cx, |drives, cx| {
                if !drives.net.as_ref().is_some_and(|n| n.same_session(&net)) {
                    return;
                }
                drives.asking.remove(&key);
                if let Err(error) = result {
                    drives.failed(error, cx);
                }
                drives.refresh(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Act {
    Rip(Option<u32>),
    Stop,
    Keep(Expected),
    Discard,
    Eject,
    Lookup(Lookup),
    Settings,
    Calibrate,
    Verify,
}

fn disabled(may_change: bool, doing: Option<Act>, loaded: bool) -> bool {
    !may_change || doing.is_some() || !loaded
}

impl Drives {
    pub(super) fn lookup(
        &mut self,
        key: Key,
        action: Lookup,
        release: Option<(DiscLookupSource, String)>,
        cx: &mut Context<Self>,
    ) {
        let Key::Drive(drive, media_rev) = key.clone() else {
            return;
        };
        if !self.can_change(&key) || !self.items().iter().any(|i| i.key() == key && i.editable()) {
            return;
        }
        let (source, release) = release.unzip();
        self.data.chosen.remove(&key);
        self.data.manual.remove(&key);
        self.data.view = View::Edition;
        self.send::<DiscsLookup>(
            key,
            Act::Lookup(action),
            |command_id| DiscLookupParams {
                command_id,
                drive,
                media_rev,
                action,
                source,
                release,
            },
            cx,
        );
    }

    fn act(&mut self, key: Key, act: Act, cx: &mut Context<Self>) {
        if !self.can_change(&key) {
            return;
        }
        let Some(item) = self.items().iter().find(|i| i.key() == key) else {
            return;
        };
        let rip_id = item.rip_id().map(str::to_owned);
        if act == Act::Stop {
            if let Some(job_id) = item.drive().and_then(|d| d.active_job_id) {
                self.send::<JobsCancel>(
                    key,
                    act,
                    |command_id| JobCancelParams { command_id, job_id },
                    cx,
                );
            }
            return;
        }
        if item.busy() {
            return;
        }
        match act {
            Act::Keep(expected_state) => {
                let Some(rip_id) = rip_id else { return };
                let manual_metadata = match (item.state(), expected_state) {
                    (State::Held, Expected::Held) => {
                        self.data.manual.get(&item.edit_key()).cloned()
                    }
                    (State::SavedUnimported, Expected::SavedUnimported) => None,
                    _ => return,
                };
                self.send::<DiscsKeep>(
                    key,
                    act,
                    |command_id| DiscKeepParams {
                        command_id,
                        rip_id,
                        expected_state,
                        edition: None,
                        manual_metadata,
                    },
                    cx,
                );
            }
            Act::Discard
                if matches!(
                    item.state(),
                    State::Held | State::Interrupted | State::Failed
                ) =>
            {
                let Some(rip_id) = rip_id else { return };
                self.send::<DiscsDiscard>(
                    key,
                    act,
                    |command_id| DiscDiscardParams { command_id, rip_id },
                    cx,
                );
            }
            Act::Lookup(action) => self.lookup(key, action, None, cx),
            Act::Eject | Act::Rip(_) if item.loaded() => {
                let Key::Drive(drive, media_rev) = key.clone() else {
                    return;
                };
                if act == Act::Eject {
                    self.send::<DiscsEject>(
                        key,
                        act,
                        |command_id| DiscEjectParams {
                            command_id,
                            drive,
                            media_rev,
                        },
                        cx,
                    );
                    return;
                }
                let Act::Rip(track) = act else { return };
                let Some(disc) = self.detail(&key).and_then(|d| d.disc.as_ref()) else {
                    return;
                };
                let disc_id = disc.disc_id.clone();
                let retry = item.state() == &State::Held;
                if retry && rip_id.is_none() {
                    return;
                }
                let edition = item
                    .editable()
                    .then(|| self.data.chosen.get(&key).cloned())
                    .flatten();
                let manual_metadata = item
                    .editable()
                    .then(|| self.data.manual.get(&key).cloned())
                    .flatten();
                self.send::<DiscsRip>(
                    key,
                    act,
                    |command_id| DiscRipParams {
                        command_id,
                        drive,
                        media_rev,
                        disc_id,
                        rip_id: rip_id.filter(|_| retry),
                        edition,
                        manual_metadata,
                        tracks: track.map(|n| vec![n]),
                        offline: None,
                        rip_mode: None,
                        output_format: None,
                        flac_compression: None,
                        gap_mode: None,
                        compute_replaygain: None,
                        deemphasize: None,
                        write_cue: None,
                        write_log: None,
                        strict_edges: None,
                        eject_after_rip: None,
                    },
                    cx,
                );
            }
            _ => {}
        }
    }
}

const AWAY: &str = "Plug the drive back in to resume.";

fn state(item: &Item) -> (Mark, String) {
    let says = |status, words: &str| (Mark::here(status), words.to_owned());
    let drive = item.drive();
    if drive.is_some_and(|d| d.away) {
        return says(Status::Need, "Waiting for drive");
    }
    match item.state() {
        State::Empty if item.problem().is_some() => says(Status::Fail, "Not available"),
        State::Empty => (Mark::away(Status::Quiet), "No disc".into()),
        State::Identifying => says(Status::Working, "Identifying"),
        State::Ready => says(Status::Quiet, "Ready to rip"),
        State::Ripping => match drive.and_then(|d| d.progress_percent) {
            Some(n) => says(Status::Working, &format!("Ripping · {n}%")),
            None => says(Status::Working, "Ripping"),
        },
        State::Calibrating => says(Status::Working, "Calibrating"),
        State::Adding => says(Status::Working, "Adding to library"),
        State::Added => says(Status::Ok, "Ripped"),
        State::Held if item.uncertain() == 0 => says(Status::Fail, "Not saved"),
        State::Held => {
            let tracks = plural(item.uncertain().into(), "track");
            says(Status::Need, &format!("{tracks} uncertain"))
        }
        State::SavedUnimported => says(Status::Need, "Saved · Not imported"),
        State::Interrupted => says(Status::Need, "Interrupted"),
        State::Failed if drive.is_some_and(|d| d.disc_id.is_none()) => {
            says(Status::Fail, "Not an audio CD")
        }
        _ => says(Status::Fail, "Not ripped"),
    }
}

fn pill(item: &Item, disc: Option<&DiscDetail>) -> Div {
    let (mark, words) = match item.state() {
        State::Ready | State::Added if item.loaded() && disc.is_some_and(|d| d.in_library) => {
            (Mark::here(Status::Ok), "In library".to_owned())
        }
        State::Ready if item.loaded() => (Mark::here(Status::Quiet), "Not in library".into()),
        State::Ripping if item.loaded() => (Mark::here(Status::Working), "Ripping".into()),
        _ => state(item),
    };
    chrome::pill(mark.status)
        .debug_selector(|| "cd-state".into())
        .child(mark.draw_in(SAID, mark.status.pill().1))
        .child(words)
}

impl DevicesPage {
    pub(super) fn drive_tab(
        &self,
        item: &Item,
        chosen: bool,
        at: usize,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let (mark, words) = state(item);
        let quiet = item.state() == &State::Empty && item.problem().is_none();
        let key = item.key();
        chrome::tab(format!("cd-{key:?}"), item.name(), chosen, quiet)
            .debug_selector(move || format!("cd-{at}"))
            .font_features(crate::bar::tabular())
            .on_key_down(cx.listener(move |page, event: &KeyDownEvent, window, cx| {
                page.step_column(event, at, window, cx);
            }))
            .on_click(cx.listener(move |page, _, _, cx| page.open_drive(key.clone(), cx)))
            .child(drawings::draw_keyed("cd_drive", 26.))
            .child(chrome::tab_words(item.name(), said(mark, words)))
    }

    pub(super) fn open_drive(&mut self, key: Key, cx: &mut Context<Self>) {
        self.put_away(cx);
        self.drives
            .update(cx, |drives, cx| drives.select(Some(key), cx));
    }

    pub(super) fn show_part(&mut self, view: View, cx: &mut Context<Self>) {
        self.top = 0.;
        self.elastic.reset();
        self.drives.update(cx, |drives, cx| {
            drives.data.view = view;
            cx.notify();
        });
    }

    pub(super) fn drive_page(
        &self,
        item: &Item,
        viewport: f32,
        cx: &Context<Self>,
    ) -> (Div, Option<Div>) {
        let drives = self.drives.read(cx);
        let disc = drives.detail(&item.key()).and_then(|d| d.disc.as_ref());
        let mut head = self
            .drive_header(item, disc, cx)
            .font_features(crate::bar::tabular());
        let mut body = None;
        if let Some(disc) = disc {
            let (summary, rows) = self.disc_sections(item, disc, drives.data.view, cx);
            head = head.child(summary);
            body = Some(rows.font_features(crate::bar::tabular()));
        } else if item.state() == &State::Empty
            && item.problem().is_none()
            && !item.drive().is_some_and(|d| d.away)
        {
            head = head.child(super::Blank::new("Insert an audio CD", "").render(viewport));
        }
        (
            head.children(self.drive_notice(item, disc, cx).map(|n| n.mt(px(14.)))),
            body,
        )
    }

    fn drive_header(&self, item: &Item, disc: Option<&DiscDetail>, cx: &Context<Self>) -> Div {
        let drives = self.drives.read(cx);
        let key = item.key();
        let cover = disc.and_then(|d| drives.data.covers.get(&drives.cover(item, d)));
        let art: AnyElement = match cover {
            Some(CoverState::Loaded(cover)) => img(cover.clone())
                .size(px(72.))
                .rounded(px(6.))
                .object_fit(ObjectFit::Cover)
                .into_any_element(),
            _ => drawings::draw_keyed("cd_drive", 64.).into_any_element(),
        };
        let edition = disc.and_then(|d| drives.edition(item, d));
        let manual = disc.and_then(|d| drives.manual(item, d));
        let (title, artist, date, number) = if let Some(m) = manual {
            (
                m.title.clone(),
                Some(m.artist.clone()),
                m.date.as_deref(),
                m.disc_number,
            )
        } else if let Some(e) = edition {
            (
                e.title.clone(),
                Some(e.artist.clone()),
                e.date.as_deref(),
                (e.disc_total > 1).then_some(e.disc_number),
            )
        } else {
            let (title, artist) = match item {
                Item::Drive(d) => (d.title.clone(), d.artist.clone()),
                Item::Rip(r) => (r.title.clone(), r.artist.clone()),
            };
            let title = title.unwrap_or_else(|| match item.state() {
                State::Identifying => "Identifying disc".into(),
                State::Empty => item.name(),
                State::Failed if disc.is_none() => item.name(),
                _ => "Unknown album".into(),
            });
            (title, artist, None, None)
        };
        let mut facts: Vec<String> = artist.clone().into_iter().collect();
        if let Some(year) = date.and_then(|d| d.get(..4)) {
            facts.push(year.to_owned());
        }
        if let Some(n) = number {
            facts.push(format!("Disc {n}"));
        }
        if let Some(disc) = disc
            && (artist.is_none() || title == "Unknown album")
        {
            let (tracks, length) = super::drive_tracks::audio_totals(disc);
            facts.push(plural(tracks, "track"));
            facts.push(clock(length));
        }
        if let Some(d) = item.drive()
            && title != d.name
        {
            facts.push(d.name.clone());
        }
        let button = |id, words, role, act| self.drive_button(item, id, words, role, act, cx);
        let mut buttons = Vec::new();
        if item.state() == &State::Added
            && let Some(id) = disc.and_then(|d| d.release_id).or(match item {
                Item::Drive(d) => d.release_id,
                Item::Rip(r) => r.release_id,
            })
        {
            let credit = artist.map(|text| Credit {
                text,
                artist_ids: vec![],
            });
            let row = crate::menu::release_row(id.into(), Some(title.clone()), credit, None, None);
            buttons.push(
                Button::new("cd-album", "Show Album", Role::Primary).on_click(cx.listener(
                    move |page, _, _, cx| {
                        page.drives.update(cx, |_, cx| cx.emit(row.clone()));
                    },
                )),
            );
        }
        if item.drive().is_some_and(|d| d.active_job_id.is_some()) {
            buttons.push(button("cd-stop", "Stop", Role::Secondary, Act::Stop));
        } else if !item.busy() && item.loaded() {
            if let Some(disc) = disc.filter(|d| d.tracks.iter().any(|t| !t.is_data))
                && matches!(item.state(), State::Ready | State::Failed | State::Added)
            {
                let (label, role) = match item.state() {
                    State::Failed => ("Try Again", Role::Primary),
                    State::Added => ("Rip Again", Role::Secondary),
                    _ if disc.in_library => ("Rip Again", Role::Secondary),
                    _ => ("Rip", Role::Primary),
                };
                buttons.push(button("cd-rip", label, role, Act::Rip(None)));
            }
            buttons.push(button("cd-eject", "Eject", Role::Secondary, Act::Eject));
        }
        let heading = div()
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .debug_selector(|| "cd-title".into())
                    .min_w_0()
                    .truncate()
                    .text_size(px(27.))
                    .line_height(px(34.))
                    .font_weight(FontWeight::BOLD)
                    .child(title),
            )
            .child(pill(item, disc));
        let caption = div()
            .mt(px(3.))
            .flex()
            .items_center()
            .gap(px(4.))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.5))
                    .line_height(px(20.))
                    .text_color(theme::dim())
                    .child(facts.join(" · ")),
            )
            .child(self.drive_info_button(cx));
        div().child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_x(px(18.))
                .gap_y(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(280.))
                        .flex()
                        .items_center()
                        .gap(px(18.))
                        .child(
                            div()
                                .size(px(72.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(art),
                        )
                        .child(div().flex_1().min_w_0().child(heading).child(caption)),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(8.))
                        .children(buttons)
                        .child(self.drive_more(key, cx)),
                ),
        )
    }

    pub(super) fn drive_button(
        &self,
        item: &Item,
        id: impl Into<gpui::ElementId>,
        words: impl Into<SharedString>,
        role: Role,
        act: Act,
        cx: &Context<Self>,
    ) -> Button {
        let drives = self.drives.read(cx);
        let key = item.key();
        let doing = drives.asking.get(&key).copied();
        let rip = item.rip_id().map(str::to_owned);
        let job = item.drive().and_then(|d| d.active_job_id);
        let state = item.state().clone();
        let physical = matches!(act, Act::Rip(_) | Act::Eject | Act::Lookup(_));
        let may = drives.can_change(&key) && (!item.busy() || act == Act::Stop);
        Button::new(id, words, role)
            .disabled(disabled(may, doing, !physical || item.loaded()))
            .busy(doing == Some(act))
            .on_click(cx.listener(move |page, _, _, cx| {
                page.drives.update(cx, |drives, cx| {
                    // A late click must never apply to a replacement job or rip.
                    if drives.shown().is_some_and(|now| {
                        now.key() == key
                            && now.state() == &state
                            && now.rip_id() == rip.as_deref()
                            && now.drive().and_then(|d| d.active_job_id) == job
                    }) {
                        drives.act(key.clone(), act, cx);
                    }
                });
            }))
    }

    fn drive_notice(
        &self,
        item: &Item,
        disc: Option<&DiscDetail>,
        cx: &Context<Self>,
    ) -> Option<Div> {
        let button = |id, words: &str, role, act| {
            self.drive_button(item, id, words.to_owned(), role, act, cx)
        };
        let discard = button("cd-discard", "Discard", Role::Secondary, Act::Discard);
        let problem = item.problem().map(str::to_owned);
        if item.drive().is_some_and(|d| d.away)
            && !matches!(
                item.state(),
                State::Held | State::SavedUnimported | State::Interrupted
            )
        {
            return Some(
                notice_with(Status::Need, "Drive disconnected", AWAY, [])
                    .debug_selector(|| "cd-away".into()),
            );
        }
        let notice = match item.state() {
            State::Held => {
                let keep = Act::Keep(Expected::Held);
                let tracks: Vec<_> = disc
                    .into_iter()
                    .flat_map(|d| d.htoa.iter().chain(&d.tracks))
                    .filter(|t| t.state == DiscTrackState::Uncertain)
                    .collect();
                let count = item.uncertain().max(tracks.len() as u32);
                if count == 0 {
                    let save = button("cd-keep", "Save Again", Role::Primary, keep);
                    notice_with(
                        Status::Fail,
                        "Not saved",
                        problem
                            .unwrap_or_else(|| "Check the rips folder and available space.".into()),
                        [discard, save],
                    )
                } else {
                    let (title, again) = match tracks.as_slice() {
                        [t] if t.number == 0 => (
                            "Hidden track is uncertain".into(),
                            "Rip Hidden Track Again".into(),
                        ),
                        [t] => (
                            format!("Track {} is uncertain", t.number),
                            format!("Rip Track {} Again", t.number),
                        ),
                        _ => (
                            format!("{} uncertain", plural(count.into(), "track")),
                            format!("Rip {} Again", plural(count.into(), "Track")),
                        ),
                    };
                    let mut actions = vec![
                        discard,
                        button("cd-keep", "Add Anyway", Role::Secondary, keep),
                    ];
                    if item.drive().is_some() {
                        actions.push(button("cd-again", &again, Role::Primary, Act::Rip(None)));
                    }
                    let hint = if item.loaded() {
                        "Clean the disc and rip again."
                    } else {
                        "Insert the disc to rip again."
                    };
                    notice_with(
                        Status::Need,
                        title,
                        problem.unwrap_or_else(|| hint.into()),
                        actions,
                    )
                }
                .debug_selector(|| "cd-held".into())
            }
            State::SavedUnimported => {
                let mut actions = vec![button(
                    "cd-import",
                    "Retry Import",
                    Role::Primary,
                    Act::Keep(Expected::SavedUnimported),
                )];
                if let Some(id) = item
                    .rip_id()
                    .filter(|_| disc.is_some_and(|d| d.log_available))
                {
                    actions.push(self.log_button("cd-import-log", id, cx));
                }
                notice_with(
                    Status::Need,
                    "Saved outside the library",
                    problem.unwrap_or_else(|| "Import didn’t finish.".into()),
                    actions,
                )
            }
            State::Interrupted | State::Failed if item.rip_id().is_some() => {
                let (mark, title) = state(item);
                notice_with(
                    mark.status,
                    title,
                    problem.unwrap_or_else(|| "The rip didn’t finish.".into()),
                    [discard],
                )
            }
            _ => notice_with(Status::Fail, state(item).1, problem?, []),
        };
        Some(notice)
    }

    #[cfg(feature = "dev-tools")]
    pub(super) fn scripted_drive(&mut self, what: &str, cx: &mut Context<Self>) {
        let drives = self.drives.read(cx);
        let Some(key) = drives
            .shown()
            .or_else(|| drives.items().first())
            .map(Item::key)
        else {
            return;
        };
        let act = match what {
            "open" => return self.open_drive(key, cx),
            "tracks" => return self.show_part(View::Tracks, cx),
            "edition" => return self.show_part(View::Edition, cx),
            "verified" => return self.show_part(View::Verified, cx),
            "rip" => Act::Rip(None),
            "stop" => Act::Stop,
            "keep" => Act::Keep(Expected::Held),
            "eject" => Act::Eject,
            _ => return,
        };
        self.drives.update(cx, |d, cx| d.act(key, act, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::tests::cd_detail;

    fn drive() -> DiscDriveSummary {
        cd_detail().summary.unwrap_or_else(|| unreachable!())
    }

    #[test]
    fn retry_needs_write_access_idle_drive_and_medium() {
        assert!(disabled(false, None, true));
        assert!(disabled(true, Some(Act::Rip(Some(3))), true));
        assert!(disabled(true, None, false));
        assert!(!disabled(true, None, true));
    }

    #[test]
    fn server_selection_wins_after_rip_starts() {
        let disc = cd_detail().disc.unwrap_or_else(|| unreachable!());
        let mut data = Snapshot::default();
        data.chosen
            .insert(Item::Drive(drive()).key(), "Local".into());
        for (state, title) in [
            (State::Ready, "Local"),
            (State::Failed, "Local"),
            (State::Ripping, "Server"),
            (State::Held, "Server"),
            (State::Added, "Server"),
        ] {
            let item = Item::Drive(DiscDriveSummary { state, ..drive() });
            assert_eq!(
                data.edition(&item, &disc).map(|e| e.title.as_str()),
                Some(title)
            );
        }
    }

    #[test]
    fn missing_cover_stays_cached() {
        let mut data = Snapshot::default();
        let key = Cover(Item::Drive(drive()).key(), Some("Local".into()));
        data.covers.insert(key.clone(), CoverState::Loading);
        let error = ritornel_contract::RpcError::new(ritornel_contract::ErrorCode::NotFound, "");
        data.cover_done(key.clone(), Err(Error::Call(Box::new(error))));
        assert!(matches!(data.covers.get(&key), Some(CoverState::Missing)));
    }

    #[test]
    fn temporary_cover_failures_allow_retry() {
        let mut data = Snapshot::default();
        let key = Cover(Item::Drive(drive()).key(), Some("Local".into()));
        let error = ritornel_contract::RpcError::new(ritornel_contract::ErrorCode::Unavailable, "");
        for error in [
            Error::Transport("offline".into()),
            Error::Call(Box::new(error)),
        ] {
            data.covers.insert(key.clone(), CoverState::Loading);
            data.cover_done(key.clone(), Err(error));
            assert!(!data.covers.contains_key(&key));
        }
    }

    #[test]
    fn unplugged_drive_keeps_its_rip_once() {
        let mut data = Snapshot::default();
        let rip = RecoverableRipSummary {
            rip_id: "rip_1".into(),
            drive_key: "test".into(),
            disc_id: "disc".into(),
            state: State::Held,
            title: None,
            artist: None,
            updated_at_ms: 1,
            uncertain_tracks: 1,
            destination_dir: None,
            release_id: None,
            problem: None,
        };
        let mut read = DiscDrives {
            boot_id: BootId::from_bytes([1; 16]),
            revision: 1,
            looking: false,
            drives: vec![DiscDriveSummary {
                away: true,
                state: State::Held,
                rip_id: Some(rip.rip_id.clone()),
                ..drive()
            }],
            recoverable_rips: vec![rip],
            next_cursor: None,
        };
        data.accept(read.clone());
        assert!(matches!(data.list.as_slice(), [Item::Drive(_)]));
        assert_eq!(data.list.first().and_then(Item::rip_id), Some("rip_1"));
        read.drives.clear();
        data.accept(read);
        assert!(matches!(data.list.as_slice(), [Item::Rip(_)]));
    }

    #[test]
    fn cover_and_choices_expire_with_the_medium() {
        let mut data = Snapshot::default();
        let key = Item::Drive(drive()).key();
        let a = Cover(key.clone(), Some("Local".into()));
        let b = Cover(key.clone(), Some("Server".into()));
        data.chosen.insert(key.clone(), "Local".into());
        data.covers.insert(a, CoverState::Missing);
        assert!(!data.covers.contains_key(&b));
        data.covers.insert(b, CoverState::Loading);
        data.open = Some(key);
        data.accept(DiscDrives {
            boot_id: BootId::from_bytes([1; 16]),
            revision: 3,
            looking: false,
            drives: vec![DiscDriveSummary {
                media_rev: 4,
                ..drive()
            }],
            recoverable_rips: vec![],
            next_cursor: None,
        });
        assert!(data.chosen.is_empty() && data.covers.is_empty());
        assert_eq!(data.open, Some(Key::Drive("cd".into(), 4)));
        let params = Cover(Key::Rip("saved".into()), None).params();
        assert!(params.drive.is_none() && params.media_rev.is_none());
        assert_eq!(params.rip_id.as_deref(), Some("saved"));
    }

    #[test]
    fn disconnected_and_non_audio_copy() {
        let mut d = drive();
        d.state = State::Failed;
        d.disc_id = None;
        assert_eq!(state(&Item::Drive(d.clone())).1, "Not an audio CD");
        d.away = true;
        assert_eq!(state(&Item::Drive(d)).1, "Waiting for drive");
        assert!(!AWAY.split_whitespace().any(|word| word == "it"));
    }

    #[gpui::test]
    fn page_lifetime_does_not_own_drive_state(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        let link = cx.update(crate::link::unlinked);
        let notices = cx.new(|_| Notices::default());
        let model = cx.new(|cx| Drives::new(&link, notices, cx));
        model.update(cx, |d, cx| {
            let key = Item::Drive(drive()).key();
            d.data.open = Some(key.clone());
            d.data.view = View::Verified;
            d.data.detail = Some((key.clone(), cd_detail()));
            d.data.chosen.insert(key.clone(), "Local".into());
            d.data.covers.insert(
                Cover(key.clone(), Some("Local".into())),
                CoverState::Loading,
            );
            d.watch(true, cx);
            d.watch(false, cx);
            assert!(d.watching.is_none());
            d.watch(true, cx);
            assert_eq!(d.data.open.as_ref(), Some(&key));
            assert_eq!(d.data.view, View::Verified);
            assert!(d.detail(&key).is_some());
            assert!(d.data.chosen.contains_key(&key));
            assert_eq!(d.data.covers.len(), 1);
            for state in [State::Held, State::SavedUnimported, State::Ready] {
                let away = state == State::Ready;
                d.data.list = vec![Item::Drive(DiscDriveSummary {
                    state,
                    away,
                    ..drive()
                })];
                assert_eq!(d.badge(None), Some(Status::Need));
                assert_eq!(d.badge(Some(Status::Fail)), Some(Status::Fail));
            }
        });
    }
}
