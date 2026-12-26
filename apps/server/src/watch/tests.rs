//! Watching, with the events handed in and the clock set: what each kind
//! of change becomes, when a rescan goes, and what it never does. The scans
//! the watcher queues are run here, one at a time, as the worker would.

use ritornel_contract::{CommandId, SourceId};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use ritornel_contract::{
    AutoTrigger, CONTRACT_VERSION, Frame, Id, ListParams, Request, RequestId, ScanSummary,
    WatchState, WatchedKind,
};
use ritornel_engine::{JobState, OsEntropy, ScanSettings, ServerStore, scan_summary};
use serde_json::{Value, json};

use super::{
    Backend, Folder, Now, SIGNALS, Signal, Signals, Watch, WatchRun, heard, receive, tick,
};
use crate::data_dir::DataDir;
use crate::dispatch::{Core, OpenedStores};
use crate::session::{Session, SessionGrant};
use crate::testing::{PNG, Scratch, SetClock};

/// 2025-11-16 12:00 UTC.
const T0: i64 = 1_763_294_400_000;
const SECOND: i64 = 1_000;
const HOUR: i64 = 60 * 60 * SECOND;

/// The ID `a.flac` gives its artist.
const MOSS_ARCADE: &str = "12121212-3434-4565-8787-909090909090";

/// Folders a test's watcher was asked to watch. One it refuses has no
/// events, as a network share may not.
#[derive(Debug, Default)]
struct Fake {
    watched: Vec<PathBuf>,
    refuse: bool,
    /// Why it refuses, when not the default.
    refused_with: Option<String>,
    /// Every watch asked for, kept or not.
    asked: usize,
}

#[derive(Debug, Clone, Default)]
struct Shared(Arc<Mutex<Fake>>);

impl Backend for Shared {
    fn watch(&mut self, path: &Path) -> Result<(), String> {
        let mut fake = self.0.lock().unwrap();
        fake.asked += 1;
        if fake.refuse {
            let why = fake
                .refused_with
                .as_deref()
                .unwrap_or("no events for this folder");
            return Err(why.to_owned());
        }
        // The system keeps one watch for a path, as `notify` does.
        assert!(
            !fake.watched.iter().any(|watched| watched == path),
            "{path:?} is watched twice"
        );
        fake.watched.push(path.to_owned());
        Ok(())
    }

    fn unwatch(&mut self, path: &Path) {
        self.0
            .lock()
            .unwrap()
            .watched
            .retain(|watched| watched != path);
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/audio")
        .join(name)
}

/// A hub with a music root, scanned, and a watcher whose events the test
/// hands in.
struct Rig {
    core: Arc<Core>,
    clock: Arc<SetClock>,
    /// How far the monotonic clock is ahead of the wall clock: the wall
    /// clock set back leaves it where it was.
    set_back_ms: i64,
    scratch: Scratch,
    session: Arc<Session>,
    watch: Watch,
    fake: Shared,
    source: Id,
    keys: u8,
    /// Each file put gets a time of its own, so a scan never takes a
    /// replaced file for the one it replaced.
    mtimes: u64,
}

impl Rig {
    fn new() -> Self {
        Self::with(false)
    }

    fn before_library() -> Self {
        let clock = Arc::new(SetClock::at(T0));
        let scratch = Scratch::new();
        let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
        let store = ServerStore::open_in_memory(clock.clone(), Arc::new(OsEntropy)).unwrap();
        let (identity, issued) = store.ensure_identity("desk").unwrap();
        let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
        let run = WatchRun {
            injected: true,
            ..WatchRun::on()
        };
        let core = Core::new(
            OpenedStores::new(store, None),
            &identity,
            &dir,
            verifier,
            clock.clone(),
            Arc::new(OsEntropy),
            crate::dispatch::CoreServices {
                watch: Some(crate::watch::Watching::new(run.clone())),
                ..Default::default()
            },
        )
        .unwrap();
        let session = core.open_session(SessionGrant::OWNER).unwrap();
        let fake = Shared::default();
        let rig = Self {
            watch: Watch::new(Box::new(fake.clone()), &run),
            core,
            clock,
            set_back_ms: 0,
            scratch,
            session,
            fake,
            source: Id::from_bytes([0; 16]),
            keys: 0,
            mtimes: 0,
        };
        let hello = json!({
            "name": "test",
            "kind": "cli",
            "version": "1",
            "contractVersion": CONTRACT_VERSION,
            "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
        });
        rig.call("server.hello", hello);
        rig
    }

    fn with(refuse: bool) -> Self {
        let mut rig = Self::before_library();
        rig.fake.0.lock().unwrap().refuse = refuse;
        let key = rig.key();
        rig.call("library.create", key);
        rig.put("Tin Weather/01.flac", "a.flac");
        rig.put("Tin Weather/02.flac", "g1.flac");
        let mut add = rig.key();
        add["name"] = json!("music");
        add["path"] = json!(rig.music().to_str().unwrap());
        rig.source = serde_json::from_value::<SourceId>(
            rig.call("sources.add", add)["source"]["sourceId"].clone(),
        )
        .unwrap()
        .into();
        let mut scan = rig.key();
        scan["sourceId"] = json!(SourceId::from(rig.source));
        rig.call("library.scan", scan);
        rig.run_jobs();
        // The hub starts: its root was scanned a moment ago.
        rig.look();
        rig
    }

    fn call(&self, method: &str, params: Value) -> Value {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = self.core.dispatch(&self.session, request) else {
            panic!("a request gets a response");
        };
        response
            .outcome
            .unwrap_or_else(|error| panic!("{method}: {error:?}"))
    }

    fn key(&mut self) -> Value {
        self.keys += 1;
        json!({ "commandId": CommandId::from(Id::from_bytes([self.keys; 16])) })
    }

    fn toggle_watching(&mut self, on: bool) -> ritornel_contract::WatchStatus {
        let mut params = self.key();
        params["on"] = json!(on);
        serde_json::from_value(self.call("sources.setWatching", params)["watch"].take()).unwrap()
    }

    fn watch_music_pictures(&mut self) {
        std::fs::write(
            self.music().join("index.json"),
            r#"{"format": 1, "artists": []}"#,
        )
        .unwrap();
        let mut import = self.key();
        import["name"] = json!("music");
        import["path"] = json!(self.music().to_str().unwrap());
        self.call("images.import", import);
    }

    fn music(&self) -> PathBuf {
        self.scratch.path().join("music")
    }

