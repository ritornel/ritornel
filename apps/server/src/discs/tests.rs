//! Tests for Contract 28 `discs.*` orchestration, durable jobs, settings
//! precedence & redaction, offline discovery, push events, and startup
//! reconciliation.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ritornel_contract::{
    BootId, CommandId, DiscsEvent, Event, Frame, Id, Notification, Permission, PermissionSet,
    Request, RequestId, TokenRole, Topic,
};
use ritornel_engine::{OsEntropy, ServerStore, SystemClock};
use serde_json::{Value, json};

use super::*;
use crate::config::{Origin, RippingConfig};
use crate::dispatch::{CoreServices, StartUp};
use crate::jobs::Worker;
use crate::session::{Session, SessionGrant};
use crate::testing::{Scratch, core_with};

const WAIT: Duration = Duration::from_secs(60);
const TOC: [u32; 4] = [0, 200, 400, 603];

fn offline_services() -> CoreServices {
    let mut services = CoreServices::default();
    services.providers.enabled.value = false;
    services
}

struct Rig {
    core: Arc<Core>,
    session: Arc<Session>,
    rips: PathBuf,
    _worker: Worker,
    commands: std::cell::Cell<u8>,
    _scratch: (Scratch, Scratch),
}

impl Rig {
    fn new(damage: &[&str]) -> Self {
        Self::with_services(damage, |_| {})
    }

    fn with_services(damage: &[&str], customize: impl FnOnce(&mut CoreServices)) -> Self {
        let files = Scratch::new();
        let audio = files.path().join("disc.pcm");
        let samples: Vec<u8> = (0..603 * 588_u32)
            .flat_map(|n| (n.wrapping_mul(0x9E37_79B1) & 0x0FFF_0FFF).to_le_bytes())
            .collect();
        std::fs::write(&audio, samples).unwrap();
        let rips = files.path().join("rips");
        let boot_id = Id::from_bytes([0xb0; 16]);
        let mut services = CoreServices {
            boot_id: Some(boot_id),
            discs: DiscsRun {
                folder: Some(rips.clone()),
                image: Some(Image {
                    audio,
                    toc: TOC.to_vec(),
                    damage: damage.iter().map(|d| (*d).to_owned()).collect(),
                }),
                host: None,
            },
            ..offline_services()
        };
        customize(&mut services);
        let (core, scratch) = core_with(services);
        let worker = Worker::start(Arc::clone(&core), boot_id, Default::default()).unwrap();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let rig = Self {
            core,
            session,
            rips,
            _worker: worker,
            commands: std::cell::Cell::new(1),
            _scratch: (files, scratch),
        };
        rig.hello(&rig.session);
        rig.ok("library.create", json!({}));
        rig
    }

    fn hello(&self, session: &Session) {
        let hello = json!({
            "name": "test",
            "kind": "cli",
            "version": "1.2.3",
            "contractVersion": ritornel_contract::CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        });
        self.send_as(session, "server.hello", hello).unwrap();
    }

    fn next_cmd(&self) -> Value {
        let command = self.commands.get();
        self.commands.set(command.wrapping_add(1).max(1));
        json!(CommandId::from(Id::from_bytes([command; 16])))
    }

    fn call_as(&self, session: &Session, method: &str, mut params: Value) -> Result<Value, Value> {
        let is_query = matches!(
            method,
            "discs.list"
                | "discs.get"
                | "discs.cover"
                | "discs.log"
                | "sources.list"
                | "jobs.list"
                | "jobs.get"
                | "server.settings"
                | "albums.get"
        );
        if !is_query && params.get("commandId").is_none() {
            params["commandId"] = self.next_cmd();
        }
        self.send_as(session, method, params)
    }

    fn call(&self, method: &str, params: Value) -> Result<Value, Value> {
        self.call_as(&self.session, method, params)
    }

    fn send_as(&self, session: &Session, method: &str, params: Value) -> Result<Value, Value> {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = self.core.dispatch(session, request) else {
            panic!("a request gets a response");
        };
        response.outcome.map_err(|error| {
            json!({
                "code": error.data.code,
                "details": error.data.details,
                "message": error.message,
            })
        })
    }

    fn ok(&self, method: &str, params: Value) -> Value {
        self.call(method, params)
            .unwrap_or_else(|error| panic!("{method} was refused: {error}"))
    }

    fn once_state(&self, state: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let listed = self.ok("discs.list", json!({}));
            if let Some(drive) = listed["drives"].as_array().and_then(|a| a.first())
                && drive["state"] == state
            {
                return drive.clone();
            }
            assert!(
                Instant::now() < deadline,
                "the drive never reached {state}: {listed}"
            );
            std::thread::sleep(Duration::from_millis(20)); // sleep: poll drive/job
        }
    }

    fn wait_job(&self, job_id: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let detail = self.ok("jobs.get", json!({ "jobId": job_id }));
            let st = detail["job"]["state"].as_str().unwrap_or("");
            if matches!(st, "succeeded" | "failed" | "canceled") {
                return detail["job"].clone();
            }
            assert!(
                Instant::now() < deadline,
                "job {job_id} never finished: {detail}"
            );
            std::thread::sleep(Duration::from_millis(20)); // sleep: wait for job state
        }
    }

    fn detail_drive(&self, drive: &str) -> Value {
        self.ok("discs.get", json!({ "drive": drive }))
    }

    fn albums(&self) -> Vec<PathBuf> {
        let Ok(artists) = std::fs::read_dir(&self.rips) else {
            return Vec::new();
        };
        artists
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .flat_map(|artist| {
                std::fs::read_dir(artist.path())
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.ok())
                    .map(|e| e.path())
            })
            .collect()
    }
}

