//! Players and folders the library is synced to: a folder and an invented
//! Rockbox player, each a directory of the test's, synced end to end and cut
//! off in the middle.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget, DevicesFormats, DevicesGet,
    DevicesList, DevicesPlays, DevicesResolve, DevicesSet, DevicesSync, DevicesUnmanaged,
};
use ritornel_client::contract::{
    AddSyncFolderParams, CONTRACT_VERSION, ClientKind, ErrorCode, Event, HelloParams, Id, JobState,
    ListKind, NoParams, Permission, PermissionSet, Query, ResolveSyncDeviceParams,
    SetSyncDeviceParams, Sort, SortKey, SyncDevice, SyncDeviceActionKind, SyncDeviceActionReason,
    SyncDeviceActionState, SyncDeviceActionsParams, SyncDeviceActivity, SyncDeviceBasis,
    SyncDeviceChoice, SyncDeviceCommandParams, SyncDeviceDelivery, SyncDeviceDetail,
    SyncDeviceGroupBy, SyncDeviceNotSent, SyncDeviceOnConnect, SyncDeviceOnLibraryChange,
    SyncDeviceOutcome, SyncDevicePageParams, SyncDeviceParams, SyncDeviceProblemReason,
    SyncDevicePurpose, SyncDeviceRole, SyncDeviceRow, SyncDeviceSetup, SyncDeviceSourceSpec,
    SyncDeviceStarted, SyncDeviceSyncParams, SyncDeviceTrackRow, SyncDeviceUnit,
    SyncDeviceWhenFull, TokenRole, Topic,
};
use ritornel_device::{Volume, VolumeIdentity};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_server::{
    Bounds, DevicesRun, HeldDir, Listen, Run, RunHook, RunPoint, Server, VolumeHost,
};

use super::support::{Scratch, bounded, key};

// ------------------------------------------------------------ what is synced

/// An MP3 of one of the fixtures' audio under a tag of this test's.
fn write_mp3(path: &Path, audio: &str, title: &str, artist: &str, number: u32) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/audio")
        .join(audio);
    let bytes = std::fs::read(fixture).unwrap();
    assert_eq!(&bytes[..3], b"ID3");
    let size = bytes[6..10]
        .iter()
        .fold(0_usize, |size, byte| (size << 7) | usize::from(*byte));
    let frame = |id: &[u8; 4], text: &str| {
        let mut frame = id.to_vec();
        frame.extend(u32::try_from(text.len() + 1).unwrap().to_be_bytes());
        frame.extend([0, 0, 0]);
        frame.extend(text.as_bytes());
        frame
    };
    let body = [
        frame(b"TIT2", title),
        frame(b"TPE1", artist),
        frame(b"TPE2", artist),
        frame(b"TALB", "Tin Weather"),
        frame(b"TRCK", &number.to_string()),
    ]
    .concat();
    let len = u32::try_from(body.len()).unwrap();
    let mut out = b"ID3\x03\x00\x00".to_vec();
    out.extend([21, 14, 7, 0].map(|shift| u8::try_from((len >> shift) & 0x7f).unwrap()));
    out.extend(body);
    out.extend(&bytes[10 + size..]);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, out).unwrap();
}

const TRACKS: [(&str, &str); 3] = [
    ("a.mp3", "Paper Kites"),
    ("g1.mp3", "Lanternfish"),
    ("g2.mp3", "Salt Road"),
];

fn write_album(music: &Path, artist: &str) {
    for (at, (audio, title)) in TRACKS.iter().enumerate() {
        let number = u32::try_from(at).unwrap() + 1;
        let path = music.join(format!("Tin Weather/{number:02}.mp3"));
        write_mp3(&path, audio, title, artist, number);
    }
}

/// Every song, by record.
fn everything() -> SyncDeviceSourceSpec {
    SyncDeviceSourceSpec {
        source_id: Id::from_bytes([0x50; 16]),
        role: SyncDeviceRole::Rule,
        list: ListKind::Songs,
        query: Query {
            sort: Some(vec![Sort {
                key: SortKey::Album,
            }]),
            ..Query::default()
        },
        unit: SyncDeviceUnit::Tracks,
        limit: None,
    }
}

// ---------------------------------------------------------------- the host

/// The volumes of an invented machine.
#[derive(Debug, Default)]
struct Machine {
    volumes: Mutex<Vec<Volume>>,
    ejected: AtomicU64,
    /// Whether something else uses them.
    in_use: AtomicBool,
    wake: Mutex<Option<Wake>>,
}

struct Wake(Box<dyn Fn() + Send + Sync>);
impl std::fmt::Debug for Wake {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wake")
    }
}

impl Machine {
    fn plug(&self, root: &Path, serial: &str) {
        self.volumes.lock().unwrap().push(Volume {
            root: root.to_owned(),
            identity: VolumeIdentity {
                serial: Some(serial.to_owned()),
                bytes: Some(1 << 30),
                partition: None,
            },
            filesystem: Some("msdos".to_owned()),
            removable: true,
            usb: None,
        });
        self.say();
    }

    fn unplug(&self) {
        self.volumes.lock().unwrap().clear();
        self.say();
    }

    fn say(&self) {
        if let Some(wake) = &*self.wake.lock().unwrap() {
            (wake.0)();
        }
    }
}

/// The host is shared with the test that plugs into it.
#[derive(Debug, Clone)]
struct Shared(Arc<Machine>);

impl VolumeHost for Shared {
    fn volumes(&self) -> Vec<Volume> {
        self.0.volumes.lock().unwrap().clone()
    }

    fn eject(&self, volume: &Volume) -> io::Result<()> {
        if self.0.in_use.load(Ordering::SeqCst) {
            return Err(io::Error::from(io::ErrorKind::ResourceBusy));
        }
        let mut volumes = self.0.volumes.lock().unwrap();
        let before = volumes.len();
        volumes.retain(|one| one.identity != volume.identity);
        assert_eq!(volumes.len() + 1, before, "what is ejected is there");
        self.0.ejected.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn watch(&self, wake: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
        *self.0.wake.lock().unwrap() = Some(Wake(wake));
        None
    }
}

// ----------------------------------------------------------------- the rig

struct Rig {
    scratch: Scratch,
    machine: Arc<Machine>,
    server: Option<Server>,
    client: Client,
    source: Id,
}

async fn start(scratch: &Scratch, run: Run) -> Server {
    Server::start_run(
        HeldDir::take(scratch.data_dir()).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        run,
    )
    .await
    .unwrap()
}

async fn greeted(client: Client) -> Client {
    client
        .hello(&HelloParams {
            presence: None,
            name: "devices-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
        })
        .await
        .unwrap();
    client
}

async fn owner(server: &Server) -> Client {
    let (outgoing, incoming) = server.connect_in_memory(TokenRole::Owner);
    greeted(Client::over_memory(outgoing, incoming)).await
}

impl Rig {
    async fn new() -> Self {
        Self::with(Run::default(), None).await
    }

    async fn with(run: Run, hook: Option<RunHook>) -> Self {
        let scratch = Scratch::canonical("ritornel-devices-");
        let machine = Arc::new(Machine::default());
        let server = start(&scratch, Self::run(run, &machine, hook)).await;
        let client = owner(&server).await;
        write_album(&scratch.0.join("music"), "Moss Arcade");
        client.create_library(key()).await.unwrap();
        let source = client
            .add_source(key(), "music", scratch.0.join("music").to_str().unwrap())
            .await
            .unwrap()
            .source
            .source_id;
        let rig = Self {
            scratch,
            machine,
            server: Some(server),
            client,
            source,
        };
        rig.scan().await;
        rig
    }

    fn run(run: Run, machine: &Arc<Machine>, hook: Option<RunHook>) -> Run {
        Run {
            devices: DevicesRun {
                host: Some(Arc::new(Shared(Arc::clone(machine)))),
                quiet: Some(Duration::from_millis(50)),
                hook,
                ..run.devices.clone()
            },
            ..run
        }
    }

    async fn restart(&mut self) {
        self.server.take().unwrap().stop().await.unwrap();
        let server = start(
            &self.scratch,
            Self::run(Run::default(), &self.machine, None),
        )
        .await;
        self.client = owner(&server).await;
        self.server = Some(server);
    }

    fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    fn music(&self) -> PathBuf {
        self.scratch.0.join("music")
    }

    async fn scan(&self) {
        let job = self
            .client
            .start_scan(key(), self.source)
            .await
            .unwrap()
            .job
            .job_id;
        self.ended(job).await;
    }

    async fn ended(&self, job: Id) -> (JobState, Option<String>) {
        loop {
            let found = self.client.job(job).await.unwrap().job;
            if found.state.ended() {
                return (found.state, found.error);
            }
            tick().await;
        }
    }

    /// A new folder of the machine's, as a device.
    async fn folder(&self, name: &str) -> (Id, PathBuf) {
        let path = self.scratch.0.join(name);
        std::fs::create_dir_all(&path).unwrap();
        (self.add(&path, name).await, path)
    }

