#![allow(
    clippy::indexing_slicing,
    reason = "a JSON value's index answers null for what is not there"
)]
#![allow(
    clippy::result_large_err,
    reason = "a fake server answers with a whole `RpcError`, as the wire carries it"
)]

use ritornel_contract::{
    ArtistId, CommandId, DeviceId, JobId, PlayId, SyncActionId, SyncRuleId, SyncRunId, TrackId,
};

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gpui::{
    AppContext as _, Entity, EntityInputHandler as _, IntoElement as _, Modifiers,
    ParentElement as _, Styled as _, TestAppContext, VisualContext as _, VisualTestContext, point,
    px, size,
};
use ritornel_contract::transcode::Mp3;
use ritornel_contract::{
    CONTRACT_VERSION, ClientKind, Descriptor, Device, DeviceActivity, DeviceAmount,
    DeviceAttentionCode, DeviceAttentionLevel, DeviceAttentionReason, DeviceChange, DeviceChoice,
    DeviceClock, DeviceDelivery, DeviceDetail, DeviceFormat, DeviceFormatOffer, DeviceGroupBy,
    DeviceHiRes, DeviceKind, DeviceLogClock, DeviceLossyTarget, DeviceMusicTrackRow, DeviceNotSent,
    DeviceProbeNote, DeviceProblem, DeviceProblemReason, DevicePurpose, DeviceRole, DeviceRow,
    DeviceSetup, DeviceTrackRow, DeviceUnit, DeviceWhenFull, DevicesEvent, ErrorCode, ErrorReason,
    Event, Filter, Frame, HelloParams, Id, Limits, ListKind, ListSupport, MIN_CONTRACT_VERSION,
    OpenValue, Patch, Permission, Predicate, PublicDescriptor, Query, RecordType, Request,
    Response, RpcError, ServerId, ServerRole, Sort, SortKey, SyncActionErrorCode, SyncActionKind,
    SyncActionReason, SyncActionState, SyncRule, SyncRuleSpec, SyncRun, SyncRunError,
    SyncRunErrorCode, SyncRunState,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::model::{Doing, MainButton, Primary, Shown, View, Whose, badge, in_order, may_eject};
use super::tiles::{self, Tile};
use super::{Devices, DevicesPage, Typing, words};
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
fn player(n: u8, name: &str) -> DeviceDetail {
    read!(json!({
        "deviceId": DeviceId::from(id(n)), "kind": "portable", "family": "rockbox", "name": name,
        "icon": { "key": null, "default": "player.ipod_video" },
        "setup": "ready",
        "connection": { "attached": true, "speed": "high" },
        "activity": "idle",
        "attention": { "level": "none", "reasons": [] },
        "toCopyBytes": 2_600_000_000_u64,
        "counts": {
            "add": count(14, 2_000_000_000),
            "replace": {
                "tags": count(30, 590_000_000), "cover": count(1, 10_000_000),
                "audio": count(0, 0), "format": count(0, 0),
            },
            "remove": count(2, 600_000_000),
            "retag": count(0, 0),
            "conflict": count(0, 0), "blocked": count(0, 0),
        },
        "lastSync": last_sync(NOW - DAY, "complete", 46, 46),
        "deviceRevision": 1,
        "facts": {
            "model": "Invented Player", "firmware": "Rockbox 4.0", "filesystem": "FAT32",
            "capacityBytes": 495_000_000_000_u64, "tracks": 24_000, "albums": 2_104,
            "musicRoot": "Music",
        },
        "capabilities": {
            "plays": true, "scrobble": true, "id3v1": true, "embeddedCover": true,
            "removable": true, "eject": true, "coverSizes": [300, 500],
        },
        "probe": { "readAtMs": NOW, "logging": "on", "notes": [] },
        "room": {
            "capacityBytes": 495_000_000_000_u64, "reserveBytes": 4_950_000_000_u64,
            "now": {
                "managedBytes": 308_000_000_000_u64, "unmanagedBytes": 1_200_000_000_u64,
                "freeBytes": 180_000_000_000_u64,
            },
            "basis": "live",
            "after": {
                "managedBytes": 310_600_000_000_u64, "unmanagedBytes": 1_200_000_000_u64,
                "freeBytes": 178_000_000_000_u64,
            },
        },
        "settings": {
            "format": { "type": "lossless", "hiRes": "cd" },
            "coverPx": 500, "id3v1": false, "reserveBytes": null, "limitBytes": null,
            "whenFull": "ask", "onConnect": "ask", "readPlays": true, "scrobblePlays": true,
            "remindAfterDays": null,
        },
        "rules": [],
        "rulesRevision": 1,
        "start": {
            "canSync": true, "requiresBeginAgain": false, "requiresAcceptCut": false,
        },
        "plan": {
            "planRevision": 7, "basis": "live",
            "figures": figures(2_600_000_000), "figuresSkippingRetags": figures(2_000_000_000),
            "wanted": { "albums": 2_118, "tracks": 24_014, "bytes": 310_600_000_000_u64 },
            "fits": true, "cut": { "albums": 0, "tracks": 0, "bytes": 0 },
            "counts": {
                "add": count(14, 2_000_000_000),
                "replace": {
                    "tags": count(30, 590_000_000), "cover": count(1, 10_000_000),
                    "audio": count(0, 0), "format": count(0, 0),
                },
                "remove": count(2, 600_000_000),
                "retag": count(0, 0),
                "conflict": count(0, 0), "blocked": count(0, 0),
            },
            "encodesNeeded": 0, "encodesCached": 0, "byRule": [],
        },
        "run": ended(3, "complete", 46, 46),
        "plays": { "lastReadAtMs": NOW, "count": 0, "deliveries": [] },
    }))
}

/// How many of a run's actions failed, in these fixtures: what one that
/// failed in part left undone.
fn failed_of(outcome: &str, done: u64, total: u64) -> u64 {
    if outcome == "failed_in_part" {
        total - done
    } else {
        0
    }
}

/// A device's last run as the list has it, with its five counters.
fn last_sync(at_ms: i64, outcome: &str, done: u64, total: u64) -> Value {
    json!({
        "atMs": at_ms, "outcome": outcome,
        "actionsDone": done, "actionsTotal": total,
        "actionsFailed": failed_of(outcome, done, total),
        "bytesDone": 1_000_000_000_u64, "bytesTotal": 1_000_000_000_u64,
    })
}

fn ended(run: u8, outcome: &str, done: u64, total: u64) -> Value {
    json!({
        "syncRunId": SyncRunId::from(id(run)), "jobId": JobId::from(id(run + 100)),
        "state": "ended",
        "steps": [], "outcome": outcome,
        "actionsDone": done, "actionsTotal": total,
        "actionsFailed": failed_of(outcome, done, total),
        "bytesDone": 1_000_000_000_u64, "bytesTotal": 1_000_000_000_u64, "working": [],
    })
}

/// A device whose last run ended so, as both its list and its run say it.
fn ended_as(device: &mut DeviceDetail, run: u8, outcome: &str, done: u64, total: u64) {
    device.device.last_sync = Some(read!(last_sync(NOW, outcome, done, total)));
    device.run = Some(read!(ended(run, outcome, done, total)));
}

fn running(run: u8, copying: bool) -> SyncRun {
    let copy = if copying { "running" } else { "to_come" };
    let before = if copying { "done" } else { "running" };
    // The track being written, while it copies.
    let mut working = track(9, SyncActionKind::Add);
    working.state = SyncActionState::Copying;
    let working: Vec<DeviceTrackRow> = copying.then_some(working).into_iter().collect();
    read!(json!({
        "syncRunId": SyncRunId::from(id(run)), "jobId": JobId::from(id(run + 100)),
        "state": "running",
        "steps": [
            { "step": "read", "state": before }, { "step": "plan", "state": before },
            { "step": "copy", "state": copy }, { "step": "finish", "state": "to_come" },
        ],
        "actionsDone": 3, "actionsTotal": 47, "actionsFailed": 0,
        "bytesDone": 500_000_000_u64, "bytesTotal": 2_600_000_000_u64,
        "rateBytesPerSec": 5_000_000, "etaMs": 420_000, "working": working,
    }))
}

/// An invented folder that is always here.
fn folder(n: u8, name: &str) -> DeviceDetail {
    let mut folder = player(n, name);
    folder.device.kind = DeviceKind::Folder;
    folder.device.family = ritornel_contract::DeviceFamily::Folder;
    folder.device.icon.default = "folder".to_owned();
    folder.device.connection.speed = None;
    folder.capabilities.plays = false;
    folder.capabilities.scrobble = false;
    folder.capabilities.removable = false;
    folder.capabilities.eject = false;
    folder.settings.on_connect = None;
    folder.settings.on_library_change = Some(ritornel_contract::DeviceOnLibraryChange::Sync);
    folder.probe = None;
    folder.plays = None;
    folder.facts.path = Some("/Volumes/Invented/Music".to_owned());
    folder
}

/// The same, with that room.
pub(super) fn folder_with(room: ritornel_contract::DeviceRoom) -> DeviceDetail {
    let mut folder = folder(1, "Folder");
    folder.room = Some(room);
    folder
}

fn new(mut device: DeviceDetail) -> DeviceDetail {
    device.device.setup = DeviceSetup::New;
    device.start.requires_begin_again = true;
    device.device.last_sync = None;
    device.run = None;
    device
}

fn asks(device: &mut DeviceDetail, level: DeviceAttentionLevel, reasons: &[&str]) {
    device.device.attention.level = level;
    device.device.attention.reasons = reasons
        .iter()
        .map(|reason| DeviceAttentionReason {
            reason: read!(json!(reason)),
            level,
            since_at_ms: None,
        })
        .collect();
}

fn track(n: u8, kind: SyncActionKind) -> DeviceTrackRow {
    read!(json!({
        "syncActionId": SyncActionId::from(id(n)), "kind": kind, "reason": "rule",
        "title": format!("Invented Song {n}"), "artist": "Invented Artist",
        "bytes": 30_000_000, "state": "waiting", "bytesDone": 0,
    }))
}

fn conflict(n: u8) -> DeviceTrackRow {
    let mut row = track(n, SyncActionKind::Conflict);
    row.reason = SyncActionReason::ChangedOnDevice;
    row.conflict = Some(read!(json!({
        "library": { "bytes": 30_000_000 }, "device": { "bytes": 31_000_000, "atMs": NOW },
        "signature": format!("signature {n}"),
    })));
    row
}

/// A track of an invented album that is on a device.
fn on_it(n: u8) -> DeviceMusicTrackRow {
    read!(json!({
        "trackId": TrackId::from(id(n)), "title": format!("Invented Song {n}"),
        "artist": "Invented Artist", "album": "Invented Album", "trackNumber": n,
        "bytes": 30_000_000, "writtenAtMs": NOW - DAY,
    }))
}

fn failed(n: u8, code: &str) -> DeviceTrackRow {
    let mut row = track(n, SyncActionKind::Add);
    row.state = SyncActionState::Failed;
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
    devices: Vec<DeviceDetail>,
    /// A plan's rows, and the last run's.
    rows: Vec<DeviceTrackRow>,
    run_rows: Vec<DeviceTrackRow>,
    /// The music on a device, and what is still to be done to its album.
    music: Vec<DeviceMusicTrackRow>,
    /// Bumps `deviceRevision` once on a child `devices.music` call to test
    /// revision drift across pages or open groups.
    drift_music_once: bool,
    pending: Option<Value>,
    plays: Vec<Value>,
    unmanaged: Vec<Value>,
    formats: Vec<DeviceFormatOffer>,
    calls: Vec<(String, Value)>,
    cd: Option<ritornel_contract::DiscDriveDetail>,
    ripping: Option<ritornel_contract::RippingSettings>,
    /// The descriptor `server.hello` answers with, when a test exercises
    /// contract-version negotiation.
    descriptor: Option<Descriptor>,
    /// Sender for pushing server events into the latest in-memory client.
    events: Option<mpsc::Sender<String>>,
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
    fn with(devices: Vec<DeviceDetail>) -> Self {
        let fake = Self::default();
        fake.there().devices = devices;
        fake
    }

    fn there(&self) -> MutexGuard<'_, There> {
        self.there.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, n: u8, change: impl FnOnce(&mut DeviceDetail)) {
        if let Some(device) = self
            .there()
            .devices
            .iter_mut()
            .find(|device| device.device.device_id == id(n).into())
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
        self.there().events = Some(answers.clone());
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
        let mut there = self.there();
        if let Some(refused) = there.refused.get(&request.method) {
            return Err(refused.clone());
        }
        let params = request.params.clone().unwrap_or_default();
        let device = there
            .devices
            .iter()
            .find(|device| json!(device.device.device_id) == params["deviceId"]);
        let none = || refusal(ErrorCode::NotFound, "");
        let receipt = json!({ "commandId": CommandId::from(id(9)), "status": "done" });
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
            "server.hello" => json!(there.descriptor.as_ref().ok_or_else(none)?),
            "server.settings" => {
                let ripping = there.ripping.clone().ok_or_else(none)?;
                json!({
                    "ripping": ripping,
                    "name": { "value": "Studio Mac", "setBy": "default" },
                    "awake": { "value": { "type": "never" }, "setBy": "default" },
                    "cacheBudgetBytes": { "value": 1, "setBy": "default" },
                    "listen": {
                        "value": { "network": "loopback", "port": 4747 },
                        "setBy": "default",
                    },
                    "logLevel": { "value": "info", "setBy": "default" },
                    "backupDir": { "setBy": "default" },
                })
            }
            "discs.list" => {
                let detail = there.cd.as_ref().ok_or_else(none)?;
                json!({
                    "bootId": ritornel_contract::BootId::from(id(1)), "revision":1,
                    "looking":false, "drives":detail.summary.as_slice(),
                    "recoverableRips":detail.workspace.as_slice(),
                })
            }
            "discs.get" => json!(there.cd.as_ref().ok_or_else(none)?),
            "discs.rip" | "discs.keep" | "discs.lookup" => {
                with(json!({"jobId":JobId::from(id(2))}))
            }
            "devices.list" => {
                let devices: Vec<&Device> = there.devices.iter().map(|one| &one.device).collect();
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
                let group = params["groupBy"] != "track" && params["parentKey"].is_null();
                let left_out = params["excludeDone"] == json!(true);
                let rows: Vec<&DeviceTrackRow> = rows
                    .iter()
                    .filter(|row| params["kind"].is_null() || json!(row.kind) == params["kind"])
                    .filter(|row| params["state"].is_null() || json!(row.state) == params["state"])
                    .filter(|row| !left_out || row.state != SyncActionState::Done)
                    .collect();
                if group && !rows.is_empty() {
                    let bytes: u64 = rows.iter().map(|row| row.bytes).sum();
                    page(
                        vec![json!({
                            "type": "group", "groupKey": "album:one", "title": "Invented Album",
                            "artist": "Invented Artist", "tracks": rows.len(), "albumTracks": 12,
                            "bytes": bytes, "bytesDone": 0, "state": "waiting",
                        })],
                        "rows",
                    )
                } else {
                    let rows = rows
                        .into_iter()
                        .map(|row| json!(DeviceRow::Track(Box::new(row.clone()))))
                        .collect();
                    page(rows, "rows")
                }
            }
            "devices.music" => {
                let device = device.ok_or_else(none)?;
                let group = params["groupBy"] != "track" && params["parentKey"].is_null();
                let rows = if group && !there.music.is_empty() {
                    let bytes: u64 = there.music.iter().map(|row| row.bytes).sum();
                    let mut row = json!({
                        "type": "group", "groupKey": "album:one", "title": "Invented Album",
                        "artist": "Invented Artist", "tracks": there.music.len(),
                        "albumTracks": 12, "bytes": bytes,
                    });
                    if let Some(pending) = &there.pending {
                        row["pending"] = pending.clone();
                    }
                    vec![row]
                } else {
                    there
                        .music
                        .iter()
                        .map(|track| {
                            let mut row = json!(track);
                            row["type"] = json!("track");
                            row
                        })
                        .collect()
                };
                let mut page = page(rows, "rows");
                let mut rev = device.device.device_revision;
                if there.drift_music_once && !params["parentKey"].is_null() {
                    there.drift_music_once = false;
                    rev += 1;
                }
                page["deviceRevision"] = json!(rev);
                page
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
                    "syncRunId": SyncRunId::from(id(4)),
                    "job": {
                        "jobId": JobId::from(id(104)), "kind": "device_sync", "state": "queued",
                        "done": 0,
                        "bytes": 0, "failed": 0, "skipped": 0, "createdAtMs": NOW,
                    },
                }))
            }
            "devices.eject" | "devices.forget" => {
                device.ok_or_else(none)?;
                with(json!({}))
            }
            "events.subscribe" | "events.unsubscribe" => json!({
                "playerId": params.get("playerId"),
                "topics": params.get("topics"),
            }),
            "library.search" => json!({
                "artists": [{
                    "artistId": artist_called(params["text"].as_str().unwrap_or_default()),
                    "name": params["text"], "albumCount": 1, "trackCount": 1, "portrait": false,
                }],
                "albums": [], "tracks": [], "top": "artists",
                "libraryRevision": 1, "catalogRevision": 1,
            }),
            "albums.list" | "artists.list" | "tracks.list" => json!({
                "total": 0, "offset": 0, "catalogRevision": 1, "libraryRevision": 1, "items": [],
            }),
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
    cx: &'a mut VisualTestContext,
}

fn hub(fake: &Fake) -> Net {
    Net::test_session(fake.client(), ServerRole::Hub).with_devices()
}