fn track_states(detail: &Value) -> Vec<&str> {
    detail["disc"]["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["state"].as_str().unwrap())
        .collect()
}

#[test]
fn offline_discovery_and_happy_path_rip_confirms_real_release_id_and_log() {
    let rig = Rig::new(&[]);
    let listed = rig.ok("discs.list", json!({}));
    assert!(listed["bootId"].is_string());
    assert!(listed["revision"].as_u64().unwrap() >= 1);

    // Offline discovery immediately transitions audio disc to ready without HTTP.
    let drive = rig.once_state("ready");
    assert_eq!(drive["name"], "Test Z1");
    assert_eq!(drive["calibrated"], false);
    assert!(drive["mediaRev"].as_u64().unwrap() >= 1);
    assert!(!rig.rips.exists(), "folder created before rip started");

    let detail = rig.detail_drive(drive["drive"].as_str().unwrap());
    assert_eq!(detail["disc"]["accurateripStatus"], "offline");
    assert_eq!(detail["disc"]["ctdbStatus"], "offline");
    assert_eq!(detail["disc"]["metadataStatus"], "offline");
    assert_eq!(track_states(&detail), ["waiting"; 3]);

    // Subscribe to Topic::Discs before starting rip.
    rig.session.subscribe(&[Topic::Discs]);

    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "manualMetadata": {
                "title": "Test Album",
                "artist": "Test Artist",
                "tracks": [
                    { "number": 1, "title": "One" },
                    { "number": 2, "title": "Two" },
                    { "number": 3, "title": "Three" },
                ]
            }
        }),
    );
    let job_id = started["jobId"].as_str().unwrap().to_owned();
    let rip_id = started["ripId"].as_str().unwrap().to_owned();

    let job = rig.wait_job(&job_id);
    assert_eq!(job["state"], "succeeded", "{job}");

    let added = rig.once_state("added");
    assert_eq!(added["inLibrary"], true);
    let release_id = added["releaseId"]
        .as_str()
        .expect("truthful import must confirm ReleaseId");
    assert!(release_id.starts_with("release_"));
    assert_eq!(rig.albums().len(), 1);

    // Verify Topic::Discs event was published.
    let events = rig.session.drain();
    assert!(
        events.iter().any(|f| matches!(
            f,
            Frame::Notification(Notification { params: Some(p), .. })
                if p.get("topic") == Some(&json!("discs"))
        )),
        "expected Topic::Discs push event"
    );

    // Check discs.get detail + discs.log pagination & integrity.
    let after = rig.detail_drive(drive["drive"].as_str().unwrap());
    assert_eq!(track_states(&after), ["consistent"; 3]);
    assert_eq!(after["disc"]["logAvailable"], true);
    let log_blake3 = after["disc"]["logBlake3"].as_str().unwrap();

    let page1 = rig.ok(
        "discs.log",
        json!({ "ripId": rip_id, "offsetBytes": 0, "limitBytes": 64 }),
    );
    assert_eq!(page1["integrity"], "valid");
    assert_eq!(page1["blake3"], log_blake3);
    assert!(page1["nextOffsetBytes"].is_u64());
    let page2 = rig.ok(
        "discs.log",
        json!({ "ripId": rip_id, "offsetBytes": page1["nextOffsetBytes"] }),
    );
    assert_eq!(page2["integrity"], "valid");
    assert!(page2["nextOffsetBytes"].is_null());

    // Verify both by ripId and by releaseId (offline).
    let verify_rip = rig.ok("discs.verify", json!({ "ripId": rip_id, "offline": true }));
    assert_eq!(
        rig.wait_job(verify_rip["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let verified_detail = rig.detail_drive(drive["drive"].as_str().unwrap());
    assert_eq!(verified_detail["disc"]["lastVerifyOk"], true);

    let verify_rel = rig.ok(
        "discs.verify",
        json!({ "releaseId": release_id, "offline": true }),
    );
    assert_eq!(
        rig.wait_job(verify_rel["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
}

#[test]
fn held_rip_retry_keep_detached_get_and_discard() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");

    // 1. Damaged disc is held (NOT auto-added) with durable workspace.
    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held = rig.once_state("held");
    assert_eq!(held["ripId"], rip_id);
    assert_eq!(held["uncertainTracks"], 1);
    assert!(rig.albums().is_empty(), "held rip must not be auto-added");

    // Recoverable rip appears in discs.list.
    let listed = rig.ok("discs.list", json!({ "limit": 1 }));
    assert_eq!(listed["recoverableRips"].as_array().unwrap().len(), 1);
    assert_eq!(listed["recoverableRips"][0]["ripId"], rip_id);
    assert_eq!(listed["recoverableRips"][0]["state"], "held");

    // 2. Ejecting the disc does NOT drop the held workspace, and detached discs.get
    // omits live drive summary and mediaRev!
    rig.ok(
        "discs.eject",
        json!({ "drive": held["drive"], "mediaRev": held["mediaRev"] }),
    );
    // Clear live slot's rip_id reference to simulate detached state after restart/swap.
    rig.core
        .discs()
        .with(held["drive"].as_str().unwrap(), |slot| {
            slot.rip_id = None;
        });
    let detached = rig.ok("discs.get", json!({ "ripId": rip_id }));
    assert!(detached.get("summary").is_none());
    assert!(detached["disc"].get("mediaRev").is_none());
    assert_eq!(detached["workspace"]["state"], "held");

    // 3. Keep the held rip with manual metadata -> publishes & truthfully imports!
    let kept = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "held",
            "manualMetadata": {
                "title": "Kept Album",
                "artist": "Kept Artist",
                "tracks": [
                    { "number": 1, "title": "A" },
                    { "number": 2, "title": "B" },
                    { "number": 3, "title": "C" },
                ]
            }
        }),
    );
    assert_eq!(
        rig.wait_job(kept["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    assert_eq!(rig.albums().len(), 1);

    // Completed rip is now archived in results and no longer in recoverableRips.
    let after = rig.ok("discs.list", json!({}));
    assert!(after["recoverableRips"].as_array().unwrap().is_empty());
    let archived = rig.ok("discs.get", json!({ "ripId": rip_id }));
    assert_eq!(archived["disc"]["inLibrary"], true);
    assert!(archived["disc"]["releaseId"].is_string());
}

#[test]
fn held_rip_retry_succeeds_after_cleaning_and_failed_retry_preserves_generation() {
    // Part A: Retry succeeds when second open has clean audio.
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let first = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "manualMetadata": {
                "title": "Cleaned Album",
                "artist": "Cleaned Artist",
                "tracks": [
                    { "number": 1, "title": "One" },
                    { "number": 2, "title": "Two" },
                    { "number": 3, "title": "Three" },
                ]
            }
        }),
    );
    let rip_id = first["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(first["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held = rig.once_state("held");
    let retry = rig.ok(
        "discs.rip",
        json!({
            "drive": held["drive"],
            "mediaRev": held["mediaRev"],
            "discId": held["discId"],
            "ripId": rip_id,
            "offline": true,
        }),
    );
    assert_eq!(
        rig.wait_job(retry["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let added = rig.once_state("added");
    assert_eq!(added["inLibrary"], true);
    assert!(added["releaseId"].is_string());
    assert_eq!(rig.albums().len(), 1);

    // Part B: Failed retry preserves prior held generation and can still be discarded.
    let rig2 = Rig::new(&["dead:250-260"]);
    let drive2 = rig2.once_state("ready");
    let first2 = rig2.ok(
        "discs.rip",
        json!({
            "drive": drive2["drive"],
            "mediaRev": drive2["mediaRev"],
            "discId": drive2["discId"],
            "offline": true,
        }),
    );
    let rip_id2 = first2["ripId"].as_str().unwrap().to_owned();
    rig2.wait_job(first2["jobId"].as_str().unwrap());
    let held2 = rig2.once_state("held");
    // Remove image file so retry fails to open drive.
    std::fs::remove_file(rig2.rips.with_file_name("disc.pcm")).unwrap();
    let failed_retry = rig2.ok(
        "discs.rip",
        json!({
            "drive": held2["drive"],
            "mediaRev": held2["mediaRev"],
            "discId": held2["discId"],
            "ripId": rip_id2,
            "offline": true,
        }),
    );
    assert_eq!(
        rig2.wait_job(failed_retry["jobId"].as_str().unwrap())["state"],
        "failed"
    );
    let still_held = rig2.once_state("held");
    assert!(still_held["problem"].is_string());
    rig2.core
        .discs()
        .store()
        .workspaces()
        .verify_active_generation(&rip_id2)
        .unwrap();

    // Discard cleans workspace cleanly.
    rig2.ok("discs.discard", json!({ "ripId": rip_id2 }));
    assert!(
        rig2.ok("discs.list", json!({}))["recoverableRips"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn saved_unimported_recovery_imports_without_rewriting_audio_and_rejects_metadata() {
    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");

    // Rip cleanly once with manual metadata to produce a real FLAC album folder.
    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "manualMetadata": {
                "title": "Saved Album",
                "artist": "Saved Artist",
                "tracks": [
                    { "number": 1, "title": "One" },
                    { "number": 2, "title": "Two" },
                    { "number": 3, "title": "Three" },
                ]
            }
        }),
    );
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let album_dir = rig.albums().into_iter().next().unwrap();

    // Construct a workspace directly in SavedUnimported pointing to that album folder.
    let workspaces = rig.core.discs().store().workspaces();
    let lib_id = rig
        .core
        .with_library(|_, lib| lib.meta().unwrap().library_id)
        .unwrap()
        .to_string();
    let now = crate::logs::utc(rig.core.now_ms());
    let saved_id = "rip_saved_unimported_test";
    workspaces
        .create(
            saved_id,
            crate::discs_store::workspace::FrozenPlan {
                library_id: lib_id.clone(),
                destination_root: rig.rips.clone(),
                drive_key: drive["driveKey"].as_str().unwrap().to_owned(),
                disc_id: drive["discId"].as_str().unwrap().to_owned(),
                selected_edition: None,
                manual_metadata: None,
                rip_mode: "secure".to_owned(),
                output_format: "flac".to_owned(),
                flac_compression: "best".to_owned(),
                gap_mode: "append".to_owned(),
                compute_replaygain: true,
                deemphasize: false,
                write_cue: true,
                write_log: true,
                strict_edges: false,
                eject_after_rip: false,
                naming_template: "auto".to_owned(),
                selected_tracks: None,
            },
            &now,
        )
        .unwrap();
    let mut expected_artifacts = Vec::new();
    for entry in std::fs::read_dir(&album_dir).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            let (size, blake3) = crate::discs_store::hash_file(&entry.path()).unwrap();
            expected_artifacts.push(crate::discs_store::workspace::ArtifactHash {
                rel_path: entry.file_name().to_string_lossy().into_owned(),
                size,
                blake3,
            });
        }
    }
    let stage_dir = rig.rips.join(".ritornel-stage-fake");
    workspaces
        .begin_publish(
            saved_id,
            crate::discs_store::workspace::PublishTarget {
                stage_dir,
                destination_dir: album_dir.clone(),
                expected_artifacts,
                started_at: now.clone(),
            },
            &now,
        )
        .unwrap();
    workspaces
        .mark_saved_unimported(saved_id, &album_dir, &now)
        .unwrap();

    // Rejects edition or manualMetadata for SavedUnimported!
    let bad_ed = rig
        .call(
            "discs.keep",
            json!({
                "ripId": saved_id,
                "expectedState": "saved_unimported",
                "edition": "some-id",
            }),
        )
        .unwrap_err();
    assert_eq!(bad_ed["code"], "invalid");

    // Rejects discard on SavedUnimported (never touches published files)!
    let bad_discard = rig
        .call("discs.discard", json!({ "ripId": saved_id }))
        .unwrap_err();
    assert_eq!(bad_discard["code"], "conflict");
    assert!(album_dir.is_dir());

    // Valid keep retries import without rewriting audio and resolves ReleaseId!
    let kept = rig.ok(
        "discs.keep",
        json!({
            "ripId": saved_id,
            "expectedState": "saved_unimported",
        }),
    );
    let job = rig.wait_job(kept["jobId"].as_str().unwrap());
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(rig.albums().len(), 1);
    let done = rig.ok("discs.get", json!({ "ripId": saved_id }));
    assert_eq!(done["disc"]["inLibrary"], true);
    assert!(done["disc"]["releaseId"].is_string());

    // Negative check: an unimportable folder (no valid audio) stays honestly in SavedUnimported!
    let empty_dir = rig.rips.join("Unimportable/Empty");
    std::fs::create_dir_all(&empty_dir).unwrap();
    std::fs::write(empty_dir.join("note.txt"), b"not audio").unwrap();
    let (sz, b3) = crate::discs_store::hash_file(&empty_dir.join("note.txt")).unwrap();
    let stuck_id = "rip_saved_unimported_stuck";
    workspaces
        .create(
            stuck_id,
            crate::discs_store::workspace::FrozenPlan {
                library_id: lib_id,
                destination_root: rig.rips.clone(),
                drive_key: drive["driveKey"].as_str().unwrap().to_owned(),
                disc_id: drive["discId"].as_str().unwrap().to_owned(),
                selected_edition: None,
                manual_metadata: None,
                rip_mode: "secure".to_owned(),
                output_format: "flac".to_owned(),
                flac_compression: "best".to_owned(),
                gap_mode: "append".to_owned(),
                compute_replaygain: true,
                deemphasize: false,
                write_cue: true,
                write_log: true,
                strict_edges: false,
                eject_after_rip: false,
                naming_template: "auto".to_owned(),
                selected_tracks: None,
            },
            &now,
        )
        .unwrap();
    workspaces
        .begin_publish(
            stuck_id,
            crate::discs_store::workspace::PublishTarget {
                stage_dir: rig.rips.join(".ritornel-stage-stuck"),
                destination_dir: empty_dir.clone(),
                expected_artifacts: vec![crate::discs_store::workspace::ArtifactHash {
                    rel_path: "note.txt".to_owned(),
                    size: sz,
                    blake3: b3,
                }],
                started_at: now.clone(),
            },
            &now,
        )
        .unwrap();
    workspaces
        .mark_saved_unimported(stuck_id, &empty_dir, &now)
        .unwrap();
    let stuck_keep = rig.ok(
        "discs.keep",
        json!({ "ripId": stuck_id, "expectedState": "saved_unimported" }),
    );
    assert_eq!(
        rig.wait_job(stuck_keep["jobId"].as_str().unwrap())["state"],
        "failed"
    );
    let still_saved = rig.ok("discs.get", json!({ "ripId": stuck_id }));
    assert_eq!(still_saved["workspace"]["state"], "saved_unimported");
}

#[test]
fn calibrate_set_profile_lookup_validation_and_eject_media_rev() {
    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap();
    let drive_key = drive["driveKey"].as_str().unwrap();
    let media_rev = drive["mediaRev"].as_u64().unwrap();

    // 1. discs.calibrate rejects empty checks, runs Cache + AccurateStream + C2.
    assert_eq!(
        rig.call(
            "discs.calibrate",
            json!({ "drive": drive_id, "mediaRev": media_rev, "checks": [] })
        )
        .unwrap_err()["code"],
        "invalid"
    );
    let cal = rig.ok(
        "discs.calibrate",
        json!({
            "drive": drive_id,
            "mediaRev": media_rev,
            "checks": ["cache", "accurate_stream", "c2"],
        }),
    );
    assert_eq!(
        rig.wait_job(cal["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let after_cal = rig.detail_drive(drive_id);
    assert!(after_cal["profile"].is_object());
    assert_eq!(after_cal["summary"]["calibrated"], true);

    // 2. discs.setProfile rejects reset+override and empty no-op, applies/clears/resets.
    assert_eq!(
        rig.call(
            "discs.setProfile",
            json!({ "driveKey": drive_key, "reset": true, "readOffset": null })
        )
        .unwrap_err()["code"],
        "invalid"
    );
    assert_eq!(
        rig.call("discs.setProfile", json!({ "driveKey": drive_key }))
            .unwrap_err()["code"],
        "invalid"
    );
    let set = rig.ok(
        "discs.setProfile",
        json!({
            "driveKey": drive_key,
            "readOffset": 6,
            "c2Mode": "force_off",
            "ripMode": "test_and_copy",
        }),
    );
    assert_eq!(set["profile"]["overrideReadOffset"], 6);
    assert_eq!(set["profile"]["overrideC2Mode"], "force_off");
    assert_eq!(set["profile"]["overrideRipMode"], "test_and_copy");

    let cleared = rig.ok(
        "discs.setProfile",
        json!({ "driveKey": drive_key, "readOffset": null }),
    );
    assert!(cleared["profile"].get("overrideReadOffset").is_none());
    assert_eq!(cleared["profile"]["overrideC2Mode"], "force_off");

    let reset = rig.ok(
        "discs.setProfile",
        json!({ "driveKey": drive_key, "reset": true }),
    );
    assert!(reset.get("profile").is_none());

    // 3. discs.lookup validates ResolveRelease vs Identify/Refresh/Fuzzy strictly.
    assert_eq!(
        rig.call(
            "discs.lookup",
            json!({
                "drive": drive_id,
                "mediaRev": media_rev,
                "action": "identify",
                "source": "musicbrainz",
            })
        )
        .unwrap_err()["code"],
        "invalid"
    );
    assert_eq!(
        rig.call(
            "discs.lookup",
            json!({
                "drive": drive_id,
                "mediaRev": media_rev,
                "action": "resolve_release",
            })
        )
        .unwrap_err()["code"],
        "invalid"
    );
    let lookup_started = rig.ok(
        "discs.lookup",
        json!({
            "drive": drive_id,
            "mediaRev": media_rev,
            "action": "identify",
        }),
    );
    assert_eq!(
        rig.wait_job(lookup_started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );

    // 4. discs.eject rejects stale media_rev with Conflict, succeeds with current media_rev.
    assert_eq!(
        rig.call(
            "discs.eject",
            json!({ "drive": drive_id, "mediaRev": media_rev + 99 })
        )
        .unwrap_err()["code"],
        "conflict"
    );
    rig.ok(
        "discs.eject",
        json!({ "drive": drive_id, "mediaRev": media_rev }),
    );
}

#[test]
fn disc_job_retries_an_unsaved_end() {
    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");
    let tries = crate::testing::refuse_job_end(&rig.core);
    let job = rig.ok(
        "discs.lookup",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "action": "identify",
        }),
    );
    assert_eq!(
        rig.wait_job(job["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    assert_eq!(tries.load(Ordering::SeqCst), 2);
}

#[test]
fn settings_precedence_redaction_and_atomic_server_set_settings() {
    let flag_dir = std::env::temp_dir().join("ritornel-flag-rips");
    let call_dir = std::env::temp_dir().join("ritornel-call-rips");
    let rig = Rig::with_services(&[], |services| {
        services.start_up = StartUp {
            ripping: RippingConfig {
                output_dir: Some((flag_dir.clone(), Origin::Flag)),
                rip_mode: Some((ritornel_contract::DiscRipMode::Burst, Origin::File)),
                ..RippingConfig::default()
            },
            ..StartUp::default()
        };
    });

    // Flag beats Call; File beats Call; Call beats Default.
    let updated = rig.ok(
        "server.setSettings",
        json!({
            "awake": { "type": "never" },
            "ripping": {
                "outputDir": call_dir.to_string_lossy(),
                "ripMode": "secure",
                "outputFormat": "wav",
                "autoLookup": false,
                "namingTemplate": "{track:02} {title}",
            }
        }),
    );
    let r = &updated["settings"]["ripping"];
    assert_eq!(r["outputDir"]["value"], flag_dir.to_string_lossy().as_ref());
    assert_eq!(r["outputDir"]["setBy"], "flag");
    assert_eq!(r["ripMode"]["value"], "burst");
    assert_eq!(r["ripMode"]["setBy"], "file");
    assert_eq!(r["outputFormat"]["value"], "wav");
    assert_eq!(r["outputFormat"]["setBy"], "call");
    assert_eq!(r["autoLookup"]["value"], false);
    assert_eq!(r["autoLookup"]["setBy"], "call");
    assert_eq!(r["namingTemplate"]["value"], "{track:02} {title}");
    assert_eq!(r["namingTemplate"]["setBy"], "call");
    assert_eq!(updated["settings"]["awake"]["setBy"], "call");

    // Empty no-op server.setSettings rejected.
    assert_eq!(
        rig.call("server.setSettings", json!({})).unwrap_err()["code"],
        "invalid"
    );
    assert_eq!(
        rig.call("server.setSettings", json!({ "ripping": {} }))
            .unwrap_err()["code"],
        "invalid"
    );

    // Invalid outputDir (relative) and invalid namingTemplate ("..") rejected.
    assert_eq!(
        rig.call(
            "server.setSettings",
            json!({ "ripping": { "outputDir": "relative/path" } })
        )
        .unwrap_err()["code"],
        "invalid"
    );
    assert_eq!(
        rig.call(
            "server.setSettings",
            json!({ "ripping": { "namingTemplate": "../escape" } })
        )
        .unwrap_err()["code"],
        "invalid"
    );

    // Session without FoldersManage gets redacted outputDir and Forbidden on outputDir change!
    let no_folders = rig
        .core
        .open_session(SessionGrant::custom(
            Some(TokenRole::Personal),
            PermissionSet::from_slice(&[Permission::ServerManage, Permission::LibraryRead]),
        ))
        .unwrap();
    rig.hello(&no_folders);
    let s = rig
        .call_as(&no_folders, "server.settings", json!({}))
        .unwrap();
    assert!(s["ripping"]["outputDir"].get("value").is_none());
    assert_eq!(s["ripping"]["outputDir"]["setBy"], "flag");

    let forbidden = rig
        .call_as(
            &no_folders,
            "server.setSettings",
            json!({ "ripping": { "outputDir": null } }),
        )
        .unwrap_err();
    assert_eq!(forbidden["code"], "forbidden");
}

#[test]
fn partial_track_validation_and_jobs_cancel_for_queued_disc_job() {
    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap();
    let media_rev = drive["mediaRev"].as_u64().unwrap();
    let disc_id = drive["discId"].as_str().unwrap();

    // Empty tracks, out-of-range track, duplicate track, and partial + single_file all rejected.
    for bad_params in [
        json!({ "drive": drive_id, "mediaRev": media_rev, "discId": disc_id, "tracks": [] }),
        json!({ "drive": drive_id, "mediaRev": media_rev, "discId": disc_id, "tracks": [99] }),
        json!({ "drive": drive_id, "mediaRev": media_rev, "discId": disc_id, "tracks": [1, 1] }),
        json!({
            "drive": drive_id, "mediaRev": media_rev, "discId": disc_id,
            "tracks": [1], "gapMode": "single_file"
        }),
    ] {
        assert_eq!(
            rig.call("discs.rip", bad_params).unwrap_err()["code"],
            "invalid"
        );
    }

    // Partial rip of tracks [1, 2] is held (never auto-added!).
    let partial = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": media_rev,
            "discId": disc_id,
            "tracks": [1, 2],
            "offline": true,
        }),
    );
    assert_eq!(
        rig.wait_job(partial["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let _held = rig.once_state("held");
    assert!(
        rig.albums().is_empty(),
        "partial rip must not be auto-added"
    );
    let detail = rig.detail_drive(drive_id);
    assert_eq!(
        track_states(&detail),
        ["consistent", "consistent", "skipped"]
    );

    // Queued disc job canceled with jobs.cancel transitions cleanly to Canceled.
    // Create a core WITHOUT a worker so the queued job stays queued while we cancel it.
    let files = Scratch::new();
    let audio = files.path().join("disc.pcm");
    std::fs::write(&audio, vec![0_u8; 603 * 588 * 4]).unwrap();
    let (core2, _scratch2) = core_with(CoreServices {
        discs: DiscsRun {
            folder: Some(files.path().join("rips")),
            image: Some(Image {
                audio,
                toc: TOC.to_vec(),
                damage: Vec::new(),
            }),
            host: None,
        },
        ..offline_services()
    });
    let sess2 = core2.open_session(SessionGrant::OWNER).unwrap();
    let call2 = |method: &str, params: Value| -> Value {
        let req = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(resp)) = core2.dispatch(&sess2, req) else {
            panic!("expected response");
        };
        resp.outcome.unwrap()
    };
    call2(
        "server.hello",
        json!({
            "name": "t", "kind": "cli", "version": "1",
            "contractVersion": ritornel_contract::CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        }),
    );
    call2(
        "library.create",
        json!({ "commandId": CommandId::from(Id::from_bytes([1; 16])) }),
    );
    let deadline = Instant::now() + WAIT;
    let d2 = loop {
        let l = call2("discs.list", json!({}));
        if let Some(d) = l["drives"].as_array().and_then(|a| a.first())
            && d["state"] == "ready"
        {
            break d.clone();
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20)); // sleep: waiting for background drive poll
    };
    let started2 = call2(
        "discs.rip",
        json!({
            "commandId": CommandId::from(Id::from_bytes([2; 16])),
            "drive": d2["drive"],
            "mediaRev": d2["mediaRev"],
            "discId": d2["discId"],
            "offline": true,
        }),
    );
    let canceled = call2(
        "jobs.cancel",
        json!({
            "commandId": CommandId::from(Id::from_bytes([3; 16])),
            "jobId": started2["jobId"],
        }),
    );
    assert_eq!(canceled["job"]["state"], "canceled");
    // Drive slot reverted to ready when queued job was canceled unclaimed!
    let after_cancel = call2("discs.list", json!({}))["drives"][0].clone();
    assert_eq!(after_cancel["state"], "ready");
    assert!(after_cancel.get("activeJobId").is_none());
}

#[test]
fn physical_drive_matching_prefers_stable_id_and_serial_and_session_coalesces_discs_events() {
    let mut seen = Seen::default();
    let d_a = FoundDrive {
        model: Model {
            vendor: "Acme".into(),
            product: "Drive".into(),
            revision: "1".into(),
        },
        disc: Some("disk1".into()),
        serial: Some("SER-A".into()),
        stable_id: Some("usb-port-a".into()),
    };
    let d_b = FoundDrive {
        model: d_a.model.clone(),
        disc: Some("disk2".into()),
        serial: Some("SER-B".into()),
        stable_id: Some("usb-port-b".into()),
    };
    assert_eq!(
        seen.places(&[d_a.clone(), d_b.clone()]),
        ["drive-0", "drive-1"]
    );
    // Reversed order + changed OS disc names still match by stable_id!
    let mut d_a2 = d_a.clone();
    let mut d_b2 = d_b.clone();
    d_a2.disc = Some("disk9".into());
    d_b2.disc = Some("disk8".into());
    assert_eq!(seen.places(&[d_b2, d_a2]), ["drive-1", "drive-0"]);

    // Session coalesces Event::Discs keeping highest revision.
    let session = Session::new(1, SessionGrant::OWNER);
    session.subscribe(&[Topic::Discs]);
    let boot = BootId::from(Id::from_bytes([0xaa; 16]));
    session.publish(Event::Discs(DiscsEvent {
        boot_id: boot,
        revision: 3,
    }));
    session.publish(Event::Discs(DiscsEvent {
        boot_id: boot,
        revision: 7,
    }));
    session.publish(Event::Discs(DiscsEvent {
        boot_id: boot,
        revision: 5,
    }));
    let frames = session.drain();
    assert_eq!(frames.len(), 1);
    let Frame::Notification(Notification {
        params: Some(p), ..
    }) = &frames[0]
    else {
        panic!("expected notification");
    };
    assert_eq!(p["topic"], "discs");
    assert_eq!(p["revision"], 7);
}

#[test]
fn startup_reconciliation_fails_leftover_disc_jobs_and_reconciles_workspaces() {
    let scratch = Scratch::new();
    let store = ServerStore::open_in_memory(Arc::new(SystemClock), Arc::new(OsEntropy)).unwrap();
    let lib_id = Id::from_bytes([0x42; 16]);
    let boot_a = Id::from_bytes([0xa1; 16]);
    let boot_b = Id::from_bytes([0xb2; 16]);

    // Queue and claim a disc rip job under boot_a.
    let (job, _) = store
        .start_job_of_its_own(
            ritornel_engine::Command {
                id: Id::from_bytes([1; 16]),
                fingerprint: ritornel_engine::Fingerprint::of("discs.rip", b"1"),
            },
            "discs.rip",
            ritornel_engine::NewJob {
                kind: "discs.rip",
                dedupe_key: "drive-0".into(),
                target_kind: "disc",
                target: Id::from_bytes([2; 16]),
                params_json: "{}".into(),
                session: None,
            },
        )
        .unwrap();
    assert!(store.claim_job(boot_a).unwrap().is_some());

    // Create a Reading workspace on disk.
    let discs_store = crate::discs_store::DiscsStore::new(scratch.path()).unwrap();
    discs_store
        .workspaces()
        .create(
            "rip_interrupted",
            crate::discs_store::workspace::FrozenPlan {
                library_id: lib_id.to_string(),
                destination_root: scratch.path().join("rips"),
                drive_key: "drive-0000000000000000".into(),
                disc_id: "disc1".into(),
                selected_edition: None,
                manual_metadata: None,
                rip_mode: "secure".into(),
                output_format: "flac".into(),
                flac_compression: "best".into(),
                gap_mode: "append".into(),
                compute_replaygain: true,
                deemphasize: false,
                write_cue: true,
                write_log: true,
                strict_edges: false,
                eject_after_rip: false,
                naming_template: "auto".into(),
                selected_tracks: None,
            },
            "2026-01-01T00:00:00.000Z",
        )
        .unwrap();

    // Run startup reconciliation BEFORE requeue_jobs_of_other_runs.
    for kind in worker::ALL_JOBS {
        store.fail_jobs_left(kind, "server stopped").unwrap();
    }
    reconcile_on_startup(scratch.path(), Some(lib_id), "2026-01-01T00:01:00.000Z").unwrap();
    assert_eq!(store.requeue_jobs_of_other_runs(boot_b).unwrap(), 0);

    let failed = store.job(job.public_id).unwrap().unwrap();
    assert_eq!(failed.state, ritornel_engine::JobState::Failed);
    let m = discs_store.workspaces().load("rip_interrupted").unwrap();
    assert_eq!(m.state, WorkspaceState::Interrupted);
}

fn frozen_plan_for(
    root: &Path,
    lib_id: &str,
    drive_key: &str,
    disc_id: &str,
) -> crate::discs_store::workspace::FrozenPlan {
    crate::discs_store::workspace::FrozenPlan {
        library_id: lib_id.to_owned(),
        destination_root: root.to_path_buf(),
        drive_key: drive_key.to_owned(),
        disc_id: disc_id.to_owned(),
        selected_edition: None,
        manual_metadata: None,
        rip_mode: "secure".to_owned(),
        output_format: "flac".to_owned(),
        flac_compression: "best".to_owned(),
        gap_mode: "append".to_owned(),
        compute_replaygain: true,
        deemphasize: false,
        write_cue: true,
        write_log: true,
        strict_edges: false,
        eject_after_rip: false,
        naming_template: "auto".to_owned(),
        selected_tracks: None,
    }
}

/// Regression test for Blocking #1:
/// Source root `/Music`, output `/Music/Rips`: a pre-existing album at
/// `/Music/Artist/Album` must NOT falsely confirm `/Music/Rips/Artist/Album`,
/// and missing expected audio files stay `SavedUnimported`.
#[test]
fn import_confirmation_checks_exact_source_root_relative_audio_files() {
    let files = Scratch::new();
    let music_root = files.path().join("Music");
    let rips_subdir = music_root.join("Rips");
    std::fs::create_dir_all(&rips_subdir).unwrap();
    let audio = files.path().join("disc.pcm");
    let samples: Vec<u8> = (0..603 * 588_u32)
        .flat_map(|n| (n.wrapping_mul(0x9E37_79B1) & 0x0FFF_0FFF).to_le_bytes())
        .collect();
    std::fs::write(&audio, samples).unwrap();

    let boot_id = Id::from_bytes([0xb1; 16]);
    let (core, _scratch) = core_with(CoreServices {
        boot_id: Some(boot_id),
        discs: DiscsRun {
            folder: Some(rips_subdir.clone()),
            image: Some(Image {
                audio,
                toc: TOC.to_vec(),
                damage: Vec::new(),
            }),
            host: None,
        },
        ..offline_services()
    });
    let worker = Worker::start(Arc::clone(&core), boot_id, Default::default()).unwrap();
    let session = core.open_session(SessionGrant::OWNER).unwrap();
    let rig = Rig {
        core,
        session,
        rips: rips_subdir.clone(),
        _worker: worker,
        commands: std::cell::Cell::new(1),
        _scratch: (files, _scratch),
    };
    rig.hello(&rig.session);
    rig.ok("library.create", json!({}));

    // Register `/Music` as the library source root BEFORE ripping into `/Music/Rips`.
    rig.ok(
        "sources.add",
        json!({
            "name": "Music",
            "path": music_root.to_string_lossy(),
        }),
    );

    let drive = rig.once_state("ready");
    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "manualMetadata": {
                "title": "Exact Album",
                "artist": "Exact Artist",
                "tracks": [
                    { "number": 1, "title": "One" },
                    { "number": 2, "title": "Two" },
                    { "number": 3, "title": "Three" },
                ]
            }
        }),
    );
    let job = rig.wait_job(started["jobId"].as_str().unwrap());
    assert_eq!(job["state"], "succeeded", "{job}");

    // Copy the real FLAC album to `/Music/Other Artist/Other Album` and scan it
    // into the library.
    let published = rig.albums().into_iter().next().unwrap();
    let preexisting = music_root.join("Other Artist/Other Album");
    std::fs::create_dir_all(&preexisting).unwrap();
    let mut expected_artifacts = Vec::new();
    for entry in std::fs::read_dir(&published).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_file() {
            let dst = preexisting.join(entry.file_name());
            std::fs::copy(entry.path(), &dst).unwrap();
            let (size, blake3) = crate::discs_store::hash_file(&dst).unwrap();
            expected_artifacts.push(crate::discs_store::workspace::ArtifactHash {
                rel_path: entry.file_name().to_string_lossy().into_owned(),
                size,
                blake3,
            });
        }
    }

    // Create an unimportable directory at `/Music/Rips/Other Artist/Other Album`
    // (same sub-path under `Rips` as `preexisting` under `Music`, but with NO audio
    // files!). If confirmation wrongly stripped `/Music/Rips` instead of `/Music`,
    // it would falsely match `/Music/Other Artist/Other Album`!
    let fake_rips_album = rips_subdir.join("Other Artist/Other Album");
    std::fs::create_dir_all(&fake_rips_album).unwrap();

    let workspaces = rig.core.discs().store().workspaces();
    let lib_id = rig
        .core
        .with_library(|_, lib| lib.meta().unwrap().library_id)
        .unwrap()
        .to_string();
    let now = crate::logs::utc(rig.core.now_ms());
    let rip_id = "rip_no_false_confirm";
    workspaces
        .create(
            rip_id,
            frozen_plan_for(
                &rips_subdir,
                &lib_id,
                drive["driveKey"].as_str().unwrap(),
                drive["discId"].as_str().unwrap(),
            ),
            &now,
        )
        .unwrap();
    workspaces
        .begin_publish(
            rip_id,
            crate::discs_store::workspace::PublishTarget {
                stage_dir: rips_subdir.join(".ritornel-stage-fake"),
                destination_dir: fake_rips_album.clone(),
                expected_artifacts,
                started_at: now.clone(),
            },
            &now,
        )
        .unwrap();
    workspaces
        .mark_saved_unimported(rip_id, &fake_rips_album, &now)
        .unwrap();

    let keep = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "saved_unimported",
        }),
    );
    let keep_job = rig.wait_job(keep["jobId"].as_str().unwrap());
    assert_eq!(
        keep_job["state"], "failed",
        "pre-existing /Music/Other Artist/Other Album must NOT falsely confirm /Music/Rips album"
    );
    let detail = rig.ok("discs.get", json!({ "ripId": rip_id }));
    assert_eq!(detail["workspace"]["state"], "saved_unimported");

    // Part B: Missing ReleaseId (untagged FLAC tracks scanned as loose tracks without
    // an album ReleaseId) MUST stay `SavedUnimported` and NEVER archive an empty release_id!
    let untagged_rig = Rig::new(&[]);
    let u_drive = untagged_rig.once_state("ready");
    let untagged = untagged_rig.ok(
        "discs.rip",
        json!({
            "drive": u_drive["drive"],
            "mediaRev": u_drive["mediaRev"],
            "discId": u_drive["discId"],
            "offline": true,
        }),
    );
    let u_rip_id = untagged["ripId"].as_str().unwrap().to_owned();
    let u_job = untagged_rig.wait_job(untagged["jobId"].as_str().unwrap());
    assert_eq!(
        u_job["state"], "failed",
        "untagged tracks without a ReleaseId must stay SavedUnimported, not auto-complete"
    );
    let u_detail = untagged_rig.ok("discs.get", json!({ "ripId": u_rip_id }));
    assert_eq!(u_detail["workspace"]["state"], "saved_unimported");
    assert!(u_detail["disc"].get("releaseId").is_none());
}

