#![allow(
    clippy::indexing_slicing,
    reason = "a JSON value's index answers null for what is not there"
)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, Entity, IntoElement as _, Modifiers, ParentElement as _, Styled as _,
    TestAppContext, VisualContext as _, VisualTestContext, point, px, size,
};
use ritornel_contract::transcode::{Mp3, Target};
use ritornel_contract::{
    ErrorCode, Event, Filter, Frame, Id, ListKind, Predicate, Query, RecordType, Request, Response,
    RpcError, ServerRole, Sort, SortKey, SyncDevice, SyncDeviceActionKind, SyncDeviceActionReason,
    SyncDeviceActionState, SyncDeviceActivity, SyncDeviceAmount, SyncDeviceAttentionLevel,
    SyncDeviceAttentionReason, SyncDeviceChange, SyncDeviceChoice, SyncDeviceDelivery,
    SyncDeviceDetail, SyncDeviceFormat, SyncDeviceFormatOffer, SyncDeviceGroupBy, SyncDeviceHiRes,
    SyncDeviceKind, SyncDeviceLossless, SyncDeviceLossy, SyncDeviceNotSent, SyncDeviceOutcome,
    SyncDeviceProblem, SyncDeviceProblemReason, SyncDevicePurpose, SyncDeviceRole, SyncDeviceRow,
    SyncDeviceRun, SyncDeviceRunState, SyncDeviceSetup, SyncDeviceSourceSpec, SyncDeviceTrackRow,
    SyncDeviceUnit, SyncDeviceWhenFull, SyncDevicesEvent,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::model::{Doing, MainButton, Primary, Shown, View, Whose, badge, in_order, may_eject};
use super::{Devices, DevicesPage, words};
use crate::link::Link;
use crate::marks::Mark;
use crate::net::Net;
use crate::notices::Notices;
use crate::settings::words::{Clock, Style};
use crate::theme::Status;

const NOW: i64 = 1_796_000_000_000;
const DAY: i64 = 24 * 60 * 60 * 1000;

fn id(n: u8) -> Id {
    Id::from_bytes([n; 16])
}

fn clock() -> Clock {
    Clock {
        now: NOW,
        zone: jiff::tz::TimeZone::UTC,
        style: Style::BRITISH,
    }
}

// ------------------------------------------------------------- what is there

/// A value as its JSON is read, so that a test says only what it is about.
macro_rules! read {
    ($value:expr $(,)?) => {
        match serde_json::from_value($value) {
            Ok(read) => read,
            Err(error) => unreachable!("a value of the contract's: {error}"),
        }
    };
}

fn figures(copy: u64) -> Value {
    json!({
        "toCopyBytes": copy, "freeAfterBytes": 178_000_000_000_u64,
        "estimatedMs": 240_000, "exact": false, "estimatedShare": 0.5,
    })
}

fn count(tracks: u64, bytes: u64) -> Value {
    json!({ "tracks": tracks, "bytes": bytes })
}

/// An invented player, set up and here, whose next sync adds and retags.
fn player(n: u8, name: &str) -> SyncDeviceDetail {
    read!(json!({
        "deviceId": id(n), "kind": "player", "family": "rockbox", "name": name,
        "icon": { "key": null, "default": "player.ipod_video" },
        "setup": "ready",
        "connection": { "attached": true, "speed": "high" },
        "activity": "idle",
        "attention": { "level": "none", "reasons": [] },
        "toCopyBytes": 2_600_000_000_u64,
        "lastSync": { "at": NOW - DAY, "outcome": "complete" },
        "deviceRevision": 1,
        "facts": {
            "model": "Invented Player", "firmware": "Rockbox 4.0", "filesystem": "FAT32",
            "capacityBytes": 495_000_000_000_u64, "tracks": 24_000, "albums": 2_104,
            "musicRoot": "Music", "layout": "artist_album",
        },
        "capabilities": {
            "plays": true, "removable": true, "eject": true, "coverSizes": [300, 500],
        },
        "probe": { "readAtMs": NOW, "logging": "on", "notes": [] },
        "room": {
            "capacityBytes": 495_000_000_000_u64, "reserveBytes": 4_950_000_000_u64,
            "managedBytes": 308_000_000_000_u64, "unmanagedBytes": 1_200_000_000_u64,
            "freeBytes": 180_000_000_000_u64, "basis": "live",
            "after": {
                "managedBytes": 310_600_000_000_u64, "unmanagedBytes": 1_200_000_000_u64,
                "freeBytes": 178_000_000_000_u64,
            },
        },
        "settings": {
            "format": {
                "lossless": { "as": "as_is" }, "hiRes": "cd", "lossy": "as_is",
            },
            "coverPx": 500, "id3v1": false, "reserveBytes": null, "limitBytes": null,
            "whenFull": "ask", "onConnect": "ask", "readPlays": true, "scrobblePlays": true,
            "remindAfterDays": null,
        },
        "sources": [],
        "plan": {
            "planRevision": 7, "basis": "live",
            "figures": figures(2_600_000_000), "figuresSkippingRetags": figures(2_000_000_000),
            "fits": true, "cut": { "albums": 0, "tracks": 0, "bytes": 0 },
            "counts": {
                "add": count(14, 2_000_000_000),
                "replace": {
                    "tags": count(30, 590_000_000), "cover": count(1, 10_000_000),
                    "audio": count(0, 0), "format": count(0, 0),
                },
                "remove": count(2, 600_000_000),
                "conflict": count(0, 0), "blocked": count(0, 0),
            },
            "encodesNeeded": 0, "encodesCached": 0, "bySource": [], "needsYou": [],
        },
        "run": ended(3, "complete", 46, 46),
        "plays": { "lastReadMs": NOW, "count": 0, "deliveries": [] },
    }))
}

fn ended(run: u8, outcome: &str, done: u64, total: u64) -> Value {
    json!({
        "runId": id(run), "jobId": id(run + 100), "state": "ended",
        "steps": [], "outcome": outcome,
        "actionsDone": done, "actionsTotal": total,
        "bytesDone": 1_000_000_000_u64, "bytesTotal": 1_000_000_000_u64, "working": [],
    })
}

fn running(run: u8, copying: bool) -> SyncDeviceRun {
    let copy = if copying { "running" } else { "to_come" };
    let read_state = if copying { "done" } else { "running" };
    read!(json!({
        "runId": id(run), "jobId": id(run + 100), "state": "running",
        "steps": [
            { "step": "read", "state": read_state }, { "step": "plan", "state": "to_come" },
            { "step": "copy", "state": copy }, { "step": "finish", "state": "to_come" },
        ],
        "actionsDone": 3, "actionsTotal": 47,
        "bytesDone": 500_000_000_u64, "bytesTotal": 2_600_000_000_u64,
        "rateBytesPerSec": 5_000_000, "etaMs": 420_000, "working": [],
    }))
}

/// An invented folder that is always here.
fn folder(n: u8, name: &str) -> SyncDeviceDetail {
    let mut folder = player(n, name);
    folder.device.kind = SyncDeviceKind::Folder;
    folder.device.family = ritornel_contract::SyncDeviceFamily::Folder;
    folder.device.icon.default = "folder".to_owned();
    folder.device.connection.speed = None;
    folder.capabilities.plays = false;
    folder.capabilities.removable = false;
    folder.capabilities.eject = false;
    folder.settings.on_connect = None;
    folder.settings.on_library_change = Some(ritornel_contract::SyncDeviceOnLibraryChange::Sync);
    folder.probe = None;
    folder.plays = None;
    folder.facts.path = Some("/Volumes/Invented/Music".to_owned());
    folder
}

/// The same, with that room.
pub(super) fn folder_with(room: ritornel_contract::SyncDeviceRoom) -> SyncDeviceDetail {
    let mut folder = folder(1, "Folder");
    folder.room = Some(room);
    folder
}

fn new(mut device: SyncDeviceDetail) -> SyncDeviceDetail {
    device.device.setup = SyncDeviceSetup::New;
    device.device.last_sync = None;
    device.run = None;
    device
}

fn asks(device: &mut SyncDeviceDetail, level: SyncDeviceAttentionLevel, reasons: &[&str]) {
    device.device.attention.level = level;
    device.device.attention.reasons = reasons
        .iter()
        .map(|reason| SyncDeviceAttentionReason {
            reason: (*reason).to_owned(),
            since_ms: None,
        })
        .collect();
}

fn track(n: u8, kind: SyncDeviceActionKind) -> SyncDeviceTrackRow {
    read!(json!({
        "actionId": id(n), "kind": kind, "reason": "source",
        "title": format!("Invented Song {n}"), "artist": "Invented Artist",
        "bytes": 30_000_000, "state": "waiting", "bytesDone": 0,
    }))
}

fn conflict(n: u8) -> SyncDeviceTrackRow {
    let mut row = track(n, SyncDeviceActionKind::Conflict);
    row.reason = SyncDeviceActionReason::ChangedOnDevice;
    row.conflict = Some(read!(json!({
        "library": { "bytes": 30_000_000 }, "device": { "bytes": 31_000_000, "atMs": NOW },
        "signature": format!("signature {n}"),
    })));
    row
}

fn failed(n: u8, code: &str) -> SyncDeviceTrackRow {
    let mut row = track(n, SyncDeviceActionKind::Add);
    row.state = SyncDeviceActionState::Failed;
    row.error = Some(read!(
        json!({ "code": code, "detail": "the card refused it" }),
    ));
    row
}

// -------------------------------------------------------------- the server

/// A server in memory that has devices. It keeps every call it is asked.
#[derive(Clone, Default)]
struct Fake {
    there: Arc<Mutex<There>>,
    unanswered: Arc<AtomicUsize>,
}

#[derive(Default)]
struct There {
    devices: Vec<SyncDeviceDetail>,
    /// A plan's rows, and the last run's.
    rows: Vec<SyncDeviceTrackRow>,
    run_rows: Vec<SyncDeviceTrackRow>,
    plays: Vec<Value>,
    unmanaged: Vec<Value>,
    formats: Vec<SyncDeviceFormatOffer>,
    calls: Vec<(String, Value)>,
    /// What each method is refused with, until it is taken away.
    refused: HashMap<String, RpcError>,
    /// The methods whose calls are held before they are answered.
    held: Vec<String>,
    /// Those whose answers are held once they are made, and how many are.
    answered: Vec<String>,
    holding: usize,
}

fn refusal(code: ErrorCode, reason: &str) -> RpcError {
    let refused = RpcError::new(code, "the invented server refused it");
    if reason.is_empty() {
        refused
    } else {
        refused.with_detail("reason", reason)
    }
}

impl Fake {
    fn with(devices: Vec<SyncDeviceDetail>) -> Self {
        let fake = Self::default();
        fake.there().devices = devices;
        fake
    }

    fn there(&self) -> MutexGuard<'_, There> {
        self.there.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, n: u8, change: impl FnOnce(&mut SyncDeviceDetail)) {
        if let Some(device) = self
            .there()
            .devices
            .iter_mut()
            .find(|device| device.device.device_id == id(n))
        {
            change(device);
        }
    }

    fn refuse(&self, method: &str, refused: Option<RpcError>) {
        match refused {
            Some(refused) => self.there().refused.insert(method.to_owned(), refused),
            None => self.there().refused.remove(method),
        };
    }

    fn hold(&self, method: &str, held: bool) {
        let mut there = self.there();
        there.held.retain(|one| one != method);
        if held {
            there.held.push(method.to_owned());
        }
    }

    fn hold_answered(&self, method: &str, held: bool) {
        let mut there = self.there();
        there.answered.retain(|one| one != method);
        if held {
            there.answered.push(method.to_owned());
        }
    }

    /// How many answers are made and not sent.
    fn holding(&self) -> usize {
        self.there().holding
    }

    /// The params of each call of `method` so far.
    fn asked(&self, method: &str) -> Vec<Value> {
        self.there()
            .calls
            .iter()
            .filter(|(called, _)| called == method)
            .map(|(_, params)| params.clone())
            .collect()
    }

    fn last(&self, method: &str) -> Value {
        self.asked(method).pop().unwrap_or_default()
    }

    /// A client of it, on the app's network runtime.
    fn client(&self) -> Arc<ritornel_client::Client> {
        let (send, mut calls) = mpsc::channel::<String>(64);
        let (answers, receive) = mpsc::channel(64);
        let _runtime = crate::net::rt().enter();
        let client = Arc::new(ritornel_client::Client::over_memory(send, receive));
        let fake = self.clone();
        crate::net::rt().spawn(async move {
            while let Some(text) = calls.recv().await {
                let Ok(Frame::Request(request)) = Frame::decode(&text) else {
                    continue;
                };
                fake.unanswered.fetch_add(1, Ordering::SeqCst);
                let params = request.params.clone().unwrap_or_default();
                fake.there().calls.push((request.method.clone(), params));
                let (fake, answers) = (fake.clone(), answers.clone());
                // Each on its own, so that one held lets the others by.
                crate::net::rt().spawn(async move {
                    while fake.there().held.contains(&request.method) {
                        // sleep: the answer is held until the test lets it go.
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    let outcome = fake.answer(&request);
                    fake.there().holding += 1;
                    while fake.there().answered.contains(&request.method) {
                        // sleep: the answer is held until the test lets it go.
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    fake.there().holding -= 1;
                    let frame = Frame::Response(Response {
                        id: Some(request.id),
                        outcome,
                    });
                    let _ = answers.send(frame.encode()).await;
                    fake.unanswered.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        client
    }

    fn answer(&self, request: &Request) -> Result<Value, RpcError> {
        let there = self.there();
        if let Some(refused) = there.refused.get(&request.method) {
            return Err(refused.clone());
        }
        let params = request.params.clone().unwrap_or_default();
        let device = there
            .devices
            .iter()
            .find(|device| json!(device.device.device_id) == params["deviceId"]);
        let none = || refusal(ErrorCode::NotFound, "");
        let receipt = json!({ "commandId": id(9), "status": "done" });
        let with = |mut value: Value| {
            if let (Some(into), Some(from)) = (value.as_object_mut(), receipt.as_object()) {
                into.extend(from.clone());
            }
            value
        };
        let page = |rows: Vec<Value>, name: &str| {
            let offset = params["offset"].as_u64().unwrap_or(0);
            let limit = params["limit"].as_u64().unwrap_or(0);
            let total = rows.len();
            let rows: Vec<Value> = rows
                .into_iter()
                .skip(usize::try_from(offset).unwrap_or(0))
                .take(usize::try_from(limit).unwrap_or(0))
                .collect();
            json!({ "total": total, "offset": offset, name: rows })
        };
        Ok(match request.method.as_str() {
            "devices.list" => {
                let devices: Vec<&SyncDevice> =
                    there.devices.iter().map(|one| &one.device).collect();
                json!({ "devices": devices })
            }
            "devices.get" => json!(device.ok_or_else(none)?),
            "devices.formats" => json!({ "formats": there.formats }),
            "devices.plays" => page(there.plays.clone(), "plays"),
            "devices.unmanaged" => page(there.unmanaged.clone(), "files"),
            "devices.actions" => {
                let device = device.ok_or_else(none)?;
                let rows = match params["planRevision"].as_u64() {
                    Some(asked) => {
                        let now = device.plan.as_ref().map(|plan| plan.plan_revision);
                        if now != Some(asked) {
                            return Err(refusal(ErrorCode::PlanStale, ""));
                        }
                        &there.rows
                    }
                    None => &there.run_rows,
                };
                let group = params["groupBy"] != "track" && params["parentId"].is_null();
                let rows: Vec<&SyncDeviceTrackRow> = rows
                    .iter()
                    .filter(|row| params["kind"].is_null() || json!(row.kind) == params["kind"])
                    .filter(|row| params["state"].is_null() || json!(row.state) == params["state"])
                    .collect();
                if group && !rows.is_empty() {
                    let bytes: u64 = rows.iter().map(|row| row.bytes).sum();
                    page(
                        vec![json!({
                            "row": "group", "groupId": "album:one", "title": "Invented Album",
                            "artist": "Invented Artist", "tracks": rows.len(), "albumTracks": 12,
                            "bytes": bytes, "bytesDone": 0, "state": "waiting",
                        })],
                        "rows",
                    )
                } else {
                    let rows = rows
                        .into_iter()
                        .map(|row| json!(SyncDeviceRow::Track(Box::new(row.clone()))))
                        .collect();
                    page(rows, "rows")
                }
            }
            "devices.set" | "devices.resolve" => {
                with(json!({ "device": device.ok_or_else(none)?.device }))
            }
            "devices.addFolder" => with(json!({
                "device": there.devices.last().ok_or_else(none)?.device,
            })),
            "devices.sync" => {
                device.ok_or_else(none)?;
                with(json!({
                    "runId": id(4),
                    "job": {
                        "jobId": id(104), "kind": "device_sync", "state": "queued", "done": 0,
                        "bytes": 0, "failed": 0, "skipped": 0, "createdAt": NOW,
                    },
                }))
            }
            "devices.eject" | "devices.forget" => {
                device.ok_or_else(none)?;
                with(json!({}))
            }
            "list.open" => json!({
                "view": "v", "total": 0, "libraryRevision": 1, "offset": 0, "rows": [],
            }),
            "list.close" => json!({ "closed": true }),
            _ => return Err(refusal(ErrorCode::Unsupported, "")),
        })
    }
}

// -------------------------------------------------------------- the window

/// The page in a window, over a session with `fake`.
struct Open<'a> {
    fake: Fake,
    link: Entity<Link>,
    devices: Entity<Devices>,
    page: Entity<DevicesPage>,
    /// What the window has said, in order: what it says now goes after a
    /// moment of the test's clock, which waiting for an answer may pass.
    said: Rc<RefCell<Vec<String>>>,
    /// The session's events, kept so that it lasts.
    events: mpsc::UnboundedSender<Event>,
    cx: &'a mut VisualTestContext,
}

fn hub(fake: &Fake) -> Net {
    Net::test_session(fake.client(), ServerRole::Hub).with_devices()
}

fn open<'a>(fake: Fake, net: Net, cx: &'a mut TestAppContext) -> Open<'a> {
    // The answers come on the app's own network runtime, as they do when it
    // runs: from another thread. The clock stays the test's.
    cx.executor().allow_parking();
    let net = Arc::new(net);
    let (send, events) = mpsc::unbounded_channel();
    let link = cx.update(crate::link::unlinked);
    let notices = cx.new(|_| Notices::default());
    let said = Rc::new(RefCell::new(Vec::<String>::new()));
    let keep = Rc::clone(&said);
    cx.update(|cx| {
        cx.observe(&notices, move |notices, cx| {
            let notices = notices.read(cx);
            keep.borrow_mut()
                .extend(notices.shown().map(|notice| notice.text.to_string()));
        })
        .detach();
    });
    let devices = cx.new(|cx| Devices::new(&link, notices.clone(), cx));
    let (page, cx) = cx.add_window_view(|_, cx| {
        let home = cx.focus_handle();
        DevicesPage::new(devices.clone(), home, cx)
    });
    cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(1400.)));
    link.update(cx, |link, cx| link.connect(net, events, cx));
    let mut open = Open {
        fake,
        link,
        devices,
        page,
        said,
        events: send,
        cx,
    };
    open.settle();
    open
}

impl Open<'_> {
    /// Runs the window until every call the server has had is answered and
    /// taken in, whatever waits being let run out.
    fn settle(&mut self) {
        let began = Instant::now();
        let mut quiet = 0;
        while quiet < 4 {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the page never settled"
            );
            self.cx.run_until_parked();
            self.cx
                .executor()
                .advance_clock(super::model::PAGE_SPACING_FOR_TESTS);
            self.cx.run_until_parked();
            let held = {
                let there = self.fake.there();
                !there.held.is_empty() || !there.answered.is_empty()
            };
            let waits = self.fake.unanswered.load(Ordering::SeqCst) > 0 && !held;
            let reading = self
                .devices
                .read_with(self.cx, |devices, _| devices.waits());
            if waits || (reading && !held) {
                quiet = 0;
            } else {
                quiet += 1;
            }
            std::thread::yield_now();
        }
        assert!(self.cx.refresh().is_ok());
    }

    /// Runs the window until `done`, while an answer is held.
    fn until(&mut self, done: impl Fn(&Fake) -> bool) {
        let began = Instant::now();
        while !done(&self.fake) {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the server was never asked"
            );
            self.cx.run_until_parked();
            std::thread::yield_now();
        }
    }

    fn heard(&mut self, n: u8, changed: &[SyncDeviceChange], run: Option<SyncDeviceRun>) {
        let event = SyncDevicesEvent {
            device_id: id(n),
            device_revision: 2,
            changed: changed.to_vec(),
            run,
        };
        self.link.update(self.cx, |_, cx| {
            cx.emit(crate::link::LinkEvent::Server(Event::Devices(Box::new(
                event,
            ))));
        });
    }

    /// Lets the answer of `devices.get` that is held be taken in, and stops
    /// before the read made after it is answered.
    fn take_held_read(&mut self) {
        let before = self.fake.asked("devices.get").len();
        self.fake.hold("devices.get", true);
        self.fake.hold_answered("devices.get", false);
        let began = Instant::now();
        while self.fake.asked("devices.get").len() == before {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the device was never read again"
            );
            self.cx.run_until_parked();
            self.cx
                .executor()
                .advance_clock(super::model::PAGE_SPACING_FOR_TESTS);
            std::thread::yield_now();
        }
        self.cx.run_until_parked();
    }

    /// Chooses a device and waits until it is read, though answers of others
    /// are held.
    fn choose(&mut self, n: u8) {
        self.devices
            .update(self.cx, |devices, cx| devices.choose(id(n), cx));
        let began = Instant::now();
        while self.look(|devices| {
            devices
                .open
                .as_ref()
                .is_none_or(|open| open.detail.is_none())
        }) {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "the device was never read"
            );
            self.cx.run_until_parked();
            std::thread::yield_now();
        }
    }

    /// The same, as it was said at `revision`.
    fn heard_at(&mut self, n: u8, revision: u64, run: Option<SyncDeviceRun>) {
        let event = SyncDevicesEvent {
            device_id: id(n),
            device_revision: revision,
            changed: vec![SyncDeviceChange::State],
            run,
        };
        self.devices
            .update(self.cx, |devices, cx| devices.heard(&event, cx));
    }

    /// The session ends, and another begins with the same server.
    fn reconnect(&mut self) {
        let (send, events) = mpsc::unbounded_channel();
        let net = Arc::new(hub(&self.fake));
        self.link.update(self.cx, |_, cx| {
            cx.emit(crate::link::LinkEvent::Away);
        });
        self.link
            .update(self.cx, |link, cx| link.connect(net, events, cx));
        self.events = send;
    }

    fn run(&self) -> Option<SyncDeviceRun> {
        self.look(|devices| devices.open.as_ref()?.detail.as_ref()?.run.clone())
    }

    fn act<R>(&mut self, act: impl FnOnce(&mut Devices, &mut gpui::Context<Devices>) -> R) -> R {
        let did = self.devices.update(self.cx, act);
        self.settle();
        did
    }

    fn look<R>(&self, look: impl FnOnce(&Devices) -> R) -> R {
        self.devices
            .read_with(&*self.cx, |devices, _| look(devices))
    }

    fn drawn(&mut self, selector: &'static str) -> bool {
        self.cx.debug_bounds(selector).is_some()
    }

    fn click(&mut self, selector: &'static str) {
        let bounds = self.cx.debug_bounds(selector);
        assert!(bounds.is_some(), "{selector} is drawn");
        if let Some(bounds) = bounds {
            self.cx.simulate_click(bounds.center(), Modifiers::none());
        }
        self.settle();
    }

    /// The last thing the window said.
    fn said(&self) -> Option<String> {
        self.said.borrow().last().cloned()
    }

    fn chosen(&self) -> Option<Id> {
        self.look(|devices| devices.open.as_ref().map(|open| open.id))
    }
}