fn open<'a>(fake: Fake, mut net: Net, cx: &'a mut TestAppContext) -> Open<'a> {
    // The answers come on the app's own network runtime, as they do when it
    // runs: from another thread. The clock stays the test's.
    cx.executor().allow_parking();
    let Some(client) = Arc::get_mut(&mut net.client) else {
        unreachable!("test net owns the only client handle");
    };
    let events = client.take_events();
    let net = Arc::new(net);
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
        DevicesPage::new(devices.clone(), test_drives(&devices, cx), home, cx)
    });
    cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(1400.)));
    link.update(cx, |link, cx| link.connect(net, events, cx));
    let mut open = Open {
        fake,
        link,
        devices,
        page,
        said,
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
            let discs = self
                .page
                .read_with(self.cx, |page, cx| page.drives.read(cx).reading());
            if waits || ((reading || discs) && !held) {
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

    fn heard(&mut self, n: u8, changed: &[DeviceChange], run: Option<SyncRun>) {
        let event = DevicesEvent {
            device_id: id(n).into(),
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
    fn heard_at(&mut self, n: u8, revision: u64, run: Option<SyncRun>) {
        let event = DevicesEvent {
            device_id: id(n).into(),
            device_revision: revision,
            changed: vec![DeviceChange::State],
            run,
        };
        self.devices
            .update(self.cx, |devices, cx| devices.heard(&event, cx));
    }

    /// The session ends, and another begins with the same server.
    fn reconnect(&mut self) {
        let mut net = hub(&self.fake);
        let Some(client) = Arc::get_mut(&mut net.client) else {
            unreachable!("test net owns the only client handle");
        };
        let events = client.take_events();
        let net = Arc::new(net);
        self.link.update(self.cx, |_, cx| {
            cx.emit(crate::link::LinkEvent::Away);
        });
        self.link
            .update(self.cx, |link, cx| link.connect(net, events, cx));
    }

    fn run(&self) -> Option<SyncRun> {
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

    /// Opens the card of what the device's state asks for.
    fn open_state(&mut self) {
        self.click("device-state");
        assert!(self.drawn("state-card"), "the state's card is open");
    }

    /// Clicks a button of that card.
    fn click_in_state(&mut self, selector: &'static str) {
        self.open_state();
        self.click(selector);
    }

    /// Whether the state's card says `selector`, looked at and put away.
    fn state_says(&mut self, selector: &'static str) -> bool {
        if self.cx.debug_bounds("device-state").is_none() {
            return false;
        }
        self.click("device-state");
        let says = self.drawn(selector);
        if self.drawn("state-card") {
            self.click("device-state");
        }
        says
    }

    fn view(&self) -> Option<View> {
        self.look(|devices| devices.open.as_ref().map(super::model::Open::view))
    }

    /// What a selector's element says, where it is drawn: the height it is
    /// at and how tall it is.
    fn place(&mut self, selector: &'static str) -> Option<(gpui::Pixels, gpui::Pixels)> {
        self.cx
            .debug_bounds(selector)
            .map(|bounds| (bounds.top(), bounds.size.height))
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
    open.heard(2, &[DeviceChange::State], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.get").len(), read);
    assert!(open.fake.asked("devices.list").len() > lists);

    // Many of its own at once are read in at most two goes: the one under
    // way, and one more for what came meanwhile.
    open.fake
        .change(1, |device| device.device.name = "Renamed".to_owned());
    for _ in 0..12 {
        open.heard(1, &[DeviceChange::State], None);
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
    open.heard(1, &[DeviceChange::State], None);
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
    open.heard(1, &[DeviceChange::Actions], None);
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
    open.heard(1, &[DeviceChange::State], None);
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
    assert!(!open.drawn("tile-Changes") && !open.drawn("device-main"));
    open.fake.refuse("devices.get", None);
    open.click("try-again");
    assert!(open.drawn("tile-Changes") && !open.drawn("notice"));
}

#[gpui::test]
fn actions_that_cannot_be_listed_are_said_not_to_be_none(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.refuse("devices.actions", Some(refusal(ErrorCode::Internal, "")));
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("notice") && !open.drawn("no-changes"));
    open.fake.refuse("devices.actions", None);
    open.click("try-again");
    assert!(!open.drawn("notice") && open.drawn("no-changes"));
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
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    assert_eq!(open.chosen(), None);
    assert!(open.drawn("blank-button"), "a folder can be added");
}

#[gpui::test]
fn a_new_device_opens_on_its_rules_and_is_set_up_by_its_first_sync(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![new(player(1, "New"))]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert_eq!(open.view(), Some(View::Rules));
    open.click("device-main");
    let asked = open.fake.last("devices.sync");
    assert_eq!(asked["beginAgain"], json!(true));
    assert_eq!(asked["planRevision"], json!(7));
    assert_eq!(asked["acceptCut"], json!(false));
    assert_eq!(asked["skipRetags"], json!(false));
    // What goes on is then under Changes, and stays there even when the run
    // starts while setup is still New (before BeginAgain finishes).
    assert_eq!(open.view(), Some(View::Changes));
    let active = running(4, false);
    open.fake.change(1, |device| {
        device.run = Some(active.clone());
        device.device.activity = DeviceActivity::Syncing;
    });
    open.heard(1, &[DeviceChange::State], Some(active));
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));
}

#[gpui::test]
fn a_device_set_up_is_synced_without_begin_again_and_one_whose_record_is_behind_with(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("device-main");
    assert_eq!(open.fake.last("devices.sync")["beginAgain"], json!(false));

    for reason in ["record_behind", "storage_changed", "another_devices"] {
        open.fake.change(1, |device| {
            asks(device, DeviceAttentionLevel::NeedsYou, &[reason]);
            device.start.requires_begin_again = true;
        });
        open.heard(1, &[DeviceChange::Plan], None);
        open.settle();
        open.click("device-main");
        assert_eq!(
            open.fake.last("devices.sync")["beginAgain"],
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
    let mut run: SyncRun = read!(ended(4, "not_started", 0, 0));
    run.error = Some(SyncRunError {
        code: SyncRunErrorCode::PlanStale,
        detail: None,
    });
    device.run = Some(run);
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("plan-changed") && !open.drawn("notice"));
    // And the next sync can be asked for at once.
    open.click("device-main");
    assert_eq!(open.fake.asked("devices.sync").len(), 1);

    // One that failed asks for attention, and is said to have.
    open.fake.change(1, |device| {
        ended_as(device, 5, "failed", 0, 0);
        asks(device, DeviceAttentionLevel::Failed, &["sync_failed"]);
    });
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    assert!(!open.drawn("plan-changed") && open.state_says("attention-sync_failed"));
}

#[gpui::test]
fn rows_of_a_plan_that_moved_are_read_of_the_new_one_without_a_failure(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![track(1, SyncActionKind::Add)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.fake.change(1, |device| {
        if let Some(plan) = &mut device.plan {
            plan.plan_revision = 9;
        }
    });
    // The rows are asked for of the plan shown, which is gone.
    open.act(|devices, cx| devices.group(DeviceGroupBy::Track, cx));
    let (whose, problem) = open.look(|devices| {
        let open = devices.open.as_ref();
        (
            open.and_then(|open| open.rows.data.as_ref())
                .map(|rows| rows.whose()),
            open.is_some_and(|open| open.rows.problem.is_some()),
        )
    });
    assert_eq!((whose, problem), (Some(Whose::Plan(9)), false));

    // One the server has no rows of at all is not asked for over and over.
    open.fake
        .refuse("devices.actions", Some(refusal(ErrorCode::PlanStale, "")));
    let before = open.fake.asked("devices.actions").len();
    open.act(|devices, cx| devices.group(DeviceGroupBy::Artist, cx));
    assert!(open.fake.asked("devices.actions").len() <= before + 2);
}

#[gpui::test]
fn a_run_takes_the_bar_s_place_stops_and_lists_what_is_left_once_it_has_settled_on_its_rows(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![track(1, SyncActionKind::Add)];
    let mut done = track(3, SyncActionKind::Add);
    done.state = SyncActionState::Done;
    fake.there().run_rows = vec![track(2, SyncActionKind::Add), done];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("room") && !open.drawn("run-progress"));
    // Where everything under the bar is before a run.
    let before = ["room-words", "tile-Changes", "device-body"].map(|one| open.place(one));
    assert_eq!(
        open.fake.last("devices.actions")["excludeDone"],
        json!(false)
    );
    let begin = |open: &mut Open, copying| {
        open.fake.change(1, |device| {
            device.run = Some(running(4, copying));
            device.device.activity = DeviceActivity::Syncing;
        });
        open.heard(
            1,
            &[DeviceChange::State, DeviceChange::Actions],
            Some(running(4, copying)),
        );
    };
    // The first event of a run shows its progress before the device is read.
    open.fake.hold("devices.get", true);
    begin(&mut open, false);
    open.cx.run_until_parked();
    let done = open.look(|devices| {
        let run = devices.open.as_ref().and_then(super::model::Open::running);
        run.map(|run| run.actions_done)
    });
    assert_eq!(done, Some(3));
    open.fake.hold("devices.get", false);
    open.settle();
    assert!(open.drawn("run-progress") && !open.drawn("room"));
    let whose = |open: &Open| {
        open.look(|devices| {
            devices
                .open
                .as_ref()
                .and_then(|open| open.rows.data.as_ref())
                .map(|rows| rows.whose())
        })
    };
    assert_eq!(whose(&open), Some(Whose::Plan(7)), "the plan's until then");
    // Before the copy there is no measure, and the step is what is said.
    assert!(open.drawn("run-now"));
    begin(&mut open, true);
    open.settle();
    assert_eq!(whose(&open), Some(Whose::Run(id(4))));
    // What the run has done is left out of what is listed, and counted out.
    let asked = open.fake.last("devices.actions");
    assert_eq!(asked["excludeDone"], json!(true));
    let total = open.look(|devices| Some(devices.open.as_ref()?.rows.data.as_ref()?.total));
    assert_eq!(total, Some(1));
    assert!(open.drawn("changes-count") && !open.drawn("filter-Add"));
    // Nothing under the bar has moved, at either step.
    let during = ["room-words", "tile-Changes", "device-body"].map(|one| open.place(one));
    assert_eq!(before, during);

    open.click("device-main");
    assert_eq!(
        open.fake.last("jobs.cancel")["jobId"],
        json!(JobId::from(id(104)))
    );
}

#[gpui::test]
fn a_sync_that_failed_in_part_says_how_many_and_lists_why_for_each(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    ended_as(&mut device, 4, "failed_in_part", 45, 47);
    asks(
        &mut device,
        DeviceAttentionLevel::Failed,
        &["sync_failed_in_part"],
    );
    let fake = Fake::with(vec![device]);
    fake.there().run_rows = vec![
        track(1, SyncActionKind::Add),
        failed(2, "no_space"),
        failed(3, "digest_mismatch"),
    ];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let left = open.look(|devices| devices.open.as_ref().and_then(|open| open.left));
    assert_eq!(left.map(|left| (left.failed, left.in_doubt)), Some((2, 0)));
    assert!(open.state_says("attention-sync_failed_in_part"));
    assert!(open.drawn("filter-Failed") && !open.drawn("filter-To be checked"));

    open.click_in_state("way-out-sync_failed_in_part");
    assert!(open.drawn("row-error") && !open.drawn("state-card"));
    let rows = open.look(|devices| {
        let open = devices.open.as_ref()?;
        let rows = open.rows.data.as_ref()?;
        Some((open.shown, rows.whose(), rows.total))
    });
    assert_eq!(
        rows,
        Some((Shown::State(SyncActionState::Failed), Whose::Run(id(4)), 2))
    );
    // Its count is not asked for again while it is the same run.
    let before = open.fake.asked("devices.actions").len();
    open.heard(1, &[DeviceChange::Settings], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.actions").len(), before);

    // A run that does everything leaves nothing to look through.
    open.fake.change(1, |device| {
        ended_as(device, 5, "complete", 2, 2);
        asks(device, DeviceAttentionLevel::None, &[]);
    });
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    assert!(!open.drawn("filter-Failed"));
    assert_eq!(
        open.look(|devices| devices.open.as_ref().map(|open| open.shown)),
        Some(Shown::All)
    );
}

#[gpui::test]
fn formats_are_read_ahead_of_their_menu_once_for_each_plan_where_the_menu_is(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().formats = vec![offer(V0, true)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let known = |open: &Open| {
        open.look(|devices| {
            let open = devices.open.as_ref()?;
            open.formats().map(<[_]>::len)
        })
    };
    // Not as the device is opened, nor on any part that has no such menu:
    // the server makes a plan for each format.
    assert_eq!(open.view(), Some(View::Changes));
    for view in [View::History, View::OnDevice, View::Changes] {
        open.act(|devices, cx| devices.show(view, cx));
        open.heard(1, &[DeviceChange::Plan], None);
        open.settle();
    }
    assert!(open.fake.asked("devices.formats").is_empty());
    // As Rules is shown, with nothing asked of the person.
    open.act(|devices, cx| devices.show(View::Rules, cx));
    assert_eq!(open.fake.asked("devices.formats").len(), 1);
    assert_eq!(known(&open), Some(1));
    // Another read of the same plan asks for nothing more, and nor does
    // coming back to Rules.
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    open.act(|devices, cx| devices.show(View::Changes, cx));
    open.act(|devices, cx| devices.show(View::Rules, cx));
    assert_eq!(open.fake.asked("devices.formats").len(), 1);

    // Their menu opens with what was read, and asks for nothing.
    let opened = Rc::new(std::cell::Cell::new(0));
    let count = Rc::clone(&opened);
    open.act(|devices, cx| {
        devices.with_formats(cx, move |offers, _| count.set(count.get() + offers.len()));
    });
    assert_eq!(opened.get(), 1);
    assert_eq!(open.fake.asked("devices.formats").len(), 1);

    // A plan that moves, as its rules, settings or room do, has its own.
    open.fake.change(1, |device| {
        if let Some(plan) = &mut device.plan {
            plan.plan_revision = 8;
        }
    });
    open.fake.hold("devices.formats", true);
    open.heard(1, &[DeviceChange::Settings, DeviceChange::Plan], None);
    open.until(|fake| fake.asked("devices.formats").len() == 2);
    // Until they are read, the last plan's are not this one's.
    assert_eq!(known(&open), None);
    open.fake.hold("devices.formats", false);
    open.settle();
    assert_eq!(known(&open), Some(1));

    // One that fails ahead of the menu says nothing, and is asked for again
    // and said once the menu is.
    open.fake
        .refuse("devices.formats", Some(refusal(ErrorCode::Internal, "")));
    open.fake.change(1, |device| {
        if let Some(plan) = &mut device.plan {
            plan.plan_revision = 9;
        }
    });
    open.heard(1, &[DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.formats").len(), 3);
    assert_eq!((known(&open), open.said()), (None, None));
    open.click("device-format");
    assert_eq!(open.fake.asked("devices.formats").len(), 4);
    assert!(open.said().is_some());
}

#[gpui::test]
fn formats_are_not_read_ahead_while_a_sync_runs_and_are_once_it_ends(cx: &mut TestAppContext) {
    let mut syncing = player(1, "Player");
    syncing.run = Some(running(4, true));
    syncing.device.activity = DeviceActivity::Syncing;
    let fake = Fake::with(vec![syncing.clone()]);
    fake.there().formats = vec![offer(V0, true)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // On Rules through a run, whatever it says of its plan meanwhile.
    open.act(|devices, cx| devices.show(View::Rules, cx));
    open.heard(
        1,
        &[DeviceChange::Plan, DeviceChange::Actions],
        Some(running(4, true)),
    );
    open.settle();
    assert!(open.fake.asked("devices.formats").is_empty());
    // The menu is still read for when it is asked for.
    let opened = Rc::new(std::cell::Cell::new(0));
    let count = Rc::clone(&opened);
    open.act(|devices, cx| {
        devices.with_formats(cx, move |offers, _| count.set(count.get() + offers.len()));
    });
    assert_eq!(opened.get(), 1);
    assert_eq!(open.fake.asked("devices.formats").len(), 1);

    // The run ends with Rules still shown, and the plan it leaves has its
    // own read.
    let mut done = up_to_date(1, "Player");
    done.device.device_revision = 2;
    open.fake.change(1, |device| *device = done);
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.formats").len(), 2);
}

#[gpui::test]
fn a_session_that_may_not_choose_a_format_has_none_read(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let mut net = hub(&fake);
    net.changes_library = false;
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.show(View::Rules, cx));
    assert!(open.fake.asked("devices.formats").is_empty());
}

fn offer(format: DeviceFormat, fits: bool) -> DeviceFormatOffer {
    DeviceFormatOffer {
        format: format.into(),
        encoder: None,
        estimated_bytes: 40_000_000_000,
        fits,
        over_bytes: (!fits).then_some(8_000_000_000),
        estimated_ms: 1,
    }
}

const LOSSLESS_AS_IS: DeviceFormat = DeviceFormat::Lossless {
    hi_res: DeviceHiRes::AsIs,
};

const LOSSLESS_CD: DeviceFormat = DeviceFormat::Lossless {
    hi_res: DeviceHiRes::Cd,
};

const V0: DeviceFormat = DeviceFormat::Encode {
    target: DeviceLossyTarget::Mp3 { mode: Mp3::V0 },
};

#[test]
fn a_format_that_does_not_fit_is_listed_and_cannot_be_chosen_unless_none_does() {
    let some = super::rules::offered(&[offer(LOSSLESS_CD, false), offer(V0, true)], None);
    assert_eq!(
        some,
        [
            (
                LOSSLESS_CD,
                "Lossless, up to 16-bit 44.1 kHz · 40 GB, 8 GB too much".to_owned(),
                false,
                false
            ),
            (V0, "MP3 V0 · 40 GB".to_owned(), true, false),
        ]
    );
    let none = super::rules::offered(&[offer(LOSSLESS_CD, false), offer(V0, false)], None);
    assert!(none.iter().all(|(_, _, enabled, _)| *enabled));
}

#[test]
fn both_ways_of_sending_lossless_as_it_is_are_told_apart_and_one_of_them_is_checked() {
    let offers = [offer(LOSSLESS_AS_IS, true), offer(LOSSLESS_CD, true)];
    let names = |offers: &[DeviceFormatOffer], now| {
        super::rules::offered(offers, Some(&OpenValue::from(now)))
            .into_iter()
            .map(|(_, text, _, checked)| (text, checked))
            .collect::<Vec<_>>()
    };
    for (now, checked) in [
        (LOSSLESS_AS_IS, [true, false]),
        (LOSSLESS_CD, [false, true]),
    ] {
        let listed = names(&offers, now);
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
    let encode_offers = [offer(V0, true), offer(LOSSLESS_CD, true)];
    let listed = names(&encode_offers, V0);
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
    asks(&mut device, DeviceAttentionLevel::NeedsYou, &["conflict"]);
    let fake = Fake::with(vec![device]);
    fake.there().rows = vec![conflict(1), conflict(2)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click_in_state("way-out-conflict");
    let name: &'static str = Box::leak(format!("choose-device-{}", id(2)).into_boxed_str());
    open.click(name);
    let asked = open.fake.last("devices.resolve");
    assert_eq!(asked["planRevision"], json!(7));
    assert_eq!(
        asked["choices"],
        json!([{
            "syncActionId": SyncActionId::from(id(2)),
            "signature": "signature 2",
            "choice": "keep_device",
        }])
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
    open.heard(1, &[DeviceChange::Plan], None);
    open.settle();
    open.fake
        .refuse("devices.resolve", Some(refusal(ErrorCode::PlanStale, "")));
    open.act(|devices, cx| devices.resolve(None, DeviceChoice::KeepLibrary, cx));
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
    let choices = conflict.as_ref().map(super::changes::choices);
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
    let to_copy = |open: &mut Open| {
        open.look(|devices| {
            let open = devices.open.as_ref()?;
            let (detail, settings) = (open.detail.as_ref()?, devices.settings()?);
            let tiles = tiles::of(open, detail, settings, &[], &clock());
            tiles.first().map(|tile| tile.value.clone())
        })
    };
    assert_eq!(to_copy(&mut open).as_deref(), Some("2.6 GB"));
    open.click("skip-retags");
    // What the sync then comes to is what the tile and the bar say.
    assert_eq!(to_copy(&mut open).as_deref(), Some("2 GB"));
    open.click("device-main");
    assert_eq!(open.fake.last("devices.sync")["skipRetags"], json!(true));

    // With none there is nothing to skip.
    open.fake.change(1, |device| {
        if let Some(plan) = &mut device.plan {
            plan.counts.replace = Default::default();
        }
    });
    open.heard(1, &[DeviceChange::Plan], None);
    open.settle();
    assert!(!open.drawn("skip-retags"));
}

#[gpui::test]
fn what_does_not_fit_is_synced_only_once_the_cut_is_agreed_to(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    if let Some(plan) = &mut device.plan {
        plan.fits = false;
        plan.cut = DeviceAmount {
            albums: 12,
            tracks: 140,
            bytes: 8_000_000_000,
        };
    }
    if let Some(room) = &mut device.room {
        room.over_bytes = Some(8_000_000_000);
    }
    device.start.requires_accept_cut = true;
    asks(
        &mut device,
        DeviceAttentionLevel::NeedsYou,
        &["does_not_fit"],
    );
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("device-main");
    assert_eq!(open.fake.asked("devices.sync").len(), 0, "it asks first");
    // The ways out are in the state's card, which the page has no box for.
    assert!(!open.drawn("notice") && !open.drawn("cut-accept"));
    open.click_in_state("cut-rules");
    assert_eq!(open.view(), Some(View::Rules));
    assert!(!open.drawn("state-card"));
    open.click_in_state("cut-accept");
    let asked = open.fake.last("devices.sync");
    assert_eq!(
        (asked["acceptCut"].clone(), asked["beginAgain"].clone()),
        (json!(true), json!(false))
    );

    // One that fills by itself is synced as any other.
    open.fake.change(1, |device| {
        device.settings.when_full = DeviceWhenFull::Fill;
        device.start.requires_accept_cut = false;
        asks(device, DeviceAttentionLevel::None, &[]);
    });
    open.heard(1, &[DeviceChange::Settings], None);
    open.settle();
    assert!(!open.state_says("cut-accept"));
    open.click("device-main");
    assert_eq!(open.fake.asked("devices.sync").len(), 2);
}

#[gpui::test]
fn a_folder_is_added_for_what_it_is_for_and_is_opened(cx: &mut TestAppContext) {
    for (purpose, word, icon) in [
        (DevicePurpose::CarStereo, "car_stereo", Some("car_stereo")),
        (DevicePurpose::Phone, "phone", Some("phone")),
        (
            DevicePurpose::OtherPlayer,
            "other_player",
            Some("player.other"),
        ),
        (DevicePurpose::PlainCopy, "plain_copy", None),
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
            Some(DevicePurpose::CarStereo),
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

/// Does what the entry of a menu that says `text` does, as choosing it would.
fn choose(open: &mut Open, entries: Vec<Option<crate::menu::Entry>>, text: &str) -> bool {
    let run = entries.into_iter().flatten().find_map(|entry| match entry {
        crate::menu::Entry::Action {
            text: said, run, ..
        } if said == text => Some(run),
        _ => None,
    });
    let Some(run) = run else {
        return false;
    };
    open.cx.update(|window, cx| run(window, cx));
    open.settle();
    true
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
        "Icon…",
        "When Connected",
        "Ask to Sync",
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
            .filter(|(text, _)| {
                ["Rename", "Icon…", "Ask to Sync", "Ignore", "Forget…"].contains(&text.as_str())
            })
            .all(|(_, enabled)| !enabled)
    );
}

#[gpui::test]
fn a_server_that_syncs_no_devices_is_asked_nothing_and_offers_no_tab(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = Net::test_session(fake.client(), ServerRole::Unassigned);
    let mut open = open(fake, net, cx);
    open.heard(1, &[DeviceChange::State], None);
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
fn hub_gaining_and_losing_portable_sync_refreshes_tab_and_subscriptions(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    // Satellite starts connected to a hub without portable sync.
    let initial = Net::satellite(fake.client(), true);
    assert!(!initial.devices);
    let mut open = open(fake, initial, cx);
    let Some(client) = open.look(Devices::client) else {
        unreachable!("session holds client");
    };
    open.settle();
    assert!(!open.look(Devices::offered));
    assert!(open.fake.asked("devices.list").is_empty());

    // Hub gains portable sync without changing role (still Satellite).
    let gained = Arc::new(Net::satellite(Arc::clone(&client), true).with_devices());
    open.link.update(open.cx, |_, cx| {
        cx.emit(crate::link::LinkEvent::Restated(gained));
    });
    open.settle();
    assert!(open.look(Devices::offered));
    open.until(|fake| fake.asked("events.subscribe").len() == 1);
    assert!(open.drawn("device-name"));
    assert!(open.look(|devices| devices.list.is_some() && devices.open.is_some()));

    // Hub loses portable sync without changing role (still Satellite).
    let lost = Arc::new(Net::satellite(Arc::clone(&client), true));
    assert!(!lost.devices);
    open.link.update(open.cx, |_, cx| {
        cx.emit(crate::link::LinkEvent::Restated(lost));
    });
    open.settle();
    assert!(!open.look(Devices::offered));
    open.until(|fake| fake.asked("events.unsubscribe").len() == 1);
    assert!(open.look(|devices| devices.list.is_none() && devices.open.is_none()));
    assert!(!open.drawn("device-name"));
    // A late devices event arriving before unsubscribe completes is ignored.
    let list_asks = open.fake.asked("devices.list").len();
    open.heard(1, &[DeviceChange::State], Some(running(4, true)));
    open.settle();
    assert_eq!(open.fake.asked("devices.list").len(), list_asks);
    assert!(open.look(|devices| devices.percent(id(1)).is_none()));

    // Local reconnect after hub regains portable sync restores the tab and data.
    let reconnected = Arc::new(Net::satellite(open.fake.client(), true).with_devices());
    open.link.update(open.cx, |_, cx| {
        cx.emit(crate::link::LinkEvent::Away);
        cx.emit(crate::link::LinkEvent::Connected(reconnected));
    });
    open.settle();
    assert!(open.look(Devices::offered));
    assert!(open.drawn("device-name"));
    assert!(open.look(|devices| devices.list.is_some() && devices.open.is_some()));

    // Local reconnect after hub loses portable sync hides the tab and clears state.
    let reconnected_without = Arc::new(Net::satellite(open.fake.client(), true));
    open.link.update(open.cx, |_, cx| {
        cx.emit(crate::link::LinkEvent::Away);
        cx.emit(crate::link::LinkEvent::Connected(reconnected_without));
    });
    open.settle();
    assert!(!open.look(Devices::offered));
    assert!(open.look(|devices| devices.list.is_none() && devices.open.is_none()));
    assert!(!open.drawn("device-name"));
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
        Some("Player couldn’t be ejected, and isn’t safe to unplug.")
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
        DeviceActivity::Reading,
        DeviceActivity::Syncing,
        DeviceActivity::Ejecting,
    ] {
        device.device.activity = activity;
        assert_eq!(may_eject(&device, None), Some(false), "{activity:?}");
    }
    device.device.activity = DeviceActivity::Idle;
    device.device.connection.attached = false;
    assert_eq!(may_eject(&device, None), Some(false));
    assert_eq!(may_eject(&folder(1, "Folder"), None), None);
}

#[gpui::test]
fn a_folder_has_no_history_and_no_eject_and_a_player_that_logs_nothing_says_so_in_amber(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![folder(1, "Folder")]);
    let net = hub(&fake);
    let mut on_folder = open(fake, net, cx);
    for tile in ["tile-Changes", "tile-On device", "tile-Rules"] {
        assert!(on_folder.drawn(tile), "{tile}");
    }
    assert!(!on_folder.drawn("tile-History") && !on_folder.drawn("device-eject"));
    // Asked for all the same, it is where the device opened that is shown.
    on_folder.act(|devices, cx| devices.show(View::History, cx));
    assert_eq!(on_folder.view(), Some(View::Changes));
    assert!(on_folder.fake.asked("devices.plays").is_empty());
    // What a folder alone has is set beside its format, and its path is
    // behind its name, for the session that may see it.
    on_folder.click("tile-Rules");
    for control in ["device-purpose", "device-limit", "device-on-change"] {
        assert!(on_folder.drawn(control), "{control}");
    }
    on_folder.click("device-about");
    assert!(on_folder.drawn("about-Folder") && !on_folder.drawn("about-Firmware"));

    let mut device = player(1, "Player");
    if let Some(probe) = &mut device.probe {
        probe.logging = ritornel_contract::DeviceLogging::Off;
    }
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut on_player = open(fake, net, cx);
    assert!(on_player.drawn("tile-History"));
    on_player.click("tile-Rules");
    for control in ["device-purpose", "device-limit", "device-on-change"] {
        assert!(!on_player.drawn(control), "{control}");
    }
    // Said in the state's card, and nowhere on the page.
    assert!(!on_player.drawn("attention-logging_off") && !on_player.drawn("notice"));
    on_player.open_state();
    assert!(on_player.drawn("attention-logging_off"));
    let amber = gpui::Hsla::from(Status::Need.text());
    let quads = on_player.cx.update(|window, cx| {
        window.draw(cx).clear(cx);
        window
            .rendered_scene()
            .quads
            .iter()
            .filter_map(|quad| quad.background.as_solid())
            .collect::<Vec<_>>()
    });
    assert!(quads.contains(&amber), "in amber");
    // With its plays not wanted, none are lost.
    on_player
        .fake
        .change(1, |device| device.settings.read_plays = false);
    on_player.heard(1, &[DeviceChange::Settings], None);
    on_player.settle();
    assert!(!on_player.drawn("attention-logging_off"));
}

#[gpui::test]
fn plays_are_read_as_their_view_opens_and_more_are_read_when_asked_for(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.device.connection.attached = false;
    device.device.connect_by_at_ms = Some(crate::away::now_ms() + 3 * DAY);
    let fake = Fake::with(vec![device]);
    fake.there().plays = (0..150)
        .map(|n| {
            json!({
                "title": format!("Invented Song {n}"), "atMs": NOW,
                "delivery": { "type": "accepted" },
            })
        })
        .collect();
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.fake.asked("devices.plays").is_empty());
    // By when it is to be connected is its state, and why is in its card.
    assert!(open.state_says("attention-connect-by"));
    open.click("tile-History");
    assert!(open.drawn("play-row") && open.drawn("play-settings"));
    assert_eq!(open.fake.last("devices.plays")["limit"], json!(100));
    open.act(Devices::more_plays);
    let read = open.look(|devices| {
        let open = devices.open.as_ref()?;
        Some(open.plays.read.as_ref()?.1.len())
    });
    assert_eq!(read, Some(150));
    // New ones are read as they come.
    let before = open.fake.asked("devices.plays").len();
    open.heard(1, &[DeviceChange::Plays], None);
    open.settle();
    assert!(open.fake.asked("devices.plays").len() > before);

    // A failure keeps those that were read.
    open.fake
        .refuse("devices.plays", Some(refusal(ErrorCode::Internal, "")));
    open.heard(1, &[DeviceChange::Plays], None);
    open.settle();
    assert!(open.drawn("notice") && open.drawn("play-row"));
}

#[gpui::test]
fn the_files_that_are_not_ritornels_are_listed_in_the_musics_place(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().music = vec![on_it(1)];
    fake.there().unmanaged = vec![json!({ "path": "Podcasts/invented.mp3", "bytes": 9 })];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // Neither is read until what is on it is looked at.
    assert_eq!(open.view(), Some(View::Changes));
    assert!(open.fake.asked("devices.unmanaged").is_empty());
    assert!(open.fake.asked("devices.music").is_empty());
    open.click("tile-On device");
    assert!(open.drawn("music-group") && !open.drawn("unmanaged-file"));
    // How many there are is said on their chip, so they are read with it.
    assert_eq!(open.fake.asked("devices.unmanaged").len(), 1);
    open.click("filter-Other files");
    assert!(open.drawn("unmanaged-file") && !open.drawn("music-group"));
    open.click("filter-Music");
    assert!(!open.drawn("unmanaged-file") && open.drawn("music-group"));

    // A failure keeps those that were read, and is said where they are.
    open.fake
        .refuse("devices.unmanaged", Some(refusal(ErrorCode::Internal, "")));
    open.heard(1, &[DeviceChange::Plan], None);
    open.settle();
    assert!(!open.drawn("notice"));
    open.click("filter-Other files");
    assert!(open.drawn("notice") && open.drawn("unmanaged-file"));
}

#[gpui::test]
fn settings_are_shown_as_changed_and_sent_in_order_one_at_a_time(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("tile-History");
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
    open.heard(1, &[DeviceChange::State], None);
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

fn spec(n: u8, role: DeviceRole, is: Option<Predicate>) -> SyncRuleSpec {
    SyncRuleSpec {
        sync_rule_id: id(n).into(),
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
        unit: DeviceUnit::Albums,
        limit: None,
    }
}

fn descriptor(role: ServerRole, server_version: u32, hub_version: Option<u32>) -> Descriptor {
    Descriptor {
        server: PublicDescriptor {
            server_id: ServerId::from(id(90)),
            name: "Studio Mac".to_owned(),
            role,
            revision: 1,
            contract_version: server_version,
            min_contract_version: MIN_CONTRACT_VERSION,
            capabilities: vec!["devices".to_owned()],
            lists: ListSupport::for_server(role, server_version, hub_version),
            image_sizes: vec![300],
            limits: Limits {
                max_message_bytes: 1 << 20,
                max_page_rows: 200,
            },
            public_key: None,
            proof: None,
        },
        permissions: vec![Permission::LibraryRead, Permission::LibraryWrite],
        token_role: None,
        hub_permissions: (role == ServerRole::Satellite)
            .then(|| vec![Permission::LibraryRead, Permission::LibraryWrite]),
        hub_contract_version: hub_version,
        hub_min_contract_version: hub_version.map(|_| MIN_CONTRACT_VERSION),
        hub_capabilities: (role == ServerRole::Satellite).then(|| vec!["devices".to_owned()]),
    }
}

fn hello_net(fake: &Fake, desc: Descriptor) -> Net {
    let role = desc.server.role;
    fake.there().descriptor = Some(desc);
    let client = fake.client();
    let hello = crate::net::rt().block_on(client.hello(&HelloParams {
        presence: None,
        name: "ritornel-desktop-gpui".to_owned(),
        kind: ClientKind::Desktop,
        version: "0.2.0".to_owned(),
        contract_version: CONTRACT_VERSION,
        min_contract_version: MIN_CONTRACT_VERSION,
    }));
    assert!(hello.is_ok(), "fake hello failed: {hello:?}");
    match role {
        ServerRole::Satellite => Net::satellite(client, true).with_devices(),
        _ => Net::test_session(client, role).with_devices(),
    }
}

#[gpui::test]
fn newer_hub_locks_whole_list_rule_replacement_while_keeping_other_settings(
    cx: &mut TestAppContext,
) {
    // A newer hub adds an optional field inside a rule's query. Older clients
    // deserialize it as `OpenValue::Known` and silently drop the unknown field.
    let Ok(rule_with_future_field) = serde_json::from_value::<OpenValue<SyncRule>>(json!({
        "syncRuleId": SyncRuleId::from(id(12)),
        "role": "in_order",
        "list": "albums",
        "query": { "futureFlag": true },
        "unit": "albums",
        "albums": 1,
        "tracks": 9,
        "bytes": 90,
        "cut": { "albums": 0, "tracks": 0, "bytes": 0 },
    })) else {
        unreachable!("valid rule JSON with an unknown query field");
    };
    assert!(
        rule_with_future_field.known().is_some(),
        "unknown query fields silently deserialize into Known"
    );
    let first_rule: OpenValue<SyncRule> = SyncRule {
        spec: spec(11, DeviceRole::InOrder, None),
        amount: DeviceAmount::default(),
        cut: DeviceAmount::default(),
    }
    .into();
    let mut device = player(1, "Player");
    device.rules = vec![first_rule, rule_with_future_field];
    let fake = Fake::with(vec![device]);
    let net = hello_net(
        &fake,
        descriptor(ServerRole::Hub, CONTRACT_VERSION + 1, None),
    );
    let mut open = open(fake, net, cx);
    open.click("tile-Rules");

    assert!(open.drawn("rules-locked"), "rules should be locked");
    assert_eq!(open.look(Devices::rule_specs), None);
    assert!(!open.look(Devices::rules_readable));
    let down: &'static str = Box::leak(format!("down-{}", SyncRuleId::from(id(11))).into());
    open.click(down);
    open.act(|devices, cx| devices.set_rules(cx, |rules| rules.swap(0, 1)));
    open.settle();
    assert!(
        open.fake.asked("devices.set").is_empty(),
        "must not send whole-list rule replacement to a newer hub"
    );

    // Non-rule settings still work against the newer hub.
    open.act(|devices, cx| devices.rename("Pocket", cx));
    open.settle();
    let renamed = open.fake.last("devices.set");
    assert_eq!(renamed["name"], json!("Pocket"));
    assert!(renamed.get("rules").is_none());
}

#[gpui::test]
fn satellite_guards_rules_by_hub_contract_version_including_after_restate(cx: &mut TestAppContext) {
    let two_rules = || {
        let mut device = player(1, "Player");
        device.rules = vec![
            SyncRule {
                spec: spec(11, DeviceRole::InOrder, None),
                amount: DeviceAmount::default(),
                cut: DeviceAmount::default(),
            }
            .into(),
            SyncRule {
                spec: spec(12, DeviceRole::InOrder, None),
                amount: DeviceAmount::default(),
                cut: DeviceAmount::default(),
            }
            .into(),
        ];
        device
    };

    // 1. Current satellite linked to a newer hub: rules are locked.
    let fake = Fake::with(vec![two_rules()]);
    let net = hello_net(
        &fake,
        descriptor(
            ServerRole::Satellite,
            CONTRACT_VERSION,
            Some(CONTRACT_VERSION + 1),
        ),
    );
    let mut sat_newer_hub = open(fake, net, cx);
    sat_newer_hub.click("tile-Rules");
    assert!(sat_newer_hub.drawn("rules-locked"));
    assert_eq!(sat_newer_hub.look(Devices::rule_specs), None);
    assert!(!sat_newer_hub.look(Devices::rules_readable));
    sat_newer_hub.act(|devices, cx| devices.set_rules(cx, |rules| rules.swap(0, 1)));
    sat_newer_hub.settle();
    assert!(sat_newer_hub.fake.asked("devices.set").is_empty());

    // 2. Newer satellite linked to a current-version hub: rules remain editable,
    //    then lock and drop unsent queued rule edits once a `servers` event reports
    //    the hub upgraded to a newer contract version.
    let fake = Fake::with(vec![two_rules()]);
    let net = hello_net(
        &fake,
        descriptor(
            ServerRole::Satellite,
            CONTRACT_VERSION + 1,
            Some(CONTRACT_VERSION),
        ),
    );
    let mut sat = open(fake, net, cx);
    let Some(client) = sat.look(Devices::client) else {
        unreachable!("session holds client");
    };
    sat.click("tile-Rules");
    assert!(!sat.drawn("rules-locked"));
    assert!(sat.look(Devices::rules_readable));
    assert!(sat.look(Devices::rule_specs).is_some());

    // Hold the first `devices.set` (a rename) while queueing a rule reorder behind it.
    sat.fake.hold("devices.set", true);
    sat.act(|devices, cx| {
        devices.rename("Pocket", cx);
        devices.set_rules(cx, |rules| rules.swap(0, 1));
    });
    sat.until(|fake| fake.asked("devices.set").len() == 1);

    // Push a `servers` event upgrading the hub contract version on the live client,
    // then restate the session.
    let upgraded = ritornel_contract::ServersEvent {
        server: ritornel_contract::ServerInfo {
            server_id: ServerId::from(id(90)),
            name: "Studio Mac".to_owned(),
            role: ServerRole::Satellite,
            is_this_server: true,
            reachable: true,
            revision: 2,
        },
        capabilities: vec!["devices".to_owned()],
        hub_permissions: Some(vec![Permission::LibraryRead, Permission::LibraryWrite]),
        hub_contract_version: Some(CONTRACT_VERSION + 1),
        hub_min_contract_version: Some(MIN_CONTRACT_VERSION),
        hub_capabilities: Some(vec!["devices".to_owned()]),
    };
    let Some(sender) = sat.fake.there().events.clone() else {
        unreachable!("fake client holds event sender");
    };
    let Ok(params) = serde_json::to_value(Event::Servers(upgraded)) else {
        unreachable!("servers event serializes");
    };
    let frame = Frame::Notification(ritornel_contract::Notification {
        method: ritornel_contract::EVENT_METHOD.to_owned(),
        params: Some(params),
    });
    let sent = crate::net::rt().block_on(sender.send(frame.encode()));
    assert!(sent.is_ok(), "failed to push servers event: {sent:?}");
    sat.until(|_| client.descriptor().is_some_and(|desc| desc.hub_is_newer()));
    let restated = Arc::new(Net::satellite(Arc::clone(&client), true).with_devices());
    sat.link.update(sat.cx, |_, cx| {
        cx.emit(crate::link::LinkEvent::Restated(restated))
    });
    sat.fake.hold("devices.set", false);
    sat.settle();

    assert!(sat.drawn("rules-locked"));
    assert!(!sat.look(Devices::rules_readable));
    assert_eq!(sat.look(Devices::rule_specs), None);
    let sent = sat.fake.asked("devices.set");
    assert_eq!(sent.len(), 1, "queued rule edit must be dropped: {sent:?}");
    assert_eq!(sent[0]["name"], json!("Pocket"));
    assert!(sent[0].get("rules").is_none());
}

#[gpui::test]
fn unreadable_rule_shown_in_place_locks_only_the_rules(cx: &mut TestAppContext) {
    let object = |value: Value| value.as_object().cloned().unwrap_or_default();
    let readable = |n, role| -> OpenValue<SyncRule> {
        let (amount, cut) = (DeviceAmount::default(), DeviceAmount::default());
        SyncRule {
            spec: spec(n, role, None),
            amount,
            cut,
        }
        .into()
    };
    // A rule of a role, and a format of a codec, a newer hub adds.
    let later = object(json!({
        "syncRuleId": SyncRuleId::from(id(12)), "role": "shuffle", "list": "albums",
        "query": {}, "unit": "albums", "albums": 1, "tracks": 9, "bytes": 90,
        "cut": { "albums": 0, "tracks": 0, "bytes": 0 },
    }));
    let aac = object(json!({ "type": "encode", "target": { "type": "aac", "bitrateKbps": 256 } }));
    let mut device = player(1, "Player");
    device.rules = vec![
        readable(11, DeviceRole::InOrder),
        OpenValue::Unrecognized(later),
        readable(13, DeviceRole::Exclude),
    ];
    device.settings.format = OpenValue::Unrecognized(aac.clone());
    let fake = Fake::with(vec![device]);
    fake.there().formats = vec![
        offer(V0, true),
        DeviceFormatOffer {
            format: OpenValue::Unrecognized(aac.clone()),
            ..offer(V0, true)
        },
    ];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("tile-Rules");

    // The page loads, and the rule it cannot read is in its place.
    let roles = open.look(|devices| {
        let rules = devices.rules();
        rules
            .iter()
            .map(super::model::ShownRule::role)
            .collect::<Vec<_>>()
    });
    assert_eq!(
        roles,
        [Some(DeviceRole::InOrder), None, Some(DeviceRole::Exclude)]
    );
    let down: &'static str = Box::leak(format!("down-{}", SyncRuleId::from(id(11))).into());
    let (first, unreadable) = (open.place(down), open.place("rule-unreadable"));
    assert!(
        first
            .zip(unreadable)
            .is_some_and(|(first, then)| first.0 < then.0)
    );
    assert!(open.drawn("rules-locked"));

    // The rules are locked: nothing would send them without it.
    assert_eq!(open.look(Devices::rule_specs), None);
    assert!(!open.look(Devices::rules_readable));
    open.click(down);
    open.act(|devices, cx| devices.set_rules(cx, Vec::clear));
    open.settle();
    assert!(open.fake.asked("devices.set").is_empty());

    // Its name still changes.
    open.act(|devices, cx| devices.rename("Pocket", cx));
    open.settle();
    let renamed = open.fake.last("devices.set");
    assert_eq!(renamed["name"], json!("Pocket"));
    assert!(renamed.get("rules").is_none());

    // Its format reads as unknown; one it reads replaces it, chosen from a
    // menu that leaves out the one it cannot.
    let now = open.look(|devices| Some(devices.settings()?.format.clone()));
    let shown = now.as_ref().map(super::words::open_format);
    assert_eq!(shown.as_deref(), Some("Not known to this version"));
    let offers = open.look(|devices| Some(devices.open.as_ref()?.formats()?.to_vec()));
    let offers = offers.unwrap_or_default();
    assert_eq!(offers.len(), 2);
    let entries = super::rules::format_entries(id(1), &open.devices, &offers, now.as_ref());
    assert_eq!(entries.len(), 1);
    assert!(
        choose(&mut open, entries, "MP3 V0 · 40 GB"),
        "MP3 V0 is offered"
    );
    open.settle();
    let set = open.fake.last("devices.set");
    assert_eq!((&set["format"], set.get("rules")), (&json!(V0), None));
}

#[test]
fn rows_of_each_rule_grouped_under_it() {
    let mut device = player(1, "Player");
    let later = |id: Value| json!({ "syncRuleId": id, "role": "shuffle" });
    let object =
        |value: Value| OpenValue::Unrecognized(value.as_object().cloned().unwrap_or_default());
    let readable = SyncRule {
        spec: spec(11, DeviceRole::InOrder, None),
        amount: DeviceAmount::default(),
        cut: DeviceAmount::default(),
    };
    device.rules = vec![
        readable.into(),
        object(later(json!(SyncRuleId::from(id(12))))),
        object(later(json!(""))),
    ];
    let open = super::model::Open::for_tests(device.clone());
    let title =
        |group: &str| super::changes::group_title(&open, &device, DeviceGroupBy::Rule, group, None);
    // The hub names a rule's group by the rule's ID.
    assert_eq!(title(&format!("rule:{}", id(11))), "Everything");
    assert_eq!(
        title(&format!("rule:{}", id(12))),
        super::words::UNREADABLE_RULE
    );
    // An empty ID names no group, nor does a rule's ID elsewhere in one.
    assert_eq!(title("rule:none"), "Not in a rule");
    assert_eq!(title(&format!("album:{}", id(12))), "Not in a rule");
}

#[gpui::test]
fn rules_are_edited_whole_and_one_made_elsewhere_goes_back_as_it_came(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    // A filter of another version, which this client cannot read.
    let mut foreign = spec(11, DeviceRole::InOrder, Some(Predicate::NoRecord));
    if let Some(filter) = &mut foreign.query.filter {
        filter.version = 99;
    }
    device.rules = [
        foreign.clone(),
        spec(
            12,
            DeviceRole::InOrder,
            Some(Predicate::AddedWithin { days: 30 }),
        ),
        spec(13, DeviceRole::Exclude, None),
    ]
    .map(|spec| {
        SyncRule {
            spec,
            amount: DeviceAmount::default(),
            cut: DeviceAmount::default(),
        }
        .into()
    })
    .to_vec();
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("tile-Rules");
    assert!(open.drawn("rule-row") && open.drawn("wanted"));
    open.fake.hold("devices.set", true);
    let up: &'static str = Box::leak(format!("up-{}", SyncRuleId::from(id(12))).into_boxed_str());
    open.click(up);
    // The second stands on the first, though it is not answered yet. It is
    // removed from its dots, as its role is changed there.
    let page = open.page.clone();
    let excluded = spec(13, DeviceRole::Exclude, None);
    let entries = page.update(open.cx, |page, _| page.row_entries(&excluded));
    // Exclude rules omit Take while keeping Limit.
    let mut labels = Vec::new();
    for entry in entries.iter().flatten() {
        match entry {
            crate::menu::Entry::Action { text, .. } | crate::menu::Entry::Sub { text, .. } => {
                labels.push(text.clone());
            }
            crate::menu::Entry::Separator => {}
        }
    }
    assert!(!labels.iter().any(|t| t == "Take"));
    assert!(labels.iter().any(|t| t == "Limit"));
    assert!(choose(&mut open, entries, "Remove"), "Remove is offered");
    open.fake.hold("devices.set", false);
    open.settle();
    let sent = open.fake.asked("devices.set");
    let rule = |n| json!(SyncRuleId::from(id(n)));
    let ids = |set: &Value| -> Vec<Value> {
        set["rules"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|one| one["syncRuleId"].clone())
            .collect()
    };
    assert_eq!(
        sent.iter().map(ids).collect::<Vec<_>>(),
        [vec![rule(12), rule(11), rule(13)], vec![rule(12), rule(11)],]
    );
    // Consecutive queued rule edits chain expectedRulesRevision cleanly.
    assert_eq!(
        sent.iter()
            .map(|set| set["expectedRulesRevision"].clone())
            .collect::<Vec<_>>(),
        [json!(1), json!(2)]
    );
    assert_eq!(
        sent.last().map(|set| set["rules"][1].clone()),
        Some(json!(foreign))
    );
}

#[test]
fn a_rule_moves_among_those_of_its_role_alone() {
    let mut rules = vec![
        spec(1, DeviceRole::InOrder, None),
        spec(2, DeviceRole::Exclude, None),
        spec(3, DeviceRole::InOrder, None),
    ];
    let order = |rules: &[SyncRuleSpec]| {
        rules
            .iter()
            .map(|one| Id::from(one.sync_rule_id))
            .collect::<Vec<_>>()
    };
    super::rules::moved(&mut rules, id(1), false);
    assert_eq!(order(&rules), [id(3), id(2), id(1)]);
    // At the end of them there is nowhere further.
    super::rules::moved(&mut rules, id(1), false);
    super::rules::moved(&mut rules, id(2), true);
    assert_eq!(order(&rules), [id(3), id(2), id(1)]);
    super::rules::moved(&mut rules, id(1), true);
    assert_eq!(order(&rules), [id(1), id(2), id(3)]);
}

#[gpui::test]
fn a_group_opens_to_its_tracks_and_a_filter_lists_one_kind(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![
        track(1, SyncActionKind::Add),
        track(2, SyncActionKind::Add),
        track(3, SyncActionKind::Remove),
    ];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.toggle_group("album:one", cx));
    let tracks = open.look(|devices| {
        let rows = devices.open.as_ref()?.rows.data.as_ref()?;
        Some(rows.groups.get("album:one")?.rows.len())
    });
    assert_eq!(tracks, Some(3));
    open.click("filter-Remove");
    let asked = open.fake.last("devices.actions");
    assert_eq!(
        (asked["kind"].clone(), asked["groupBy"].clone()),
        (json!("remove"), json!("album"))
    );
    open.act(|devices, cx| devices.group(DeviceGroupBy::Rule, cx));
    assert_eq!(open.fake.last("devices.actions")["groupBy"], json!("rule"));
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
    // A click outside while a modal dialog (e.g. Lean back) is active must not
    // commit the rename RPC behind the modal.
    let modal = open.cx.update(|window, cx| {
        let h = cx.focus_handle();
        ritornel_ui::set_modal(Some(h.clone()), window, cx);
        h
    });
    open.cx.simulate_mouse_down(
        gpui::point(px(2.), px(2.)),
        gpui::MouseButton::Left,
        Modifiers::default(),
    );
    open.settle();
    assert!(
        open.fake.asked("devices.set").is_empty(),
        "outside click while modal is active must not send rename RPC"
    );
    assert!(open.drawn("device-field"));
    drop(modal);
    open.cx
        .update(|window, cx| ritornel_ui::set_modal(None, window, cx));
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
        .retain(|device| device.device.device_id != id(1).into());
    open.fake.hold_answered("devices.forget", false);
    open.settle();
    assert_eq!(open.said().as_deref(), Some("First is forgotten"));
    assert_eq!(
        open.fake.last("devices.forget")["deviceId"],
        json!(DeviceId::from(id(1)))
    );
    assert_eq!(open.chosen(), Some(id(2)));
    // What was being changed of it goes with it.
    assert!(!open.look(|devices| devices.keeps_changes(id(1))));
}

#[gpui::test]
fn an_ignored_device_offers_to_be_used_again(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.device.setup = DeviceSetup::Ignored;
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
        asks(device, DeviceAttentionLevel::Failed, &["read_failed"]);
    });
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.get").len(), get);
    assert!(open.fake.asked("devices.list").len() > list);
    assert_eq!(open.look(Devices::badge), Some(Status::Fail));
    page.update(open.cx, |page, cx| page.seen(true, cx));
    open.settle();
    assert_eq!(open.fake.asked("devices.get").len(), get + 1);
    assert!(open.state_says("attention-read_failed"));
}

#[gpui::test]
fn the_page_keeps_to_a_narrow_window_and_draws_its_bar_of_room(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player"), folder(2, "Folder")]);
    fake.there().rows = vec![track(1, SyncActionKind::Add)];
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
            "device-state",
            "device-about",
            "tile-History",
            "room-line",
            "room-free",
            "row-size",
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
    let state = |open: &Open| open.run().map(|run| (Id::from(run.sync_run_id), run.state));
    let ended = Some((id(3), SyncRunState::Ended));
    assert_eq!(state(&open), ended);
    // Of another run, and said before what was read.
    open.heard_at(1, 10, Some(running(4, true)));
    assert_eq!(state(&open), ended);
    // Of the run that ended, whatever it was said at.
    open.heard_at(1, 12, Some(running(3, true)));
    assert_eq!(state(&open), ended);
    // One that is newer is taken.
    open.heard_at(1, 12, Some(running(4, true)));
    assert_eq!(state(&open), Some((id(4), SyncRunState::Running)));
    // Not while the page is behind another, where nothing would end it.
    open.settle();
    let page = open.page.clone();
    page.update(open.cx, |page, cx| page.seen(false, cx));
    open.heard_at(1, 13, Some(running(5, true)));
    assert_ne!(open.run().map(|run| run.sync_run_id), Some(id(5).into()));
}

#[gpui::test]
fn a_read_answered_before_an_event_does_not_take_its_run_back(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.run = Some(running(4, true));
    device.device.activity = DeviceActivity::Syncing;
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
    assert_eq!(open.run().map(|run| run.sync_run_id), Some(id(5).into()));
    open.heard_at(1, 2, Some(running(6, true)));
    assert_eq!(open.run().map(|run| run.sync_run_id), Some(id(6).into()));
}

#[gpui::test]
fn progress_alone_is_taken_from_its_events_and_nothing_is_read(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.run = Some(running(4, true));
    device.device.activity = DeviceActivity::Syncing;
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
    run.state = SyncRunState::Stopping;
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
            .filter(|(device, _)| *device == json!(DeviceId::from(id(n))))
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
    ended_as(&mut device, 4, "cut_off", 3, 47);
    asks(&mut device, DeviceAttentionLevel::Failed, &["sync_cut_off"]);
    let fake = Fake::with(vec![device]);
    fake.there().run_rows = vec![failed(2, "cut_off")];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("no-plan") && open.drawn("filter-Failed"));
    assert!(!open.drawn("device-group"), "there is nothing to group");
    assert!(!open.drawn("filter-Add") && !open.drawn("skip-retags"));
    open.click_in_state("way-out-sync_cut_off");
    assert!(open.drawn("row-error"));
    // Back to all, there is no plan to list.
    open.click("filter-All");
    assert!(open.drawn("no-plan") && !open.drawn("row-error"));
}

#[gpui::test]
fn a_sync_that_begins_lists_everything_and_not_what_was_filtered(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![
        track(1, SyncActionKind::Add),
        track(2, SyncActionKind::Remove),
    ];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("filter-Remove");
    open.act(|devices, cx| devices.group(DeviceGroupBy::Track, cx));
    let total =
        |open: &Open| open.look(|devices| Some(devices.open.as_ref()?.rows.data.as_ref()?.total));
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
        DeviceActivity::Reading,
        DeviceActivity::Syncing,
        DeviceActivity::Ejecting,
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
    ended_as(&mut device, 4, "failed_in_part", 45, 47);
    device.rules = vec![
        SyncRule {
            spec: spec(
                11,
                DeviceRole::InOrder,
                Some(Predicate::Artists {
                    artist_ids: vec![id(20).into()],
                }),
            ),
            amount: DeviceAmount::default(),
            cut: DeviceAmount::default(),
        }
        .into(),
    ];
    let fake = Fake::with(vec![device]);
    fake.there().run_rows = vec![failed(2, "no_space")];
    for method in ["devices.actions", "albums.list"] {
        fake.refuse(method, Some(refusal(ErrorCode::Unavailable, "")));
    }
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.until(|fake| !fake.asked("albums.list").is_empty());
    for method in ["devices.actions", "albums.list"] {
        open.fake.refuse(method, None);
    }
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    assert!(open.drawn("filter-Failed"), "counted again");
    assert!(!open.drawn("notice"), "listed again");
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    open.until(|fake| fake.asked("albums.list").len() >= 2);

    // So is more of a list that is there already.
    open.fake
        .refuse("devices.actions", Some(refusal(ErrorCode::Unavailable, "")));
    open.act(Devices::more_rows);
    assert!(open.drawn("notice"));
    open.fake.refuse("devices.actions", None);
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    assert!(!open.drawn("notice"));
}

#[gpui::test]
fn a_menu_of_formats_that_waits_opens_only_where_it_was_asked_for(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.show(View::Rules, cx));
    let opened = Rc::new(std::cell::Cell::new(0));
    let waits = |open: &Open| {
        open.look(|devices| {
            devices
                .open
                .as_ref()
                .is_some_and(super::model::Open::formats_awaited)
        })
    };
    for (leaves, expected) in [(false, 1), (true, 1)] {
        // The plan moves, so that what was read ahead is not its own, and
        // the menu waits for what is: asked for once the device has been
        // read with its new plan.
        let read = open.fake.asked("devices.formats").len();
        open.fake.hold("devices.formats", true);
        open.fake.change(1, |device| {
            if let Some(plan) = &mut device.plan {
                plan.plan_revision += 1;
            }
        });
        open.heard(1, &[DeviceChange::Plan], None);
        open.until(|fake| fake.asked("devices.formats").len() == read + 1);
        let count = Rc::clone(&opened);
        open.devices.update(open.cx, |devices, cx| {
            devices.with_formats(cx, move |_, _| count.set(count.get() + 1));
            // A second ask, while they are read, is no second menu.
            devices.with_formats(cx, |_, _| unreachable!("one menu at a time"));
            if leaves {
                devices.show(View::Changes, cx);
            }
        });
        // One that was left waits no more.
        assert_eq!(waits(&open), !leaves);
        open.fake.hold("devices.formats", false);
        open.settle();
        assert_eq!(opened.get(), expected, "leaves {leaves}");
        assert!(!waits(&open));
    }
}

#[gpui::test]
fn a_group_that_is_gone_is_not_asked_for_again(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![track(1, SyncActionKind::Add)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.toggle_group("album:one", cx));
    open.act(|devices, cx| devices.toggle_group("album:gone", cx));
    let expanded = open.look(|devices| {
        let open = devices.open.as_ref()?;
        Some(open.rows.expanded.iter().cloned().collect::<Vec<_>>())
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
        |devices, cx| devices.resolve(None, DeviceChoice::Skip, cx),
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
    let offered = super::history::reminders(Some(21));
    assert!(offered.contains(&Some(21)) && offered.contains(&None));
    assert_eq!(super::history::reminders(Some(7)).len(), offered.len() - 1);
}

#[gpui::test]
fn a_play_log_that_is_too_long_keeps_a_sync_from_starting_and_says_the_ways_out(
    cx: &mut TestAppContext,
) {
    let mut device = player(1, "Player");
    asks(
        &mut device,
        DeviceAttentionLevel::NeedsYou,
        &["log_too_long"],
    );
    device.start.can_sync = false;
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.click("device-main");
    assert!(open.fake.asked("devices.sync").is_empty());
    open.click_in_state("way-out-log_too_long");
    assert_eq!(open.view(), Some(View::History));
    assert!(open.drawn("read-plays") && !open.drawn("way-out-log_too_long"));
    open.click("read-plays");
    assert_eq!(open.fake.last("devices.set")["readPlays"], json!(false));
    open.fake.change(1, |device| {
        device.settings.read_plays = false;
        device.start.can_sync = true;
        asks(device, DeviceAttentionLevel::None, &[]);
    });
    open.heard(1, &[DeviceChange::Plan], None);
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
        (ErrorCode::Conflict, "not_attached", "It isn’t connected."),
    ] {
        open.fake
            .refuse("devices.eject", Some(refusal(code, reason)));
        open.click("device-eject");
        assert!(
            open.said().is_some_and(
                |now| now.starts_with("Player wasn’t ejected. ") && now.contains(said)
            ),
            "{reason}"
        );
    }
    assert_eq!(
        words::eject_refusal(
            "Zune",
            &ritornel_client::Error::Call(Box::new(refusal(ErrorCode::Invalid, "not_ejectable"))),
        ),
        "Zune doesn’t need ejecting. Unplug it once it’s idle."
    );
}

// ------------------------------------------------- the page's four parts

/// An invented player with nothing to do.
fn up_to_date(n: u8, name: &str) -> DeviceDetail {
    let mut device = player(n, name);
    device.device.to_copy_bytes = Some(0);
    if let Some(plan) = &mut device.plan {
        plan.figures.to_copy_bytes = 0;
        plan.figures_skipping_retags.to_copy_bytes = 0;
        plan.counts = Default::default();
    }
    device
}

#[gpui::test]
fn a_device_opens_where_the_work_is_and_stays_where_a_tile_puts_it(cx: &mut TestAppContext) {
    let mut failed = up_to_date(3, "Failed");
    asks(&mut failed, DeviceAttentionLevel::Failed, &["read_failed"]);
    let fake = Fake::with(vec![
        player(1, "Pending"),
        up_to_date(2, "Up to date"),
        failed,
        new(player(4, "New")),
    ]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    for (n, opens_on) in [
        (1, View::Changes),
        (2, View::OnDevice),
        (3, View::Changes),
        (4, View::Rules),
    ] {
        open.act(|devices, cx| devices.choose(id(n), cx));
        assert_eq!(open.view(), Some(opens_on), "device {n}");
    }

    // Something to do that comes later moves nothing under the person.
    open.act(|devices, cx| devices.choose(id(2), cx));
    open.fake
        .change(2, |device| *device = player(2, "Up to date"));
    open.heard(2, &[DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::OnDevice));
    // A run that begins is where the work is, and when it ends the device
    // opens where it then stands.
    let run = |open: &mut Open, run: Option<SyncRun>, device: DeviceDetail| {
        open.fake.change(2, |there| *there = device);
        open.heard(2, &[DeviceChange::State], run);
        open.settle();
    };
    let mut syncing = player(2, "Up to date");
    syncing.run = Some(running(4, true));
    syncing.device.activity = DeviceActivity::Syncing;
    run(&mut open, Some(running(4, true)), syncing.clone());
    assert_eq!(open.view(), Some(View::Changes));
    run(&mut open, None, up_to_date(2, "Up to date"));
    assert_eq!(open.view(), Some(View::OnDevice));

    // A tile is where the person put it, whatever begins or ends.
    open.click("tile-Rules");
    run(&mut open, Some(running(5, true)), syncing);
    run(&mut open, None, up_to_date(2, "Up to date"));
    assert_eq!(open.view(), Some(View::Rules));
    // Until a sync is asked for here, which is then what is shown.
    open.fake
        .change(2, |device| *device = player(2, "Up to date"));
    open.heard(2, &[DeviceChange::Plan], None);
    open.settle();
    open.click("device-main");
    assert_eq!(open.view(), Some(View::Changes));
}

fn tiles_of(device: &DeviceDetail, run: Option<SyncRun>) -> Vec<Tile> {
    let mut open = super::model::Open::for_tests(device.clone());
    if let (Some(run), Some(detail)) = (run, &mut open.detail) {
        detail.run = Some(run);
    }
    let detail = open.detail.as_ref().unwrap_or(device);
    let rules: Vec<_> = device
        .rules
        .iter()
        .map(super::model::ShownRule::of)
        .collect();
    tiles::of(&open, detail, &device.settings, &rules, &clock())
}

/// A tile's figure and the words under it.
fn said_by(tiles: &[Tile], view: View) -> (&str, &str) {
    tiles
        .iter()
        .find(|tile| tile.view == view)
        .map_or(("", ""), |tile| (tile.value.as_str(), tile.sub.as_str()))
}

#[test]
fn the_tiles_say_how_each_part_stands_in_a_figure_and_a_few_words() {
    let pending = player(1, "Player");
    let tiles = tiles_of(&pending, None);
    let views: Vec<View> = tiles.iter().map(|tile| tile.view).collect();
    // What is done, what decides it, what came of it, and what is there.
    assert_eq!(
        views,
        [View::Changes, View::Rules, View::History, View::OnDevice]
    );
    assert_eq!(
        said_by(&tiles, View::Changes),
        ("2.6 GB", "to copy · about 4 min")
    );
    // What waits to be done is marked on Changes alone.
    let waits = |tiles: &[Tile]| -> Vec<View> {
        let waiting = tiles.iter().filter(|tile| tile.waits);
        waiting.map(|tile| tile.view).collect()
    };
    assert_eq!(waits(&tiles), [View::Changes]);
    // Sizes that are all known are not said to be about anything.
    let mut exact = pending.clone();
    if let Some(plan) = &mut exact.plan {
        plan.figures.exact = true;
    }
    assert_eq!(
        said_by(&tiles_of(&exact, None), View::Changes),
        ("2.6 GB", "to copy · 4 min")
    );
    // How long is not said where it is not known.
    if let Some(plan) = &mut exact.plan {
        plan.figures.estimated_ms = 0;
    }
    assert_eq!(
        said_by(&tiles_of(&exact, None), View::Changes),
        ("2.6 GB", "to copy")
    );
    assert_eq!(
        said_by(&tiles, View::OnDevice),
        ("2,104 albums", "24,000 tracks")
    );
    // With no rules, what is wanted is still what the plan says.
    assert_eq!(
        said_by(&tiles, View::Rules),
        ("None", "2,118 albums · 311 GB")
    );
    // Read at this moment, which is told by its time alone.
    let imported = said_by(&tiles, View::History).1;
    assert!(
        imported.starts_with("imported ") && !imported.contains("today"),
        "{imported}"
    );
    assert_eq!(said_by(&tiles, View::History).0, "0 plays");
    assert!(
        tiles
            .iter()
            .all(|tile| !tile.stale && tile.status.is_none())
    );

    // Nothing to do says what the last sync did, from the device's own
    // count of it.
    let done = up_to_date(1, "Player");
    assert_eq!(
        said_by(&tiles_of(&done, None), View::Changes),
        ("None", "last sync 46 tracks")
    );
    assert!(waits(&tiles_of(&done, None)).is_empty());
    let mut never = done.clone();
    never.device.last_sync = None;
    assert_eq!(
        said_by(&tiles_of(&never, None), View::Changes),
        ("None", "not synced yet")
    );
    let mut nothing = done.clone();
    ended_as(&mut nothing, 4, "complete", 0, 0);
    assert_eq!(
        said_by(&tiles_of(&nothing, None), View::Changes),
        ("None", "last sync no changes")
    );

    // A run says how much is written, and before its copy that nothing is.
    let copying = tiles_of(&pending, Some(running(4, true)));
    assert_eq!(
        said_by(&copying, View::Changes),
        ("500 MB", "of 2.6 GB · 7 min left")
    );
    // A run is doing what waited, and how long is left is said once it is
    // more than nothing.
    assert!(waits(&copying).is_empty());
    let mut ending = running(4, true);
    ending.eta_ms = Some(0);
    assert_eq!(
        said_by(&tiles_of(&pending, Some(ending)), View::Changes),
        ("500 MB", "of 2.6 GB")
    );
    let reading = tiles_of(&pending, Some(running(4, false)));
    assert_eq!(said_by(&reading, View::Changes), ("—", "of 2.6 GB"));
    let mut failing = running(4, true);
    failing.actions_failed = 2;
    let failing = tiles_of(&pending, Some(failing));
    assert_eq!(said_by(&failing, View::Changes), ("500 MB", "2 failed"));
    assert_eq!(
        failing.first().and_then(|tile| tile.status),
        Some(Status::Fail)
    );

    // What the last run left undone is the first thing to know of the next.
    let mut part = pending.clone();
    ended_as(&mut part, 4, "failed_in_part", 45, 47);
    let part = tiles_of(&part, None);
    // How long the next would take is still said after it.
    assert_eq!(
        said_by(&part, View::Changes),
        ("2.6 GB", "2 failed last time · about 4 min")
    );
    assert_eq!(
        part.first().and_then(|tile| tile.status),
        Some(Status::Fail)
    );

    // With nothing to copy, what else there is to do.
    let mut removes = done.clone();
    if let Some(plan) = &mut removes.plan {
        plan.counts.remove = read!(count(2, 600_000_000));
    }
    assert_eq!(
        said_by(&tiles_of(&removes, None), View::Changes),
        ("600 MB", "to remove · 2 tracks")
    );
    let mut conflicts = done.clone();
    if let Some(plan) = &mut conflicts.plan {
        plan.counts.conflict.tracks = 3;
    }
    assert_eq!(
        said_by(&tiles_of(&conflicts, None), View::Changes),
        ("3 files", "need a choice")
    );
    assert_eq!(waits(&tiles_of(&conflicts, None)), [View::Changes]);
    assert_eq!(waits(&tiles_of(&removes, None)), [View::Changes]);
    // Retags left for another day wait on no one.
    let mut skipped = super::model::Open::for_tests(done.clone());
    if let Some(plan) = skipped.detail.as_mut().and_then(|it| it.plan.as_mut()) {
        plan.counts.replace.tags = read!(count(30, 590_000_000));
    }
    let retagged = skipped.detail.clone().unwrap_or(done.clone());
    let retags = tiles::of(&skipped, &retagged, &done.settings, &[], &clock());
    assert_eq!(said_by(&retags, View::Changes), ("None", "retags skipped"));
    assert!(waits(&retags).is_empty());

    // A device that is away says what was last seen of it, quietly, and
    // one with no plan says there is none.
    let mut away = pending.clone();
    away.device.connection.attached = false;
    let away_tiles = tiles_of(&away, None);
    // How long it would take is known though it is away.
    assert_eq!(
        said_by(&away_tiles, View::Changes),
        ("2.6 GB", "to copy · about 4 min")
    );
    let stale: Vec<bool> = away_tiles.iter().map(|tile| tile.stale).collect();
    assert_eq!(stale, [true, false, false, true]);
    away.plan = None;
    assert_eq!(
        said_by(&tiles_of(&away, None), View::Changes),
        ("—", "worked out when connected")
    );

    // Rules count what is included, and say what does not fit in amber.
    let mut ruled = pending.clone();
    ruled.rules = [
        spec(11, DeviceRole::InOrder, None),
        spec(12, DeviceRole::Always, None),
        spec(13, DeviceRole::Exclude, None),
    ]
    .map(|spec| {
        SyncRule {
            spec,
            amount: DeviceAmount::default(),
            cut: DeviceAmount::default(),
        }
        .into()
    })
    .to_vec();
    assert_eq!(said_by(&tiles_of(&ruled, None), View::Rules).0, "2 rules");
    if let (Some(plan), Some(room)) = (&mut ruled.plan, &mut ruled.room) {
        plan.fits = false;
        room.over_bytes = Some(8_000_000_000);
    }
    let over = tiles_of(&ruled, None);
    assert_eq!(said_by(&over, View::Rules), ("2 rules", "8 GB too much"));
    assert_eq!(
        over.iter()
            .find(|tile| tile.view == View::Rules)
            .and_then(|tile| tile.status),
        Some(Status::Need)
    );

    // History says whether plays are imported, and how many were.
    let mut played = pending.clone();
    played.plays = Some(read!(
        json!({ "lastReadAtMs": NOW, "count": 214, "deliveries": [] })
    ));
    assert_eq!(
        said_by(&tiles_of(&played, None), View::History).0,
        "214 plays"
    );
    played.settings.read_plays = false;
    assert_eq!(
        said_by(&tiles_of(&played, None), View::History),
        ("Off", "plays not imported")
    );
    let mut unread = pending.clone();
    unread.plays = None;
    assert_eq!(
        said_by(&tiles_of(&unread, None), View::History),
        ("None", "not imported yet")
    );
    // A folder has none.
    let of_folder: Vec<View> = tiles_of(&folder(1, "Folder"), None)
        .iter()
        .map(|tile| tile.view)
        .collect();
    assert_eq!(of_folder, [View::Changes, View::Rules, View::OnDevice]);
}

#[gpui::test]
fn the_header_stays_put_while_the_part_shown_scrolls_under_it(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player"), player(2, "Second")]);
    fake.there().rows = (1..=60).map(|n| track(n, SyncActionKind::Add)).collect();
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.cx
        .simulate_window_resize(open.cx.window_handle(), size(px(1100.), px(700.)));
    open.act(|devices, cx| devices.group(DeviceGroupBy::Track, cx));
    let fixed = [
        "device-name",
        "device-main",
        "room",
        "tile-Changes",
        "tile-History",
    ];
    let before = fixed.map(|one| open.place(one));
    let row = open.place("row").map(|(top, _)| top);
    // The hairline under the header is the only thing drawn in its colour.
    let line = |open: &mut Open| {
        let hairline = gpui::Hsla::from(crate::theme::line());
        open.cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let quads = &window.rendered_scene().quads;
            quads
                .iter()
                .any(|quad| quad.background.as_solid() == Some(hairline))
        })
    };
    assert!(!line(&mut open), "nothing is under the header yet");

    let page = open.page.clone();
    page.update(open.cx, |page, cx| {
        page.top = 300.;
        cx.notify();
    });
    open.settle();
    assert!(line(&mut open), "what is scrolled under it is edged");
    assert_eq!(fixed.map(|one| open.place(one)), before);
    assert_eq!(
        open.place("row").map(|(top, _)| top),
        row.map(|top| top - px(300.))
    );
    // It is never scrolled past its end.
    page.update(open.cx, |page, cx| {
        page.top = 1e6;
        cx.notify();
    });
    open.settle();
    let most = page.read_with(open.cx, |page, _| (page.top, page.most()));
    assert!(most.0 > 300. && most.0 == most.1, "{most:?}");
    // The list ends above the window's edge with room to spare, and the
    // header's buttons keep clear of where Up next's rail is.
    let (body, last) = (open.place("device-body"), open.place("row"));
    assert!(
        body.zip(last)
            .is_some_and(|(body, last)| last.0 + last.1 < body.0 + body.1),
        "{body:?} {last:?}"
    );
    // Another part, or another device, starts at its top.
    open.click("tile-Rules");
    assert_eq!(page.read_with(open.cx, |page, _| page.top), 0.);
}

#[gpui::test]
fn the_column_says_how_far_each_sync_has_come(cx: &mut TestAppContext) {
    let mut syncing = player(2, "Second");
    syncing.device.activity = DeviceActivity::Syncing;
    let fake = Fake::with(vec![player(1, "First"), syncing]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let percent = |open: &Open, n| open.look(|devices| devices.percent(id(n)));
    let notifications = Rc::new(std::cell::Cell::new(0usize));
    let count = Rc::clone(&notifications);
    let _sub = open.cx.update(|_, cx| {
        cx.observe(&open.devices, move |_, _| {
            count.set(count.get() + 1);
        })
    });
    // Until its run is heard of, it is only known to be syncing.
    assert_eq!((percent(&open, 1), percent(&open, 2)), (None, None));
    let before = notifications.get();
    open.heard(2, &[DeviceChange::State], Some(running(4, true)));
    open.settle();
    assert_eq!(percent(&open, 2), Some(19), "500 MB of 2.6 GB");
    assert!(
        notifications.get() > before,
        "an unselected device's progress-only event must notify GPUI to redraw the sidebar"
    );
    // Before its copy there is nothing to measure it by.
    let mut reading = running(4, false);
    reading.bytes_total = 0;
    open.heard(2, &[DeviceChange::State], Some(reading));
    open.settle();
    assert_eq!(percent(&open, 2), None);
    // The one chosen says what its own run does.
    open.fake.change(1, |device| {
        device.run = Some(running(5, true));
        device.device.activity = DeviceActivity::Syncing;
    });
    open.heard(1, &[DeviceChange::State], Some(running(5, true)));
    open.settle();
    assert_eq!(percent(&open, 1), Some(19));
    // One that has ended is not said to be anywhere.
    open.heard(2, &[DeviceChange::State], Some(running(4, true)));
    open.fake.change(2, |device| {
        device.device.activity = DeviceActivity::Idle;
    });
    open.heard(2, &[DeviceChange::State], None);
    open.settle();
    assert_eq!(percent(&open, 2), None);
}

#[gpui::test]
fn the_music_on_it_is_read_once_it_is_looked_at_and_grouped_opened_and_paged(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![up_to_date(1, "Player"), player(2, "Second")]);
    fake.there().music = vec![on_it(1), on_it(2), on_it(3)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // It opens on what is on it, which is read as it does.
    assert_eq!(open.view(), Some(View::OnDevice));
    let asked = open.fake.last("devices.music");
    assert_eq!(
        (asked["groupBy"].clone(), asked["limit"].clone()),
        (json!("album"), json!(100))
    );
    assert!(asked["parentKey"].is_null());
    assert!(open.drawn("music-group") && !open.drawn("nested-row"));

    // A group opens to its tracks, and one that is gone is not asked for.
    open.act(|devices, cx| devices.toggle_music_group("album:one", cx));
    assert_eq!(
        open.fake.last("devices.music")["parentKey"],
        json!("album:one")
    );
    assert!(open.drawn("nested-row"));
    open.act(|devices, cx| devices.toggle_music_group("album:gone", cx));
    let music = |open: &Open| {
        open.look(|devices| {
            let open = devices.open.as_ref()?;
            let music = open.music.data.as_ref()?;
            Some((
                music.total,
                music.rows.len(),
                music.groups.get("album:one").map(|group| group.rows.len()),
                open.music.expanded.iter().cloned().collect::<Vec<_>>(),
            ))
        })
    };
    assert_eq!(
        music(&open),
        Some((1, 1, Some(3), vec!["album:one".to_owned()]))
    );

    // What changes on it is read again, one read at a time.
    let reads = open.fake.asked("devices.music").len();
    for _ in 0..8 {
        open.heard(1, &[DeviceChange::Music], None);
    }
    open.settle();
    let again = open.fake.asked("devices.music").len() - reads;
    // Each read is the rows and the open group's tracks.
    assert!((2..=4).contains(&again), "{again} calls");

    // Grouped otherwise it is read from the first again, and more of a
    // long list is read when asked for.
    open.act(|devices, cx| devices.group_music(DeviceGroupBy::Track, cx));
    assert_eq!(open.fake.last("devices.music")["groupBy"], json!("track"));
    assert_eq!(music(&open), Some((3, 3, None, Vec::new())));
    open.act(Devices::more_music);
    assert_eq!(open.fake.last("devices.music")["limit"], json!(200));

    // A failure keeps what was read, and says so with a way to try again.
    open.fake
        .refuse("devices.music", Some(refusal(ErrorCode::Internal, "")));
    open.heard(1, &[DeviceChange::Music], None);
    open.settle();
    assert!(open.drawn("notice") && open.drawn("row"));
    open.fake.refuse("devices.music", None);
    open.click("try-again");
    assert!(!open.drawn("notice") && open.drawn("row"));

    // One that is not looked at reads none of it, whatever changes.
    open.act(|devices, cx| devices.choose(id(2), cx));
    let reads = open.fake.asked("devices.music").len();
    open.heard(2, &[DeviceChange::Music], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.music").len(), reads);
}

#[gpui::test]
fn what_a_sync_would_still_do_to_the_music_on_it_is_a_pill_on_its_row(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![up_to_date(1, "Player")]);
    let mut removed = on_it(2);
    removed.pending = Some(read!(
        json!({ "kind": "remove", "reason": "not_wanted", "tracks": 1 })
    ));
    fake.there().music = vec![on_it(1), removed];
    // An album held in part, with more of it to come.
    fake.there().pending = Some(json!({ "kind": "add", "reason": "rule", "tracks": 4 }));
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("pill-Add") && !open.drawn("pill-Remove"));
    // By track, each says its own.
    open.act(|devices, cx| devices.group_music(DeviceGroupBy::Track, cx));
    assert!(open.drawn("pill-Remove") && !open.drawn("pill-Add"));
    // The plan moves, and with it what is pending.
    open.fake.there().music.truncate(1);
    let reads = open.fake.asked("devices.music").len();
    open.heard(1, &[DeviceChange::Plan], None);
    open.settle();
    assert!(open.fake.asked("devices.music").len() > reads);
    assert!(!open.drawn("pill-Remove"));
}

#[test]
fn what_is_pending_on_a_row_says_how_many_or_why() {
    let pending = |kind: Option<&str>, reason: Option<&str>, tracks: u64| {
        let pending = read!(json!({ "kind": kind, "reason": reason, "tracks": tracks }));
        move |on_device| words::pending(&pending, on_device)
    };
    // What is to be added is not on it yet, so it is always counted.
    assert_eq!(
        pending(Some("add"), Some("rule"), 4)(7).as_deref(),
        Some("4 to add")
    );
    // All of a row says why, and part of it says how many.
    assert_eq!(
        pending(Some("remove"), Some("not_wanted"), 7)(7).as_deref(),
        Some("no longer wanted")
    );
    assert_eq!(
        pending(Some("remove"), Some("not_wanted"), 2)(7).as_deref(),
        Some("2 to remove")
    );
    assert_eq!(
        pending(Some("replace"), Some("tags"), 3)(7).as_deref(),
        Some("3 to retag")
    );
    assert_eq!(
        pending(Some("replace"), Some("format"), 3)(7).as_deref(),
        Some("3 to replace")
    );
    assert_eq!(
        pending(Some("replace"), Some("format"), 7)(7).as_deref(),
        Some("format changed")
    );
    // Several kinds at once are only counted.
    assert_eq!(
        pending(None, None, 5)(7).as_deref(),
        Some("5 tracks to change")
    );
}

#[test]
fn a_runs_line_says_its_step_and_while_it_copies_how_far_it_has_come() {
    use ritornel_contract::SyncStepName as Step;
    let copying = running(4, true);
    assert_eq!(words::step(&copying), Some(&Step::Copy));
    assert_eq!(
        words::progress(&copying),
        "3 of 47 changes · 500 MB of 2.6 GB · 5 MB/s · 7 min left"
    );
    assert_eq!(super::room::share(&copying), 500. / 2_600.);
    let mut bare = copying.clone();
    (bare.rate_bytes_per_sec, bare.eta_ms, bare.bytes_total) = (None, None, 0);
    // A zero-byte copy run (removals or in-place retags) omits bytes from its
    // line and measures the bar by actions instead.
    assert_eq!(words::progress(&bare), "3 of 47 changes");
    assert_eq!(super::room::share(&bare), 3. / 47.);
    let mut empty = bare.clone();
    empty.actions_total = 0;
    assert_eq!(super::room::share(&empty), 0.);
    let mut still = copying.clone();
    (still.rate_bytes_per_sec, still.eta_ms) = (Some(0), Some(0));
    assert_eq!(
        words::progress(&still),
        "3 of 47 changes · 500 MB of 2.6 GB"
    );

    let reading = running(4, false);
    assert_eq!(words::step(&reading), Some(&Step::Read));
    let mut said = std::collections::HashSet::new();
    for step in [
        Step::Read,
        Step::Plan,
        Step::BeginAgain,
        Step::Copy,
        Step::Finish,
    ] {
        said.insert(words::step_words(Some(&step), false));
    }
    assert_eq!(said.len(), 5);
    assert_eq!(words::step_words(Some(&Step::Copy), true), "Stopping");
    // Between two steps it is about to begin the next, and after the last
    // it is finishing.
    let mut between = copying;
    for step in &mut between.steps {
        if step.step == Step::Copy {
            step.state = ritornel_contract::SyncStepState::Done;
        }
    }
    assert_eq!(words::step(&between), Some(&Step::Finish));
    between.steps.clear();
    assert_eq!(words::step_words(words::step(&between), false), "Finishing");
}

#[gpui::test]
fn a_device_just_ejected_is_safe_to_unplug_until_five_minutes_have_passed(cx: &mut TestAppContext) {
    let mut ejected = up_to_date(1, "Player");
    ejected.device.connection.attached = false;
    ejected.device.connection.ejected_at_ms = Some(NOW - 60_000);
    let fake = Fake::with(vec![ejected, up_to_date(2, "Second")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // The page's clock is the test's.
    let now = Rc::new(std::cell::Cell::new(NOW));
    let read = Rc::clone(&now);
    let page = open.page.clone();
    page.update(open.cx, |page, cx| {
        page.with_clock(move || Clock {
            now: read.get(),
            ..clock()
        });
        cx.notify();
    });
    open.settle();
    let green = gpui::Hsla::from(crate::theme::ok_tint());
    let said_safe = |open: &mut Open| {
        open.cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            let quads = &window.rendered_scene().quads;
            quads
                .iter()
                .any(|quad| quad.background.as_solid() == Some(green))
        })
    };
    assert!(said_safe(&mut open), "its pill is green");
    assert!(open.drawn("device-away"), "and says when it was ejected");
    let until = page.read_with(open.cx, |page, _| {
        page.safe.as_ref().map(|(until, _)| *until)
    });
    assert_eq!(until, Some(NOW - 60_000 + words::SAFE_TO_UNPLUG_MS));

    // Nothing is heard from the server as the five minutes run out: the
    // page draws itself again.
    let wait = Duration::from_millis(4 * 60_000);
    now.set(NOW + 4 * 60_000);
    open.cx.executor().advance_clock(wait);
    open.cx.run_until_parked();
    assert!(open.cx.refresh().is_ok());
    assert!(!said_safe(&mut open), "and is then only not connected");
    assert!(open.drawn("device-away"), "still with when it was ejected");
    assert!(page.read_with(open.cx, |page, _| page.safe.is_none()));
}

#[gpui::test]
fn what_a_state_asks_for_is_in_a_card_opened_from_its_pill_and_forgetting_is_asked_on_the_page(
    cx: &mut TestAppContext,
) {
    let mut asking = player(1, "Player");
    asks(
        &mut asking,
        DeviceAttentionLevel::NeedsYou,
        &["many_changes"],
    );
    if let Some(probe) = &mut asking.probe {
        probe.notes = vec![DeviceProbeNote::DatabaseManual];
    }
    let fake = Fake::with(vec![asking, up_to_date(2, "Quiet")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // Nothing of it is on the page until it is asked for.
    assert!(!open.drawn("notice") && !open.drawn("state-card"));
    let below = ["room", "tile-Changes", "device-body"].map(|one| open.place(one));
    open.open_state();
    assert!(open.drawn("attention-many_changes") && open.drawn("note-0"));
    // It lies over the page and moves nothing.
    assert_eq!(
        ["room", "tile-Changes", "device-body"].map(|one| open.place(one)),
        below
    );
    // A click anywhere else puts it away, and so does its pill's own.
    open.click("device-name");
    assert!(!open.drawn("state-card"));
    open.open_state();
    open.click("device-state");
    assert!(!open.drawn("state-card"));

    // What is known of the device is behind the mark beside when it synced.
    open.click("device-about");
    assert!(open.drawn("about-card") && open.drawn("about-Firmware"));
    // Esc closes the About card, and also closes the State card, via the
    // card's own OverlayHost focus scope.
    open.cx.simulate_keystrokes("escape");
    open.settle();
    assert!(!open.drawn("about-card"));
    // Clicking outside an open card dismisses it without clicking through to
    // controls underneath; opening the next card works on the following click.
    open.click("device-about");
    assert!(open.drawn("about-card"));
    open.click("device-state");
    assert!(!open.drawn("about-card") && !open.drawn("state-card"));
    open.click("device-state");
    assert!(open.drawn("state-card") && !open.drawn("about-card"));
    open.cx.simulate_keystrokes("escape");
    open.settle();
    assert!(!open.drawn("state-card"));
    open.click("device-state");
    assert!(open.drawn("state-card"));

    // Forgetting is asked on the page itself, where it cannot be missed.
    let page = open.page.clone();
    page.update(open.cx, DevicesPage::ask_to_forget);
    open.settle();
    assert!(open.drawn("forget") && !open.drawn("state-card"));
    open.click("forget-cancel");

    // A state with nothing more to say opens nothing.
    open.act(|devices, cx| devices.choose(id(2), cx));
    open.click("device-state");
    assert!(!open.drawn("state-card"));
}

#[test]
fn the_main_button_waits_for_a_live_plan_and_an_idle_device() {
    let device = player(1, "Player");
    let of = |device: &DeviceDetail| MainButton::of(device, None, false);
    assert_eq!(
        of(&device),
        MainButton {
            does: Primary::Sync,
            enabled: true,
            busy: false
        }
    );
    type Change = fn(&mut DeviceDetail);
    let not_now: [Change; 3] = [
        |device| device.start.can_sync = false,
        |device| device.start.requires_accept_cut = true,
        |device| {
            device.device.connection.problem = Some(DeviceProblem {
                reason: DeviceProblemReason::RootUnbound,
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
    let mut behind = device.clone();
    behind.start.requires_begin_again = true;
    assert_eq!(
        of(&behind),
        MainButton {
            does: Primary::StartFresh,
            enabled: true,
            busy: false,
        }
    );
    assert_eq!(of(&behind).label(), "Start fresh");
    // Skipping retags on a retags-only plan disables Sync.
    let mut retags_only = device.clone();
    if let Some(plan) = &mut retags_only.plan {
        plan.counts.add = Default::default();
        plan.counts.remove = Default::default();
    }
    assert!(!MainButton::of(&retags_only, None, true).enabled);
    let starting = MainButton::of(&device, Some(Doing::Starting), false);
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
        run.state = ritornel_contract::SyncRunState::Stopping;
    }
    assert!(of(&run).busy && !of(&run).enabled);
}

#[test]
fn the_badge_is_the_worst_of_what_they_ask_for_and_the_column_has_an_order() {
    let mut need = player(1, "b");
    asks(&mut need, DeviceAttentionLevel::NeedsYou, &["conflict"]);
    let mut fail = player(2, "a");
    asks(&mut fail, DeviceAttentionLevel::Failed, &["read_failed"]);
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
    ignored.device.setup = DeviceSetup::Ignored;
    let all = [
        ignored.device,
        folder(5, "A folder").device,
        need.device,
        fail.device,
    ];
    let names: Vec<&str> = in_order(&all).iter().map(|one| one.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "A folder", "0"]);
}

/// A state's mark and what the column says of it.
fn column(state: &words::State) -> (Mark, &str) {
    (state.mark, state.column())
}

#[test]
fn a_devices_state_says_what_it_does_then_what_is_wrong_then_where_it_is() {
    let clock = clock();
    let say = |device: &DeviceDetail| words::state(&device.device, &clock);
    let read = |device: &DeviceDetail| words::state_read(device, false, &clock);
    let mut device = player(1, "Player");
    // What waits to be synced is amber: green is for what is done.
    assert_eq!(
        column(&say(&device)),
        (Mark::here(Status::Need), "2.6 GB to sync")
    );
    // Beside its name it is a word, since the tiles say how much.
    let pending = read(&device);
    assert_eq!(
        (pending.mark, pending.words.as_str(), pending.column()),
        (
            Mark::here(Status::Need),
            "Changes pending",
            "2.6 GB to sync"
        )
    );
    device.device.to_copy_bytes = Some(0);
    if let Some(plan) = &mut device.plan {
        plan.figures.to_copy_bytes = 0;
        plan.counts.add = Default::default();
        plan.counts.replace = Default::default();
        device.device.counts = Some(plan.counts);
    }
    // With `counts` on `Device`, the list and the read detail agree:
    // removals-only says how many tracks to remove, and an empty plan is green
    // "Up to date" whether selected or not.
    assert_eq!(say(&device), read(&device));
    assert_eq!(
        (
            say(&device).mark,
            say(&device).words.as_str(),
            say(&device).column()
        ),
        (
            Mark::here(Status::Need),
            "Changes pending",
            "2 tracks to remove"
        )
    );
    // Retags or conflicts with zero bytes to copy and zero removals say
    // "Changes pending" in both the column and the pill.
    let mut retags_only = device.clone();
    if let Some(plan) = &mut retags_only.plan {
        plan.counts.remove = Default::default();
        plan.counts.replace.tags.tracks = 4;
        retags_only.device.counts = Some(plan.counts);
    }
    assert_eq!(say(&retags_only), read(&retags_only));
    assert_eq!(
        (
            say(&retags_only).mark,
            say(&retags_only).words.as_str(),
            say(&retags_only).column()
        ),
        (
            Mark::here(Status::Need),
            "Changes pending",
            "Changes pending"
        )
    );
    // Skipping retags on a retags-only plan shows a quiet state rather than
    // an amber "Changes pending" pill.
    let skipped = words::state_read(&retags_only, true, &clock);
    assert_eq!(
        (skipped.mark, skipped.words.as_str()),
        (Mark::here(Status::Quiet), "Retags skipped")
    );
    // Neutral ReplayGain waiting keeps a quiet state without an amber badge.
    let mut waiting_rg = device.clone();
    waiting_rg.plan = None;
    asks(
        &mut waiting_rg,
        DeviceAttentionLevel::None,
        &["replay_gain_unread"],
    );
    assert_eq!(
        column(&say(&waiting_rg)),
        (Mark::here(Status::Quiet), "Waiting for the library")
    );
    // Defensive fallback when a server omits `counts` while sending zero bytes.
    let mut without_counts = device.clone();
    without_counts.device.counts = None;
    assert_eq!(
        column(&say(&without_counts)),
        (Mark::here(Status::Quiet), "Nothing to copy")
    );
    if let Some(plan) = &mut device.plan {
        plan.counts.remove.tracks = 0;
        device.device.counts = Some(plan.counts);
    }
    assert_eq!(say(&device), read(&device));
    assert_eq!(
        column(&say(&device)),
        (Mark::here(Status::Ok), "Up to date")
    );
    // With no plan yet (or a spent plan), it is only known to be here.
    let mut unplanned = device.clone();
    unplanned.plan = None;
    unplanned.device.to_copy_bytes = None;
    unplanned.device.counts = None;
    assert_eq!(say(&unplanned), read(&unplanned));
    assert_eq!(
        column(&read(&unplanned)),
        (Mark::here(Status::Quiet), "Connected")
    );

    device.device.connection.attached = false;
    assert_eq!(
        column(&say(&device)),
        (Mark::away(Status::Quiet), "Not connected")
    );
    device.device.connect_by_at_ms = Some(NOW + 3 * DAY);
    let by = say(&device);
    assert_eq!(by.mark, Mark::away(Status::Need));
    assert!(
        by.words.starts_with("Connect by ") && !by.words.contains(" at "),
        "{by:?}"
    );
    // Past the scrobble window, the reminder stays amber and warns it is overdue.
    device.device.connect_by_at_ms = Some(NOW - DAY);
    assert_eq!(
        column(&say(&device)),
        (Mark::away(Status::Need), "Time to connect it")
    );

    asks(&mut device, DeviceAttentionLevel::Failed, &["logging_off"]);
    assert_eq!(
        column(&say(&device)),
        (Mark::here(Status::Fail), "Plays are being lost")
    );
    device.device.setup = DeviceSetup::Ignored;
    assert_eq!(say(&device).words, "Ignored");
    device.device.activity = DeviceActivity::Reading;
    assert_eq!(
        column(&say(&device)),
        (Mark::here(Status::Working), "Reading…")
    );
    assert_eq!(say(&new(player(1, "New"))).words, "Not set up");

    // A sync is a word beside the name, and in the column how far it has
    // come once that can be said.
    let mut syncing = player(1, "Player");
    syncing.device.activity = DeviceActivity::Syncing;
    let state = read(&syncing);
    assert_eq!(
        (state.mark, state.words.as_str(), state.column()),
        (Mark::here(Status::Working), "Syncing", "Syncing…")
    );
    assert_eq!(words::syncing(Some(19)), "Syncing · 19%");
    assert_eq!(words::syncing(None), "Syncing…");
}

#[test]
fn a_device_that_was_ejected_is_safe_to_unplug_for_five_minutes_and_then_not_connected() {
    let mut clock = clock();
    let mut device = player(1, "Player");
    device.device.connection.attached = false;
    device.device.connection.since_at_ms = Some(NOW - 60_000);
    device.device.connection.ejected_at_ms = Some(NOW - 60_000);
    // Whatever else is to be said of it, for as long as it is in the hand.
    asks(&mut device, DeviceAttentionLevel::Failed, &["sync_failed"]);
    let safe = words::state_read(&device, false, &clock);
    assert_eq!(
        (safe.mark, safe.words.as_str(), safe.ejected),
        (Mark::here(Status::Ok), "Safe to unplug", true)
    );
    assert_eq!(words::state(&device.device, &clock), safe);
    let ejected = words::away(&device.device, &safe, &clock);
    assert!(
        ejected
            .as_ref()
            .is_some_and(|said| said.starts_with("Ejected today at ")),
        "{ejected:?}"
    );
    assert_eq!(
        words::safe_until(&device.device),
        Some(NOW - 60_000 + words::SAFE_TO_UNPLUG_MS)
    );

    // To the millisecond: five minutes after it was ejected it is only away.
    asks(&mut device, DeviceAttentionLevel::None, &[]);
    clock.now = NOW - 60_000 + words::SAFE_TO_UNPLUG_MS - 1;
    assert!(words::state(&device.device, &clock).ejected);
    clock.now += 1;
    let after = words::state_read(&device, false, &clock);
    assert_eq!(
        (after.mark, after.words.as_str(), after.ejected),
        (Mark::away(Status::Quiet), "Not connected", false)
    );
    // When it was ejected is still said beside it.
    assert_eq!(words::away(&device.device, &after, &clock), ejected);

    // One pulled out without being ejected was never safe, and says since
    // when it has been away where that is known.
    device.device.connection.ejected_at_ms = None;
    clock.now = NOW;
    let pulled = words::state_read(&device, false, &clock);
    assert_eq!(
        (pulled.words.as_str(), pulled.ejected),
        ("Not connected", false)
    );
    assert_eq!(words::safe_until(&device.device), None);
    let since = words::away(&device.device, &pulled, &clock);
    assert!(
        since
            .as_ref()
            .is_some_and(|said| said.starts_with("since today at ")),
        "{since:?}"
    );
    device.device.connection.since_at_ms = None;
    assert_eq!(words::away(&device.device, &pulled, &clock), None);
    // Under another state, that it is away is said beside it.
    let unset = new(device.clone());
    let state = words::state_read(&unset, false, &clock);
    assert_eq!(
        words::away(&unset.device, &state, &clock).as_deref(),
        Some("Not connected")
    );

    // One that is back is as any other that is here.
    device.device.connection.attached = true;
    device.device.connection.ejected_at_ms = Some(NOW);
    assert_eq!(words::safe_until(&device.device), None);
    assert_eq!(words::away(&device.device, &pulled, &clock), None);
}

#[test]
fn every_typed_code_in_the_contract_has_distinct_plain_text() {
    use DeviceAttentionCode as Attn;
    use SyncActionErrorCode as ErrCode;
    let attention_codes = [
        Attn::DoesNotFit,
        Attn::Conflict,
        Attn::ManyChanges,
        Attn::PathsBlocked,
        Attn::RecordBehind,
        Attn::StorageChanged,
        Attn::AnotherDevices,
        Attn::AskToSync,
        Attn::Connect,
        Attn::RootUnbound,
        Attn::ReplayGainUnread,
        Attn::LogTooLong,
        Attn::SyncFailed,
        Attn::SyncFailedInPart,
        Attn::SyncCutOff,
        Attn::ReadFailed,
        Attn::BadRule,
        Attn::LoggingOff,
    ];
    let mut said = std::collections::HashSet::new();
    for code in &attention_codes {
        let (what, then) = words::attention(code);
        assert!(!then.contains('_') && what.ends_with('.'), "{code:?}");
        said.insert(what);
    }
    assert_eq!(
        said.len(),
        attention_codes.len(),
        "each attention code has its own headline"
    );
    assert_eq!(
        words::attention_status(DeviceAttentionLevel::Failed),
        Status::Fail
    );
    assert_eq!(
        words::attention_status(DeviceAttentionLevel::NeedsYou),
        Status::Need
    );
    assert_eq!(
        words::attention_status(DeviceAttentionLevel::None),
        Status::Quiet
    );

    let error_codes = [
        ErrCode::Undecided,
        ErrCode::Blocked,
        ErrCode::SkipRetags,
        ErrCode::NoSpace,
        ErrCode::PathTaken,
        ErrCode::ChangedOnDevice,
        ErrCode::MasterGone,
        ErrCode::MasterUnavailable,
        ErrCode::NoEncoder,
        ErrCode::CoverUnavailable,
        ErrCode::PrepareFailed,
        ErrCode::ReadFailed,
        ErrCode::WriteFailed,
        ErrCode::DigestMismatch,
        ErrCode::Stopped,
        ErrCode::CutOff,
        ErrCode::NotAuthorized,
        ErrCode::NoTrack,
        ErrCode::EpochEnded,
    ];
    let texts: std::collections::HashSet<_> =
        error_codes.iter().map(|code| words::error(code)).collect();
    assert_eq!(texts.len(), error_codes.len());

    // Every refusal word has user-facing copy.
    for refusal in [
        ErrorReason::Busy,
        ErrorReason::NotAttached,
        ErrorReason::NotRead,
        ErrorReason::Ignored,
        ErrorReason::FolderTaken,
        ErrorReason::LogTooLong,
        ErrorReason::Signature,
        ErrorReason::RulesStale,
        ErrorReason::ActionsExpired,
        ErrorReason::ReplayGainUnread,
        ErrorReason::HubUnreachable,
        ErrorReason::NoDevices,
        ErrorReason::NotBuilt,
    ] {
        assert!(words::refused(refusal.clone()).is_some(), "{refusal}");
    }
}

/// A player whose database is updated by hand, connected before its last run.
fn database_manual(name: &str) -> DeviceDetail {
    let mut device = player(1, name);
    if let Some(probe) = &mut device.probe {
        probe.notes = vec![DeviceProbeNote::DatabaseManual];
    }
    device.device.connection.since_at_ms = Some(NOW - 60_000);
    ended_as(&mut device, 4, "complete", 46, 46);
    device
}

#[test]
fn a_player_a_run_wrote_to_says_to_update_its_database() {
    let hint = Some("On the player: Database → Update Now");
    let mut device = database_manual("Player");
    assert_eq!(words::after_sync(&device, true), hint);
    assert_eq!(words::after_sync(&device, false), None);
    device.run = Some(running(5, true));
    assert_eq!(words::after_sync(&device, true), None);
    // It updates its database by itself, or keeps none.
    assert_eq!(words::after_sync(&player(1, "Player"), true), None);
    device.run = None;
    device.probe = None;
    assert_eq!(words::after_sync(&device, true), None);
}

#[gpui::test]
fn ejecting_a_player_written_to_since_it_was_connected_says_to_update_its_database(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![database_manual("Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let hint = Some("Player is safe to unplug. On the player: Database → Update Now");
    let plain = Some("Player is safe to unplug");
    let mut ejecting = |change: fn(&mut DeviceDetail)| {
        open.fake.change(1, change);
        open.heard(1, &[DeviceChange::State], None);
        open.settle();
        open.said.borrow_mut().clear();
        open.click("device-eject");
        open.said()
    };
    assert_eq!(ejecting(|_| {}).as_deref(), hint);
    // Runs that write nothing are the last since, and what was written is
    // still there.
    for outcome in [
        (|device| ended_as(device, 5, "complete", 0, 0)) as fn(&mut DeviceDetail),
        |device| ended_as(device, 6, "failed", 0, 47),
        |device| ended_as(device, 7, "not_started", 0, 0),
    ] {
        assert_eq!(ejecting(outcome).as_deref(), hint);
    }
    // Connected again, nothing has been written since, until something is.
    let again = |device: &mut DeviceDetail| {
        device.device.connection.since_at_ms = Some(NOW + 1);
    };
    assert_eq!(ejecting(again).as_deref(), plain);
    let part = |device: &mut DeviceDetail| {
        ended_as(device, 8, "stopped", 4, 47);
        device.device.connection.since_at_ms = Some(NOW);
    };
    assert_eq!(ejecting(part).as_deref(), hint);
}

#[test]
fn a_last_sync_says_when_it_ended_and_how_far_it_came_where_that_was_not_all_the_way() {
    let clock = clock();
    let mut device = player(1, "Player");
    let at = crate::settings::words::when(NOW - DAY, &clock);
    // What it did when it did everything is the Changes tile's to say.
    assert_eq!(
        words::last_run(&device, &clock),
        format!("Last synced {at}")
    );
    let mut ended = |outcome: &str, done, total| {
        ended_as(&mut device, 4, outcome, done, total);
        asks(&mut device, DeviceAttentionLevel::Failed, &["sync_failed"]);
        words::last_run(&device, &clock)
    };
    let part = ended("failed_in_part", 45, 47);
    assert!(
        part.starts_with("Last synced today") && part.ends_with("· 45 of 47 done, 2 failed"),
        "{part}"
    );
    let cut_off = ended("cut_off", 4, 47);
    assert!(
        cut_off.starts_with("Cut off today") && cut_off.ends_with("· 4 of 47 done"),
        "{cut_off}"
    );
    assert!(ended("stopped", 4, 47).starts_with("Stopped today"));
    // One that had nothing to do has nothing to count.
    let failed = ended("failed", 0, 0);
    assert!(
        failed.starts_with("Failed today") && !failed.contains(" of "),
        "{failed}"
    );
    // While another goes on, it is still the last one that is said: the
    // device's own, which the run under way has no part in.
    device.run = Some(running(5, true));
    assert_eq!(words::last_run(&device, &clock), failed);
    // One that did not start because the plan had changed wrote nothing, and is
    // said to have been tried.
    ended_as(&mut device, 4, "not_started", 0, 0);
    asks(&mut device, DeviceAttentionLevel::None, &[]);
    assert!(words::last_run(&device, &clock).starts_with("Last tried today"));
    device.device.last_sync = None;
    assert_eq!(words::last_run(&device, &clock), "Not synced yet");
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
        ("500 MB", Some(500_000_000)),
        ("1.5 TB", Some(1_500_000_000_000)),
        ("0", None),
        ("-2", None),
        ("lots", None),
        ("nan", None),
    ] {
        assert_eq!(super::rules::parse_size(text), bytes, "{text}");
    }
    // Singular vs plural overflow wording and loose-track fallback.
    assert_eq!(
        words::doesnt_fit(
            &DeviceAmount {
                albums: 1,
                tracks: 10,
                bytes: 1,
            },
            DeviceUnit::Albums
        ),
        "1 album doesn’t fit"
    );
    assert_eq!(
        words::doesnt_fit(
            &DeviceAmount {
                albums: 0,
                tracks: 3,
                bytes: 1,
            },
            DeviceUnit::Albums
        ),
        "3 tracks don’t fit"
    );
}

#[test]
fn a_rule_says_what_it_names_in_words() {
    let say = |is, name| words::rule(&spec(1, DeviceRole::InOrder, is), name);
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
    // Built-in recency rules paired with their matching sort order do not
    // double their wording.
    let mut added_recent = spec(
        1,
        DeviceRole::InOrder,
        Some(Predicate::AddedWithin { days: 30 }),
    );
    added_recent.query.sort = Some(vec![Sort {
        key: SortKey::Added,
    }]);
    assert_eq!(
        words::rule(&added_recent, None),
        "Added in the last 30 days"
    );
    let mut played_recent = spec(
        1,
        DeviceRole::InOrder,
        Some(Predicate::PlayedWithin { days: 30 }),
    );
    played_recent.query.sort = Some(vec![Sort {
        key: SortKey::Plays,
    }]);
    assert_eq!(
        words::rule(&played_recent, None),
        "Most played in the last 30 days"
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
            artist_ids: (0..n).map(|n| id(n).into()).collect(),
        })
    };
    assert_eq!(say(artists(1), None), "1 artist");
    assert_eq!(say(artists(1), Some("Invented Artist")), "Invented Artist");
    assert_eq!(
        say(artists(3), Some("Invented Artist")),
        "Invented Artist and 2 more"
    );
    let mut most = spec(1, DeviceRole::InOrder, None);
    most.query.sort = Some(vec![Sort {
        key: SortKey::Plays,
    }]);
    most.limit = Some(200);
    assert_eq!(
        words::rule(&most, None),
        "Most played, the first 200 albums"
    );
    most.query.filter = Some(Filter {
        version: 99,
        predicate: Predicate::NoRecord,
    });
    assert!(words::rule(&most, None).contains("another version"));
}

#[test]
fn rule_of_unknown_list_or_order_is_said_plainly() {
    let mut rule = spec(1, DeviceRole::InOrder, None);
    rule.list = ListKind::parse("playlists");
    rule.query.sort = Some(vec![Sort {
        key: SortKey::parse("tempo"),
    }]);
    rule.limit = Some(3);
    assert_eq!(words::rule(&rule, None), "Everything, the first 3 items");
}

#[test]
fn each_delivery_of_a_play_is_said_in_words_and_only_a_refusal_in_red() {
    use DeviceDelivery as D;
    use DeviceNotSent as Why;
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
            why: Why::ClockWrong,
        },
        D::NotSent {
            why: Why::ScrobblingOff,
        },
        D::NotSent {
            why: Why::Unmatched,
        },
    ];
    let said: std::collections::HashSet<_> = all.iter().map(|one| words::delivery(one).0).collect();
    assert_eq!(said.len(), all.len());
    let counted: std::collections::HashSet<_> =
        all.iter().map(|one| words::delivered(one, 3)).collect();
    assert_eq!(counted.len(), all.len());
    assert!(counted.contains("3 refused by Last.fm"));
    for one in all {
        assert_eq!(
            words::delivery(&one).1 == Status::Fail,
            one == D::Refused,
            "{one:?}"
        );
    }
}

#[test]
fn connect_by_is_said_while_a_player_is_away_and_its_plays_are_sent() {
    let clock = clock();
    let mut device = player(1, "Player");
    device.device.connect_by_at_ms = Some(NOW + 2 * DAY);
    let say = |device: &DeviceDetail| super::history::connect_by(device, &clock);
    assert_eq!(say(&device), None, "it is here");
    device.device.connection.attached = false;
    let ahead = say(&device);
    assert!(ahead.is_some_and(|(status, what, _)| {
        status == Status::Need && what.starts_with("Connect Player by ")
    }));
    device.device.connect_by_at_ms = Some(NOW - DAY);
    assert!(say(&device).is_some_and(|(_, what, _)| what.contains("was due by")));
    device.settings.scrobble_plays = false;
    assert_eq!(say(&device), None, "nothing is to be sent");
}

#[test]
fn a_connections_problem_says_what_to_do_for_each_reason() {
    let mut said = std::collections::HashSet::new();
    for kind in [DeviceKind::Portable, DeviceKind::Folder] {
        let (what, then) = words::problem(&DeviceProblemReason::RootUnbound, kind);
        assert!(what.ends_with('.') && then.ends_with('.'));
        said.insert(what);
    }
    assert_eq!(said.len(), 2);
}

#[test]
fn what_is_worth_knowing_is_said_by_its_word_and_a_large_copy_warns_of_rockboxs_own_usb() {
    let mut device = player(1, "Player");
    if let Some(probe) = &mut device.probe {
        probe.notes = vec![DeviceProbeNote::DatabaseManual];
    }
    assert_eq!(super::changes::notes(&device).len(), 1);
    device.device.connection.mode = Some(ritornel_contract::DeviceMode::RockboxUsb);
    assert_eq!(
        super::changes::notes(&device).len(),
        1,
        "a small one is fine"
    );
    if let Some(plan) = &mut device.plan {
        plan.figures.to_copy_bytes = 40_000_000_000;
    }
    assert_eq!(super::changes::notes(&device).len(), 2);
}

#[test]
fn what_is_known_of_a_device_is_listed_behind_its_name_by_what_it_is() {
    let mut device = player(1, "Player");
    device.device.connection.mode = Some(ritornel_contract::DeviceMode::DiskMode);
    let said = words::about(&device, Some("the hub"));
    assert_eq!(
        said,
        [
            ("Player", "Invented Player".to_owned()),
            ("Firmware", "Rockbox 4.0".to_owned()),
            ("File system", "FAT32".to_owned()),
            ("Capacity", "495 GB".to_owned()),
            ("Layout", "Artist / Album / 01 Title, in Music".to_owned()),
            ("Connection", "USB 2.0 · Disk Mode".to_owned()),
            ("Connected to", "the hub".to_owned()),
        ]
    );
    // A folder is no player, and says where it is to one who may know.
    let folder = folder(1, "Folder");
    let said = words::about(&folder, None);
    let whats: Vec<&str> = said.iter().map(|(what, _)| *what).collect();
    assert_eq!(whats, ["Folder", "File system", "Capacity", "Layout"]);
    let mut hidden = folder;
    hidden.facts.path = None;
    assert!(
        words::about(&hidden, None)
            .iter()
            .all(|(what, _)| *what != "Folder")
    );
}

#[test]
fn unknown_family_claims_no_folder_layout() {
    let mut device = player(1, "Player");
    device.device.family = ritornel_contract::DeviceFamily::parse("cassette");
    assert_eq!(words::layout(&device.device.family, "Music"), None);
    let said = words::about(&device, None);
    assert!(said.iter().all(|(what, _)| *what != "Layout"), "{said:?}");
}

#[test]
fn unknown_speed_and_mode_are_left_out_of_the_connection() {
    let mut device = player(1, "Player");
    device.device.connection.speed = Some(ritornel_contract::DeviceSpeed::parse("usb_9"));
    device.device.connection.mode = Some(ritornel_contract::DeviceMode::parse("warp"));
    let said = words::about(&device, None);
    assert!(
        said.iter().all(|(what, _)| *what != "Connection"),
        "{said:?}"
    );
}

#[test]
fn unknown_device_words_are_said_generically() {
    use ritornel_contract::{
        DeviceAttentionCode as Code, DeviceDelivery, DeviceKind, DeviceNotSent,
        DeviceProblemReason, SyncActionReason, SyncStepName,
    };
    let asleep = DeviceProblemReason::parse("asleep");
    let said = ("Something keeps it from being reached.", "");
    assert_eq!(words::problem(&asleep, DeviceKind::Portable), said);
    let hot = Code::parse("too_hot");
    assert_eq!(words::attention(&hot).1, "");
    // Nothing to do, said all the same since when.
    assert_eq!(
        words::since(words::attention(&hot).1, "3 May"),
        "Since 3 May."
    );
    assert_eq!(
        words::since("Plug it in.", "3 May"),
        "Plug it in. Since 3 May."
    );
    let code = SyncActionErrorCode::parse("too_hot");
    assert_eq!(words::error(&code), "It wasn’t done.");
    assert_eq!(words::reason(&SyncActionReason::parse("lyrics")), None);
    assert_eq!(words::note(&DeviceProbeNote::parse("dusty")), None);
    let defrag = SyncStepName::parse("defrag");
    assert_eq!(words::step_words(Some(&defrag), false), "Syncing");
    let why = DeviceNotSent::parse("private");
    let delivery = DeviceDelivery::NotSent { why };
    assert_eq!(words::delivery(&delivery).0, "History only");
}

struct Box_(Status);

impl gpui::Render for Box_ {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        let room = read!(json!({
            "capacityBytes": 1_000, "reserveBytes": 10,
            "now": { "managedBytes": 1, "unmanagedBytes": 0, "freeBytes": 999 },
            "basis": "live",
        }));
        gpui::div()
            .w(px(700.))
            .child(super::room::bar(&folder_with(room), &room, None))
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

#[gpui::test]
fn format_offers_refresh_when_settings_or_plan_change_on_the_same_plan_revision(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().formats = vec![offer(LOSSLESS_CD, true)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.show(View::Rules, cx));
    assert_eq!(open.fake.asked("devices.formats").len(), 1);

    // Changing reserve_bytes on the same planRevision invalidates and re-reads
    // format offers.
    open.fake.change(1, |device| {
        device.settings.reserve_bytes = Some(10_000_000_000);
    });
    open.heard(1, &[DeviceChange::Settings], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.formats").len(), 2);

    // A same-revision Plan event also invalidates and re-reads format offers.
    open.heard(1, &[DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.formats").len(), 3);

    // A same-revision Plan event while the Devices tab is hidden still
    // invalidates offers, and free/managed room changes refresh them on return.
    open.act(|devices, cx| devices.watch(false, cx));
    open.fake.change(1, |device| {
        if let Some(room) = &mut device.room {
            room.now.free_bytes = 500_000_000;
        }
    });
    open.heard(1, &[DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.fake.asked("devices.formats").len(), 3);
    open.act(|devices, cx| devices.watch(true, cx));
    assert_eq!(open.fake.asked("devices.formats").len(), 4);

    // A local settings edit defers format-menu reads until the edit settles
    // and the updated device detail has been read back.
    open.fake.hold("devices.set", true);
    let opened = Rc::new(std::cell::Cell::new(0usize));
    open.devices.update(open.cx, |devices, cx| {
        devices.set(
            cx,
            |settings| settings.reserve_bytes = Some(20_000_000_000),
            |params| params.reserve_bytes = Patch::Set(20_000_000_000),
        );
        let count = Rc::clone(&opened);
        devices.with_formats(cx, move |offers, _| count.set(offers.len()));
    });
    // Still waiting on devices.set: no premature devices.formats call, menu deferred.
    assert_eq!(open.fake.asked("devices.formats").len(), 4);
    assert_eq!(opened.get(), 0);
    open.fake.change(1, |device| {
        device.settings.reserve_bytes = Some(20_000_000_000);
    });
    open.fake.there().formats = vec![offer(LOSSLESS_CD, false), offer(V0, true)];
    open.fake.hold("devices.set", false);
    open.settle();
    assert_eq!(open.fake.asked("devices.formats").len(), 5);
    assert_eq!(opened.get(), 2);

    // Changing rules while plan revision and room stay identical still
    // invalidates cached offers once the edit settles.
    open.act(|devices, cx| {
        devices.set_rules(cx, |rules| {
            rules.push(spec(9, DeviceRole::InOrder, None));
        });
    });
    assert_eq!(open.fake.asked("devices.formats").len(), 6);
}

#[gpui::test]
fn music_on_device_discards_drifted_pages_and_rereads_coherently(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![up_to_date(1, "Player")]);
    fake.there().music = vec![on_it(1), on_it(2)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert_eq!(open.view(), Some(View::OnDevice));

    // Drift deviceRevision once on the child group call: the client must keep
    // the coherent list, show no error, and transparently re-read.
    let before_calls = open.fake.asked("devices.music").len();
    open.fake.there().drift_music_once = true;
    open.act(|devices, cx| devices.toggle_music_group("album:one", cx));
    open.cx
        .background_executor
        .advance_clock(super::model::PAGE_SPACING_FOR_TESTS);
    open.settle();

    assert!(open.look(|devices| {
        devices
            .open
            .as_ref()
            .is_some_and(|open| open.music.problem.is_none())
    }));
    assert_eq!(
        open.look(|devices| {
            devices
                .open
                .as_ref()
                .and_then(|open| open.music.data.as_ref())
                .and_then(|music| music.groups.get("album:one"))
                .map(|group| group.rows.len())
        }),
        Some(2)
    );
    // Two calls for the drifted attempt (parent + drifted child) plus two for
    // the coherent retry.
    assert_eq!(open.fake.asked("devices.music").len(), before_calls + 4);
}

#[gpui::test]
fn returning_to_changes_during_a_copy_refreshes_run_rows_after_missed_actions(
    cx: &mut TestAppContext,
) {
    let mut device = player(1, "Player");
    device.device.activity = DeviceActivity::Syncing;
    device.run = Some(running(4, true));
    let fake = Fake::with(vec![device]);
    fake.there().run_rows = vec![track(1, SyncActionKind::Add), track(2, SyncActionKind::Add)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert_eq!(open.view(), Some(View::Changes));
    assert_eq!(
        open.look(|devices| {
            devices
                .open
                .as_ref()
                .and_then(|open| open.rows.data.as_ref())
                .and_then(|rows| rows.rows.first())
                .map(|row| match row {
                    DeviceRow::Group(group) => group.tracks,
                    DeviceRow::Track(_) => 1,
                })
        }),
        Some(2)
    );

    // Leave the Devices tab while a track finishes copying.
    open.act(|devices, cx| devices.watch(false, cx));
    open.fake.there().run_rows[0].state = SyncActionState::Done;
    open.heard(1, &[DeviceChange::Actions], Some(running(4, true)));
    open.settle();

    // Return while the same run continues: the active action window must refresh.
    open.act(|devices, cx| devices.watch(true, cx));
    assert_eq!(
        open.look(|devices| {
            devices
                .open
                .as_ref()
                .and_then(|open| open.rows.data.as_ref())
                .and_then(|rows| rows.rows.first())
                .map(|row| match row {
                    DeviceRow::Group(group) => group.tracks,
                    DeviceRow::Track(_) => 1,
                })
        }),
        Some(1)
    );
}

#[gpui::test]
fn skip_retags_is_bound_to_the_plan_revision_reviewed(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.toggle_skip_retags(cx));
    assert!(open.look(|devices| {
        devices
            .open
            .as_ref()
            .is_some_and(|open| open.skips_retags())
    }));

    // When the plan moves to a new revision, skip_retags resets.
    open.fake.change(1, |device| {
        if let Some(plan) = &mut device.plan {
            plan.plan_revision = 8;
        }
    });
    open.heard(1, &[DeviceChange::Plan], None);
    open.settle();
    assert!(!open.look(|devices| {
        devices
            .open
            .as_ref()
            .is_some_and(|open| open.skips_retags())
    }));

    // Observing a run started elsewhere also clears skip_retags even while the
    // Devices tab is hidden and the same plan revision remains after it stops.
    open.act(|devices, cx| devices.toggle_skip_retags(cx));
    assert!(open.look(|devices| {
        devices
            .open
            .as_ref()
            .is_some_and(|open| open.skips_retags())
    }));
    open.act(|devices, cx| devices.watch(false, cx));
    let mut remote = running(9, false);
    remote.state = SyncRunState::Ended;
    remote.outcome = Some(ritornel_contract::DeviceOutcome::Stopped);
    open.fake.change(1, |device| {
        device.run = Some(remote.clone());
    });
    open.heard(1, &[DeviceChange::State], Some(remote));
    assert!(!open.look(|devices| {
        devices
            .open
            .as_ref()
            .is_some_and(|open| open.skips_retags())
    }));
    open.act(|devices, cx| devices.watch(true, cx));
    open.click("device-main");
    assert_eq!(open.fake.last("devices.sync")["skipRetags"], json!(false));
}

#[test]
fn tiles_handle_singular_conflict_and_albumless_tracks() {
    let mut device = up_to_date(1, "Player");
    device.facts.albums = 0;
    device.facts.tracks = 5;
    if let Some(plan) = &mut device.plan {
        plan.counts.conflict.tracks = 1;
    }
    let tiles = tiles_of(&device, None);
    assert_eq!(said_by(&tiles, View::Changes), ("1 file", "needs a choice"));
    assert_eq!(said_by(&tiles, View::OnDevice), ("5 tracks", ""));
}

#[test]
fn a_clock_is_said_to_be_off_by_the_hubs_measure_and_never_by_its_face() {
    let clock = clock();
    let warned = |device: &DeviceDetail| {
        super::history::warnings(device, Some(&device.settings), &clock)
            .into_iter()
            .find(|(name, ..)| *name == "clock-off")
            .map(|(_, status, what, then)| (status, what, then))
    };
    let read = |device: &mut DeviceDetail, device_ms: i64, skew_ms: Option<i64>| {
        if let Some(probe) = &mut device.probe {
            probe.clock = Some(DeviceClock {
                device_at_ms: device_ms,
                host_at_ms: NOW,
                skew_ms,
            });
        }
    };
    let mut device = player(1, "Player");
    assert_eq!(warned(&device), None, "it shows no clock");
    // A clock kept in local time reads hours from the host's by its zone
    // alone, which the hub has taken out.
    let face = NOW - 5 * 60 * 60 * 1000;
    read(&mut device, face, Some(-3_000));
    assert_eq!(warned(&device), None);
    // One the hub could not compare says nothing, however far its face is.
    read(&mut device, face, None);
    assert_eq!(warned(&device), None);

    // What the hub lets a play's time be out by is not said, and anything
    // past it is, since the hub then holds its plays back.
    read(&mut device, NOW, Some(60_000));
    assert_eq!(warned(&device), None);
    read(&mut device, NOW, Some(-60_000));
    assert_eq!(warned(&device), None);
    read(&mut device, NOW, Some(2 * 60 * 1000));
    assert!(warned(&device).is_some_and(|(status, what, _)| {
        status == Status::Need && what == "Its clock is 2 min ahead."
    }));
    // However far, with nothing that overflows.
    read(&mut device, NOW, Some(i64::MIN));
    assert!(
        warned(&device).is_some_and(|(status, what, _)| {
            status == Status::Need && what.ends_with(" behind.")
        })
    );
    read(&mut device, NOW, Some(i64::MAX));
    assert!(warned(&device).is_some_and(|(_, what, _)| what.ends_with(" ahead.")));
    read(&mut device, NOW, Some(-7 * 60 * 1000));
    assert!(warned(&device).is_some_and(|(status, what, then)| {
        status == Status::Need
            && what == "Its clock is 7 min behind."
            && then.contains("on the player")
            && then.contains("Play Log Clock")
    }));
    read(&mut device, NOW, Some(2 * 60 * 60 * 1000));
    assert!(warned(&device).is_some_and(|(_, what, _)| what == "Its clock is 2 h ahead."));

    // Plays read while it was wrong are a quiet note once it is right, and
    // while it is still wrong that is what is said.
    device.plays = Some(read!(json!({
        "lastReadAtMs": NOW, "count": 3,
        "deliveries": [{ "delivery": { "type": "not_sent", "why": "clock_wrong" }, "count": 3 }],
    })));
    assert!(warned(&device).is_some_and(|(status, ..)| status == Status::Need));
    read(&mut device, NOW, Some(1_000));
    assert!(warned(&device).is_some_and(|(status, what, then)| {
        status == Status::Quiet && what.contains("was wrong") && then.contains("aren’t scrobbled")
    }));
    device.probe = None;
    assert!(warned(&device).is_some_and(|(status, ..)| status == Status::Quiet));
    device.plays = None;
    assert_eq!(warned(&device), None);
}

#[gpui::test]
fn the_clock_a_play_log_is_written_in_is_set_in_the_device_menu(cx: &mut TestAppContext) {
    let mut logs = player(1, "Player");
    logs.settings.log_clock = Some(DeviceLogClock::Local);
    // One whose server says nothing of its log's clock has no such setting.
    let fake = Fake::with(vec![logs, player(2, "Silent")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let offered = entries(&mut open);
    assert!(offered.iter().any(|(text, _)| text == "Play Log Clock"));
    assert_eq!(words::log_clock(DeviceLogClock::Local), "Local Time");
    assert_eq!(words::log_clock(DeviceLogClock::Utc), "UTC");

    // A choice shows at once, and is sent alone.
    open.fake.hold("devices.set", true);
    open.devices.update(open.cx, |devices, cx| {
        devices.set(
            cx,
            |settings| settings.log_clock = Some(DeviceLogClock::Utc),
            |params| params.log_clock = Some(DeviceLogClock::Utc),
        );
    });
    open.until(|fake| !fake.asked("devices.set").is_empty());
    let shown = |open: &Open| open.look(|devices| devices.settings()?.log_clock);
    assert_eq!(shown(&open), Some(DeviceLogClock::Utc));
    let sent = open.fake.last("devices.set");
    assert_eq!(sent["logClock"], json!("utc"));
    assert!(sent["readPlays"].is_null() && sent["scrobblePlays"].is_null());
    open.fake.change(1, |device| {
        device.settings.log_clock = Some(DeviceLogClock::Utc)
    });
    open.fake.hold("devices.set", false);
    open.settle();
    assert_eq!(shown(&open), Some(DeviceLogClock::Utc));

    open.choose(2);
    open.settle();
    let silent_entries = entries(&mut open);
    assert!(
        !silent_entries
            .iter()
            .any(|(text, _)| text == "Play Log Clock")
    );
}

#[test]
fn a_group_of_a_run_says_one_steady_thing_whatever_its_tracks_are_at() {
    use SyncActionState as At;
    let said = super::changes::group_words;
    assert_eq!(said(At::Waiting), None);
    // Only that it is being synced, and no share of its bytes: a run's rows
    // leave out what is done, so the share would fall back as each track
    // ends.
    for at in [At::Preparing, At::Copying, At::Verifying] {
        assert_eq!(said(at), Some("Syncing"), "{at:?}");
    }
    assert_eq!(said(At::Done), Some("Done"));
    assert_eq!(said(At::Failed), Some("Failed"));
    assert_eq!(said(At::InDoubt), Some("Checked next time"));
}

#[test]
fn a_file_that_changed_on_the_device_is_not_said_by_its_signature() {
    let said = |code: &str, detail: &str| {
        let error = read!(json!({ "code": code, "detail": detail }));
        super::changes::error_detail(&error).map(str::to_owned)
    };
    assert_eq!(said("changed_on_device", "31000000:0f9a3c"), None);
    assert_eq!(
        said("write_failed", " the card refused it ").as_deref(),
        Some("the card refused it")
    );
    assert_eq!(said("write_failed", "write_failed"), None);
    assert_eq!(said("write_failed", ""), None);
}

#[gpui::test]
fn the_tiles_are_tabs_and_changes_says_what_waits_whichever_is_shown(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.rules = vec![
        ritornel_contract::SyncRule {
            spec: spec(11, DeviceRole::InOrder, None),
            amount: DeviceAmount::default(),
            cut: DeviceAmount::default(),
        }
        .into(),
    ];
    let fake = Fake::with(vec![device.clone()]);
    fake.there().rows = vec![track(1, SyncActionKind::Add)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // The tile shown is lit, and Changes has its dot without repeating its
    // time estimate inside the Changes tab body.
    assert_eq!(open.view(), Some(View::Changes));
    assert!(open.drawn("tile-Changes-on") && !open.drawn("tile-Rules-on"));
    assert!(open.drawn("tile-Changes-waits") && !open.drawn("changes-time"));
    for other in [
        "tile-Rules-waits",
        "tile-History-waits",
        "tile-On device-waits",
    ] {
        assert!(!open.drawn(other), "{other}");
    }
    // In their order, from the left.
    let lefts = [
        "tile-Changes",
        "tile-Rules",
        "tile-History",
        "tile-On device",
    ]
    .map(|tile| open.cx.debug_bounds(tile).map(|bounds| bounds.left()));
    assert!(lefts.iter().all(Option::is_some));
    assert!(lefts.windows(2).all(|pair| pair[0] < pair[1]), "{lefts:?}");

    // On Rules the dot is still there, and Together has the way to them.
    open.click("tile-Rules");
    assert!(open.drawn("tile-Rules-on") && !open.drawn("tile-Changes-on"));
    assert!(open.drawn("tile-Changes-waits") && open.drawn("wanted"));
    open.click("review-changes");
    assert_eq!(open.view(), Some(View::Changes));

    // While a sync runs it is being done, and waits on no one.
    open.click("tile-Rules");
    let mut syncing = device.clone();
    syncing.run = Some(running(4, true));
    syncing.device.activity = DeviceActivity::Syncing;
    open.fake.change(1, |there| *there = syncing);
    open.heard(1, &[DeviceChange::State], Some(running(4, true)));
    open.settle();
    assert_eq!(open.view(), Some(View::Rules));
    assert!(open.drawn("wanted"));
    assert!(!open.drawn("review-changes") && !open.drawn("tile-Changes-waits"));
    open.click("tile-Changes");
    assert!(!open.drawn("changes-time"));

    // With nothing to do there is neither.
    let mut done = up_to_date(1, "Player");
    done.rules = device.rules;
    done.device.device_revision = 3;
    open.fake.change(1, |there| *there = done);
    open.heard_at(1, 3, None);
    open.settle();
    open.click("tile-Rules");
    assert!(open.drawn("wanted"));
    assert!(!open.drawn("review-changes") && !open.drawn("tile-Changes-waits"));
}

#[gpui::test]
fn rows_grouped_by_artist_are_led_by_a_round_portrait(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().rows = vec![track(1, SyncActionKind::Add)];
    fake.there().music = vec![on_it(1)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(open.drawn("thumb") && !open.drawn("portrait"));
    open.act(|devices, cx| devices.group(DeviceGroupBy::Artist, cx));
    assert!(open.drawn("portrait") && !open.drawn("thumb"));
    // A round one is as wide as a cover, so the rows line up.
    let side = open.cx.debug_bounds("portrait").map(|bounds| bounds.size);
    assert_eq!(side, Some(size(px(30.), px(30.))));
    open.act(|devices, cx| devices.group(DeviceGroupBy::Rule, cx));
    assert!(open.drawn("thumb") && !open.drawn("portrait"));

    // The music on it is led the same way.
    open.click("tile-On device");
    assert!(open.drawn("thumb") && !open.drawn("portrait"));
    open.act(|devices, cx| devices.group_music(DeviceGroupBy::Artist, cx));
    assert!(open.drawn("portrait") && !open.drawn("thumb"));
}

#[gpui::test]
fn a_drawing_is_chosen_from_a_card_of_them_all(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert!(!open.drawn("icon-card"));
    let page = open.page.clone();
    let entries = page.update(open.cx, |page, cx| page.device_entries(cx));
    assert!(choose(&mut open, entries, "Icon…"), "Icon… is offered");
    assert!(open.drawn("icon-card") && open.drawn("icon-name"));
    // Every drawing is there, each under what it is a drawing of.
    let groups = super::drawings::groups();
    assert_eq!(groups.len(), 4);
    let mut count = 0;
    for (key, _) in groups.iter().flat_map(|(_, group)| group) {
        let cell: &'static str = Box::leak(format!("icon-{key}").into_boxed_str());
        assert!(open.drawn(cell), "{cell}");
        count += 1;
    }
    assert!(count >= 20, "{count}");

    // Choosing one sends it and puts the card away.
    open.click("icon-player.ipod_mini.blue");
    assert_eq!(
        open.fake.last("devices.set")["iconKey"],
        json!("player.ipod_mini.blue")
    );
    assert!(!open.drawn("icon-card"));
    // So does a click anywhere else, with nothing chosen.
    let sent = open.fake.asked("devices.set").len();
    let entries = page.update(open.cx, |page, cx| page.device_entries(cx));
    assert!(choose(&mut open, entries, "Icon…"));
    assert!(open.drawn("icon-card"));
    open.click("device-name");
    assert!(!open.drawn("icon-card"));
    assert_eq!(open.fake.asked("devices.set").len(), sent);
}

#[gpui::test]
fn a_menu_of_formats_that_was_left_is_let_go_and_read_for_no_more(cx: &mut TestAppContext) {
    for hides in [false, true] {
        let fake = Fake::with(vec![player(1, "Player")]);
        fake.there().formats = vec![offer(V0, true)];
        let net = hub(&fake);
        let mut open = open(fake, net, cx);
        open.act(|devices, cx| devices.show(View::Rules, cx));
        assert_eq!(open.fake.asked("devices.formats").len(), 1);
        let moves = |open: &mut Open| {
            open.fake.change(1, |device| {
                if let Some(plan) = &mut device.plan {
                    plan.plan_revision += 1;
                }
            });
            open.heard(1, &[DeviceChange::Plan], None);
        };
        // The plan moves, and its menu is asked for while its formats are
        // read.
        open.fake.hold("devices.formats", true);
        moves(&mut open);
        open.until(|fake| fake.asked("devices.formats").len() == 2);
        let opened = Rc::new(std::cell::Cell::new(0));
        let count = Rc::clone(&opened);
        let waits = |open: &Open| {
            open.look(|devices| {
                devices
                    .open
                    .as_ref()
                    .is_some_and(super::model::Open::formats_awaited)
            })
        };
        open.devices.update(open.cx, |devices, cx| {
            devices.with_formats(cx, move |_, _| count.set(count.get() + 1));
        });
        assert!(waits(&open), "hides {hides}");
        // Rules is left, or the page put behind another, and the plan moves
        // again under the read: the menu is let go, and what was read for it
        // is not read again.
        open.devices.update(open.cx, |devices, cx| {
            if hides {
                devices.watch(false, cx);
            } else {
                devices.show(View::Changes, cx);
            }
        });
        assert!(!waits(&open), "hides {hides}");
        moves(&mut open);
        open.fake.hold("devices.formats", false);
        open.settle();
        assert_eq!(opened.get(), 0, "hides {hides}");
        assert_eq!(open.fake.asked("devices.formats").len(), 2, "hides {hides}");
        // Back on Rules the plan's own are read ahead as ever, and no menu
        // opens by itself.
        open.act(|devices, cx| {
            if hides {
                devices.watch(true, cx);
            } else {
                devices.show(View::Rules, cx);
            }
        });
        assert_eq!(open.fake.asked("devices.formats").len(), 3, "hides {hides}");
        assert_eq!(opened.get(), 0, "hides {hides}");
    }
}

#[gpui::test]
fn a_menu_of_formats_is_let_go_when_a_sync_moves_off_rules(cx: &mut TestAppContext) {
    for stale in [false, true] {
        let fake = Fake::with(vec![player(1, "Player")]);
        fake.there().formats = vec![offer(V0, true)];
        let net = hub(&fake);
        let mut open = open(fake, net, cx);
        open.act(|devices, cx| devices.show(View::Rules, cx));
        assert_eq!(open.fake.asked("devices.formats").len(), 1);
        // Hold formats on a plan move, register a waiting menu, then start a
        // sync (both Ok and PlanStale paths move off Rules directly).
        open.fake.hold("devices.formats", true);
        open.fake.change(1, |device| {
            if let Some(plan) = &mut device.plan {
                plan.plan_revision += 1;
            }
        });
        open.heard(1, &[DeviceChange::Plan], None);
        open.until(|fake| fake.asked("devices.formats").len() == 2);
        if stale {
            open.fake
                .refuse("devices.sync", Some(refusal(ErrorCode::PlanStale, "")));
        }
        open.fake.hold("devices.sync", true);
        let opened = Rc::new(std::cell::Cell::new(0));
        let count = Rc::clone(&opened);
        open.devices.update(open.cx, |devices, cx| {
            devices.with_formats(cx, move |_, _| count.set(count.get() + 1));
        });
        open.devices.update(open.cx, |devices, cx| {
            devices.sync(false, cx);
        });
        // Starting sync drops the waiting callback immediately.
        assert!(!open.look(|devices| {
            devices
                .open
                .as_ref()
                .is_some_and(super::model::Open::formats_awaited)
        }));
        // Even if a waiting menu is registered while devices.sync is in flight,
        // the sync reply that moves off Rules drops it before returning to Rules.
        open.until(|fake| fake.asked("devices.sync").len() == 1);
        let count2 = Rc::clone(&opened);
        open.devices.update(open.cx, |devices, cx| {
            devices.with_formats(cx, move |_, _| count2.set(count2.get() + 1));
        });
        open.fake.hold("devices.sync", false);
        while open.look(|devices| devices.doing().is_some()) {
            open.cx.run_until_parked();
            std::thread::yield_now();
        }
        assert!(!open.look(|devices| {
            devices
                .open
                .as_ref()
                .is_some_and(super::model::Open::formats_awaited)
        }));
        open.fake.hold("devices.formats", false);
        open.settle();
        assert_eq!(opened.get(), 0, "stale {stale}");
    }
}

#[gpui::test]
fn formats_are_read_ahead_as_the_page_comes_back_to_rules_with_nothing_missed(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().formats = vec![offer(V0, true)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // Rules is what it shows as the page goes behind another, with its
    // formats not read yet: nothing is asked while no one looks.
    open.act(|devices, cx| {
        devices.watch(false, cx);
        devices.show(View::Rules, cx);
    });
    assert!(open.fake.asked("devices.formats").is_empty());
    // Nothing was heard meanwhile, so nothing else is read as it comes
    // back, and the menu still has its formats before it is asked for.
    let read = open.fake.asked("devices.get").len();
    open.act(|devices, cx| devices.watch(true, cx));
    assert_eq!(open.fake.asked("devices.formats").len(), 1);
    assert_eq!(open.fake.asked("devices.get").len(), read);
    // Coming back again asks for nothing more.
    open.act(|devices, cx| devices.watch(false, cx));
    open.act(|devices, cx| devices.watch(true, cx));
    assert_eq!(open.fake.asked("devices.formats").len(), 1);
}

#[gpui::test]
fn a_menu_opened_on_one_device_changes_no_other(cx: &mut TestAppContext) {
    let logs = |n: u8, name: &str| {
        let mut device = player(n, name);
        device.settings.log_clock = Some(DeviceLogClock::Local);
        device
    };
    let fake = Fake::with(vec![logs(1, "First"), logs(2, "Second")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert_eq!(open.chosen(), Some(id(1)));
    // Its menu is open as another device becomes the one chosen: a choice
    // made in it then is not the other's.
    open.choose(2);
    open.settle();
    let choose = |open: &mut Open, of: u8| {
        open.act(|devices, cx| {
            devices.set_on(
                id(of),
                cx,
                |settings| settings.log_clock = Some(DeviceLogClock::Utc),
                |params| params.log_clock = Some(DeviceLogClock::Utc),
            );
        });
    };
    choose(&mut open, 1);
    assert!(open.fake.asked("devices.set").is_empty());
    assert_eq!(
        open.look(|devices| devices.settings()?.log_clock),
        Some(DeviceLogClock::Local)
    );
    // One made in the menu of the device chosen is sent, to it.
    choose(&mut open, 2);
    let sent = open.fake.asked("devices.set");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["deviceId"], json!(DeviceId::from(id(2))));
    assert_eq!(sent[0]["logClock"], json!("utc"));
}

#[gpui::test]
fn the_card_of_drawings_takes_the_keys_while_it_is_open(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let page = open.page.clone();
    let press_key = |open: &mut Open, source: &'static str| {
        open.cx.simulate_keystrokes(source);
        open.settle();
    };
    let show = |open: &mut Open| {
        let entries = page.update(open.cx, |page, cx| page.device_entries(cx));
        assert!(choose(open, entries, "Icon…"), "Icon… is offered");
        assert!(open.drawn("icon-card") && !open.drawn("icon-marked"));
    };
    // With no card open page.key consumes nothing.
    for source in ["space", "escape", "enter", "right"] {
        let Ok(key) = gpui::Keystroke::parse(source) else {
            unreachable!("not a key: {source}");
        };
        assert!(
            !page.update(open.cx, |page, cx| page.key(&key, cx)),
            "{source}"
        );
    }

    // The arrows go from the drawing it has, and the one they are on is
    // ringed. A key held with another, and any other key, is left alone.
    show(&mut open);
    press_key(&mut open, "right");
    assert!(open.drawn("icon-marked"));
    let marked_after_right = page.read_with(open.cx, |p, _| p.marked);
    press_key(&mut open, "down");
    let marked_after_down = page.read_with(open.cx, |p, _| p.marked);
    assert_ne!(marked_after_right, marked_after_down);
    press_key(&mut open, "cmd-right");
    press_key(&mut open, "a");
    assert_eq!(page.read_with(open.cx, |p, _| p.marked), marked_after_down);
    assert!(open.fake.asked("devices.set").is_empty());
    // Space chooses it rather than playing, and puts the card away.
    press_key(&mut open, "space");
    assert_eq!(
        open.fake.last("devices.set")["iconKey"],
        json!("player.other")
    );
    assert!(!open.drawn("icon-card"));

    // Esc puts it away with nothing chosen, before it is anything else's,
    // and so does Return before the keys have moved.
    let sent = open.fake.asked("devices.set").len();
    for key in ["escape", "enter"] {
        show(&mut open);
        press_key(&mut open, key);
        assert!(!open.drawn("icon-card"), "{key}");
    }
    // Moved and then put away, nothing is chosen either.
    show(&mut open);
    press_key(&mut open, "right");
    press_key(&mut open, "escape");
    assert!(!open.drawn("icon-card"));
    assert_eq!(open.fake.asked("devices.set").len(), sent);
}

#[gpui::test]
fn column_status_does_not_flip_when_selecting_devices(cx: &mut TestAppContext) {
    let mut clean = player(2, "Up To Date");
    clean.device.to_copy_bytes = Some(0);
    if let Some(plan) = &mut clean.plan {
        plan.figures.to_copy_bytes = 0;
        plan.counts = Default::default();
        clean.device.counts = Some(plan.counts);
    }
    let mut removes = player(3, "Removals");
    removes.device.to_copy_bytes = Some(0);
    if let Some(plan) = &mut removes.plan {
        plan.figures.to_copy_bytes = 0;
        plan.counts = Default::default();
        plan.counts.remove.tracks = 3;
        removes.device.counts = Some(plan.counts);
    }
    let fake = Fake::with(vec![player(1, "Busy"), clean, removes]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let clock = clock();
    let column_states = |open: &Open| {
        open.look(|devices| {
            devices
                .list
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|device| {
                    let state = words::state(device, &clock);
                    (device.name.clone(), state.mark, state.column().to_owned())
                })
                .collect::<Vec<_>>()
        })
    };

    // Only the chosen device is fetched via `devices.get`; unselected rows
    // already carry full `counts` from `devices.list`.
    assert_eq!(open.fake.asked("devices.get").len(), 1);
    let expected = vec![
        (
            "Busy".to_owned(),
            Mark::here(Status::Need),
            "2.6 GB to sync".to_owned(),
        ),
        (
            "Up To Date".to_owned(),
            Mark::here(Status::Ok),
            "Up to date".to_owned(),
        ),
        (
            "Removals".to_owned(),
            Mark::here(Status::Need),
            "3 tracks to remove".to_owned(),
        ),
    ];
    assert_eq!(column_states(&open), expected);

    // Selecting and deselecting each device keeps every column row identical
    // and agrees with the chosen device's header state.
    for chosen in [2_u8, 3, 1] {
        open.choose(chosen);
        open.settle();
        assert_eq!(column_states(&open), expected);
        let Some(detail) =
            open.look(|devices| devices.open.as_ref().and_then(|o| o.detail.clone()))
        else {
            unreachable!("chosen device detail missing");
        };
        assert_eq!(
            words::state(&detail.device, &clock),
            words::state_read(&detail, false, &clock)
        );
    }
}

#[gpui::test]
fn post_run_settle_holds_changes_until_fresh_plan_or_idle(cx: &mut TestAppContext) {
    let mut first = player(1, "Player");
    first.device.activity = DeviceActivity::Syncing;
    first.run = Some(running(1, true));
    let Some(pre_plan) = first.plan.clone() else {
        unreachable!("initial plan missing");
    };
    let second = player(2, "Other");
    let fake = Fake::with(vec![first, second]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    assert_eq!(open.view(), Some(View::Changes));

    // 1. Run ends while the server is still `Syncing` (carry before `turn(Reading)`)
    // and hides the spent pre-run plan (`plan: None`). The page must stay on
    // Changes instead of bouncing to On device.
    let mut stopped_run = running(1, false);
    stopped_run.state = SyncRunState::Ended;
    stopped_run.outcome = Some(ritornel_contract::DeviceOutcome::Stopped);
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Syncing;
        device.device.device_revision = 2;
        device.device.to_copy_bytes = None;
        device.device.counts = None;
        device.run = Some(stopped_run.clone());
        device.plan = None;
    });
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    // Transitions to `Reading` with `plan: None` -> still holds Changes.
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Reading;
        device.device.device_revision = 3;
    });
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    // 2. Switching away and choosing the device back mid-read must NOT lock
    // `auto` to On device; it previews Changes and settles on Changes when the
    // fresh plan with remaining work lands.
    open.choose(2);
    open.settle();
    open.choose(1);
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    let mut remaining = pre_plan.clone();
    remaining.plan_revision = pre_plan.plan_revision + 1;
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Idle;
        device.device.device_revision = 4;
        device.device.to_copy_bytes = Some(remaining.figures.to_copy_bytes);
        device.device.counts = Some(remaining.counts);
        device.plan = Some(remaining);
    });
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    // 3. Another run completes cleanly -> holds Changes during post-run Reading,
    // then settles on On device once the fresh empty plan arrives.
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Syncing;
        device.device.device_revision = 5;
        device.run = Some(running(2, true));
    });
    open.heard(1, &[DeviceChange::State], Some(running(2, true)));
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    let mut complete_run = running(2, false);
    complete_run.state = SyncRunState::Ended;
    complete_run.outcome = Some(ritornel_contract::DeviceOutcome::Complete);
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Reading;
        device.device.device_revision = 6;
        device.device.to_copy_bytes = None;
        device.device.counts = None;
        device.run = Some(complete_run);
        device.plan = None;
    });
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    let mut empty = pre_plan.clone();
    empty.plan_revision = pre_plan.plan_revision + 2;
    empty.figures.to_copy_bytes = 0;
    empty.counts = Default::default();
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Idle;
        device.device.device_revision = 7;
        device.device.to_copy_bytes = Some(0);
        device.device.counts = Some(empty.counts);
        device.plan = Some(empty);
    });
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::OnDevice));

    // 4. Failed post-run read (`Idle`, `plan: None`, `read_failed` attention)
    // settles on Changes instead of stalling.
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Syncing;
        device.device.device_revision = 8;
        device.run = Some(running(3, true));
    });
    open.heard(1, &[DeviceChange::State], Some(running(3, true)));
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    let mut failed_read_run = running(3, false);
    failed_read_run.state = SyncRunState::Ended;
    failed_read_run.outcome = Some(ritornel_contract::DeviceOutcome::Stopped);
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Idle;
        device.device.device_revision = 9;
        device.device.to_copy_bytes = None;
        device.device.counts = None;
        device.plan = None;
        device.run = Some(failed_read_run);
        asks(device, DeviceAttentionLevel::Failed, &["read_failed"]);
    });
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    // 5. Stopped run unplugged during post-run read can briefly report Idle
    // with `plan: None` and no attention before `attach` marks it Away and
    // replans (`LastSeen`). It must stay on Changes rather than bouncing to
    // On device and staying stuck there when the LastSeen plan arrives.
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Syncing;
        device.device.device_revision = 10;
        device.device.attention.level = DeviceAttentionLevel::None;
        device.device.attention.reasons.clear();
        device.run = Some(running(4, true));
    });
    open.heard(1, &[DeviceChange::State], Some(running(4, true)));
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    let mut detached_stopped = running(4, false);
    detached_stopped.state = SyncRunState::Ended;
    detached_stopped.outcome = Some(ritornel_contract::DeviceOutcome::Stopped);
    open.fake.change(1, |device| {
        device.device.activity = DeviceActivity::Idle;
        device.device.device_revision = 11;
        device.device.to_copy_bytes = None;
        device.device.counts = None;
        device.plan = None;
        device.run = Some(detached_stopped);
    });
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    let mut last_seen = pre_plan.clone();
    last_seen.plan_revision = pre_plan.plan_revision + 3;
    last_seen.basis = ritornel_contract::DeviceBasis::LastSeen;
    open.fake.change(1, |device| {
        device.device.connection.attached = false;
        device.device.activity = DeviceActivity::Idle;
        device.device.device_revision = 12;
        device.device.to_copy_bytes = Some(last_seen.figures.to_copy_bytes);
        device.device.counts = Some(last_seen.counts);
        device.plan = Some(last_seen);
    });
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::Changes));

    // 6. A user-chosen tile stays chosen across the post-run hold and settle.
    open.act(|devices, cx| devices.show(View::Rules, cx));
    assert_eq!(open.view(), Some(View::Rules));
    open.fake.change(1, |device| {
        device.device.connection.attached = true;
        device.device.activity = DeviceActivity::Reading;
        device.device.device_revision = 13;
        device.device.to_copy_bytes = None;
        device.device.counts = None;
        device.plan = None;
    });
    open.heard(1, &[DeviceChange::State, DeviceChange::Plan], None);
    open.settle();
    assert_eq!(open.view(), Some(View::Rules));
}