/// Regression test for Blocking #2:
/// An owned `.ritornel-stage-<rip-id>` left over beside a `Held` manifest
/// (crash mid-encode before `begin_publish`) is cleaned safely on the next
/// `discs.keep` and publishes cleanly.
#[test]
fn keep_cleans_leftover_owned_stage_dir_before_staging() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let first = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
        }),
    );
    let rip_id = first["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(first["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let _held = rig.once_state("held");

    // Simulate a crash mid-encode before `begin_publish`: owned stage dir exists!
    let lib_id = rig
        .core
        .with_library(|_, lib| lib.meta().unwrap().library_id)
        .unwrap()
        .to_string();
    let stage_dir = rig.rips.join(format!(".ritornel-stage-{rip_id}"));
    std::fs::create_dir_all(&stage_dir).unwrap();
    crate::discs_store::StageMarker {
        schema_version: 1,
        rip_id: rip_id.clone(),
        library_id: lib_id,
        created_at: "2026-01-01T00:00:00.000Z".into(),
    }
    .write(&stage_dir)
    .unwrap();
    std::fs::write(stage_dir.join("stale.flac"), b"stale").unwrap();

    let kept = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "held",
            "manualMetadata": {
                "title": "Clean After Crash",
                "artist": "Stage Artist",
                "tracks": [
                    { "number": 1, "title": "A" },
                    { "number": 2, "title": "B" },
                    { "number": 3, "title": "C" },
                ]
            }
        }),
    );
    let job = rig.wait_job(kept["jobId"].as_str().unwrap());
    assert_eq!(job["state"], "succeeded", "{job}");
    assert!(!stage_dir.exists());
    assert_eq!(rig.albums().len(), 1);
}

/// Regression test for Blocking #4:
/// Start a manually tagged FLAC rip that ends `Held`, switch server default
/// to WAV, detach/clear live slot metadata, retry -> publishes FLAC with the
/// original manual metadata!
#[test]
fn retry_enforces_frozen_plan_and_manual_metadata_after_settings_change_and_detach() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let first = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "outputFormat": "flac",
            "manualMetadata": {
                "title": "Frozen Album",
                "artist": "Frozen Artist",
                "tracks": [
                    { "number": 1, "title": "Alpha" },
                    { "number": 2, "title": "Beta" },
                    { "number": 3, "title": "Gamma" },
                ]
            }
        }),
    );
    let rip_id = first["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(first["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held = rig.once_state("held");

    // Mutate server default outputFormat to WAV!
    rig.ok(
        "server.setSettings",
        json!({ "ripping": { "outputFormat": "wav" } }),
    );

    // Simulate restart/detach on live drive slot: clear live slot's rip_id & manual_metadata!
    rig.core
        .discs()
        .with(held["drive"].as_str().unwrap(), |slot| {
            slot.rip_id = None;
            slot.state = DiscDriveState::Ready;
            if let Some(d) = &mut slot.disc {
                d.manual_metadata = None;
                d.edition = None;
                d.chosen = false;
                d.albums.clear();
            }
        });

    let retry = rig.ok(
        "discs.rip",
        json!({
            "drive": held["drive"],
            "mediaRev": held["mediaRev"],
            "discId": held["discId"],
            "ripId": rip_id,
            "offline": true,
        }),
    );
    let job = rig.wait_job(retry["jobId"].as_str().unwrap());
    assert_eq!(job["state"], "succeeded", "{job}");

    let album_dir = rig.albums().into_iter().next().unwrap();
    let dir_name = album_dir.to_string_lossy();
    assert!(
        dir_name.contains("Frozen Artist") && dir_name.contains("Frozen Album"),
        "expected original manual metadata in published folder: {dir_name}"
    );
    let files: Vec<String> = std::fs::read_dir(&album_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        files.iter().any(|f| f.ends_with(".flac")),
        "retry must publish FLAC per FrozenPlan, not WAV: {files:?}"
    );
    assert!(
        !files.iter().any(|f| f.ends_with(".wav")),
        "retry must NOT switch to mutated server WAV default: {files:?}"
    );
}