    /// Puts a copy of a fixture under the music root.
    fn put(&mut self, path: &str, fixture_name: &str) {
        let to = self.music().join(path);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(&to, std::fs::read(fixture(fixture_name)).unwrap()).unwrap();
        self.mtimes += 1;
        let file = std::fs::File::options().write(true).open(&to).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + self.mtimes))
            .unwrap();
    }

    /// Moves both clocks on to the wall clock's `now_ms`.
    fn at(&self, now_ms: i64) {
        self.clock.set(now_ms);
    }

    /// Sets the wall clock back by `by_ms`, as a person or the network
    /// may: the monotonic clock does not move.
    fn set_back(&mut self, by_ms: i64) {
        self.set_back_ms += by_ms;
        self.clock.set(self.now().wall_ms - by_ms);
    }

    fn now(&self) -> Now {
        let wall_ms = ritornel_engine::Clock::now_ms(&*self.clock);
        Now {
            wall_ms,
            mono_ms: wall_ms + self.set_back_ms,
        }
    }

    /// The system says these paths changed, now. It returns whether the
    /// folders are to be looked at again.
    fn changed(&mut self, paths: &[PathBuf]) -> bool {
        let now = self.now();
        self.watch.signal(Signal::Changed(paths.to_vec()), now)
    }

    /// A look by the watching thread: the folders, then what is due. The
    /// imports it asks for are run, as the importer would, and taken in.
    fn look(&mut self) {
        self.look_only();
        self.import();
    }

    /// A look whose imports are only asked for: they are left running.
    fn look_only(&mut self) {
        let now = self.now();
        self.watch
            .refresh(self.core.watched_folders().unwrap(), now);
        tick(&self.core, &mut self.watch, now);
        // What the thread shows the status.
        self.core.watching().unwrap().show(None, self.watch.shown());
    }

    /// Runs the imports asked for, as the importer would, and tells the
    /// watcher they ended. It returns how many there were.
    fn import(&mut self) -> usize {
        let asked = self.watch.take_imports();
        for (id, folder, trigger) in &asked {
            let run = self.core.auto_import(folder, trigger.clone());
            self.watch.imported(&folder.key(), *id, Some(run));
        }
        self.core.watching().unwrap().show(None, self.watch.shown());
        asked.len()
    }

    fn jobs(&self) -> Vec<ritornel_engine::Job> {
        let mut jobs = self
            .core
            .with_stores(|stores| stores.server().jobs(100).unwrap())
            .unwrap();
        jobs.reverse();
        jobs
    }

    /// Runs every queued job to its end, as the worker would.
    fn run_jobs(&self) {
        let boot = Id::from_bytes([0xb0; 16]);
        self.core
            .with_library(|server, library| {
                while let Some(job) = server.claim_job(boot).unwrap() {
                    let row = job.id;
                    let (state, failure) = match ritornel_engine::run_scan(
                        job,
                        server,
                        library,
                        ScanSettings::default(),
                    ) {
                        Ok(_) => (JobState::Succeeded, None),
                        Err(failed) => (JobState::Failed, Some(failed.to_string())),
                    };
                    server.finish_job(row, state, failure).unwrap();
                }
            })
            .unwrap();
    }

    /// What the last job's scan found.
    fn last_scan(&self) -> ScanSummary {
        scan_summary(self.jobs().last().unwrap()).unwrap()
    }

    fn stats(&self) -> Value {
        self.call("library.stats", json!({}))
    }

    /// The tracks of the files under `path`, by title, with the track each
    /// is.
    fn tracks(&self, path: &Path) -> Vec<(String, String)> {
        let found = self.call("sources.items", json!({ "path": path.to_str().unwrap() }));
        found["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|track| {
                (
                    track["title"].as_str().unwrap().to_owned(),
                    track["trackId"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// Claims the queued scan, as the worker does before it walks.
    fn claim(&self, boot: Id) -> ritornel_engine::Job {
        let job = self
            .core
            .with_stores(|stores| stores.server().claim_job(boot).unwrap().unwrap())
            .unwrap();
        self.core
            .watching()
            .unwrap()
            .scan_claimed(job.public_id, self.now().mono_ms);
        job
    }

    fn status(&self) -> Value {
        self.call("server.status", json!({}))["watch"].clone()
    }
}

#[test]
fn backward_clock_step_triggers_one_picture_import() {
    let mut rig = Rig::new();
    rig.watch_music_pictures();
    rig.look();
    rig.at(T0 + 10 * SECOND);
    rig.look_only();
    assert_eq!(rig.import(), 1);

    rig.set_back(HOUR);
    rig.look_only();
    assert_eq!(rig.import(), 1, "the previous import started in the future");
    rig.look_only();
    assert_eq!(rig.import(), 0, "the new import is still fresh");
}

#[test]
fn backward_clock_step_triggers_one_timer_rescan() {
    let mut rig = Rig::new();
    rig.at(T0 + 10 * SECOND);
    rig.set_back(HOUR);
    rig.look();
    assert_eq!(rig.jobs().len(), 2, "the previous scan ended in the future");
    rig.run_jobs();
    rig.look();
    assert_eq!(rig.jobs().len(), 2, "the new scan is still fresh");
}

#[test]
fn a_clock_set_back_while_changes_settle_does_not_hold_the_rescan_up() {
    let mut rig = Rig::new();
    assert_eq!(rig.jobs().len(), 1);
    rig.at(T0 + 10 * SECOND);
    rig.put("Tin Weather/03.flac", "g2.flac");
    rig.changed(&[rig.music().join("Tin Weather/03.flac")]);
    rig.look();
    assert_eq!(rig.jobs().len(), 1);
    assert_eq!(
        rig.status()["folders"][0]["pendingSinceAtMs"],
        T0 + 10 * SECOND
    );
    // The wall clock goes back an hour, and the folder stays quiet for as
    // long as a rescan waits, by the clock that does not go back.
    rig.set_back(HOUR);
    rig.at(rig.now().wall_ms + 4 * SECOND);
    rig.look();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 2, "the rescan went when the folder was quiet");
    assert!(jobs[1].params_json.contains(r#""trigger":"change""#));
    rig.run_jobs();
    assert_eq!(rig.last_scan().new, 1);
}

#[test]
fn a_new_file_is_picked_up_once_the_folder_is_quiet() {
    let mut rig = Rig::new();
    assert_eq!(rig.jobs().len(), 1);
    assert_eq!(
        rig.fake.0.lock().unwrap().watched,
        [rig.music()],
        "the root is watched"
    );

    rig.at(T0 + 10 * SECOND);
    rig.put("Tin Weather/03.flac", "g2.flac");
    rig.changed(&[rig.music().join("Tin Weather/03.flac")]);
    // Still settling: nothing yet.
    rig.at(T0 + 13 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 1);
    assert_eq!(
        rig.status()["folders"][0]["pendingSinceAtMs"],
        T0 + 10 * SECOND
    );

    rig.at(T0 + 14 * SECOND);
    rig.look();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 2);
    assert!(
        jobs[1].params_json.contains(r#""trigger":"change""#),
        "{}",
        jobs[1].params_json
    );
    rig.run_jobs();
    let found = rig.last_scan();
    assert_eq!((found.new, found.unchanged), (1, 2));
    assert_eq!(rig.stats()["files"], 3);

    let status = rig.status();
    assert_eq!(status["on"], true);
    let music = &status["folders"][0];
    assert_eq!(
        (&music["name"], &music["kind"], &music["state"]),
        (&json!("music"), &json!("music"), &json!("watching"))
    );
    assert_eq!(music.get("pendingSinceAtMs"), None);
    assert_eq!(music["lastAuto"]["trigger"], "change");
    assert_eq!(music["lastAuto"]["state"], "succeeded");
}

#[test]
fn a_retag_moves_and_deletions_are_taken_in_by_the_rescan_rules() {
    let mut rig = Rig::new();
    let album = rig.music().join("Tin Weather");
    let first = rig.tracks(&album.join("01.flac"));
    assert_eq!(first.len(), 1);

    // Retagged: the same audio under other tags, at the same path.
    rig.at(T0 + 10 * SECOND);
    rig.put("Tin Weather/01.flac", "a.retagged.flac");
    rig.changed(&[album.join("01.flac")]);
    rig.at(T0 + 20 * SECOND);
    rig.look();
    rig.run_jobs();
    let found = rig.last_scan();
    assert_eq!((found.changed, found.new, found.retired), (1, 0, 0));
    let retagged = rig.tracks(&album.join("01.flac"));
    assert_ne!(retagged[0].0, first[0].0, "the new tags show");
    assert_eq!(rig.stats()["files"], 2);

    // Moved within the root: the same item, so the same track.
    let moved_from = rig.tracks(&album.join("02.flac"));
    std::fs::create_dir_all(rig.music().join("Elsewhere")).unwrap();
    std::fs::rename(album.join("02.flac"), rig.music().join("Elsewhere/02.flac")).unwrap();
    rig.changed(&[album.join("02.flac"), rig.music().join("Elsewhere/02.flac")]);
    rig.at(T0 + 30 * SECOND);
    rig.look();
    rig.run_jobs();
    let found = rig.last_scan();
    assert_eq!((found.moved, found.new, found.missing), (1, 0, 0));
    assert_eq!(
        rig.tracks(&rig.music().join("Elsewhere/02.flac")),
        moved_from
    );

    // Deleted: missing, with its rows kept.
    std::fs::remove_file(album.join("01.flac")).unwrap();
    rig.changed(&[album.join("01.flac")]);
    rig.at(T0 + 40 * SECOND);
    rig.look();
    rig.run_jobs();
    assert_eq!(rig.last_scan().missing, 1);
    let stats = rig.stats();
    assert_eq!(
        (&stats["files"], &stats["filesMissing"]),
        (&json!(2), &json!(1))
    );
}

#[test]
fn a_burst_of_changes_is_one_scan_and_churn_waits_no_longer_than_a_minute() {
    let mut rig = Rig::new();
    // A copy of an album, a file a second: one scan, after the last.
    for n in 0..10 {
        rig.at(T0 + (10 + n) * SECOND);
        rig.put(&format!("Copied/{n:02}.flac"), "g2.flac");
        rig.changed(&[rig.music().join(format!("Copied/{n:02}.flac"))]);
        rig.look();
    }
    assert_eq!(rig.jobs().len(), 1);
    rig.at(T0 + 23 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 2);
    rig.run_jobs();
    assert_eq!(rig.last_scan().new, 10);

    // A folder that never settles is scanned once a minute has passed.
    let start = T0 + 100 * SECOND;
    for n in 0..=60 {
        rig.at(start + n * SECOND);
        rig.changed(&[rig.music().join("Copied/00.flac")]);
        rig.look();
    }
    assert_eq!(rig.jobs().len(), 3);
    assert_eq!(rig.jobs()[2].created_at_ms, start + 60 * SECOND);
}

#[test]
fn hidden_files_and_other_folders_are_not_changes() {
    let mut rig = Rig::new();
    // A data directory kept in a root is written all the time.
    rig.watch.skip(&rig.music().join("ritornel-data"));
    rig.at(T0 + 10 * SECOND);
    rig.changed(&[
        rig.music().join("ritornel-data/server.db-wal"),
        rig.music().join(".DS_Store"),
        rig.music().join("Tin Weather/.01.flac.part"),
        rig.music().join(".Trash/old.flac"),
        rig.scratch.path().join("elsewhere/new.flac"),
    ]);
    rig.at(T0 + 20 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 1);
    rig.changed(&[rig.music().join("...Lanterns/...Intro.flac")]);
    rig.at(T0 + 30 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 2);
}

#[test]
fn unknown_trigger_is_not_kept_but_read_as_stored() {
    let rig = Rig::new();
    let before = rig.jobs().len();
    let weekly = AutoTrigger::parse("weekly");
    let queued = rig
        .core
        .auto_scan("music", rig.source, weekly.clone(), None);
    assert!(matches!(queued, super::Rescan::Failed(_)));
    assert_eq!(rig.jobs().len(), before);
    let queued = rig
        .core
        .auto_scan("music", rig.source, AutoTrigger::Change, None);
    assert!(matches!(queued, super::Rescan::Started(_)));
    let mut job = rig.jobs().pop().unwrap();
    assert_eq!(super::auto_run(&job).unwrap().trigger, AutoTrigger::Change);
    job.params_json = job.params_json.replace("\"change\"", "\"weekly\"");
    assert_eq!(super::auto_run(&job).unwrap().trigger, weekly);
}

/// Keeps an automatic rescan of `music` whose trigger is no word.
fn keep_unreadable_scan(rig: &Rig) {
    use ritornel_engine::{Command, Fingerprint, NewJob};
    let params = json!({ "sourceId": SourceId::from(rig.source), "trigger": 7 });
    let new = NewJob {
        kind: "scan",
        dedupe_key: "music".to_owned(),
        target_kind: "source",
        target: rig.source,
        params_json: params.to_string(),
        session: None,
    };
    let command = Command {
        id: Id::from_bytes([0xee; 16]),
        fingerprint: Fingerprint::of("scan.auto", b"unreadable"),
    };
    let kept = rig
        .core
        .with_stores(|stores| stores.server().start_job(command, "scan.auto", new));
    kept.unwrap().unwrap();
}

#[test]
fn status_leaves_out_unreadable_last_auto_and_warns() {
    let rig = Rig::new();
    keep_unreadable_scan(&rig);
    let logs = Scratch::new();
    let mut status = Value::Null;
    let events = crate::logs::tests::events(logs.path(), || status = rig.status());
    let folders = status["folders"].as_array().unwrap();
    let music = folders.iter().find(|f| f["name"] == "music").unwrap();
    assert!(music["lastAuto"].is_null());
    let warned = events
        .iter()
        .find(|event| event["message"] == "the last automatic rescan is unreadable")
        .expect("the unreadable rescan is warned of");
    assert_eq!(warned["level"], "warn");
    assert_eq!(warned["root"], "music");
}

#[test]
fn set_watching_with_unreadable_last_auto_is_kept() {
    let mut rig = Rig::new();
    keep_unreadable_scan(&rig);
    let kept = |rig: &Rig| {
        let watching = rig.core.with_stores(|stores| stores.server().watching());
        watching.unwrap().unwrap()
    };
    for on in [false, true] {
        assert_eq!(rig.toggle_watching(on).enabled, on);
        assert_eq!(kept(&rig), on);
    }
}

#[test]
fn library_create_reports_watching_before_the_next_watch_pass() {
    let mut rig = Rig::before_library();
    let pass = super::WatchPass {
        state: None,
        look: true,
        looked_ms: i64::MIN,
        seen_disabled: 0,
    };
    super::run_pass(&rig.core, pass, Vec::new(), &AtomicU64::new(0));
    assert_eq!(rig.status()["off"], "this server is not the library's hub");

    let key = rig.key();
    rig.call("library.create", key);
    let watch = rig.status();
    assert!(watch["off"].is_null(), "{watch}");
    assert_eq!(watch["on"], true);
}

#[test]
fn disabling_watching_immediately_clears_the_folder_list() {
    let mut rig = Rig::new();
    assert_eq!(rig.status()["folders"][0]["state"], "watching");

    let watch = rig.toggle_watching(false);
    assert!(!watch.on);
    assert_eq!(watch.off.as_deref(), Some("watching is turned off"));
    assert!(watch.folders.is_empty(), "{:?}", watch.folders);
}

#[test]
fn enabling_watching_reports_on_before_the_next_watch_pass() {
    let mut rig = Rig::new();
    let disabled = rig.toggle_watching(false);
    assert_eq!(disabled.off.as_deref(), Some("watching is turned off"));
    // The watcher saw the disabled setting and will not run again during the call.
    rig.core.watching().unwrap().show(disabled.off, Vec::new());

    let watch = rig.toggle_watching(true);
    assert!(watch.enabled);
    assert!(watch.on);
    assert_eq!(watch.off, None);
}

#[test]
fn enabling_watching_preserves_a_watcher_panic() {
    let mut rig = Rig::new();
    rig.toggle_watching(false);
    rig.core
        .watching()
        .unwrap()
        .show(Some(super::WATCHER_PANIC_STATUS.to_owned()), Vec::new());

    let watch = rig.toggle_watching(true);
    assert!(watch.enabled);
    assert!(!watch.on);
    assert_eq!(watch.off.as_deref(), Some(super::WATCHER_PANIC_STATUS));
}

#[test]
fn a_manual_scan_queued_or_running_since_the_changes_is_joined() {
    let mut rig = Rig::new();
    let boot = Id::from_bytes([0xb1; 16]);
    let scan = |rig: &mut Rig| {
        let mut params = rig.key();
        params["sourceId"] = json!(SourceId::from(rig.source));
        rig.call("library.scan", params);
    };

    // Queued by hand: it will see the changes.
    rig.at(T0 + 10 * SECOND);
    rig.changed(&[rig.music().join("Tin Weather/01.flac")]);
    scan(&mut rig);
    rig.at(T0 + 20 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 2);
    rig.run_jobs();

    // Running, and started after the changes: it sees them too.
    rig.at(T0 + 30 * SECOND);
    rig.changed(&[rig.music().join("Tin Weather/01.flac")]);
    scan(&mut rig);
    rig.at(T0 + 31 * SECOND);
    rig.claim(boot);
    rig.at(T0 + 40 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 3);
    rig.core
        .with_stores(|stores| {
            let running = stores
                .server()
                .active_job("scan", "music")
                .unwrap()
                .unwrap();
            stores
                .server()
                .finish_job(running.id, JobState::Succeeded, None)
                .unwrap();
        })
        .unwrap();

    // Running since before the changes: they wait for it to end, and then
    // have a scan of their own.
    rig.at(T0 + 50 * SECOND);
    scan(&mut rig);
    rig.claim(boot);
    rig.at(T0 + 51 * SECOND);
    rig.changed(&[rig.music().join("Tin Weather/01.flac")]);
    rig.at(T0 + 60 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 4);
    rig.look();
    assert_eq!(rig.jobs().len(), 4, "never two scans of a root at once");
    rig.core
        .with_stores(|stores| {
            let running = stores
                .server()
                .active_job("scan", "music")
                .unwrap()
                .unwrap();
            stores
                .server()
                .finish_job(running.id, JobState::Succeeded, None)
                .unwrap();
        })
        .unwrap();
    rig.look();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 5);
    assert_eq!(jobs[4].state, JobState::Queued);
}

#[test]
fn a_change_after_a_running_scan_began_is_not_passed_over_when_the_clock_goes_back() {
    let mut rig = Rig::new();
    rig.at(T0 + 10 * SECOND);
    let mut params = rig.key();
    params["sourceId"] = json!(SourceId::from(rig.source));
    rig.call("library.scan", params);
    let running = rig.claim(Id::from_bytes([0xb1; 16]));
    // The scan has walked the folder when the wall clock goes back a
    // little, and a file changes: by the wall clock, before the scan began.
    rig.set_back(3 * SECOND);
    rig.at(rig.now().wall_ms + SECOND);
    rig.put("Tin Weather/03.flac", "g2.flac");
    rig.changed(&[rig.music().join("Tin Weather/03.flac")]);
    assert!(rig.now().wall_ms < running.started_at_ms.unwrap());
    rig.at(rig.now().wall_ms + 5 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 2, "the change waits for the scan to end");
    rig.core
        .with_stores(|stores| {
            stores
                .server()
                .finish_job(running.id, JobState::Succeeded, None)
                .unwrap();
        })
        .unwrap();
    rig.look();
    assert_eq!(rig.jobs().len(), 3, "and then has a scan of its own");
    rig.run_jobs();
    assert_eq!(rig.last_scan().new, 1);
}

#[test]
fn a_job_that_panics_ends_as_failed_and_says_why() {
    let mut rig = Rig::new();
    let mut start = rig.key();
    start["sourceId"] = json!(SourceId::from(rig.source));
    rig.call("library.scan", start);
    let boot = Id::from_bytes([0xb0; 16]);
    let job = rig
        .core
        .with_stores(|stores| stores.server().claim_job(boot).unwrap().unwrap())
        .unwrap();
    crate::jobs::caught(&rig.core, job, |_| panic!("a file the reader chokes on"));
    let ended = rig.jobs().pop().unwrap();
    assert_eq!(ended.state, JobState::Failed);
    assert_eq!(
        ended.error.as_deref(),
        Some("the job stopped on an error it did not expect: a file the reader chokes on")
    );
}

#[test]
fn a_root_that_goes_offline_is_never_taken_to_be_empty() {
    let mut rig = Rig::new();
    let away = rig.scratch.path().join("unmounted");

    // The disk is unmounted: the folder is gone, and so is every file in it.
    rig.at(T0 + 10 * SECOND);
    std::fs::rename(rig.music(), &away).unwrap();
    rig.changed(&[rig.music()]);
    rig.at(T0 + 20 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 1, "no scan of a folder that is not there");
    assert_eq!(rig.status()["folders"][0]["state"], "offline");
    assert!(rig.fake.0.lock().unwrap().watched.is_empty());
    // The timer passes it over too.
    rig.at(T0 + 7 * HOUR);
    rig.look();
    assert_eq!(rig.jobs().len(), 1);
    assert_eq!(rig.stats()["filesMissing"], 0);

    // Back: it is watched again and rescanned, and nothing was lost.
    std::fs::rename(&away, rig.music()).unwrap();
    rig.look();
    assert_eq!(rig.status()["folders"][0]["state"], "watching");
    rig.at(T0 + 7 * HOUR + 10 * SECOND);
    rig.look();
    rig.run_jobs();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 2);
    assert!(jobs[1].params_json.contains(r#""trigger":"returned""#));
    assert_eq!(rig.last_scan().unchanged, 2);
    assert_eq!(rig.stats()["filesMissing"], 0);

    // A mount point left with nothing but a hidden file is offline as
    // well: the scan fails and marks nothing missing.
    for file in ["Tin Weather/01.flac", "Tin Weather/02.flac"] {
        std::fs::remove_file(rig.music().join(file)).unwrap();
    }
    std::fs::write(rig.music().join(".DS_Store"), b"").unwrap();
    rig.changed(&[rig.music().join("Tin Weather/01.flac")]);
    rig.at(T0 + 7 * HOUR + 20 * SECOND);
    rig.look();
    rig.run_jobs();
    let jobs = rig.jobs();
    assert_eq!(jobs[2].state, JobState::Failed);
    assert_eq!(rig.stats()["filesMissing"], 0);
}

#[test]
fn a_disk_mounted_again_unseen_is_watched_afresh_and_rescanned() {
    let mut rig = Rig::new();
    assert_eq!(rig.fake.0.lock().unwrap().asked, 1);
    // Unmounted and mounted again between two looks: the same path, and
    // another folder, which the old watch hears nothing of.
    let away = rig.scratch.path().join("unmounted");
    std::fs::rename(rig.music(), &away).unwrap();
    std::fs::create_dir(rig.music()).unwrap();
    std::fs::rename(away.join("Tin Weather"), rig.music().join("Tin Weather")).unwrap();
    rig.at(T0 + 10 * SECOND);
    rig.look();
    assert_eq!(rig.fake.0.lock().unwrap().asked, 2);
    assert_eq!(rig.fake.0.lock().unwrap().watched, [rig.music()]);
    rig.at(T0 + 20 * SECOND);
    rig.look();
    rig.run_jobs();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 2);
    assert!(jobs[1].params_json.contains(r#""trigger":"returned""#));
    assert_eq!(rig.last_scan().unchanged, 2);

    // Lost events: watched afresh, and rescanned.
    rig.at(T0 + 30 * SECOND);
    let now = rig.now();
    rig.watch
        .signal(Signal::Lost(vec![rig.music()], "overflow".to_owned()), now);
    rig.look();
    assert_eq!(rig.fake.0.lock().unwrap().asked, 3);
    rig.at(T0 + 40 * SECOND);
    rig.look();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 3);
    assert!(jobs[2].params_json.contains(r#""trigger":"lost""#));
}

#[test]
fn a_change_in_a_folder_inside_another_is_a_change_to_both() {
    let mut rig = Rig::new();
    let pictures = rig.music().join("Artist pictures");
    std::fs::create_dir_all(&pictures).unwrap();
    let folders = vec![
        Folder {
            name: "music".to_owned(),
            path: rig.music(),
            source: Some(rig.source),
        },
        Folder {
            name: "pictures".to_owned(),
            path: pictures.clone(),
            source: None,
        },
    ];
    rig.watch.refresh(folders, rig.now());
    rig.at(T0 + 10 * SECOND);
    rig.changed(&[pictures.join("someone/portrait.jpg")]);
    let pending: Vec<Option<i64>> = rig
        .watch
        .shown()
        .iter()
        .map(|shown| shown.pending_since)
        .collect();
    assert_eq!(pending, [Some(T0 + 10 * SECOND), Some(T0 + 10 * SECOND)]);
}

// A change under a folder given through a link is named under the link alone, as `notify`
// names it under the most specific folder watched over it.
#[cfg(unix)]
#[test]
fn a_change_in_a_folder_given_through_a_link_inside_another_is_a_change_to_both() {
    let mut rig = Rig::new();
    let pictures = rig.music().join("Artist pictures");
    std::fs::create_dir_all(&pictures).unwrap();
    let link = rig.scratch.path().join("pictures");
    std::os::unix::fs::symlink(&pictures, &link).unwrap();
    let folders = vec![
        Folder {
            name: "music".to_owned(),
            path: rig.music(),
            source: Some(rig.source),
        },
        Folder {
            name: "pictures".to_owned(),
            path: link.clone(),
            source: None,
        },
    ];
    rig.watch.refresh(folders, rig.now());
    rig.at(T0 + 10 * SECOND);
    rig.changed(&[link.join("someone/portrait.jpg")]);
    let pending: Vec<Option<i64>> = rig
        .watch
        .shown()
        .iter()
        .map(|shown| shown.pending_since)
        .collect();
    assert_eq!(pending, [Some(T0 + 10 * SECOND), Some(T0 + 10 * SECOND)]);
}

/// A picture folder by `name` at `path`.
#[cfg(unix)]
fn pictures(name: &str, path: PathBuf) -> Folder {
    Folder {
        name: name.to_owned(),
        path,
        source: None,
    }
}

/// The music root, and the picture folders given.
#[cfg(unix)]
fn with_root(rig: &Rig, pictures: Vec<Folder>) -> Vec<Folder> {
    let root = Folder {
        name: "music".to_owned(),
        path: rig.music(),
        source: Some(rig.source),
    };
    std::iter::once(root).chain(pictures).collect()
}

#[cfg(unix)]
fn pending(rig: &Rig) -> Vec<Option<i64>> {
    rig.watch
        .shown()
        .iter()
        .map(|shown| shown.pending_since)
        .collect()
}

// A link inside a folder given through another link: the change is matched
// through the more specific one.
#[cfg(unix)]
#[test]
fn a_change_under_overlapping_links_follows_the_more_specific() {
    let mut rig = Rig::new();
    let (photos, shared) = (
        rig.scratch.path().join("photos"),
        rig.music().join("Shared"),
    );
    std::fs::create_dir_all(&photos).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    std::os::unix::fs::symlink(&shared, photos.join("shared")).unwrap();
    let link = rig.scratch.path().join("pictures");
    std::os::unix::fs::symlink(&photos, &link).unwrap();
    let folders = with_root(
        &rig,
        vec![
            pictures("photos", link.clone()),
            pictures("shared", link.join("shared")),
        ],
    );
    rig.watch.refresh(folders, rig.now());
    rig.at(T0 + 10 * SECOND);
    rig.changed(&[link.join("shared/portrait.jpg")]);
    // The root and the folder the change is in, whatever the outer link's.
    let (at, pending) = (Some(T0 + 10 * SECOND), pending(&rig));
    assert_eq!((pending[0], pending[2]), (at, at));
}

#[cfg(unix)]
#[test]
fn a_change_skipped_by_either_name_is_not_a_change() {
    // Skipped where the link leads, and only as named through the link.
    for (as_linked, name) in [(false, "ritornel-data"), (true, "ritornel-cache")] {
        let mut rig = Rig::new();
        let link = rig.scratch.path().join("pictures");
        std::os::unix::fs::symlink(rig.music(), &link).unwrap();
        if as_linked {
            // Not there, so skipped by this name alone.
            rig.watch.skip(&link.join(name));
        } else {
            // There, so skipped by its resolved name too, as a data directory is.
            std::fs::create_dir_all(rig.music().join(name)).unwrap();
            rig.watch.skip(&rig.music().join(name));
        }
        rig.watch.refresh(
            with_root(&rig, vec![pictures("pictures", link.clone())]),
            rig.now(),
        );
        rig.at(T0 + 10 * SECOND);
        rig.changed(&[link.join(name).join("server.db-wal")]);
        assert_eq!(pending(&rig), [None, None], "{name}");
    }
}

// A path named through a link that is a watched folder, or above one, where
// the link leads: that folder's watch is lost, not a part of the link's.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_watched_named_through_a_link_is_lost_track_of() {
    let kinds: [fn(Vec<PathBuf>, String) -> Signal; 2] = [Signal::Unwatched, Signal::Lost];
    let cases = [
        ("Tin Weather", "Tin Weather"),
        ("Tin Weather/Covers", "Tin Weather"),
    ];
    for (kind, (child, unwatched)) in kinds.iter().flat_map(|kind| cases.map(|case| (kind, case))) {
        let mut rig = Rig::new();
        std::fs::create_dir_all(rig.music().join(child)).unwrap();
        let link = rig.scratch.path().join("pictures");
        std::os::unix::fs::symlink(rig.music(), &link).unwrap();
        let folders = vec![
            pictures("child", rig.music().join(child)),
            pictures("pictures", link.clone()),
        ];
        rig.watch.refresh(with_root(&rig, folders), rig.now());
        let now = rig.now();
        let signal = kind(vec![link.join(unwatched)], "unreadable".to_owned());
        assert!(rig.watch.signal(signal, now), "{child}");
        // The child, first by name, is rescanned.
        assert_eq!(pending(&rig)[0], Some(now.wall_ms), "{child}");
    }
}

#[test]
fn a_root_out_of_watches_for_a_folder_made_in_it_is_watched_afresh_and_says_why() {
    let mut rig = Rig::new();
    let asked = rig.fake.0.lock().unwrap().asked;
    // As inotify says when it has no watch left for a folder made in a root.
    let made = rig.music().join("Tin Weather/Bonus");
    let full = notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(made.clone());
    let signal = heard(Err(full)).unwrap();
    assert!(matches!(&signal, Signal::Lost(paths, _) if *paths == [made.clone()]));
    let looped = notify::Error::generic("symbolic link loop").add_path(made);
    assert!(matches!(heard(Err(looped)), Some(Signal::Unwatched(..))));

    rig.at(T0 + 10 * SECOND);
    let now = rig.now();
    assert!(rig.watch.signal(signal, now));
    // Watched afresh, it is refused for the same reason, as `Native::watch` says it, and is
    // polled with that reason.
    let limit = notify::Error::new(notify::ErrorKind::MaxFilesWatch).add_path(rig.music());
    let limit = limit.to_string();
    assert!(limit.contains("watch limit"), "{limit}");
    {
        let mut fake = rig.fake.0.lock().unwrap();
        (fake.refuse, fake.refused_with) = (true, Some(limit.clone()));
    }
    rig.look();
    assert_eq!(rig.fake.0.lock().unwrap().asked, asked + 1);
    let shown = &rig.watch.shown()[0];
    assert_eq!(shown.state, WatchState::Polling);
    assert_eq!(shown.detail.as_deref(), Some(limit.as_str()));
    assert_eq!(shown.pending_since, Some(now.wall_ms), "and rescanned");
}

#[test]
fn a_part_of_a_root_that_cannot_be_watched_is_not_watched_afresh_again_and_again() {
    let mut rig = Rig::new();
    let asked = rig.fake.0.lock().unwrap().asked;
    // As inotify says of a link inside the root that loops back above it,
    // each time the root is watched.
    let part = rig.music().join("Tin Weather/loop");
    for second in 1..4 {
        rig.at(T0 + second * SECOND);
        let now = rig.now();
        let unwatched = Signal::Unwatched(vec![part.clone()], "symbolic link loop".to_owned());
        assert!(!rig.watch.signal(unwatched, now));
        rig.look();
    }
    assert_eq!(
        rig.fake.0.lock().unwrap().asked,
        asked,
        "never watched afresh"
    );
    assert_eq!(rig.watch.shown()[0].pending_since, None);
    assert_eq!(rig.jobs().len(), 1);

    // The root itself, or no path, is lost track of: watched afresh and
    // rescanned.
    for paths in [vec![rig.music()], Vec::new()] {
        let now = rig.now();
        let unwatched = Signal::Unwatched(paths, "the watch failed".to_owned());
        assert!(rig.watch.signal(unwatched, now));
        assert_eq!(rig.watch.shown()[0].pending_since, Some(now.wall_ms));
        rig.look();
    }
    assert_eq!(rig.fake.0.lock().unwrap().asked, asked + 2);
}

#[test]
fn a_picture_folder_with_a_music_roots_name_is_watched_beside_it() {
    let mut rig = Rig::new();
    // One folder, both the music root and a picture folder, by one name.
    rig.watch_music_pictures();
    let mut imports = 0;
    for minute in 0..4 {
        rig.at(T0 + minute * 60 * SECOND);
        rig.look_only();
        imports += rig.import();
    }
    // The folder is watched once for both, and neither takes the other's
    // place.
    assert_eq!(rig.fake.0.lock().unwrap().asked, 1);
    assert_eq!(rig.fake.0.lock().unwrap().watched, [rig.music()]);
    let folders = rig.status()["folders"].clone();
    let shown: Vec<(&Value, &Value, &Value)> = folders
        .as_array()
        .unwrap()
        .iter()
        .map(|folder| (&folder["name"], &folder["kind"], &folder["state"]))
        .collect();
    assert_eq!(
        shown,
        [
            (&json!("music"), &json!("music"), &json!("watching")),
            (&json!("music"), &json!("images"), &json!("watching")),
        ]
    );
    // The picture folder is imported once, by the timer, and the root is
    // not scanned again.
    assert_eq!(imports, 1);
    assert_eq!(rig.jobs().len(), 1);

    // A change in it is a change to both.
    rig.at(T0 + 5 * 60 * SECOND);
    rig.changed(&[rig.music().join("Tin Weather/03.flac")]);
    rig.at(T0 + 6 * 60 * SECOND);
    rig.look_only();
    assert_eq!(rig.import(), 1);
    assert_eq!(rig.jobs().len(), 2);

    // Lost events: both watch afresh, and the folder is still watched.
    let now = rig.now();
    let lost = Signal::Lost(vec![rig.music()], "dropped".to_owned());
    assert!(rig.watch.signal(lost, now));
    rig.look();
    assert_eq!(rig.fake.0.lock().unwrap().watched, [rig.music()]);
    // The picture folder goes: the music root keeps its watch.
    let music = Folder {
        name: "music".to_owned(),
        path: rig.music(),
        source: Some(rig.source),
    };
    rig.watch.refresh(vec![music], rig.now());
    assert_eq!(rig.fake.0.lock().unwrap().watched, [rig.music()]);
    assert_eq!(rig.watch.shown()[0].state, WatchState::Watching);

    // Replacing a shared path's watch that now fails moves both folders to
    // polling together, leaving no folder claiming a dropped watch.
    rig.look();
    rig.fake.0.lock().unwrap().refuse = true;
    let now = rig.now();
    rig.watch
        .signal(Signal::Lost(vec![rig.music()], "dropped".to_owned()), now);
    rig.look();
    assert!(rig.fake.0.lock().unwrap().watched.is_empty());
    let states: Vec<WatchState> = rig.watch.shown().iter().map(|s| s.state.clone()).collect();
    assert_eq!(states, [WatchState::Polling, WatchState::Polling]);
}

#[test]
fn a_folder_above_a_root_lost_or_changed_among_other_paths_rescans_it() {
    let mut rig = Rig::new();
    let above = rig.scratch.path().to_owned();
    let elsewhere = rig.scratch.path().join("elsewhere");

    // The system lost track of an event that names another path first,
    // and then a folder the root is inside.
    rig.at(T0 + 10 * SECOND);
    let now = rig.now();
    let lost = Signal::Lost(vec![elsewhere.clone(), above.clone()], "dropped".to_owned());
    assert!(rig.watch.signal(lost, now));
    rig.look();
    assert_eq!(rig.fake.0.lock().unwrap().asked, 2, "watched afresh");
    rig.at(T0 + 20 * SECOND);
    rig.look();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 2);
    assert!(jobs[1].params_json.contains(r#""trigger":"lost""#));
    rig.run_jobs();

    // A folder the root is inside changed, as when it is moved: the root
    // may have gone with it, and is looked at again and rescanned. A
    // change inside the root asks for no look.
    rig.at(T0 + 30 * SECOND);
    assert!(!rig.changed(&[rig.music().join("Tin Weather/01.flac")]));
    assert!(rig.changed(&[elsewhere, above]));
    rig.look();
    assert_eq!(rig.fake.0.lock().unwrap().asked, 3, "watched afresh");
    rig.at(T0 + 40 * SECOND);
    rig.look();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 3);
    assert!(jobs[2].params_json.contains(r#""trigger":"change""#));
}

#[tokio::test]
async fn a_storm_of_signals_is_taken_in_bounded_batches_and_what_overflows_is_noted() {
    let (signals, mut receiver) = Signals::new();
    for _ in 0..SIGNALS + 10 {
        signals.send(Signal::Wake);
    }
    // No more than asked for at once, however many wait. What was dropped
    // is said once.
    let (taken, dropped) = receive(&mut receiver, &signals.dropped, Duration::ZERO, 100)
        .await
        .unwrap();
    assert_eq!((taken.len(), dropped), (100, true));
    let (taken, dropped) = receive(&mut receiver, &signals.dropped, Duration::ZERO, SIGNALS)
        .await
        .unwrap();
    assert_eq!((taken.len(), dropped), (SIGNALS - 100, false));
    drop(signals);
    assert!(
        receive(
            &mut receiver,
            &AtomicBool::new(false),
            Duration::ZERO,
            SIGNALS
        )
        .await
        .is_none()
    );

    // What the dropped signals said is not known, so it is taken as the
    // system losing track anywhere: every folder is watched afresh and
    // rescanned.
    let mut rig = Rig::new();
    rig.at(T0 + 10 * SECOND);
    let now = rig.now();
    assert!(
        rig.watch
            .signal(Signal::Lost(Vec::new(), "dropped".to_owned()), now)
    );
    rig.look();
    assert_eq!(rig.fake.0.lock().unwrap().asked, 2, "watched afresh");
    rig.at(T0 + 20 * SECOND);
    rig.look();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 2);
    assert!(jobs[1].params_json.contains(r#""trigger":"lost""#));
}

#[test]
fn a_picture_import_runs_apart_and_changes_meanwhile_wait_for_it() {
    let mut rig = Rig::new();
    let pictures = rig.scratch.path().join("pictures");
    std::fs::create_dir_all(&pictures).unwrap();
    std::fs::write(
        pictures.join("index.json"),
        r#"{"format": 1, "artists": []}"#,
    )
    .unwrap();
    let mut import = rig.key();
    import["name"] = json!("pictures");
    import["path"] = json!(pictures.to_str().unwrap());
    rig.call("images.import", import);
    rig.look();
    let portrait = pictures.join(MOSS_ARCADE).join("portrait.png");

    // The pictures change and settle: an import is asked for, and the
    // look does not wait for it.
    rig.at(T0 + 10 * SECOND);
    rig.changed(std::slice::from_ref(&portrait));
    rig.at(T0 + 20 * SECOND);
    let revision = rig.stats()["libraryRevision"].clone();
    rig.look_only();
    assert_eq!(
        rig.stats()["libraryRevision"],
        revision,
        "not imported in the look"
    );
    // While it runs, music changes are scanned, and picture changes wait.
    rig.at(T0 + 21 * SECOND);
    rig.put("Tin Weather/03.flac", "g2.flac");
    rig.changed(&[rig.music().join("Tin Weather/03.flac"), portrait.clone()]);
    rig.at(T0 + 30 * SECOND);
    rig.look_only();
    assert_eq!(rig.jobs().len(), 2, "the music root is rescanned");
    assert_eq!(
        rig.status()["folders"][1]["pendingSinceAtMs"],
        T0 + 21 * SECOND
    );
    assert_eq!(rig.import(), 1, "one import, asked once");
    // Once it ends, what waited is imported in turn.
    rig.at(T0 + 31 * SECOND);
    rig.look_only();
    assert_eq!(rig.import(), 1);
    assert_eq!(rig.status()["folders"][1].get("pendingSinceAtMs"), None);
}

#[test]
fn the_timer_rescans_a_folder_with_no_events_and_the_start_one_left_too_long() {
    let mut rig = Rig::with(true);
    let music = &rig.status()["folders"][0];
    assert_eq!(music["state"], "polling");
    assert_eq!(music["detail"], "no events for this folder");

    // Not yet: the last scan ended under six hours ago.
    rig.at(T0 + 5 * HOUR);
    rig.look();
    assert_eq!(rig.jobs().len(), 1);
    rig.put("Tin Weather/03.flac", "g2.flac");
    rig.at(T0 + 6 * HOUR);
    rig.look();
    rig.run_jobs();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 2);
    assert!(jobs[1].params_json.contains(r#""trigger":"timer""#));
    assert_eq!(rig.last_scan().new, 1);

    // The hub starts again two hours later: what changed meanwhile is
    // looked for at once.
    rig.at(T0 + 8 * HOUR);
    rig.watch = Watch::new(Box::new(rig.fake.clone()), &WatchRun::on());
    rig.look();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 3);
    assert!(jobs[2].params_json.contains(r#""trigger":"start""#));
}

#[test]
fn new_folder_is_not_scanned_until_it_has_music() {
    let mut rig = Rig::new();
    let rips = rig.scratch.path().join("rips");
    std::fs::create_dir(&rips).unwrap();
    let mut add = rig.key();
    add["name"] = json!("rips");
    add["path"] = json!(rips.to_str().unwrap());
    rig.call("sources.add", add);
    rig.look();
    // The timer comes round to it, and then things that are not music are put
    // in it.
    rig.at(T0 + 10 * SECOND);
    rig.look();
    std::fs::write(rips.join("desktop.ini"), "").unwrap();
    std::fs::create_dir(rips.join("Orla Finch")).unwrap();
    rig.changed(&[rips.join("desktop.ini"), rips.join("Orla Finch")]);
    rig.at(T0 + 20 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 1);

    let song = rips.join("Orla Finch/01.flac");
    std::fs::copy(fixture("b.flac"), &song).unwrap();
    rig.changed(std::slice::from_ref(&song));
    rig.at(T0 + 30 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 2);

    // Its first scan runs as the music goes: that is no new folder's, and has
    // a scan of its own, which finds the folder offline.
    let first = rig.claim(Id::from_bytes([0xb1; 16]));
    rig.at(T0 + 31 * SECOND);
    std::fs::remove_file(&song).unwrap();
    rig.changed(&[song]);
    rig.at(T0 + 40 * SECOND);
    rig.look();
    assert_eq!(rig.jobs().len(), 2);
    rig.core
        .with_stores(|stores| {
            let server = stores.server();
            server.finish_job(first.id, JobState::Succeeded, None)
        })
        .unwrap()
        .unwrap();
    rig.look();
    rig.run_jobs();
    let jobs = rig.jobs();
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[2].state, JobState::Failed);
}

#[test]
fn a_server_that_is_not_the_hub_watches_nothing() {
    let clock = Arc::new(SetClock::at(T0));
    let scratch = Scratch::new();
    let dir = DataDir::prepare(scratch.path().join("data")).unwrap();
    let store = ServerStore::open_in_memory(clock.clone(), Arc::new(OsEntropy)).unwrap();
    let (identity, issued) = store.ensure_identity("desk").unwrap();
    let (_, verifier) = crate::credential::ensure(&store, &dir.credential(), issued).unwrap();
    let core = Core::new(
        OpenedStores::new(store, None),
        &identity,
        &dir,
        verifier,
        clock,
        Arc::new(OsEntropy),
        crate::dispatch::CoreServices {
            watch: Some(crate::watch::Watching::new(WatchRun {
                injected: true,
                ..WatchRun::on()
            })),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        core.watch_off().as_deref(),
        Some("this server is not the library's hub")
    );
    assert_eq!(core.watched_folders(), None);
    let status = core
        .with_stores(|stores| core.watch_status(stores))
        .unwrap();
    assert!(!status.on);
    assert!(status.folders.is_empty());
}

#[test]
fn watching_turned_off_stops_and_a_run_that_does_not_watch_says_so() {
    let rig = Rig::new();
    assert_eq!(rig.core.watch_off(), None);
    rig.core
        .with_stores(|stores| rig.core.set_watching(stores, false))
        .unwrap()
        .unwrap();
    assert_eq!(
        rig.core.watch_off().as_deref(),
        Some("watching is turned off")
    );
    assert_eq!(rig.status()["on"], false);
    rig.core
        .with_stores(|stores| rig.core.set_watching(stores, true))
        .unwrap()
        .unwrap();
    assert_eq!(rig.core.watch_off(), None);
}

#[test]
fn a_picture_added_to_a_picture_folder_is_imported() {
    let mut rig = Rig::new();
    let pictures = rig.scratch.path().join("pictures");
    std::fs::create_dir_all(&pictures).unwrap();
    std::fs::write(
        pictures.join("index.json"),
        r#"{"format": 1, "artists": []}"#,
    )
    .unwrap();
    let mut import = rig.key();
    import["name"] = json!("pictures");
    import["path"] = json!(pictures.to_str().unwrap());
    rig.call("images.import", import);
    rig.look();
    let folders = rig.status()["folders"].clone();
    // Subscribe to library change notifications.
    rig.call("events.subscribe", json!({ "topics": ["library"] }));
    rig.session.drain();
    assert_eq!(folders[1]["name"], "pictures");
    assert_eq!(folders[1]["kind"], WatchedKind::Images.as_str());
    let revision = rig.stats()["libraryRevision"].clone();

    let dir = pictures.join(MOSS_ARCADE);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("portrait.png"), PNG).unwrap();
    let manifest = json!({
        "format": 1,
        "files": [{ "file": "portrait.png", "kind": "portrait", "source": "owner" }],
        "chosen": { "portrait": { "file": "portrait.png", "by": "owner" } }
    });
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    rig.at(T0 + 10 * SECOND);
    rig.changed(&[dir.join("portrait.png"), dir.join("manifest.json")]);
    rig.at(T0 + 20 * SECOND);
    rig.look();

    // One write, the import, and no scan.
    assert_eq!(rig.jobs().len(), 1);
    assert_eq!(
        rig.stats()["libraryRevision"],
        json!(revision.as_u64().unwrap() + 1)
    );
    let (portrait, catalog_revision) = rig
        .core
        .with_library(|_, library| {
            let page = library.list_artists(&ListParams::default()).unwrap();
            let portrait = page.items.into_iter().any(|artist| artist.portrait);
            (portrait, page.catalog_revision)
        })
        .unwrap();
    assert!(portrait);
    // Only metadata changed: library event notifies clients to refresh.
    let events: Vec<Value> = rig
        .session
        .drain()
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Notification(event) => event.params,
            _ => None,
        })
        .collect();
    assert_eq!(
        events,
        [json!({
            "topic": "library",
            "libraryRevision": revision.as_u64().unwrap() + 1,
            "catalogRevision": catalog_revision,
            "changed": ["metadata"],
        })]
    );
    let shown = &rig.status()["folders"][1]["lastAuto"];
    assert_eq!(
        (&shown["trigger"], &shown["state"]),
        (&json!(AutoTrigger::Change.as_str()), &json!("succeeded"))
    );
    assert_eq!(shown.get("jobId"), None);

    // Looking again with nothing changed writes nothing.
    rig.changed(&[dir.join("manifest.json")]);
    rig.at(T0 + 30 * SECOND);
    rig.look();
    assert_eq!(
        rig.stats()["libraryRevision"],
        json!(revision.as_u64().unwrap() + 1)
    );
}

#[test]
fn folders_are_watched_as_they_come_and_forgotten_as_they_go() {
    let mut rig = Rig::new();
    let other = rig.scratch.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::copy(fixture("a.mp3"), other.join("a.mp3")).unwrap();
    let mut add = rig.key();
    add["name"] = json!("other");
    add["path"] = json!(other.to_str().unwrap());
    rig.call("sources.add", add);
    rig.look();
    assert_eq!(
        rig.fake.0.lock().unwrap().watched,
        [rig.music(), other.clone()]
    );
    // Never scanned: the timer scans it, a moment after it was added.
    assert_eq!(rig.jobs().len(), 1);
    rig.at(T0 + 4 * SECOND);
    rig.look();
    rig.run_jobs();
    assert_eq!(rig.jobs().len(), 2);
    assert_eq!(rig.last_scan().new, 1);

    rig.watch.refresh(
        vec![Folder {
            name: "music".to_owned(),
            path: rig.music(),
            source: Some(rig.source),
        }],
        rig.now(),
    );
    assert_eq!(rig.fake.0.lock().unwrap().watched, [rig.music()]);
    assert_eq!(rig.watch.shown().len(), 1);
    assert_eq!(rig.watch.shown()[0].state, WatchState::Watching);
}

#[test]
fn unwatching_a_nested_folder_rearms_its_parent_watch() {
    let mut rig = Rig::new();
    let nested = rig.music().join("portraits");
    std::fs::create_dir_all(&nested).unwrap();
    let music = Folder {
        name: "music".to_owned(),
        path: rig.music(),
        source: Some(rig.source),
    };
    let portraits = Folder {
        name: "portraits".to_owned(),
        path: nested.clone(),
        source: None,
    };
    rig.watch.refresh(vec![music.clone(), portraits], rig.now());
    let asked_before = rig.fake.0.lock().unwrap().asked;
    assert_eq!(rig.fake.0.lock().unwrap().watched, [rig.music(), nested]);

    // Removing the nested folder drops its watch and rearms the parent so
    // inotify keeps hearing changes in the nested directory.
    rig.watch.refresh(vec![music], rig.now());
    assert_eq!(rig.fake.0.lock().unwrap().watched, [rig.music()]);
    assert_eq!(rig.fake.0.lock().unwrap().asked, asked_before + 1);
    assert_eq!(rig.watch.shown()[0].state, WatchState::Watching);
}

#[test]
fn an_exact_path_event_wakes_refresh_for_an_offline_root() {
    let mut rig = Rig::new();
    let away = rig.scratch.path().join("away");
    std::fs::rename(rig.music(), &away).unwrap();
    rig.look();
    assert_eq!(rig.watch.shown()[0].state, WatchState::Offline);

    // A parent watch reporting the offline root's own path asks for a look
    // without marking the offline folder pending.
    rig.at(T0 + 10 * SECOND);
    assert!(rig.changed(&[rig.music()]));
    assert_eq!(rig.watch.shown()[0].pending_since, None);

    // Once the directory is back, that look arms it immediately.
    std::fs::rename(&away, rig.music()).unwrap();
    rig.look();
    assert_eq!(rig.watch.shown()[0].state, WatchState::Watching);
    assert_eq!(rig.watch.shown()[0].pending_since, Some(T0 + 10 * SECOND));
}

#[test]
fn a_stale_import_completion_from_an_earlier_epoch_is_ignored() {
    let rig = Rig::new();
    let pictures = rig.scratch.path().join("pictures");
    std::fs::create_dir_all(&pictures).unwrap();
    let folder = Folder {
        name: "pictures".to_owned(),
        path: pictures.clone(),
        source: None,
    };
    let run = WatchRun {
        quiet: Duration::from_secs(4),
        longest: Duration::from_secs(60),
        ..WatchRun::on()
    };
    let fake = Shared::default();
    let mut watch = Watch::in_epoch(Box::new(fake), &run, 2);
    let now = Now {
        wall_ms: T0,
        mono_ms: T0,
    };
    watch.refresh(vec![folder.clone()], now);
    tick(&rig.core, &mut watch, now);
    let asked = watch.take_imports();
    assert_eq!(asked.len(), 1);
    let current_id = asked[0].0;
    assert_eq!(current_id, (2, 1));

    // A completion from an earlier watching epoch with the same sequence
    // number must not clear the current epoch's in-flight import.
    let stale_run = crate::watch::imported(AutoTrigger::Start, T0, T0, true);
    watch.imported(&folder.key(), (1, 1), Some(stale_run));
    assert_eq!(watch.shown()[0].imported, None);

    let real_run = crate::watch::imported(AutoTrigger::Start, T0, T0 + 1, true);
    watch.imported(&folder.key(), current_id, Some(real_run.clone()));
    assert_eq!(watch.shown()[0].imported, Some(real_run));
}

/// A running hub whose watcher's events the test hands in: a rescan while a
/// track plays on the null output leaves it be, and the hub's own threads
/// import a picture folder.
mod running {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use ritornel_client::Client;
    use ritornel_client::contract::methods::{
        HistoryRecent, ImagesImport, LibraryCreate, LibraryScan, PlaybackGet, PlaybackPause,
        PlaybackPlay, PlaybackResume, QueueWindow, ServerStatus, SourcesAdd, SourcesItems,
    };
    use ritornel_client::contract::{
        AutoTrigger, CONTRACT_VERSION, ClientKind, Event, HelloParams, HistoryRecentParams, Id,
        ImportImagesParams, LibraryCreateParams, NoParams, PlaySource, PlaybackCommandParams,
        PlaybackGetParams, PlaybackPlayParams, PlaybackStatus, QueueWindowParams, ScanStartParams,
        SourcesAddParams, SourcesItemsParams, TokenRole, Topic, WatchState, WatchedFolder,
        WatchedKind,
    };
    use ritornel_engine::{OsEntropy, SystemClock};
    use ritornel_playback::Output;

    use super::{Signal, WatchRun, fixture};
    use crate::testing::Scratch;
    use crate::{Bounds, HeldDir, Listen, PlaybackRun, Run, Server};

    const WAIT: Duration = Duration::from_secs(60);

    fn key() -> Id {
        ritornel_client::idempotency_key().unwrap()
    }

    /// Starts a hub that watches, with the events the test hands in, and a
    /// client of it.
    async fn hub(scratch: &Scratch, playback: PlaybackRun) -> (Server, Client) {
        let run = Run {
            playback,
            watch: WatchRun {
                injected: true,
                quiet: Duration::from_millis(50),
                ..WatchRun::on()
            },
            ..Run::default()
        };
        let server = Server::start_run(
            HeldDir::take(scratch.path().join("data")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            run,
        )
        .await
        .unwrap();
        let (outgoing, incoming) = server.connect_in_memory(TokenRole::Owner);
        let client = Client::over_memory(outgoing, incoming);
        client
            .hello(&HelloParams {
                presence: None,
                name: "watch-test".to_owned(),
                kind: ClientKind::Cli,
                version: "1".to_owned(),
                contract_version: CONTRACT_VERSION,
                min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            })
            .await
            .unwrap();
        (server, client)
    }

    async fn ended(client: &mut Client, job: Id) {
        loop {
            if let Event::Jobs(event) = client.next_event().await.unwrap().unwrap()
                && event.job.job_id == job.into()
                && event.job.state.ended()
            {
                return;
            }
        }
    }

    #[tokio::test]
    async fn a_file_replaced_while_it_plays_plays_on_as_it_was_through_the_rescan() {
        tokio::time::timeout(WAIT, async {
            let scratch = Scratch::new();
            let playback = PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                ..PlaybackRun::default()
            };
            let (server, mut client) = hub(&scratch, playback).await;
            let folder = scratch.path().join("music");
            std::fs::create_dir_all(folder.join("Tin Weather")).unwrap();
            std::fs::copy(fixture("b.flac"), folder.join("Tin Weather/01.flac")).unwrap();
            std::fs::copy(fixture("a.retagged.mp3"), folder.join("Tin Weather/02.mp3")).unwrap();
            let folder = folder.canonicalize().unwrap();
            client
                .call::<LibraryCreate>(&LibraryCreateParams {
                    command_id: key().into(),
                })
                .await
                .unwrap();
            let source = client
                .call::<SourcesAdd>(&SourcesAddParams {
                    command_id: key().into(),
                    name: "music".to_owned(),
                    path: folder.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap()
                .source;
            client.subscribe(&[Topic::Jobs]).await.unwrap();
            let job = client
                .call::<LibraryScan>(&ScanStartParams {
                    command_id: key().into(),
                    source_id: source.source_id,
                })
                .await
                .unwrap()
                .job;
            ended(&mut client, job.job_id.into()).await;
            let mut tracks = Vec::new();
            for file in ["Tin Weather/01.flac", "Tin Weather/02.mp3"] {
                let found = client
                    .call::<SourcesItems>(&SourcesItemsParams {
                        path: folder.join(file).to_str().unwrap().to_owned(),
                    })
                    .await
                    .unwrap()
                    .tracks;
                tracks.extend(found);
            }
            assert_eq!(tracks.len(), 2);

            // The first track plays, and is paused, so that it is still
            // playing when the rescan has ended.
            client
                .call::<PlaybackPlay>(&PlaybackPlayParams {
                    player_id: None,
                    command_id: key().into(),
                    source: PlaySource::Tracks {
                        track_ids: tracks.iter().map(|track| track.track_id).collect(),
                    },
                    start: None,
                    context: None,
                    shuffle: None,
                })
                .await
                .unwrap();
            client
                .call::<PlaybackPause>(&PlaybackCommandParams {
                    player_id: None,
                    command_id: key().into(),
                })
                .await
                .unwrap();
            let before = client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            assert_eq!(before.status, PlaybackStatus::Paused);
            assert_eq!(before.index, Some(0));

            // Another song is saved over it, as a tagger would put it there,
            // and the watcher hears of it.
            let playing = folder.join("Tin Weather/01.flac");
            let incoming = folder.join("Tin Weather/.01.flac.part");
            std::fs::copy(fixture("a.retagged.flac"), &incoming).unwrap();
            std::fs::rename(&incoming, &playing).unwrap();
            let watching = server.core().watching().unwrap();
            watching.send(Signal::Changed(vec![playing.clone()]));
            let rescan = loop {
                if let Event::Jobs(event) = client.next_event().await.unwrap().unwrap()
                    && event.job.job_id != job.job_id
                    && event.job.state.ended()
                {
                    break event.job;
                }
            };
            let found = rescan.scan.unwrap();
            assert_eq!((found.retired, found.new), (1, 0), "{found:?}");

            // The player is where it was, on the song it was playing.
            let after = client
                .call::<PlaybackGet>(&PlaybackGetParams::default())
                .await
                .unwrap();
            assert_eq!(after.status, PlaybackStatus::Paused);
            assert_eq!(
                (after.index, after.entry_id),
                (before.index, before.entry_id)
            );
            assert_eq!(
                after.track.as_ref().map(|track| track.track_id),
                Some(tracks[0].track_id)
            );

            // It plays on to the end, as it was, and is heard as it was.
            client
                .call::<PlaybackResume>(&PlaybackCommandParams {
                    player_id: None,
                    command_id: key().into(),
                })
                .await
                .unwrap();
            loop {
                let state = client
                    .call::<PlaybackGet>(&PlaybackGetParams::default())
                    .await
                    .unwrap();
                if state.status == PlaybackStatus::Stopped {
                    break;
                }
                tokio::task::yield_now().await;
            }
            let window = client
                .call::<QueueWindow>(&QueueWindowParams {
                    player_id: None,
                    offset: 0,
                    limit: None,
                    order: None,
                })
                .await
                .unwrap();
            assert!(
                window
                    .entries
                    .iter()
                    .all(|entry| entry.failed_reason.is_none()),
                "{window:?}"
            );
            let recent = loop {
                let recent = client
                    .call::<HistoryRecent>(&HistoryRecentParams {
                        limit: None,
                        before: None,
                    })
                    .await
                    .unwrap();
                if recent.undelivered == 0 {
                    break recent;
                }
                tokio::task::yield_now().await;
            };
            let heard: Vec<Option<Id>> = recent
                .plays
                .iter()
                .map(|play| play.track.track_id.map(Into::into))
                .collect();
            assert!(
                heard.contains(&Some(tracks[0].track_id.into())),
                "{heard:?}"
            );
            assert!(Path::new(&playing).exists());
            server.stop().await.unwrap();
        })
        .await
        .unwrap();
    }

    /// Waits until the status shows the picture folder as `holds` says.
    async fn until_pictures(client: &Client, holds: impl Fn(&WatchedFolder) -> bool) {
        loop {
            let status = client.call::<ServerStatus>(&NoParams {}).await.unwrap();
            let shown = status
                .watch
                .into_iter()
                .flat_map(|watch| watch.folders)
                .find(|folder| folder.kind == WatchedKind::Images);
            if shown.as_ref().is_some_and(&holds) {
                return;
            }
            // sleep: no event says what the watcher did; the status is
            // looked at again until it says so.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_picture_folder_is_imported_by_the_hubs_own_threads() {
        tokio::time::timeout(WAIT, async {
            let scratch = Scratch::new();
            let (server, client) = hub(&scratch, PlaybackRun::default()).await;
            client
                .call::<LibraryCreate>(&LibraryCreateParams {
                    command_id: key().into(),
                })
                .await
                .unwrap();
            let pictures = scratch.path().join("pictures");
            std::fs::create_dir_all(&pictures).unwrap();
            std::fs::write(
                pictures.join("index.json"),
                r#"{"format": 1, "artists": []}"#,
            )
            .unwrap();
            let pictures = pictures.canonicalize().unwrap();
            client
                .call::<ImagesImport>(&ImportImagesParams {
                    command_id: key().into(),
                    name: "pictures".to_owned(),
                    path: pictures.to_str().unwrap().to_owned(),
                })
                .await
                .unwrap();
            // Once the watcher has the folder, a change to it is imported.
            until_pictures(&client, |folder| folder.state == WatchState::Watching).await;
            let watching = server.core().watching().unwrap();
            watching.send(Signal::Changed(vec![pictures.join("index.json")]));
            until_pictures(&client, |folder| {
                folder
                    .last_auto
                    .as_ref()
                    .is_some_and(|run| run.trigger == AutoTrigger::Change)
            })
            .await;
            server.stop().await.unwrap();
        })
        .await
        .unwrap();
    }
}

#[test]
fn fast_off_on_watching_toggle_between_passes_rotates_epoch_and_discards_old_import() {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{WatchPass, run_pass};

    let mut rig = Rig::new();
    let pictures = rig.scratch.path().join("pictures");
    std::fs::create_dir_all(&pictures).unwrap();
    std::fs::write(
        pictures.join("index.json"),
        r#"{"format": 1, "artists": []}"#,
    )
    .unwrap();
    let mut import = rig.key();
    import["name"] = json!("pictures");
    import["path"] = json!(pictures.to_str().unwrap());
    rig.call("images.import", import);

    let epoch = AtomicU64::new(0);
    let pass = WatchPass {
        state: None,
        look: true,
        looked_ms: i64::MIN,
        seen_disabled: rig.core.watching().unwrap().disabled_generation(),
    };
    let first = run_pass(&rig.core, pass, Vec::new(), &epoch);
    assert_eq!(epoch.load(Ordering::SeqCst), 1);
    assert_eq!(first.asks.len(), 1);
    let (old_id, old_folder, _) = first.asks[0].clone();
    assert_eq!(old_id.0, 1);

    // Toggle watching OFF then immediately ON between two watcher passes.
    rig.core
        .with_stores(|stores| {
            rig.core.set_watching(stores, false).unwrap();
            rig.core.set_watching(stores, true).unwrap();
        })
        .unwrap();

    let stale_run = super::imported(AutoTrigger::Start, T0, T0 + 10, true);
    let second = run_pass(
        &rig.core,
        first.pass,
        vec![(old_folder.key(), old_id, Some(stale_run))],
        &epoch,
    );
    // The epoch rotated past the off/on toggle and discarded the stale run.
    assert!(epoch.load(Ordering::SeqCst) > old_id.0);
    assert_eq!(second.asks.len(), 1);
    assert_eq!(second.asks[0].0.0, epoch.load(Ordering::SeqCst));
    let (_, shown) = rig.core.watching().unwrap().shown();
    let pic = shown
        .iter()
        .find(|f| f.kind == WatchedKind::Images)
        .unwrap();
    assert_eq!(pic.imported, None);
}

#[test]
fn queued_picture_import_does_not_start_after_watcher_stop() {
    use std::sync::atomic::AtomicU64;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut rig = Rig::new();
        let pictures = rig.scratch.path().join("pictures");
        std::fs::create_dir_all(pictures.join(MOSS_ARCADE)).unwrap();
        std::fs::write(
            pictures.join("index.json"),
            format!(
                r#"{{"format": 1, "artists": [{{"mbid": "{MOSS_ARCADE}", "file": "{MOSS_ARCADE}/portrait.png"}}]}}"#
            ),
        )
        .unwrap();
        std::fs::write(pictures.join(MOSS_ARCADE).join("portrait.png"), PNG).unwrap();
        let mut import = rig.key();
        import["name"] = json!("pictures");
        import["path"] = json!(pictures.to_str().unwrap());
        rig.call("images.import", import);

        let core = Arc::new(rig.core);
        let expected_disabled = core.watching().unwrap().disabled_generation();
        let epoch = Arc::new(AtomicU64::new(1));
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

        // Hold the runtime's single blocking thread so the spawned import
        // closure sits queued in the blocking pool when shutdown is signalled.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        entered_rx.await.unwrap();

        let active = super::spawn_import(
            Arc::clone(&core),
            Arc::clone(&epoch),
            stop_rx,
            expected_disabled,
            (1, 1),
            Folder {
                name: "pictures".to_owned(),
                path: pictures,
                source: None,
            },
            AutoTrigger::Change,
        );
        // Signal watcher shutdown before the queued import starts executing.
        let _ = stop_tx.send(true);
        let _ = release_tx.send(());
        blocker.await.unwrap();

        // The queued closure observes stop and skips running `auto_import`.
        assert_eq!(active.handle.await.unwrap(), None);
    });
}