    async fn add(&self, path: &Path, name: &str) -> Id {
        self.client
            .call::<DevicesAddFolder>(&AddSyncFolderParams {
                idempotency_key: key(),
                path: path.to_str().unwrap().to_owned(),
                name: name.to_owned(),
                purpose: Some(SyncDevicePurpose::PlainCopy),
            })
            .await
            .unwrap()
            .device
            .device_id
    }

    async fn get(&self, device_id: Id) -> SyncDeviceDetail {
        self.client
            .call::<DevicesGet>(&SyncDeviceParams { device_id })
            .await
            .unwrap()
    }

    async fn list(&self) -> Vec<SyncDevice> {
        self.client
            .call::<DevicesList>(&NoParams {})
            .await
            .unwrap()
            .devices
    }

    /// Waits until what is said of a device is so.
    async fn until(
        &self,
        device: Id,
        what: &str,
        is: impl Fn(&SyncDeviceDetail) -> bool,
    ) -> SyncDeviceDetail {
        let waited = tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                let found = self.get(device).await;
                if is(&found) {
                    return found;
                }
                tick().await;
            }
        })
        .await;
        match waited {
            Ok(found) => found,
            Err(_) => panic!("never {what}: {:#?}", self.get(device).await),
        }
    }

    /// Waits until it was read and nothing is done with it.
    async fn ready(&self, device: Id) -> SyncDeviceDetail {
        self.until(device, "read", |found| {
            found.device.activity == SyncDeviceActivity::Idle
                && found.device.connection.attached
                && found
                    .plan
                    .as_ref()
                    .is_some_and(|plan| plan.basis == SyncDeviceBasis::Live)
        })
        .await
    }

    async fn set(&self, device: Id, change: impl FnOnce(&mut SetSyncDeviceParams)) -> SyncDevice {
        let mut params = settings(device);
        change(&mut params);
        self.client
            .call::<DevicesSet>(&params)
            .await
            .unwrap()
            .device
    }

    /// Asks for everything the library has.
    async fn want_everything(&self, device: Id) {
        self.set(device, |set| set.sources = Some(vec![everything()]))
            .await;
    }

    async fn sync(
        &self,
        device: Id,
        ask: impl FnOnce(&mut SyncDeviceSyncParams),
    ) -> Result<SyncDeviceStarted, ritornel_client::Error> {
        let plan = self.ready(device).await.plan.unwrap();
        let mut params = SyncDeviceSyncParams {
            idempotency_key: key(),
            device_id: device,
            plan_revision: plan.plan_revision,
            adopt: false,
            accept_cut: false,
            skip_retags: false,
        };
        ask(&mut params);
        self.client.call::<DevicesSync>(&params).await
    }

    /// Syncs a device, and waits until that has ended and the device is read
    /// again.
    async fn synced(
        &self,
        device: Id,
        ask: impl FnOnce(&mut SyncDeviceSyncParams),
    ) -> (SyncDeviceOutcome, SyncDeviceDetail) {
        let started = self.sync(device, ask).await.unwrap();
        self.ended(started.job.job_id).await;
        let found = self.ready(device).await;
        let run = found.run.clone().unwrap();
        assert_eq!(run.run_id, started.run_id);
        (run.outcome.unwrap(), found)
    }

    /// A folder, set up and synced.
    async fn set_up(&self, name: &str) -> (Id, PathBuf) {
        let (device, path) = self.folder(name).await;
        self.want_everything(device).await;
        let (outcome, _) = self.synced(device, |ask| ask.adopt = true).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        (device, path)
    }

    async fn rows(&self, device: Id, of: Of) -> Vec<SyncDeviceTrackRow> {
        let (plan_revision, run_id) = match of {
            Of::Plan(revision) => (Some(revision), None),
            Of::Run(run) => (None, Some(run)),
        };
        let found = self
            .client
            .call::<DevicesActions>(&SyncDeviceActionsParams {
                device_id: device,
                plan_revision,
                run_id,
                kind: None,
                state: None,
                source_id: None,
                group_by: None,
                parent_id: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap();
        found
            .rows
            .into_iter()
            .map(|row| match row {
                SyncDeviceRow::Track(row) => *row,
                SyncDeviceRow::Group(_) => panic!("nothing is grouped"),
            })
            .collect()
    }
}

enum Of {
    Plan(u64),
    Run(Id),
}

fn settings(device_id: Id) -> SetSyncDeviceParams {
    serde_json::from_value(serde_json::json!({ "idempotencyKey": key(), "deviceId": device_id }))
        .unwrap()
}

fn command(device_id: Id) -> SyncDeviceCommandParams {
    SyncDeviceCommandParams {
        idempotency_key: key(),
        device_id,
    }
}

async fn tick() {
    // sleep: another process of the server's own is waited for, which says
    // nothing this call hears.
    tokio::time::sleep(Duration::from_millis(10)).await;
}

/// The files under a folder that are Ritornel's to write, with their bytes.
fn files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, at: &Path, found: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(at) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|part| part.as_os_str().to_str().unwrap())
                    .collect::<Vec<_>>()
                    .join("/");
                found.insert(name, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut found = BTreeMap::new();
    walk(root, &root.join("Music"), &mut found);
    found
}

fn path_of(number: usize, artist: &str) -> String {
    let (_, title) = TRACKS[number - 1];
    format!("Music/{artist}/Tin Weather/{number:02} {title}.mp3")
}