/// Regression test for Blocking #5:
/// Supplying `manualMetadata` on `discs.keep` must NOT reuse old edition's
/// `cover.bin`, must update live slot metadata, and detached `discs.cover`
/// must return `NotFound` when `params.edition` does not match `cover_edition`.
#[test]
fn keep_metadata_override_drops_stale_cover_and_detached_cover_checks_edition() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();

    // Inject two editions + cached cover for edition-1 on live slot before ripping.
    let img_bytes = tiny_png_bytes();
    let small = types::small_cover_jpeg(&img_bytes).unwrap();
    let ed1 = ritornel_rip::album::Album {
        release_id: "ed-1".into(),
        title: "Old Edition".into(),
        artist: ritornel_rip::album::Credit::single("Old Artist"),
        disc: 1,
        discs: 1,
        has_cover: true,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("Old {n}"),
                artist: ritornel_rip::album::Credit::single("Old Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let ed2 = ritornel_rip::album::Album {
        release_id: "ed-2".into(),
        title: "New Edition".into(),
        artist: ritornel_rip::album::Credit::single("New Artist"),
        disc: 1,
        discs: 1,
        has_cover: false,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("New {n}"),
                artist: ritornel_rip::album::Credit::single("New Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    rig.core.discs().with(&drive_id, |slot| {
        if let Some(d) = &mut slot.disc {
            d.albums = vec![ed1, ed2];
            d.edition = Some("ed-1".into());
            d.covers.insert(
                "ed-1".into(),
                (
                    ritornel_rip::lookup::Cover {
                        bytes: img_bytes.clone(),
                        mime: "image/png".into(),
                    },
                    small,
                ),
            );
        }
    });

    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "edition": "ed-1",
            "offline": true,
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let _held = rig.once_state("held");

    // Detached discs.cover for ed-1 succeeds; requesting mismatched ed-2 returns NotFound!
    let cov_ok = rig.ok("discs.cover", json!({ "ripId": rip_id, "edition": "ed-1" }));
    assert_eq!(cov_ok["edition"], "ed-1");
    let cov_miss = rig
        .call("discs.cover", json!({ "ripId": rip_id, "edition": "ed-2" }))
        .unwrap_err();
    assert_eq!(cov_miss["code"], "not_found");

    // Now keep with manualMetadata -> must NOT write old cover.jpg and must update live slot!
    let kept = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "held",
            "manualMetadata": {
                "title": "Manual Override",
                "artist": "Manual Artist",
                "tracks": [
                    { "number": 1, "title": "M1" },
                    { "number": 2, "title": "M2" },
                    { "number": 3, "title": "M3" },
                ]
            }
        }),
    );
    assert_eq!(
        rig.wait_job(kept["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let album_dir = rig.albums().into_iter().next().unwrap();
    assert!(
        !album_dir.join("cover.jpg").exists() && !album_dir.join("cover.png").exists(),
        "manualMetadata keep must NOT reuse old edition cover.bin"
    );
    let detail = rig.detail_drive(&drive_id);
    assert_eq!(detail["summary"]["title"], "Manual Override");
    assert_eq!(detail["summary"]["artist"], "Manual Artist");
    assert!(detail["disc"].get("selectedEdition").is_none());
}

fn tiny_png_bytes() -> Vec<u8> {
    // Valid 1x1 RGB PNG.
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

/// Regression tests for Blocking #6 & #7:
/// - `discs.discard` while `discs.keep` is active -> `Conflict(Busy)`
/// - `discs.setProfile` during calibration -> overrides preserved!
/// - Cancellation before calibration profile save leaves no profile written!
#[test]
fn exclusive_ops_serialization_and_cancellation_gates() {
    // Part A: discard while keep is active (queued without worker) -> Conflict(Busy).
    let files = Scratch::new();
    let audio = files.path().join("disc.pcm");
    std::fs::write(&audio, vec![0_u8; 603 * 588 * 4]).unwrap();
    let rips = files.path().join("rips");
    let (core, _scratch) = core_with(CoreServices {
        discs: DiscsRun {
            folder: Some(rips.clone()),
            image: Some(Image {
                audio,
                toc: TOC.to_vec(),
                damage: vec!["dead:250-260".into()],
            }),
            host: None,
        },
        ..offline_services()
    });
    let sess = core.open_session(SessionGrant::OWNER).unwrap();
    let call = |method: &str, params: Value| -> Result<Value, Value> {
        let req = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(resp)) = core.dispatch(&sess, req) else {
            panic!("expected response");
        };
        resp.outcome.map_err(|e| {
            json!({
                "code": e.data.code,
                "details": e.data.details,
                "message": e.message,
            })
        })
    };
    call(
        "server.hello",
        json!({
            "name": "t", "kind": "cli", "version": "1",
            "contractVersion": ritornel_contract::CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        }),
    )
    .unwrap();
    call(
        "library.create",
        json!({ "commandId": CommandId::from(Id::from_bytes([1; 16])) }),
    )
    .unwrap();

    // Seed a Held workspace directly so we can queue `discs.keep` without a worker running.
    let lib_id = core
        .with_library(|_, lib| lib.meta().unwrap().library_id)
        .unwrap()
        .to_string();
    let ws = core.discs().store().workspaces();
    let now = crate::logs::utc(core.now_ms());
    let rip_id = "rip_busy_guard";
    ws.create(
        rip_id,
        frozen_plan_for(&rips, &lib_id, "drive-0000000000000000", "disc-busy"),
        &now,
    )
    .unwrap();
    let gen1 = ws
        .stage_generation(rip_id, 1)
        .unwrap()
        .write(
            std::io::empty(),
            b"ev",
            &types::StoredRipReport::default(),
            None,
        )
        .unwrap();
    ws.commit_generation(rip_id, gen1, WorkspaceState::Held, &now)
        .unwrap();

    let kept = call(
        "discs.keep",
        json!({
            "commandId": CommandId::from(Id::from_bytes([2; 16])),
            "ripId": rip_id,
            "expectedState": "held",
        }),
    )
    .unwrap();
    // While `keep` holds `rip_id`, `discs.discard` MUST be refused with Conflict(Busy)!
    let busy = call(
        "discs.discard",
        json!({
            "commandId": CommandId::from(Id::from_bytes([3; 16])),
            "ripId": rip_id,
        }),
    )
    .unwrap_err();
    assert_eq!(busy["code"], "conflict");
    assert_eq!(busy["details"]["reason"], "busy");

    // Cancel the queued keep job -> releases `rip_id`, and `discard` now succeeds!
    call(
        "jobs.cancel",
        json!({
            "commandId": CommandId::from(Id::from_bytes([4; 16])),
            "jobId": kept["jobId"],
        }),
    )
    .unwrap();
    call(
        "discs.discard",
        json!({
            "commandId": CommandId::from(Id::from_bytes([5; 16])),
            "ripId": rip_id,
        }),
    )
    .unwrap();

    // Part B: setProfile during calibration preserves overrides (using custom pausing Host).
    #[derive(Debug)]
    struct BarrierHost {
        audio: PathBuf,
        entered: Arc<std::sync::Barrier>,
        release: Arc<std::sync::Barrier>,
        cancel_on_open: Option<Arc<AtomicBool>>,
    }
    impl Host for BarrierHost {
        fn drives(&self, _busy: &[String]) -> Vec<FoundDrive> {
            vec![FoundDrive {
                model: Model {
                    vendor: "Test".into(),
                    product: "BarrierDrive".into(),
                    revision: "1".into(),
                },
                disc: Some("disk0".into()),
                serial: Some("BAR-1".into()),
                stable_id: Some("bar-1".into()),
            }]
        }
        fn toc(&self, _disc: &str) -> Result<DiscToc, Fault> {
            ritornel_rip::sim::table(&TOC).ok_or(Fault::Unreadable)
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
            self.entered.wait();
            self.release.wait();
            if let Some(ref flag) = self.cancel_on_open {
                flag.store(true, Ordering::Release);
            }
            ritornel_rip::sim::SimDrive::of_image(&self.audio, &TOC, &[])
                .map(|d| Box::new(d) as Box<dyn Drive>)
                .map_err(|e| Fault::Refused(e.to_string()))
        }
        fn eject(&self, _disc: &str) -> Result<(), Fault> {
            Ok(())
        }
    }

    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let host_files = Scratch::new();
    let host_audio = host_files.path().join("disc.pcm");
    std::fs::write(&host_audio, vec![0_u8; 603 * 588 * 4]).unwrap();
    let host = Arc::new(BarrierHost {
        audio: host_audio.clone(),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        cancel_on_open: None,
    });
    let rig_cal = Rig::with_services(&[], |services| {
        services.discs.image = None;
        services.discs.host = Some(host);
    });
    let drive = rig_cal.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();
    let drive_key = drive["driveKey"].as_str().unwrap().to_owned();
    let media_rev = drive["mediaRev"].as_u64().unwrap();

    let cal = rig_cal.ok(
        "discs.calibrate",
        json!({
            "drive": drive_id,
            "mediaRev": media_rev,
            "checks": ["c2"],
        }),
    );
    // Wait until calibrate worker is inside `open()` (mid-calibration).
    entered.wait();
    // Concurrently call `discs.setProfile` to set overrides while calibrating!
    rig_cal.ok(
        "discs.setProfile",
        json!({
            "driveKey": drive_key,
            "readOffset": 12,
            "c2Mode": "force_off",
        }),
    );
    // Let calibration complete and save measured fields.
    release.wait();
    assert_eq!(
        rig_cal.wait_job(cal["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let detail = rig_cal.detail_drive(&drive_id);
    assert_eq!(
        detail["profile"]["overrideReadOffset"], 12,
        "calibration must preserve concurrent setProfile readOffset override"
    );
    assert_eq!(
        detail["profile"]["overrideC2Mode"], "force_off",
        "calibration must preserve concurrent setProfile c2Mode override"
    );
    assert!(detail["profile"]["c2Supported"].is_boolean());

    // Part C: Cancellation gate before calibration saves profile leaves no profile written!
    let entered2 = Arc::new(std::sync::Barrier::new(2));
    let release2 = Arc::new(std::sync::Barrier::new(2));
    let host2 = Arc::new(BarrierHost {
        audio: host_audio,
        entered: Arc::clone(&entered2),
        release: Arc::clone(&release2),
        cancel_on_open: None,
    });
    let rig_cancel = Rig::with_services(&[], |services| {
        services.discs.image = None;
        services.discs.host = Some(host2);
    });
    let drive2 = rig_cancel.once_state("ready");
    let cal2 = rig_cancel.ok(
        "discs.calibrate",
        json!({
            "drive": drive2["drive"],
            "mediaRev": drive2["mediaRev"],
            "checks": ["c2"],
        }),
    );
    entered2.wait();
    rig_cancel.ok("jobs.cancel", json!({ "jobId": cal2["jobId"] }));
    release2.wait();
    assert_eq!(
        rig_cancel.wait_job(cal2["jobId"].as_str().unwrap())["state"],
        "canceled"
    );
    let after_cancel = rig_cancel.detail_drive(drive2["drive"].as_str().unwrap());
    assert!(
        after_cancel.get("profile").is_none(),
        "canceled calibration must NOT persist DriveProfile"
    );
}

/// Regression test for Blocking #8:
/// `discs.list` and `discs.get` with `show_paths == false` must NEVER leak
/// the output directory path even after a save failure!
#[test]
fn path_redaction_strips_host_paths_from_slot_and_workspace_problems() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();
    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    rig.wait_job(started["jobId"].as_str().unwrap());
    let _held = rig.once_state("held");

    // Inject raw output path into both slot.problem and workspace manifest error.
    let secret_path = rig.rips.to_string_lossy().into_owned();
    let leak_msg = format!("Could not save album inside {secret_path}/Artist: permission denied");
    rig.core.discs().with(&drive_id, |slot| {
        slot.problem = Some(leak_msg.clone());
    });
    let now = crate::logs::utc(rig.core.now_ms());
    rig.core
        .discs()
        .store()
        .workspaces()
        .revert_to_held(&rip_id, Some(&leak_msg), &now)
        .unwrap();

    let no_folders = rig
        .core
        .open_session(SessionGrant::custom(
            Some(TokenRole::Personal),
            PermissionSet::from_slice(&[Permission::LibraryRead]),
        ))
        .unwrap();
    rig.hello(&no_folders);

    let list_json = rig
        .call_as(&no_folders, "discs.list", json!({}))
        .unwrap()
        .to_string();
    assert!(
        !list_json.contains(&secret_path),
        "discs.list leaked host path without FoldersManage: {list_json}"
    );
    let get_drive_json = rig
        .call_as(&no_folders, "discs.get", json!({ "drive": drive_id }))
        .unwrap()
        .to_string();
    assert!(
        !get_drive_json.contains(&secret_path),
        "discs.get(drive) leaked host path without FoldersManage: {get_drive_json}"
    );
    let get_rip_json = rig
        .call_as(&no_folders, "discs.get", json!({ "ripId": rip_id }))
        .unwrap()
        .to_string();
    assert!(
        !get_rip_json.contains(&secret_path),
        "discs.get(ripId) leaked host path without FoldersManage: {get_rip_json}"
    );
}

/// Regression test for Blocking #9:
/// - 300 KiB manual metadata title rejected with `ErrorCode::Invalid`
/// - Oversized untrusted edition truncated & bounded <= `MAX_DISC_DETAIL_BYTES`
///   with forward cursor progress
/// - `discs.log` with `limitBytes: 1` at a 3-byte UTF-8 character rejected with
///   `ErrorCode::Invalid` and `limitBytes: 4` strictly advances `nextOffsetBytes`
#[test]
fn contract_28_byte_limits_text_limits_and_utf8_log_paging() {
    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();

    // 1. 300 KiB manualMetadata title rejected at ingress with ErrorCode::Invalid.
    let huge_title = "A".repeat(300 * 1024);
    let err = rig
        .call(
            "discs.rip",
            json!({
                "drive": drive_id,
                "mediaRev": drive["mediaRev"],
                "discId": drive["discId"],
                "manualMetadata": {
                    "title": huge_title,
                    "artist": "Artist",
                    "tracks": [{ "number": 1, "title": "One" }]
                }
            }),
        )
        .unwrap_err();
    assert_eq!(err["code"], "invalid");

    // 2. Oversized untrusted editions stay <= MAX_DISC_DETAIL_BYTES and cursor advances!
    let huge_note = "N".repeat(400_000);
    let make_huge_album = |id: &str| ritornel_rip::album::Album {
        release_id: id.into(),
        title: "T".repeat(100_000),
        artist: ritornel_rip::album::Credit::single("A".repeat(100_000)),
        note: Some(huge_note.clone()),
        disc: 1,
        discs: 1,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("Track {n} {}", "X".repeat(50_000)),
                artist: ritornel_rip::album::Credit::single("Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    rig.core.discs().with(&drive_id, |slot| {
        if let Some(d) = &mut slot.disc {
            d.albums = vec![make_huge_album("huge-1"), make_huge_album("huge-2")];
        }
    });
    let page1 = rig.ok(
        "discs.get",
        json!({ "drive": drive_id, "editionsLimit": 1 }),
    );
    let bytes1 = serde_json::to_vec(&page1).unwrap().len();
    assert!(
        bytes1 <= MAX_DISC_DETAIL_BYTES,
        "detail exceeded MAX_DISC_DETAIL_BYTES: {bytes1}"
    );
    assert_eq!(page1["disc"]["editions"].as_array().unwrap().len(), 1);
    let cursor1 = page1["disc"]["nextEditionsCursor"].as_str().unwrap();
    assert_ne!(cursor1, "o:0", "editions cursor must strictly advance");
    let page2 = rig.ok(
        "discs.get",
        json!({ "drive": drive_id, "editionsLimit": 1, "editionsCursor": cursor1 }),
    );
    assert_eq!(page2["disc"]["editions"].as_array().unwrap().len(), 1);
    assert!(page2["disc"].get("nextEditionsCursor").is_none());

    // 3. UTF-8 log paging: limitBytes == 1 on multibyte char rejected; limitBytes == 4 advances!
    let rip_id = "rip_utf8_log";
    rig.core
        .discs()
        .store()
        .workspaces()
        .save_log(rip_id, "€€€")
        .unwrap();
    let bad_limit = rig
        .call(
            "discs.log",
            json!({ "ripId": rip_id, "offsetBytes": 0, "limitBytes": 1 }),
        )
        .unwrap_err();
    assert_eq!(bad_limit["code"], "invalid");

    let mut offset = 0_u64;
    let mut reconstructed = String::new();
    for _ in 0..10 {
        let p = rig.ok(
            "discs.log",
            json!({ "ripId": rip_id, "offsetBytes": offset, "limitBytes": 4 }),
        );
        reconstructed.push_str(p["text"].as_str().unwrap());
        match p["nextOffsetBytes"].as_u64() {
            Some(next) => {
                assert!(next > offset, "log offset must strictly advance");
                offset = next;
            }
            None => break,
        }
    }
    assert_eq!(reconstructed, "€€€");
}

/// Regression test for Blocking #10:
/// Disc inserted (`media_rev = 1`) -> observed empty -> same-TOC disc
/// reinserted -> `media_rev == 2`!
#[test]
fn media_rev_increments_after_observed_empty_and_same_toc_reinsertion() {
    #[derive(Debug)]
    struct SwappableHost {
        loaded: AtomicBool,
    }
    impl Host for SwappableHost {
        fn drives(&self, _busy: &[String]) -> Vec<FoundDrive> {
            vec![FoundDrive {
                model: Model {
                    vendor: "Acme".into(),
                    product: "SwapDrive".into(),
                    revision: "1".into(),
                },
                disc: self.loaded.load(Ordering::Acquire).then(|| "disk0".into()),
                serial: Some("SWAP-1".into()),
                stable_id: Some("swap-1".into()),
            }]
        }
        fn toc(&self, _disc: &str) -> Result<DiscToc, Fault> {
            ritornel_rip::sim::table(&TOC).ok_or(Fault::Unreadable)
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
            Err(Fault::Gone)
        }
        fn eject(&self, _disc: &str) -> Result<(), Fault> {
            Ok(())
        }
    }

    let host = Arc::new(SwappableHost {
        loaded: AtomicBool::new(true),
    });
    let rig = Rig::with_services(&[], |services| {
        services.discs.image = None;
        services.discs.host = Some(Arc::clone(&host) as Arc<dyn Host>);
    });

    // 1. Initial disc inserted -> media_rev == 1.
    let first = rig.once_state("ready");
    assert_eq!(first["mediaRev"], 1);

    // 2. Drive observed empty.
    host.loaded.store(false, Ordering::Release);
    rig.core.discs().look(&rig.core);
    let empty_snap = rig.ok("discs.list", json!({}))["drives"][0].clone();
    assert_eq!(empty_snap["loaded"], false);

    // 3. Exact same-TOC disc reinserted -> media_rev MUST increment to 2!
    host.loaded.store(true, Ordering::Release);
    rig.core.discs().look(&rig.core);
    let reinserted = rig.ok("discs.list", json!({}))["drives"][0].clone();
    assert_eq!(reinserted["loaded"], true);
    assert_eq!(
        reinserted["mediaRev"], 2,
        "reinsertion after observed empty must monotonically increment media_rev"
    );
}

/// Regression test for Blocking #11:
/// Idempotent replay and `IdempotencyMismatch` across `discs.discard`,
/// `discs.setProfile` (verifying old replay never overwrites a newer edit!),
/// and `discs.eject`.
#[test]
fn immediate_commands_idempotent_replay_and_mismatch() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();
    let drive_key = drive["driveKey"].as_str().unwrap().to_owned();
    let media_rev = drive["mediaRev"].as_u64().unwrap();

    // Create a held rip to test discard replay + mismatch.
    let first = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": media_rev,
            "discId": drive["discId"],
            "offline": true,
        }),
    );
    let rip_id = first["ripId"].as_str().unwrap().to_owned();
    rig.wait_job(first["jobId"].as_str().unwrap());
    let held = rig.once_state("held");

    // 1. discs.discard idempotent replay & mismatch.
    let discard_cmd = CommandId::from(Id::from_bytes([0x61; 16]));
    rig.ok(
        "discs.discard",
        json!({ "commandId": discard_cmd, "ripId": rip_id }),
    );
    // Replay after work/<rip_id>/ is deleted MUST return Receipt::done (not NotFound!).
    let replayed_discard = rig.ok(
        "discs.discard",
        json!({ "commandId": discard_cmd, "ripId": rip_id }),
    );
    assert_eq!(replayed_discard["status"], "done");
    // Same commandId with different ripId -> IdempotencyMismatch!
    let mismatch_discard = rig
        .call(
            "discs.discard",
            json!({ "commandId": discard_cmd, "ripId": "rip_other" }),
        )
        .unwrap_err();
    assert_eq!(mismatch_discard["code"], "idempotency_mismatch");

    // 2. discs.setProfile idempotent replay never overwrites a newer edit + mismatch.
    let prof_cmd1 = CommandId::from(Id::from_bytes([0x62; 16]));
    let prof_cmd2 = CommandId::from(Id::from_bytes([0x63; 16]));
    let set1 = rig.ok(
        "discs.setProfile",
        json!({ "commandId": prof_cmd1, "driveKey": drive_key, "readOffset": 6 }),
    );
    assert_eq!(set1["profile"]["overrideReadOffset"], 6);
    let set2 = rig.ok(
        "discs.setProfile",
        json!({ "commandId": prof_cmd2, "driveKey": drive_key, "readOffset": 48 }),
    );
    assert_eq!(set2["profile"]["overrideReadOffset"], 48);
    // Replaying cmd1 returns cmd1's stored result AND MUST NOT overwrite 48 on disk!
    let replayed_set1 = rig.ok(
        "discs.setProfile",
        json!({ "commandId": prof_cmd1, "driveKey": drive_key, "readOffset": 6 }),
    );
    assert_eq!(replayed_set1["profile"]["overrideReadOffset"], 6);
    assert_eq!(
        rig.detail_drive(&drive_id)["profile"]["overrideReadOffset"],
        48,
        "replaying earlier setProfile commandId must not overwrite newer profile edit"
    );
    let mismatch_prof = rig
        .call(
            "discs.setProfile",
            json!({ "commandId": prof_cmd1, "driveKey": drive_key, "readOffset": 99 }),
        )
        .unwrap_err();
    assert_eq!(mismatch_prof["code"], "idempotency_mismatch");

    // 3. discs.eject idempotent replay & mismatch.
    let eject_cmd = CommandId::from(Id::from_bytes([0x64; 16]));
    rig.ok(
        "discs.eject",
        json!({ "commandId": eject_cmd, "drive": drive_id, "mediaRev": held["mediaRev"] }),
    );
    let replayed_eject = rig.ok(
        "discs.eject",
        json!({ "commandId": eject_cmd, "drive": drive_id, "mediaRev": held["mediaRev"] }),
    );
    assert_eq!(replayed_eject["status"], "done");
    let mismatch_eject = rig
        .call(
            "discs.eject",
            json!({ "commandId": eject_cmd, "drive": drive_id, "mediaRev": 999 }),
        )
        .unwrap_err();
    assert_eq!(mismatch_eject["code"], "idempotency_mismatch");
}

/// Regression test for Simplification #15:
/// Corrupted audio/log in a published release causes `discs.verify` by
/// `releaseId` to finish as `JobState::Failed` with a safe path-free error!
#[test]
fn verify_release_fails_job_honestly_on_corrupted_file_without_leaking_paths() {
    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");
    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "manualMetadata": {
                "title": "Tampered Album",
                "artist": "Tampered Artist",
                "tracks": [
                    { "number": 1, "title": "One" },
                    { "number": 2, "title": "Two" },
                    { "number": 3, "title": "Three" },
                ]
            }
        }),
    );
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let added = rig.once_state("added");
    let release_id = added["releaseId"].as_str().unwrap().to_owned();

    // Tamper with the rip .log file so checksum verification fails!
    let album_dir = rig.albums().into_iter().next().unwrap();
    let log_file = std::fs::read_dir(&album_dir)
        .unwrap()
        .flatten()
        .find(|e| e.path().extension().and_then(|x| x.to_str()) == Some("log"))
        .unwrap()
        .path();
    let mut text = std::fs::read_to_string(&log_file).unwrap();
    text.push_str("\ntampered\n");
    std::fs::write(&log_file, text).unwrap();

    let verify = rig.ok(
        "discs.verify",
        json!({ "releaseId": release_id, "offline": true }),
    );
    let job = rig.wait_job(verify["jobId"].as_str().unwrap());
    assert_eq!(job["state"], "failed", "{job}");
    let err_msg = job["error"].as_str().unwrap_or("");
    assert!(
        !err_msg.is_empty() && !err_msg.contains(&rig.rips.to_string_lossy().into_owned()),
        "verify failure error must be non-empty and path-free: {err_msg}"
    );
}