// --------------------------------------------------------------- the tests

#[gpui::test]
fn the_first_device_is_opened_and_events_read_again_what_they_name(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![folder(2, "A Folder"), player(1, "Z Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // Players lead the column, whatever they are called.
    assert_eq!(open.chosen(), Some(id(1)));
    assert!(open.drawn("device-Z Player") && open.drawn("device-A Folder"));
    let read = open.fake.asked("devices.get").len();

    // Another's event reads the list, and nothing of the one on screen.
    let lists = open.fake.asked("devices.list").len();
    open.fake
        .change(2, |device| device.device.to_copy_bytes = Some(0));
    open.heard(2, &[SyncDeviceChange::State], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.get").len(), read);
    assert!(open.fake.asked("devices.list").len() > lists);

    // Many of its own at once are read in at most two goes: the one under
    // way, and one more for what came meanwhile.
    open.fake
        .change(1, |device| device.device.name = "Renamed".to_owned());
    for _ in 0..12 {
        open.heard(1, &[SyncDeviceChange::State], None);
    }
    open.settle();
    assert!(open.fake.asked("devices.get").len() <= read + 2);
    assert!(open.drawn("device-Renamed"));
}

#[gpui::test]
fn an_answer_for_a_device_no_longer_chosen_is_never_shown(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "First"), player(2, "Second")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.fake.hold("devices.get", true);
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    // Chosen while the first's read is under way.
    open.act(|devices, cx| devices.choose(id(2), cx));
    assert_eq!(open.chosen(), Some(id(2)));
    assert!(open.look(|devices| {
        devices
            .open
            .as_ref()
            .is_some_and(|open| open.detail.is_none())
    }));
    open.fake.hold("devices.get", false);
    open.settle();
    let name = open.look(|devices| {
        devices
            .open
            .as_ref()
            .and_then(|open| open.detail.as_ref())
            .map(|detail| detail.device.name.clone())
    });
    assert_eq!(name.as_deref(), Some("Second"));
}

#[gpui::test]
fn a_read_that_fails_says_so_and_keeps_what_was_read(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player"), player(2, "Second")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(!open.drawn("notice"));
    for method in ["devices.list", "devices.get", "devices.actions"] {
        open.fake
            .refuse(method, Some(refusal(ErrorCode::Internal, "")));
    }
    open.heard(1, &[SyncDeviceChange::Actions], None);
    open.settle();
    assert!(open.drawn("notice"), "a failure is said");
    assert!(open.drawn("device-Player") && open.drawn("device-Second"));
    let (listed, kept) = open.look(|devices| {
        let open = devices.open.as_ref();
        (
            devices.list.as_ref().map(Vec::len),
            open.is_some_and(|open| open.detail.is_some() && open.problem.is_some()),
        )
    });
    assert_eq!((listed, kept), (Some(2), true));

    for method in ["devices.list", "devices.get", "devices.actions"] {
        open.fake.refuse(method, None);
    }
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert!(!open.drawn("notice"), "and no more once it is read");
}

#[gpui::test]
fn a_device_that_cannot_be_read_shows_no_figures_of_its_own(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.refuse("devices.get", Some(refusal(ErrorCode::Internal, "")));
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("notice"));
    assert!(!open.drawn("figure-copy") && !open.drawn("device-main"));
    open.fake.refuse("devices.get", None);
    open.click("try-again");
    assert!(open.drawn("figure-copy") && !open.drawn("notice"));
}

#[gpui::test]
fn actions_that_cannot_be_listed_are_said_not_to_be_none(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.refuse("devices.actions", Some(refusal(ErrorCode::Internal, "")));
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("notice") && !open.drawn("nothing-to-do"));
    open.fake.refuse("devices.actions", None);
    open.click("try-again");
    assert!(!open.drawn("notice") && open.drawn("nothing-to-do"));
}