/// The name of the test's own folder, which is in every path on this server.
fn scratch_name(rig: &Rig) -> String {
    rig.scratch
        .0
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

/// Whether a folder is said to be at `path`, however a system spells that.
fn is_at(found: &SyncDeviceDetail, path: &Path) -> bool {
    let said = found.facts.path.as_ref().unwrap();
    Path::new(said).canonicalize().unwrap() == path.canonicalize().unwrap()
}

fn refusal(error: ritornel_client::Error) -> (ErrorCode, Option<String>) {
    match error {
        ritornel_client::Error::Call(error) => (
            error.kind(),
            error
                .data
                .details
                .get("reason")
                .or_else(|| error.data.details.get("field"))
                .and_then(|value| value.as_str())
                .map(str::to_owned),
        ),
        error => panic!("{error}"),
    }
}

fn reasons(device: &SyncDevice) -> Vec<&str> {
    device
        .attention
        .reasons
        .iter()
        .map(|reason| reason.reason.as_str())
        .collect()
}

// --------------------------------------------------------------- the folder

#[tokio::test]
async fn a_folder_is_set_up_synced_and_the_second_sync_has_nothing_to_do() {
    bounded(async {
        let mut rig = Rig::new().await;
        rig.client.subscribe(&[Topic::Devices]).await.unwrap();
        let (device, path) = rig.folder("car").await;
        let new = rig.ready(device).await;
        assert_eq!(new.device.setup, SyncDeviceSetup::New);
        assert!(!new.capabilities.removable && !new.capabilities.eject);
        assert!(new.plays.is_none());
        assert!(is_at(&new, &path));
        assert!(files(&path).is_empty() && !path.join(".ritornel").exists());
        // Settings are taken before it is set up, so the first plan is real.
        rig.want_everything(device).await;
        let plan = rig.get(device).await.plan.unwrap();
        assert_eq!(plan.counts.add.tracks, 3);
        assert!(plan.fits && plan.figures.exact);
        let rows = rig.rows(device, Of::Plan(plan.plan_revision)).await;
        assert_eq!(rows[0].title.as_deref(), Some("Paper Kites"));
        assert_eq!(rows[0].artist.as_deref(), Some("Moss Arcade"));
        // The first sync says that the folder becomes Ritornel's.
        let refused = rig.sync(device, |_| {}).await.unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Invalid, Some("adopt".to_owned()))
        );
        let started = rig.sync(device, |ask| ask.adopt = true).await.unwrap();
        assert_eq!(rig.ended(started.job.job_id).await.0, JobState::Succeeded);
        let after = rig.ready(device).await;
        assert_eq!(after.device.setup, SyncDeviceSetup::Ready);
        let run = after.run.unwrap();
        assert_eq!(run.outcome, Some(SyncDeviceOutcome::Complete));
        assert_eq!((run.actions_done, run.actions_total), (3, 3));
        assert_eq!(run.run_id, started.run_id);
        assert_eq!(
            after.device.last_sync.unwrap().outcome,
            SyncDeviceOutcome::Complete
        );
        assert_eq!(after.facts.tracks, 3);
        assert_eq!(after.facts.albums, 1);
        let written = files(&path);
        let names: Vec<_> = written.keys().cloned().collect();
        assert_eq!(names, [1, 2, 3].map(|n| path_of(n, "Moss Arcade")));
        let marker = std::fs::read_to_string(path.join(".ritornel/root.json")).unwrap();
        assert!(marker.contains(&started.run_id.to_string().replace('-', "")));
        // Nothing is left half written.
        assert!(
            std::fs::read_dir(path.join(".ritornel/tmp"))
                .map_or(true, |mut dir| dir.next().is_none())
        );
        let done = rig.rows(device, Of::Run(started.run_id)).await;
        assert!(
            done.iter()
                .all(|row| row.state == SyncDeviceActionState::Done)
        );
        // The second plan does nothing, and its sync writes nothing but the
        // marker that names it.
        assert_eq!(after.plan.unwrap().counts, Default::default());
        let (outcome, again) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(files(&path), written);
        // Its rows took the place of the first run's.
        let expired = rig
            .client
            .call::<DevicesActions>(&SyncDeviceActionsParams {
                device_id: device,
                plan_revision: None,
                run_id: Some(started.run_id),
                kind: None,
                state: None,
                source_id: None,
                group_by: None,
                parent_id: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap_err();
        assert_eq!(
            refusal(expired),
            (ErrorCode::NotFound, Some("actions_expired".to_owned()))
        );
        // One that is Ritornel's is not adopted again.
        let refused = rig.sync(device, |ask| ask.adopt = true).await.unwrap_err();
        assert_eq!(refusal(refused).0, ErrorCode::Invalid);
        assert!(again.device.attention.reasons.is_empty());
        // It was said as it went.
        let mut told = 0;
        while let Some(event) = rig.client.try_next_event() {
            if let Event::Devices(event) = event
                && event.device_id == device
            {
                told += 1;
            }
        }
        assert!(told > 0);
        rig.server.take().unwrap().stop().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn retags_replace_files_where_they_are_unless_they_wait_for_another_day() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        let first = files(&path);
        write_album(&rig.music(), "The Moss Arcade");
        rig.scan().await;
        let found = rig
            .until(device, "planned to replace for tags", |found| {
                found
                    .plan
                    .as_ref()
                    .is_some_and(|plan| plan.counts.replace.tags.tracks == 3)
            })
            .await;
        assert_eq!(found.plan.unwrap().figures_skipping_retags.to_copy_bytes, 0);
        let started = rig
            .sync(device, |ask| ask.skip_retags = true)
            .await
            .unwrap();
        rig.ended(started.job.job_id).await;
        let skipped = rig.ready(device).await;
        assert_eq!(
            skipped.run.unwrap().outcome,
            Some(SyncDeviceOutcome::Complete)
        );
        assert_eq!(files(&path), first);
        let rows = rig.rows(device, Of::Run(started.run_id)).await;
        assert!(
            rows.iter()
                .all(|row| row.state == SyncDeviceActionState::Skipped
                    && row.error.as_ref().unwrap().code == "skip_retags")
        );
        assert_eq!(skipped.plan.unwrap().counts.replace.tags.tracks, 3);
        let (outcome, done) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        let second = files(&path);
        // A path is chosen once.
        assert!(second.keys().eq(first.keys()));
        assert!(second.iter().all(|(name, bytes)| first[name] != *bytes));
        assert_eq!(done.plan.unwrap().counts, Default::default());
    })
    .await;
}

#[tokio::test]
async fn a_changed_file_waits_for_a_choice_and_a_choice_reaches_that_file_alone() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        let first = files(&path);
        let mine = path.join(path_of(1, "Moss Arcade"));
        let theirs = path.join(path_of(2, "Moss Arcade"));
        std::fs::write(&mine, b"another file").unwrap();
        std::fs::write(&theirs, b"and another one").unwrap();
        // What is there is read as the sync begins: it is no longer the plan.
        let started = rig.sync(device, |_| {}).await.unwrap();
        let (state, error) = rig.ended(started.job.job_id).await;
        assert_eq!(
            (state, error.as_deref()),
            (JobState::Failed, Some("plan_stale"))
        );
        let found = rig.ready(device).await;
        let plan = found.plan.unwrap();
        assert_eq!(plan.counts.conflict.tracks, 2);
        assert!(reasons(&found.device).contains(&"conflict"));
        let rows = rig.rows(device, Of::Plan(plan.plan_revision)).await;
        let of = |bytes: u64| {
            let row = rows
                .iter()
                .find(|row| {
                    row.conflict
                        .as_ref()
                        .is_some_and(|c| c.device.bytes == bytes)
                })
                .unwrap();
            assert_eq!(row.reason, SyncDeviceActionReason::ChangedOnDevice);
            (row.action_id, row.conflict.clone().unwrap().signature)
        };
        let resolve = async |choices: &[(Id, String, SyncDeviceChoice)], revision: u64| {
            let choices: Vec<_> = choices
                .iter()
                .map(|(action, signature, choice)| {
                    serde_json::json!({
                        "actionId": action, "signature": signature, "choice": choice,
                    })
                })
                .collect();
            let params: ResolveSyncDeviceParams = serde_json::from_value(serde_json::json!({
                "idempotencyKey": key(), "deviceId": device, "planRevision": revision,
                "choices": choices,
            }))
            .unwrap();
            rig.client.call::<DevicesResolve>(&params).await
        };
        let (first_id, first_sign) = of(12);
        let (second_id, second_sign) = of(15);
        // A choice names the file that was shown.
        let wrong = resolve(
            &[(first_id, second_sign.clone(), SyncDeviceChoice::KeepLibrary)],
            plan.plan_revision,
        )
        .await
        .unwrap_err();
        assert_eq!(
            refusal(wrong),
            (ErrorCode::Conflict, Some("signature".to_owned()))
        );
        resolve(
            &[
                (first_id, first_sign, SyncDeviceChoice::KeepLibrary),
                (second_id, second_sign, SyncDeviceChoice::KeepDevice),
            ],
            plan.plan_revision,
        )
        .await
        .unwrap();
        let stale = resolve(&[], plan.plan_revision).await.unwrap_err();
        assert_eq!(refusal(stale).0, ErrorCode::Invalid);
        let (outcome, done) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete, "{done:#?}");
        let now = files(&path);
        assert_eq!(
            now[&path_of(1, "Moss Arcade")],
            first[&path_of(1, "Moss Arcade")]
        );
        // The device's is kept as it is, and what is wanted cannot go there.
        assert_eq!(now[&path_of(2, "Moss Arcade")], b"and another one");
        let plan = done.plan.unwrap();
        assert_eq!(plan.counts.conflict.tracks, 0);
        assert_eq!(plan.counts.blocked.tracks, 1);
        let unmanaged = rig
            .client
            .call::<DevicesUnmanaged>(&SyncDevicePageParams {
                device_id: device,
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(unmanaged.total, 1);
        assert_eq!(unmanaged.files[0].path, path_of(2, "Moss Arcade"));
    })
    .await;
}

#[tokio::test]
async fn a_file_whose_master_is_gone_stays_until_a_person_lets_it_go() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        // It is wanted no more, and its master goes from the disk: the last
        // scan does not know, and a look at the file does.
        std::fs::remove_file(rig.music().join("Tin Weather/03.mp3")).unwrap();
        rig.set(device, |set| set.sources = Some(Vec::new())).await;
        let (outcome, done) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        let left = files(&path);
        assert_eq!(
            left.keys().cloned().collect::<Vec<_>>(),
            [path_of(3, "Moss Arcade")]
        );
        let plan = done.plan.unwrap();
        let rows = rig.rows(device, Of::Plan(plan.plan_revision)).await;
        assert_eq!(rows[0].kind, SyncDeviceActionKind::Conflict);
        assert_eq!(rows[0].reason, SyncDeviceActionReason::MasterGone);
        let all = |choice: SyncDeviceChoice, revision: u64| ResolveSyncDeviceParams {
            idempotency_key: key(),
            device_id: device,
            plan_revision: revision,
            choices: Vec::new(),
            all: Some(choice),
        };
        // Skipped, it stays, and no longer stops a sync.
        rig.client
            .call::<DevicesResolve>(&all(SyncDeviceChoice::Skip, plan.plan_revision))
            .await
            .unwrap();
        let (_, skipped) = rig.synced(device, |_| {}).await;
        assert_eq!(files(&path), left);
        assert!(!reasons(&skipped.device).contains(&"conflict"));
        let revision = skipped.plan.unwrap().plan_revision;
        rig.client
            .call::<DevicesResolve>(&all(SyncDeviceChoice::KeepLibrary, revision))
            .await
            .unwrap();
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert!(files(&path).is_empty());
    })
    .await;
}