#[gpui::test]
fn moving_a_limited_rule_to_exclude_keeps_its_limit(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    let mut limited = spec(11, DeviceRole::InOrder, None);
    limited.limit = Some(50);
    device.rules = vec![
        SyncRule {
            spec: limited.clone(),
            amount: DeviceAmount::default(),
            cut: DeviceAmount::default(),
        }
        .into(),
    ];
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let page = open.page.clone();
    let entries = page.update(open.cx, |page, _| page.row_entries(&limited));
    assert!(choose(&mut open, entries, "Exclude"), "Exclude is offered");
    open.settle();
    let sent = open.fake.last("devices.set");
    assert_eq!(sent["rules"][0]["role"], json!("exclude"));
    assert_eq!(sent["rules"][0]["limit"], json!(50));
}

#[gpui::test]
fn rule_edit_queued_behind_in_flight_set_pins_its_original_rules_revision(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    device.rules_revision = 3;
    device.rules = vec![
        SyncRule {
            spec: spec(11, DeviceRole::InOrder, None),
            amount: DeviceAmount::default(),
            cut: DeviceAmount::default(),
        }
        .into(),
    ];
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);

    // Hold a non-rules `devices.set` in flight.
    open.fake.hold("devices.set", true);
    open.act(|devices, cx| devices.rename("Renamed", cx));
    open.until(|fake| fake.asked("devices.set").len() == 1);

    // Edit rules while rename is in flight, based on local `rules_revision == 3`.
    open.act(|devices, cx| {
        devices.set_rules(cx, |rules| {
            rules.push(spec(12, DeviceRole::Always, None));
        });
    });

    // Meanwhile another client updates rules on the server (3 -> 4) and a detail
    // refresh arrives before the rename finishes.
    open.fake.change(1, |device| {
        device.rules_revision = 4;
    });
    open.heard(1, &[DeviceChange::Settings], None);
    open.settle();

    // Release the queue: the queued rule edit must still send `expectedRulesRevision: 3`
    // so the server detects the conflict rather than silently overwriting rev 4.
    open.fake.hold("devices.set", false);
    open.until(|fake| fake.asked("devices.set").len() == 2);
    let sent = open.fake.asked("devices.set");
    assert!(sent[0]["expectedRulesRevision"].is_null());
    assert_eq!(sent[1]["expectedRulesRevision"], json!(3));
}