/// Regression test for Blocking #3 (checkpoint write failure on retry) &
/// Blocking #7 (pre-publish cancellation leaves no published files and stays Held).
#[test]
fn retry_checkpoint_failure_preserves_held_and_pre_publish_cancel_leaves_no_files() {
    // 1. Pre-populate generation 000002 directory with a file so staging generation 2
    //    during retry fails on commit/write -> workspace MUST revert to Held (NOT Failed)!
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let first = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "manualMetadata": {
                "title": "Persist Fail",
                "artist": "Persist Artist",
                "tracks": [
                    { "number": 1, "title": "A" },
                    { "number": 2, "title": "B" },
                    { "number": 3, "title": "C" },
                ]
            }
        }),
    );
    let rip_id = first["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(first["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held = rig.once_state("held");

    // Pre-create a regular file at `generations/000002` so `stage_generation(2)` fails!
    let gen2_blocker = rig
        .core
        .discs()
        .store()
        .root()
        .join("work")
        .join(&rip_id)
        .join("generations")
        .join("000002");
    std::fs::write(&gen2_blocker, b"blocker").unwrap();

    let retry = rig.ok(
        "discs.rip",
        json!({
            "drive": held["drive"],
            "mediaRev": held["mediaRev"],
            "discId": held["discId"],
            "ripId": rip_id,
            "offline": true,
        }),
    );
    assert_eq!(
        rig.wait_job(retry["jobId"].as_str().unwrap())["state"],
        "failed"
    );
    // Workspace must remain Held with generation 1 intact (not Failed)!
    let still_held = rig.once_state("held");
    assert_eq!(still_held["ripId"], rip_id);
    assert_eq!(
        rig.core
            .discs()
            .store()
            .workspaces()
            .load(&rip_id)
            .unwrap()
            .state,
        WorkspaceState::Held
    );
    rig.core
        .discs()
        .store()
        .workspaces()
        .verify_active_generation(&rip_id)
        .unwrap();
    std::fs::remove_file(&gen2_blocker).unwrap();

    // 2. Deterministic cancellation gate before publish (queued keep canceled before
    //    publish runs leaves zero published files and workspace remains Held!).
    let files2 = Scratch::new();
    let rips2 = files2.path().join("rips");
    let (core2, _scratch2) = core_with(CoreServices {
        discs: DiscsRun {
            folder: Some(rips2.clone()),
            image: None,
            host: None,
        },
        ..offline_services()
    });
    let sess2 = core2.open_session(SessionGrant::OWNER).unwrap();
    let call2 = |method: &str, params: Value| -> Value {
        let req = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(resp)) = core2.dispatch(&sess2, req) else {
            panic!("expected response");
        };
        resp.outcome.unwrap()
    };
    call2(
        "server.hello",
        json!({
            "name": "t", "kind": "cli", "version": "1",
            "contractVersion": ritornel_contract::CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        }),
    );
    call2(
        "library.create",
        json!({ "commandId": CommandId::from(Id::from_bytes([1; 16])) }),
    );
    let lib_id2 = core2
        .with_library(|_, lib| lib.meta().unwrap().library_id)
        .unwrap()
        .to_string();
    let ws2 = core2.discs().store().workspaces();
    let now2 = crate::logs::utc(core2.now_ms());
    let rip_id2 = "rip_cancel_before_publish";
    ws2.create(
        rip_id2,
        frozen_plan_for(&rips2, &lib_id2, "drive-0000000000000000", "disc-cancel"),
        &now2,
    )
    .unwrap();
    let gen_c = ws2
        .stage_generation(rip_id2, 1)
        .unwrap()
        .write(
            std::io::empty(),
            b"ev",
            &types::StoredRipReport::default(),
            None,
        )
        .unwrap();
    ws2.commit_generation(rip_id2, gen_c, WorkspaceState::Held, &now2)
        .unwrap();
    let keep2 = call2(
        "discs.keep",
        json!({
            "commandId": CommandId::from(Id::from_bytes([2; 16])),
            "ripId": rip_id2,
            "expectedState": "held",
        }),
    );
    let canceled2 = call2(
        "jobs.cancel",
        json!({
            "commandId": CommandId::from(Id::from_bytes([3; 16])),
            "jobId": keep2["jobId"],
        }),
    );
    assert_eq!(canceled2["job"]["state"], "canceled");
    assert_eq!(ws2.load(rip_id2).unwrap().state, WorkspaceState::Held);
    assert!(
        std::fs::read_dir(&rips2).map(|d| d.count()).unwrap_or(0) == 0,
        "canceled keep must not publish any files"
    );
}

/// Immediate command receipt durability on failure and replay:
/// - `discs.setProfile` stages the profile write BEFORE recording the command
///   receipt, so a failed file write never leaves a bogus success replay receipt.
/// - `discs.discard` propagates non-NotFound deletion errors on receipt replay
///   and never removes `work/<rip_id>/` when `results/<rip_id>.json` shows a
///   different terminal outcome.
/// - `discs.eject` records its receipt only after a successful eject.
#[test]
fn immediate_command_receipt_durability_on_failure_and_replay() {
    #[derive(Debug)]
    struct FlakyEjectHost {
        fail_eject: AtomicBool,
        ejected: AtomicBool,
    }
    impl Host for FlakyEjectHost {
        fn drives(&self, _busy: &[String]) -> Vec<FoundDrive> {
            vec![FoundDrive {
                model: Model {
                    vendor: "Acme".into(),
                    product: "FlakyEject".into(),
                    revision: "1".into(),
                },
                disc: (!self.ejected.load(Ordering::Acquire)).then(|| "disk0".into()),
                serial: Some("FLAKY-1".into()),
                stable_id: Some("flaky-1".into()),
            }]
        }
        fn toc(&self, _disc: &str) -> Result<DiscToc, Fault> {
            ritornel_rip::sim::table(&TOC).ok_or(Fault::Unreadable)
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
            Err(Fault::Gone)
        }
        fn eject(&self, _disc: &str) -> Result<(), Fault> {
            if self.fail_eject.load(Ordering::Acquire) {
                return Err(Fault::Refused("tray locked".into()));
            }
            self.ejected.store(true, Ordering::Release);
            Ok(())
        }
    }

    let host = Arc::new(FlakyEjectHost {
        fail_eject: AtomicBool::new(true),
        ejected: AtomicBool::new(false),
    });
    let rig = Rig::with_services(&[], |services| {
        services.discs.image = None;
        services.discs.host = Some(Arc::clone(&host) as Arc<dyn Host>);
    });
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();
    let drive_key = drive["driveKey"].as_str().unwrap().to_owned();
    let media_rev = drive["mediaRev"].as_u64().unwrap();

    // 1. discs.setProfile: block profile file path with a directory so save fails!
    let profile_path = rig
        .core
        .discs()
        .store()
        .root()
        .join("profiles")
        .join(format!("{drive_key}.json"));
    std::fs::create_dir_all(&profile_path).unwrap();
    let prof_cmd = CommandId::from(Id::from_bytes([0x71; 16]));
    let failed_save = rig
        .call(
            "discs.setProfile",
            json!({
                "commandId": prof_cmd,
                "driveKey": drive_key,
                "readOffset": 18,
            }),
        )
        .unwrap_err();
    assert_eq!(failed_save["code"], "internal");

    // Unblock path and retry with the EXACT same commandId -> MUST succeed and
    // persist the profile (proving no bogus success receipt was recorded on failure!).
    std::fs::remove_dir(&profile_path).unwrap();
    let retried_save = rig.ok(
        "discs.setProfile",
        json!({
            "commandId": prof_cmd,
            "driveKey": drive_key,
            "readOffset": 18,
        }),
    );
    assert_eq!(retried_save["profile"]["overrideReadOffset"], 18);
    assert_eq!(
        rig.detail_drive(&drive_id)["profile"]["overrideReadOffset"],
        18
    );

    // 2. discs.discard: replay propagates non-NotFound errors when work/<rip_id>
    //    cannot be removed, and respects a conflicting Completed result.
    let lib_id = rig
        .core
        .with_library(|_, lib| lib.meta().unwrap().library_id)
        .unwrap()
        .to_string();
    let ws = rig.core.discs().store().workspaces();
    let now = crate::logs::utc(rig.core.now_ms());
    let rip_err = "rip_discard_replay_err";
    ws.create(
        rip_err,
        frozen_plan_for(&rig.rips, &lib_id, &drive_key, "disc-d1"),
        &now,
    )
    .unwrap();
    let g1 = ws
        .stage_generation(rip_err, 1)
        .unwrap()
        .write(
            std::io::empty(),
            b"ev",
            &types::StoredRipReport::default(),
            None,
        )
        .unwrap();
    ws.commit_generation(rip_err, g1, WorkspaceState::Held, &now)
        .unwrap();

    // Discard once so receipt & Discarded result are committed, then place a
    // regular file at `work/<rip_id>` to simulate a non-NotFound filesystem error
    // during replay cleanup.
    let discard_cmd = CommandId::from(Id::from_bytes([0x72; 16]));
    rig.ok(
        "discs.discard",
        json!({ "commandId": discard_cmd, "ripId": rip_err }),
    );
    let work_blocker = rig.core.discs().store().root().join("work").join(rip_err);
    std::fs::write(&work_blocker, b"not-a-dir").unwrap();
    let replay_err = rig
        .call(
            "discs.discard",
            json!({ "commandId": discard_cmd, "ripId": rip_err }),
        )
        .unwrap_err();
    assert_eq!(
        replay_err["code"], "internal",
        "discard replay must propagate non-NotFound deletion errors"
    );
    std::fs::remove_file(&work_blocker).unwrap();
    let replay_ok = rig.ok(
        "discs.discard",
        json!({ "commandId": discard_cmd, "ripId": rip_err }),
    );
    assert_eq!(replay_ok["status"], "done");

    // Conflicting Completed terminal result: replay must NOT delete work/<rip_id>/!
    let rip_done = "rip_discard_completed_conflict";
    ws.create(
        rip_done,
        frozen_plan_for(&rig.rips, &lib_id, &drive_key, "disc-d2"),
        &now,
    )
    .unwrap();
    let g2 = ws
        .stage_generation(rip_done, 1)
        .unwrap()
        .write(
            std::io::empty(),
            b"ev",
            &types::StoredRipReport::default(),
            None,
        )
        .unwrap();
    ws.commit_generation(rip_done, g2, WorkspaceState::Held, &now)
        .unwrap();
    let done_cmd = CommandId::from(Id::from_bytes([0x73; 16]));
    rig.ok(
        "discs.discard",
        json!({ "commandId": done_cmd, "ripId": rip_done }),
    );
    let result_json = serde_json::json!({
        "schema_version": 1,
        "rip_id": rip_done,
        "library_id": lib_id,
        "drive_key": drive_key,
        "disc_id": "disc-d2",
        "state": "Completed",
        "created_at": now,
        "finished_at": now,
        "destination_dir": null,
        "release_id": "release_1",
        "error": null,
        "summary": null,
    });
    let result_path = rig
        .core
        .discs()
        .store()
        .root()
        .join("results")
        .join(format!("{rip_done}.json"));
    std::fs::write(&result_path, serde_json::to_vec(&result_json).unwrap()).unwrap();
    let stale_work = rig.core.discs().store().root().join("work").join(rip_done);
    std::fs::create_dir_all(&stale_work).unwrap();
    let done_replay = rig.ok(
        "discs.discard",
        json!({ "commandId": done_cmd, "ripId": rip_done }),
    );
    assert_eq!(done_replay["status"], "done");
    assert!(
        stale_work.is_dir(),
        "discard replay must NOT remove work/<rip_id>/ when results shows Completed"
    );

    // 3. discs.eject: failed eject leaves no receipt, so retry with same commandId works!
    let eject_cmd = CommandId::from(Id::from_bytes([0x74; 16]));
    let failed_eject = rig
        .call(
            "discs.eject",
            json!({ "commandId": eject_cmd, "drive": drive_id, "mediaRev": media_rev }),
        )
        .unwrap_err();
    assert_eq!(failed_eject["code"], "unavailable");
    assert!(!host.ejected.load(Ordering::Acquire));

    host.fail_eject.store(false, Ordering::Release);
    let ok_eject = rig.ok(
        "discs.eject",
        json!({ "commandId": eject_cmd, "drive": drive_id, "mediaRev": media_rev }),
    );
    assert_eq!(ok_eject["status"], "done");
    assert!(host.ejected.load(Ordering::Acquire));
    // Replaying the succeeded eject returns Receipt::done idempotently.
    let replay_eject = rig.ok(
        "discs.eject",
        json!({ "commandId": eject_cmd, "drive": drive_id, "mediaRev": media_rev }),
    );
    assert_eq!(replay_eject["status"], "done");
}