#[tokio::test]
async fn what_does_not_fit_is_cut_when_a_person_agrees() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.folder("small").await;
        rig.want_everything(device).await;
        rig.ready(device).await;
        let one = rig.get(device).await.plan.unwrap().figures.to_copy_bytes / 3;
        // Two files and no third, each rounded up to its cluster.
        let cluster = rig
            .get(device)
            .await
            .room
            .unwrap()
            .after
            .unwrap()
            .managed_bytes
            / 3;
        assert!(cluster >= one);
        rig.set(device, |set| set.limit_bytes = Some(Some(cluster * 2 + 1)))
            .await;
        let plan = rig.get(device).await.plan.unwrap();
        assert!(!plan.fits);
        assert_eq!((plan.counts.add.tracks, plan.cut.tracks), (2, 1));
        assert!(rig.get(device).await.room.unwrap().over_bytes.is_some());
        let refused = rig.sync(device, |ask| ask.adopt = true).await.unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Invalid, Some("acceptCut".to_owned()))
        );
        let (outcome, _) = rig
            .synced(device, |ask| {
                ask.adopt = true;
                ask.accept_cut = true;
            })
            .await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(files(&path).len(), 2);
        // One that is to fill what there is asks no one.
        rig.set(device, |set| set.when_full = Some(SyncDeviceWhenFull::Fill))
            .await;
        rig.synced(device, |_| {}).await;
        assert_eq!(files(&path).len(), 2);
        rig.set(device, |set| set.limit_bytes = Some(None)).await;
        rig.synced(device, |_| {}).await;
        assert_eq!(files(&path).len(), 3);
    })
    .await;
}

#[tokio::test]
async fn rows_are_grouped_filtered_and_paged_and_formats_are_on_offer() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, _) = rig.folder("car").await;
        rig.want_everything(device).await;
        let revision = rig.ready(device).await.plan.unwrap().plan_revision;
        let ask = async |change: &dyn Fn(&mut SyncDeviceActionsParams)| {
            let mut params = SyncDeviceActionsParams {
                device_id: device,
                plan_revision: Some(revision),
                run_id: None,
                kind: None,
                state: None,
                source_id: None,
                group_by: None,
                parent_id: None,
                offset: 0,
                limit: 500,
            };
            change(&mut params);
            rig.client.call::<DevicesActions>(&params).await
        };
        for by in [
            SyncDeviceGroupBy::Album,
            SyncDeviceGroupBy::Artist,
            SyncDeviceGroupBy::Source,
        ] {
            let found = ask(&|params| params.group_by = Some(by)).await.unwrap();
            assert_eq!(found.total, 1);
            let SyncDeviceRow::Group(group) = &found.rows[0] else {
                panic!("a group");
            };
            assert_eq!(group.tracks, 3);
            assert_eq!(group.kind, Some(SyncDeviceActionKind::Add));
            if by == SyncDeviceGroupBy::Album {
                assert_eq!(group.title.as_deref(), Some("Tin Weather"));
                assert_eq!(group.album_tracks, Some(3));
            }
            let inside = ask(&|params| {
                params.group_by = Some(by);
                params.parent_id = Some(group.group_id.clone());
                params.offset = 1;
                params.limit = 1;
            })
            .await
            .unwrap();
            assert_eq!((inside.total, inside.offset, inside.rows.len()), (3, 1, 1));
        }
        let none = ask(&|params| params.kind = Some(SyncDeviceActionKind::Remove))
            .await
            .unwrap();
        assert_eq!(none.total, 0);
        let mine = ask(&|params| params.source_id = Some(everything().source_id))
            .await
            .unwrap();
        assert_eq!(mine.total, 3);
        for wrong in [
            ask(&|params| params.limit = 501).await,
            ask(&|params| params.run_id = Some(device)).await,
            ask(&|params| params.plan_revision = None).await,
        ] {
            assert_eq!(refusal(wrong.unwrap_err()).0, ErrorCode::Invalid);
        }
        let stale = ask(&|params| params.plan_revision = Some(revision + 1)).await;
        assert_eq!(refusal(stale.unwrap_err()).0, ErrorCode::PlanStale);
        let formats = rig
            .client
            .call::<DevicesFormats>(&SyncDeviceParams { device_id: device })
            .await
            .unwrap()
            .formats;
        // FLAC as it is needs no encoder. The rest are what this machine has.
        assert!(
            formats
                .iter()
                .any(|offer| offer.estimated_bytes > 0 && offer.fits)
        );
    })
    .await;
}

#[tokio::test]
async fn settings_a_device_cannot_have_are_refused_and_a_folder_is_one_device() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.folder("car").await;
        let refused = async |change: &dyn Fn(&mut SetSyncDeviceParams)| {
            let mut params = settings(device);
            change(&mut params);
            refusal(rig.client.call::<DevicesSet>(&params).await.unwrap_err())
        };
        let field = |name: &str| (ErrorCode::Invalid, Some(name.to_owned()));
        assert_eq!(refused(&|_| {}).await.0, ErrorCode::Invalid);
        assert_eq!(
            refused(&|set| set.on_connect = Some(SyncDeviceOnConnect::Sync)).await,
            field("onConnect")
        );
        assert_eq!(
            refused(&|set| set.scrobble_plays = Some(true)).await,
            field("scrobblePlays")
        );
        assert_eq!(
            refused(&|set| set.cover_px = Some(Some(7))).await,
            field("coverPx")
        );
        assert_eq!(
            refused(&|set| set.name = Some("  ".to_owned())).await,
            field("name")
        );
        assert_eq!(
            refused(&|set| set.icon_key = Some(Some("No Such".to_owned()))).await,
            field("iconKey")
        );
        let artists = || SyncDeviceSourceSpec {
            list: ListKind::Artists,
            ..everything()
        };
        assert_eq!(
            refused(&|set| set.sources = Some(vec![artists()])).await,
            field("sources")
        );
        assert_eq!(
            refused(&|set| set.sources = Some(vec![everything(), everything()])).await,
            field("sources")
        );
        // Sent again, a command changes nothing more.
        let mut params = settings(device);
        params.name = Some("The car".to_owned());
        rig.client.call::<DevicesSet>(&params).await.unwrap();
        rig.set(device, |set| set.name = Some("Another".to_owned()))
            .await;
        let again = rig.client.call::<DevicesSet>(&params).await.unwrap();
        assert_eq!(again.device.name, "Another");
        params.name = Some("Other params".to_owned());
        let mismatch = rig.client.call::<DevicesSet>(&params).await.unwrap_err();
        assert_eq!(refusal(mismatch).0, ErrorCode::IdempotencyMismatch);
        // What a folder may not be.
        let add = async |path: &Path| {
            rig.client
                .call::<DevicesAddFolder>(&AddSyncFolderParams {
                    idempotency_key: key(),
                    path: path.to_str().unwrap().to_owned(),
                    name: "Other".to_owned(),
                    purpose: None,
                })
                .await
        };
        for bad in [
            rig.music(),
            rig.music().join("Tin Weather"),
            rig.scratch.data_dir(),
            rig.scratch.0.clone(),
            rig.scratch.0.join("missing"),
        ] {
            assert_eq!(
                refusal(add(&bad).await.unwrap_err()),
                field("path"),
                "{bad:?}"
            );
        }
        assert_eq!(
            refusal(add(&path).await.unwrap_err()),
            (ErrorCode::Conflict, Some("folder_taken".to_owned()))
        );
        // Ignored, it is neither read nor synced.
        rig.set(device, |set| set.ignored = Some(true)).await;
        let found = rig.get(device).await;
        assert_eq!(found.device.setup, SyncDeviceSetup::Ignored);
        rig.set(device, |set| set.ignored = Some(false)).await;
        assert_eq!(rig.ready(device).await.device.setup, SyncDeviceSetup::New);
        let missing = rig
            .client
            .call::<DevicesGet>(&SyncDeviceParams {
                device_id: Id::from_bytes([9; 16]),
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(missing).0, ErrorCode::NotFound);
    })
    .await;
}

#[tokio::test]
async fn a_path_is_shown_to_those_who_manage_folders_and_each_call_needs_its_permission() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        let with = async |permissions: &[Permission]| {
            let permissions = PermissionSet::from_slice(permissions);
            let (outgoing, incoming) = rig.server().connect_in_memory_with(permissions);
            greeted(Client::over_memory(outgoing, incoming)).await
        };
        let get = async |client: &Client| {
            client
                .call::<DevicesGet>(&SyncDeviceParams { device_id: device })
                .await
        };
        let reader = with(&[Permission::LibraryRead]).await;
        let found = get(&reader).await.unwrap();
        assert_eq!(found.facts.path, None);
        let name = scratch_name(&rig);
        assert!(!serde_json::to_string(&found).unwrap().contains(&name));
        let manager = with(&[Permission::LibraryRead, Permission::FoldersManage]).await;
        let found = get(&manager).await.unwrap();
        assert!(is_at(&found, &path));
        let add = AddSyncFolderParams {
            idempotency_key: key(),
            path: path.to_str().unwrap().to_owned(),
            name: "Other".to_owned(),
            purpose: None,
        };
        let writer = with(&[Permission::LibraryRead, Permission::LibraryWrite]).await;
        for client in [&reader, &writer, &manager] {
            let refused = client.call::<DevicesAddFolder>(&add).await.unwrap_err();
            assert_eq!(refusal(refused).0, ErrorCode::Forbidden);
        }
        let refused = reader
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap_err();
        assert_eq!(refusal(refused).0, ErrorCode::Forbidden);
        let refused = with(&[])
            .await
            .call::<DevicesList>(&NoParams {})
            .await
            .unwrap_err();
        assert_eq!(refusal(refused).0, ErrorCode::Forbidden);
        // Writing is enough for everything that takes no path.
        writer
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap();
    })
    .await;
}