#[gpui::test]
fn with_one_device_there_is_no_column_and_with_none_the_page_says_what_to_do(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(!open.drawn("device-column") && open.drawn("device-name"));
    open.fake.there().devices.clear();
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert_eq!(open.chosen(), None);
    assert!(open.drawn("blank-button"), "a folder can be added");
}

#[gpui::test]
fn a_new_device_opens_on_music_and_is_set_up_by_its_first_sync(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![new(player(1, "New"))]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert_eq!(
        open.look(|devices| devices.open.as_ref().map(super::model::Open::view)),
        Some(View::Music)
    );
    open.click("device-main");
    let asked = open.fake.last("devices.sync");
    assert_eq!(asked["adopt"], json!(true));
    assert_eq!(asked["planRevision"], json!(7));
    assert_eq!(asked["acceptCut"], json!(false));
    assert_eq!(asked["skipRetags"], json!(false));
    // What goes on is then on the Sync view.
    assert_eq!(
        open.look(|devices| devices.open.as_ref().map(super::model::Open::view)),
        Some(View::Sync)
    );
}

#[gpui::test]
fn a_device_set_up_is_synced_without_being_adopted_and_one_whose_record_is_behind_with(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("device-main");
    assert_eq!(open.fake.last("devices.sync")["adopt"], json!(false));

    for reason in ["record_behind", "storage_changed", "another_devices"] {
        open.fake.change(1, |device| {
            if let Some(plan) = &mut device.plan {
                plan.needs_you = vec![SyncDeviceAttentionReason {
                    reason: reason.to_owned(),
                    since_ms: None,
                }];
            }
        });
        open.heard(1, &[SyncDeviceChange::Plan], None);
        open.settle();
        open.click("device-main");
        assert_eq!(
            open.fake.last("devices.sync")["adopt"],
            json!(true),
            "{reason}"
        );
    }
}

#[gpui::test]
fn a_plan_that_went_stale_is_read_again_and_synced_when_the_person_says(cx: &mut TestAppContext) {
    for device in [player(1, "Player"), folder(1, "Folder")] {
        let fake = Fake::with(vec![device]);
        let net = hub(&fake);
        let mut open = open(fake, net, cx);
        // It moves under the person.
        open.fake.change(1, |device| {
            if let Some(plan) = &mut device.plan {
                plan.plan_revision = 8;
                plan.figures.to_copy_bytes = 5_000_000_000;
            }
        });
        open.fake
            .refuse("devices.sync", Some(refusal(ErrorCode::PlanStale, "")));
        open.click("device-main");
        // Said quietly, in no box and no toast, and the new plan is shown.
        assert!(open.drawn("plan-changed") && !open.drawn("notice"));
        assert_eq!(open.said(), None);
        let shown = open.look(|devices| {
            devices
                .open
                .as_ref()
                .and_then(|open| open.detail.as_ref()?.plan.as_ref())
                .map(|plan| (plan.plan_revision, plan.figures.to_copy_bytes))
        });
        assert_eq!(shown, Some((8, 5_000_000_000)));
        assert_eq!(open.fake.asked("devices.sync").len(), 1, "not by itself");

        open.fake.refuse("devices.sync", None);
        open.click("device-main");
        assert_eq!(open.fake.last("devices.sync")["planRevision"], json!(8));
        assert!(!open.drawn("plan-changed"));
    }
}

#[gpui::test]
fn a_run_that_ended_as_the_plan_had_changed_is_not_said_to_have_failed(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.device.last_sync = Some(read!(json!({ "at": NOW, "outcome": "failed" })));
    device.run = Some(read!(ended(4, "failed", 0, 0)));
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("plan-changed") && !open.drawn("notice"));
    // And the next sync can be asked for at once.
    open.click("device-main");
    assert_eq!(open.fake.asked("devices.sync").len(), 1);

    // One that failed asks for attention, and is said to have.
    open.fake.change(1, |device| {
        asks(device, SyncDeviceAttentionLevel::Failed, &["sync_failed"]);
    });
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert!(!open.drawn("plan-changed") && open.drawn("attention-sync_failed"));
}