#[gpui::test]
fn state_card_clears_when_last_attention_item_vanishes(cx: &mut TestAppContext) {
    let mut device = player(1, "Player");
    asks(&mut device, DeviceAttentionLevel::NeedsYou, &["conflict"]);
    let fake = Fake::with(vec![device]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);

    open.click("device-state");
    assert!(open.drawn("state-card"));

    // Clear the attention item so nothing remains in the state card.
    open.fake.change(1, |device| {
        device.device.attention.level = DeviceAttentionLevel::None;
        device.device.attention.reasons.clear();
    });
    open.heard(1, &[DeviceChange::State], None);
    open.settle();
    assert!(!open.drawn("state-card"));

    // Escape must NOT be swallowed by a ghost Card::State once emptied.
    let esc = gpui::Keystroke {
        modifiers: Modifiers::none(),
        key: "escape".to_owned(),
        key_char: None,
    };
    let consumed = open.page.update(open.cx, |page, cx| page.key(&esc, cx));
    assert!(!consumed);
}

/// An invented Zune over MTPZ: counter-based plays (no Last.fm scrobbling),
/// out-of-band metadata (no ID3v1), non-ejectable USB, device-managed layout.
fn zune(n: u8, name: &str) -> DeviceDetail {
    let mut device = player(n, name);
    device.device.family = ritornel_contract::DeviceFamily::Zune;
    device.device.icon.default = "player.zune".to_owned();
    device.device.connection.mode = Some(ritornel_contract::DeviceMode::Mtpz);
    device.facts.model = Some("Zune".to_owned());
    device.facts.firmware = Some("03.30".to_owned());
    device.facts.filesystem = None;
    device.facts.music_root = String::new();
    device.capabilities.plays = true;
    device.capabilities.scrobble = false;
    device.capabilities.id3v1 = false;
    device.capabilities.embedded_cover = false;
    device.capabilities.removable = true;
    device.capabilities.eject = false;
    device.settings.format = DeviceFormat::Encode {
        target: DeviceLossyTarget::Mp3 { mode: Mp3::V0 },
    }
    .into();
    device.settings.cover_px = Some(300);
    device.settings.id3v1 = false;
    device.settings.scrobble_plays = false;
    device.settings.log_clock = None;
    device.device.to_copy_bytes = Some(0);
    device.device.counts = Some(read!(json!({
        "add": count(0, 0),
        "replace": {
            "tags": count(0, 0), "cover": count(0, 0),
            "audio": count(0, 0), "format": count(0, 0),
        },
        "remove": count(0, 0),
        "retag": count(4, 0),
        "conflict": count(0, 0), "blocked": count(0, 0),
    })));
    if let Some(plan) = &mut device.plan {
        plan.figures = read!(figures(0));
        plan.figures_skipping_retags = read!(figures(0));
        plan.counts = device.device.counts.unwrap_or_default();
    }
    device.plays = Some(read!(json!({
        "lastReadAtMs": NOW,
        "count": 3,
        "deliveries": [
            { "delivery": { "type": "not_sent", "why": "undated" }, "count": 3 },
        ],
    })));
    device
}