// ------------------------------------------------------------- cut short

/// A hook that does `what` at the first point that `is` the one.
fn once_at(
    is: impl Fn(RunPoint) -> bool + Send + Sync + 'static,
    what: impl Fn() -> bool + Send + Sync + 'static,
) -> RunHook {
    let done = AtomicBool::new(false);
    Arc::new(move |point| {
        if is(point) && !done.swap(true, Ordering::SeqCst) {
            return what();
        }
        true
    })
}

#[tokio::test]
async fn a_device_pulled_in_the_middle_is_cut_off_and_the_next_sync_does_the_rest() {
    bounded(async {
        let (gone, sessions) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        let pull = Arc::clone(&gone);
        let hook = once_at(
            |point| point == RunPoint::BeforeAction(1),
            move || {
                pull.store(true, Ordering::SeqCst);
                true
            },
        );
        let run = Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(held::Held {
                    gone: Arc::clone(&gone),
                    held: Arc::clone(&sessions),
                    ..held::Held::default()
                })]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let rig = Rig::with(run, Some(hook)).await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        let started = rig.sync(device, |ask| ask.adopt = true).await.unwrap();
        while !gone.load(Ordering::SeqCst) {
            tick().await;
        }
        rig.machine.unplug();
        let (state, error) = rig.ended(started.job.job_id).await;
        assert_eq!(
            (state, error.as_deref()),
            (JobState::Failed, Some("cut_off"))
        );
        let found = rig
            .until(device, "away", |found| {
                !found.device.connection.attached
                    && found.device.activity == SyncDeviceActivity::Idle
            })
            .await;
        assert_eq!(found.run.unwrap().outcome, Some(SyncDeviceOutcome::CutOff));
        assert!(reasons(&found.device).contains(&"sync_cut_off"));
        let rows = rig.rows(device, Of::Run(started.run_id)).await;
        assert!(
            rows.iter()
                .any(|row| row.state == SyncDeviceActionState::InDoubt)
        );
        // It is still said what the next sync would do, as far as is known.
        assert_eq!(found.plan.unwrap().basis, SyncDeviceBasis::LastSeen);
        // Back where it was, what landed is found and the rest is sent.
        gone.store(false, Ordering::SeqCst);
        rig.machine.plug(&root, "1234-ABCD");
        let back = rig.ready(device).await;
        assert_eq!(back.plan.unwrap().counts.add.tracks, 2);
        assert_eq!(back.facts.tracks, 1);
        // Nothing holds it open between one thing and the next, so that its
        // person may eject it.
        assert_eq!(sessions.load(Ordering::SeqCst), 0);
        let (outcome, done) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(sessions.load(Ordering::SeqCst), 0);
        assert_eq!(done.run.unwrap().actions_done, 2);
        assert_eq!(files(&root).len(), 3);
    })
    .await;
}

#[tokio::test]
async fn a_crash_in_the_middle_leaves_a_window_in_doubt_and_the_device_settles_it() {
    bounded(async {
        // After the first file is on the device, before that is written down.
        let hook = once_at(|point| point == RunPoint::AfterAction(0), || false);
        let mut rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.folder("car").await;
        rig.want_everything(device).await;
        let started = rig.sync(device, |ask| ask.adopt = true).await.unwrap();
        rig.until(device, "crashed", |_| files(&path).len() == 1)
            .await;
        rig.restart().await;
        // The job that is put back finds its run closed.
        let (state, _) = rig.ended(started.job.job_id).await;
        assert_eq!(state, JobState::Failed);
        let found = rig.ready(device).await;
        assert_eq!(found.run.unwrap().outcome, Some(SyncDeviceOutcome::CutOff));
        assert_eq!(found.facts.tracks, 1);
        assert_eq!(found.plan.unwrap().counts.add.tracks, 2);
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(files(&path).len(), 3);
    })
    .await;
}

#[tokio::test]
async fn a_crash_as_a_run_finishes_is_told_by_its_marker() {
    for at in [RunPoint::MarkerWritten, RunPoint::MarkerExpected] {
        bounded(async {
            let hook = once_at(move |point| point == at, || false);
            let mut rig = Rig::with(Run::default(), Some(hook)).await;
            let (device, path) = rig.folder("car").await;
            rig.want_everything(device).await;
            let started = rig.sync(device, |ask| ask.adopt = true).await.unwrap();
            let marker = path.join(".ritornel/root.json");
            let named = started.run_id.to_string().replace('-', "");
            if at == RunPoint::MarkerWritten {
                rig.until(device, "marked", |_| {
                    std::fs::read_to_string(&marker).is_ok_and(|text| text.contains(&named))
                })
                .await;
            } else {
                rig.until(device, "copied", |found| {
                    files(&path).len() == 3
                        && found.run.as_ref().is_some_and(|run| run.actions_done == 3)
                })
                .await;
            }
            rig.restart().await;
            let found = rig.ready(device).await;
            let expected = if at == RunPoint::MarkerWritten {
                SyncDeviceOutcome::Complete
            } else {
                SyncDeviceOutcome::CutOff
            };
            assert_eq!(found.run.unwrap().outcome, Some(expected));
            assert!(!reasons(&found.device).contains(&"record_behind"));
            assert_eq!(found.plan.unwrap().counts, Default::default());
            assert_eq!(found.facts.tracks, 3);
        })
        .await;
    }
}

#[tokio::test]
async fn what_cannot_be_written_is_said_and_a_run_that_did_the_rest_stays_one_that_did() {
    bounded(async {
        // Something is put where the second file goes, after it was planned.
        let folder: Arc<Mutex<Option<PathBuf>>> = Arc::default();
        let at = Arc::clone(&folder);
        let hook = once_at(
            |point| point == RunPoint::BeforeAction(1),
            move || {
                let path = at.lock().unwrap().clone().unwrap();
                std::fs::write(path.join(path_of(2, "Moss Arcade")), b"in the way").unwrap();
                true
            },
        );
        let mut rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.folder("car").await;
        *folder.lock().unwrap() = Some(path.clone());
        rig.want_everything(device).await;
        let started = rig.sync(device, |ask| ask.adopt = true).await.unwrap();
        assert_eq!(rig.ended(started.job.job_id).await.0, JobState::Succeeded);
        let found = rig.ready(device).await;
        assert_eq!(
            found.run.unwrap().outcome,
            Some(SyncDeviceOutcome::FailedInPart)
        );
        assert!(reasons(&found.device).contains(&"sync_failed_in_part"));
        let rows = rig.rows(device, Of::Run(started.run_id)).await;
        let failed: Vec<_> = rows
            .iter()
            .filter(|row| row.state == SyncDeviceActionState::Failed)
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].error.as_ref().unwrap().code, "path_taken");
        let now = files(&path);
        assert_eq!(now.len(), 3);
        assert_eq!(now[&path_of(2, "Moss Arcade")], b"in the way");
        // Its marker names it, and the next read takes it for no other.
        rig.restart().await;
        let found = rig.ready(device).await;
        assert_eq!(
            found.run.unwrap().outcome,
            Some(SyncDeviceOutcome::FailedInPart)
        );
        assert!(!reasons(&found.device).contains(&"record_behind"));
        let plan = found.plan.unwrap();
        assert_eq!((plan.counts.add.tracks, plan.counts.blocked.tracks), (0, 1));
        std::fs::remove_file(path.join(path_of(2, "Moss Arcade"))).unwrap();
        // The folder is always there, so it is read as the sync begins.
        let started = rig.sync(device, |_| {}).await.unwrap();
        rig.ended(started.job.job_id).await;
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(files(&path).len(), 3);
    })
    .await;
}

#[tokio::test]
async fn a_sync_cancelled_before_it_begins_lets_its_device_go() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.folder("car").await;
        rig.want_everything(device).await;
        // The two race, and whichever wins the device is let go.
        for _ in 0..5 {
            let Ok(started) = rig.sync(device, |ask| ask.adopt = true).await else {
                break;
            };
            rig.client
                .cancel_job(key(), started.job.job_id)
                .await
                .unwrap();
            let (state, _) = rig.ended(started.job.job_id).await;
            assert!(matches!(state, JobState::Cancelled | JobState::Succeeded));
            let found = rig.ready(device).await;
            if found.device.setup == SyncDeviceSetup::Ready {
                break;
            }
        }
        let adopt = rig.get(device).await.device.setup == SyncDeviceSetup::New;
        let (outcome, _) = rig.synced(device, |ask| ask.adopt = adopt).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(files(&path).len(), 3);
    })
    .await;
}