#[gpui::test]
fn rows_of_a_plan_that_moved_are_read_of_the_new_one_without_a_failure(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![track(1, SyncDeviceActionKind::Add)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.fake.change(1, |device| {
        if let Some(plan) = &mut device.plan {
            plan.plan_revision = 9;
        }
    });
    // The rows are asked for of the plan shown, which is gone.
    open.act(|devices, cx| devices.group(SyncDeviceGroupBy::Track, cx));
    let (whose, problem) = open.look(|devices| {
        let open = devices.open.as_ref();
        (
            open.and_then(|open| open.rows.as_ref())
                .map(|rows| rows.whose),
            open.is_some_and(|open| open.rows_problem.is_some()),
        )
    });
    assert_eq!((whose, problem), (Some(Whose::Plan(9)), false));

    // One the server has no rows of at all is not asked for over and over.
    open.fake
        .refuse("devices.actions", Some(refusal(ErrorCode::PlanStale, "")));
    let before = open.fake.asked("devices.actions").len();
    open.act(|devices, cx| devices.group(SyncDeviceGroupBy::Artist, cx));
    assert!(open.fake.asked("devices.actions").len() <= before + 2);
}

#[gpui::test]
fn a_run_shows_its_steps_stops_and_takes_the_rows_once_it_has_settled_on_them(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![track(1, SyncDeviceActionKind::Add)];
    fake.there().run_rows = vec![track(2, SyncDeviceActionKind::Add)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let begin = |open: &mut Open, copying| {
        open.fake.change(1, |device| {
            device.run = Some(running(4, copying));
            device.device.activity = SyncDeviceActivity::Syncing;
        });
        open.heard(
            1,
            &[SyncDeviceChange::State, SyncDeviceChange::Actions],
            Some(running(4, copying)),
        );
    };
    begin(&mut open, false);
    open.settle();
    assert!(open.drawn("run-progress"));
    let whose = |open: &Open| {
        open.look(|devices| {
            devices
                .open
                .as_ref()
                .and_then(|open| open.rows.as_ref())
                .map(|rows| rows.whose)
        })
    };
    assert_eq!(whose(&open), Some(Whose::Plan(7)), "the plan's until then");
    begin(&mut open, true);
    open.settle();
    assert_eq!(whose(&open), Some(Whose::Run(id(4))));

    open.click("device-main");
    assert_eq!(open.fake.last("jobs.cancel")["jobId"], json!(id(104)));
}

#[gpui::test]
fn a_runs_progress_is_taken_from_its_event_without_a_read(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.fake.hold("devices.get", true);
    open.heard(1, &[SyncDeviceChange::State], Some(running(4, true)));
    open.cx.run_until_parked();
    let done = open.look(|devices| {
        devices
            .open
            .as_ref()
            .and_then(super::model::Open::running)
            .map(|run| run.actions_done)
    });
    assert_eq!(done, Some(3));
    open.fake.hold("devices.get", false);
    open.settle();
}

#[gpui::test]
fn a_sync_that_failed_in_part_says_how_many_and_lists_why_for_each(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.device.last_sync = Some(read!(json!({ "at": NOW, "outcome": "failed_in_part" })));
    device.run = Some(read!(ended(4, "failed_in_part", 45, 47)));
    asks(
        &mut device,
        SyncDeviceAttentionLevel::Failed,
        &["sync_failed_in_part"],
    );
    let fake = Fake::with(vec![device]);
    fake.there().run_rows = vec![
        track(1, SyncDeviceActionKind::Add),
        failed(2, "no_space"),
        failed(3, "digest_mismatch"),
    ];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let left = open.look(|devices| devices.open.as_ref().and_then(|open| open.left));
    assert_eq!(left.map(|left| (left.failed, left.in_doubt)), Some((2, 0)));
    assert!(open.drawn("attention-sync_failed_in_part"));
    assert!(open.drawn("filter-Failed") && !open.drawn("filter-To be checked"));

    open.click("way-out-sync_failed_in_part");
    assert!(open.drawn("row-error"));
    let rows = open.look(|devices| {
        let open = devices.open.as_ref()?;
        let rows = open.rows.as_ref()?;
        Some((open.shown, rows.whose, rows.total))
    });
    assert_eq!(
        rows,
        Some((
            Shown::State(SyncDeviceActionState::Failed),
            Whose::Run(id(4)),
            2
        ))
    );
    // Its count is not asked for again while it is the same run.
    let before = open.fake.asked("devices.actions").len();
    open.heard(1, &[SyncDeviceChange::Settings], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.actions").len(), before);

    // A run that does everything leaves nothing to look through.
    open.fake.change(1, |device| {
        device.device.last_sync = Some(read!(json!({ "at": NOW, "outcome": "complete" })));
        device.run = Some(read!(ended(5, "complete", 2, 2)));
        asks(device, SyncDeviceAttentionLevel::None, &[]);
    });
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert!(!open.drawn("filter-Failed"));
    assert_eq!(
        open.look(|devices| devices.open.as_ref().map(|open| open.shown)),
        Some(Shown::All)
    );
}

#[gpui::test]
fn formats_are_read_only_as_their_menu_opens(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.show(View::Music, cx));
    open.heard(1, &[SyncDeviceChange::Settings], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.formats").len(), 0);
    open.fake.hold("devices.formats", true);
    open.click("device-format");
    assert!(open.look(|devices| {
        devices
            .open
            .as_ref()
            .is_some_and(super::model::Open::formats_reading)
    }));
    // A second click, while they are read, asks for nothing more.
    open.click("device-format");
    open.fake.hold("devices.formats", false);
    open.settle();
    assert_eq!(open.fake.asked("devices.formats").len(), 1);
    assert!(!open.look(|devices| {
        devices
            .open
            .as_ref()
            .is_some_and(super::model::Open::formats_reading)
    }));

    // They are read afresh each time, and one that fails says so.
    open.fake
        .refuse("devices.formats", Some(refusal(ErrorCode::Internal, "")));
    open.click("device-format");
    assert_eq!(open.fake.asked("devices.formats").len(), 2);
    assert!(open.said().is_some());
}

fn offer(lossless: SyncDeviceLossless, fits: bool) -> SyncDeviceFormatOffer {
    offer_of(format(lossless, SyncDeviceHiRes::Cd), fits)
}

fn offer_of(format: SyncDeviceFormat, fits: bool) -> SyncDeviceFormatOffer {
    SyncDeviceFormatOffer {
        format,
        encoder: None,
        estimated_bytes: 40_000_000_000,
        fits,
        over_bytes: (!fits).then_some(8_000_000_000),
        estimated_ms: 1,
    }
}

fn format(lossless: SyncDeviceLossless, hi_res: SyncDeviceHiRes) -> SyncDeviceFormat {
    SyncDeviceFormat {
        lossless,
        hi_res,
        lossy: SyncDeviceLossy::AsIs,
    }
}

const V0: SyncDeviceLossless = SyncDeviceLossless::Encode {
    target: Target::Mp3 { mode: Mp3::V0 },
};

#[test]
fn a_format_that_does_not_fit_is_listed_and_cannot_be_chosen_unless_none_does() {
    let some = super::music::offered(
        &[offer(SyncDeviceLossless::AsIs, false), offer(V0, true)],
        None,
    );
    assert_eq!(
        some,
        [
            (
                "Lossless, up to 16-bit 44.1 kHz · 40 GB, 8 GB too much".to_owned(),
                false,
                false
            ),
            ("MP3 V0 · 40 GB".to_owned(), true, false),
        ]
    );
    let none = super::music::offered(
        &[offer(SyncDeviceLossless::AsIs, false), offer(V0, false)],
        None,
    );
    assert!(none.iter().all(|(_, enabled, _)| *enabled));
}

#[test]
fn both_ways_of_sending_lossless_as_it_is_are_told_apart_and_one_of_them_is_checked() {
    use SyncDeviceHiRes::{AsIs, Cd};
    let mut offers =
        [AsIs, Cd].map(|hi_res| offer_of(format(SyncDeviceLossless::AsIs, hi_res), true));
    let names = |offers: &[SyncDeviceFormatOffer], now| {
        super::music::offered(offers, Some(&now))
            .into_iter()
            .map(|(text, _, checked)| (text, checked))
            .collect::<Vec<_>>()
    };
    for (now, checked) in [(AsIs, [true, false]), (Cd, [false, true])] {
        let listed = names(&offers, format(SyncDeviceLossless::AsIs, now));
        assert_eq!(
            listed,
            [
                ("Lossless, as it is · 40 GB".to_owned(), checked[0]),
                (
                    "Lossless, up to 16-bit 44.1 kHz · 40 GB".to_owned(),
                    checked[1]
                ),
            ]
        );
    }
    // What is done above a CD's quality is no part of an encode.
    offers[0] = offer_of(format(V0, AsIs), true);
    let listed = names(&offers, format(V0, Cd));
    assert_eq!(
        listed
            .iter()
            .map(|(_, checked)| *checked)
            .collect::<Vec<_>>(),
        [true, false]
    );
}

#[gpui::test]
fn a_choice_on_a_conflict_names_the_file_that_was_shown_and_one_for_all_names_none(
    cx: &mut TestAppContext,
) {
    let mut device = player(1, "Player");
    if let Some(plan) = &mut device.plan {
        plan.counts.conflict.tracks = 2;
    }
    asks(
        &mut device,
        SyncDeviceAttentionLevel::NeedsYou,
        &["conflict"],
    );
    let fake = Fake::with(vec![device]);
    fake.there().rows = vec![conflict(1), conflict(2)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("way-out-conflict");
    let name: &'static str = Box::leak(format!("choose-device-{}", id(2)).into_boxed_str());
    open.click(name);
    let asked = open.fake.last("devices.resolve");
    assert_eq!(asked["planRevision"], json!(7));
    assert_eq!(
        asked["choices"],
        json!([{ "actionId": id(2), "signature": "signature 2", "choice": "keep_device" }])
    );
    assert!(asked["all"].is_null());

    open.click("all-skip");
    let asked = open.fake.last("devices.resolve");
    assert_eq!(
        (asked["all"].clone(), asked["choices"].clone()),
        (json!("skip"), json!([]))
    );

    // The plan the rows are of is the one it is made on, though the device
    // has meanwhile been read at another whose rows are still to come.
    open.fake.change(1, |device| {
        if let Some(plan) = &mut device.plan {
            plan.plan_revision = 8;
        }
    });
    open.fake.hold("devices.actions", true);
    open.heard(1, &[SyncDeviceChange::Plan], None);
    open.settle();
    open.fake
        .refuse("devices.resolve", Some(refusal(ErrorCode::PlanStale, "")));
    open.act(|devices, cx| devices.resolve(None, SyncDeviceChoice::KeepLibrary, cx));
    open.fake.hold("devices.actions", false);
    open.settle();
    assert_eq!(open.fake.last("devices.resolve")["planRevision"], json!(7));
    assert!(open.drawn("plan-changed"));
    assert_eq!(open.said(), None);
}

#[test]
fn a_file_the_library_no_longer_has_is_kept_or_removed_and_never_replaced() {
    let mut conflict = conflict(1).conflict;
    if let Some(conflict) = &mut conflict {
        conflict.library = None;
    }
    let choices = conflict.as_ref().map(super::sync::choices);
    assert_eq!(
        choices.map(|choices| choices.map(|(_, text)| text)),
        Some(["Remove it", "Keep the device’s", "Skip"])
    );
}

#[gpui::test]
fn retags_can_be_left_for_another_day_and_the_figures_say_what_that_saves(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("skip-retags");
    open.click("device-main");
    assert_eq!(open.fake.last("devices.sync")["skipRetags"], json!(true));

    // With none there is nothing to skip.
    open.fake.change(1, |device| {
        if let Some(plan) = &mut device.plan {
            plan.counts.replace = Default::default();
        }
    });
    open.heard(1, &[SyncDeviceChange::Plan], None);
    open.settle();
    assert!(!open.drawn("skip-retags"));
}

#[gpui::test]
fn what_does_not_fit_is_synced_only_once_the_cut_is_agreed_to(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    if let Some(plan) = &mut device.plan {
        plan.fits = false;
        plan.cut = SyncDeviceAmount {
            albums: 12,
            tracks: 140,
            bytes: 8_000_000_000,
        };
    }
    if let Some(room) = &mut device.room {
        room.over_bytes = Some(8_000_000_000);
    }
    asks(
        &mut device,
        SyncDeviceAttentionLevel::NeedsYou,
        &["does_not_fit"],
    );
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("device-main");
    assert_eq!(open.fake.asked("devices.sync").len(), 0, "it asks first");
    open.click("cut-music");
    assert_eq!(
        open.look(|devices| devices.open.as_ref().map(super::model::Open::view)),
        Some(View::Music)
    );
    open.click("cut-accept");
    let asked = open.fake.last("devices.sync");
    assert_eq!(
        (asked["acceptCut"].clone(), asked["adopt"].clone()),
        (json!(true), json!(false))
    );

    // One that fills by itself is synced as any other.
    open.fake.change(1, |device| {
        device.settings.when_full = SyncDeviceWhenFull::Fill;
        asks(device, SyncDeviceAttentionLevel::None, &[]);
    });
    open.heard(1, &[SyncDeviceChange::Settings], None);
    open.settle();
    assert!(!open.drawn("cut-accept"));
    open.click("device-main");
    assert_eq!(open.fake.asked("devices.sync").len(), 2);
}

#[gpui::test]
fn a_folder_is_added_for_what_it_is_for_and_is_opened(cx: &mut TestAppContext) {
    for (purpose, word, icon) in [
        (
            SyncDevicePurpose::CarStereo,
            "car_stereo",
            Some("car_stereo"),
        ),
        (SyncDevicePurpose::Phone, "phone", Some("phone")),
        (
            SyncDevicePurpose::OtherPlayer,
            "other_player",
            Some("player.other"),
        ),
        (SyncDevicePurpose::PlainCopy, "plain_copy", None),
    ] {
        let fake = Fake::with(vec![player(1, "Player"), new(folder(2, "Car"))]);
        let net = hub(&fake);
        let mut open = open(fake, net, cx);
        open.act(|devices, cx| {
            devices.add_folder("/Volumes/CARMUSIC".to_owned(), Some(purpose), cx);
        });
        let asked = open.fake.last("devices.addFolder");
        assert_eq!(asked["path"], json!("/Volumes/CARMUSIC"));
        assert_eq!(asked["name"], json!("CARMUSIC"));
        assert_eq!(asked["purpose"], json!(word));
        assert_eq!(open.chosen(), Some(id(2)));
        // It is drawn as what it is for.
        let set = open.fake.asked("devices.set");
        match icon {
            Some(icon) => assert_eq!(
                set.last().map(|set| set["iconKey"].clone()),
                Some(json!(icon))
            ),
            None => assert!(set.is_empty()),
        }
    }
}

#[gpui::test]
fn a_folder_bound_again_keeps_the_drawing_it_has(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![folder(2, "Car")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| {
        devices.add_folder(
            "/Volumes/CARMUSIC".to_owned(),
            Some(SyncDevicePurpose::CarStereo),
            cx,
        );
    });
    assert!(open.fake.asked("devices.set").is_empty());

    open.fake.refuse(
        "devices.addFolder",
        Some(refusal(ErrorCode::Conflict, "folder_taken")),
    );
    open.act(|devices, cx| devices.add_folder("/Volumes/OTHER".to_owned(), None, cx));
    assert_eq!(
        open.said().as_deref(),
        Some("Another device already uses that folder.")
    );
}

fn entries(open: &mut Open) -> Vec<(String, bool)> {
    fn said(entries: Vec<Option<crate::menu::Entry>>, into: &mut Vec<(String, bool)>) {
        for entry in entries.into_iter().flatten() {
            match entry {
                crate::menu::Entry::Separator => {}
                crate::menu::Entry::Action { text, enabled, .. } => into.push((text, enabled)),
                crate::menu::Entry::Sub { text, items } => {
                    into.push((text, true));
                    said(items, into);
                }
            }
        }
    }
    let page = open.page.clone();
    let mut all = Vec::new();
    page.update(open.cx, |page, cx| {
        said(page.add_entries(cx), &mut all);
        said(page.device_entries(cx), &mut all);
    });
    all
}

#[gpui::test]
fn a_satellite_adds_no_folder_and_a_session_that_may_not_changes_nothing(cx: &mut TestAppContext) {
    let devices = || Fake::with(vec![player(1, "Player"), player(2, "Other")]);
    let fake = devices();
    let net = hub(&fake);
    let mut on_hub = open(fake, net, cx);
    let offered = entries(&mut on_hub);
    for text in [
        "Add Folder",
        "For a Car Stereo…",
        "For a Phone…",
        "For Another Player…",
        "As a Plain Copy…",
        "Rename",
        "Ignore",
        "Forget…",
    ] {
        assert!(offered.iter().any(|(one, _)| one == text), "{text}");
    }

    let fake = devices();
    let net = Net::satellite(fake.client(), true).with_devices();
    let mut on_satellite = open(fake, net, cx);
    assert!(on_satellite.drawn("device-main"), "it is the hub's page");
    let offered = entries(&mut on_satellite);
    assert!(offered.iter().all(|(one, _)| one != "Add Folder"));
    on_satellite.act(|devices, cx| devices.add_folder("/Music".to_owned(), None, cx));
    assert!(on_satellite.fake.asked("devices.addFolder").is_empty());

    let fake = devices();
    let mut net = hub(&fake);
    net.changes_library = false;
    let mut reading = open(fake, net, cx);
    reading.click("device-main");
    reading.click("device-eject");
    assert!(reading.fake.asked("devices.sync").is_empty());
    assert!(reading.fake.asked("devices.eject").is_empty());
    assert!(
        entries(&mut reading)
            .iter()
            .filter(|(text, _)| ["Rename", "Ignore", "Forget…"].contains(&text.as_str()))
            .all(|(_, enabled)| !enabled)
    );
}

#[gpui::test]
fn a_server_that_syncs_no_devices_is_asked_nothing_and_offers_no_tab(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = Net::test_session(fake.client(), ServerRole::Unassigned);
    let mut open = open(fake, net, cx);
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert!(open.fake.there().calls.is_empty());
    assert_eq!(
        open.look(|devices| (devices.offered(), devices.badge())),
        (false, None)
    );
    // The page, if it is open, says so, and is ready to.
    let page = open.page.clone();
    let says = page.update(open.cx, |page, cx| {
        let devices = page.devices.clone();
        let devices = devices.read(cx);
        (
            page.ready(cx),
            page.blank(devices, cx).map(|blank| blank.title),
        )
    });
    assert_eq!(says, (true, Some("No devices here.".into())));
    // With no session, that is what is known of it still.
    open.link
        .update(open.cx, |_, cx| cx.emit(crate::link::LinkEvent::Away));
    open.settle();
    assert!(!open.look(Devices::offered));
    let client = open.fake.client();
    let again = Arc::new(Net::test_session(client, ServerRole::Unassigned));
    open.link.update(open.cx, |_, cx| {
        cx.emit(crate::link::LinkEvent::Connected(again));
    });

    // It becomes a hub: it is followed and read from then on.
    let client = open.fake.client();
    let hub = Arc::new(Net::test_session(client, ServerRole::Hub).with_devices());
    open.link.update(open.cx, |_, cx| {
        cx.emit(crate::link::LinkEvent::Restated(hub));
    });
    open.settle();
    assert!(open.look(Devices::offered));
    open.until(|fake| fake.asked("events.subscribe").len() == 1);
    assert!(open.drawn("device-name"));
}

#[gpui::test]
fn eject_is_there_for_what_can_be_taken_away_and_waits_for_what_is_being_done(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.fake.hold("devices.eject", true);
    open.click("device-eject");
    // It takes one command at a time.
    open.click("device-eject");
    open.click("device-main");
    open.fake.hold("devices.eject", false);
    open.settle();
    assert_eq!(open.fake.asked("devices.eject").len(), 1);
    assert!(open.fake.asked("devices.sync").is_empty());
    assert_eq!(open.said().as_deref(), Some("Player is safe to unplug"));

    open.fake.refuse(
        "devices.eject",
        Some(refusal(ErrorCode::Unavailable, "eject_failed")),
    );
    open.click("device-eject");
    assert_eq!(
        open.said().as_deref(),
        Some("It couldn’t be ejected, and isn’t safe to unplug.")
    );
}

#[test]
fn a_device_that_is_busy_or_away_is_not_ejected_and_one_always_here_never_is() {
    let mut device = player(1, "Player");
    assert_eq!(may_eject(&device, None), Some(true));
    assert_eq!(may_eject(&device, Some(Doing::Starting)), Some(false));
    device.run = Some(running(4, true));
    assert_eq!(may_eject(&device, None), Some(false));
    device.run = None;
    for activity in [
        SyncDeviceActivity::Reading,
        SyncDeviceActivity::Syncing,
        SyncDeviceActivity::Ejecting,
    ] {
        device.device.activity = activity;
        assert_eq!(may_eject(&device, None), Some(false), "{activity:?}");
    }
    device.device.activity = SyncDeviceActivity::Idle;
    device.device.connection.attached = false;
    assert_eq!(may_eject(&device, None), Some(false));
    assert_eq!(may_eject(&folder(1, "Folder"), None), None);
}

#[gpui::test]
fn a_folder_has_no_plays_and_no_eject_and_a_player_that_logs_nothing_says_so_in_red(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![folder(1, "Folder")]);
    let net = hub(&fake);
    let mut on_folder = open(fake, net, cx);
    assert!(on_folder.drawn("device-views-Sync") && on_folder.drawn("device-views-Music"));
    assert!(!on_folder.drawn("device-views-Plays") && !on_folder.drawn("device-eject"));
    // Asked for all the same, it is the Sync view that is shown.
    on_folder.act(|devices, cx| devices.show(View::Plays, cx));
    assert_eq!(
        on_folder.look(|devices| devices.open.as_ref().map(super::model::Open::view)),
        Some(View::Sync)
    );

    let mut device = player(1, "Player");
    if let Some(probe) = &mut device.probe {
        probe.logging = ritornel_contract::SyncDeviceLogging::Off;
    }
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut on_player = open(fake, net, cx);
    assert!(on_player.drawn("device-views-Plays"));
    assert!(!on_player.drawn("attention-logging_off"));
    on_player.click("device-views-Plays");
    assert!(on_player.drawn("attention-logging_off"));
    let tint = Status::Fail.tint().map(gpui::Hsla::from);
    let quads = on_player.cx.update(|window, cx| {
        window.draw(cx).clear(cx);
        window
            .rendered_scene()
            .quads
            .iter()
            .filter_map(|quad| quad.background.as_solid())
            .collect::<Vec<_>>()
    });
    assert!(tint.is_some_and(|tint| quads.contains(&tint)), "in red");
    // With its plays not wanted, none are lost.
    on_player
        .fake
        .change(1, |device| device.settings.read_plays = false);
    on_player.heard(1, &[SyncDeviceChange::Settings], None);
    on_player.settle();
    assert!(!on_player.drawn("attention-logging_off"));
}

#[gpui::test]
fn plays_are_read_as_their_view_opens_and_more_are_read_when_asked_for(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.device.connection.attached = false;
    device.device.connect_by_ms = Some(crate::away::now_ms() + 3 * DAY);
    let fake = Fake::with(vec![device]);
    fake.there().plays = (0..150)
        .map(|n| {
            json!({
                "title": format!("Invented Song {n}"), "atMs": NOW,
                "delivery": { "state": "accepted" },
            })
        })
        .collect();
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.fake.asked("devices.plays").is_empty());
    assert!(!open.drawn("connect-by"));
    open.click("device-views-Plays");
    assert!(open.drawn("connect-by") && open.drawn("play-row"));
    assert_eq!(open.fake.last("devices.plays")["limit"], json!(100));
    open.act(Devices::more_plays);
    let read = open.look(|devices| {
        let open = devices.open.as_ref()?;
        Some(open.plays.read.as_ref()?.1.len())
    });
    assert_eq!(read, Some(150));
    // New ones are read as they come.
    let before = open.fake.asked("devices.plays").len();
    open.heard(1, &[SyncDeviceChange::Plays], None);
    open.settle();
    assert!(open.fake.asked("devices.plays").len() > before);

    // A failure keeps those that were read.
    open.fake
        .refuse("devices.plays", Some(refusal(ErrorCode::Internal, "")));
    open.heard(1, &[SyncDeviceChange::Plays], None);
    open.settle();
    assert!(open.drawn("notice") && open.drawn("play-row"));
}

#[gpui::test]
fn files_already_on_it_are_listed_once_they_are_asked_for(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().unmanaged = vec![json!({ "path": "Podcasts/invented.mp3", "bytes": 9 })];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.show(View::Music, cx));
    assert!(open.fake.asked("devices.unmanaged").is_empty());
    open.click("review");
    assert!(open.drawn("unmanaged-file"));
    open.click("review");
    assert!(!open.drawn("unmanaged-file"));
}

#[gpui::test]
fn settings_are_shown_as_changed_and_sent_in_order_one_at_a_time(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("device-views-Plays");
    open.fake.hold("devices.set", true);
    open.click("scrobble-plays");
    open.click("read-plays");
    let shown = |open: &Open| {
        open.look(|devices| {
            devices
                .settings()
                .map(|settings| (settings.read_plays, settings.scrobble_plays))
        })
    };
    assert_eq!(shown(&open), Some((false, false)));
    open.until(|fake| !fake.asked("devices.set").is_empty());
    assert_eq!(open.fake.asked("devices.set").len(), 1, "one at a time");
    // A read of what it was before them takes nothing back.
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert_eq!(shown(&open), Some((false, false)));
    open.fake.change(1, |device| {
        device.settings.read_plays = false;
        device.settings.scrobble_plays = false;
    });
    open.fake.hold("devices.set", false);
    open.settle();
    let sent = open.fake.asked("devices.set");
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent.iter()
            .map(|one| (one["scrobblePlays"].clone(), one["readPlays"].clone()))
            .collect::<Vec<_>>(),
        [(json!(false), Value::Null), (Value::Null, json!(false))]
    );
    assert_eq!(shown(&open), Some((false, false)));

    // A change that is refused is taken back, and said.
    open.fake
        .refuse("devices.set", Some(refusal(ErrorCode::Invalid, "")));
    open.click("read-plays");
    assert_eq!(shown(&open), Some((false, false)));
    assert!(open.said().is_some());
}