/// On retry (`ripId: Some(...)`), resolve `album` strictly from `manifest.plan`
/// + committed `report.json`:
/// - Part A: live slot populated with a modified album of the SAME `release_id`/disc
///   must NOT override the committed report's album!
/// - Part B: an originally unidentified rip (`selected_edition == None &&
///   manual_metadata == None`) MUST stay unidentified even if the live slot later
///   fetched and selected an edition!
#[test]
fn retry_stays_faithful_to_frozen_report_ignoring_mutated_or_new_live_editions() {
    // Part A: live_albums has modified album with same release_id & disc.
    let rig_a = Rig::new(&["dead:250-260"]);
    let drive_a = rig_a.once_state("ready");
    let drive_a_id = drive_a["drive"].as_str().unwrap().to_owned();
    let frozen_album = ritornel_rip::album::Album {
        release_id: "same-ed-1".into(),
        title: "Committed Frozen Title".into(),
        artist: ritornel_rip::album::Credit::single("Committed Artist"),
        disc: 1,
        discs: 1,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("Frozen Track {n}"),
                artist: ritornel_rip::album::Credit::single("Committed Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    rig_a.core.discs().with(&drive_a_id, |slot| {
        if let Some(d) = &mut slot.disc {
            d.albums = vec![frozen_album];
            d.edition = Some("same-ed-1".into());
        }
    });
    let first_a = rig_a.ok(
        "discs.rip",
        json!({
            "drive": drive_a_id,
            "mediaRev": drive_a["mediaRev"],
            "discId": drive_a["discId"],
            "edition": "same-ed-1",
            "offline": true,
        }),
    );
    let rip_id_a = first_a["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig_a.wait_job(first_a["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held_a = rig_a.once_state("held");

    // Mutate live slot's album with the SAME release_id & disc!
    let mutated_live_album = ritornel_rip::album::Album {
        release_id: "same-ed-1".into(),
        title: "Mutated Live Title".into(),
        artist: ritornel_rip::album::Credit::single("Mutated Live Artist"),
        disc: 1,
        discs: 1,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("Live Track {n}"),
                artist: ritornel_rip::album::Credit::single("Mutated Live Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    rig_a.core.discs().with(&drive_a_id, |slot| {
        if let Some(d) = &mut slot.disc {
            d.albums = vec![mutated_live_album];
            d.edition = Some("same-ed-1".into());
        }
    });

    let retry_a = rig_a.ok(
        "discs.rip",
        json!({
            "drive": drive_a_id,
            "mediaRev": held_a["mediaRev"],
            "discId": held_a["discId"],
            "ripId": rip_id_a,
            "offline": true,
        }),
    );
    assert_eq!(
        rig_a.wait_job(retry_a["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let album_dir_a = rig_a.albums().into_iter().next().unwrap();
    let path_a = album_dir_a.to_string_lossy();
    assert!(
        path_a.contains("Committed Artist") && path_a.contains("Committed Frozen Title"),
        "retry must use committed frozen edition, not live mutated album: {path_a}"
    );
    assert!(!path_a.contains("Mutated Live"));

    // Part B: originally unidentified rip stays album = None even if live slot
    // later acquired a selected edition!
    let rig_b = Rig::new(&["dead:250-260"]);
    let drive_b = rig_b.once_state("ready");
    let drive_b_id = drive_b["drive"].as_str().unwrap().to_owned();
    let first_b = rig_b.ok(
        "discs.rip",
        json!({
            "drive": drive_b_id,
            "mediaRev": drive_b["mediaRev"],
            "discId": drive_b["discId"],
            "offline": true,
        }),
    );
    let rip_id_b = first_b["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig_b.wait_job(first_b["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held_b = rig_b.once_state("held");

    // Populate live slot with a newly fetched & selected edition AFTER gen 1!
    let new_live_ed = ritornel_rip::album::Album {
        release_id: "late-live-ed".into(),
        title: "Late Live Hijack".into(),
        artist: ritornel_rip::album::Credit::single("Late Live Artist"),
        disc: 1,
        discs: 1,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("Hijack {n}"),
                artist: ritornel_rip::album::Credit::single("Late Live Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    rig_b.core.discs().with(&drive_b_id, |slot| {
        if let Some(d) = &mut slot.disc {
            d.albums = vec![new_live_ed];
            d.edition = Some("late-live-ed".into());
            d.chosen = false;
        }
    });

    let retry_b = rig_b.ok(
        "discs.rip",
        json!({
            "drive": drive_b_id,
            "mediaRev": held_b["mediaRev"],
            "discId": held_b["discId"],
            "ripId": rip_id_b,
            "offline": true,
        }),
    );
    // Untagged retry publishes untagged audio (lands in SavedUnimported because
    // untagged FLACs have no ReleaseId). Verify the retry saved the audio
    // folder, landed in `saved_unimported`, and NO late live edition leaked!
    let retry_b_job = rig_b.wait_job(retry_b["jobId"].as_str().unwrap());
    assert!(
        retry_b_job["error"]
            .as_str()
            .unwrap_or("")
            .contains("album was saved"),
        "expected untagged retry to publish into SavedUnimported, got: {retry_b_job}"
    );
    let detail_b = rig_b.ok("discs.get", json!({ "ripId": rip_id_b }));
    assert_eq!(
        detail_b["workspace"]["state"], "saved_unimported",
        "unidentified rip retry must reach saved_unimported: {detail_b}"
    );
    assert!(
        detail_b["disc"].get("selectedEdition").is_none(),
        "unidentified rip retry must not inherit late live edition: {detail_b}"
    );
    assert!(
        detail_b["disc"].get("manualMetadata").is_none(),
        "unidentified rip retry must stay without manualMetadata: {detail_b}"
    );
    assert!(
        detail_b["disc"]["editions"].as_array().unwrap().is_empty(),
        "unidentified rip retry must not copy late live editions: {detail_b}"
    );
    let published_b = rig_b.albums();
    assert!(
        !published_b.is_empty(),
        "unidentified rip retry must publish the audio folder"
    );
    for dir in published_b {
        let s = dir.to_string_lossy();
        assert!(
            !s.contains("Late Live"),
            "unidentified rip retry leaked late live edition into published path: {s}"
        );
    }
}

/// `keep` held edition A with `manualMetadata`, interrupt import after
/// publication (`SavedUnimported`), assert detached `discs.cover` returns
/// `NotFound` (not A's cover!) AND subsequent `keep(SavedUnimported)` archives
/// the manual-metadata report (not A's report)!
#[test]
fn keep_manual_override_persists_cover_clearance_and_report_across_saved_unimported() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();

    let img_bytes = tiny_png_bytes();
    let small = types::small_cover_jpeg(&img_bytes).unwrap();
    let ed_a = ritornel_rip::album::Album {
        release_id: "ed-A".into(),
        title: "Edition A Title".into(),
        artist: ritornel_rip::album::Credit::single("Edition A Artist"),
        disc: 1,
        discs: 1,
        has_cover: true,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("EdA {n}"),
                artist: ritornel_rip::album::Credit::single("Edition A Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    rig.core.discs().with(&drive_id, |slot| {
        if let Some(d) = &mut slot.disc {
            d.albums = vec![ed_a];
            d.edition = Some("ed-A".into());
            d.covers.insert(
                "ed-A".into(),
                (
                    ritornel_rip::lookup::Cover {
                        bytes: img_bytes.clone(),
                        mime: "image/png".into(),
                    },
                    small,
                ),
            );
        }
    });

    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "edition": "ed-A",
            "offline": true,
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held = rig.once_state("held");

    // Eject and detach live slot so discs.cover exercises the detached rip path!
    rig.ok(
        "discs.eject",
        json!({ "drive": drive_id, "mediaRev": held["mediaRev"] }),
    );
    rig.core.discs().with(&drive_id, |slot| {
        slot.rip_id = None;
    });

    // Confirm detached cover for edition A exists BEFORE keep override.
    let before_cov = rig.ok("discs.cover", json!({ "ripId": rip_id }));
    assert_eq!(before_cov["edition"], "ed-A");

    // Interrupt import right after publication so the workspace lands in SavedUnimported!
    let hook_core = Arc::clone(&rig.core);
    rig.core
        .discs()
        .set_before_import_hook(move |job_id| hook_core.discs().trigger_cancel(job_id));

    let kept = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "held",
            "manualMetadata": {
                "title": "Manual Persisted Album",
                "artist": "Manual Persisted Artist",
                "tracks": [
                    { "number": 1, "title": "MP1" },
                    { "number": 2, "title": "MP2" },
                    { "number": 3, "title": "MP3" },
                ]
            }
        }),
    );
    assert_eq!(
        rig.wait_job(kept["jobId"].as_str().unwrap())["state"],
        "failed"
    );

    // Workspace is now SavedUnimported: detached discs.cover MUST return NotFound
    // (NOT stale generation A's cover.bin!), and discs.get reflects manualMetadata!
    let mid_detail = rig.ok("discs.get", json!({ "ripId": rip_id }));
    assert_eq!(mid_detail["workspace"]["state"], "saved_unimported");
    assert_eq!(mid_detail["disc"]["hasCover"], false);
    assert_eq!(
        mid_detail["disc"]["manualMetadata"]["title"],
        "Manual Persisted Album"
    );
    assert!(mid_detail["disc"].get("selectedEdition").is_none());

    let cov_after_override = rig
        .call("discs.cover", json!({ "ripId": rip_id }))
        .unwrap_err();
    assert_eq!(
        cov_after_override["code"], "not_found",
        "detached discs.cover must return NotFound when cover_cleared == true"
    );
    let cov_ed_a = rig
        .call("discs.cover", json!({ "ripId": rip_id, "edition": "ed-A" }))
        .unwrap_err();
    assert_eq!(cov_ed_a["code"], "not_found");

    // Subsequent keep(SavedUnimported) completes import and archives the manual-metadata report!
    let recover = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "saved_unimported",
        }),
    );
    assert_eq!(
        rig.wait_job(recover["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );

    let archived = rig.ok("discs.get", json!({ "ripId": rip_id }));
    assert_eq!(archived["disc"]["inLibrary"], true);
    assert!(archived["disc"]["releaseId"].is_string());
    assert_eq!(
        archived["disc"]["manualMetadata"]["title"],
        "Manual Persisted Album"
    );
    assert!(archived["disc"].get("selectedEdition").is_none());
    assert_eq!(archived["disc"]["hasCover"], false);

    let cov_archived = rig
        .call("discs.cover", json!({ "ripId": rip_id }))
        .unwrap_err();
    assert_eq!(cov_archived["code"], "not_found");
}

/// Retrying a held rip from ejected drive A on drive B atomically detaches
/// drive A's `rip_id`, transfers exclusive ownership to drive B, refuses if
/// drive A is busy, and completes `keep` with neither slot stuck busy.
#[test]
fn cross_drive_retry_transfers_exclusive_ownership_and_never_leaves_slot_busy() {
    #[derive(Debug)]
    struct TwoDriveHost {
        audio: PathBuf,
        a_loaded: AtomicBool,
        b_loaded: AtomicBool,
    }
    impl Host for TwoDriveHost {
        fn drives(&self, _busy: &[String]) -> Vec<FoundDrive> {
            vec![
                FoundDrive {
                    model: Model {
                        vendor: "Acme".into(),
                        product: "DualDrive".into(),
                        revision: "1".into(),
                    },
                    disc: self
                        .a_loaded
                        .load(Ordering::Acquire)
                        .then(|| "diskA".into()),
                    serial: Some("SER-A".into()),
                    stable_id: Some("drv-A".into()),
                },
                FoundDrive {
                    model: Model {
                        vendor: "Acme".into(),
                        product: "DualDrive".into(),
                        revision: "1".into(),
                    },
                    disc: self
                        .b_loaded
                        .load(Ordering::Acquire)
                        .then(|| "diskB".into()),
                    serial: Some("SER-B".into()),
                    stable_id: Some("drv-B".into()),
                },
            ]
        }
        fn toc(&self, _disc: &str) -> Result<DiscToc, Fault> {
            ritornel_rip::sim::table(&TOC).ok_or(Fault::Unreadable)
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
            ritornel_rip::sim::SimDrive::of_image(&self.audio, &TOC, &[])
                .map(|d| Box::new(d) as Box<dyn Drive>)
                .map_err(|e| Fault::Refused(e.to_string()))
        }
        fn eject(&self, disc: &str) -> Result<(), Fault> {
            if disc == "diskA" {
                self.a_loaded.store(false, Ordering::Release);
            } else if disc == "diskB" {
                self.b_loaded.store(false, Ordering::Release);
            }
            Ok(())
        }
        fn options(&self) -> Options {
            Options {
                offset: ritornel_rip::sim::IMAGE_OFFSET,
                cache: 100,
                ..Options::default()
            }
        }
    }

    let files = Scratch::new();
    let audio = files.path().join("disc.pcm");
    let samples: Vec<u8> = (0..603 * 588_u32)
        .flat_map(|n| (n.wrapping_mul(0x9E37_79B1) & 0x0FFF_0FFF).to_le_bytes())
        .collect();
    std::fs::write(&audio, samples).unwrap();

    let host = Arc::new(TwoDriveHost {
        audio,
        a_loaded: AtomicBool::new(true),
        b_loaded: AtomicBool::new(false),
    });
    let rig = Rig::with_services(&[], |services| {
        services.discs.image = None;
        services.discs.host = Some(Arc::clone(&host) as Arc<dyn Host>);
    });

    // Wait for drive-0 (A) to be ready.
    let drive_a = rig.once_state("ready");
    let drive_a_id = drive_a["drive"].as_str().unwrap().to_owned();

    // Rip partial tracks [1, 2] on drive A so it ends cleanly in `Held`!
    let first = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_a_id,
            "mediaRev": drive_a["mediaRev"],
            "discId": drive_a["discId"],
            "tracks": [1, 2],
            "offline": true,
        }),
    );
    let rip_id = first["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(first["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held_a = rig.once_state("held");
    assert_eq!(held_a["ripId"], rip_id);

    // Eject drive A (remains Held & unloaded), load disc into drive B!
    rig.ok(
        "discs.eject",
        json!({ "drive": drive_a_id, "mediaRev": held_a["mediaRev"] }),
    );
    host.b_loaded.store(true, Ordering::Release);
    rig.core.discs().look(&rig.core);

    let list_before = rig.ok("discs.list", json!({}));
    let drives_before = list_before["drives"].as_array().unwrap();
    let drive_b = drives_before
        .iter()
        .find(|d| d["drive"] != drive_a_id)
        .unwrap()
        .clone();
    let drive_b_id = drive_b["drive"].as_str().unwrap().to_owned();
    assert_eq!(drive_b["state"], "ready");

    // If drive A is busy, retrying rip_id on drive B MUST be refused with Conflict(Busy)!
    rig.core.discs().with(&drive_a_id, |slot| {
        slot.active_job_id = Some(JobId::from(Id::from_bytes([0xee; 16])));
    });
    let busy_err = rig
        .call(
            "discs.rip",
            json!({
                "drive": drive_b_id,
                "mediaRev": drive_b["mediaRev"],
                "discId": drive_b["discId"],
                "ripId": rip_id,
                "offline": true,
            }),
        )
        .unwrap_err();
    assert_eq!(busy_err["code"], "conflict");
    assert_eq!(busy_err["details"]["reason"], "busy");
    rig.core.discs().with(&drive_a_id, |slot| {
        slot.active_job_id = None;
    });

    // Retry held rip on drive B -> drive A detaches rip_id, ONLY drive B owns it!
    let retry_b = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_b_id,
            "mediaRev": drive_b["mediaRev"],
            "discId": drive_b["discId"],
            "ripId": rip_id,
            "offline": true,
        }),
    );
    assert_eq!(
        rig.wait_job(retry_b["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );

    let after_retry = rig.ok("discs.list", json!({}));
    let slots = after_retry["drives"].as_array().unwrap();
    let slot_a = slots.iter().find(|d| d["drive"] == drive_a_id).unwrap();
    let slot_b = slots.iter().find(|d| d["drive"] == drive_b_id).unwrap();
    assert!(
        slot_a.get("ripId").is_none(),
        "drive A must detach rip_id on cross-drive retry: {slot_a}"
    );
    assert_eq!(slot_a["state"], "empty");
    assert!(slot_a.get("activeJobId").is_none());
    assert_eq!(slot_b["ripId"], rip_id);
    assert_eq!(slot_b["state"], "held");
    assert!(slot_b.get("activeJobId").is_none());

    // Keep completes cleanly with NEITHER slot stuck busy!
    let kept = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "held",
            "manualMetadata": {
                "title": "Cross Drive Album",
                "artist": "Cross Drive Artist",
                "tracks": [
                    { "number": 1, "title": "One" },
                    { "number": 2, "title": "Two" },
                    { "number": 3, "title": "Three" },
                ]
            }
        }),
    );
    assert_eq!(
        rig.wait_job(kept["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );

    let after_keep = rig.ok("discs.list", json!({}));
    for s in after_keep["drives"].as_array().unwrap() {
        assert!(
            s.get("activeJobId").is_none(),
            "no slot may stay busy after keep completes: {s}"
        );
        assert_ne!(s["state"], "adding");
    }
    let final_b = after_keep["drives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["drive"] == drive_b_id)
        .unwrap();
    assert_eq!(final_b["state"], "added");
}

/// Cancellation triggered inside a running worker IMMEDIATELY before
/// `publish_staged_dir` (after `begin_publish`) unwinds the journal cleanly
/// back to `Held`, cleans the stage dir, and publishes zero album files.
#[test]
fn cancel_immediately_before_publish_staged_dir_aborts_journal_and_publishes_nothing() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let first = rig.ok(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
        }),
    );
    let rip_id = first["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(first["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let _held = rig.once_state("held");

    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let hook_entered = Arc::clone(&entered);
    let hook_release = Arc::clone(&release);
    rig.core.discs().set_before_publish_hook(move |_job_id| {
        hook_entered.wait();
        hook_release.wait();
    });

    let kept = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "held",
            "manualMetadata": {
                "title": "Should Not Publish",
                "artist": "Canceled Artist",
                "tracks": [
                    { "number": 1, "title": "A" },
                    { "number": 2, "title": "B" },
                    { "number": 3, "title": "C" },
                ]
            }
        }),
    );
    let keep_job_id = kept["jobId"].as_str().unwrap().to_owned();

    // Pause right AFTER `begin_publish` and BEFORE `publish_staged_dir`!
    entered.wait();
    let mid_manifest = rig.core.discs().store().workspaces().load(&rip_id).unwrap();
    assert_eq!(mid_manifest.state, WorkspaceState::Publishing);
    let stage_dir = mid_manifest.publish.as_ref().unwrap().stage_dir.clone();
    assert!(
        stage_dir.is_dir(),
        "stage_dir should exist while paused in Publishing"
    );

    // Cancel the running keep job right before rename!
    rig.ok("jobs.cancel", json!({ "jobId": keep_job_id }));
    release.wait();

    let job = rig.wait_job(&keep_job_id);
    assert_eq!(job["state"], "canceled", "{job}");

    // Journal must unwind cleanly to Held, stage_dir removed, ZERO album files published!
    let after_manifest = rig.core.discs().store().workspaces().load(&rip_id).unwrap();
    assert_eq!(after_manifest.state, WorkspaceState::Held);
    assert!(after_manifest.publish.is_none());
    assert!(
        !stage_dir.exists(),
        "owned stage_dir must be cleaned on pre-publish cancel"
    );
    assert!(
        rig.albums().is_empty(),
        "zero album files may be published when canceled before publish_staged_dir"
    );
    let slot = rig.once_state("held");
    assert!(slot.get("activeJobId").is_none());
}

/// `sanitize_problem` never leaks partial suffixes of paths containing
/// spaces (e.g. `/Volumes/My Music/Private/Album` or Windows drive/UNC paths)
/// when `show_paths == false`, even without `destination_dir` in `known_paths`.
#[test]
fn sanitize_problem_redacts_spaced_unix_and_windows_paths_completely() {
    let unix_raw = "Failed to open /Volumes/My Music/Private/Album: permission denied";
    let unix_clean = types::sanitize_problem(unix_raw, false, &[]);
    for forbidden in ["Volumes", "My Music", "Private", "Album"] {
        assert!(
            !unix_clean.contains(forbidden),
            "leaked {forbidden:?} from spaced Unix path: {unix_clean}"
        );
    }

    let win_raw = r"Failed to open C:\Users\My Name\Music\Album: access denied";
    let win_clean = types::sanitize_problem(win_raw, false, &[]);
    for forbidden in ["Users", "My Name", "Music", "Album"] {
        assert!(
            !win_clean.contains(forbidden),
            "leaked {forbidden:?} from spaced Windows path: {win_clean}"
        );
    }

    let unc_raw = r"Failed to open \\nas\My Music\Private\Album";
    let unc_clean = types::sanitize_problem(unc_raw, false, &[]);
    for forbidden in ["nas", "My Music", "Private", "Album"] {
        assert!(
            !unc_clean.contains(forbidden),
            "leaked {forbidden:?} from UNC path: {unc_clean}"
        );
    }

    // Known root matching MUST NOT strip the drive prefix before host-path
    // detection and leak the relative suffix (`Private Album\track.flac`).
    let known_root = Path::new(r"C:\Music");
    let root_raw = r"Cannot write C:\Music\Private Album\track.flac: denied";
    let root_clean = types::sanitize_problem(root_raw, false, &[known_root]);
    for forbidden in ["Music", "Private Album", "track.flac", "redacted"] {
        assert!(
            !root_clean.contains(forbidden),
            "leaked {forbidden:?} after known-root match: {root_clean}"
        );
    }

    // Legitimate non-path messages remain intact.
    let io_msg = "The rip failed: I/O error.";
    assert_eq!(types::sanitize_problem(io_msg, false, &[]), io_msg);
}