#[test]
fn a_zune_s_words_tiles_retags_and_counter_play_windows_are_said_cleanly() {
    let device = zune(1, "Brown Zune");

    // Capabilities and facts behind its name.
    assert_eq!(may_eject(&device, None), None);
    assert_eq!(
        super::drawings::key(&device.device.icon, device.device.kind),
        "player.zune"
    );
    assert_eq!(
        words::layout(&ritornel_contract::DeviceFamily::Zune, "").as_deref(),
        Some("Managed by the device")
    );
    assert_eq!(words::cover(Some(300), false), "300 px");
    assert_eq!(words::cover(Some(300), true), "Embedded, 300 px");
    assert_eq!(words::cover(None, false), "None");
    assert_eq!(
        words::error(&SyncActionErrorCode::ReadFailed),
        "Its play count couldn’t be read, so it was left as it was."
    );
    let about = words::about(&device, Some("Hub"));
    assert!(
        about
            .iter()
            .any(|(k, v)| *k == "Layout" && v == "Managed by the device")
    );
    assert!(
        about
            .iter()
            .any(|(k, v)| *k == "Connection" && v == "USB 2.0 · MTP")
    );

    // A plan with only in-place retags waits on the person, counts tracks in
    // the tile and column, omits zero-byte row sizes, and never collides a
    // second "Retag" chip if Replace was selected before a replan.
    let state = words::state(&device.device, &clock());
    assert_eq!(state.words, "Changes pending");
    assert_eq!(state.column(), "4 tracks to retag");
    let mut open = super::model::Open::for_tests(device.clone());
    let tiles = tiles::of(&open, &device, &device.settings, &[], &clock());
    let changes_tile = tiles
        .iter()
        .find(|t| t.view == View::Changes)
        .map(|t| (t.value.as_str(), t.sub.as_str(), t.waits));
    assert_eq!(changes_tile, Some(("4 tracks", "to retag", true)));
    open.shown = Shown::Kind(SyncActionKind::Replace);
    let filter_labels: Vec<&str> = super::changes::filters(&open, &device)
        .into_iter()
        .map(|(_, label, _)| label)
        .collect();
    assert_eq!(filter_labels, vec!["All", "Replace", "Retag"]);
    assert_eq!(super::changes::bytes(0, Some(SyncActionKind::Retag)), None);
    assert_eq!(
        super::changes::bytes(4_000_000, Some(SyncActionKind::Remove)).as_deref(),
        Some("−4 MB")
    );
    let partial_retag: ritornel_contract::DevicePendingChange = read!(json!({
        "kind": "retag", "reason": "tags", "tracks": 2,
    }));
    assert_eq!(
        words::pending(&partial_retag, 5).as_deref(),
        Some("2 to retag")
    );

    // When both removals and in-place retags are planned, removals lead the
    // tile and column while both kinds keep their filter chips.
    let mut remove_and_retag = device.clone();
    if let Some(counts) = &mut remove_and_retag.device.counts {
        counts.remove = read!(count(2, 6_000_000));
    }
    if let Some(plan) = &mut remove_and_retag.plan {
        plan.counts.remove = read!(count(2, 6_000_000));
    }
    assert_eq!(
        words::state(&remove_and_retag.device, &clock()).column(),
        "2 tracks to remove"
    );
    let mixed_open = super::model::Open::for_tests(remove_and_retag.clone());
    let mixed_tiles = tiles::of(
        &mixed_open,
        &remove_and_retag,
        &remove_and_retag.settings,
        &[],
        &clock(),
    );
    assert_eq!(
        mixed_tiles
            .iter()
            .find(|t| t.view == View::Changes)
            .map(|t| (t.value.as_str(), t.sub.as_str(), t.waits)),
        Some(("6 MB", "to remove · 2 tracks", true))
    );
    let mixed_labels: Vec<&str> = super::changes::filters(&mixed_open, &remove_and_retag)
        .into_iter()
        .map(|(_, label, _)| label)
        .collect();
    assert_eq!(mixed_labels, vec!["All", "Remove", "Retag"]);

    // A zero-byte retag run counts changes with a unit in the tile, keeps
    // that unit on failure, and drives the progress bar by actions.
    let mut retag_run = running(4, true);
    retag_run.actions_done = 2;
    retag_run.actions_total = 4;
    retag_run.bytes_done = 0;
    retag_run.bytes_total = 0;
    retag_run.eta_ms = None;
    assert_eq!(super::room::share(&retag_run), 0.5);
    let mut running_device = device.clone();
    running_device.run = Some(retag_run.clone());
    let running_open = super::model::Open::for_tests(running_device.clone());
    let running_tiles = tiles::of(
        &running_open,
        &running_device,
        &running_device.settings,
        &[],
        &clock(),
    );
    assert_eq!(
        running_tiles
            .iter()
            .find(|t| t.view == View::Changes)
            .map(|t| (t.value.as_str(), t.sub.as_str(), t.status)),
        Some(("2 changes", "of 4", None))
    );
    retag_run.actions_failed = 1;
    running_device.run = Some(retag_run);
    let failed_open = super::model::Open::for_tests(running_device.clone());
    let failed_tiles = tiles::of(
        &failed_open,
        &running_device,
        &running_device.settings,
        &[],
        &clock(),
    );
    assert_eq!(
        failed_tiles
            .iter()
            .find(|t| t.view == View::Changes)
            .map(|t| (t.value.as_str(), t.sub.as_str(), t.status)),
        Some(("2 changes", "1 failed", Some(Status::Fail)))
    );

    // An unsupported USB driver surfaces an amber problem state.
    let mut blocked = device.clone();
    blocked.device.connection.problem = Some(DeviceProblem {
        reason: DeviceProblemReason::UnsupportedDriver,
    });
    assert_eq!(
        words::state(&blocked.device, &clock()).words,
        "Needs a USB driver"
    );

    // Counter play windows collapse shared months and years across British and
    // American styles, handle reversed bounds, one-sided bounds, and undated
    // rows cleanly.
    let play_with = |from: Option<i64>, to: Option<i64>| -> ritornel_contract::DevicePlay {
        read!(json!({
            "playId": PlayId::from(id(10)),
            "atMs": null,
            "notBeforeAtMs": from,
            "notAfterAtMs": to,
            "title": "Song",
            "artist": "Artist",
            "delivery": { "type": "not_sent", "why": "undated" },
        }))
    };
    let uk = clock();
    let us = Clock {
        style: Style {
            hour12: true,
            month_first: true,
        },
        ..clock()
    };
    assert_eq!(
        words::play_when(&play_with(Some(NOW - 2 * DAY), Some(NOW)), &uk),
        "28 Nov – today"
    );
    assert_eq!(
        words::play_when(&play_with(Some(NOW - 60_000), Some(NOW)), &uk),
        "Today"
    );
    // Prior-year windows collapse the shared month/year so they fit the column.
    let nov_28_2025 = NOW - 367 * DAY;
    let nov_30_2025 = NOW - 365 * DAY;
    let dec_02_2025 = NOW - 363 * DAY;
    assert_eq!(
        words::play_when(&play_with(Some(nov_28_2025), Some(nov_30_2025)), &uk),
        "28–30 Nov 2025"
    );
    assert_eq!(
        words::play_when(&play_with(Some(nov_28_2025), Some(nov_30_2025)), &us),
        "Nov 28–30, 2025"
    );
    assert_eq!(
        words::play_when(&play_with(Some(nov_28_2025), Some(dec_02_2025)), &uk),
        "28 Nov – 2 Dec 2025"
    );
    assert_eq!(
        words::play_when(&play_with(Some(nov_28_2025), Some(dec_02_2025)), &us),
        "Nov 28 – Dec 2, 2025"
    );
    // Reversed bounds still format in chronological order.
    assert_eq!(
        words::play_when(&play_with(Some(nov_30_2025), Some(nov_28_2025)), &uk),
        "28–30 Nov 2025"
    );
    // One-sided and unbounded windows.
    assert_eq!(
        words::play_when(&play_with(None, Some(NOW)), &uk),
        "Up to today"
    );
    assert_eq!(
        words::play_when(&play_with(Some(NOW - 2 * DAY), None), &uk),
        "Since 28 Nov"
    );
    assert_eq!(words::play_when(&play_with(None, None), &uk), "No time");

    // Even if `scrobble_plays` were true, `!capabilities.scrobble` alone blocks
    // any Last.fm connect-by warning.
    let mut away = device;
    away.device.connection.attached = false;
    away.capabilities.scrobble = false;
    away.settings.scrobble_plays = true;
    away.device.connect_by_at_ms = Some(NOW + 2 * DAY);
    assert_eq!(super::history::connect_by(&away, &clock()), None);
}