#[tokio::test]
async fn a_run_that_is_stopped_leaves_nothing_half_written_and_holds_its_device_until_then() {
    bounded(async {
        let (reached, go) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (here, on) = (Arc::clone(&reached), Arc::clone(&go));
        let hook = once_at(
            |point| point == RunPoint::BeforeAction(1),
            move || {
                here.store(true, Ordering::SeqCst);
                while !on.load(Ordering::SeqCst) {
                    // sleep: the test says when to go on.
                    std::thread::sleep(Duration::from_millis(5));
                }
                true
            },
        );
        let rig = Rig::with(Run::default(), Some(hook)).await;
        rig.machine.plug(&rig.scratch.0.join("card"), "CARD");
        std::fs::create_dir_all(rig.scratch.0.join("card")).unwrap();
        let (device, path) = rig.folder("card/Sync").await;
        rig.want_everything(device).await;
        let started = rig.sync(device, |ask| ask.adopt = true).await.unwrap();
        while !reached.load(Ordering::SeqCst) {
            tick().await;
        }
        let during = rig.get(device).await;
        assert_eq!(during.device.activity, SyncDeviceActivity::Syncing);
        // While its writer runs, nothing else is done with it.
        let busy = (ErrorCode::Conflict, Some("busy".to_owned()));
        let second = rig
            .client
            .call::<DevicesSync>(&SyncDeviceSyncParams {
                idempotency_key: key(),
                device_id: device,
                plan_revision: during.plan.unwrap().plan_revision,
                adopt: false,
                accept_cut: false,
                skip_retags: false,
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(second), busy);
        let eject = rig
            .client
            .call::<DevicesEject>(&command(device))
            .await
            .unwrap_err();
        assert_eq!(refusal(eject), busy);
        let forget = rig
            .client
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap_err();
        assert_eq!(refusal(forget), busy);
        rig.client
            .cancel_job(key(), started.job.job_id)
            .await
            .unwrap();
        // Asked to stop, it is held still.
        let forget = rig
            .client
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap_err();
        assert_eq!(refusal(forget), busy);
        go.store(true, Ordering::SeqCst);
        assert_eq!(rig.ended(started.job.job_id).await.0, JobState::Cancelled);
        let found = rig.ready(device).await;
        assert_eq!(found.run.unwrap().outcome, Some(SyncDeviceOutcome::Stopped));
        assert_eq!(files(&path).len(), 1);
        assert!(!path.join(".ritornel/tmp/1.part").exists());
        let rows = rig.rows(device, Of::Run(started.run_id)).await;
        let count = |state| rows.iter().filter(|row| row.state == state).count();
        assert_eq!(count(SyncDeviceActionState::Done), 1);
        assert_eq!(count(SyncDeviceActionState::Skipped), 2);
        // The same key again answers with the same run.
        rig.client
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap();
    })
    .await;
}

// ------------------------------------------------------------ what it stands on

#[tokio::test]
async fn a_record_that_is_behind_its_device_writes_nothing_until_a_person_begins_again() {
    bounded(async {
        let mut rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        let first = files(&path);
        rig.server.take().unwrap().stop().await.unwrap();
        // A library put back to before the last run: the marker names one it
        // does not hold.
        let marker = path.join(".ritornel/root.json");
        let text = std::fs::read_to_string(&marker).unwrap();
        let at = text.find("\"run\":\"").unwrap() + 7;
        let other = format!("{}{}{}", &text[..at], "0f".repeat(16), &text[at + 32..]);
        std::fs::write(&marker, other).unwrap();
        let server = start(&rig.scratch, Rig::run(Run::default(), &rig.machine, None)).await;
        rig.client = owner(&server).await;
        rig.server = Some(server);
        let found = rig.ready(device).await;
        assert!(reasons(&found.device).contains(&"record_behind"));
        // What is there is none of Ritornel's, and is left.
        let plan = found.plan.unwrap();
        assert_eq!(plan.counts.blocked.tracks, 3);
        let refused = rig.sync(device, |_| {}).await.unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Invalid, Some("adopt".to_owned()))
        );
        let (outcome, begun) = rig.synced(device, |ask| ask.adopt = true).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(files(&path), first);
        assert!(begun.device.attention.reasons.is_empty(), "{begun:#?}");
        // Its sources and its settings are as they were.
        assert_eq!(begun.sources.len(), 1);
        assert_eq!(begun.facts.tracks, 0);
        // And one whose marker is gone begins again as well.
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        rig.restart().await;
        let found = rig.ready(device).await;
        assert!(reasons(&found.device).contains(&"storage_changed"));
        let (outcome, _) = rig.synced(device, |ask| ask.adopt = true).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(files(&path).len(), 3);
    })
    .await;
}

#[tokio::test]
async fn a_folder_that_moved_is_bound_again_by_its_marker() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        let moved = rig.scratch.0.join("moved");
        std::fs::rename(&path, &moved).unwrap();
        rig.machine.say();
        let away = rig
            .until(device, "away", |found| !found.device.connection.attached)
            .await;
        assert_eq!(
            away.device.connection.problem.unwrap().reason,
            SyncDeviceProblemReason::RootUnbound
        );
        assert_eq!(rig.add(&moved, "Moved").await, device);
        let found = rig.ready(device).await;
        assert_eq!(found.device.name, "Moved");
        assert_eq!(found.plan.unwrap().counts, Default::default());
        // A copy of it is not a second place it is at.
        let copy = rig.scratch.0.join("copy");
        std::fs::create_dir_all(copy.join(".ritornel")).unwrap();
        std::fs::copy(
            moved.join(".ritornel/root.json"),
            copy.join(".ritornel/root.json"),
        )
        .unwrap();
        let refused = rig
            .client
            .call::<DevicesAddFolder>(&AddSyncFolderParams {
                idempotency_key: key(),
                path: copy.to_str().unwrap().to_owned(),
                name: "Copy".to_owned(),
                purpose: None,
            })
            .await
            .unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Invalid, Some("path".to_owned()))
        );
    })
    .await;
}

#[tokio::test]
async fn forgetting_a_folder_takes_its_marker_and_leaves_its_files() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        let before = files(&path);
        let forget = command(device);
        rig.client.call::<DevicesForget>(&forget).await.unwrap();
        // Sent again, it is the same.
        rig.client.call::<DevicesForget>(&forget).await.unwrap();
        assert!(rig.list().await.is_empty());
        assert_eq!(files(&path), before);
        assert!(!path.join(".ritornel").exists());
        // Given again it is another device, whose files are not Ritornel's.
        let again = rig.add(&path, "car").await;
        assert_ne!(again, device);
        rig.want_everything(again).await;
        let found = rig.ready(again).await;
        assert_eq!(found.plan.unwrap().counts.blocked.tracks, 3);
    })
    .await;
}

#[tokio::test]
async fn a_folder_that_is_synced_when_the_library_changes_is_and_stops_at_a_breaker() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        rig.set(device, |set| {
            set.on_library_change = Some(SyncDeviceOnLibraryChange::Sync);
        })
        .await;
        let first = files(&path);
        write_album(&rig.music(), "The Moss Arcade");
        rig.scan().await;
        rig.until(device, "synced by itself", |found| {
            let now = files(&path);
            found.device.activity == SyncDeviceActivity::Idle
                && now.len() == 3
                && now.iter().all(|(name, bytes)| first[name] != *bytes)
                && found.run.as_ref().and_then(|run| run.outcome)
                    == Some(SyncDeviceOutcome::Complete)
        })
        .await;
        // A conflict waits for a person, and nothing starts by itself.
        std::fs::write(path.join(path_of(1, "Moss Arcade")), b"mine now").unwrap();
        let before = rig.get(device).await.run.unwrap().run_id;
        write_album(&rig.music(), "Those Moss Arcade");
        rig.scan().await;
        let found = rig
            .until(device, "waiting", |found| {
                found.device.activity == SyncDeviceActivity::Idle
                    && reasons(&found.device).contains(&"conflict")
                    && found
                        .plan
                        .as_ref()
                        .is_some_and(|plan| plan.counts.replace.tags.tracks == 2)
            })
            .await;
        assert_eq!(found.run.unwrap().run_id, before);
    })
    .await;
}

// --------------------------------------------------------------- the player

/// A player of this test's, on a volume of its own.
fn player(rig: &Rig) -> PathBuf {
    let root = rig.scratch.0.join("PLAYER");
    std::fs::create_dir_all(root.join(".rockbox")).unwrap();
    std::fs::write(
        root.join(".rockbox/rockbox-info.txt"),
        "Target: ipodvideo\nVersion: 4.0-invented\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".rockbox/config.cfg"),
        "play log: on\ntagcache_autoupdate: on\n",
    )
    .unwrap();
    root
}