/// `shrink_detail_to_fit` and `shrink_list_to_fit` guarantee
/// `<= MAX_DISC_DETAIL_BYTES` and `<= MAX_DISC_LIST_BYTES`, even with
/// 99 tracks × 100 4-byte UTF-8 chars in every manual track field + 16
/// suspicious ranges per track, keeping `suspicious_ranges_total` accurate.
#[test]
fn shrink_detail_and_list_guarantee_max_byte_postconditions() {
    let utf8_100 = "🎵".repeat(100); // 400 bytes each
    let manual = DiscManualMetadata {
        title: utf8_100.clone(),
        artist: utf8_100.clone(),
        date: Some(utf8_100.clone()),
        disc_number: Some(1),
        disc_total: Some(1),
        disc_subtitle: Some(utf8_100.clone()),
        genre: Some(utf8_100.clone()),
        label: Some(utf8_100.clone()),
        catalog_number: Some(utf8_100.clone()),
        barcode: Some(utf8_100.clone()),
        tracks: (1..=99_u32)
            .map(|n| ritornel_contract::DiscManualTrack {
                number: n,
                title: utf8_100.clone(),
                artist: Some(utf8_100.clone()),
                composer: Some(utf8_100.clone()),
                isrc: Some(utf8_100.clone()),
            })
            .collect(),
    };
    let ranges: Vec<ritornel_contract::DiscTimeRange> = (0..16_u64)
        .map(|i| ritornel_contract::DiscTimeRange {
            position_ms: i * 1000,
            duration_ms: 500,
        })
        .collect();
    let tracks: Vec<DiscTrackDetail> = (1..=99_u32)
        .map(|n| DiscTrackDetail {
            number: n,
            is_data: false,
            duration_ms: 180_000,
            read_duration_ms: 180_000,
            pregap_duration_ms: 0,
            state: ritornel_contract::DiscTrackState::Uncertain,
            pre_emphasis: false,
            pre_emphasis_source: ritornel_contract::DiscFlagSource::None,
            copy_permitted: false,
            four_channel: false,
            hdcd: false,
            isrc: Some("USRC17607839".into()),
            accurate_rip_v1: None,
            accurate_rip_v2: None,
            accurate_rip_total: 0,
            accurate_rip_shift: None,
            ctdb: 0,
            ctdb_total: 0,
            test_copy_verified: None,
            test_copy_inconclusive: false,
            reread_sectors: 4,
            voted_sectors: 2,
            repaired_samples: 0,
            missing_edge_samples: 0,
            damaged_duration_ms: 8000,
            suspicious_ranges: ranges.clone(),
            suspicious_ranges_total: 16,
        })
        .collect();
    let detail = DiscDriveDetail {
        summary: None,
        profile: None,
        effective_options: DiscEffectiveOptions {
            read_offset: 0,
            offset_source: "unknown".into(),
            rip_mode: ritornel_contract::DiscRipMode::Secure,
            output_format: ritornel_contract::DiscOutputFormat::Flac,
            flac_compression: ritornel_contract::DiscFlacCompression::Best,
            gap_mode: ritornel_contract::DiscGapMode::Append,
            c2_mode: ritornel_contract::DiscC2Mode::Auto,
            defeat_cache: true,
            overread_lead_in: false,
            overread_lead_out: false,
            speed_limit: None,
            compute_replaygain: true,
            deemphasize: false,
            write_cue: true,
            write_log: true,
            strict_edges: false,
            eject_after_rip: false,
        },
        disc: Some(DiscDetail {
            media_rev: Some(1),
            disc_id: "disc-huge".into(),
            accurate_rip_id: "099-00000001-00000002-00000003".into(),
            cddb_id: "00000003".into(),
            ctdb_tocid: None,
            barcode: None,
            in_library: false,
            release_id: None,
            known_rips: 0,
            accuraterip_status: DiscLookupState::Offline,
            ctdb_status: DiscLookupState::Offline,
            metadata_status: DiscLookupState::Offline,
            has_cover: false,
            editions: Vec::new(),
            editions_total: 0,
            next_editions_cursor: None,
            selected_edition: None,
            manual_metadata: Some(manual),
            submit_url: None,
            htoa: None,
            tracks,
            destination_dir: None,
            log_available: false,
            log_blake3: None,
            last_verify_ok: None,
        }),
        workspace: None,
    };

    let raw_len = serde_json::to_vec(&detail).unwrap().len();
    assert!(
        raw_len > MAX_DISC_DETAIL_BYTES,
        "test fixture should exceed MAX_DISC_DETAIL_BYTES before shrinking ({raw_len})"
    );
    let shrunk = types::shrink_detail_to_fit(detail.clone(), MAX_DISC_DETAIL_BYTES)
        .expect("detail should shrink cleanly within MAX_DISC_DETAIL_BYTES");
    let final_len = serde_json::to_vec(&shrunk).unwrap().len();
    assert!(
        final_len <= MAX_DISC_DETAIL_BYTES,
        "shrink_detail_to_fit exceeded MAX_DISC_DETAIL_BYTES: {final_len}"
    );
    for t in &shrunk.disc.as_ref().unwrap().tracks {
        assert_eq!(
            t.suspicious_ranges_total, 16,
            "suspicious_ranges_total must stay accurate after capping"
        );
    }
    // Uncapped `selected_edition` must also shrink cleanly, and an impossible
    // limit returns `Err(Internal)` instead of returning an oversized payload.
    let mut huge_ed_detail = detail;
    huge_ed_detail.disc.as_mut().unwrap().selected_edition =
        Some("E".repeat(MAX_DISC_DETAIL_BYTES + 1024));
    let shrunk_ed = types::shrink_detail_to_fit(huge_ed_detail.clone(), MAX_DISC_DETAIL_BYTES)
        .expect("oversized selected_edition must shrink within cap");
    assert!(serde_json::to_vec(&shrunk_ed).unwrap().len() <= MAX_DISC_DETAIL_BYTES);
    assert!(
        types::shrink_detail_to_fit(huge_ed_detail, 32).is_err(),
        "impossible detail byte limit must fail explicitly rather than exceed cap"
    );

    // Also verify shrink_list_to_fit guarantees <= MAX_DISC_LIST_BYTES with huge drive names
    // while NEVER dropping attached drives, and returns Err if impossible.
    let huge_str = "D".repeat(40_000);
    let list = DiscDrives {
        boot_id: BootId::from(Id::from_bytes([0x11; 16])),
        revision: 1,
        looking: false,
        drives: (0..4)
            .map(|i| DiscDriveSummary {
                drive: format!("drive-{i}"),
                drive_key: format!("drive-{i}-0000000000000000"),
                name: huge_str.clone(),
                vendor: huge_str.clone(),
                product: huge_str.clone(),
                revision: huge_str.clone(),
                state: DiscDriveState::Ready,
                away: false,
                loaded: true,
                calibrated: false,
                problem: Some(huge_str.clone()),
                media_rev: 1,
                disc_id: Some("disc".into()),
                title: Some(huge_str.clone()),
                artist: Some(huge_str.clone()),
                edition: None,
                in_library: false,
                release_id: None,
                rip_id: None,
                active_job_id: None,
                phase: None,
                progress_percent: None,
                speed_x100: None,
                remaining_duration_ms: None,
                uncertain_tracks: 0,
                has_cover: false,
            })
            .collect(),
        recoverable_rips: Vec::new(),
        next_cursor: None,
    };
    assert!(serde_json::to_vec(&list).unwrap().len() > MAX_DISC_LIST_BYTES);
    let shrunk_list = types::shrink_list_to_fit(list.clone(), MAX_DISC_LIST_BYTES)
        .expect("list should shrink within MAX_DISC_LIST_BYTES");
    let list_len = serde_json::to_vec(&shrunk_list).unwrap().len();
    assert!(
        list_len <= MAX_DISC_LIST_BYTES,
        "shrink_list_to_fit exceeded MAX_DISC_LIST_BYTES: {list_len}"
    );
    assert_eq!(
        shrunk_list.drives.len(),
        4,
        "shrink_list_to_fit must never silently drop attached drives"
    );
    assert!(
        types::shrink_list_to_fit(list, 32).is_err(),
        "impossible list byte limit must fail explicitly rather than drop drives"
    );
}

/// Unplugging drive A (`stable_id = "dev-A"`, model X) and connecting drive B
/// (`stable_id = "dev-B"`, identical model X) before A's slot expires gives
/// B a new slot and its own `drive_key`, never inheriting A's slot or key.
#[test]
fn physical_drive_identity_conflict_prevents_slot_and_key_inheritance() {
    let mut seen = Seen::default();
    let model_x = Model {
        vendor: "Acme".into(),
        product: "ModelX".into(),
        revision: "1.0".into(),
    };
    let drive_a = FoundDrive {
        model: model_x.clone(),
        disc: Some("disk1".into()),
        serial: None,
        stable_id: Some("dev-A".into()),
    };
    let drive_b = FoundDrive {
        model: model_x.clone(),
        disc: Some("disk1".into()),
        serial: None,
        stable_id: Some("dev-B".into()),
    };

    assert_eq!(seen.places(&[drive_a]), ["drive-0"]);
    let key_a = seen.slots[0].drive_key.clone();

    // Unplug A (A's slot still lingers in `seen.slots`) and plug in B!
    assert_eq!(
        seen.places(&[drive_b]),
        ["drive-1"],
        "drive B with conflicting stable_id must receive a new slot"
    );
    let slot_b = seen.slots.iter().find(|s| s.id == "drive-1").unwrap();
    assert_ne!(
        slot_b.drive_key, key_a,
        "drive B must receive its own drive_key, never inheriting A's calibration key"
    );

    // Same conflict check when only `serial` differs on identical model X!
    let drive_c = FoundDrive {
        model: model_x.clone(),
        disc: Some("disk2".into()),
        serial: Some("SER-C".into()),
        stable_id: None,
    };
    let drive_d = FoundDrive {
        model: model_x,
        disc: Some("disk2".into()),
        serial: Some("SER-D".into()),
        stable_id: None,
    };
    let mut seen_ser = Seen::default();
    assert_eq!(seen_ser.places(&[drive_c]), ["drive-0"]);
    let key_c = seen_ser.slots[0].drive_key.clone();
    assert_eq!(
        seen_ser.places(&[drive_d]),
        ["drive-1"],
        "drive D with conflicting serial must receive a new slot"
    );
    assert_ne!(seen_ser.slots[1].drive_key, key_c);
}

/// 1. `discs.setProfile` outbox committed atomically with `command_receipt`
///    materializes on flush/next call, and an old retry cannot overwrite a
///    newer edit.
/// 2. `media_rev` advances monotonically across server restarts so a retried
///    `discs.eject` after a crash between eject and receipt cannot eject a
///    newly inserted disc.
#[test]
fn set_profile_outbox_recovery_and_monotonic_media_rev_across_restart() {
    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");
    let drive_key = drive["driveKey"].as_str().unwrap().to_owned();
    let parsed_key = DriveKey::parse(&drive_key).unwrap();

    // Execute cmd1 normally to obtain a valid profile, then simulate a crash
    // right after SQLite committed receipt + pending outbox (removing the
    // profile file and restoring the pending outbox row).
    let cmd1 = CommandId::from(Id::from_bytes([0x61; 16]));
    let p1_params = json!({
        "commandId": cmd1,
        "driveKey": drive_key,
        "readOffset": 12,
    });
    let res1 = rig.ok("discs.setProfile", p1_params.clone());
    assert_eq!(res1["profile"]["overrideReadOffset"], 12);

    let saved = rig.core.discs().load_profile(&parsed_key).unwrap();
    rig.core
        .discs()
        .store()
        .profiles()
        .delete(&parsed_key)
        .unwrap();
    assert!(rig.core.discs().load_profile(&parsed_key).is_none());

    // Re-seed pending outbox for cmd1 (as if crash happened before rename).
    let mut map = std::collections::BTreeMap::new();
    map.insert(drive_key.clone(), PendingProfileOp::Save(Box::new(saved)));
    let raw_pending = serde_json::to_string(&map).unwrap();
    rig.core
        .with_stores(|stores| {
            stores
                .server()
                .update_server_setting(PROFILE_PENDING_SETTING, move |_| Ok(Some(raw_pending)))
                .unwrap();
            // Flush on restart materializes cmd1 BEFORE cmd2 runs.
            flush_pending_profiles(&rig.core.discs().store().profiles(), stores.server()).unwrap();
        })
        .unwrap();
    assert_eq!(
        rig.core
            .discs()
            .load_profile(&parsed_key)
            .unwrap()
            .overrides
            .read_offset,
        Some(12)
    );

    // Newer cmd2 updates offset to 48.
    let cmd2 = CommandId::from(Id::from_bytes([0x62; 16]));
    let res2 = rig.ok(
        "discs.setProfile",
        json!({
            "commandId": cmd2,
            "driveKey": drive_key,
            "readOffset": 48,
        }),
    );
    assert_eq!(res2["profile"]["overrideReadOffset"], 48);

    // Retrying old cmd1 returns its cached receipt and NEVER overwrites cmd2!
    let replay1 = rig.ok("discs.setProfile", p1_params);
    assert_eq!(replay1["profile"]["overrideReadOffset"], 12);
    assert_eq!(
        rig.core
            .discs()
            .load_profile(&parsed_key)
            .unwrap()
            .overrides
            .read_offset,
        Some(48),
        "stale cmd1 replay must never overwrite newer cmd2 profile"
    );

    // Monotonic media_rev across restarts: boot 2 starts strictly above boot 1.
    let boot1_rev = drive["mediaRev"].as_u64().unwrap();
    let data_dir = rig.core.discs().store().root().parent().unwrap();
    let boot2_discs =
        Discs::new(DiscsRun::default(), data_dir, Id::from_bytes([0x63; 16])).unwrap();
    let boot2_base = lock(boot2_discs.state()).next_media_rev;
    assert!(
        boot2_base > boot1_rev,
        "restart media_rev_base ({boot2_base}) must exceed prior boot media_rev ({boot1_rev})"
    );
}

/// Start a held rip with `manualMetadata`, cancel a `keep(edition)` before
/// publish, then run `retry` -> retry honors the selected `edition` and
/// never resurrects the superseded manual metadata.
#[test]
fn canceled_keep_edition_override_is_honored_on_retry_without_resurrecting_manual_tags() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();

    let ed_2 = ritornel_rip::album::Album {
        release_id: "ed-2".into(),
        title: "Edition Two Album".into(),
        artist: ritornel_rip::album::Credit::single("Edition Two Artist"),
        disc: 1,
        discs: 1,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("Ed2 Song {n}"),
                artist: ritornel_rip::album::Credit::single("Edition Two Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    rig.core.discs().with(&drive_id, |slot| {
        if let Some(d) = &mut slot.disc {
            d.albums = vec![ed_2];
            d.edition = None;
            d.chosen = false;
        }
    });

    // Initial rip with manualMetadata -> lands in Held.
    let manual = json!({
        "title": "Superseded Manual Album",
        "artist": "Superseded Manual Artist",
        "tracks": [
            { "number": 1, "title": "Old Manual 1" },
            { "number": 2, "title": "Old Manual 2" },
            { "number": 3, "title": "Old Manual 3" }
        ]
    });
    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "manualMetadata": manual,
            "offline": true,
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let held = rig.once_state("held");

    // Start `keep(edition: "ed-2")` and cancel it right before publish!
    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let hook_entered = Arc::clone(&entered);
    let hook_release = Arc::clone(&release);
    rig.core.discs().set_before_publish_hook(move |_job_id| {
        hook_entered.wait();
        hook_release.wait();
    });
    let kept = rig.ok(
        "discs.keep",
        json!({
            "ripId": rip_id,
            "expectedState": "held",
            "edition": "ed-2",
        }),
    );
    let keep_job_id = kept["jobId"].as_str().unwrap().to_owned();
    entered.wait();
    rig.ok("jobs.cancel", json!({ "jobId": keep_job_id }));
    release.wait();
    assert_eq!(rig.wait_job(&keep_job_id)["state"], "canceled");

    // Retry (simulated drive serves clean audio on second open): must honor
    // "ed-2", publish Edition Two Album, and NEVER resurrect manual tags!
    let retried = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": held["mediaRev"],
            "discId": held["discId"],
            "ripId": rip_id,
            "offline": true,
        }),
    );
    let retry_job = rig.wait_job(retried["jobId"].as_str().unwrap());
    assert_eq!(retry_job["state"], "succeeded", "{retry_job}");
    let detail = rig.ok("discs.get", json!({ "ripId": rip_id }));
    assert_eq!(
        detail["disc"]["selectedEdition"], "ed-2",
        "retry must preserve edition selected by canceled keep: {detail}"
    );
    assert!(
        detail["disc"].get("manualMetadata").is_none(),
        "retry resurrected superseded manualMetadata: {detail}"
    );

    let albums = rig.albums();
    assert!(!albums.is_empty());
    let published = albums[0].to_string_lossy();
    assert!(
        published.contains("Edition Two Album"),
        "expected published folder for Edition Two Album, got: {published}"
    );
    assert!(
        !published.contains("Superseded Manual"),
        "retry resurrected superseded manualMetadata into published path: {published}"
    );
}