fn spec(n: u8, role: SyncDeviceRole, is: Option<Predicate>) -> SyncDeviceSourceSpec {
    SyncDeviceSourceSpec {
        source_id: id(n),
        role,
        list: ListKind::Albums,
        query: Query {
            text: None,
            filter: is.map(|predicate| Filter {
                version: ritornel_contract::FILTER_VERSION,
                predicate,
            }),
            sort: None,
        },
        unit: SyncDeviceUnit::Albums,
        limit: None,
    }
}

#[gpui::test]
fn sources_are_edited_whole_and_one_made_elsewhere_goes_back_as_it_came(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    // A filter of another version, which this client cannot read.
    let mut foreign = spec(11, SyncDeviceRole::Rule, Some(Predicate::NoRecord));
    if let Some(filter) = &mut foreign.query.filter {
        filter.version = 99;
    }
    device.sources = [
        foreign.clone(),
        spec(
            12,
            SyncDeviceRole::Rule,
            Some(Predicate::AddedWithin { days: 30 }),
        ),
        spec(13, SyncDeviceRole::LeaveOut, None),
    ]
    .map(|spec| ritornel_contract::SyncDeviceSource {
        spec,
        amount: SyncDeviceAmount::default(),
        cut: SyncDeviceAmount::default(),
    })
    .to_vec();
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.show(View::Music, cx));
    open.fake.hold("devices.set", true);
    let up: &'static str = Box::leak(format!("up-{}", id(12)).into_boxed_str());
    open.click(up);
    // The second stands on the first, though it is not answered yet.
    let remove: &'static str = Box::leak(format!("remove-{}", id(13)).into_boxed_str());
    open.click(remove);
    open.fake.hold("devices.set", false);
    open.settle();
    let sent = open.fake.asked("devices.set");
    let ids = |set: &Value| -> Vec<Value> {
        set["sources"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|one| one["sourceId"].clone())
            .collect()
    };
    assert_eq!(
        sent.iter().map(ids).collect::<Vec<_>>(),
        [
            vec![json!(id(12)), json!(id(11)), json!(id(13))],
            vec![json!(id(12)), json!(id(11))],
        ]
    );
    assert_eq!(
        sent.last().map(|set| set["sources"][1].clone()),
        Some(json!(foreign))
    );
}

#[test]
fn a_source_moves_among_those_of_its_role_alone() {
    let mut sources = vec![
        spec(1, SyncDeviceRole::Rule, None),
        spec(2, SyncDeviceRole::LeaveOut, None),
        spec(3, SyncDeviceRole::Rule, None),
    ];
    let order = |sources: &[SyncDeviceSourceSpec]| {
        sources.iter().map(|one| one.source_id).collect::<Vec<_>>()
    };
    super::music::moved(&mut sources, id(1), false);
    assert_eq!(order(&sources), [id(3), id(2), id(1)]);
    // At the end of them there is nowhere further.
    super::music::moved(&mut sources, id(1), false);
    super::music::moved(&mut sources, id(2), true);
    assert_eq!(order(&sources), [id(3), id(2), id(1)]);
    super::music::moved(&mut sources, id(1), true);
    assert_eq!(order(&sources), [id(1), id(2), id(3)]);
}

#[gpui::test]
fn a_group_opens_to_its_tracks_and_a_filter_lists_one_kind(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![
        track(1, SyncDeviceActionKind::Add),
        track(2, SyncDeviceActionKind::Add),
        track(3, SyncDeviceActionKind::Remove),
    ];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.toggle_group("album:one", cx));
    let tracks = open.look(|devices| {
        let rows = devices.open.as_ref()?.rows.as_ref()?;
        Some(rows.groups.get("album:one")?.rows.len())
    });
    assert_eq!(tracks, Some(3));
    open.click("filter-Remove");
    let asked = open.fake.last("devices.actions");
    assert_eq!(
        (asked["kind"].clone(), asked["groupBy"].clone()),
        (json!("remove"), json!("album"))
    );
    open.act(|devices, cx| devices.group(SyncDeviceGroupBy::Source, cx));
    assert_eq!(
        open.fake.last("devices.actions")["groupBy"],
        json!("source")
    );
}

#[gpui::test]
fn a_device_is_renamed_where_its_name_is(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let page = open.page.clone();
    open.cx.update(|window, cx| {
        page.update(cx, |page, cx| page.rename(window, cx));
    });
    open.settle();
    assert!(open.drawn("device-field"));
    open.cx.simulate_input("Pocket");
    page.update(open.cx, DevicesPage::entered);
    open.settle();
    assert_eq!(open.fake.last("devices.set")["name"], json!("Pocket"));
    assert!(!open.drawn("device-field") && open.drawn("device-name"));
}

#[gpui::test]
fn a_device_is_forgotten_only_once_that_is_agreed_to(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "First"), player(2, "Second")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let page = open.page.clone();
    page.update(open.cx, DevicesPage::ask_to_forget);
    open.settle();
    open.click("forget-cancel");
    assert!(!open.drawn("forget"));
    assert!(open.fake.asked("devices.forget").is_empty());
    page.update(open.cx, DevicesPage::ask_to_forget);
    open.settle();
    open.act(|devices, cx| devices.rename("Pocket", cx));
    assert!(open.look(|devices| devices.keeps_changes(id(1))));
    // The server answers, and the device is gone from then.
    open.fake.hold_answered("devices.forget", true);
    open.click("forget-do");
    open.until(|fake| fake.holding() == 1);
    open.fake
        .there()
        .devices
        .retain(|device| device.device.device_id != id(1));
    open.fake.hold_answered("devices.forget", false);
    open.settle();
    assert_eq!(open.said().as_deref(), Some("First is forgotten"));
    assert_eq!(open.fake.last("devices.forget")["deviceId"], json!(id(1)));
    assert_eq!(open.chosen(), Some(id(2)));
    // What was being changed of it goes with it.
    assert!(!open.look(|devices| devices.keeps_changes(id(1))));
}

#[gpui::test]
fn an_ignored_device_offers_to_be_used_again(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.device.setup = SyncDeviceSetup::Ignored;
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("device-main");
    assert_eq!(open.fake.last("devices.set")["ignored"], json!(false));
    assert!(open.fake.asked("devices.sync").is_empty());
}

#[gpui::test]
fn a_page_behind_another_reads_only_the_list_until_it_is_shown_again(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let page = open.page.clone();
    page.update(open.cx, |page, cx| page.seen(false, cx));
    let (get, list) = (
        open.fake.asked("devices.get").len(),
        open.fake.asked("devices.list").len(),
    );
    open.fake.change(1, |device| {
        asks(device, SyncDeviceAttentionLevel::Failed, &["read_failed"]);
    });
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.get").len(), get);
    assert!(open.fake.asked("devices.list").len() > list);
    assert_eq!(open.look(Devices::badge), Some(Status::Fail));
    page.update(open.cx, |page, cx| page.seen(true, cx));
    open.settle();
    assert_eq!(open.fake.asked("devices.get").len(), get + 1);
    assert!(open.drawn("attention-read_failed"));
}