async fn plugged(rig: &Rig) -> (Id, PathBuf) {
    let root = player(rig);
    rig.machine.plug(&root, "1234-ABCD");
    let device = loop {
        if let Some(device) = rig.list().await.first() {
            break device.device_id;
        }
        tick().await;
    };
    (device, root)
}

/// A line of a player's log: a track heard to its end.
fn log_line(root: &Path, seconds: i64, number: usize) {
    use std::io::Write;
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(".rockbox/playback.log"))
        .unwrap();
    let path = path_of(number, "Moss Arcade");
    writeln!(log, "{seconds}:240000:240000:/<HDD0>/{path}").unwrap();
}

/// Waits for the second after this one: a log has no less, and a file that
/// was written in its line's second is not known to be the older.
async fn next_second() {
    use ritornel_engine::Clock;
    let now = SystemClock.now_ms().div_euclid(1000);
    while SystemClock.now_ms().div_euclid(1000) == now {
        tick().await;
    }
}

/// What a player's clock writes for now: its wall clock as if it were UTC.
fn wall_now() -> i64 {
    use ritornel_engine::{Clock, Timekeeper};
    let now = SystemClock.now_ms();
    let zone = ritornel_engine::SystemTimekeeper.zone();
    let local = zone
        .as_deref()
        .and_then(|zone| ritornel_engine::local_time(now, zone));
    now.div_euclid(1000) + local.map_or(0, |local| local.offset_minutes * 60)
}

#[tokio::test]
async fn a_player_is_found_set_up_synced_read_back_and_ejected() {
    bounded(async {
        let rig = Rig::new().await;
        let root = player(&rig);
        // Plays from before Ritornel, of a file it never wrote.
        std::fs::write(
            root.join(".rockbox/playback.log"),
            format!(
                "# Started\n1700000000:1000:1000:/Music/Old/Song.mp3\n\
                 946684800:1000:1000:/{}\n",
                path_of(2, "Moss Arcade")
            ),
        )
        .unwrap();
        let (device, root) = plugged(&rig).await;
        let new = rig.ready(device).await;
        assert_eq!(new.device.setup, SyncDeviceSetup::New);
        assert_eq!(new.facts.model.as_deref(), Some("ipodvideo"));
        assert_eq!(new.facts.filesystem.as_deref(), Some("msdos"));
        assert!(new.capabilities.plays && new.capabilities.eject);
        let first = new.plan.unwrap().first_plays.unwrap();
        assert_eq!((first.read, first.matched, first.to_scrobble), (2, 0, 0));
        // Nothing of its log is kept before its first sync.
        assert_eq!(new.plays.unwrap().count, 0);
        rig.want_everything(device).await;
        // A sync of a plan that no longer stands sets nothing up.
        let mine = root.join(path_of(3, "Moss Arcade"));
        std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
        std::fs::write(&mine, b"mine").unwrap();
        let started = rig.sync(device, |ask| ask.adopt = true).await.unwrap();
        let (state, error) = rig.ended(started.job.job_id).await;
        assert_eq!(
            (state, error.as_deref()),
            (JobState::Failed, Some("plan_stale"))
        );
        let still = rig.ready(device).await;
        assert_eq!(still.device.setup, SyncDeviceSetup::New);
        assert_eq!(still.plays.unwrap().count, 0);
        assert!(!root.join(".ritornel").exists());
        std::fs::remove_file(&mine).unwrap();
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        rig.machine.plug(&root, "1234-ABCD");
        let (outcome, found) = rig.synced(device, |ask| ask.adopt = true).await;
        assert_eq!(outcome, SyncDeviceOutcome::Complete);
        assert_eq!(files(&root).len(), 3);
        // Its plays were kept before anything was written to it: the line of
        // a path that Ritornel has written since is of no file of Ritornel's.
        assert_eq!(found.plays.unwrap().count, 2);
        // Away, what it would do is as it was when last seen.
        rig.machine.unplug();
        let away = rig
            .until(device, "away", |found| !found.device.connection.attached)
            .await;
        assert_eq!(away.room.unwrap().basis, SyncDeviceBasis::LastSeen);
        assert_eq!(away.facts.tracks, 3);
        let refused = rig
            .client
            .call::<DevicesEject>(&command(device))
            .await
            .unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Unavailable, Some("not_attached".to_owned()))
        );
        next_second().await;
        log_line(&root, wall_now(), 1);
        rig.machine.plug(&root, "1234-ABCD");
        rig.until(device, "read back", |found| {
            found.plays.as_ref().is_some_and(|plays| plays.count == 3)
        })
        .await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&SyncDevicePageParams {
                device_id: device,
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 3);
        assert_eq!(plays.plays[0].title.as_deref(), Some("Paper Kites"));
        // Nothing on a Rockbox volume shows its clock, so none is sent.
        assert!(matches!(
            plays.plays[0].delivery,
            SyncDeviceDelivery::NotSent {
                why: SyncDeviceNotSent::ClockUnchecked
            }
        ));
        for (play, path) in plays.plays[1..]
            .iter()
            .zip([path_of(2, "Moss Arcade"), "Music/Old/Song.mp3".to_owned()])
        {
            assert_eq!(play.path.as_deref(), Some(path.as_str()));
            assert_eq!(
                play.delivery,
                SyncDeviceDelivery::NotSent {
                    why: SyncDeviceNotSent::Unmatched
                }
            );
        }
        // Read again, the same log adds nothing.
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        rig.machine.plug(&root, "1234-ABCD");
        assert_eq!(rig.ready(device).await.plays.unwrap().count, 3);
        // Ejected only when nothing else uses it, and then it is away.
        rig.machine.in_use.store(true, Ordering::SeqCst);
        let refused = rig
            .client
            .call::<DevicesEject>(&command(device))
            .await
            .unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Conflict, Some("busy".to_owned()))
        );
        assert!(rig.get(device).await.device.connection.attached);
        rig.machine.in_use.store(false, Ordering::SeqCst);
        rig.ready(device).await;
        let eject = command(device);
        rig.client.call::<DevicesEject>(&eject).await.unwrap();
        assert!(!rig.get(device).await.device.connection.attached);
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
        rig.client.call::<DevicesEject>(&eject).await.unwrap();
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
        // Nothing of the player's own was touched.
        assert!(root.join(".rockbox/rockbox-info.txt").exists());
    })
    .await;
}