/// Persisting a PNG cover on a canceled `keep` preserves `"image/png"`
/// MIME on the subsequent `keep` (no MIME mismatch error), and staging a
/// new cover before swapping `published_report.json` never corrupts the
/// previously committed report+cover pair.
#[test]
fn png_cover_mime_persists_across_canceled_keep_and_atomic_cover_report_swap() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();

    let png_bytes = tiny_png_bytes();
    let small = types::small_cover_jpeg(&png_bytes).unwrap();
    let ed_a = ritornel_rip::album::Album {
        release_id: "ed-png".into(),
        title: "PNG Cover Album".into(),
        artist: ritornel_rip::album::Credit::single("PNG Cover Artist"),
        disc: 1,
        discs: 1,
        has_cover: true,
        songs: (1..=3)
            .map(|n| ritornel_rip::album::Song {
                title: format!("PNG Song {n}"),
                artist: ritornel_rip::album::Credit::single("PNG Cover Artist"),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    rig.core.discs().with(&drive_id, |slot| {
        if let Some(d) = &mut slot.disc {
            d.albums = vec![ed_a];
            d.edition = Some("ed-png".into());
            d.covers.insert(
                "ed-png".into(),
                (
                    ritornel_rip::lookup::Cover {
                        bytes: png_bytes.clone(),
                        mime: "image/png".into(),
                    },
                    small,
                ),
            );
        }
    });

    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "edition": "ed-png",
            "offline": true,
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let _ = rig.once_state("held");

    // Cancel first `keep` right before publish (after PNG cover was persisted
    // via `published_report.json` + content-addressed `published_cover_*.bin`).
    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let hook_entered = Arc::clone(&entered);
    let hook_release = Arc::clone(&release);
    rig.core.discs().set_before_publish_hook(move |_job_id| {
        hook_entered.wait();
        hook_release.wait();
    });
    let k1 = rig.ok(
        "discs.keep",
        json!({ "ripId": rip_id, "expectedState": "held", "edition": "ed-png" }),
    );
    let k1_job_id = k1["jobId"].as_str().unwrap().to_owned();
    entered.wait();
    rig.ok("jobs.cancel", json!({ "jobId": k1_job_id }));
    release.wait();
    assert_eq!(rig.wait_job(&k1_job_id)["state"], "canceled");

    // Simulate a crash after staging a different cover without committing a
    // new `published_report.json`: the committed report still references its
    // own hash and MIME intact!
    let ws = rig.core.discs().store().workspaces();
    let orphan_file = ws
        .stage_published_cover(&rip_id, b"other-uncommitted-bytes")
        .unwrap();
    let committed_report: types::StoredRipReport =
        serde_json::from_slice(&ws.load_published_report(&rip_id).unwrap().unwrap()).unwrap();
    assert_eq!(
        committed_report.published_cover_mime.as_deref(),
        Some("image/png")
    );
    assert_ne!(
        committed_report.published_cover_file.as_deref(),
        Some(orphan_file.as_str())
    );

    // Second `keep` reloads the PNG cover with exact `"image/png"` MIME and
    // succeeds cleanly with `cover.png` written!
    let k2 = rig.ok(
        "discs.keep",
        json!({ "ripId": rip_id, "expectedState": "held" }),
    );
    let k2_job = rig.wait_job(k2["jobId"].as_str().unwrap());
    assert_eq!(
        k2_job["state"], "succeeded",
        "second keep with persisted PNG cover failed: {k2_job}"
    );
    let albums = rig.albums();
    assert!(!albums.is_empty());
    assert!(
        albums[0].join("cover.png").is_file(),
        "PNG cover must be preserved as cover.png, not rejected as JPEG mismatch"
    );
}

/// Evicting `drive-0` after absence (> 45s) and plugging in a replacement drive
/// that reuses `drive-0` yields a strictly higher `media_rev` and rejects stale
/// `discs.eject` calls.
#[test]
fn same_boot_monotonic_media_rev_across_slot_eviction_and_replacement() {
    #[derive(Debug)]
    struct ReplaceableDriveHost {
        phase: std::sync::atomic::AtomicU8,
    }
    impl Host for ReplaceableDriveHost {
        fn drives(&self, _busy: &[String]) -> Vec<FoundDrive> {
            match self.phase.load(Ordering::Acquire) {
                0 => vec![FoundDrive {
                    model: Model {
                        vendor: "Acme".into(),
                        product: "FirstDrive".into(),
                        revision: "1".into(),
                    },
                    disc: Some("diskA".into()),
                    serial: Some("SER-A".into()),
                    stable_id: Some("drv-A".into()),
                }],
                1 => Vec::new(),
                _ => vec![FoundDrive {
                    model: Model {
                        vendor: "Beta".into(),
                        product: "SecondDrive".into(),
                        revision: "1".into(),
                    },
                    disc: Some("diskB".into()),
                    serial: Some("SER-B".into()),
                    stable_id: Some("drv-B".into()),
                }],
            }
        }
        fn toc(&self, _disc: &str) -> Result<DiscToc, Fault> {
            ritornel_rip::sim::table(&TOC).ok_or(Fault::Unreadable)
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
            Err(Fault::Gone)
        }
        fn eject(&self, _disc: &str) -> Result<(), Fault> {
            Ok(())
        }
    }

    let host = Arc::new(ReplaceableDriveHost {
        phase: std::sync::atomic::AtomicU8::new(0),
    });
    let rig = Rig::with_services(&[], |services| {
        services.discs.image = None;
        services.discs.host = Some(Arc::clone(&host) as Arc<dyn Host>);
    });

    let first = rig.once_state("ready");
    assert_eq!(first["drive"], "drive-0");
    let first_rev = first["mediaRev"].as_u64().unwrap();
    assert_eq!(first_rev, 1);

    // Unplug first drive and age its `seen` timestamp past `DRIVE_GONE` (45s).
    host.phase.store(1, Ordering::Release);
    {
        let mut seen = lock(rig.core.discs().state());
        seen.slots[0].seen = Instant::now() - Duration::from_secs(60);
        seen.looked = None;
    }
    let deadline = Instant::now() + WAIT;
    loop {
        let listed = rig.ok("discs.list", json!({}));
        if listed["drives"].as_array().unwrap().is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "drive-0 was never evicted");
        std::thread::sleep(Duration::from_millis(20)); // sleep: wait for slot eviction
    }

    // Plug in a second drive reusing `drive-0`: media_rev MUST be > first_rev.
    host.phase.store(2, Ordering::Release);
    lock(rig.core.discs().state()).looked = None;
    let second = rig.once_state("ready");
    assert_eq!(second["drive"], "drive-0");
    let second_rev = second["mediaRev"].as_u64().unwrap();
    assert!(
        second_rev > first_rev,
        "replacement reusing drive-0 must get higher media_rev ({second_rev} <= {first_rev})"
    );

    // Stale eject targeting first_rev is rejected with Conflict.
    let err = rig
        .call(
            "discs.eject",
            json!({ "drive": "drive-0", "mediaRev": first_rev }),
        )
        .unwrap_err();
    assert_eq!(err["code"], "conflict");
}

/// Canceling a queued `discs.keep` or queued `discs.rip` (retry) on an attached
/// `Held` drive BEFORE a worker claims it restores the slot to `Held`, not `Ready`.
#[test]
fn cancelled_unclaimed_restores_held_state_for_queued_keep_and_retry() {
    let files = Scratch::new();
    let audio = files.path().join("disc.pcm");
    let samples: Vec<u8> = (0..603 * 588_u32)
        .flat_map(|n| (n.wrapping_mul(0x9E37_79B1) & 0x0FFF_0FFF).to_le_bytes())
        .collect();
    std::fs::write(&audio, samples).unwrap();
    let rips = files.path().join("rips");
    let boot_id = Id::from_bytes([0xb7; 16]);
    let services = CoreServices {
        boot_id: Some(boot_id),
        discs: DiscsRun {
            folder: Some(rips.clone()),
            image: Some(Image {
                audio,
                toc: TOC.to_vec(),
                damage: vec!["dead:250-260".into()],
            }),
            host: None,
        },
        ..offline_services()
    };
    let (core, _scratch) = core_with(services);
    let session = core.open_session(SessionGrant::OWNER).unwrap();

    // Start a worker only long enough to produce a real Held rip, then stop it
    // so subsequent queued jobs stay unclaimed until `jobs.cancel` runs.
    let worker = Worker::start(Arc::clone(&core), boot_id, Default::default()).unwrap();
    let mut cmd_seq = 1_u8;
    let mut call = |method: &str, mut params: Value| -> Result<Value, Value> {
        let is_query = matches!(method, "discs.list" | "discs.get" | "jobs.get");
        if !is_query && params.get("commandId").is_none() {
            cmd_seq = cmd_seq.wrapping_add(1).max(1);
            params["commandId"] = json!(CommandId::from(Id::from_bytes([cmd_seq; 16])));
        }
        let req = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(resp)) = core.dispatch(&session, req) else {
            panic!("expected response");
        };
        resp.outcome
            .map_err(|e| json!({ "code": e.data.code, "message": e.message }))
    };
    call(
        "server.hello",
        json!({
            "name": "test",
            "kind": "cli",
            "version": "1.2.3",
            "contractVersion": ritornel_contract::CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        }),
    )
    .unwrap();
    call("library.create", json!({})).unwrap();

    let drive = loop {
        let listed = call("discs.list", json!({})).unwrap();
        if let Some(d) = listed["drives"].as_array().and_then(|a| a.first())
            && d["state"] == "ready"
        {
            break d.clone();
        }
        std::thread::sleep(Duration::from_millis(20)); // sleep: poll discovery
    };
    let started = call(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
        }),
    )
    .unwrap();
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    let job_id = started["jobId"].as_str().unwrap().to_owned();
    loop {
        let j = call("jobs.get", json!({ "jobId": job_id })).unwrap();
        if j["job"]["state"] == "succeeded" {
            break;
        }
        std::thread::sleep(Duration::from_millis(20)); // sleep: wait for held rip
    }
    let held = call("discs.get", json!({ "drive": drive["drive"] })).unwrap();
    assert_eq!(held["summary"]["state"], "held");

    // Stop the worker so subsequent Keep & Retry jobs remain queued & unclaimed.
    worker.stop();

    // 1. Queued Keep canceled before claim -> slot returns to Held (not Ready).
    let keep = call(
        "discs.keep",
        json!({ "ripId": rip_id, "expectedState": "held" }),
    )
    .unwrap();
    let keep_job_id = keep["jobId"].as_str().unwrap().to_owned();
    assert_eq!(
        call("discs.get", json!({ "drive": drive["drive"] })).unwrap()["summary"]["state"],
        "adding"
    );
    call("jobs.cancel", json!({ "jobId": keep_job_id })).unwrap();
    assert_eq!(
        call("discs.get", json!({ "drive": drive["drive"] })).unwrap()["summary"]["state"],
        "held",
        "canceled unclaimed Keep must restore slot to Held, not Ready"
    );

    // 2. Queued Retry canceled before claim -> slot returns to Held (not Ready).
    let retry = call(
        "discs.rip",
        json!({
            "drive": drive["drive"],
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "ripId": rip_id,
            "offline": true,
        }),
    )
    .unwrap();
    let retry_job_id = retry["jobId"].as_str().unwrap().to_owned();
    assert_eq!(
        call("discs.get", json!({ "drive": drive["drive"] })).unwrap()["summary"]["state"],
        "ripping"
    );
    call("jobs.cancel", json!({ "jobId": retry_job_id })).unwrap();
    assert_eq!(
        call("discs.get", json!({ "drive": drive["drive"] })).unwrap()["summary"]["state"],
        "held",
        "canceled unclaimed Retry must restore slot to Held, not Ready"
    );
}

/// `discs.calibrate` and `discs.lookup` on a `Held` drive return `Conflict`
/// and never hide or clobber the held rip.
#[test]
fn calibrate_and_lookup_refused_on_held_drive_without_hiding_rip() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();
    let media_rev = drive["mediaRev"].as_u64().unwrap();

    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": media_rev,
            "discId": drive["discId"],
            "offline": true,
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );
    let _ = rig.once_state("held");

    let cal_err = rig
        .call(
            "discs.calibrate",
            json!({
                "drive": drive_id,
                "mediaRev": media_rev,
                "checks": ["cache"],
            }),
        )
        .unwrap_err();
    assert_eq!(cal_err["code"], "conflict");

    let lookup_err = rig
        .call(
            "discs.lookup",
            json!({
                "drive": drive_id,
                "mediaRev": media_rev,
                "action": "identify",
            }),
        )
        .unwrap_err();
    assert_eq!(lookup_err["code"], "conflict");

    let detail = rig.detail_drive(&drive_id);
    assert_eq!(detail["summary"]["state"], "held");
    assert_eq!(detail["summary"]["ripId"], rip_id);
}

/// Mixed-Mode TOC (Data track 1, Audio tracks 2–3) matches `manualMetadata`
/// tracks by physical track number so `songs[0]` gets track 2 and `songs[1]`
/// gets track 3.
#[test]
fn mixed_mode_manual_to_album_matches_physical_track_numbers() {
    use ritornel_contract::DiscManualTrack;
    use ritornel_rip::toc::Entry;

    let toc = DiscToc::checked(
        vec![
            Entry {
                number: 1,
                start: 0,
                data: true,
                pre_emphasis: false,
            },
            Entry {
                number: 2,
                start: 200,
                data: false,
                pre_emphasis: false,
            },
            Entry {
                number: 3,
                start: 400,
                data: false,
                pre_emphasis: false,
            },
        ],
        600,
    )
    .unwrap();
    let manual = DiscManualMetadata {
        title: "Mixed-Mode CD".into(),
        artist: "Hybrid Artist".into(),
        date: None,
        disc_number: None,
        disc_total: None,
        disc_subtitle: None,
        genre: None,
        label: None,
        catalog_number: None,
        barcode: None,
        tracks: vec![
            DiscManualTrack {
                number: 2,
                title: "First Audio Track".into(),
                artist: None,
                composer: None,
                isrc: None,
            },
            DiscManualTrack {
                number: 3,
                title: "Second Audio Track".into(),
                artist: None,
                composer: None,
                isrc: None,
            },
        ],
    };

    let album = types::manual_to_album(&manual, &toc);
    assert_eq!(album.songs.len(), 2);
    assert_eq!(album.songs[0].title, "First Audio Track");
    assert_eq!(album.songs[1].title, "Second Audio Track");
}

/// Pre-flight `discs.rip` rejects unpublishable partial Prepend selections and
/// Mixed-Mode SingleFile FLAC before spawning a job.
#[test]
fn preflight_rejects_unpublishable_partial_prepend_and_mixed_mode_single_file_flac() {
    use ritornel_rip::toc::Entry;

    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();
    let media_rev = drive["mediaRev"].as_u64().unwrap();
    let disc_id = drive["discId"].as_str().unwrap().to_owned();

    // 1. Partial Prepend with non-contiguous tracks [1, 3] or [2, 3] rejected.
    for bad_tracks in [vec![1, 3], vec![2, 3]] {
        let err = rig
            .call(
                "discs.rip",
                json!({
                    "drive": drive_id,
                    "mediaRev": media_rev,
                    "discId": disc_id,
                    "gapMode": "prepend",
                    "tracks": bad_tracks,
                    "offline": true,
                }),
            )
            .unwrap_err();
        assert_eq!(err["code"], "invalid", "{err}");
        assert_eq!(err["details"]["field"], "tracks", "{err}");
    }

    // 2. Mixed-Mode (leading Data track 1) SingleFile FLAC rejected.
    let mixed_toc = DiscToc::checked(
        vec![
            Entry {
                number: 1,
                start: 0,
                data: true,
                pre_emphasis: false,
            },
            Entry {
                number: 2,
                start: 200,
                data: false,
                pre_emphasis: false,
            },
            Entry {
                number: 3,
                start: 400,
                data: false,
                pre_emphasis: false,
            },
        ],
        600,
    )
    .unwrap();
    let mixed_disc_id = mixed_toc.musicbrainz().unwrap();
    let mixed_rev = {
        let mut seen = lock(rig.core.discs().state());
        seen.load_slot(0, mixed_toc, false)
    };
    let err = rig
        .call(
            "discs.rip",
            json!({
                "drive": drive_id,
                "mediaRev": mixed_rev,
                "discId": mixed_disc_id,
                "gapMode": "single_file",
                "outputFormat": "flac",
                "offline": true,
            }),
        )
        .unwrap_err();
    assert_eq!(err["code"], "invalid", "{err}");
    assert_eq!(err["details"]["field"], "gapMode", "{err}");
}

/// Verifying a detached `SavedUnimported` rip offline persists `lastVerifyOk`
/// into `published_report.json` so `discs.get({ ripId })` returns it immediately.
#[test]
fn detached_saved_unimported_verify_persists_last_verify_ok() {
    let rig = Rig::new(&[]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();

    // Cancel during import so the published album lands in SavedUnimported.
    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let hook_entered = Arc::clone(&entered);
    let hook_release = Arc::clone(&release);
    rig.core.discs().set_before_import_hook(move |_job_id| {
        hook_entered.wait();
        hook_release.wait();
    });
    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "manualMetadata": {
                "title": "Detached Verify Album",
                "artist": "Detached Artist",
                "tracks": [
                    { "number": 1, "title": "One" },
                    { "number": 2, "title": "Two" },
                    { "number": 3, "title": "Three" }
                ]
            }
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    let job_id = started["jobId"].as_str().unwrap().to_owned();
    entered.wait();
    rig.ok("jobs.cancel", json!({ "jobId": job_id }));
    release.wait();
    assert_eq!(rig.wait_job(&job_id)["state"], "failed");

    // Detach the rip from the live slot so `discs.get({ ripId })` reads from workspace.
    rig.core.discs().with(&drive_id, |slot| {
        slot.rip_id = None;
        slot.state = DiscDriveState::Ready;
    });
    let before = rig.ok("discs.get", json!({ "ripId": rip_id }));
    assert!(before.get("summary").is_none());
    assert_eq!(before["workspace"]["state"], "saved_unimported");
    assert!(before["disc"].get("lastVerifyOk").is_none());

    let verify = rig.ok("discs.verify", json!({ "ripId": rip_id, "offline": true }));
    let vjob = rig.wait_job(verify["jobId"].as_str().unwrap());
    assert_eq!(vjob["state"], "succeeded", "{vjob}");

    let after = rig.ok("discs.get", json!({ "ripId": rip_id }));
    assert_eq!(
        after["disc"]["lastVerifyOk"], true,
        "detached SavedUnimported rip must return lastVerifyOk after offline verify: {after}"
    );
}

/// Leaving a generation-1 `published_report.json` alongside a generation-2
/// manifest causes readers to ignore the stale generation-1 report.
#[test]
fn stale_generation_published_report_is_ignored() {
    let rig = Rig::new(&["dead:250-260"]);
    let drive = rig.once_state("ready");
    let drive_id = drive["drive"].as_str().unwrap().to_owned();

    let started = rig.ok(
        "discs.rip",
        json!({
            "drive": drive_id,
            "mediaRev": drive["mediaRev"],
            "discId": drive["discId"],
            "offline": true,
            "manualMetadata": {
                "title": "Gen1 Album",
                "artist": "Gen1 Artist",
                "tracks": [
                    { "number": 1, "title": "One" },
                    { "number": 2, "title": "Two" },
                    { "number": 3, "title": "Three" }
                ]
            }
        }),
    );
    let rip_id = started["ripId"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.wait_job(started["jobId"].as_str().unwrap())["state"],
        "succeeded"
    );

    let ws = rig.core.discs().store().workspaces();
    let gen2_report = types::StoredRipReport {
        title: Some("Gen2 Album".into()),
        artist: Some("Gen2 Artist".into()),
        generation: Some(2),
        ..types::StoredRipReport::default()
    };
    let loaded = ws.load_active_generation_files(&rip_id).unwrap();
    let files = ws
        .stage_generation(&rip_id, 2)
        .unwrap()
        .write(loaded.spool, &loaded.evidence, &gen2_report, None)
        .unwrap();
    ws.commit_generation(&rip_id, files, WorkspaceState::Held, "2026-12-26T00:00:00Z")
        .unwrap();

    // Simulate a crash leaving a stale gen-1 `published_report.json` beside gen-2 manifest.
    let stale_gen1 = types::StoredRipReport {
        title: Some("Stale Gen1 Override".into()),
        artist: Some("Stale Artist".into()),
        generation: Some(1),
        ..types::StoredRipReport::default()
    };
    ws.commit_published_report(&rip_id, &stale_gen1, None)
        .unwrap();

    let report = rig.core.discs().load_workspace_report(&rip_id).unwrap();
    assert_eq!(
        report.title.as_deref(),
        Some("Gen2 Album"),
        "stale gen-1 published_report.json must be ignored when active generation is 2"
    );
    assert_eq!(report.generation, Some(2));
}