#[gpui::test]
fn a_zune_hides_unsupported_controls_omits_retag_sizes_and_keeps_counter_history_quiet(
    cx: &mut TestAppContext,
) {
    let mut device = zune(1, "Brown Zune");
    device.device.connection.attached = true;
    let fake = Fake::with(vec![device, player(2, "Rockbox")]);
    let mut retag_row = track(1, SyncActionKind::Retag);
    retag_row.reason = SyncActionReason::Tags;
    retag_row.bytes = 0;
    fake.there().rows = vec![retag_row];
    fake.there().plays = vec![read!(json!({
        "playId": PlayId::from(id(20)),
        "atMs": null,
        "notBeforeAtMs": NOW - 2 * DAY,
        "notAfterAtMs": NOW,
        "title": "Harbor Light",
        "artist": "Invented Artist",
        "delivery": { "type": "not_sent", "why": "undated" },
    }))];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);

    // Header: a non-ejectable Zune has no Eject button.
    assert!(!open.drawn("device-eject"));
    // Changes: fast in-place retags hide "Skip retags" and omit "0 bytes" from the row.
    assert_eq!(open.view(), Some(View::Changes));
    assert!(!open.drawn("skip-retags"));
    open.act(|devices, cx| devices.group(DeviceGroupBy::Track, cx));
    assert!(!open.drawn("row-size"));

    // Column percent tracks a zero-byte retag run once copying begins.
    open.fake.change(2, |other| {
        other.device.activity = DeviceActivity::Syncing;
    });
    let mut zero_byte_run = running(9, true);
    zero_byte_run.actions_done = 2;
    zero_byte_run.actions_total = 4;
    zero_byte_run.bytes_done = 0;
    zero_byte_run.bytes_total = 0;
    open.heard(2, &[DeviceChange::State], Some(zero_byte_run));
    open.settle();
    assert_eq!(open.look(|devices| devices.percent(id(2))), Some(50));

    // Rules: MP3 V0 is chosen, yet ID3v1 stays hidden because metadata is out-of-band.
    open.act(|devices, cx| devices.show(View::Rules, cx));
    assert!(open.drawn("format-and-storage"));
    assert!(!open.drawn("device-id3v1"));

    // History: Import plays and the counter-player note show; Scrobble, Play
    // log clock, the undated count bar and per-row undated badge stay hidden.
    open.act(|devices, cx| devices.show(View::History, cx));
    assert!(open.drawn("read-plays"));
    assert!(open.drawn("counter-plays-note"));
    assert!(!open.drawn("scrobble-plays"));
    assert!(!open.drawn("device-log-clock"));
    assert!(!open.drawn("play-counts"));
    assert!(open.drawn("play-row"));
    assert!(!open.drawn("row-about"));

    // If an unexpected delivery (such as unmatched) arrives alongside undated
    // plays on a counter player, the counts bar still surfaces it.
    open.fake.change(1, |zune| {
        zune.device.device_revision = 3;
        zune.plays = Some(read!(json!({
            "lastReadAtMs": NOW,
            "count": 4,
            "deliveries": [
                { "delivery": { "type": "not_sent", "why": "undated" }, "count": 3 },
                { "delivery": { "type": "not_sent", "why": "unmatched" }, "count": 1 },
            ],
        })));
    });
    open.heard(1, &[DeviceChange::Plays], None);
    open.settle();
    assert!(open.drawn("play-counts"));
}