#[tokio::test]
async fn a_player_is_synced_as_it_is_attached_where_it_is_set_to_and_never_before_it_is_set_up() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        rig.set(device, |set| {
            set.on_connect = Some(SyncDeviceOnConnect::Sync)
        })
        .await;
        let replug = async || {
            rig.machine.unplug();
            rig.until(device, "away", |found| !found.device.connection.attached)
                .await;
            rig.machine.plug(&root, "1234-ABCD");
        };
        replug().await;
        let found = rig.ready(device).await;
        assert!(found.run.is_none() && files(&root).is_empty());
        rig.synced(device, |ask| ask.adopt = true).await;
        std::fs::remove_file(root.join(path_of(2, "Moss Arcade"))).unwrap();
        replug().await;
        rig.until(device, "made whole", |found| {
            files(&root).len() == 3 && found.device.activity == SyncDeviceActivity::Idle
        })
        .await;
        // Where it is only to ask, it asks.
        rig.set(device, |set| {
            set.on_connect = Some(SyncDeviceOnConnect::Ask)
        })
        .await;
        std::fs::remove_file(root.join(path_of(2, "Moss Arcade"))).unwrap();
        replug().await;
        let found = rig.ready(device).await;
        assert!(reasons(&found.device).contains(&"ask_to_sync"));
        assert_eq!(files(&root).len(), 2);
        // Another player's volume is not this one, and a forgotten one is not
        // new until it has been away.
        rig.client
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap();
        rig.machine.say();
        tick().await;
        assert!(rig.list().await.is_empty());
        rig.machine.unplug();
        rig.machine.say();
        rig.machine.plug(&root, "1234-ABCD");
        loop {
            let devices = rig.list().await;
            if let Some(again) = devices.first() {
                assert_ne!(again.device_id, device);
                assert_eq!(again.setup, SyncDeviceSetup::New);
                break;
            }
            // Looked at between the two, or not.
            rig.machine.unplug();
            tick().await;
            rig.machine.plug(&root, "1234-ABCD");
            tick().await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_folder_on_a_card_follows_it_to_wherever_that_is_mounted() {
    bounded(async {
        let rig = Rig::new().await;
        let card = rig.scratch.0.join("one");
        std::fs::create_dir_all(card.join("Sync")).unwrap();
        rig.machine.plug(&card, "CARD");
        let device = rig.add(&card.join("Sync"), "card").await;
        rig.want_everything(device).await;
        let found = rig.ready(device).await;
        assert!(found.capabilities.removable && found.capabilities.eject);
        rig.synced(device, |ask| ask.adopt = true).await;
        rig.machine.unplug();
        let away = rig
            .until(device, "away", |found| !found.device.connection.attached)
            .await;
        assert_eq!(away.device.connection.problem, None);
        let other = rig.scratch.0.join("two");
        std::fs::rename(&card, &other).unwrap();
        rig.machine.plug(&other, "CARD");
        let found = rig.ready(device).await;
        assert!(is_at(&found, &other.join("Sync")));
        assert_eq!(found.plan.unwrap().counts, Default::default());
        // Another card there is not it.
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        rig.machine.plug(&other, "ANOTHER");
        tick().await;
        assert!(!rig.get(device).await.device.connection.attached);
    })
    .await;
}

// ------------------------------------------------------- plays sent outward

/// Rockbox in the test's hands: its clock shows where it is told to, and it is
/// pulled when it is told to be.
mod held {
    use ritornel_device::{
        Authority, ClockPair, Close, Description, DeviceDriver, DeviceError, DeviceSession,
        Expected, InventoryPage, InventoryScope, Marker, Object, ObjectKey, PlayLine, PlayLog,
        Probe, Progress, Put, Result, Sidecars, Signature, Storage,
    };

    use super::*;

    #[derive(Debug, Default)]
    pub(super) struct Held {
        pub(super) inner: ritornel_device_rockbox::RockboxDriver,
        pub(super) clock: bool,
        pub(super) gone: Arc<AtomicBool>,
        /// How many sessions hold it.
        pub(super) held: Arc<AtomicU64>,
    }

    struct Session {
        inner: Option<Box<dyn DeviceSession>>,
        clock: bool,
        gone: Arc<AtomicBool>,
        held: Arc<AtomicU64>,
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.held.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Session {
        fn there(&mut self) -> Result<&mut dyn DeviceSession> {
            if self.gone.load(Ordering::SeqCst) {
                return Err(DeviceError::Detached);
            }
            match &mut self.inner {
                Some(inner) => Ok(inner.as_mut()),
                None => Err(DeviceError::Detached),
            }
        }
    }

    impl DeviceDriver for Held {
        fn description(&self) -> Description {
            self.inner.description()
        }
        fn recognises(&self, volume: &Volume) -> bool {
            self.inner.recognises(volume)
        }
        fn open(&self, volume: &Volume) -> Result<Box<dyn DeviceSession>> {
            if self.gone.load(Ordering::SeqCst) {
                return Err(DeviceError::Detached);
            }
            let inner = self.inner.open(volume)?;
            self.held.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(Session {
                inner: Some(inner),
                clock: self.clock,
                gone: Arc::clone(&self.gone),
                held: Arc::clone(&self.held),
            }))
        }
        fn play_lines(&self, name: &str, bytes: &[u8]) -> Vec<PlayLine> {
            self.inner.play_lines(name, bytes)
        }
    }

    impl DeviceSession for Session {
        fn probe(&mut self) -> Result<Probe> {
            use ritornel_engine::Clock;
            let mut probe = self.there()?.probe()?;
            probe.clock = self.clock.then(|| ClockPair {
                device_ms: wall_now() * 1000,
                host_ms: SystemClock.now_ms(),
            });
            Ok(probe)
        }
        fn inventory(
            &mut self,
            scope: &InventoryScope,
            cursor: Option<u64>,
        ) -> Result<InventoryPage> {
            self.there()?.inventory(scope, cursor)
        }
        fn stat(&mut self, keys: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
            self.there()?.stat(keys)
        }
        fn read_range(&mut self, key: &ObjectKey, offset: u64, len: usize) -> Result<Vec<u8>> {
            self.there()?.read_range(key, offset, len)
        }
        fn signature(&mut self, key: &ObjectKey) -> Result<Signature> {
            self.there()?.signature(key)
        }
        fn whole(&mut self, key: &ObjectKey) -> Result<Expected> {
            self.there()?.whole(key)
        }
        fn play_logs(&mut self) -> Result<Vec<PlayLog>> {
            self.there()?.play_logs()
        }
        fn read_play_log(&mut self, name: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
            self.there()?.read_play_log(name, offset, len)
        }
        fn storage(&mut self) -> Result<Storage> {
            self.there()?.storage()
        }
        fn read_marker(&mut self, marker: Marker) -> Result<Option<String>> {
            self.there()?.read_marker(marker)
        }
        fn put(
            &mut self,
            authority: &Authority,
            put: Put<'_>,
            progress: &dyn Progress,
        ) -> Result<Object> {
            self.there()?.put(authority, put, progress)
        }
        fn delete(
            &mut self,
            authority: &Authority,
            key: &ObjectKey,
            signature: Signature,
        ) -> Result<()> {
            self.there()?.delete(authority, key, signature)
        }
        fn write_marker(
            &mut self,
            authority: &Authority,
            marker: Marker,
            text: &str,
        ) -> Result<()> {
            self.there()?.write_marker(authority, marker, text)
        }
        fn remove_marker(&mut self, authority: &Authority, marker: Marker) -> Result<()> {
            self.there()?.remove_marker(authority, marker)
        }
        fn clear_partial(&mut self, authority: &Authority) -> Result<()> {
            self.there()?.clear_partial(authority)
        }
        fn clear_sidecars(
            &mut self,
            authority: &Authority,
            written: &[ObjectKey],
        ) -> Result<Sidecars> {
            self.there()?.clear_sidecars(authority, written)
        }
        fn flush(&mut self) -> Result<()> {
            self.there()?.flush()
        }
        fn close(mut self: Box<Self>, how: Close) -> Result<()> {
            self.inner.take().map_or(Ok(()), |inner| inner.close(how))
        }
    }
}

#[cfg(feature = "lastfm")]
mod scrobbled {
    use ritornel_lastfm::fake::{API_KEY, API_SECRET, FakeLastfm};
    use serde_json::json;

    use super::*;

    /// A play read from a player whose clock agrees is sent once, and only where
    /// the player's plays are.
    #[tokio::test]
    async fn a_play_read_from_a_player_whose_clock_agrees_is_scrobbled_once() {
        bounded(async {
            let fake = FakeLastfm::start("someone", vec![]);
            let run = Run {
                lastfm: ritornel_server::LastfmRun {
                    credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
                    base_url: Some(fake.base_url()),
                    ..Default::default()
                },
                devices: DevicesRun {
                    families: Some(vec![Arc::new(held::Held {
                        clock: true,
                        ..held::Held::default()
                    })]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            };
            let rig = Rig::with(run, None).await;
            fake.approve_after(0);
            let login = rig
                .client
                .call_raw("lastfm.signInStart", json!({}))
                .await
                .unwrap();
            let finish = json!({"signIn": login["signIn"], "idempotencyKey": key()});
            rig.client
                .call_raw("lastfm.signInFinish", finish)
                .await
                .unwrap();
            rig.client
                .call_raw(
                    "lastfm.setScrobbling",
                    json!({"on": true, "idempotencyKey": key()}),
                )
                .await
                .unwrap();
            let (device, root) = plugged(&rig).await;
            rig.want_everything(device).await;
            rig.set(device, |set| set.scrobble_plays = Some(true)).await;
            rig.synced(device, |ask| ask.adopt = true).await;
            let probe = rig.get(device).await.probe.unwrap();
            assert!(probe.clock.is_some());
            assert!(rig.get(device).await.device.connect_by_ms.is_none());
            let replug = async || {
                rig.machine.unplug();
                rig.until(device, "away", |found| !found.device.connection.attached)
                    .await;
                rig.machine.plug(&root, "1234-ABCD");
                rig.ready(device).await;
            };
            next_second().await;
            log_line(&root, wall_now(), 1);
            replug().await;
            let delivered = rig
                .until(device, "delivered", |found| {
                    found.plays.as_ref().is_some_and(|plays| {
                        plays
                            .deliveries
                            .iter()
                            .any(|one| one.delivery == SyncDeviceDelivery::Accepted)
                    })
                })
                .await;
            assert_eq!(delivered.plays.unwrap().count, 1);
            assert!(delivered.device.connect_by_ms.is_some());
            replug().await;
            assert_eq!(fake.scrobbled().len(), 1);
            // Turned off, what is played after stays here.
            rig.set(device, |set| set.scrobble_plays = Some(false))
                .await;
            next_second().await;
            log_line(&root, wall_now(), 2);
            replug().await;
            let found = rig
                .until(device, "read", |found| {
                    found.plays.as_ref().is_some_and(|plays| plays.count == 2)
                })
                .await;
            assert!(
                found
                    .plays
                    .unwrap()
                    .deliveries
                    .iter()
                    .any(|one| one.delivery
                        == SyncDeviceDelivery::NotSent {
                            why: SyncDeviceNotSent::ScrobblingOff
                        })
            );
            assert_eq!(fake.scrobbled().len(), 1);
        })
        .await;
    }
}