#[gpui::test]
fn the_page_keeps_to_a_narrow_window_and_draws_its_bar_of_room(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player"), folder(2, "Folder")]);
    fake.there().rows = vec![track(1, SyncDeviceActionKind::Add)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    for width in [860., 1100., 2000.] {
        open.cx
            .simulate_window_resize(open.cx.window_handle(), size(px(width), px(1200.)));
        open.settle();
        for selector in [
            "device-main",
            "device-eject",
            "device-more",
            "figure-time",
            "room-line",
        ] {
            let bounds = open.cx.debug_bounds(selector);
            assert!(
                bounds.is_some_and(|bounds| bounds.right() <= px(width - 30.)
                    && bounds.left() >= point(px(0.), px(0.)).x),
                "{selector} at {width}: {bounds:?}"
            );
        }
        let name = open.cx.debug_bounds("device-name");
        assert!(
            name.is_some_and(|name| name.size.width >= px(60.)),
            "{width}: {name:?}"
        );
    }
    assert!(open.drawn("room-kept") && open.drawn("room-adding") && open.drawn("room-left"));
}

#[gpui::test]
fn a_late_event_does_not_bring_back_a_run_that_has_ended(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.device.device_revision = 11;
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let state = |open: &Open| open.run().map(|run| (run.run_id, run.state));
    let ended = Some((id(3), SyncDeviceRunState::Ended));
    assert_eq!(state(&open), ended);
    // Of another run, and said before what was read.
    open.heard_at(1, 10, Some(running(4, true)));
    assert_eq!(state(&open), ended);
    // Of the run that ended, whatever it was said at.
    open.heard_at(1, 12, Some(running(3, true)));
    assert_eq!(state(&open), ended);
    // One that is newer is taken.
    open.heard_at(1, 12, Some(running(4, true)));
    assert_eq!(state(&open), Some((id(4), SyncDeviceRunState::Running)));
    // Not while the page is behind another, where nothing would end it.
    open.settle();
    let page = open.page.clone();
    page.update(open.cx, |page, cx| page.seen(false, cx));
    open.heard_at(1, 13, Some(running(5, true)));
    assert_ne!(open.run().map(|run| run.run_id), Some(id(5)));
}

#[gpui::test]
fn a_read_answered_before_an_event_does_not_take_its_run_back(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.run = Some(running(4, true));
    device.device.activity = SyncDeviceActivity::Syncing;
    device.device.device_revision = 10;
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let mut further = running(4, true);
    further.actions_done = 40;
    // The server answers with what it had, and then says more.
    open.fake.hold_answered("devices.get", true);
    open.devices
        .update(open.cx, |devices, cx| devices.read_detail(cx));
    open.until(|fake| fake.holding() == 1);
    open.fake.change(1, |device| {
        device.device.device_revision = 12;
        device.run = Some(further.clone());
    });
    open.heard_at(1, 12, Some(further.clone()));
    let done = |open: &Open| open.run().map(|run| run.actions_done);
    assert_eq!(done(&open), Some(40));
    open.take_held_read();
    assert_eq!(done(&open), Some(40));
    open.fake.hold("devices.get", false);
    open.settle();
    assert_eq!(done(&open), Some(40));
    // A server that still says less once it is asked again is believed,
    // rather than asked for ever.
    open.heard_at(1, 99, Some(running(4, true)));
    let gets = open.fake.asked("devices.get").len();
    open.act(|devices, cx| devices.read_detail(cx));
    assert!(open.fake.asked("devices.get").len() <= gets + 2);
    assert_eq!(done(&open), Some(40));

    // A new session counts from wherever its server does.
    open.fake.change(1, |device| {
        device.device.device_revision = 1;
        device.run = Some(running(5, true));
    });
    open.reconnect();
    open.settle();
    assert_eq!(open.run().map(|run| run.run_id), Some(id(5)));
    open.heard_at(1, 2, Some(running(6, true)));
    assert_eq!(open.run().map(|run| run.run_id), Some(id(6)));
}

#[gpui::test]
fn progress_alone_is_taken_from_its_events_and_nothing_is_read(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.run = Some(running(4, true));
    device.device.activity = SyncDeviceActivity::Syncing;
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let calls = open.fake.there().calls.len();
    let mut run = running(4, true);
    for done in 4..9 {
        run.actions_done = done;
        open.heard_at(1, 2 + done, Some(run.clone()));
        open.settle();
    }
    assert_eq!(open.run().map(|run| run.actions_done), Some(8));
    assert_eq!(open.fake.there().calls.len(), calls);
    // Another step, or its end, is read.
    run.state = SyncDeviceRunState::Stopping;
    open.fake.change(1, |device| {
        device.device.device_revision = 20;
        device.run = Some(run.clone());
    });
    open.heard_at(1, 20, Some(run.clone()));
    open.settle();
    assert_eq!(open.fake.asked("devices.get").len(), 2);
    open.heard_at(1, 21, None);
    open.settle();
    assert!(open.fake.asked("devices.get").len() >= 3);
    assert!(open.fake.asked("devices.list").len() >= 2);
}

#[gpui::test]
fn what_a_session_that_ended_was_asked_changes_nothing_of_the_next(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.fake.hold("devices.eject", true);
    open.click("device-eject");
    open.until(|fake| !fake.asked("devices.eject").is_empty());
    let old = open.look(|devices| devices.net().cloned());
    open.reconnect();
    open.settle();
    // The same is being asked through the new one as the old one's answers.
    open.click("device-eject");
    open.until(|fake| fake.asked("devices.eject").len() == 2);
    assert_eq!(open.look(Devices::doing), Some(Doing::Ejecting));
    open.devices.update(open.cx, |devices, cx| {
        assert!(
            old.as_ref()
                .is_some_and(|old| { devices.net().is_some_and(|now| !now.same_session(old)) })
        );
        cx.notify();
    });
    open.fake.hold("devices.eject", false);
    open.settle();
    assert_eq!(open.look(Devices::doing), None);
    // One answer was this session's, and is the one that was said.
    assert_eq!(open.said().as_deref(), Some("Player is safe to unplug"));

    // With nothing asked through it, the old one's answer is not heard.
    let fake = open.fake.clone();
    fake.refuse(
        "devices.eject",
        Some(refusal(ErrorCode::Unavailable, "eject_failed")),
    );
    fake.hold("devices.eject", true);
    open.click("device-eject");
    open.until(|fake| fake.asked("devices.eject").len() == 3);
    open.reconnect();
    open.said.borrow_mut().clear();
    fake.hold("devices.eject", false);
    open.settle();
    assert_eq!((open.said(), open.look(Devices::doing)), (None, None));
}

#[gpui::test]
fn each_devices_changes_go_on_in_order_whichever_is_chosen(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "First"), player(2, "Second")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let read = |on| {
        move |devices: &mut Devices, cx: &mut gpui::Context<Devices>| {
            devices.set(
                cx,
                |settings| settings.read_plays = on,
                |params| params.read_plays = Some(on),
            );
        }
    };
    open.fake.hold("devices.set", true);
    open.devices.update(open.cx, read(false));
    open.devices.update(open.cx, read(true));
    open.devices.update(open.cx, read(false));
    open.until(|fake| fake.asked("devices.set").len() == 1);
    // Away and back while the first is on its way: one is still sent at a
    // time, and those queued are not lost.
    open.choose(2);
    open.devices.update(open.cx, read(true));
    open.until(|fake| fake.asked("devices.set").len() == 2);
    open.choose(1);
    assert_eq!(
        open.look(|devices| devices.settings().map(|settings| settings.read_plays)),
        Some(false),
        "still shown as changed"
    );
    open.act(|devices, cx| devices.choose(id(2), cx));
    open.fake.hold("devices.set", false);
    open.settle();
    let sent: Vec<_> = open
        .fake
        .asked("devices.set")
        .into_iter()
        .map(|set| (set["deviceId"].clone(), set["readPlays"].clone()))
        .collect();
    let of = |n| {
        sent.iter()
            .filter(|(device, _)| *device == json!(id(n)))
            .map(|(_, on)| on.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(of(1), [json!(false), json!(true), json!(false)]);
    assert_eq!(of(2), [json!(true)]);
}

#[gpui::test]
fn a_read_begun_before_a_change_is_not_taken_for_what_came_of_it(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let shown = |open: &Open| {
        open.look(|devices| {
            let name = devices.open.as_ref()?.detail.as_ref()?;
            Some((
                devices.settings()?.scrobble_plays,
                devices.name(&name.device),
            ))
        })
    };
    // A read goes out, with what was there before.
    open.fake.hold_answered("devices.get", true);
    open.devices
        .update(open.cx, |devices, cx| devices.read_detail(cx));
    open.until(|fake| fake.holding() == 1);
    // A change is made and answered while it is on its way.
    open.devices.update(open.cx, |devices, cx| {
        devices.set(
            cx,
            |settings| settings.scrobble_plays = false,
            |params| params.scrobble_plays = Some(false),
        );
        devices.rename("Pocket", cx);
    });
    open.until(|fake| fake.asked("devices.set").len() == 2);
    open.fake.change(1, |device| {
        device.settings.scrobble_plays = false;
        device.device.name = "Pocket".to_owned();
    });
    let changed = Some((false, "Pocket".to_owned()));
    while open.look(Devices::changing) {
        open.cx.run_until_parked();
        std::thread::yield_now();
    }
    assert_eq!(shown(&open), changed);
    open.take_held_read();
    assert_eq!(shown(&open), changed, "as it was never shown again");
    open.fake.hold("devices.get", false);
    open.settle();
    assert_eq!(shown(&open), changed);
    assert_eq!(
        open.look(|devices| {
            let detail = devices.open.as_ref()?.detail.as_ref()?;
            Some((detail.settings.scrobble_plays, detail.device.name.clone()))
        }),
        changed
    );
}

#[gpui::test]
fn what_failed_can_be_looked_through_with_no_plan_to_show(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.plan = None;
    device.device.connection.attached = false;
    device.device.last_sync = Some(read!(json!({ "at": NOW, "outcome": "cut_off" })));
    device.run = Some(read!(ended(4, "cut_off", 3, 47)));
    asks(
        &mut device,
        SyncDeviceAttentionLevel::Failed,
        &["sync_cut_off"],
    );
    let fake = Fake::with(vec![device]);
    fake.there().run_rows = vec![failed(2, "cut_off")];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("no-plan") && open.drawn("filter-Failed"));
    assert!(!open.drawn("device-group"), "there is nothing to group");
    assert!(!open.drawn("filter-Add") && !open.drawn("skip-retags"));
    open.click("way-out-sync_cut_off");
    assert!(open.drawn("row-error"));
    // Back to all, there is no plan to list.
    open.click("filter-All");
    assert!(open.drawn("no-plan") && !open.drawn("row-error"));
}

#[gpui::test]
fn a_sync_that_begins_lists_everything_and_not_what_was_filtered(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![
        track(1, SyncDeviceActionKind::Add),
        track(2, SyncDeviceActionKind::Remove),
    ];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("filter-Remove");
    open.act(|devices, cx| devices.group(SyncDeviceGroupBy::Track, cx));
    let total =
        |open: &Open| open.look(|devices| Some(devices.open.as_ref()?.rows.as_ref()?.total));
    assert_eq!(total(&open), Some(1));
    // It is still the plan's rows that are there as it reads the device.
    open.fake.hold("devices.get", true);
    open.devices.update(open.cx, Devices::press);
    open.until(|fake| fake.last("devices.actions")["kind"].is_null());
    open.fake.hold("devices.get", false);
    open.settle();
    assert_eq!(total(&open), Some(2));
    assert_eq!(
        open.look(|devices| devices.open.as_ref().map(|open| open.shown)),
        Some(Shown::All)
    );
}

#[gpui::test]
fn a_device_is_let_go_only_while_nothing_is_done_with_it_and_by_one_who_may(
    cx: &mut TestAppContext,
) {
    let mut device = player(1, "Player");
    for activity in [
        SyncDeviceActivity::Reading,
        SyncDeviceActivity::Syncing,
        SyncDeviceActivity::Ejecting,
    ] {
        device.device.activity = activity;
        assert!(!super::model::may_let_go(&device, None), "{activity:?}");
    }
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut busy = open(fake, net, cx);
    busy.act(Devices::forget);
    busy.act(|devices, cx| devices.ignore(true, cx));
    assert!(busy.fake.asked("devices.forget").is_empty());
    assert!(busy.fake.asked("devices.set").is_empty());
    assert!(
        entries(&mut busy)
            .iter()
            .filter(|(text, _)| ["Ignore", "Forget…"].contains(&text.as_str()))
            .all(|(_, enabled)| !enabled)
    );

    // One who may change nothing sees nothing change either.
    let mut device = player(1, "Player");
    device.run = Some(running(4, true));
    let fake = Fake::with(vec![device]);
    let mut net = hub(&fake);
    net.changes_library = false;
    let mut reading = open(fake, net, cx);
    reading.act(|devices, cx| {
        devices.rename("Mine", cx);
        devices.set_icon(Some("phone"), cx);
        devices.press(cx);
        devices.eject(cx);
        devices.forget(cx);
    });
    for method in [
        "devices.set",
        "jobs.cancel",
        "devices.eject",
        "devices.forget",
    ] {
        assert!(reading.fake.asked(method).is_empty(), "{method}");
    }
    let shown = reading.look(|devices| {
        let detail = devices.open.as_ref()?.detail.as_ref()?;
        Some((
            devices.name(&detail.device),
            devices.icon(&detail.device).key,
        ))
    });
    assert_eq!(shown, Some(("Player".to_owned(), None)));
}

#[gpui::test]
fn a_name_that_is_refused_goes_back_though_the_device_cannot_be_read(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    for method in ["devices.set", "devices.get", "devices.list"] {
        open.fake
            .refuse(method, Some(refusal(ErrorCode::Internal, "")));
    }
    open.act(|devices, cx| devices.rename("Pocket", cx));
    let name = open.look(|devices| {
        let detail = devices.open.as_ref()?.detail.as_ref()?;
        Some(devices.name(&detail.device))
    });
    assert_eq!(name.as_deref(), Some("Player"));
}

#[gpui::test]
fn what_is_typed_for_one_device_is_not_taken_for_another(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![folder(1, "First"), folder(2, "Second")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let page = open.page.clone();
    open.cx.update(|window, cx| {
        page.update(cx, |page, cx| {
            page.type_into(super::Typing::Limit, "5", window, cx);
            page.ask_to_forget(cx);
        });
    });
    // The other is chosen by the list, as when the first goes.
    open.devices
        .update(open.cx, |devices, cx| devices.choose(id(2), cx));
    page.update(open.cx, DevicesPage::entered);
    open.settle();
    assert!(open.fake.asked("devices.set").is_empty());
    assert!(!open.drawn("device-field") && !open.drawn("forget"));
}

#[gpui::test]
fn a_question_that_failed_is_asked_again_with_the_next_read(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.device.last_sync = Some(read!(json!({ "at": NOW, "outcome": "failed_in_part" })));
    device.run = Some(read!(ended(4, "failed_in_part", 45, 47)));
    device.sources = vec![ritornel_contract::SyncDeviceSource {
        spec: spec(
            11,
            SyncDeviceRole::Rule,
            Some(Predicate::Artists {
                artist_ids: vec![id(20)],
            }),
        ),
        amount: SyncDeviceAmount::default(),
        cut: SyncDeviceAmount::default(),
    }];
    let fake = Fake::with(vec![device]);
    fake.there().run_rows = vec![failed(2, "no_space")];
    for method in ["devices.actions", "list.open"] {
        fake.refuse(method, Some(refusal(ErrorCode::Unavailable, "")));
    }
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.until(|fake| !fake.asked("list.open").is_empty());
    for method in ["devices.actions", "list.open"] {
        open.fake.refuse(method, None);
    }
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert!(open.drawn("filter-Failed"), "counted again");
    assert!(!open.drawn("notice"), "listed again");
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    open.until(|fake| fake.asked("list.open").len() >= 2);

    // So is more of a list that is there already.
    open.fake
        .refuse("devices.actions", Some(refusal(ErrorCode::Unavailable, "")));
    open.act(Devices::more_rows);
    assert!(open.drawn("notice"));
    open.fake.refuse("devices.actions", None);
    open.heard(1, &[SyncDeviceChange::State], None);
    open.settle();
    assert!(!open.drawn("notice"));
}

#[gpui::test]
fn a_menu_of_formats_opens_only_where_it_was_asked_for(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.show(View::Music, cx));
    let opened = Rc::new(std::cell::Cell::new(0));
    for (leaves, expected) in [(false, 1), (true, 1)] {
        open.fake.hold("devices.formats", true);
        let count = Rc::clone(&opened);
        open.devices.update(open.cx, |devices, cx| {
            devices.read_formats(cx, move |_, _| count.set(count.get() + 1));
            if leaves {
                devices.show(View::Sync, cx);
            }
        });
        open.fake.hold("devices.formats", false);
        open.settle();
        assert_eq!(opened.get(), expected, "leaves {leaves}");
    }
}

#[gpui::test]
fn a_group_that_is_gone_is_not_asked_for_again(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![track(1, SyncDeviceActionKind::Add)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.toggle_group("album:one", cx));
    open.act(|devices, cx| devices.toggle_group("album:gone", cx));
    let expanded = open.look(|devices| {
        let open = devices.open.as_ref()?;
        Some(open.expanded.iter().cloned().collect::<Vec<_>>())
    });
    assert_eq!(expanded, Some(vec!["album:one".to_owned()]));
}

#[gpui::test]
fn a_plan_that_had_changed_is_not_said_to_have_once_it_is_acted_on(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    if let Some(plan) = &mut device.plan {
        plan.counts.conflict.tracks = 1;
    }
    let fake = Fake::with(vec![device]);
    fake.there().rows = vec![conflict(1)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("filter-Conflicts");
    let acts: [fn(&mut Devices, &mut gpui::Context<Devices>); 2] = [
        |devices, cx| devices.resolve(None, SyncDeviceChoice::Skip, cx),
        |devices, cx| {
            devices.set(
                cx,
                |settings| settings.id3v1 = true,
                |params| params.id3v1 = Some(true),
            );
        },
    ];
    for act in acts {
        open.fake
            .refuse("devices.sync", Some(refusal(ErrorCode::PlanStale, "")));
        open.click("device-main");
        assert!(open.drawn("plan-changed"));
        open.fake.refuse("devices.sync", None);
        open.act(act);
        assert!(!open.drawn("plan-changed"));
    }
}

#[test]
fn a_reminder_set_to_other_days_is_among_those_offered() {
    let offered = super::plays::reminders(Some(21));
    assert!(offered.contains(&Some(21)) && offered.contains(&None));
    assert_eq!(super::plays::reminders(Some(7)).len(), offered.len() - 1);
}

#[gpui::test]
fn a_play_log_that_is_too_long_keeps_a_sync_from_starting_and_says_the_ways_out(
    cx: &mut TestAppContext,
) {
    let mut device = player(1, "Player");
    asks(
        &mut device,
        SyncDeviceAttentionLevel::NeedsYou,
        &["log_too_long"],
    );
    if let Some(plan) = &mut device.plan {
        plan.needs_you.clone_from(&device.device.attention.reasons);
    }
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("device-main");
    assert!(open.fake.asked("devices.sync").is_empty());
    open.click("way-out-log_too_long");
    assert!(open.drawn("read-plays") && !open.drawn("way-out-log_too_long"));
    open.click("read-plays");
    assert_eq!(open.fake.last("devices.set")["readPlays"], json!(false));
    open.fake.change(1, |device| {
        device.settings.read_plays = false;
        asks(device, SyncDeviceAttentionLevel::None, &[]);
        if let Some(plan) = &mut device.plan {
            plan.needs_you.clear();
        }
    });
    open.heard(1, &[SyncDeviceChange::Plan], None);
    open.settle();
    open.click("device-main");
    assert_eq!(open.fake.asked("devices.sync").len(), 1);

    // One that came to be so as it was asked for is refused with it.
    open.fake.refuse(
        "devices.sync",
        Some(refusal(ErrorCode::Unavailable, "log_too_long")),
    );
    open.click("device-main");
    assert!(
        open.said()
            .is_some_and(|said| said.starts_with("Its play log is too long"))
    );
}

#[gpui::test]
fn an_eject_that_is_refused_says_what_else_it_would_have_taken(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    for (code, reason, said) in [
        (ErrorCode::Conflict, "busy", "another device on its disk"),
        (ErrorCode::Unavailable, "disk_unknown", "can’t be told"),
        (ErrorCode::Conflict, "attached_again", "Press Eject again"),
    ] {
        open.fake
            .refuse("devices.eject", Some(refusal(code, reason)));
        open.click("device-eject");
        assert!(
            open.said().is_some_and(|now| now.contains(said)),
            "{reason}"
        );
    }
}

// --------------------------------------------------------- pure decisions

#[test]
fn the_main_button_waits_for_a_live_plan_and_an_idle_device() {
    let device = player(1, "Player");
    let of = |device: &SyncDeviceDetail| MainButton::of(device, None);
    assert_eq!(
        of(&device),
        MainButton {
            does: Primary::Sync,
            enabled: true,
            busy: false
        }
    );
    type Change = fn(&mut SyncDeviceDetail);
    let not_now: [Change; 6] = [
        |device| device.device.activity = SyncDeviceActivity::Reading,
        |device| device.device.activity = SyncDeviceActivity::Ejecting,
        |device| device.device.connection.attached = false,
        |device| device.plan = None,
        |device| {
            if let Some(plan) = &mut device.plan {
                plan.basis = ritornel_contract::SyncDeviceBasis::LastSeen;
            }
        },
        |device| {
            device.device.connection.problem = Some(SyncDeviceProblem {
                reason: SyncDeviceProblemReason::NotMounted,
            });
        },
    ];
    for (at, change) in not_now.into_iter().enumerate() {
        let mut device = device.clone();
        change(&mut device);
        assert!(!of(&device).enabled, "case {at}");
        assert_eq!(of(&device).does, Primary::Sync);
    }
    assert_eq!(of(&new(player(1, "New"))).label(), "Set up and sync");
    let starting = MainButton::of(&device, Some(Doing::Starting));
    assert!(starting.busy && !starting.enabled);

    let mut run = device;
    run.run = Some(running(4, true));
    assert_eq!(
        of(&run),
        MainButton {
            does: Primary::Stop,
            enabled: true,
            busy: false
        }
    );
    if let Some(run) = &mut run.run {
        run.state = ritornel_contract::SyncDeviceRunState::Stopping;
    }
    assert!(of(&run).busy && !of(&run).enabled);
}

#[test]
fn the_badge_is_the_worst_of_what_they_ask_for_and_the_column_has_an_order() {
    let mut need = player(1, "b");
    asks(&mut need, SyncDeviceAttentionLevel::NeedsYou, &["conflict"]);
    let mut fail = player(2, "a");
    asks(
        &mut fail,
        SyncDeviceAttentionLevel::Failed,
        &["read_failed"],
    );
    let quiet = new(player(3, "c"));
    assert_eq!(
        badge(std::slice::from_ref(&quiet.device)),
        None,
        "a new one is no alarm"
    );
    assert_eq!(
        badge(&[quiet.device.clone(), need.device.clone()]),
        Some(Status::Need)
    );
    assert_eq!(
        badge(&[need.device.clone(), fail.device.clone()]),
        Some(Status::Fail)
    );

    let mut ignored = player(4, "0");
    ignored.device.setup = SyncDeviceSetup::Ignored;
    let all = [
        ignored.device,
        folder(5, "A folder").device,
        need.device,
        fail.device,
    ];
    let names: Vec<&str> = in_order(&all).iter().map(|one| one.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "A folder", "0"]);
}

#[test]
fn a_devices_state_says_what_it_does_then_what_is_wrong_then_where_it_is() {
    let clock = clock();
    let say = |device: &SyncDeviceDetail| words::state(&device.device, &clock);
    let mut device = player(1, "Player");
    assert_eq!(
        say(&device),
        (Mark::here(Status::Ok), "2.6 GB to sync".to_owned())
    );
    device.device.to_copy_bytes = Some(0);
    assert_eq!(say(&device).1, "Nothing to copy");
    // Where it has been read, it is known whether there is anything else.
    assert_eq!(words::state_read(&device, &clock).1, "2 tracks to remove");
    if let Some(plan) = &mut device.plan {
        plan.counts.remove.tracks = 0;
    }
    assert_eq!(words::state_read(&device, &clock).1, "Up to date");
    device.device.connection.attached = false;
    assert_eq!(
        say(&device),
        (Mark::away(Status::Quiet), "Not connected".to_owned())
    );
    device.device.connect_by_ms = Some(NOW + 3 * DAY);
    let (mark, said) = say(&device);
    assert_eq!(mark, Mark::away(Status::Need));
    assert!(
        said.starts_with("Connect by ") && !said.contains(" at "),
        "{said}"
    );
    // Once it has passed there is no date to keep to.
    device.device.connect_by_ms = Some(NOW - DAY);
    assert_eq!(say(&device).1, "Not connected");

    asks(
        &mut device,
        SyncDeviceAttentionLevel::Failed,
        &["logging_off"],
    );
    assert_eq!(
        say(&device),
        (Mark::here(Status::Fail), "Plays are being lost".to_owned())
    );
    device.device.setup = SyncDeviceSetup::Ignored;
    assert_eq!(say(&device).1, "Ignored");
    device.device.activity = SyncDeviceActivity::Reading;
    assert_eq!(
        say(&device),
        (Mark::here(Status::Working), "Reading…".to_owned())
    );
    assert_eq!(say(&new(player(1, "New"))).1, "Not set up");
}

#[test]
fn every_word_of_the_contract_has_text_of_its_own_and_one_that_is_new_still_says_something() {
    let level = SyncDeviceAttentionLevel::Failed;
    let asked = [
        "does_not_fit",
        "conflict",
        "many_changes",
        "record_behind",
        "storage_changed",
        "another_devices",
        "ask_to_sync",
        "connect",
        "root_unbound",
        "replay_gain_unread",
        "log_too_long",
    ];
    let wrong = [
        "sync_failed",
        "sync_failed_in_part",
        "sync_cut_off",
        "read_failed",
        "bad_source",
        "logging_off",
    ];
    let mut said = std::collections::HashSet::new();
    let (unknown, then) = words::attention("a_new_word", level);
    assert_eq!(unknown, "Something went wrong.");
    assert!(then.contains("a new word"));
    for word in asked.iter().chain(&wrong) {
        let (what, then) = words::attention(word, level);
        assert_ne!(what, unknown, "{word}");
        assert!(!then.contains('_') && what.ends_with('.'), "{word}");
        said.insert(what);
    }
    assert!(said.len() >= asked.len() + wrong.len() - 1, "each its own");
    // A level is the worst of several: each reason keeps its own colour.
    assert!(
        asked
            .iter()
            .all(|word| words::reason_status(word, level) == Status::Need)
    );
    assert!(
        wrong
            .iter()
            .all(|word| words::reason_status(word, level) == Status::Fail)
    );
    assert_eq!(words::reason_status("a_new_word", level), Status::Fail);

    let codes = [
        "undecided",
        "blocked",
        "skip_retags",
        "no_space",
        "path_taken",
        "changed_on_device",
        "master_gone",
        "master_unavailable",
        "no_encoder",
        "cover_unavailable",
        "prepare_failed",
        "write_failed",
        "digest_mismatch",
        "stopped",
        "cut_off",
    ];
    let texts: std::collections::HashSet<_> = codes.iter().map(|code| words::error(code)).collect();
    assert_eq!(texts.len(), codes.len());
    assert!(!texts.contains(words::error("a_new_code")));
}

#[test]
fn every_word_listed_in_the_contracts_guide_is_one_this_client_has() {
    // The guide is the list a client goes by: a word added to it fails here
    // until it has text.
    let guide = include_str!("../../../../docs/internals/contract.md");
    let table = guide
        .split("| Word | Where | Said of |")
        .nth(1)
        .and_then(|rest| rest.split("\n\n").next())
        .unwrap_or_default();
    let mut found = 0;
    for line in table.lines().filter(|line| line.starts_with("| `")) {
        let mut cells = line.trim_matches('|').split('|');
        let words: Vec<&str> = cells
            .next()
            .unwrap_or_default()
            .split('`')
            .skip(1)
            .step_by(2)
            .collect();
        let places = cells.next().unwrap_or_default();
        for word in words {
            found += 1;
            let mut known = false;
            if places.contains("error.code") {
                known = true;
                assert_ne!(words::error(word), words::error("a_new_code"), "{word}");
            }
            // A call that is refused with it.
            if places.contains("devices.") {
                known = true;
                assert!(words::refused(word).is_some(), "{word}");
            }
            if places.contains("attention") {
                known = true;
                let level = SyncDeviceAttentionLevel::Failed;
                let unknown = words::attention("a_new_word", level).0;
                assert_ne!(words::attention(word, level).0, unknown, "{word}");
            }
            assert!(known, "{word} is said somewhere this client looks");
        }
    }
    assert!(found >= 35, "{found} words");
}

#[test]
fn a_last_sync_says_how_it_ended_and_what_it_did() {
    let clock = clock();
    let mut device = player(1, "Player");
    assert_eq!(
        words::last_run(&device, None, &clock),
        "Last synced yesterday at 20:53 · 46 done, 1 GB copied".replace(
            "20:53",
            &crate::settings::words::when(NOW - DAY, &clock)[13..]
        )
    );
    let mut ended_as = |outcome: &str, done, total, failed| {
        device.device.last_sync = Some(read!(json!({ "at": NOW, "outcome": outcome })));
        device.run = Some(read!(ended(4, outcome, done, total)));
        asks(
            &mut device,
            SyncDeviceAttentionLevel::Failed,
            &["sync_failed"],
        );
        words::last_run(&device, failed, &clock)
    };
    let part = ended_as("failed_in_part", 45, 47, Some(2));
    assert!(
        part.starts_with("Last synced today")
            && part.ends_with("45 of 47 done, 1 GB copied · 2 failed"),
        "{part}"
    );
    assert!(ended_as("cut_off", 4, 47, None).starts_with("Cut off today"));
    assert!(ended_as("stopped", 4, 47, None).starts_with("Stopped today"));
    assert!(ended_as("failed", 0, 47, None).starts_with("Failed today"));
    // While another goes on, what it has done so far is not the last one's.
    device.run = Some(running(5, true));
    assert!(words::last_run(&device, None, &clock).starts_with("Failed today"));
    assert!(!words::last_run(&device, None, &clock).contains("of 47"));
    device.device.last_sync = None;
    assert_eq!(words::last_run(&device, None, &clock), "Not synced yet.");
}

#[test]
fn sizes_and_times_are_said_as_a_person_would() {
    for (bytes, said) in [
        (0, "0 bytes"),
        (1, "1 byte"),
        (999, "999 bytes"),
        (9_300_000, "9.3 MB"),
        (312_000_000, "312 MB"),
        (2_600_000_000, "2.6 GB"),
        (4_000_000_000, "4 GB"),
        (178_400_000_000, "178 GB"),
        (999_600_000, "1 GB"),
        (1_500_000_000_000, "1.5 TB"),
    ] {
        assert_eq!(words::size(bytes), said);
    }
    for (ms, said) in [
        (0, "0 min"),
        (5_000, "<1 min"),
        (240_000, "4 min"),
        (9_600_000, "2 h 40 min"),
    ] {
        assert_eq!(words::span(ms), said);
    }
    for (text, bytes) in [
        ("5", Some(5_000_000_000)),
        (" 1,5 GB ", Some(1_500_000_000)),
        ("0", None),
        ("-2", None),
        ("lots", None),
        ("nan", None),
    ] {
        assert_eq!(super::music::gigabytes(text), bytes, "{text}");
    }
}

#[test]
fn a_source_says_what_it_names_in_words() {
    let say = |is, name| words::source(&spec(1, SyncDeviceRole::Rule, is), name);
    assert_eq!(say(None, None), "Everything");
    assert_eq!(
        say(Some(Predicate::RatedAtLeast { rating: 80 }), None),
        "★★★★ or higher"
    );
    assert_eq!(
        say(Some(Predicate::RatedAtLeast { rating: 100 }), None),
        "★★★★★"
    );
    assert_eq!(
        say(Some(Predicate::AddedWithin { days: 365 }), None),
        "Added in the last year"
    );
    assert_eq!(
        say(Some(Predicate::PlayedWithin { days: 90 }), None),
        "Played in the last 3 months"
    );
    assert_eq!(
        say(
            Some(Predicate::OfKind {
                kind: RecordType::Ep
            }),
            None
        ),
        "EPs"
    );
    let artists = |n: u8| {
        Some(Predicate::Artists {
            artist_ids: (0..n).map(id).collect(),
        })
    };
    assert_eq!(say(artists(1), None), "1 artist");
    assert_eq!(say(artists(1), Some("Invented Artist")), "Invented Artist");
    assert_eq!(
        say(artists(3), Some("Invented Artist")),
        "Invented Artist and 2 more"
    );
    let mut most = spec(1, SyncDeviceRole::Rule, None);
    most.query.sort = Some(vec![Sort {
        key: SortKey::Plays,
    }]);
    most.limit = Some(200);
    assert_eq!(
        words::source(&most, None),
        "Most played, the first 200 albums"
    );
    most.query.filter = Some(Filter {
        version: 99,
        predicate: Predicate::NoRecord,
    });
    assert!(words::source(&most, None).contains("another version"));
}

#[test]
fn each_delivery_of_a_play_is_said_in_words_and_only_a_refusal_in_red() {
    use SyncDeviceDelivery as D;
    use SyncDeviceNotSent as Why;
    let all = [
        D::Pending,
        D::Sending,
        D::Accepted,
        D::Ignored,
        D::Refused,
        D::Unknown,
        D::Withdrawn,
        D::NotSent { why: Why::TooOld },
        D::NotSent { why: Why::Undated },
        D::NotSent {
            why: Why::ClockUnchecked,
        },
        D::NotSent {
            why: Why::ScrobblingOff,
        },
        D::NotSent {
            why: Why::Unmatched,
        },
    ];
    let said: std::collections::HashSet<_> =
        all.iter().map(|one| words::delivery(*one).0).collect();
    assert_eq!(said.len(), all.len());
    let counted: std::collections::HashSet<_> =
        all.iter().map(|one| words::delivered(*one, 3)).collect();
    assert_eq!(counted.len(), all.len());
    assert!(counted.contains("3 refused by Last.fm"));
    for one in all {
        assert_eq!(
            words::delivery(one).1 == Status::Fail,
            one == D::Refused,
            "{one:?}"
        );
    }
}

#[test]
fn connect_by_is_said_while_a_player_is_away_and_its_plays_are_sent() {
    let clock = clock();
    let mut device = player(1, "Player");
    device.device.connect_by_ms = Some(NOW + 2 * DAY);
    let say = |device: &SyncDeviceDetail| super::plays::connect_by(device, &clock);
    assert_eq!(say(&device), None, "it is here");
    device.device.connection.attached = false;
    let ahead = say(&device);
    assert!(ahead.is_some_and(|(status, what, _)| {
        status == Status::Need && what.starts_with("Connect Player by ")
    }));
    device.device.connect_by_ms = Some(NOW - DAY);
    assert!(say(&device).is_some_and(|(_, what, _)| what.contains("was due by")));
    device.settings.scrobble_plays = false;
    assert_eq!(say(&device), None, "nothing is to be sent");
}

#[test]
fn a_connections_problem_says_what_to_do_for_each_reason() {
    use SyncDeviceProblemReason as Why;
    let mut said = std::collections::HashSet::new();
    for reason in [
        Why::NotMounted,
        Why::HelperNotInstalled,
        Why::HelperNeedsBackgroundApproval,
        Why::HelperNeedsFullDiskAccess,
        Why::RootUnbound,
    ] {
        for kind in [SyncDeviceKind::Player, SyncDeviceKind::Folder] {
            let (what, then) = words::problem(reason, kind);
            assert!(what.ends_with('.') && then.ends_with('.'));
            said.insert(what);
        }
    }
    assert_eq!(said.len(), 6);
}

#[test]
fn what_is_worth_knowing_is_said_by_its_word_and_a_large_copy_warns_of_rockboxs_own_usb() {
    let mut device = player(1, "Player");
    if let Some(probe) = &mut device.probe {
        probe.notes = ["logging_off", "database_manual", "a_new_note"]
            .map(str::to_owned)
            .to_vec();
    }
    assert_eq!(super::sync::notes(&device).len(), 1);
    device.device.connection.mode = Some(ritornel_contract::SyncDeviceMode::RockboxUsb);
    assert_eq!(super::sync::notes(&device).len(), 1, "a small one is fine");
    if let Some(plan) = &mut device.plan {
        plan.figures.to_copy_bytes = 40_000_000_000;
    }
    assert_eq!(super::sync::notes(&device).len(), 2);
}

#[test]
fn a_device_is_said_to_have_synced_only_where_a_run_came_to_its_end() {
    let clock = clock();
    let mut device = player(1, "Player");
    for (outcome, starts) in [
        (SyncDeviceOutcome::Complete, "synced "),
        (SyncDeviceOutcome::FailedInPart, "synced "),
        (SyncDeviceOutcome::Failed, "last tried "),
        (SyncDeviceOutcome::CutOff, "last tried "),
    ] {
        if let Some(last) = &mut device.device.last_sync {
            last.outcome = outcome;
        }
        let said = words::synced(&device.device, &clock);
        assert!(said.is_some_and(|said| said.starts_with(starts)));
    }
}

struct Box_(Status);

impl gpui::Render for Box_ {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        gpui::div()
            .w(px(700.))
            .child(super::room::bar(
                &read!(json!({
                    "capacityBytes": 1_000, "reserveBytes": 10, "managedBytes": 1,
                    "unmanagedBytes": 0, "freeBytes": 999, "basis": "live",
                })),
                None,
            ))
            .child(crate::marks::said(self.0.into(), "here"))
            .into_any_element()
    }
}

#[gpui::test]
fn a_stretch_of_room_is_seen_however_small_it_is(cx: &mut TestAppContext) {
    let (_, cx) = cx.add_window_view(|_, _| Box_(Status::Ok));
    assert!(cx.refresh().is_ok());
    let kept = cx.debug_bounds("room-kept");
    assert!(
        kept.is_some_and(|kept| kept.size.width >= px(2.)),
        "{kept:?}"
    );
    assert!(cx.debug_bounds("room-adding").is_none());
}