#[gpui::test]
fn devices_tab_traversal_arrow_keys_activation_and_escape_work_without_mouse(
    cx: &mut TestAppContext,
) {
    use gpui::{
        Context, FocusHandle, InteractiveElement as _, KeyDownEvent, KeyUpEvent, Keystroke,
        PlatformInput, Render, Window, div,
    };

    struct DevicesHost {
        focus: FocusHandle,
        page: Entity<DevicesPage>,
    }

    impl Render for DevicesHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            let page = self.page.clone();
            div()
                .id("devices-host")
                .track_focus(&self.focus)
                .size_full()
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if ritornel_ui::handle_tab_navigation(event, None, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if page.update(cx, |p, cx| p.key(&event.keystroke, cx)) {
                        cx.stop_propagation();
                    }
                })
                .child(self.page.clone())
        }
    }

    let press = |cx: &mut VisualTestContext, spec: &'static str| {
        let keystroke =
            Keystroke::parse(spec).unwrap_or_else(|e| unreachable!("bad key {spec}: {e}"));
        cx.update(|window, cx| {
            let _ = window.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
        });
        assert!(cx.refresh().is_ok());
        cx.run_until_parked();
    };

    cx.executor().allow_parking();
    let fake = Fake::with(vec![player(1, "Alpha Player"), player(2, "Beta Player")]);
    let mut net = hub(&fake);
    let Some(client) = Arc::get_mut(&mut net.client) else {
        unreachable!("test net owns the only client handle");
    };
    let events = client.take_events();
    let net = Arc::new(net);
    let link = cx.update(crate::link::unlinked);
    let notices = cx.new(|_| Notices::default());
    let devices = cx.new(|cx| Devices::new(&link, notices, cx));
    let (host, cx) = cx.add_window_view(|window, cx| {
        let focus = cx.focus_handle();
        let page = cx.new(|cx| {
            DevicesPage::new(
                devices.clone(),
                test_drives(&devices, cx),
                focus.clone(),
                cx,
            )
        });
        window.focus(&focus, cx);
        DevicesHost { focus, page }
    });
    cx.simulate_window_resize(cx.window_handle(), size(px(1400.), px(1000.)));
    link.update(cx, |link, cx| link.connect(net, events, cx));
    let wait_for_about = |cx: &mut VisualTestContext| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while cx.debug_bounds("device-about").is_none() {
            assert!(Instant::now() < deadline, "About button never appeared");
            cx.run_until_parked();
            assert!(cx.refresh().is_ok());
            std::thread::yield_now();
        }
    };
    wait_for_about(cx);
    let page = host.read_with(cx, |h, _| h.page.clone());

    // The arrows move both selection and focus while device details are loading.
    press(cx, "tab");
    assert_eq!(devices.read_with(cx, |d, _| d.open_id()), Some(id(1)));
    let alpha = cx.update(|window, cx| window.focused(cx));
    fake.hold("devices.get", true);
    press(cx, "down");
    assert_eq!(devices.read_with(cx, |d, _| d.open_id()), Some(id(2)));
    press(cx, "up");
    assert_eq!(devices.read_with(cx, |d, _| d.open_id()), Some(id(1)));

    assert!(cx.debug_bounds("device-about").is_none());
    fake.hold("devices.get", false);
    wait_for_about(cx);
    assert_eq!(cx.update(|window, cx| window.focused(cx)), alpha);

    // Walk the sidebar into the header without activating another device.
    press(cx, "tab"); // Beta
    press(cx, "tab"); // Add device
    press(cx, "tab"); // About
    press(cx, "tab"); // Sync
    press(cx, "shift-tab");
    press(cx, "enter");
    assert_eq!(
        page.read_with(cx, |p, _| p.card),
        Some((id(1), super::Card::About))
    );
    assert!(cx.debug_bounds("about-card").is_some());
    press(cx, "escape");
    assert!(cx.debug_bounds("about-card").is_none());
    assert_eq!(page.read_with(cx, |p, _| p.card), None);

    // Pass the header actions to reach the Changes tile.
    press(cx, "tab"); // Sync
    press(cx, "tab"); // Eject
    press(cx, "tab"); // Device actions
    press(cx, "tab"); // Changes
    assert_eq!(
        devices.read_with(cx, |d, _| d.open.as_ref().map(super::model::Open::view)),
        Some(View::Changes)
    );
    press(cx, "right");
    assert_eq!(
        devices.read_with(cx, |d, _| d.open.as_ref().map(super::model::Open::view)),
        Some(View::Rules)
    );

    // Escape dismisses the Forget confirmation notice.
    page.update(cx, |p, cx| {
        p.forgetting = Some(id(1));
        cx.notify();
    });
    assert!(cx.refresh().is_ok());
    press(cx, "escape");
    assert_eq!(page.read_with(cx, |p, _| p.forgetting), None);
}

#[gpui::test]
fn keyboard_icon_card_selects_on_return_without_reopening_and_closes_on_competing_overlay(
    cx: &mut TestAppContext,
) {
    use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, PlatformInput};

    let fake = Fake::with(vec![player(1, "Player")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    let page = open.page.clone();
    let press = |open: &mut Open, spec: &'static str| {
        let keystroke =
            Keystroke::parse(spec).unwrap_or_else(|e| unreachable!("bad key {spec}: {e}"));
        open.cx.update(|window, cx| {
            let _ = window.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
        });
        open.settle();
    };

    // Focus the About button (a keyboard opener) before opening Icon… so a
    // Return-reopen bug on KeyUp would reopen About or Icon card.
    open.cx.update(|window, cx| {
        window.focus_next(cx);
        window.refresh();
    });
    open.settle();
    let entries = page.update(open.cx, |page, cx| page.device_entries(cx));
    assert!(choose(&mut open, entries, "Icon…"), "Icon… is offered");
    assert!(open.drawn("icon-card"));

    // Move selection and confirm with full KeyDown + KeyUp of Return.
    press(&mut open, "right");
    press(&mut open, "enter");
    assert!(!open.drawn("icon-card"), "Return must not reopen icon-card");
    assert!(
        !open.drawn("about-card"),
        "Return KeyUp must not activate restored opener"
    );
    assert!(
        !open.fake.asked("devices.set").is_empty(),
        "Return must apply the selected icon"
    );

    // Mutual exclusion: opening another transient overlay (such as Search via
    // Cmd+F) closes an open Devices card immediately.
    open.click("device-about");
    assert!(open.drawn("about-card"));
    open.cx.update(|window, cx| {
        ritornel_ui::OverlayHost::open("search-results", None, |_| {}, window, cx);
    });
    open.settle();
    assert!(
        !open.drawn("about-card"),
        "opening Search via OverlayHost must close open Devices card"
    );
}

#[gpui::test]
fn tabbing_to_offscreen_devices_rule_select_scrolls_field_and_label_into_view(
    cx: &mut TestAppContext,
) {
    // Two devices show the left device column, and 860x440 matches the shell's
    // content viewport inside an 860x560 window (minus title bar and player bar).
    let fake = Fake::with(vec![folder(1, "Pocket DAP"), folder(2, "Other Folder")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.cx.simulate_window_resize(
        open.cx.window_handle(),
        gpui::size(gpui::px(860.), gpui::px(440.)),
    );
    open.act(|devices, cx| devices.show(View::Rules, cx));
    open.settle();

    let body = open
        .cx
        .debug_bounds("device-body")
        .unwrap_or_else(|| unreachable!("device-body"));
    let initial_full = open
        .cx
        .debug_bounds("device-full")
        .unwrap_or_else(|| unreachable!("device-full"));
    assert!(
        initial_full.bottom() > body.bottom(),
        "precondition: lower select starts off-screen at 860x560: \
         body={body:?} select={initial_full:?}"
    );
    assert_eq!(open.page.read_with(open.cx, |p, _| p.top), 0.);

    // Step Tab through the page until focus reaches the lower Format and storage row;
    // autoscroll_on_focus schedules the scroll on the next frame and brings the select
    // and its label cleanly inside device-body.
    for _ in 0..24 {
        open.cx.update(|window, cx| {
            window.focus_next(cx);
            window.refresh();
        });
        assert!(open.cx.refresh().is_ok());
        if open.cx.update(|window, cx| window.simulate_next_frame(cx)) > 0 {
            assert!(open.cx.refresh().is_ok());
        }
        if open.page.read_with(open.cx, |p, _| p.top) > 0. {
            break;
        }
    }
    let scrolled_top = open.page.read_with(open.cx, |p, _| p.top);
    assert!(
        scrolled_top > 0.,
        "tabbing to off-screen rules fields must scroll device-body"
    );

    // Even if scrolled manually back to top, reveal_and_open scrolls the select and its
    // label back into device-body and delivers the freshly painted post-scroll bounds.
    open.page.update(open.cx, |page, cx| {
        page.top = 0.;
        cx.notify();
    });
    open.settle();
    let offscreen = open
        .cx
        .debug_bounds("device-full")
        .unwrap_or_else(|| unreachable!("device-full"));
    assert!(offscreen.bottom() > body.bottom());
    let opened_at = std::rc::Rc::new(std::cell::Cell::new(None));
    let capture = std::rc::Rc::clone(&opened_at);
    let page_entity = open.page.clone();
    open.cx.update(|window, cx| {
        page_entity.update(cx, |page, cx| {
            page.reveal_and_open(
                "device-full",
                offscreen,
                window,
                cx,
                move |_, fresh, _, _| capture.set(Some(fresh)),
            );
        });
    });
    // Frame N+1 paints the scrolled body and updates the tracked bounds cell;
    // Frame N+2 delivers those freshly painted post-scroll bounds to the menu opener.
    assert!(open.cx.update(|window, cx| window.simulate_next_frame(cx)) > 0);
    assert!(open.cx.refresh().is_ok());
    assert!(open.cx.update(|window, cx| window.simulate_next_frame(cx)) > 0);
    let adjusted = opened_at
        .get()
        .unwrap_or_else(|| unreachable!("reveal_and_open must deliver post-scroll bounds"));
    let painted = open
        .cx
        .debug_bounds("device-full")
        .unwrap_or_else(|| unreachable!("device-full"));
    assert_eq!(
        adjusted, painted,
        "menu anchor must use the real post-scroll painted bounds"
    );
    assert!(
        adjusted.bottom() <= body.bottom(),
        "adjusted menu anchor must sit inside device-body: body={body:?} adjusted={adjusted:?}"
    );
    assert!(
        adjusted.top() - gpui::px(24.) >= body.top(),
        "field label above select must stay inside device-body: \
         body={body:?} adjusted={adjusted:?}"
    );
}

#[gpui::test]
fn idle_tab_to_offscreen_rules_select_requests_redraw_and_scrolls_into_view(
    cx: &mut TestAppContext,
) {
    let fake = Fake::with(vec![folder(1, "Pocket DAP"), folder(2, "Other Folder")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.cx.simulate_window_resize(
        open.cx.window_handle(),
        gpui::size(gpui::px(860.), gpui::px(380.)),
    );
    open.act(|devices, cx| devices.show(View::Rules, cx));
    open.settle();

    let body = open
        .cx
        .debug_bounds("device-body")
        .unwrap_or_else(|| unreachable!("device-body"));
    let initial = open
        .cx
        .debug_bounds("device-purpose")
        .unwrap_or_else(|| unreachable!("device-purpose"));
    assert!(
        initial.bottom() > body.bottom(),
        "precondition: Made for starts off-screen at 860x380: body={body:?} select={initial:?}"
    );

    // Step Tab with the app completely idle until autoscroll triggers on the first
    // off-screen Rules select ("Made for"). Do NOT press another Tab or fake a playback
    // frame afterwards: the single Tab that focuses Made for must itself schedule a
    // redraw so Made for and its label actually appear inside device-body.
    let mut triggered_step = None;
    for step in 1..=24 {
        open.cx.update(|window, cx| {
            window.focus_next(cx);
            window.refresh();
        });
        assert!(open.cx.refresh().is_ok());
        let scheduled = open.cx.update(|window, cx| window.simulate_next_frame(cx));
        let top_before_next = open.page.read_with(open.cx, |p, _| p.top);
        if scheduled > 0 {
            assert!(open.cx.refresh().is_ok());
        }
        let top_after = open.page.read_with(open.cx, |p, _| p.top);
        if top_before_next > 0. || top_after > 0. {
            triggered_step = Some((step, scheduled));
            break;
        }
    }
    let (step, scheduled) =
        triggered_step.unwrap_or_else(|| unreachable!("Tab never reached off-screen Rules select"));
    assert!(
        scheduled > 0,
        "step {step}: autoscroll during prepaint must request a follow-up frame when idle"
    );
    let now = open
        .cx
        .debug_bounds("device-purpose")
        .unwrap_or_else(|| unreachable!("device-purpose"));
    assert!(
        now.bottom() <= body.bottom() && now.top() - gpui::px(24.) >= body.top(),
        "step {step}: Made for and its label must be painted inside device-body right after \
         the Tab that focuses it: body={body:?} select={now:?}"
    );
}

#[gpui::test]
fn idle_tab_forward_and_shift_tab_backward_keep_every_rules_control_in_view(
    cx: &mut TestAppContext,
) {
    let mut dap = folder(1, "Pocket DAP");
    dap.rules = vec![
        SyncRule {
            spec: spec(10, DeviceRole::InOrder, None),
            amount: DeviceAmount::default(),
            cut: DeviceAmount::default(),
        }
        .into(),
    ];
    let fake = Fake::with(vec![dap]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    // 860x432 matches the shell's content area inside an 860x560 window (560 - 52 - 76).
    open.cx.simulate_window_resize(
        open.cx.window_handle(),
        gpui::size(gpui::px(860.), gpui::px(432.)),
    );
    open.act(|devices, cx| devices.show(View::Rules, cx));
    open.settle();

    let body = open
        .cx
        .debug_bounds("device-body")
        .unwrap_or_else(|| unreachable!("device-body"));
    let stops: [(&'static str, f32); 12] = [
        ("add-rule", 0.),
        ("rule-row", 0.),
        ("add-always", 0.),
        ("add-exclude", 0.),
        ("review-changes", 0.),
        ("device-purpose", 24.),
        ("device-format", 24.),
        ("device-covers", 24.),
        ("device-reserve", 24.),
        ("device-limit", 24.),
        ("device-full", 24.),
        ("device-on-change", 24.),
    ];
    let initial_last = open
        .cx
        .debug_bounds("device-on-change")
        .unwrap_or_else(|| unreachable!("device-on-change"));
    assert!(
        initial_last.bottom() > body.bottom(),
        "precondition: lower rules controls start off-screen: body={body:?} last={initial_last:?}"
    );

    let step_idle = |cx: &mut gpui::VisualTestContext, forward: bool| {
        cx.update(|window, cx| {
            if forward {
                window.focus_next(cx);
            } else {
                window.focus_prev(cx);
            }
            window.refresh();
        });
        assert!(cx.refresh().is_ok());
        if cx.update(|window, cx| window.simulate_next_frame(cx)) > 0 {
            assert!(cx.refresh().is_ok());
        }
    };

    // Advance Tab past the fixed device header until focus enters device-body (first stop),
    // recording header handles so wrap-around past the last body stop is verified directly.
    let mut header_handles = Vec::new();
    let mut entered = false;
    for _ in 0..20 {
        step_idle(open.cx, true);
        if open
            .page
            .read_with(open.cx, |p, _| p.revealed.borrow().is_some())
        {
            entered = true;
            break;
        }
        if let Some(handle) = open.cx.update(|window, cx| window.focused(cx)) {
            header_handles.push(handle);
        }
    }
    assert!(
        entered,
        "Tab must enter device-body and reveal its first stop"
    );
    assert!(
        !header_handles.is_empty(),
        "precondition: device header has tab stops"
    );

    // Walk forward across every focusable control in Rules with the window idle.
    let mut visited: Vec<gpui::FocusHandle> = Vec::with_capacity(stops.len());
    for (idx, &(selector, label_above)) in stops.iter().enumerate() {
        if idx > 0 {
            step_idle(open.cx, true);
        }
        let focused = open
            .cx
            .update(|window, cx| window.focused(cx))
            .unwrap_or_else(|| unreachable!("forward stop {idx} ({selector}) must have focus"));
        assert!(
            !visited.contains(&focused),
            "forward stop {idx} ({selector}) repeated an earlier FocusHandle"
        );
        visited.push(focused);
        let bounds = open
            .cx
            .debug_bounds(selector)
            .unwrap_or_else(|| unreachable!("forward stop {idx} ({selector}) missing bounds"));
        assert!(
            bounds.top() - gpui::px(label_above) >= body.top() && bounds.bottom() <= body.bottom(),
            "forward stop {idx} ({selector}) must be inside device-body: \
             body={body:?} bounds={bounds:?} label_above={label_above}"
        );
    }
    let scrolled_bottom = open.page.read_with(open.cx, |p, _| p.top);
    assert!(
        scrolled_bottom > 0.,
        "tabbing to the bottom of Rules must scroll device-body"
    );
    let top_control_scrolled_out = open
        .cx
        .debug_bounds("add-rule")
        .unwrap_or_else(|| unreachable!("add-rule"));
    assert!(
        top_control_scrolled_out.top() < body.top(),
        "precondition: add-rule scrolled above device-body before Shift-Tab pass: \
         body={body:?} add_rule={top_control_scrolled_out:?}"
    );

    // One more Tab must wrap back to the first header stop outside device-body,
    // proving `stops` covered every focusable control on the Rules page.
    step_idle(open.cx, true);
    assert!(
        open.page
            .read_with(open.cx, |p, _| p.revealed.borrow().is_none()),
        "Tab past last Rules control must leave device-body"
    );
    assert_eq!(
        open.cx.update(|window, cx| window.focused(cx)),
        header_handles.first().cloned(),
        "Tab past last Rules control must wrap back to the first header stop"
    );
    step_idle(open.cx, false);
    assert_eq!(
        open.cx.update(|window, cx| window.focused(cx)),
        visited.last().cloned(),
        "Shift-Tab back into device-body must land on the last Rules control"
    );

    // Now Shift-Tab backwards through every single stop in reverse order with the window idle.
    for idx in (0..stops.len() - 1).rev() {
        let (selector, label_above) = stops[idx];
        step_idle(open.cx, false);
        let focused = open
            .cx
            .update(|window, cx| window.focused(cx))
            .unwrap_or_else(|| unreachable!("reverse stop {idx} ({selector}) must have focus"));
        assert_eq!(
            focused, visited[idx],
            "reverse stop {idx} ({selector}) must visit exact same FocusHandle"
        );
        let bounds = open
            .cx
            .debug_bounds(selector)
            .unwrap_or_else(|| unreachable!("reverse stop {idx} ({selector}) missing bounds"));
        assert!(
            bounds.top() - gpui::px(label_above) >= body.top() && bounds.bottom() <= body.bottom(),
            "reverse stop {idx} ({selector}) must be inside device-body: \
             body={body:?} bounds={bounds:?} label_above={label_above}"
        );
    }
    assert!(
        open.page.read_with(open.cx, |p, _| p.top) < 1.,
        "Shift-Tab back to add-rule must return device-body to the top"
    );
    step_idle(open.cx, false);
    assert!(
        open.page
            .read_with(open.cx, |p, _| p.revealed.borrow().is_none()),
        "Shift-Tab past first Rules control must leave device-body"
    );
}

#[gpui::test]
fn rules_setting_menu_from_dropped_device_does_not_write_to_newly_selected_device(
    cx: &mut TestAppContext,
) {
    let mut a = folder(1, "Device A");
    let mut b = folder(2, "Device B");
    a.settings.when_full = DeviceWhenFull::Ask;
    b.settings.when_full = DeviceWhenFull::Ask;
    let fake = Fake::with(vec![a, b.clone()]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.choose(1);
    open.act(|devices, cx| devices.show(View::Rules, cx));
    assert_eq!(open.look(Devices::open_id), Some(id(1)));

    // Open "When space runs out" on Device A before the list refreshes.
    let stale_entries = super::rules::when_full_entries(&open.devices, id(1), DeviceWhenFull::Ask);

    // A device-list refresh drops Device A and automatically opens Device B.
    open.fake.there().devices = vec![b];
    open.act(Devices::read_list);
    assert_eq!(open.look(Devices::open_id), Some(id(2)));
    assert!(open.fake.asked("devices.set").is_empty());

    // Choosing "Sync what fits" from Device A's stale menu must do nothing to Device B.
    assert!(
        choose(&mut open, stale_entries, "Sync what fits"),
        "Sync what fits is offered"
    );
    open.settle();
    assert!(
        open.fake.asked("devices.set").is_empty(),
        "stale menu from dropped Device A must not write to Device B"
    );
    assert_eq!(
        open.look(|devices| Some(devices.settings()?.when_full)),
        Some(DeviceWhenFull::Ask)
    );

    // Choosing the same option from a menu opened on Device B writes to Device B.
    let current_entries =
        super::rules::when_full_entries(&open.devices, id(2), DeviceWhenFull::Ask);
    assert!(choose(&mut open, current_entries, "Sync what fits"));
    open.settle();
    let set = open.fake.last("devices.set");
    assert_eq!(set["deviceId"], json!(DeviceId::from(id(2))));
    assert_eq!(set["whenFull"], json!("fill"));
}

#[gpui::test]
fn deferred_format_menu_from_dropped_device_does_not_open_for_newly_selected_device(
    cx: &mut TestAppContext,
) {
    let a = folder(1, "Device A");
    let b = folder(2, "Device B");
    let fake = Fake::with(vec![a, b.clone()]);
    fake.there().formats = vec![offer(LOSSLESS_CD, true), offer(V0, true)];
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.cx.simulate_window_resize(
        open.cx.window_handle(),
        gpui::size(gpui::px(860.), gpui::px(440.)),
    );
    open.choose(1);
    open.act(|devices, cx| devices.show(View::Rules, cx));
    open.settle();
    assert_eq!(open.look(Devices::open_id), Some(id(1)));

    // Scroll so the Format button itself is clickable inside device-body while its
    // label above sits above the viewport, causing reveal_and_open to defer across frames.
    let body = open
        .cx
        .debug_bounds("device-body")
        .unwrap_or_else(|| unreachable!("device-body"));
    let format_bounds = open
        .cx
        .debug_bounds("device-format")
        .unwrap_or_else(|| unreachable!("device-format"));
    let scroll_to: f32 = (format_bounds.origin.y - body.origin.y - px(4.)).into();
    assert!(scroll_to > 0., "Format button starts below body top");
    open.page.update(open.cx, |page, cx| {
        page.scroll_by_delta(scroll_to, cx);
    });
    open.settle();
    assert!(
        open.page.read_with(open.cx, |p, _| p.top) > 0.,
        "device-body must actually scroll before clicking Format"
    );

    // Click Format on Device A; reveal_and_open scrolls and defers the menu open.
    open.click("device-format");
    assert!(
        !open.cx.read(|cx| crate::menu::is_open("device-format", cx)),
        "Format menu must still be deferred across frames"
    );

    // Before the deferred frames run, a refresh drops Device A and opens Device B on Rules.
    open.fake.there().devices = vec![b];
    open.act(Devices::read_list);
    open.act(|devices, cx| devices.show(View::Rules, cx));
    assert_eq!(open.look(Devices::open_id), Some(id(2)));

    // Run both deferred frames: the stale deferred open from Device A must abort.
    assert!(open.cx.update(|window, cx| window.simulate_next_frame(cx)) > 0);
    assert!(open.cx.refresh().is_ok());
    assert!(open.cx.update(|window, cx| window.simulate_next_frame(cx)) > 0);
    open.settle();
    assert!(
        !open.cx.read(|cx| crate::menu::is_open("device-format", cx)),
        "deferred Format open from dropped Device A must not open a menu on Device B"
    );

    // Calling open_formats directly with Device A's ID while Device B is open also aborts.
    let page_entity = open.page.clone();
    open.cx.update(|window, cx| {
        page_entity.update(cx, |page, cx| {
            page.open_formats(id(1), format_bounds, window, cx);
        });
    });
    open.settle();
    assert!(
        !open.cx.read(|cx| crate::menu::is_open("device-format", cx)),
        "open_formats bound to Device A must not open while Device B is selected"
    );
    assert!(open.fake.asked("devices.set").is_empty());

    // Positive control: calling open_formats for the currently open Device B opens it.
    open.cx.update(|window, cx| {
        page_entity.update(cx, |page, cx| {
            page.open_formats(id(2), format_bounds, window, cx);
        });
    });
    open.settle();
    assert!(
        open.cx.read(|cx| crate::menu::is_open("device-format", cx)),
        "open_formats bound to Device B opens normally"
    );
}

#[test]
fn chip_disabled_exposes_a11y_without_focus_or_click_actions() {
    use gpui::{AccessibleAction, Element as _, Role as A11yRole, Toggled};

    for on in [false, true] {
        for disabled in [false, true] {
            let chip = super::rows::chip("Skip retags", None, on, disabled, |_, _, _| {});
            let mut node = Default::default();
            chip.write_a11y_info(&mut node);
            assert_eq!(chip.a11y_role(), Some(A11yRole::Button));
            assert_eq!(node.label(), Some("Skip retags"));
            assert_eq!(node.toggled(), Some(Toggled::from(on)));
            assert_eq!(
                node.supports_action(AccessibleAction::Focus),
                !disabled,
                "on={on}, disabled={disabled}"
            );
            assert_eq!(
                node.supports_action(AccessibleAction::Click),
                !disabled,
                "on={on}, disabled={disabled}"
            );
        }
    }
}

fn press_key(cx: &mut VisualTestContext, spec: &'static str) {
    use gpui::{KeyDownEvent, KeyUpEvent, Keystroke, PlatformInput};

    let keystroke = Keystroke::parse(spec).unwrap_or_else(|e| unreachable!("bad key {spec}: {e}"));
    cx.update(|window, cx| {
        let _ = window.dispatch_event(
            PlatformInput::KeyDown(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            }),
            cx,
        );
        let _ = window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
    });
    assert!(cx.refresh().is_ok());
    cx.run_until_parked();
}

#[gpui::test]
fn chip_keyboard_activation_works_while_disabled_blocks_input(cx: &mut TestAppContext) {
    use gpui::{Context, FocusHandle, InteractiveElement as _, KeyDownEvent, Render, Window, div};

    struct ChipHost {
        focus: FocusHandle,
        disabled_clicks: usize,
        first_clicks: usize,
        second_clicks: usize,
    }

    impl Render for ChipHost {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
            div()
                .id("chip-host")
                .track_focus(&self.focus)
                .size_full()
                .p(px(32.))
                .flex()
                .gap(px(12.))
                .on_key_down(|event: &KeyDownEvent, window, cx| {
                    if ritornel_ui::handle_tab_navigation(event, None, window, cx) {
                        cx.stop_propagation();
                    }
                })
                .child(super::rows::chip(
                    "Skip retags",
                    None,
                    false,
                    true,
                    cx.listener(|host, _, _, _| host.disabled_clicks += 1),
                ))
                .child(super::rows::chip(
                    "Add",
                    Some(14),
                    false,
                    false,
                    cx.listener(|host, _, _, cx| {
                        host.first_clicks += 1;
                        cx.notify();
                    }),
                ))
                .child(super::rows::chip(
                    "All",
                    Some(47),
                    true,
                    false,
                    cx.listener(|host, _, _, cx| {
                        host.second_clicks += 1;
                        cx.notify();
                    }),
                ))
        }
    }

    let (host, cx) = cx.add_window_view(|window, cx| {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        ChipHost {
            focus,
            disabled_clicks: 0,
            first_clicks: 0,
            second_clicks: 0,
        }
    });
    cx.simulate_window_resize(cx.window_handle(), size(px(640.), px(200.)));
    assert!(cx.refresh().is_ok());

    let has_hover_fill = |cx: &mut VisualTestContext| {
        let hover_bg = gpui::Hsla::from(crate::theme::fill());
        cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            window
                .rendered_scene()
                .quads
                .iter()
                .any(|quad| quad.background.as_solid() == Some(hover_bg))
        })
    };

    let disabled = cx
        .debug_bounds("filter-Skip retags")
        .unwrap_or_else(|| unreachable!("filter-Skip retags"));
    let first_bounds = cx
        .debug_bounds("filter-Add")
        .unwrap_or_else(|| unreachable!("filter-Add"));

    // Hovering a disabled off-chip paints no hover fill; hovering an enabled one does.
    assert!(!has_hover_fill(cx));
    cx.simulate_mouse_move(disabled.center(), None, Modifiers::none());
    assert!(cx.refresh().is_ok());
    assert!(!has_hover_fill(cx));

    cx.simulate_mouse_move(first_bounds.center(), None, Modifiers::none());
    assert!(cx.refresh().is_ok());
    assert!(has_hover_fill(cx));

    cx.simulate_mouse_move(disabled.center(), None, Modifiers::none());
    assert!(cx.refresh().is_ok());
    assert!(!has_hover_fill(cx));

    // Clicking the disabled chip never fires its handler.
    cx.simulate_click(disabled.center(), Modifiers::none());
    assert_eq!(host.read_with(cx, |h, _| h.disabled_clicks), 0);

    // Tab skips the disabled chip and lands on Add; Enter, Space, and click all activate it.
    press_key(cx, "tab");
    press_key(cx, "enter");
    press_key(cx, "space");
    assert_eq!(host.read_with(cx, |h, _| h.first_clicks), 2);
    assert_eq!(host.read_with(cx, |h, _| h.disabled_clicks), 0);

    cx.simulate_click(first_bounds.center(), Modifiers::none());
    assert_eq!(host.read_with(cx, |h, _| h.first_clicks), 3);

    // Focus cycles across only the two enabled chips (disabled is never a tab stop).
    let first = cx.update(|w, cx| w.focused(cx));
    press_key(cx, "tab");
    let second = cx.update(|w, cx| w.focused(cx));
    press_key(cx, "tab");
    let third = cx.update(|w, cx| w.focused(cx));
    assert_ne!(first, second);
    assert_eq!(third, first, "disabled chip must not take Tab focus");
}

#[gpui::test]
fn read_only_skip_retags_chip_is_inert_while_filters_stay_active(cx: &mut TestAppContext) {
    use gpui::{Context, FocusHandle, InteractiveElement as _, KeyDownEvent, Render, Window, div};

    struct DevicesHost {
        focus: FocusHandle,
        page: Entity<DevicesPage>,
    }

    impl Render for DevicesHost {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl gpui::IntoElement {
            div()
                .id("devices-host")
                .track_focus(&self.focus)
                .size_full()
                .on_key_down(|event: &KeyDownEvent, window, cx| {
                    if ritornel_ui::handle_tab_navigation(event, None, window, cx) {
                        cx.stop_propagation();
                    }
                })
                .child(self.page.clone())
        }
    }

    fn tab_stop_count(focus: &FocusHandle, cx: &mut VisualTestContext) -> usize {
        cx.update(|w, cx| w.focus(focus, cx));
        assert!(cx.refresh().is_ok());
        let mut stops = Vec::new();
        for _ in 0..64 {
            press_key(cx, "tab");
            let now = cx.update(|w, cx| w.focused(cx));
            assert!(now.is_some(), "expected a focusable stop");
            if stops.first() == Some(&now) {
                return stops.len();
            }
            stops.push(now);
        }
        unreachable!("focus ring did not wrap within 64 stops");
    }

    fn mount(
        changes_library: bool,
        cx: &mut TestAppContext,
    ) -> (
        Fake,
        Entity<Link>,
        Entity<Devices>,
        FocusHandle,
        &mut VisualTestContext,
    ) {
        cx.executor().allow_parking();
        let mut device = player(1, "Player");
        if let Some(plan) = &mut device.plan {
            // Keep an audio replace so the Replace filter chip stays present when
            // tag/cover retags drop to zero and only Skip retags disappears.
            plan.counts.replace.audio = read!(count(1, 50_000_000));
        }
        let fake = Fake::with(vec![device]);
        let mut net = hub(&fake);
        net.changes_library = changes_library;
        let Some(client) = Arc::get_mut(&mut net.client) else {
            unreachable!("test net owns the only client handle");
        };
        let events = client.take_events();
        let net = Arc::new(net);
        let link = cx.update(crate::link::unlinked);
        let notices = cx.new(|_| Notices::default());
        let devices = cx.new(|cx| Devices::new(&link, notices, cx));
        let (host, vcx) = cx.add_window_view(|window, cx| {
            let focus = cx.focus_handle();
            let page = cx.new(|cx| {
                DevicesPage::new(
                    devices.clone(),
                    test_drives(&devices, cx),
                    focus.clone(),
                    cx,
                )
            });
            window.focus(&focus, cx);
            DevicesHost { focus, page }
        });
        let focus = host.read_with(vcx, |h, _| h.focus.clone());
        vcx.simulate_window_resize(vcx.window_handle(), size(px(1400.), px(1000.)));
        link.update(vcx, |link, cx| link.connect(net, events, cx));
        let deadline = Instant::now() + Duration::from_secs(60);
        while vcx.debug_bounds("skip-retags").is_none() {
            assert!(Instant::now() < deadline, "skip-retags never appeared");
            vcx.run_until_parked();
            assert!(vcx.refresh().is_ok());
            std::thread::yield_now();
        }
        (fake, link, devices, focus, vcx)
    }

    fn drop_retags(fake: &Fake, link: &Entity<Link>, vcx: &mut VisualTestContext) {
        fake.change(1, |device| {
            if let Some(plan) = &mut device.plan {
                plan.counts.replace.tags = Default::default();
                plan.counts.replace.cover = Default::default();
            }
        });
        let event = DevicesEvent {
            device_id: id(1).into(),
            device_revision: 2,
            changed: vec![DeviceChange::Plan],
            run: None,
        };
        link.update(vcx, |_, cx| {
            cx.emit(crate::link::LinkEvent::Server(Event::Devices(Box::new(
                event,
            ))));
        });
        let deadline = Instant::now() + Duration::from_secs(60);
        while vcx.debug_bounds("skip-retags").is_some() {
            assert!(Instant::now() < deadline, "skip-retags never disappeared");
            vcx.run_until_parked();
            assert!(vcx.refresh().is_ok());
            std::thread::yield_now();
        }
    }

    // Read-only session: Skip retags is drawn, ignores clicks and model toggles, and adds
    // no tab stops.
    let (fake, link, devices, focus, vcx) = mount(false, cx);
    let skip_bounds = vcx
        .debug_bounds("skip-retags")
        .unwrap_or_else(|| unreachable!("skip-retags"));
    vcx.simulate_click(skip_bounds.center(), Modifiers::none());
    assert!(vcx.refresh().is_ok());
    devices.update(vcx, |d, cx| d.toggle_skip_retags(cx));
    assert!(!devices.read_with(vcx, |d, _| {
        d.open
            .as_ref()
            .is_some_and(super::model::Open::skips_retags)
    }));
    let stops_with_skip = tab_stop_count(&focus, vcx);
    drop_retags(&fake, &link, vcx);
    assert_eq!(
        tab_stop_count(&focus, vcx),
        stops_with_skip,
        "read-only Skip retags must not be a tab stop"
    );

    // Enabled filter chips still work in the same read-only session.
    let remove = vcx
        .debug_bounds("filter-Remove")
        .unwrap_or_else(|| unreachable!("filter-Remove"));
    vcx.simulate_click(remove.center(), Modifiers::none());
    vcx.run_until_parked();
    assert_eq!(
        devices.read_with(vcx, |d, _| d.open.as_ref().map(|o| o.shown)),
        Some(Shown::Kind(SyncActionKind::Remove))
    );

    // Writable session: Skip retags adds one tab stop and responds to click.
    let (fake, link, devices, focus, vcx) = mount(true, cx);
    let stops_with_skip = tab_stop_count(&focus, vcx);
    let skip_bounds = vcx
        .debug_bounds("skip-retags")
        .unwrap_or_else(|| unreachable!("skip-retags"));
    vcx.simulate_click(skip_bounds.center(), Modifiers::none());
    assert!(vcx.refresh().is_ok());
    assert!(devices.read_with(vcx, |d, _| {
        d.open
            .as_ref()
            .is_some_and(super::model::Open::skips_retags)
    }));
    drop_retags(&fake, &link, vcx);
    assert_eq!(
        tab_stop_count(&focus, vcx) + 1,
        stops_with_skip,
        "writable Skip retags must occupy one tab stop"
    );
}

/// The artist the invented server finds for `text`.
fn artist_called(text: &str) -> ArtistId {
    ArtistId::from(id(text.len() as u8))
}

/// The rules of a player, with `text` typed to find one and answered.
fn finding<'a>(text: &str, cx: &'a mut TestAppContext) -> Open<'a> {
    cx.update(crate::input::bind_keys);
    let fake = Fake::with(vec![player(1, "Pocket")]);
    let net = hub(&fake);
    let mut open = open(fake, net, cx);
    open.act(|devices, cx| devices.show(View::Rules, cx));
    open.page.update_in(open.cx, |page, window, cx| {
        page.type_into(Typing::Find(DeviceRole::InOrder), "", window, cx);
    });
    open.cx.simulate_input(text);
    settle_until(&mut open, |open| open.drawn("found-0"));
    open
}

/// Settles until `done`: an answer is on its way for a moment after it was sent.
fn settle_until(open: &mut Open, done: impl Fn(&mut Open) -> bool) {
    let began = Instant::now();
    while !done(open) {
        assert!(
            began.elapsed() < Duration::from_secs(60),
            "the answer was never taken in"
        );
        open.settle();
    }
}

/// Presses Enter while the search is held, and lets it go once nothing was added.
fn enter_while_held(open: &mut Open) {
    let asked = open.fake.asked("library.search").len();
    open.cx.simulate_keystrokes("enter");
    settle_until(open, |open| open.fake.asked("library.search").len() > asked);
    assert!(!open.drawn("found-0"), "an earlier result can be added");
    assert!(open.fake.asked("devices.set").is_empty());
    open.fake.hold("library.search", false);
}

fn rules_sent(open: &mut Open) -> String {
    settle_until(open, |open| !open.fake.asked("devices.set").is_empty());
    open.fake.last("devices.set")["rules"].to_string()
}

#[gpui::test]
fn enter_waits_for_the_answer_to_what_is_typed(cx: &mut TestAppContext) {
    let mut open = finding("Moss", cx);
    open.fake.hold("library.search", true);
    open.cx.simulate_input(" Arcade");
    enter_while_held(&mut open);
    let rules = rules_sent(&mut open);
    assert!(rules.contains(&artist_called("Moss Arcade").to_string()));
}

#[gpui::test]
fn enter_waits_for_a_new_answer_to_the_same_text(cx: &mut TestAppContext) {
    let mut open = finding("Moss", cx);
    let refused = refusal(ErrorCode::Unavailable, "");
    open.fake.refuse("library.search", Some(refused));
    open.cx.simulate_input("x");
    open.cx.simulate_keystrokes("backspace");
    settle_until(&mut open, |open| !open.drawn("found-0"));
    // What failed is not added from the results before it.
    open.cx.simulate_keystrokes("enter");
    open.settle();

    open.fake.refuse("library.search", None);
    open.fake.hold("library.search", true);
    open.cx.simulate_input("x");
    open.cx.simulate_keystrokes("backspace");
    enter_while_held(&mut open);
    let rules = rules_sent(&mut open);
    assert!(rules.contains(&artist_called("Moss").to_string()));
}

#[gpui::test]
fn typing_on_takes_back_enter(cx: &mut TestAppContext) {
    let mut open = finding("Moss", cx);
    open.fake.hold("library.search", true);
    open.cx.simulate_input(" Arcade");
    enter_while_held(&mut open);
    open.cx.simulate_input("s");
    settle_until(&mut open, |open| open.drawn("found-0"));
    assert!(open.fake.asked("devices.set").is_empty());
}

#[gpui::test]
fn new_session_takes_back_enter_and_looks_again(cx: &mut TestAppContext) {
    let mut open = finding("Moss", cx);
    open.fake.hold("library.search", true);
    open.cx.simulate_input(" Arcade");
    enter_while_held(&mut open);
    open.reconnect();
    settle_until(&mut open, |open| open.drawn("found-0"));
    assert!(open.fake.asked("devices.set").is_empty());
}

#[gpui::test]
fn composing_more_takes_back_enter(cx: &mut TestAppContext) {
    let mut open = finding("Moss", cx);
    open.fake.hold("library.search", true);
    open.cx.simulate_input(" Arcade");
    enter_while_held(&mut open);
    let field = open.page.read_with(open.cx, |page, _| page.field.clone());
    field.update_in(open.cx, |field, window, cx| {
        field.replace_and_mark_text_in_range(None, "s", None, window, cx);
    });
    settle_until(&mut open, |open| open.drawn("found-0"));
    assert!(open.fake.asked("devices.set").is_empty());
}

#[gpui::test]
fn press_on_a_result_is_not_for_the_one_that_replaces_it(cx: &mut TestAppContext) {
    let mut open = finding("Moss", cx);
    let at = open.cx.debug_bounds("found-0").unwrap_or_default().center();
    let (left, none) = (gpui::MouseButton::Left, Modifiers::none());
    open.cx.simulate_mouse_down(at, left, none);
    open.page
        .update(open.cx, |page, cx| page.find("Moss Arcade".to_owned(), cx));
    settle_until(&mut open, |open| {
        open.page
            .read_with(open.cx, |page, _| page.found.asking.is_none())
    });
    open.cx.simulate_mouse_up(at, left, none);
    open.settle();
    assert!(open.fake.asked("devices.set").is_empty());
}

fn test_drives(devices: &Entity<Devices>, cx: &mut gpui::App) -> Entity<super::Drives> {
    let model = devices.read(cx);
    let (link, notices) = (model.link().clone(), model.notices().clone());
    cx.new(|cx| super::Drives::new(&link, notices, cx))
}

pub(super) fn disc_track() -> ritornel_contract::DiscTrackDetail {
    serde_json::from_value(json!({
        "number":1, "isData":false, "durationMs":136000, "readDurationMs":136000,
        "pregapDurationMs":0, "state":"consistent", "preEmphasis":false,
        "preEmphasisSource":"none", "copyPermitted":true, "fourChannel":false, "hdcd":true,
        "accurateRipTotal":6, "accurateRipV1":4, "accurateRipV2":2, "accurateRipShift":647,
        "ctdb":1, "ctdbTotal":2, "testCopyInconclusive":false, "rereadSectors":2,
        "votedSectors":1, "repairedSamples":0, "missingEdgeSamples":0, "damagedDurationMs":0,
        "suspiciousRanges":[], "suspiciousRangesTotal":0,
    }))
    .unwrap_or_else(|e| unreachable!("invalid fixture: {e}"))
}

pub(super) fn cd_detail() -> ritornel_contract::DiscDriveDetail {
    let edition = |id| {
        json!({
            "editionId":id, "source":"musicbrainz", "title":id, "artist":"Invented Artist",
            "discNumber":1, "discTotal":2, "hasCover":false, "approximate":false,
            "titles":["First light"], "trackArtists":["Guest"],
        })
    };
    serde_json::from_value(json!({
        "summary": {
            "drive":"cd", "driveKey":"test", "name":"Optical drive", "vendor":"Vendor",
            "product":"Test", "revision":"1", "state":"ready", "away":false, "loaded":true,
            "calibrated":false, "mediaRev":3, "discId":"disc", "inLibrary":false,
            "uncertainTracks":0, "hasCover":false,
        },
        "effectiveOptions":{
            "readOffset":6, "offsetSource":"calibrated", "ripMode":"secure",
            "outputFormat":"flac", "flacCompression":"best", "gapMode":"append", "c2Mode":"auto",
            "defeatCache":true, "overreadLeadIn":false, "overreadLeadOut":false,
            "computeReplaygain":false, "deemphasize":false, "writeCue":true, "writeLog":true,
            "strictEdges":false, "ejectAfterRip":false,
        },
        "disc":{
            "discId":"disc", "mediaRev":3, "accurateRipId":"audio", "cddbId":"data",
            "inLibrary":false, "knownRips":6, "accurateripStatus":"matched",
            "ctdbStatus":"matched", "metadataStatus":"matched", "hasCover":false,
            "editions":[edition("Local"), edition("Server")], "editionsTotal":2,
            "selectedEdition":"Server", "tracks":[disc_track()], "logAvailable":false,
        }
    }))
    .unwrap_or_else(|e| unreachable!("invalid fixture: {e}"))
}

fn cd_window(cx: &mut TestAppContext, detail: ritornel_contract::DiscDriveDetail) -> Open<'_> {
    let fake = Fake::default();
    fake.there().cd = Some(detail);
    let mut net = Net::test_session(fake.client(), ServerRole::Hub);
    net.discs = true;
    open(fake, net, cx)
}

#[gpui::test]
fn discs_alone_offer_devices_and_follow_hints_while_hidden(cx: &mut TestAppContext) {
    let mut open = cd_window(cx, cd_detail());
    assert!(open.look(Devices::offered));
    assert!(open.fake.asked("devices.list").is_empty());
    assert!(open.drawn("cd-rip"));
    open.click("cd-tile-Edition");
    open.page.update(open.cx, |page, cx| page.seen(false, cx));
    let calls = open.fake.asked("discs.list").len();
    open.cx.executor().advance_clock(Duration::from_secs(20));
    open.settle();
    assert_eq!(open.fake.asked("discs.list").len(), calls);
    {
        let mut there = open.fake.there();
        let drive = there
            .cd
            .as_mut()
            .unwrap_or_else(|| unreachable!())
            .summary
            .as_mut()
            .unwrap_or_else(|| unreachable!());
        drive.state = ritornel_contract::DiscDriveState::Ripping;
        drive.active_job_id = Some(id(2).into());
    }
    open.link.update(open.cx, |link, cx| {
        link.forward(
            Event::Discs(ritornel_contract::DiscsEvent {
                boot_id: id(1).into(),
                revision: 2,
            }),
            cx,
        );
    });
    open.settle();
    assert_eq!(open.fake.asked("discs.list").len(), calls + 1);
    let drives = open.page.read_with(open.cx, |page, _| page.drives.clone());
    assert_eq!(
        drives.read_with(open.cx, |d, _| d.badge(None)),
        Some(Status::Working)
    );
    open.page.update(open.cx, |page, cx| page.seen(true, cx));
    open.settle();
    assert!(open.drawn("cd-tile-Edition-on"));
    open.click("cd-stop");
    assert_eq!(
        open.fake.asked("jobs.cancel")[0]["jobId"],
        json!(JobId::from(id(2)))
    );
}

#[gpui::test]
fn dismissed_disc_panel_still_holds_keys_until_focus_moves(cx: &mut TestAppContext) {
    let mut open = cd_window(cx, cd_detail());
    open.click("cd-info");
    open.cx.update(|window, cx| {
        assert!(ritornel_ui::OverlayHost::dismiss(window, cx));
        open.page.update(cx, |page, cx| {
            page.seen(false, cx);
            assert!(page.panel.is_none());
            assert!(page.holds_keys(window, cx));
            assert!(!page.typing(window, cx));
            window.focus(&page.home, cx);
            assert!(!page.holds_keys(window, cx));
        });
    });
}

#[gpui::test]
fn resolving_release_replaces_manual_metadata(cx: &mut TestAppContext) {
    use ritornel_contract::{DiscLookupAction, DiscLookupSource};

    let mut open = cd_window(cx, cd_detail());
    open.click("cd-tile-Edition");
    open.click("cd-edit");
    open.click("cd-apply");
    let drives = open.page.read_with(open.cx, |p, _| p.drives.clone());
    drives.update(open.cx, |d, cx| {
        let item = d.shown().cloned().unwrap_or_else(|| unreachable!());
        let disc = cd_detail().disc.unwrap_or_else(|| unreachable!());
        assert!(d.manual(&item, &disc).is_some());
        d.lookup(
            item.key(),
            DiscLookupAction::ResolveRelease,
            Some((DiscLookupSource::Discogs, "123".into())),
            cx,
        );
        assert!(d.manual(&item, &disc).is_none());
    });
    open.settle();
    assert_eq!(open.fake.last("discs.lookup")["action"], "resolve_release");
    open.click("cd-rip");
    assert!(
        open.fake.asked("discs.rip")[0]
            .get("manualMetadata")
            .is_none()
    );
}

#[gpui::test]
fn changed_medium_restarts_the_snapshot(cx: &mut TestAppContext) {
    let mut open = cd_window(cx, cd_detail());
    let drives = open.page.read_with(open.cx, |p, _| p.drives.clone());
    // Isolate the immediate retry from the three-second discovery timer.
    drives.update(open.cx, |d, cx| d.watch(false, cx));
    let before = open.fake.asked("discs.get").len();
    open.fake.hold("discs.get", true);
    drives.update(open.cx, super::Drives::refresh);
    open.until(|fake| fake.asked("discs.get").len() > before);
    let mut next = cd_detail();
    next.summary
        .as_mut()
        .unwrap_or_else(|| unreachable!())
        .media_rev = 4;
    next.disc
        .as_mut()
        .unwrap_or_else(|| unreachable!())
        .media_rev = Some(4);
    open.fake.there().cd = Some(next);
    open.fake.hold("discs.get", false);
    open.settle();
    assert_eq!(open.fake.asked("discs.get").len(), before + 2);
    assert!(!open.drawn("cd-retry"));
    assert!(open.drawn("cd-rip"));
}

#[gpui::test]
fn repeated_media_changes_wait_for_the_next_hint_after_one_retry(cx: &mut TestAppContext) {
    let mut open = cd_window(cx, cd_detail());
    let drives = open.page.read_with(open.cx, |p, _| p.drives.clone());
    drives.update(open.cx, |d, cx| d.watch(false, cx));
    let before = open.fake.asked("discs.get").len();
    let mut inconsistent = cd_detail();
    if let Some(disc) = &mut inconsistent.disc {
        disc.media_rev = Some(4);
    }
    open.fake.there().cd = Some(inconsistent);
    drives.update(open.cx, super::Drives::refresh);
    open.settle();
    assert_eq!(open.fake.asked("discs.get").len(), before + 2);
    assert!(!open.drawn("cd-retry"));
}

#[gpui::test]
fn portable_selection_skips_drive_details(cx: &mut TestAppContext) {
    let fake = Fake::with(vec![player(1, "Player")]);
    fake.there().cd = Some(cd_detail());
    let mut net = hub(&fake);
    net.discs = true;
    let mut open = open(fake, net, cx);
    assert_eq!(open.chosen(), Some(id(1)));
    let drives = open.page.read_with(open.cx, |p, _| p.drives.clone());
    drives.update(open.cx, super::Drives::refresh);
    open.settle();
    assert!(open.fake.asked("discs.get").is_empty());
    open.click("cd-0");
    assert!(open.drawn("cd-rip"));
    let read = open.fake.asked("discs.get").len();
    open.click("device-Player");
    drives.update(open.cx, super::Drives::refresh);
    open.settle();
    assert_eq!(open.fake.asked("discs.get").len(), read);
}

#[gpui::test]
fn held_without_problem_still_offers_save_and_discard(cx: &mut TestAppContext) {
    let mut detail = cd_detail();
    let summary = detail.summary.as_mut().unwrap_or_else(|| unreachable!());
    summary.state = ritornel_contract::DiscDriveState::Held;
    summary.rip_id = Some("kept".into());
    let mut open = cd_window(cx, detail);
    assert!(open.drawn("cd-discard"));
    open.click("cd-keep");
    let keep = &open.fake.asked("discs.keep")[0];
    assert_eq!(keep["expectedState"], "held");
    assert_eq!(keep["ripId"], "kept");
}

#[gpui::test]
fn metadata_editor_passes_audio_titles_without_an_edition(cx: &mut TestAppContext) {
    let mut detail = cd_detail();
    let mut data = disc_track();
    data.number = 2;
    data.is_data = true;
    detail
        .disc
        .as_mut()
        .unwrap_or_else(|| unreachable!())
        .tracks
        .push(data);
    let mut open = cd_window(cx, detail);
    open.click("cd-tile-Edition");
    open.click("cd-edit");
    open.click("cd-apply");
    open.click("cd-rip");
    let rip = &open.fake.asked("discs.rip")[0];
    assert!(rip.get("edition").is_none());
    assert_eq!(rip["mediaRev"], 3);
    assert_eq!(rip["manualMetadata"]["title"], "Server");
    assert_eq!(
        rip["manualMetadata"]["tracks"],
        json!([
            { "number":1, "title":"First light", "artist":"Guest" }
        ])
    );
}

#[gpui::test]
fn detached_import_uses_only_the_saved_rip(cx: &mut TestAppContext) {
    let mut detail = cd_detail();
    detail.summary = None;
    detail
        .disc
        .as_mut()
        .unwrap_or_else(|| unreachable!())
        .media_rev = None;
    detail.workspace = Some(
        serde_json::from_value(json!({
            "ripId":"saved", "driveKey":"test", "discId":"disc", "state":"saved_unimported",
            "updatedAtMs":1, "uncertainTracks":0
        }))
        .unwrap_or_else(|e| unreachable!("invalid fixture: {e}")),
    );
    let mut open = cd_window(cx, detail);
    assert_eq!(open.fake.asked("discs.get")[0], json!({"ripId":"saved"}));
    assert!(!open.drawn("cd-discard"));
    open.click("cd-import");
    let keep = &open.fake.asked("discs.keep")[0];
    assert_eq!(keep["expectedState"], "saved_unimported");
    assert_eq!(keep["ripId"], "saved");
    assert!(keep.get("manualMetadata").is_none() && keep.get("edition").is_none());
}

#[gpui::test]
fn held_track_retry_keeps_the_original_plan(cx: &mut TestAppContext) {
    let mut detail = cd_detail();
    let Some(drive) = &mut detail.summary else {
        unreachable!()
    };
    drive.state = ritornel_contract::DiscDriveState::Held;
    drive.rip_id = Some("retry".into());
    drive.uncertain_tracks = 2;
    let Some(disc) = &mut detail.disc else {
        unreachable!()
    };
    let mut track = disc_track();
    track.state = ritornel_contract::DiscTrackState::Uncertain;
    disc.tracks = vec![
        track.clone(),
        ritornel_contract::DiscTrackDetail { number: 2, ..track },
    ];
    let mut open = cd_window(cx, detail);
    open.click("cd-retry-2");
    let request = &open.fake.asked("discs.rip")[0];
    assert_eq!(request["ripId"], "retry");
    assert_eq!(request["tracks"], json!([2]));
    assert!(request.get("edition").is_none() && request.get("manualMetadata").is_none());
}

#[gpui::test]
fn locked_editions_ignore_clicks(cx: &mut TestAppContext) {
    let fake = Fake::default();
    fake.there().cd = Some(cd_detail());
    let mut net = Net::test_session(fake.client(), ServerRole::Hub);
    net.discs = true;
    net.changes_library = false;
    let mut open = open(fake, net, cx);
    open.click("cd-tile-Edition");
    open.click("cd-edition-0");
    open.click("cd-rip");
    assert!(open.fake.asked("discs.cover").is_empty());
    assert!(open.fake.asked("discs.rip").is_empty());
}

#[gpui::test]
fn drive_snapshot_failure_is_actionable(cx: &mut TestAppContext) {
    let mut open = cd_window(cx, cd_detail());
    let drives = open.page.read_with(open.cx, |p, _| p.drives.clone());
    for method in ["discs.get", "discs.list"] {
        open.fake
            .refuse(method, Some(refusal(ErrorCode::Internal, "")));
        drives.update(open.cx, super::Drives::refresh);
        open.settle();
        assert!(open.drawn("cd-retry"));
        open.fake.refuse(method, None);
        open.click("cd-retry");
        assert!(!open.drawn("cd-retry"));
    }
}

fn ripping_settings(output_set_by: &str) -> ritornel_contract::RippingSettings {
    serde_json::from_value(json!({
        "outputDir": { "value": "/rips", "setBy": output_set_by },
        "ripMode": { "value": "secure", "setBy": "default" },
        "outputFormat": { "value": "flac", "setBy": "default" },
        "flacCompression": { "value": "best", "setBy": "default" },
        "gapMode": { "value": "append", "setBy": "default" },
        "computeReplaygain": { "value": true, "setBy": "default" },
        "deemphasize": { "value": false, "setBy": "default" },
        "writeCue": { "value": true, "setBy": "default" },
        "writeLog": { "value": true, "setBy": "default" },
        "strictEdges": { "value": false, "setBy": "default" },
        "autoLookup": { "value": true, "setBy": "default" },
        "ejectAfterRip": { "value": false, "setBy": "default" },
        "namingTemplate": { "value": "auto", "setBy": "default" },
    }))
    .unwrap_or_else(|e| unreachable!("invalid ripping fixture: {e}"))
}

fn managing_cd_window(
    cx: &mut TestAppContext,
    detail: ritornel_contract::DiscDriveDetail,
    ripping: Option<ritornel_contract::RippingSettings>,
) -> Open<'_> {
    let fake = Fake::default();
    fake.there().cd = Some(detail);
    fake.there().ripping = ripping;
    let mut desc = descriptor(ServerRole::Hub, CONTRACT_VERSION, None);
    desc.server.capabilities.push("discs".to_owned());
    desc.permissions.push(Permission::ServerManage);
    desc.permissions.push(Permission::FoldersManage);
    let mut net = hello_net(&fake, desc);
    net.devices = false;
    net.discs = true;
    open(fake, net, cx)
}

fn drive_menu_entries(open: &mut Open) -> Vec<Option<crate::menu::Entry>> {
    let key = open
        .page
        .read_with(open.cx, |page, cx| {
            page.drives.read(cx).shown().map(super::drives::Item::key)
        })
        .unwrap_or_else(|| unreachable!("expected a shown drive"));
    let page = open.page.clone();
    page.update(open.cx, |page, cx| page.drive_entries(&key, cx))
}

fn submenu_items<'a>(
    entries: &'a [Option<crate::menu::Entry>],
    name: &str,
) -> Vec<(&'a str, bool, bool)> {
    entries
        .iter()
        .flatten()
        .find_map(|entry| match entry {
            crate::menu::Entry::Sub { text, items } if text == name => Some(
                items
                    .iter()
                    .flatten()
                    .filter_map(|item| match item {
                        crate::menu::Entry::Action {
                            text,
                            enabled,
                            checked,
                            ..
                        } => Some((text.as_str(), *enabled, *checked)),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_else(|| unreachable!("missing submenu {name}"))
}

#[gpui::test]
fn mixed_mode_metadata_editor_indexes_audio_tracks_without_data_offset(cx: &mut TestAppContext) {
    let mut detail = cd_detail();
    let disc = detail.disc.as_mut().unwrap_or_else(|| unreachable!());
    let mut data = disc_track();
    data.number = 1;
    data.is_data = true;
    let mut track2 = disc_track();
    track2.number = 2;
    let mut track3 = disc_track();
    track3.number = 3;
    disc.tracks = vec![data, track2, track3];
    disc.editions[1].titles = vec!["First Audio".into(), "Second Audio".into()];
    disc.editions[1].track_artists = vec!["Artist A".into(), "Artist B".into()];

    let mut open = cd_window(cx, detail);
    open.click("cd-tile-Edition");
    open.click("cd-edit");
    open.click("cd-apply");
    open.click("cd-rip");
    let rip = &open.fake.asked("discs.rip")[0];
    assert_eq!(
        rip["manualMetadata"]["tracks"],
        json!([
            { "number": 2, "title": "First Audio", "artist": "Artist A" },
            { "number": 3, "title": "Second Audio", "artist": "Artist B" },
        ])
    );
}

#[gpui::test]
fn calibrate_drive_hidden_for_unfinalized_rips_and_shown_when_ready(cx: &mut TestAppContext) {
    use ritornel_contract::DiscDriveState;

    let has_calibrate = |entries: &[Option<crate::menu::Entry>]| {
        entries.iter().flatten().any(|entry| {
            matches!(
                entry,
                crate::menu::Entry::Action { text, .. } if text == "Calibrate Drive…"
            )
        })
    };

    for (state, expected) in [
        (DiscDriveState::Held, false),
        (DiscDriveState::SavedUnimported, false),
        (DiscDriveState::Interrupted, false),
        (DiscDriveState::Ready, true),
    ] {
        let mut detail = cd_detail();
        let summary = detail.summary.as_mut().unwrap_or_else(|| unreachable!());
        summary.state = state.clone();
        summary.rip_id = (!expected).then(|| "rip_1".into());
        let mut open = cd_window(cx, detail);
        let entries = drive_menu_entries(&mut open);
        assert_eq!(
            has_calibrate(&entries),
            expected,
            "unexpected Calibrate Drive… visibility for state {state:?}"
        );
    }
}

#[test]
fn drive_offset_source_labels_are_human_readable() {
    use super::drive_menu::offset_source_label;

    assert_eq!(offset_source_label("key_disc"), "Calibrated");
    assert_eq!(
        offset_source_label("key_disc_single"),
        "Calibrated (1 disc)"
    );
    assert_eq!(offset_source_label("manual_override"), "Manual override");
    assert_eq!(offset_source_label("manual"), "Manual override");
    assert_eq!(offset_source_label("override"), "Manual override");
    assert_eq!(offset_source_label("accuraterip_db"), "AccurateRip");
    assert_eq!(offset_source_label("accuraterip"), "AccurateRip");
    assert_eq!(offset_source_label("calibrated"), "Calibrated");
    assert_eq!(offset_source_label("unknown"), "Unknown");
}

#[gpui::test]
fn pinned_rips_folder_disables_folder_actions(cx: &mut TestAppContext) {
    for (set_by, note, enabled) in [
        ("file", Some("Set by config"), false),
        ("flag", Some("Set by CLI"), false),
        ("environment", Some("Set by environment"), false),
        ("default", None, true),
    ] {
        let mut open = managing_cd_window(cx, cd_detail(), Some(ripping_settings(set_by)));
        let entries = drive_menu_entries(&mut open);
        let items = submenu_items(&entries, "Rips Folder");
        if let Some(note) = note {
            assert!(
                items.contains(&(note, false, false)),
                "expected note {note} for setBy={set_by}, got {items:?}"
            );
        }
        assert!(
            items.contains(&("Change Folder…", enabled, false)),
            "expected Change Folder… enabled={enabled} for setBy={set_by}, got {items:?}"
        );
        assert!(
            items.contains(&("Use Default Folder", enabled, false)),
            "expected Use Default Folder enabled={enabled} for setBy={set_by}, got {items:?}"
        );
    }
}

#[gpui::test]
fn drive_overrides_keep_hub_default_checkmarks_and_note_override(cx: &mut TestAppContext) {
    let mut detail = cd_detail();
    detail.effective_options.rip_mode = ritornel_contract::DiscRipMode::Burst;
    detail.effective_options.gap_mode = ritornel_contract::DiscGapMode::Prepend;
    detail.profile = Some(
        serde_json::from_value(json!({
            "driveKey": "test",
            "vendor": "Vendor",
            "product": "Test",
            "revision": "1",
            "keyDiscsVerified": 2,
            "overrideRipMode": "burst",
            "overrideGapMode": "prepend",
        }))
        .unwrap_or_else(|e| unreachable!("invalid profile fixture: {e}")),
    );
    let mut open = managing_cd_window(cx, detail, Some(ripping_settings("default")));
    let entries = drive_menu_entries(&mut open);

    let modes = submenu_items(&entries, "Rip Mode");
    assert!(modes.contains(&("Drive override active (Burst)", false, false)));
    assert!(modes.contains(&("Secure", true, true)));
    assert!(modes.contains(&("Test & Copy", true, false)));
    assert!(modes.contains(&("Burst", true, false)));

    let formats = submenu_items(&entries, "Format & Gaps");
    assert!(formats.contains(&("Drive override active (Prepend)", false, false)));
    assert!(formats.contains(&("Append", true, true)));
    assert!(formats.contains(&("Prepend", true, false)));
    assert!(formats.contains(&("Leave out", true, false)));
    assert!(formats.contains(&("Single-file image", true, false)));
}
