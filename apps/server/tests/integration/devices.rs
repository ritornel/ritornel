//! Players and folders the library is synced to: a folder and an invented
//! Rockbox player, each a directory of the test's, synced end to end and cut
//! off in the middle.

use ritornel_contract::{CommandId, DeviceId, SyncActionId};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    DevicesActions, DevicesAddFolder, DevicesEject, DevicesForget, DevicesFormats, DevicesGet,
    DevicesList, DevicesMusic, DevicesPlays, DevicesResolve, DevicesSet, DevicesSync,
    DevicesUnmanaged, JobsCancel, JobsGet, LibraryCreate, LibraryScan, ServerStatus, SourcesAdd,
};
use ritornel_client::contract::{
    AddDeviceFolderParams, CONTRACT_VERSION, ClientKind, Device, DeviceActivity, DeviceAmount,
    DeviceAttentionCode, DeviceAttentionLevel, DeviceBasis, DeviceChange, DeviceChoice,
    DeviceCommandParams, DeviceDelivery, DeviceDetail, DeviceFamily, DeviceGroupBy, DeviceKind,
    DeviceLogClock, DeviceMode, DeviceMusicParams, DeviceMusicRow, DeviceNotSent, DeviceOnConnect,
    DeviceOnLibraryChange, DeviceOutcome, DevicePageParams, DeviceParams, DevicePendingChange,
    DeviceProblemReason, DevicePurpose, DeviceRole, DeviceRow, DeviceSetup, DeviceSpeed,
    DeviceStarted, DeviceSyncParams, DeviceTrackRow, DeviceUnit, DeviceWhenFull, ErrorCode, Event,
    HelloParams, Id, JobCancelParams, JobGetParams, JobState, LibraryChange, LibraryCreateParams,
    ListKind, NoParams, Patch, Permission, PermissionSet, Query, ResolveDeviceParams,
    ScanStartParams, SetDeviceParams, Sort, SortKey, SourcesAddParams, SyncActionErrorCode,
    SyncActionKind, SyncActionReason, SyncActionState, SyncActionsParams, SyncRuleSpec,
    SyncRunErrorCode, SyncStepName, SyncStepState, TokenRole, Topic,
};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_server::{
    Bounds, DevicesRun, HeldDir, Listen, MtpHost, Run, RunHook, RunPoint, Server, VolumeHost,
};
use ritornel_sync::device::{Volume, VolumeIdentity};
use tokio::sync::Notify;

use super::support::{Scratch, bounded, key};

/// The music root is the same after a scan, corrections, a backup, an export
/// and a sync.
mod hands_off;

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
fn everything() -> SyncRuleSpec {
    SyncRuleSpec {
        sync_rule_id: (Id::from_bytes([0x50; 16])).into(),
        role: DeviceRole::InOrder,
        list: ListKind::Tracks,
        query: Query {
            sort: Some(vec![Sort {
                key: SortKey::Album,
            }]),
            ..Query::default()
        },
        unit: DeviceUnit::Tracks,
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
    /// Whether they are all on one disk.
    one_disk: AtomicBool,
    /// Whether the system does not say which they are on, and whether it
    /// fails as it is asked, once.
    disk_unknown: AtomicBool,
    disk_fails: AtomicBool,
    /// How often they were listed for a call, and the one that is left out.
    calls: AtomicU64,
    hidden_volume: Mutex<Option<PathBuf>>,
    unlisted: Mutex<Option<String>>,
    /// Whether an eject takes until this is so no more, and whether one does.
    slow: AtomicBool,
    ejecting: AtomicBool,
    /// How often a look began, and whether the next waits.
    looks: AtomicU64,
    paused: AtomicBool,
    /// Whether a look waits once it has listed them, and whether one does.
    listed_waits: AtomicBool,
    listed: AtomicBool,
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

    /// Waits until a look that began from now on is over.
    async fn looked(&self) {
        for _ in 0..2 {
            let before = self.looks.load(Ordering::SeqCst);
            self.say();
            while self.looks.load(Ordering::SeqCst) == before {
                tick().await;
            }
        }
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
    fn is_hidden_removable(&self, path: &Path) -> bool {
        self.0
            .hidden_volume
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|root| path.starts_with(root))
    }

    fn volumes(&self) -> Vec<Volume> {
        if std::thread::current().name() == Some("ritornel-devices") {
            self.0.looks.fetch_add(1, Ordering::SeqCst);
            while self.0.paused.load(Ordering::SeqCst) {
                // sleep: the test says when it may look.
                std::thread::sleep(Duration::from_millis(5));
            }
            let volumes = self.0.volumes.lock().unwrap().clone();
            while self.0.listed_waits.load(Ordering::SeqCst) {
                self.0.listed.store(true, Ordering::SeqCst);
                // sleep: the test says when it goes on.
                std::thread::sleep(Duration::from_millis(5));
            }
            return volumes;
        }
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        let unlisted = self.0.unlisted.lock().unwrap().clone();
        let mut volumes = self.0.volumes.lock().unwrap().clone();
        volumes.retain(|volume| unlisted.is_none() || volume.identity.serial != unlisted);
        volumes
    }

    fn eject(&self, volume: &Volume) -> io::Result<()> {
        self.0.ejecting.store(true, Ordering::SeqCst);
        while self.0.slow.load(Ordering::SeqCst) {
            // sleep: the test says when it is over.
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.0.in_use.load(Ordering::SeqCst) {
            return Err(io::Error::from(io::ErrorKind::ResourceBusy));
        }
        let mut volumes = self.0.volumes.lock().unwrap();
        let one_disk = self.0.one_disk.load(Ordering::SeqCst);
        let before = volumes.len();
        volumes.retain(|one| one.identity != volume.identity && !one_disk);
        assert!(volumes.len() < before, "what is ejected is there");
        self.0.ejected.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn disk(&self, volume: &Volume) -> io::Result<String> {
        if self.0.disk_fails.swap(false, Ordering::SeqCst) {
            panic!("a test fails here");
        }
        if self.0.disk_unknown.load(Ordering::SeqCst) {
            return Err(io::Error::from(io::ErrorKind::NotFound));
        }
        Ok(match self.0.one_disk.load(Ordering::SeqCst) {
            true => "one".to_owned(),
            false => format!("{:?}", volume.identity),
        })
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
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
    client
}

async fn owner(server: &Server) -> Client {
    let (outgoing, incoming) = server.connect_in_memory(TokenRole::Owner);
    greeted(Client::over_memory(outgoing, incoming)).await
}

/// A test that fails holds nothing up: its server stops.
impl Drop for Rig {
    fn drop(&mut self) {
        self.machine.slow.store(false, Ordering::SeqCst);
        self.machine.paused.store(false, Ordering::SeqCst);
        self.machine.listed_waits.store(false, Ordering::SeqCst);
    }
}

impl Rig {
    async fn new() -> Self {
        Self::with(Run::default(), None).await
    }

    async fn with(run: Run, hook: Option<RunHook>) -> Self {
        Self::with_music(run, hook, |music| write_album(music, "Moss Arcade")).await
    }

    async fn with_music(run: Run, hook: Option<RunHook>, write_music: impl FnOnce(&Path)) -> Self {
        let scratch = Scratch::canonical("ritornel-devices-");
        let machine = Arc::new(Machine::default());
        let server = start(&scratch, Self::run(run, &machine, hook)).await;
        let client = owner(&server).await;
        write_music(&scratch.0.join("music"));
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
                path: (scratch.0.join("music").to_str().unwrap()).to_owned(),
            })
            .await
            .unwrap()
            .source
            .source_id;
        let rig = Self {
            scratch,
            machine,
            server: Some(server),
            client,
            source: source.into(),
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
        self.stop().await;
        self.begin(None).await;
    }

    async fn stop(&mut self) {
        self.server.take().unwrap().stop().await.unwrap();
    }

    /// What a server that was stopped holds of its own.
    fn store(&self) -> ritornel_engine::ServerStore {
        ritornel_engine::ServerStore::open(
            &self.scratch.data_dir().join("server.db"),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .unwrap()
    }

    /// Starts a server that was stopped.
    async fn begin(&mut self, hook: Option<RunHook>) {
        self.begin_with(Run::default(), hook).await;
    }

    /// Starts a server that was stopped with custom run configuration.
    async fn begin_with(&mut self, run: Run, hook: Option<RunHook>) {
        let run = Self::run(run, &self.machine, hook);
        let server = start(&self.scratch, run).await;
        self.client = owner(&server).await;
        self.server = Some(server);
    }

    async fn try_add(&self, path: &Path) -> Result<Id, ritornel_client::Error> {
        add_folder(&self.client, path).await
    }

    async fn try_source(&self, path: &Path, name: &str) -> Result<Id, ritornel_client::Error> {
        let path = path.to_str().unwrap();
        let added = self
            .client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: name.to_owned(),
                path: path.to_owned(),
            })
            .await?;
        Ok(added.source.source_id.into())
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
            .call::<LibraryScan>(&ScanStartParams {
                command_id: key().into(),
                source_id: self.source.into(),
            })
            .await
            .unwrap()
            .job
            .job_id;
        let (state, error) = self.ended(job.into()).await;
        assert_eq!(state, JobState::Succeeded, "the scan ended: {error:?}");
    }

    async fn ended(&self, job: Id) -> (JobState, Option<String>) {
        loop {
            let found = self
                .client
                .call::<JobsGet>(&JobGetParams { job_id: job.into() })
                .await
                .unwrap()
                .job;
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
        (self
            .client
            .call::<DevicesAddFolder>(&AddDeviceFolderParams {
                command_id: key().into(),
                path: path.to_str().unwrap().to_owned(),
                name: name.to_owned(),
                purpose: Some(DevicePurpose::PlainCopy),
            })
            .await
            .unwrap()
            .device
            .device_id)
            .into()
    }

    async fn get(&self, device_id: Id) -> DeviceDetail {
        self.client
            .call::<DevicesGet>(&DeviceParams {
                device_id: device_id.into(),
            })
            .await
            .unwrap()
    }

    async fn list(&self) -> Vec<Device> {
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
        is: impl Fn(&DeviceDetail) -> bool,
    ) -> DeviceDetail {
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
    async fn ready(&self, device: Id) -> DeviceDetail {
        self.until(device, "read", |found| {
            found.device.activity == DeviceActivity::Idle
                && found.device.connection.attached
                && found
                    .plan
                    .as_ref()
                    .is_some_and(|plan| plan.basis == DeviceBasis::Live)
        })
        .await
    }

    /// Reads a device that is there as if it had just come.
    async fn read_again(&self, device: Id) {
        self.ready(device).await;
        for ignored in [true, false] {
            self.set(device, |set| set.ignored = Some(ignored)).await;
        }
        self.ready(device).await;
    }

    async fn set(&self, device: Id, change: impl FnOnce(&mut SetDeviceParams)) -> Device {
        let mut params = settings(device);
        change(&mut params);
        self.client
            .call::<DevicesSet>(&params)
            .await
            .unwrap()
            .device
    }

    /// Asks for everything the library has, however full the disk that the
    /// tests are run on is.
    async fn want_everything(&self, device: Id) {
        self.set(device, |set| {
            set.rules = Some(vec![everything()]);
            set.reserve_bytes = Patch::Set(0);
        })
        .await;
    }

    async fn sync(
        &self,
        device: Id,
        ask: impl FnOnce(&mut DeviceSyncParams),
    ) -> Result<DeviceStarted, ritornel_client::Error> {
        let plan = self.ready(device).await.plan.unwrap();
        let mut params = DeviceSyncParams {
            command_id: key().into(),
            device_id: device.into(),
            plan_revision: plan.plan_revision,
            begin_again: false,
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
        ask: impl FnOnce(&mut DeviceSyncParams),
    ) -> (DeviceOutcome, DeviceDetail) {
        let started = self.sync(device, ask).await.unwrap();
        self.ended(started.job.job_id.into()).await;
        let found = self.ready(device).await;
        let run = found.run.clone().unwrap();
        assert_eq!(run.sync_run_id, started.sync_run_id);
        (run.outcome.unwrap(), found)
    }

    /// A folder, set up and synced.
    async fn set_up(&self, name: &str) -> (Id, PathBuf) {
        let (device, path) = self.folder(name).await;
        self.want_everything(device).await;
        let (outcome, _) = self.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        (device, path)
    }

    async fn rows(&self, device: Id, of: Of) -> Vec<DeviceTrackRow> {
        let (plan_revision, run_id) = match of {
            Of::Plan(revision) => (Some(revision), None),
            Of::Run(run) => (None, Some(run)),
        };
        let found = self
            .client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device.into(),
                plan_revision,
                sync_run_id: run_id.map(Into::into),
                kind: None,
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: None,
                parent_key: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap();
        found
            .rows
            .into_iter()
            .map(|row| match row {
                DeviceRow::Track(row) => *row,
                DeviceRow::Group(_) => panic!("nothing is grouped"),
            })
            .collect()
    }
}

async fn add_folder(client: &Client, path: &Path) -> Result<Id, ritornel_client::Error> {
    let params = AddDeviceFolderParams {
        command_id: key().into(),
        path: path.to_str().unwrap().to_owned(),
        name: "Invented".to_owned(),
        purpose: None,
    };
    let added = client.call::<DevicesAddFolder>(&params).await?;
    Ok(added.device.device_id.into())
}

enum Of {
    Plan(u64),
    Run(Id),
}

fn settings(device_id: Id) -> SetDeviceParams {
    serde_json::from_value(serde_json::json!({
        "commandId": CommandId::from(key()),
        "deviceId": DeviceId::from(device_id),
    }))
    .unwrap()
}

fn command(device_id: Id) -> DeviceCommandParams {
    DeviceCommandParams {
        command_id: key().into(),
        device_id: device_id.into(),
    }
}

async fn tick() {
    // sleep: another process of the server's own is waited for, which says
    // nothing this call hears.
    tokio::time::sleep(Duration::from_millis(10)).await;
}

/// The names of the files under a folder that are Ritornel's to write. None
/// is opened, so it may be asked while a sync writes them.
fn names(root: &Path) -> Vec<String> {
    fn walk(root: &Path, at: &Path, found: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(at) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, found);
            } else {
                let name = path
                    .strip_prefix(root)
                    .unwrap()
                    .components()
                    .map(|part| part.as_os_str().to_str().unwrap())
                    .collect::<Vec<_>>()
                    .join("/");
                found.push(name);
            }
        }
    }
    let mut found = Vec::new();
    walk(root, &root.join("Music"), &mut found);
    found
}

/// The same, with their bytes. Windows replaces no file that is open, so this
/// is for while nothing writes them.
fn files(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let with_bytes = |name: String| {
        let bytes = std::fs::read(root.join(&name)).unwrap();
        (name, bytes)
    };
    names(root).into_iter().map(with_bytes).collect()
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
fn is_at(found: &DeviceDetail, path: &Path) -> bool {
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

fn reasons(device: &Device) -> Vec<DeviceAttentionCode> {
    device
        .attention
        .reasons
        .iter()
        .map(|reason| reason.reason.clone())
        .collect()
}

// --------------------------------------------------------------- the folder

/// Gives the one stored rule a filter of a type there is none of.
fn spoil_rule(rig: &Rig) {
    let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
    let spoil = r#"UPDATE sync_rule SET query_json = json_set(
        query_json, '$.query.filter', json('{"version":1,"where":{"type":"by_mood"}}'))"#;
    assert_eq!(db.execute(spoil, []).unwrap(), 1);
}

/// A stored rule whose filter does not read fails the answer that holds the
/// rule, and the list of devices leaves that device out rather than fail.
#[tokio::test]
async fn device_with_unreadable_rule_is_left_out_of_list() {
    bounded(async {
        let rig = Rig::new().await;
        let (spoiled, _) = rig.folder("car").await;
        let (kept, _) = rig.folder("bike").await;
        rig.ready(spoiled).await;
        rig.ready(kept).await;
        rig.want_everything(spoiled).await;
        spoil_rule(&rig);
        let listed: Vec<Id> = rig
            .list()
            .await
            .iter()
            .map(|d| d.device_id.into())
            .collect();
        assert_eq!(listed, [kept]);
        let params = DeviceParams {
            device_id: spoiled.into(),
        };
        assert!(rig.client.call::<DevicesGet>(&params).await.is_err());
        rig.get(kept).await;
        rig.client.call::<ServerStatus>(&NoParams {}).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn unknown_probe_mode_is_shown_as_stored() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, _) = rig.folder("car").await;
        rig.ready(device).await;
        let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
        let spoil = "UPDATE device SET probe_json = json_set(probe_json, '$.mode', 'warp')";
        assert_eq!(db.execute(spoil, []).unwrap(), 1);
        let mode = rig.get(device).await.device.connection.mode;
        assert_eq!(mode, Some(DeviceMode::parse("warp")));
    })
    .await;
}

/// A device whose stored rule this server cannot read holds up no other:
/// another still goes and comes back, and the folder it is at is still
/// protected from being taken again as a device's or a source's, while a
/// folder apart from it is taken.
#[tokio::test]
async fn unreadable_rule_holds_up_no_other_device() {
    bounded(async {
        let rig = Rig::new().await;
        let (spoiled, spoiled_at) = rig.folder("car").await;
        let (kept, kept_at) = rig.folder("bike").await;
        rig.ready(spoiled).await;
        rig.ready(kept).await;
        rig.want_everything(spoiled).await;
        spoil_rule(&rig);
        let moved = rig.scratch.0.join("bike moved");
        std::fs::rename(&kept_at, &moved).unwrap();
        rig.machine.say();
        rig.until(kept, "away", |found| !found.device.connection.attached)
            .await;
        std::fs::rename(&moved, &kept_at).unwrap();
        rig.machine.say();
        rig.ready(kept).await;
        let in_field = || (ErrorCode::Invalid, Some("path".to_owned()));
        let inside = spoiled_at.join("in");
        std::fs::create_dir_all(&inside).unwrap();
        assert_eq!(refusal(rig.try_add(&inside).await.unwrap_err()), in_field());
        let refused = rig.try_source(&inside, "music").await.unwrap_err();
        assert_eq!(refusal(refused), in_field());
        let apart = rig.scratch.0.join("boat");
        std::fs::create_dir_all(&apart).unwrap();
        rig.try_add(&apart).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_folder_is_set_up_synced_and_the_second_sync_has_nothing_to_do() {
    bounded(async {
        let mut rig = Rig::new().await;
        rig.client.subscribe(&[Topic::Devices]).await.unwrap();
        let (device, path) = rig.folder("car").await;
        let new = rig.ready(device).await;
        assert_eq!(new.device.setup, DeviceSetup::New);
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
            (ErrorCode::Invalid, Some("beginAgain".to_owned()))
        );
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
        let after = rig.ready(device).await;
        assert_eq!(after.device.setup, DeviceSetup::Ready);
        let run = after.run.unwrap();
        assert_eq!(run.outcome, Some(DeviceOutcome::Complete));
        assert_eq!((run.actions_done, run.actions_total), (3, 3));
        assert_eq!(run.sync_run_id, started.sync_run_id);
        assert_eq!(
            after.device.last_sync.unwrap().outcome,
            DeviceOutcome::Complete
        );
        assert_eq!(after.facts.tracks, 3);
        assert_eq!(after.facts.albums, 1);
        let written = files(&path);
        let names: Vec<_> = written.keys().cloned().collect();
        assert_eq!(names, [1, 2, 3].map(|n| path_of(n, "Moss Arcade")));
        let marker = std::fs::read_to_string(path.join(".ritornel/root.json")).unwrap();
        assert!(marker.contains(&Id::from(started.sync_run_id).to_string().replace('-', "")));
        // Nothing is left half written.
        assert!(
            std::fs::read_dir(path.join(".ritornel/tmp"))
                .map_or(true, |mut dir| dir.next().is_none())
        );
        let done = rig.rows(device, Of::Run(started.sync_run_id.into())).await;
        assert!(done.iter().all(|row| row.state == SyncActionState::Done));
        // The second plan does nothing, and its sync writes nothing but the
        // marker that names it.
        assert_eq!(after.plan.unwrap().counts, Default::default());
        let (outcome, again) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(files(&path), written);
        // Its rows took the place of the first run's.
        let expired = rig
            .client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device.into(),
                plan_revision: None,
                sync_run_id: Some(started.sync_run_id),
                kind: None,
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: None,
                parent_key: None,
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
        let refused = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap_err();
        assert_eq!(refusal(refused).0, ErrorCode::Invalid);
        assert!(again.device.attention.reasons.is_empty());
        // It was said as it went.
        let mut told = 0;
        while let Some(Ok(event)) = rig.client.try_next_event() {
            if let Event::Devices(event) = event
                && event.device_id == device.into()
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
        rig.ended(started.job.job_id.into()).await;
        let skipped = rig.ready(device).await;
        assert_eq!(skipped.run.unwrap().outcome, Some(DeviceOutcome::Complete));
        assert_eq!(files(&path), first);
        let rows = rig.rows(device, Of::Run(started.sync_run_id.into())).await;
        assert!(rows.iter().all(|row| row.state == SyncActionState::Skipped
            && row.error.as_ref().unwrap().code == SyncActionErrorCode::SkipRetags));
        assert_eq!(skipped.plan.unwrap().counts.replace.tags.tracks, 3);
        let (outcome, done) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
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
        let (state, error) = rig.ended(started.job.job_id.into()).await;
        assert_eq!(
            (state, error.as_deref()),
            (JobState::Failed, Some("plan_stale"))
        );
        let found = rig.ready(device).await;
        let plan = found.plan.unwrap();
        assert_eq!(plan.counts.conflict.tracks, 2);
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::Conflict));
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
            assert_eq!(row.reason, SyncActionReason::ChangedOnDevice);
            (row.sync_action_id, row.conflict.clone().unwrap().signature)
        };
        let resolve = async |choices: &[(Id, String, DeviceChoice)], revision: u64| {
            let choices: Vec<_> = choices
                .iter()
                .map(|(action, signature, choice)| {
                    serde_json::json!({
                        "syncActionId": SyncActionId::from(*action), "signature": signature,
                        "choice": choice,
                    })
                })
                .collect();
            let params: ResolveDeviceParams = serde_json::from_value(serde_json::json!({
                "commandId": CommandId::from(key()), "deviceId": DeviceId::from(device),
                "planRevision": revision,
                "choices": choices,
            }))
            .unwrap();
            rig.client.call::<DevicesResolve>(&params).await
        };
        let (first_id, first_sign) = of(12);
        let (second_id, second_sign) = of(15);
        // A choice names the file that was shown.
        let wrong = resolve(
            &[(
                first_id.into(),
                second_sign.clone(),
                DeviceChoice::KeepLibrary,
            )],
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
                (first_id.into(), first_sign, DeviceChoice::KeepLibrary),
                (second_id.into(), second_sign, DeviceChoice::KeepDevice),
            ],
            plan.plan_revision,
        )
        .await
        .unwrap();
        let stale = resolve(&[], plan.plan_revision).await.unwrap_err();
        assert_eq!(refusal(stale).0, ErrorCode::Invalid);
        let (outcome, done) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete, "{done:#?}");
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
            .call::<DevicesUnmanaged>(&DevicePageParams {
                device_id: device.into(),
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

#[cfg(unix)]
#[tokio::test]
async fn a_folder_can_keep_a_symlink_that_replaced_a_managed_file() {
    use ritornel_client::contract::DeviceResolution;
    use std::os::unix::fs::symlink;

    bounded(async {
        let rig = Rig::new().await;
        let (device, folder) = rig.set_up("car").await;
        let managed = folder.join(path_of(1, "Moss Arcade"));
        let original = folder.join("original.mp3");
        std::fs::rename(&managed, &original).unwrap();
        symlink(&original, &managed).unwrap();

        rig.read_again(device).await;
        let plan = rig.ready(device).await.plan.unwrap();
        let rows = rig.rows(device, Of::Plan(plan.plan_revision)).await;
        let conflict = rows
            .iter()
            .find(|row| row.reason == SyncActionReason::ChangedOnDevice)
            .unwrap();
        rig.client
            .call::<DevicesResolve>(&ResolveDeviceParams {
                command_id: key().into(),
                device_id: device.into(),
                plan_revision: plan.plan_revision,
                choices: vec![DeviceResolution {
                    sync_action_id: conflict.sync_action_id,
                    signature: conflict.conflict.as_ref().unwrap().signature.clone(),
                    choice: DeviceChoice::KeepDevice,
                }],
                all: None,
            })
            .await
            .unwrap();
        let (outcome, done) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(done.plan.unwrap().counts.conflict.tracks, 0);
        assert_eq!(std::fs::read_link(managed).unwrap(), original);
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
        rig.set(device, |set| set.rules = Some(Vec::new())).await;
        let (outcome, done) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        let left = files(&path);
        assert_eq!(
            left.keys().cloned().collect::<Vec<_>>(),
            [path_of(3, "Moss Arcade")]
        );
        let plan = done.plan.unwrap();
        let rows = rig.rows(device, Of::Plan(plan.plan_revision)).await;
        assert_eq!(rows[0].kind, SyncActionKind::Conflict);
        assert_eq!(rows[0].reason, SyncActionReason::MasterGone);
        let all = |choice: DeviceChoice, revision: u64| ResolveDeviceParams {
            command_id: key().into(),
            device_id: device.into(),
            plan_revision: revision,
            choices: Vec::new(),
            all: Some(choice),
        };
        // Skipped, it stays, and no longer stops a sync.
        rig.client
            .call::<DevicesResolve>(&all(DeviceChoice::Skip, plan.plan_revision))
            .await
            .unwrap();
        let (_, skipped) = rig.synced(device, |_| {}).await;
        assert_eq!(files(&path), left);
        assert!(!reasons(&skipped.device).contains(&DeviceAttentionCode::Conflict));
        let revision = skipped.plan.unwrap().plan_revision;
        rig.client
            .call::<DevicesResolve>(&all(DeviceChoice::KeepLibrary, revision))
            .await
            .unwrap();
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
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
        rig.set(device, |set| set.limit_bytes = Patch::Set(cluster * 2 + 1))
            .await;
        let plan = rig.get(device).await.plan.unwrap();
        assert!(!plan.fits);
        assert_eq!((plan.counts.add.tracks, plan.cut.tracks), (2, 1));
        assert!(rig.get(device).await.room.unwrap().over_bytes.is_some());
        let refused = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Invalid, Some("acceptCut".to_owned()))
        );
        let (outcome, _) = rig
            .synced(device, |ask| {
                ask.begin_again = true;
                ask.accept_cut = true;
            })
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(files(&path).len(), 2);
        // One that is to fill what there is asks no one.
        rig.set(device, |set| set.when_full = Some(DeviceWhenFull::Fill))
            .await;
        rig.synced(device, |_| {}).await;
        assert_eq!(files(&path).len(), 2);
        rig.set(device, |set| set.limit_bytes = Patch::Clear).await;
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
        let ask = async |change: &dyn Fn(&mut SyncActionsParams)| {
            let mut params = SyncActionsParams {
                device_id: device.into(),
                plan_revision: Some(revision),
                sync_run_id: None,
                kind: None,
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: None,
                parent_key: None,
                offset: 0,
                limit: 500,
            };
            change(&mut params);
            rig.client.call::<DevicesActions>(&params).await
        };
        for by in [
            DeviceGroupBy::Album,
            DeviceGroupBy::Artist,
            DeviceGroupBy::Rule,
        ] {
            let found = ask(&|params| params.group_by = Some(by)).await.unwrap();
            assert_eq!(found.total, 1);
            let DeviceRow::Group(group) = &found.rows[0] else {
                panic!("a group");
            };
            assert_eq!(group.tracks, 3);
            assert_eq!(group.kind, Some(SyncActionKind::Add));
            if by == DeviceGroupBy::Album {
                assert_eq!(group.title.as_deref(), Some("Tin Weather"));
                assert_eq!(group.album_tracks, Some(3));
            }
            let inside = ask(&|params| {
                params.group_by = Some(by);
                params.parent_key = Some(group.group_key.clone());
                params.offset = 1;
                params.limit = 1;
            })
            .await
            .unwrap();
            assert_eq!((inside.total, inside.offset, inside.rows.len()), (3, 1, 1));
        }
        let none = ask(&|params| params.kind = Some(SyncActionKind::Remove))
            .await
            .unwrap();
        assert_eq!(none.total, 0);
        let mine = ask(&|params| params.sync_rule_id = Some(everything().sync_rule_id))
            .await
            .unwrap();
        assert_eq!(mine.total, 3);
        for wrong in [
            ask(&|params| params.limit = 501).await,
            ask(&|params| params.sync_run_id = Some(device.into())).await,
            ask(&|params| params.plan_revision = None).await,
        ] {
            assert_eq!(refusal(wrong.unwrap_err()).0, ErrorCode::Invalid);
        }
        let stale = ask(&|params| params.plan_revision = Some(revision + 1)).await;
        assert_eq!(refusal(stale.unwrap_err()).0, ErrorCode::PlanStale);
        let formats = rig
            .client
            .call::<DevicesFormats>(&DeviceParams {
                device_id: device.into(),
            })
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
        let refused = async |change: &dyn Fn(&mut SetDeviceParams)| {
            let mut params = settings(device);
            change(&mut params);
            refusal(rig.client.call::<DevicesSet>(&params).await.unwrap_err())
        };
        let field = |name: &str| (ErrorCode::Invalid, Some(name.to_owned()));
        assert_eq!(refused(&|_| {}).await.0, ErrorCode::Invalid);
        assert_eq!(
            refused(&|set| set.on_connect = Some(DeviceOnConnect::Sync)).await,
            field("onConnect")
        );
        assert_eq!(
            refused(&|set| set.scrobble_plays = Some(true)).await,
            field("scrobblePlays")
        );
        assert_eq!(
            refused(&|set| set.cover_px = Patch::Set(7)).await,
            field("coverPx")
        );
        assert_eq!(
            refused(&|set| set.name = Some("  ".to_owned())).await,
            field("name")
        );
        assert_eq!(
            refused(&|set| set.icon_key = Patch::Set("No Such".to_owned())).await,
            field("iconKey")
        );
        let artists = || SyncRuleSpec {
            list: ListKind::Artists,
            ..everything()
        };
        assert_eq!(
            refused(&|set| set.rules = Some(vec![artists()])).await,
            field("rules")
        );
        assert_eq!(
            refused(&|set| set.rules = Some(vec![everything(), everything()])).await,
            field("rules")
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
                .call::<DevicesAddFolder>(&AddDeviceFolderParams {
                    command_id: key().into(),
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
        assert_eq!(found.device.setup, DeviceSetup::Ignored);
        rig.set(device, |set| set.ignored = Some(false)).await;
        assert_eq!(rig.ready(device).await.device.setup, DeviceSetup::New);
        let missing = rig
            .client
            .call::<DevicesGet>(&DeviceParams {
                device_id: (Id::from_bytes([9; 16])).into(),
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
                .call::<DevicesGet>(&DeviceParams {
                    device_id: device.into(),
                })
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
        let add = AddDeviceFolderParams {
            command_id: key().into(),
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

/// Signals when the run reaches the point where it crashes.
fn crash_at(at: RunPoint) -> (RunHook, Arc<Notify>) {
    let reached = Arc::new(Notify::new());
    let signal = Arc::clone(&reached);
    let hook = once_at(
        move |point| point == at,
        move || {
            signal.notify_one();
            false
        },
    );
    (hook, reached)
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
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        while !gone.load(Ordering::SeqCst) {
            tick().await;
        }
        rig.machine.unplug();
        let (state, error) = rig.ended(started.job.job_id.into()).await;
        assert_eq!(
            (state, error.as_deref()),
            (JobState::Failed, Some("cut_off"))
        );
        let found = rig
            .until(device, "away", |found| {
                !found.device.connection.attached
                    && found.device.activity == DeviceActivity::Idle
                    && found.plan.is_some()
            })
            .await;
        assert_eq!(found.run.unwrap().outcome, Some(DeviceOutcome::CutOff));
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::SyncCutOff));
        let rows = rig.rows(device, Of::Run(started.sync_run_id.into())).await;
        assert!(rows.iter().any(|row| row.state == SyncActionState::InDoubt));
        // It is still said what the next sync would do, as far as is known.
        assert_eq!(found.plan.unwrap().basis, DeviceBasis::LastSeen);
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
        assert_eq!(outcome, DeviceOutcome::Complete);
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
        let (hook, reached) = crash_at(RunPoint::AfterAction(0));
        let mut rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.folder("car").await;
        rig.want_everything(device).await;
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        reached.notified().await;
        assert_eq!(names(&path).len(), 1);
        rig.restart().await;
        // Its job was ended before anything could be asked of this one.
        let left = rig
            .client
            .call::<JobsGet>(&JobGetParams {
                job_id: started.job.job_id,
            })
            .await
            .unwrap()
            .job;
        assert_eq!(left.state, JobState::Failed);
        let found = rig.ready(device).await;
        assert_eq!(found.run.unwrap().outcome, Some(DeviceOutcome::CutOff));
        assert_eq!(found.facts.tracks, 1);
        assert_eq!(found.plan.unwrap().counts.add.tracks, 2);
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(files(&path).len(), 3);
    })
    .await;
}

#[tokio::test]
async fn a_crash_as_a_run_finishes_is_told_by_its_marker() {
    for at in [RunPoint::MarkerWritten, RunPoint::MarkerExpected] {
        bounded(async {
            let (hook, reached) = crash_at(at);
            let mut rig = Rig::with(Run::default(), Some(hook)).await;
            let (device, path) = rig.folder("car").await;
            rig.want_everything(device).await;
            rig.sync(device, |ask| ask.begin_again = true)
                .await
                .unwrap();
            reached.notified().await;
            rig.restart().await;
            let found = rig.ready(device).await;
            let expected = if at == RunPoint::MarkerWritten {
                DeviceOutcome::Complete
            } else {
                DeviceOutcome::CutOff
            };
            let run = found.run.as_ref().unwrap();
            assert_eq!(run.outcome, Some(expected));
            if at == RunPoint::MarkerWritten {
                assert_eq!(run.error, None);
            } else {
                assert_eq!(
                    run.error.as_ref().map(|e| e.code.clone()),
                    Some(SyncRunErrorCode::CutOff)
                );
                let step = |name| run.steps.iter().find(|s| s.step == name).map(|s| s.state);
                assert_eq!(step(SyncStepName::Copy), Some(SyncStepState::Done));
                assert_eq!(step(SyncStepName::Finish), Some(SyncStepState::ToCome));
            }
            assert!(!reasons(&found.device).contains(&DeviceAttentionCode::RecordBehind));
            assert_eq!(found.plan.unwrap().counts, Default::default());
            assert_eq!(found.facts.tracks, 3);
            if at == RunPoint::MarkerWritten {
                // A follow-up sync after recovering from MarkerWritten must
                // match the preview fingerprint instead of failing plan_stale.
                rig.set(device, |set| set.rules = Some(Vec::new())).await;
                let (outcome, after) = rig.synced(device, |_| {}).await;
                assert_eq!(outcome, DeviceOutcome::Complete);
                assert_eq!(after.facts.tracks, 0);
                assert!(files(&path).is_empty());
            }
        })
        .await;
    }
}

async fn extend_album(rig: &Rig, last: u32) {
    for number in 4..=last {
        write_mp3(
            &rig.music().join(format!("Tin Weather/{number:02}.mp3")),
            "a.mp3",
            &format!("Song {number}"),
            "Moss Arcade",
            number,
        );
    }
    rig.scan().await;
}

#[tokio::test]
async fn five_bad_masters_leave_the_next_transfer_to_run() {
    bounded(async {
        let album = Arc::new(std::sync::OnceLock::<PathBuf>::new());
        let at = Arc::clone(&album);
        let hook = once_at(
            |point| point == RunPoint::EpochBegun,
            move || {
                let dir = at.get().unwrap();
                for number in 1..=2 {
                    std::fs::remove_file(dir.join(format!("{number:02}.mp3"))).unwrap();
                }
                for number in 3..=4 {
                    std::fs::write(dir.join(format!("{number:02}.mp3")), b"changed").unwrap();
                }
                // The last bad file still matches its scan facts, but its codec is wrong.
                let path = dir.join("05.mp3");
                let facts = path.metadata().unwrap();
                std::fs::write(&path, vec![0; usize::try_from(facts.len()).unwrap()]).unwrap();
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified(facts.modified().unwrap())
                    .unwrap();
                true
            },
        );
        let rig = Rig::with(Run::default(), Some(hook)).await;
        album.set(rig.music().join("Tin Weather")).unwrap();
        extend_album(&rig, 6).await;
        let (device, path) = rig.folder("car").await;
        rig.want_everything(device).await;
        let (outcome, detail) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::FailedInPart);
        let run = detail.run.unwrap();
        assert_eq!((run.actions_failed, run.actions_done), (5, 1));
        let rows = rig.rows(device, Of::Run(run.sync_run_id.into())).await;
        let errors: Vec<_> = rows.iter().filter_map(|row| row.error.as_ref()).collect();
        assert_eq!(errors.len(), 5);
        assert!(
            errors
                .iter()
                .all(|e| e.code == SyncActionErrorCode::PrepareFailed)
        );
        assert!(
            errors
                .iter()
                .any(|e| e.detail.contains("does not match its codec"))
        );
        assert!(files(&path).contains_key("Music/Moss Arcade/Tin Weather/06 Song 6.mp3"));
    })
    .await;
}

/// A short PCM WAV with a distinct audio payload for each track.
fn write_wave(path: &Path, channels: u16, sample: i16) {
    let rate = 44_100u32;
    let frame_bytes = channels * 2;
    let data = u32::from(frame_bytes) * (rate / 10);
    let mut bytes = Vec::new();
    for part in [
        &b"RIFF"[..],
        &(36 + data).to_le_bytes(),
        b"WAVEfmt ",
        &16_u32.to_le_bytes(),
        &1_u16.to_le_bytes(),
        &channels.to_le_bytes(),
        &rate.to_le_bytes(),
        &(rate * u32::from(frame_bytes)).to_le_bytes(),
        &frame_bytes.to_le_bytes(),
        &16_u16.to_le_bytes(),
        b"data",
        &data.to_le_bytes(),
    ] {
        bytes.extend_from_slice(part);
    }
    for _ in 0..data / 2 {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn five_multichannel_masters_leave_the_stereo_track_to_encode() {
    use ritornel_transcode::{Encoder, LameEncoder};
    // The sixth track goes through the real encoder. Linux CI installs it.
    if LameEncoder.probe().unwrap().is_none() {
        return;
    }
    bounded(async {
        let rig = Rig::with_music(Run::default(), None, |music| {
            let album = music.join("Six Tracks");
            std::fs::create_dir_all(&album).unwrap();
            for track in 1..=6 {
                let channels = if track == 6 { 2 } else { 6 };
                write_wave(&album.join(format!("Track {track}.wav")), channels, track);
            }
        })
        .await;
        let (device, path) = rig.folder("car").await;
        rig.set(device, |set| {
            set.folder_purpose = Some(DevicePurpose::CarStereo);
            set.rules = Some(vec![everything()]);
            set.reserve_bytes = Patch::Set(0);
        })
        .await;
        let (outcome, detail) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::FailedInPart);
        let run = detail.run.unwrap();
        assert_eq!((run.actions_failed, run.actions_done), (5, 1));
        let rows = rig.rows(device, Of::Run(run.sync_run_id.into())).await;
        assert_eq!(rows.len(), 6);
        for row in &rows[..5] {
            let error = row.error.as_ref().unwrap();
            assert_eq!(error.code, SyncActionErrorCode::PrepareFailed);
            assert!(
                error.detail.contains("MP3 requires mono or stereo PCM"),
                "{error:?}"
            );
        }
        assert_eq!(rows[5].state, SyncActionState::Done);
        let copied = files(&path);
        assert_eq!(copied.len(), 1);
        assert!(
            copied.keys().any(|path| path.ends_with("Track 6.mp3")),
            "{:?}",
            copied.keys()
        );
    })
    .await;
}

#[tokio::test]
async fn five_consecutive_prepare_failures_stop_the_sync() {
    bounded(async {
        let rig = Rig::new().await;
        extend_album(&rig, 8).await;
        let (device, _) = rig.folder("car").await;
        rig.want_everything(device).await;
        let tmp = rig.scratch.data_dir().join("cache/tmp");
        std::fs::remove_dir(&tmp).unwrap();
        let (outcome, detail) = rig.synced(device, |ask| ask.begin_again = true).await;
        let run = detail.run.unwrap();
        assert_eq!(outcome, DeviceOutcome::Failed);
        assert!(run.actions_total > 5);
        assert_eq!((run.actions_done, run.actions_failed), (0, 5));
        let rows = rig.rows(device, Of::Run(run.sync_run_id.into())).await;
        let errors: Vec<_> = rows
            .iter()
            .filter_map(|row| row.error.as_ref())
            .filter(|e| e.code == SyncActionErrorCode::PrepareFailed)
            .collect();
        assert_eq!(errors.len(), 5);
        assert!(
            errors
                .iter()
                .all(|error| error.detail.starts_with("I/O error:"))
        );
    })
    .await;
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
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
        let found = rig.ready(device).await;
        assert_eq!(
            found.run.unwrap().outcome,
            Some(DeviceOutcome::FailedInPart)
        );
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::SyncFailedInPart));
        let rows = rig.rows(device, Of::Run(started.sync_run_id.into())).await;
        let failed: Vec<_> = rows
            .iter()
            .filter(|row| row.state == SyncActionState::Failed)
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(
            failed[0].error.as_ref().unwrap().code,
            SyncActionErrorCode::PathTaken
        );
        let now = files(&path);
        assert_eq!(now.len(), 3);
        assert_eq!(now[&path_of(2, "Moss Arcade")], b"in the way");
        // Its marker names it, and the next read takes it for no other.
        rig.restart().await;
        let found = rig.ready(device).await;
        assert_eq!(
            found.run.unwrap().outcome,
            Some(DeviceOutcome::FailedInPart)
        );
        assert!(!reasons(&found.device).contains(&DeviceAttentionCode::RecordBehind));
        let plan = found.plan.unwrap();
        assert_eq!((plan.counts.add.tracks, plan.counts.blocked.tracks), (0, 1));
        std::fs::remove_file(path.join(path_of(2, "Moss Arcade"))).unwrap();
        // The folder is always there, so it is read as the sync begins.
        let started = rig.sync(device, |_| {}).await.unwrap();
        rig.ended(started.job.job_id.into()).await;
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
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
            let Ok(started) = rig.sync(device, |ask| ask.begin_again = true).await else {
                break;
            };
            rig.client
                .call::<JobsCancel>(&JobCancelParams {
                    command_id: key().into(),
                    job_id: started.job.job_id,
                })
                .await
                .unwrap();
            let (state, _) = rig.ended(started.job.job_id.into()).await;
            assert!(matches!(state, JobState::Canceled | JobState::Succeeded));
            let found = rig.ready(device).await;
            if found.device.setup == DeviceSetup::Ready {
                break;
            }
        }
        let adopt = rig.get(device).await.device.setup == DeviceSetup::New;
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = adopt).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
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
        let pre_rev = rig.ready(device).await.plan.unwrap().plan_revision;
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        while !reached.load(Ordering::SeqCst) {
            tick().await;
        }
        let during = rig.get(device).await;
        assert_eq!(during.device.activity, DeviceActivity::Syncing);
        // Once frozen, the pre-run preview is spent and hidden across every surface.
        assert!(during.plan.is_none());
        assert_eq!(during.device.counts, None);
        assert_eq!(during.device.to_copy_bytes, None);
        let stale_actions = rig
            .client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device.into(),
                plan_revision: Some(pre_rev),
                sync_run_id: None,
                kind: None,
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: Some(DeviceGroupBy::Album),
                parent_key: None,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(stale_actions).0, ErrorCode::PlanStale);
        // While its writer runs, nothing else is done with it.
        let busy = (ErrorCode::Conflict, Some("busy".to_owned()));
        let second = rig
            .client
            .call::<DevicesSync>(&DeviceSyncParams {
                command_id: key().into(),
                device_id: device.into(),
                plan_revision: pre_rev,
                begin_again: false,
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
            .call::<JobsCancel>(&JobCancelParams {
                command_id: key().into(),
                job_id: started.job.job_id,
            })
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
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Canceled
        );
        let found = rig.ready(device).await;
        assert_eq!(found.run.unwrap().outcome, Some(DeviceOutcome::Stopped));
        assert_eq!(files(&path).len(), 1);
        assert!(!path.join(".ritornel/tmp/1.part").exists());
        let rows = rig.rows(device, Of::Run(started.sync_run_id.into())).await;
        let count = |state| rows.iter().filter(|row| row.state == state).count();
        assert_eq!(count(SyncActionState::Done), 1);
        assert_eq!(count(SyncActionState::Skipped), 2);
        // The same key again answers with the same run.
        rig.client
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap();
    })
    .await;
}

/// A hook that holds a run at the first point that `is` the one, until it is
/// told to go on, and says that it is there.
fn held_at(
    is: impl Fn(RunPoint) -> bool + Send + Sync + 'static,
) -> (RunHook, Arc<AtomicBool>, Arc<AtomicBool>) {
    let (reached, go) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (here, on) = (Arc::clone(&reached), Arc::clone(&go));
    let hook = once_at(is, move || {
        here.store(true, Ordering::SeqCst);
        while !on.load(Ordering::SeqCst) {
            // sleep: the test says when to go on.
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    });
    (hook, reached, go)
}

async fn set_soon(flag: &AtomicBool) {
    while !flag.load(Ordering::SeqCst) {
        tick().await;
    }
}

fn states(rows: &[DeviceTrackRow], state: SyncActionState) -> usize {
    rows.iter().filter(|row| row.state == state).count()
}

fn codes(rows: &[DeviceTrackRow]) -> Vec<Option<SyncActionErrorCode>> {
    rows.iter()
        .map(|row| row.error.as_ref().map(|error| error.code.clone()))
        .collect()
}

#[tokio::test]
async fn a_sync_that_is_asked_for_as_another_ends_is_a_job_of_its_own() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, _) = rig.set_up("car").await;
        rig.ready(device).await;
        let mut jobs = std::collections::BTreeSet::new();
        for _ in 0..8 {
            let plan_revision = rig.get(device).await.plan.unwrap().plan_revision;
            let params = DeviceSyncParams {
                command_id: key().into(),
                device_id: device.into(),
                plan_revision,
                begin_again: false,
                accept_cut: false,
                skip_retags: false,
            };
            // As soon as it may be.
            let started = loop {
                match rig.client.call::<DevicesSync>(&params).await {
                    Ok(started) => break started,
                    Err(refused) => {
                        assert_eq!(refusal(refused).1.as_deref(), Some("busy"));
                        tokio::task::yield_now().await;
                    }
                }
            };
            assert!(jobs.insert(started.job.job_id), "another's job is answered");
            assert_eq!(
                rig.ended(started.job.job_id.into()).await.0,
                JobState::Succeeded
            );
            // Sent again, it answers with its own.
            let again = rig.client.call::<DevicesSync>(&params).await.unwrap();
            assert_eq!(again.job.job_id, started.job.job_id);
        }
    })
    .await;
}

#[tokio::test]
async fn a_sync_that_an_earlier_server_left_is_failed_and_stands_in_for_none() {
    bounded(async {
        let mut rig = Rig::new().await;
        let (device, _) = rig.set_up("car").await;
        rig.stop().await;
        let left = {
            let store = rig.store();
            let command = ritornel_engine::Command {
                id: key(),
                fingerprint: ritornel_engine::Fingerprint::of("devices.sync", b"{}"),
            };
            let new = ritornel_engine::NewJob {
                kind: "devices.sync",
                dedupe_key: device.to_string(),
                target: device,
                target_kind: "device",
                params_json: "{}".to_owned(),
                session: None,
            };
            let (job, created) = store.start_job(command, "devices.sync", new).unwrap();
            assert!(created);
            job.public_id
        };
        rig.begin(None).await;
        // It is failed as the server starts: nothing ever ran it.
        let found = rig
            .client
            .call::<JobsGet>(&JobGetParams {
                job_id: left.into(),
            })
            .await
            .unwrap()
            .job;
        assert_eq!((found.state, found.started_at_ms), (JobState::Failed, None));
        let started = rig.sync(device, |_| {}).await.unwrap();
        assert_ne!(started.job.job_id, left.into());
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
    })
    .await;
}

#[tokio::test]
async fn a_sync_that_fails_before_it_is_its_devices_lets_the_device_go() {
    bounded(async {
        let (queued, claimed) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let failed = AtomicBool::new(false);
        let (here, there) = (Arc::clone(&queued), Arc::clone(&claimed));
        let hook: RunHook = Arc::new(move |point| {
            match point {
                // Its job is claimed before it is the device's.
                RunPoint::Queued => {
                    here.store(true, Ordering::SeqCst);
                    while !there.load(Ordering::SeqCst) {
                        // sleep: the worker says that it has it.
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
                RunPoint::Claimed => there.store(true, Ordering::SeqCst),
                // And its thread cannot begin, once.
                RunPoint::Spawning => return failed.swap(true, Ordering::SeqCst),
                _ => {}
            }
            true
        });
        let rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.folder("car").await;
        rig.want_everything(device).await;
        let started = rig.sync(device, |ask| ask.begin_again = true);
        let woken = async {
            set_soon(&queued).await;
            // Another job wakes the worker.
            let other = owner(rig.server()).await;
            other
                .call::<LibraryScan>(&ScanStartParams {
                    command_id: key().into(),
                    source_id: rig.source.into(),
                })
                .await
                .unwrap();
        };
        let (started, ()) = tokio::join!(started, woken);
        let job = started.unwrap().job.job_id;
        assert_eq!(rig.ended(job.into()).await.0, JobState::Failed);
        let found = rig.ready(device).await;
        assert!(found.run.is_none());
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(files(&path).len(), 3);
    })
    .await;
}

#[tokio::test]
async fn a_run_stopped_between_two_files_leaves_nothing_of_its_window_in_doubt() {
    bounded(async {
        let (hook, reached, go) = held_at(|point| point == RunPoint::AfterAction(0));
        let rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.folder("car").await;
        rig.want_everything(device).await;
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        set_soon(&reached).await;
        rig.client
            .call::<JobsCancel>(&JobCancelParams {
                command_id: key().into(),
                job_id: started.job.job_id,
            })
            .await
            .unwrap();
        go.store(true, Ordering::SeqCst);
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Canceled
        );
        let rows = rig.rows(device, Of::Run(started.sync_run_id.into())).await;
        // As the run wrote it down, and not as the read after it settled it.
        assert_eq!(
            codes(&rows),
            [
                None,
                Some(SyncActionErrorCode::Stopped),
                Some(SyncActionErrorCode::Stopped)
            ],
            "{rows:#?}"
        );
        assert_eq!(states(&rows, SyncActionState::Done), 1);
        assert_eq!(states(&rows, SyncActionState::Skipped), 2);
        assert_eq!(files(&path).len(), 1);
    })
    .await;
}

#[tokio::test]
async fn what_is_left_of_a_window_goes_without_where_one_does_not_fit() {
    bounded(async {
        let full = Arc::new(AtomicBool::new(false));
        let fill = Arc::clone(&full);
        let hook = once_at(
            |point| point == RunPoint::BeforeAction(1),
            move || {
                fill.store(true, Ordering::SeqCst);
                true
            },
        );
        let run = Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(held::Held {
                    full: Arc::clone(&full),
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
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        rig.ended(started.job.job_id.into()).await;
        let found = rig.ready(device).await;
        assert_eq!(
            found.run.unwrap().outcome,
            Some(DeviceOutcome::FailedInPart)
        );
        let rows = rig.rows(device, Of::Run(started.sync_run_id.into())).await;
        assert_eq!(
            codes(&rows),
            [
                None,
                Some(SyncActionErrorCode::NoSpace),
                Some(SyncActionErrorCode::NoSpace)
            ],
            "{rows:#?}"
        );
        assert_eq!(states(&rows, SyncActionState::Failed), 1);
        assert_eq!(states(&rows, SyncActionState::Skipped), 1);
        assert_eq!(files(&root).len(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_master_that_goes_as_its_file_is_about_to_be_removed_keeps_it() {
    bounded(async {
        let (armed, music) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(PathBuf::new())),
        );
        let (on, at) = (Arc::clone(&armed), Arc::clone(&music));
        // Every remove is issued: one master goes, and one is another file.
        let hook = once_at(
            move |point| matches!(point, RunPoint::BeforeAction(_)) && on.load(Ordering::SeqCst),
            move || {
                let album = at.lock().unwrap().join("Tin Weather");
                std::fs::remove_file(album.join("03.mp3")).unwrap();
                std::fs::write(album.join("02.mp3"), b"something else").unwrap();
                true
            },
        );
        let rig = Rig::with(Run::default(), Some(hook)).await;
        *music.lock().unwrap() = rig.music();
        let (device, path) = rig.set_up("car").await;
        rig.set(device, |set| set.rules = Some(Vec::new())).await;
        armed.store(true, Ordering::SeqCst);
        let started = rig.sync(device, |_| {}).await.unwrap();
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
        assert_eq!(
            files(&path).keys().cloned().collect::<Vec<_>>(),
            [path_of(2, "Moss Arcade"), path_of(3, "Moss Arcade")]
        );
        let rows = rig.rows(device, Of::Run(started.sync_run_id.into())).await;
        let of = |title: &str| {
            let row = rows
                .iter()
                .find(|row| row.title.as_deref() == Some(title))
                .unwrap();
            (row.state, row.error.as_ref().map(|one| one.code.clone()))
        };
        assert_eq!(of("Paper Kites"), (SyncActionState::Done, None));
        assert_eq!(
            of("Lanternfish"),
            (
                SyncActionState::Skipped,
                Some(SyncActionErrorCode::MasterUnavailable)
            )
        );
        assert_eq!(
            of("Salt Road"),
            (
                SyncActionState::Failed,
                Some(SyncActionErrorCode::MasterGone)
            )
        );
        // Nothing of it is in doubt, and the file that stays is recorded.
        assert_eq!(rig.ready(device).await.facts.tracks, 2);
    })
    .await;
}

#[tokio::test]
async fn a_choice_that_was_carried_out_is_not_again_whatever_else_failed() {
    bounded(async {
        let (armed, folder) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(PathBuf::new())),
        );
        let (on, at) = (Arc::clone(&armed), Arc::clone(&folder));
        // Something is put where the third file goes, so that the run fails
        // in part.
        let hook = once_at(
            move |point| matches!(point, RunPoint::BeforeAction(_)) && on.load(Ordering::SeqCst),
            move || {
                let path = at.lock().unwrap().join(path_of(3, "Moss Arcade"));
                std::fs::write(path, b"in the way").unwrap();
                true
            },
        );
        let mut rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.set_up("car").await;
        *folder.lock().unwrap() = path.clone();
        let first = files(&path);
        let mine = path.join(path_of(1, "Moss Arcade"));
        std::fs::write(&mine, b"another file").unwrap();
        std::fs::remove_file(path.join(path_of(3, "Moss Arcade"))).unwrap();
        rig.read_again(device).await;
        let revision = rig.ready(device).await.plan.unwrap().plan_revision;
        rig.client
            .call::<DevicesResolve>(&ResolveDeviceParams {
                command_id: key().into(),
                device_id: device.into(),
                plan_revision: revision,
                choices: Vec::new(),
                all: Some(DeviceChoice::KeepLibrary),
            })
            .await
            .unwrap();
        armed.store(true, Ordering::SeqCst);
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::FailedInPart);
        assert_eq!(
            files(&path)[&path_of(1, "Moss Arcade")],
            first[&path_of(1, "Moss Arcade")]
        );
        // The same file put there again is another's to choose about.
        std::fs::write(&mine, b"another file").unwrap();
        std::fs::remove_file(path.join(path_of(3, "Moss Arcade"))).unwrap();
        rig.restart().await;
        let found = rig.ready(device).await;
        assert_eq!(found.plan.unwrap().counts.conflict.tracks, 1);
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::Conflict));
        let (_, _) = rig.synced(device, |_| {}).await;
        assert_eq!(std::fs::read(&mine).unwrap(), b"another file");
    })
    .await;
}

#[tokio::test]
async fn what_a_device_held_is_kept_before_anything_is_written_to_it() {
    bounded(async {
        let (hook, reached) = crash_at(RunPoint::BeforeAction(0));
        let mut rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.folder("car").await;
        std::fs::create_dir_all(path.join("Music/Old")).unwrap();
        std::fs::write(path.join("Music/Old/mine.mp3"), b"mine").unwrap();
        rig.read_again(device).await;
        rig.want_everything(device).await;
        rig.sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        reached.notified().await;
        rig.until(device, "set up", |found| {
            found.device.setup == DeviceSetup::Ready
                && found.run.as_ref().is_some_and(|run| run.actions_total == 3)
        })
        .await;
        rig.stop().await;
        // It is not read again, and what is said of it is what was kept.
        std::fs::rename(&path, rig.scratch.0.join("elsewhere")).unwrap();
        rig.begin(None).await;
        let found = rig
            .client
            .call::<DevicesUnmanaged>(&DevicePageParams {
                device_id: device.into(),
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(found.total, 1);
        assert_eq!(found.files[0].path, "Music/Old/mine.mp3");
        let found = rig.get(device).await;
        assert!(!found.device.connection.attached);
        assert_eq!(files(&rig.scratch.0.join("elsewhere")).len(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_folder_that_begins_again_is_found_after_a_crash_in_the_middle_of_it() {
    bounded(async {
        let mut rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        rig.stop().await;
        std::fs::remove_dir_all(path.join(".ritornel")).unwrap();
        // Its new root is the library's, and not yet this machine's.
        let (reached, at) = (Arc::new(AtomicBool::new(false)), RunPoint::EpochBegun);
        let here = Arc::clone(&reached);
        let hook = once_at(
            move |point| point == at,
            move || {
                here.store(true, Ordering::SeqCst);
                false
            },
        );
        rig.begin(Some(hook)).await;
        let found = rig.ready(device).await;
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::StorageChanged));
        rig.sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        set_soon(&reached).await;
        rig.machine.paused.store(true, Ordering::SeqCst);
        rig.restart().await;
        // Before it is looked for, too.
        assert!(is_at(&rig.get(device).await, &path));
        rig.machine.paused.store(false, Ordering::SeqCst);
        let found = rig.ready(device).await;
        assert!(is_at(&found, &path), "{found:#?}");
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::StorageChanged));
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        // And is there still by what its marker names.
        rig.restart().await;
        assert!(is_at(&rig.ready(device).await, &path));
    })
    .await;
}

#[tokio::test]
async fn backup_holds_new_epoch_with_its_folder_bound() {
    use ritornel_client::contract::BackupParams;
    use ritornel_client::contract::methods::ServerBackup;
    bounded(async {
        let place = tempfile::Builder::new()
            .prefix("ritornel-devices-backups-")
            .tempdir()
            .unwrap();
        // The run waits where the library has begun its epoch, until the
        // test lets it go on.
        let reached = Arc::new(Notify::new());
        let (go, going) = std::sync::mpsc::channel::<()>();
        let going = Mutex::new(going);
        let here = Arc::clone(&reached);
        let hook = once_at(
            |point| point == RunPoint::EpochBegun,
            move || {
                here.notify_one();
                going.lock().unwrap().recv().unwrap();
                true
            },
        );
        let run = Run {
            backup_dir: Some(place.path().to_owned()),
            ..Run::default()
        };
        let rig = Rig::with(run, Some(hook)).await;
        let (device, _) = rig.folder("car").await;
        rig.want_everything(device).await;
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        reached.notified().await;
        let backer = owner(rig.server.as_ref().unwrap()).await;
        let mut backing_up = tokio::spawn(async move {
            loop {
                let asked = backer
                    .call::<ServerBackup>(&BackupParams {
                        command_id: key().into(),
                    })
                    .await;
                match asked.map_err(refusal) {
                    Ok(done) => break done,
                    // The library settles what the scan left, and is asked
                    // again once it has.
                    Err((_, Some(reason))) if reason == "library_settling" => tick().await,
                    Err(refused) => panic!("the backup failed: {refused:?}"),
                }
            }
        });
        // Given time to, the backup does not finish while the epoch is begun
        // and its folder is not bound. The wait proves only that, and is far
        // longer than a backup of a small library takes.
        let early = tokio::time::timeout(Duration::from_millis(500), &mut backing_up).await;
        go.send(()).unwrap();
        assert!(
            early.is_err(),
            "a backup was taken with an epoch half written"
        );
        let made = backing_up.await.unwrap();
        rig.ended(started.job.job_id.into()).await;
        // What the library's open epoch names, the backup's server.db binds.
        let path = PathBuf::from(made.backup.path.unwrap());
        let read = |file: &str, sql: &str| -> Vec<Vec<u8>> {
            let connection = rusqlite::Connection::open(path.join(file)).unwrap();
            let mut statement = connection.prepare(sql).unwrap();
            let rows = statement.query_map([], |row| row.get(0)).unwrap();
            rows.collect::<Result<_, _>>().unwrap()
        };
        let epochs = read(
            "library.db",
            "SELECT root_uuid FROM device_epoch WHERE ended_at_ms IS NULL",
        );
        let bound = read(
            "server.db",
            "SELECT root_uuid FROM root WHERE kind = 'sync'",
        );
        assert_eq!(epochs.len(), 1);
        assert_eq!(bound, epochs);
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
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::RecordBehind));
        // What is there is none of Ritornel's, and is left.
        let plan = found.plan.unwrap();
        assert_eq!(plan.counts.blocked.tracks, 3);
        let refused = rig.sync(device, |_| {}).await.unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Invalid, Some("beginAgain".to_owned()))
        );
        let (outcome, begun) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(files(&path), first);
        assert_eq!(
            reasons(&begun.device),
            vec![DeviceAttentionCode::PathsBlocked],
            "{begun:#?}"
        );
        // Its rules and its settings are as they were.
        assert_eq!(begun.rules.len(), 1);
        assert_eq!(begun.facts.tracks, 0);
        // And one whose marker is gone begins again as well.
        std::fs::remove_dir_all(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        rig.restart().await;
        let found = rig.ready(device).await;
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::StorageChanged));
        let (outcome, cleared) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert!(cleared.device.attention.reasons.is_empty(), "{cleared:#?}");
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
            DeviceProblemReason::RootUnbound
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
            .call::<DevicesAddFolder>(&AddDeviceFolderParams {
                command_id: key().into(),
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

/// A folder that moved, whose stored rule this server cannot read, is
/// refused before anything is written: it keeps its place, its name and no
/// receipt.
#[tokio::test]
async fn moved_folder_with_unreadable_rule_is_not_bound_again() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.set_up("car").await;
        rig.want_everything(device).await;
        let data = rig.scratch.data_dir();
        let db = rusqlite::Connection::open(data.join("library.db")).unwrap();
        let server = rusqlite::Connection::open(data.join("server.db")).unwrap();
        spoil_rule(&rig);
        let bound = || -> String {
            let sql = "SELECT abs_path FROM root WHERE kind = 'sync'";
            server.query_row(sql, [], |row| row.get(0)).unwrap()
        };
        let before = bound();
        let moved = rig.scratch.0.join("moved");
        std::fs::rename(&path, &moved).unwrap();
        rig.machine.say();
        let command = key();
        rig.client
            .call::<DevicesAddFolder>(&AddDeviceFolderParams {
                command_id: command.into(),
                path: moved.to_str().unwrap().to_owned(),
                name: "Moved".to_owned(),
                purpose: None,
            })
            .await
            .unwrap_err();
        assert_eq!(bound(), before);
        let name: String = db
            .query_row("SELECT name FROM device", [], |row| row.get(0))
            .unwrap();
        assert_eq!(name, "car");
        let uuid = [command.as_bytes().as_slice()];
        let written = "SELECT count(*) FROM library_revision WHERE command_uuid = ?1";
        let count: i64 = db.query_row(written, uuid, |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
        let receipts = "SELECT count(*) FROM command_receipt WHERE command_uuid = ?1";
        let count: i64 = server.query_row(receipts, uuid, |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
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
            set.on_library_change = Some(DeviceOnLibraryChange::Sync);
        })
        .await;
        let first = files(&path);
        let first_run = rig.get(device).await.run.unwrap().sync_run_id;
        write_album(&rig.music(), "The Moss Arcade");
        rig.scan().await;
        // The files are read last, once a sync has ended.
        rig.until(device, "synced by itself", |found| {
            let ended = found.device.activity == DeviceActivity::Idle
                && found.run.as_ref().is_some_and(|run| {
                    run.sync_run_id != first_run && run.outcome == Some(DeviceOutcome::Complete)
                });
            ended && {
                let now = files(&path);
                now.len() == 3 && now.iter().all(|(name, bytes)| first[name] != *bytes)
            }
        })
        .await;
        // A conflict waits for a person, and nothing starts by itself.
        std::fs::write(path.join(path_of(1, "Moss Arcade")), b"mine now").unwrap();
        let before = rig.get(device).await.run.unwrap().sync_run_id;
        write_album(&rig.music(), "Those Moss Arcade");
        rig.scan().await;
        let found = rig
            .until(device, "waiting", |found| {
                found.device.activity == DeviceActivity::Idle
                    && reasons(&found.device).contains(&DeviceAttentionCode::Conflict)
                    && found
                        .plan
                        .as_ref()
                        .is_some_and(|plan| plan.counts.replace.tags.tracks == 2)
            })
            .await;
        assert_eq!(found.run.unwrap().sync_run_id, before);
    })
    .await;
}

#[tokio::test]
async fn a_folder_is_registered_once_and_for_one_thing() {
    bounded(async {
        let rig = Rig::new().await;
        let dir = |name: &str| {
            let path = rig.scratch.0.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        };
        let in_field = || (ErrorCode::Invalid, Some("path".to_owned()));
        // At once, by two clients, one of two is and the other is told why
        // not.
        let other = owner(rig.server()).await;
        for at in 0..12 {
            let (a, b) = (dir(&format!("{at}/outer")), dir(&format!("{at}/outer/in")));
            let one = add_folder(&rig.client, &a);
            let two = add_folder(&other, if at % 2 == 0 { &a } else { &b });
            let (one, two) = tokio::join!(one, two);
            assert!(one.is_ok() != two.is_ok(), "{at}: {one:?} {two:?}");
            let both = dir(&format!("{at}/both"));
            let device = add_folder(&other, &both);
            let name = format!("both {at}");
            let (device, source) = tokio::join!(device, rig.try_source(&both, &name));
            assert!(
                device.is_ok() != source.is_ok(),
                "{at}: {device:?} {source:?}"
            );
        }
        // A source is no folder of a device's, in either direction.
        let (_, synced) = rig.folder("devices/one").await;
        for path in [
            synced.clone(),
            dir("devices/one/in"),
            rig.scratch.0.join("devices"),
        ] {
            let refused = rig.try_source(&path, "music").await.unwrap_err();
            assert_eq!(refusal(refused), in_field(), "{path:?}");
        }
        // Nor is any of them on a player that is attached.
        let (player, root) = plugged_among(&rig).await;
        rig.ready(player).await;
        for path in [root.clone(), dir("PLAYER/Sync"), rig.scratch.0.clone()] {
            assert_eq!(refusal(rig.try_add(&path).await.unwrap_err()), in_field());
            let refused = rig.try_source(&path, "music").await.unwrap_err();
            assert_eq!(refusal(refused), in_field(), "{path:?}");
        }
        // One whose marker is a player's is not a folder of its own.
        rig.want_everything(player).await;
        rig.synced(player, |ask| ask.begin_again = true).await;
        let copy = dir("copy/.ritornel");
        std::fs::copy(root.join(".ritornel/root.json"), copy.join("root.json")).unwrap();
        rig.machine.unplug();
        rig.until(player, "away", |found| !found.device.connection.attached)
            .await;
        let refused = rig.try_add(&rig.scratch.0.join("copy")).await.unwrap_err();
        assert_eq!(refusal(refused), in_field());
        // Away, what it is on is another's to use.
        rig.try_source(&dir("PLAYER/Sync"), "theirs").await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_folder_on_a_hidden_removable_volume_is_refused() {
    bounded(async {
        let rig = Rig::new().await;
        let volume = rig.scratch.0.join("backup");
        let folder = volume.join("Sync");
        std::fs::create_dir_all(&folder).unwrap();
        *rig.machine.hidden_volume.lock().unwrap() = Some(volume.canonicalize().unwrap());

        let refused = rig.try_add(&folder).await.unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Invalid, Some("path".to_owned()))
        );
        assert!(rig.list().await.is_empty());
        assert_eq!(folder.read_dir().unwrap().count(), 0);
    })
    .await;
}

#[tokio::test]
async fn a_card_that_no_look_has_found_yet_is_registered_once() {
    bounded(async {
        let rig = Rig::new().await;
        let card = rig.scratch.0.join("card");
        std::fs::create_dir_all(card.join("Sync/in")).unwrap();
        rig.machine.paused.store(true, Ordering::SeqCst);
        rig.machine.plug(&card, "CARD");
        let sync = card.join("Sync");
        let device = rig.add(&sync, "card").await;
        assert!(!rig.get(device).await.device.connection.attached);
        for path in [&sync, &card, &sync.join("in")] {
            let refused = rig.try_source(path, "music").await.unwrap_err();
            assert_eq!(
                refusal(refused),
                (ErrorCode::Invalid, Some("path".to_owned())),
                "{path:?}"
            );
            assert!(rig.try_add(path).await.is_err(), "{path:?}");
        }
        rig.machine.paused.store(false, Ordering::SeqCst);
        rig.ready(device).await;
        // Mounted elsewhere, it is there, whatever was found of it before.
        rig.machine.paused.store(true, Ordering::SeqCst);
        rig.machine.volumes.lock().unwrap().clear();
        let moved = rig.scratch.0.join("moved");
        std::fs::rename(&card, &moved).unwrap();
        rig.machine.plug(&moved, "CARD");
        let before = rig.machine.calls.load(Ordering::SeqCst);
        let refused = rig.try_source(&moved.join("Sync"), "music").await;
        assert_eq!(
            refusal(refused.unwrap_err()),
            (ErrorCode::Invalid, Some("path".to_owned()))
        );
        assert!(rig.try_add(&moved).await.is_err());
        // Listed once for each, however many devices there are.
        assert_eq!(rig.machine.calls.load(Ordering::SeqCst), before + 2);
        std::fs::create_dir_all(card.join("Sync")).unwrap();
        rig.machine.paused.store(false, Ordering::SeqCst);
        rig.until(device, "found where it is", |found| {
            is_at(found, &moved.join("Sync"))
        })
        .await;
        rig.ready(device).await;
        // Another card where it was is another's to use.
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        rig.machine.plug(&card, "ANOTHER");
        assert_ne!(rig.try_add(&sync).await.unwrap(), device);
    })
    .await;
}

#[tokio::test]
async fn a_setting_that_changes_as_a_device_is_synced_is_planned_for_once_it_is_not() {
    bounded(async {
        let (hook, reached, go) = held_at(|point| point == RunPoint::BeforeAction(1));
        let rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, _) = rig.folder("car").await;
        rig.want_everything(device).await;
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        set_soon(&reached).await;
        assert!(rig.get(device).await.plan.is_none());
        rig.set(device, |set| set.rules = Some(Vec::new())).await;
        assert!(rig.get(device).await.plan.is_none());
        go.store(true, Ordering::SeqCst);
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
        let found = rig.ready(device).await;
        assert_eq!(found.plan.unwrap().counts.remove.tracks, 3);
        // What it was already is no change, and it does not come again.
        let since = found.device.connection.since_at_ms;
        let device_revision = found.device.device_revision;
        rig.set(device, |set| set.ignored = Some(false)).await;
        let same = rig.get(device).await;
        assert!(same.device.connection.attached && same.device.connection.since_at_ms == since);
        assert_eq!(same.device.activity, DeviceActivity::Idle);
        assert!(same.device.device_revision >= device_revision);
        // What is wanted again is read as if it had just come.
        rig.set(device, |set| set.ignored = Some(true)).await;
        rig.set(device, |set| set.ignored = Some(false)).await;
        assert_eq!(rig.ready(device).await.device.setup, DeviceSetup::Ready);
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
    plugged_at(rig, player(rig)).await
}

async fn plugged_at(rig: &Rig, root: PathBuf) -> (Id, PathBuf) {
    rig.machine.plug(&root, "1234-ABCD");
    let device = loop {
        if let Some(device) = rig.list().await.first() {
            break device.device_id;
        }
        tick().await;
    };
    (device.into(), root)
}

/// As [`plugged`], where there are other devices.
async fn plugged_among(rig: &Rig) -> (Id, PathBuf) {
    let root = player(rig);
    rig.machine.plug(&root, "1234-ABCD");
    loop {
        let devices = rig.list().await;
        if let Some(device) = devices
            .iter()
            .find(|device| device.kind == DeviceKind::Portable)
        {
            return (device.device_id.into(), root);
        }
        tick().await;
    }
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
    use ritornel_engine::Clock;
    use ritornel_playback::{SystemTimekeeper, Timekeeper};
    let now = SystemClock.now_ms();
    let zone = SystemTimekeeper.zone();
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
        assert_eq!(new.device.setup, DeviceSetup::New);
        assert_eq!(new.facts.model.as_deref(), Some("ipodvideo"));
        assert_eq!(new.facts.filesystem.as_deref(), Some("msdos"));
        assert!(new.capabilities.plays && new.capabilities.eject);
        // Nothing of its log is kept before its first sync.
        assert_eq!(new.plays.unwrap().count, 0);
        rig.want_everything(device).await;
        // A sync of a plan that no longer stands sets nothing up.
        let mine = root.join(path_of(3, "Moss Arcade"));
        std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
        std::fs::write(&mine, b"mine").unwrap();
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        let (state, error) = rig.ended(started.job.job_id.into()).await;
        assert_eq!(
            (state, error.as_deref()),
            (JobState::Failed, Some("plan_stale"))
        );
        let still = rig.ready(device).await;
        assert_eq!(still.device.setup, DeviceSetup::New);
        assert_eq!(still.plays.unwrap().count, 0);
        assert!(!root.join(".ritornel").exists());
        std::fs::remove_file(&mine).unwrap();
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        rig.machine.plug(&root, "1234-ABCD");
        let (outcome, found) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(files(&root).len(), 3);
        // Pre-existing log bytes were baselined before anything was written to
        // it, recording zero observations so prior plays never attribute to
        // tracks written in epoch 1.
        assert_eq!(found.plays.unwrap().count, 0);
        // Away, what it would do is as it was when last seen.
        rig.machine.unplug();
        let away = rig
            .until(device, "away", |found| !found.device.connection.attached)
            .await;
        assert_eq!(away.room.unwrap().basis, DeviceBasis::LastSeen);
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
            found.plays.as_ref().is_some_and(|plays| plays.count == 1)
        })
        .await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device.into(),
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 1);
        let matched = plays
            .plays
            .iter()
            .find(|play| play.title.as_deref() == Some("Paper Kites"))
            .expect("matched play present");
        // Scrobbling is off by default on a player, so the matched play is not sent.
        assert!(matches!(
            matched.delivery,
            DeviceDelivery::NotSent {
                why: DeviceNotSent::ScrobblingOff
            }
        ));
        // Read again, the same log adds nothing.
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        rig.machine.plug(&root, "1234-ABCD");
        assert_eq!(rig.ready(device).await.plays.unwrap().count, 1);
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
        rig.set(device, |set| set.on_connect = Some(DeviceOnConnect::Sync))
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
        rig.synced(device, |ask| ask.begin_again = true).await;
        std::fs::remove_file(root.join(path_of(2, "Moss Arcade"))).unwrap();
        replug().await;
        rig.until(device, "made whole", |found| {
            names(&root).len() == 3 && found.device.activity == DeviceActivity::Idle
        })
        .await;
        // Where it is only to ask, it asks.
        rig.set(device, |set| set.on_connect = Some(DeviceOnConnect::Ask))
            .await;
        std::fs::remove_file(root.join(path_of(2, "Moss Arcade"))).unwrap();
        replug().await;
        let found = rig.ready(device).await;
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::AskToSync));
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
                assert_ne!(again.device_id, device.into());
                assert_eq!(again.setup, DeviceSetup::New);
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
        rig.synced(device, |ask| ask.begin_again = true).await;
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

#[tokio::test]
async fn a_play_of_a_file_that_was_in_doubt_is_of_the_track_it_was_found_to_be() {
    bounded(async {
        // The first file is on the player and that is not written down.
        let reached = Arc::new(AtomicBool::new(false));
        let here = Arc::clone(&reached);
        let hook = once_at(
            |point| point == RunPoint::AfterAction(0),
            move || {
                here.store(true, Ordering::SeqCst);
                false
            },
        );
        let mut rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        rig.sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        set_soon(&reached).await;
        rig.stop().await;
        // Pulled out as it is, it plays what it got.
        let heard = (1..=3)
            .find(|number| files(&root).contains_key(&path_of(*number, "Moss Arcade")))
            .unwrap();
        next_second().await;
        log_line(&root, wall_now(), heard);
        rig.begin(None).await;
        let found = rig.ready(device).await;
        assert_eq!(found.facts.tracks, 1);
        assert_eq!(found.plays.unwrap().count, 1);
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device.into(),
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(
            plays.plays[0].title.as_deref(),
            Some(TRACKS[heard - 1].1),
            "{plays:#?}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_players_logs_are_read_only_where_its_plays_are_wanted() {
    bounded(async {
        let logs = Arc::new(AtomicU64::new(0));
        let run = Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(held::Held {
                    logs: Arc::clone(&logs),
                    ..held::Held::default()
                })]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let rig = Rig::with(run, None).await;
        let root = player(&rig);
        std::fs::write(
            root.join(".rockbox/config.cfg"),
            "play log: off\ntagcache_autoupdate: on\n",
        )
        .unwrap();
        log_line(&root, 1_700_000_000, 1);
        let (device, root) = plugged_at(&rig, root).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        rig.synced(device, |ask| ask.begin_again = true).await;
        let found = rig.ready(device).await;
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::LoggingOff));
        let replug = async || {
            rig.machine.unplug();
            rig.until(device, "away", |found| !found.device.connection.attached)
                .await;
            rig.machine.plug(&root, "1234-ABCD");
            rig.ready(device).await
        };
        rig.set(device, |set| set.read_plays = Some(false)).await;
        let before = logs.load(Ordering::SeqCst);
        assert!(before > 0);
        let found = replug().await;
        assert_eq!(logs.load(Ordering::SeqCst), before);
        // That it is not logging matters to no one, and is said of it still.
        assert!(!reasons(&found.device).contains(&DeviceAttentionCode::LoggingOff));
        rig.set(device, |set| set.read_plays = Some(true)).await;
        replug().await;
        assert!(logs.load(Ordering::SeqCst) > before);
    })
    .await;
}

#[tokio::test]
async fn devices_on_one_disk_are_ejected_together_and_not_while_one_is_used() {
    bounded(async {
        let (hook, reached, go) = held_at(|point| point == RunPoint::BeforeAction(0));
        let rig = Rig::with(Run::default(), Some(hook)).await;
        let folder = async |card: &str, serial: &str| {
            let card = rig.scratch.0.join(card);
            std::fs::create_dir_all(card.join("Sync")).unwrap();
            rig.machine.plug(&card, serial);
            let device = rig.add(&card.join("Sync"), serial).await;
            rig.ready(device).await;
            device
        };
        let one = folder("one", "ONE").await;
        let two = folder("two", "TWO").await;
        rig.want_everything(one).await;
        rig.machine.one_disk.store(true, Ordering::SeqCst);
        let started = rig.sync(one, |ask| ask.begin_again = true).await.unwrap();
        set_soon(&reached).await;
        let refused = rig
            .client
            .call::<DevicesEject>(&command(two))
            .await
            .unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Conflict, Some("busy".to_owned()))
        );
        // Nor where the other is not listed now: it may be there, as it is.
        *rig.machine.unlisted.lock().unwrap() = Some("ONE".to_owned());
        let refused = rig
            .client
            .call::<DevicesEject>(&command(two))
            .await
            .unwrap_err();
        assert_eq!(refusal(refused).1.as_deref(), Some("busy"));
        *rig.machine.unlisted.lock().unwrap() = None;
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 0);
        // It was let go of, and is nobody's.
        assert_eq!(rig.get(two).await.device.activity, DeviceActivity::Idle);
        go.store(true, Ordering::SeqCst);
        rig.ended(started.job.job_id.into()).await;
        rig.ready(one).await;
        rig.ready(two).await;
        rig.client
            .call::<DevicesEject>(&command(two))
            .await
            .unwrap();
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
        for device in [one, two] {
            let found = rig.get(device).await.device;
            assert!(!found.connection.attached);
            assert_eq!(found.activity, DeviceActivity::Idle);
        }
    })
    .await;
}

#[tokio::test]
async fn an_eject_that_fails_as_it_holds_its_disk_lets_go_of_it() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, _) = plugged(&rig).await;
        rig.ready(device).await;
        rig.machine.disk_fails.store(true, Ordering::SeqCst);
        let client = owner(rig.server()).await;
        let failed = client.call::<DevicesEject>(&command(device)).await;
        assert!(failed.is_err());
        assert!(!rig.machine.disk_fails.load(Ordering::SeqCst));
        // It is nobody's, and is read and ejected as before.
        let client = owner(rig.server()).await;
        let found = client
            .call::<DevicesGet>(&DeviceParams {
                device_id: device.into(),
            })
            .await
            .unwrap();
        assert_eq!(found.device.activity, DeviceActivity::Idle);
        client.call::<DevicesEject>(&command(device)).await.unwrap();
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn an_eject_sent_many_times_at_once_is_one() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        let eject = command(device);
        let mut clients = Vec::new();
        for _ in 0..6 {
            clients.push(owner(rig.server()).await);
        }
        let send = async |client: &Client| client.call::<DevicesEject>(&eject).await;
        let (a, b, c, d, e, f) = tokio::join!(
            send(&clients[0]),
            send(&clients[1]),
            send(&clients[2]),
            send(&clients[3]),
            send(&clients[4]),
            send(&clients[5]),
        );
        let answers = [a, b, c, d, e, f];
        assert!(answers.iter().any(Result::is_ok), "{answers:?}");
        for refused in answers.into_iter().filter_map(Result::err) {
            let reason = refusal(refused).1.unwrap();
            assert!(
                ["busy", "not_attached"].contains(&reason.as_str()),
                "{reason}"
            );
        }
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
        rig.machine.plug(&root, "1234-ABCD");
        rig.ready(device).await;
        for client in &clients {
            send(client).await.unwrap();
        }
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn a_look_that_began_before_an_eject_finds_nothing_that_went_with_it() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        // It has listed the player, and has not said so.
        rig.machine.listed_waits.store(true, Ordering::SeqCst);
        rig.machine.say();
        set_soon(&rig.machine.listed).await;
        rig.client
            .call::<DevicesEject>(&command(device))
            .await
            .unwrap();
        // No look after it begins before this one is seen to have ended.
        rig.machine.paused.store(true, Ordering::SeqCst);
        let looks = rig.machine.looks.load(Ordering::SeqCst);
        rig.machine.listed_waits.store(false, Ordering::SeqCst);
        while rig.machine.looks.load(Ordering::SeqCst) == looks {
            tick().await;
        }
        let found = rig.get(device).await.device;
        assert!(!found.connection.attached);
        assert_eq!(found.activity, DeviceActivity::Idle);
        rig.machine.paused.store(false, Ordering::SeqCst);
        rig.machine.plug(&root, "1234-ABCD");
        rig.ready(device).await;
    })
    .await;
}

#[tokio::test]
async fn a_device_that_is_found_as_its_disk_is_ejected_waits_until_that_is_over() {
    bounded(async {
        let rig = Rig::new().await;
        rig.machine.one_disk.store(true, Ordering::SeqCst);
        let card = rig.scratch.0.join("card");
        std::fs::create_dir_all(card.join("Sync")).unwrap();
        rig.machine.plug(&card, "CARD");
        let device = rig.add(&card.join("Sync"), "card").await;
        rig.ready(device).await;
        // What is on its disk is not known, and nothing is ejected.
        rig.machine.disk_unknown.store(true, Ordering::SeqCst);
        let refused = rig
            .client
            .call::<DevicesEject>(&command(device))
            .await
            .unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Unavailable, Some("disk_unknown".to_owned()))
        );
        assert!(!rig.machine.ejecting.load(Ordering::SeqCst));
        rig.machine.disk_unknown.store(false, Ordering::SeqCst);
        rig.ready(device).await;

        rig.machine.slow.store(true, Ordering::SeqCst);
        let eject = command(device);
        let ejected = rig.client.call::<DevicesEject>(&eject);
        let meanwhile = async {
            set_soon(&rig.machine.ejecting).await;
            let other = owner(rig.server()).await;
            let devices = async || {
                let found = other.call::<DevicesList>(&NoParams {}).await;
                found.unwrap().devices
            };
            let root = player(&rig);
            rig.machine.plug(&root, "1234-ABCD");
            let sibling = loop {
                let found = devices().await;
                if let Some(player) = found
                    .iter()
                    .find(|device| device.kind == DeviceKind::Portable)
                {
                    break player.device_id;
                }
                tick().await;
            };
            rig.machine.looked().await;
            for found in devices().await {
                let idle = match found.device_id == sibling {
                    true => DeviceActivity::Idle,
                    false => DeviceActivity::Ejecting,
                };
                assert_eq!(found.activity, idle);
                assert_eq!(found.connection.attached, found.device_id == device.into());
            }
            let refused = other
                .call::<DevicesEject>(&command(sibling.into()))
                .await
                .unwrap_err();
            assert_eq!(refusal(refused).1.as_deref(), Some("not_attached"));
            rig.machine.slow.store(false, Ordering::SeqCst);
            sibling
        };
        let (done, sibling) = tokio::join!(ejected, meanwhile);
        done.unwrap();
        // They went together.
        rig.machine.looked().await;
        for device in [device, sibling.into()] {
            assert!(!rig.get(device).await.device.connection.attached);
        }
        rig.machine.plug(&rig.scratch.0.join("PLAYER"), "1234-ABCD");
        rig.ready(sibling.into()).await;
    })
    .await;
}

#[tokio::test]
async fn other_devices_and_events_are_read_on_the_same_session_while_one_ejects() {
    bounded(async {
        let mut rig = Rig::new().await;
        rig.client.subscribe(&[Topic::Devices]).await.unwrap();
        let (player_id, _) = plugged(&rig).await;
        rig.ready(player_id).await;
        let (folder_id, _) = rig.folder("car").await;
        rig.ready(folder_id).await;
        // Drain setup events so the one we observe below comes from ejecting.
        let mut events = rig.client.take_events();
        while events.try_recv().is_some() {}

        rig.machine.slow.store(true, Ordering::SeqCst);
        let eject = command(player_id);
        let ejected = rig.client.call::<DevicesEject>(&eject);
        let meanwhile = async {
            set_soon(&rig.machine.ejecting).await;
            // On the exact same session, another device, the ejecting device
            // itself, the list, and the pushed state event all arrive while
            // eject is still waiting on the OS.
            let other = rig.get(folder_id).await;
            assert_eq!(other.device.device_id, folder_id.into());
            assert!(other.device.connection.attached);

            let self_read = rig.get(player_id).await;
            assert_eq!(self_read.device.activity, DeviceActivity::Ejecting);

            let listed = rig.client.call::<DevicesList>(&NoParams {}).await.unwrap();
            assert_eq!(listed.devices.len(), 2);

            loop {
                let Some(Ok(event)) = events.recv().await else {
                    panic!("event stream closed before eject state event");
                };
                if let Event::Devices(event) = event
                    && event.device_id == player_id.into()
                    && event.changed.contains(&DeviceChange::State)
                {
                    break;
                }
            }
            rig.machine.slow.store(false, Ordering::SeqCst);
        };
        let (done, ()) = tokio::join!(ejected, meanwhile);
        done.unwrap();

        assert!(!rig.get(player_id).await.device.connection.attached);
        assert!(rig.get(folder_id).await.device.connection.attached);
    })
    .await;
}

#[tokio::test]
async fn other_devices_are_read_through_a_satellite_while_one_ejects() {
    use ritornel_client::contract::methods::{LinkInvite, LinkManage};
    use ritornel_client::contract::{LinkInviteParams, LinkManageParams};

    bounded(async {
        let rig = Rig::new().await;
        let (player_id, _) = plugged(&rig).await;
        rig.ready(player_id).await;
        let (folder_id, _) = rig.folder("car").await;
        rig.ready(folder_id).await;

        let desk = Server::start(
            HeldDir::take(rig.scratch.0.join("desk-data")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .await
        .unwrap();
        let mut desk_client = owner(&desk).await;
        let invite = rig
            .client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![rig.server().endpoint().to_string()],
                role: Some(TokenRole::Personal),
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        desk_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: key().into(),
                link: invite,
            })
            .await
            .unwrap();
        desk_client.subscribe(&[Topic::Devices]).await.unwrap();
        let mut events = desk_client.take_events();
        while events.try_recv().is_some() {}

        rig.machine.slow.store(true, Ordering::SeqCst);
        let eject = command(player_id);
        let ejected = desk_client.call::<DevicesEject>(&eject);
        let meanwhile = async {
            set_soon(&rig.machine.ejecting).await;
            let other = desk_client
                .call::<DevicesGet>(&DeviceParams {
                    device_id: folder_id.into(),
                })
                .await
                .unwrap();
            assert_eq!(other.device.device_id, folder_id.into());
            assert!(other.device.connection.attached);

            let self_read = desk_client
                .call::<DevicesGet>(&DeviceParams {
                    device_id: player_id.into(),
                })
                .await
                .unwrap();
            assert_eq!(self_read.device.activity, DeviceActivity::Ejecting);

            loop {
                let Some(Ok(event)) = events.recv().await else {
                    panic!("satellite event stream closed before eject state event");
                };
                if let Event::Devices(event) = event
                    && event.device_id == player_id.into()
                    && event.changed.contains(&DeviceChange::State)
                {
                    break;
                }
            }
            rig.machine.slow.store(false, Ordering::SeqCst);
        };
        let (done, ()) = tokio::join!(ejected, meanwhile);
        done.unwrap();

        desk.stop().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn an_eject_cut_short_is_told_by_what_is_there_when_it_is_asked_again() {
    bounded(async {
        let mut rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        // Ejects that a server was stopped in the middle of.
        let begun = async |rig: &mut Rig, ejects: &[&DeviceCommandParams]| {
            rig.stop().await;
            let store = rig.store();
            for eject in ejects {
                let params = serde_json::to_vec(eject).unwrap();
                let command = ritornel_engine::Command {
                    id: eject.command_id.into(),
                    fingerprint: ritornel_engine::Fingerprint::of("devices.eject", &params),
                };
                let boot = Id::from_bytes([9; 16]);
                store
                    .begin_eject(
                        command,
                        "devices.eject",
                        boot,
                        1,
                        vec![eject.device_id.into()],
                    )
                    .unwrap();
            }
        };
        let again = (ErrorCode::Conflict, Some("attached_again".to_owned()));
        let (first, second) = (command(device), command(device));
        begun(&mut rig, &[&first, &second]).await;
        rig.begin(None).await;
        rig.ready(device).await;
        // It is here: ejected and back again, or never ejected.
        let refused = rig.client.call::<DevicesEject>(&first).await.unwrap_err();
        assert_eq!(refusal(refused), again);
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 0);
        let other = command(device);
        rig.client.call::<DevicesEject>(&other).await.unwrap();
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
        // Whatever another command did since, and wherever the device is, the
        // one that was refused stays so; and one that was never asked again
        // ejects nothing that came after it.
        rig.machine.looked().await;
        let refused = rig.client.call::<DevicesEject>(&first).await.unwrap_err();
        assert_eq!(refusal(refused), again);
        rig.machine.plug(&root, "1234-ABCD");
        rig.ready(device).await;
        for late in [&first, &second] {
            let refused = rig.client.call::<DevicesEject>(late).await.unwrap_err();
            assert_eq!(refusal(refused), again);
        }
        rig.client.call::<DevicesEject>(&other).await.unwrap();
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
        assert!(rig.get(device).await.device.connection.attached);
        // It is away: it was ejected, and stays so when it is asked again.
        rig.machine.unplug();
        rig.machine.looked().await;
        let eject = command(device);
        begun(&mut rig, &[&eject]).await;
        rig.machine.paused.store(true, Ordering::SeqCst);
        rig.begin(None).await;
        // Until it was looked for, neither is known.
        let refused = rig.client.call::<DevicesEject>(&eject).await.unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Unavailable, Some("not_attached".to_owned()))
        );
        rig.machine.paused.store(false, Ordering::SeqCst);
        rig.machine.looked().await;
        rig.client.call::<DevicesEject>(&eject).await.unwrap();
        rig.machine.plug(&root, "1234-ABCD");
        rig.ready(device).await;
        rig.client.call::<DevicesEject>(&eject).await.unwrap();
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
        assert!(rig.get(device).await.device.connection.attached);
    })
    .await;
}

#[tokio::test]
async fn a_cut_short_eject_is_refused_even_while_its_disk_is_busy() {
    bounded(async {
        let (hook, reached, go) = held_at(|point| point == RunPoint::BeforeAction(0));
        let mut rig = Rig::new().await;
        let folder = async |rig: &Rig, card: &str, serial: &str| {
            let card = rig.scratch.0.join(card);
            std::fs::create_dir_all(card.join("Sync")).unwrap();
            rig.machine.plug(&card, serial);
            let device = rig.add(&card.join("Sync"), serial).await;
            rig.ready(device).await;
            device
        };
        let one = folder(&rig, "one", "ONE").await;
        let two = folder(&rig, "two", "TWO").await;
        rig.want_everything(one).await;
        rig.machine.one_disk.store(true, Ordering::SeqCst);
        let stale_one = command(one);
        let stale_two = command(two);
        rig.stop().await;
        for stale in [&stale_one, &stale_two] {
            let params = serde_json::to_vec(stale).unwrap();
            let command = ritornel_engine::Command {
                id: stale.command_id.into(),
                fingerprint: ritornel_engine::Fingerprint::of("devices.eject", &params),
            };
            rig.store()
                .begin_eject(
                    command,
                    "devices.eject",
                    Id::from_bytes([9; 16]),
                    1,
                    vec![stale.device_id.into()],
                )
                .unwrap();
        }
        rig.begin(Some(hook)).await;
        rig.ready(one).await;
        rig.ready(two).await;
        let started = rig.sync(one, |ask| ask.begin_again = true).await.unwrap();
        set_soon(&reached).await;
        let again = (ErrorCode::Conflict, Some("attached_again".to_owned()));
        for stale in [&stale_one, &stale_two] {
            let refused = rig.client.call::<DevicesEject>(stale).await.unwrap_err();
            assert_eq!(refusal(refused), again);
        }
        go.store(true, Ordering::SeqCst);
        rig.ended(started.job.job_id.into()).await;
        // Even after unplugging, the persisted refusals stay refused rather
        // than flipping to done.
        rig.machine.unplug();
        rig.machine.looked().await;
        for stale in [&stale_one, &stale_two] {
            let refused = rig.client.call::<DevicesEject>(stale).await.unwrap_err();
            assert_eq!(refusal(refused), again);
        }
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[tokio::test]
async fn a_cut_short_eject_is_refused_even_while_another_eject_is_in_flight() {
    bounded(async {
        let mut rig = Rig::new().await;
        let folder = async |rig: &Rig, card: &str, serial: &str| {
            let card = rig.scratch.0.join(card);
            std::fs::create_dir_all(card.join("Sync")).unwrap();
            rig.machine.plug(&card, serial);
            let device = rig.add(&card.join("Sync"), serial).await;
            rig.ready(device).await;
            device
        };
        let one = folder(&rig, "one", "ONE").await;
        let two = folder(&rig, "two", "TWO").await;
        rig.machine.one_disk.store(true, Ordering::SeqCst);
        let stale_one = command(one);
        let stale_two = command(two);
        rig.stop().await;
        for stale in [&stale_one, &stale_two] {
            let params = serde_json::to_vec(stale).unwrap();
            let command = ritornel_engine::Command {
                id: stale.command_id.into(),
                fingerprint: ritornel_engine::Fingerprint::of("devices.eject", &params),
            };
            rig.store()
                .begin_eject(
                    command,
                    "devices.eject",
                    Id::from_bytes([9; 16]),
                    1,
                    vec![stale.device_id.into()],
                )
                .unwrap();
        }
        rig.begin(None).await;
        rig.ready(one).await;
        rig.ready(two).await;
        rig.machine.slow.store(true, Ordering::SeqCst);
        rig.machine.in_use.store(true, Ordering::SeqCst);
        let fresh = command(one);
        let active = rig.client.call::<DevicesEject>(&fresh);
        let again = (ErrorCode::Conflict, Some("attached_again".to_owned()));
        let meanwhile = async {
            set_soon(&rig.machine.ejecting).await;
            let other = owner(rig.server()).await;
            for stale in [&stale_one, &stale_two] {
                let refused = other.call::<DevicesEject>(stale).await.unwrap_err();
                assert_eq!(refusal(refused), again);
            }
            rig.machine.slow.store(false, Ordering::SeqCst);
            other
        };
        let (failed, other) = tokio::join!(active, meanwhile);
        assert_eq!(refusal(failed.unwrap_err()).1.as_deref(), Some("busy"));
        // Even after unplugging, both persisted refusals stay refused rather
        // than flipping to done.
        rig.machine.unplug();
        rig.machine.looked().await;
        for stale in [&stale_one, &stale_two] {
            let refused = other.call::<DevicesEject>(stale).await.unwrap_err();
            assert_eq!(refusal(refused), again);
        }
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[tokio::test]
async fn a_failed_eject_retry_does_not_report_done_when_the_device_leaves() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.machine.slow.store(true, Ordering::SeqCst);
        rig.machine.in_use.store(true, Ordering::SeqCst);
        let ask = command(device);
        let first = rig.client.call::<DevicesEject>(&ask);
        let second = async {
            set_soon(&rig.machine.ejecting).await;
            let other = owner(rig.server()).await;
            // While the first eject holds the attached device, a retry with
            // the same key sees busy rather than refusing the live receipt.
            let while_attached = other.call::<DevicesEject>(&ask).await.unwrap_err();
            assert_eq!(refusal(while_attached).1.as_deref(), Some("busy"));
            // Observe the device away while the first eject still holds it:
            // a retry with the same key must still see busy rather than
            // settling the in-flight `Begun` receipt to `Done`.
            rig.machine.unplug();
            rig.machine.looked().await;
            let while_away = other.call::<DevicesEject>(&ask).await.unwrap_err();
            assert_eq!(refusal(while_away).1.as_deref(), Some("busy"));
            rig.machine.slow.store(false, Ordering::SeqCst);
            other
        };
        let (failed, other) = tokio::join!(first, second);
        assert_eq!(refusal(failed.unwrap_err()).1.as_deref(), Some("busy"));
        // After the failed eject deletes its receipt and the device is away,
        // retrying the same key reports not_attached (never done).
        let away = other.call::<DevicesEject>(&ask).await.unwrap_err();
        assert_eq!(refusal(away).1.as_deref(), Some("not_attached"));
        // Reattaching and retrying with the same key still works because no
        // terminal receipt was recorded.
        rig.machine.in_use.store(false, Ordering::SeqCst);
        rig.machine.plug(&root, "1234-ABCD");
        rig.ready(device).await;
        other.call::<DevicesEject>(&ask).await.unwrap();
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn an_eject_in_flight_is_not_refused_if_the_device_returns_on_another_disk() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.machine.slow.store(true, Ordering::SeqCst);
        rig.machine.in_use.store(true, Ordering::SeqCst);
        let ask = command(device);
        let first = rig.client.call::<DevicesEject>(&ask);
        let second = async {
            set_soon(&rig.machine.ejecting).await;
            let other = owner(rig.server()).await;
            // Detach and reattach under a different OS disk name while the
            // original eject is still paused in flight.
            rig.machine.unplug();
            rig.machine.looked().await;
            rig.machine.one_disk.store(true, Ordering::SeqCst);
            rig.machine.plug(&root, "1234-ABCD");
            rig.machine.looked().await;
            let while_in_flight = other.call::<DevicesEject>(&ask).await.unwrap_err();
            assert_eq!(refusal(while_in_flight).1.as_deref(), Some("busy"));
            rig.machine.slow.store(false, Ordering::SeqCst);
            other
        };
        let (failed, other) = tokio::join!(first, second);
        assert_eq!(refusal(failed.unwrap_err()).1.as_deref(), Some("busy"));
        // Once the failed eject releases its claim, the reattached device is
        // discovered promptly and the same key can still eject it.
        rig.ready(device).await;
        rig.machine.in_use.store(false, Ordering::SeqCst);
        other.call::<DevicesEject>(&ask).await.unwrap();
        assert_eq!(rig.machine.ejected.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn a_look_with_an_old_empty_list_does_not_clear_a_fresh_forget() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        // Unplug and hold a discovery pass that saw an empty volume list.
        rig.machine.unplug();
        rig.machine.looked().await;
        rig.machine.listed_waits.store(true, Ordering::SeqCst);
        rig.machine.say();
        set_soon(&rig.machine.listed).await;
        // Re-attach the known player and forget it while the old empty look is
        // still paused before pruning forgotten volumes.
        rig.machine.plug(&root, "1234-ABCD");
        rig.client
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap();
        rig.machine.paused.store(true, Ordering::SeqCst);
        let looks = rig.machine.looks.load(Ordering::SeqCst);
        rig.machine.listed_waits.store(false, Ordering::SeqCst);
        while rig.machine.looks.load(Ordering::SeqCst) == looks {
            tick().await;
        }
        rig.machine.paused.store(false, Ordering::SeqCst);
        rig.machine.looked().await;
        assert!(rig.list().await.is_empty());
        // Only once the player actually goes away and comes back is it new.
        rig.machine.unplug();
        rig.machine.looked().await;
        rig.machine.plug(&root, "1234-ABCD");
        while rig.list().await.is_empty() {
            tick().await;
        }
    })
    .await;
}

struct GoesOn(Arc<AtomicBool>);
impl Drop for GoesOn {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn a_player_that_is_forgotten_is_not_found_new_before_its_marker_is_gone() {
    bounded(async {
        let pause = Arc::new(AtomicBool::new(false));
        let reached = Arc::new(AtomicBool::new(false));
        let run = Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(held::Held {
                    pause: Arc::clone(&pause),
                    paused: Arc::clone(&reached),
                    ..held::Held::default()
                })]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let rig = Rig::with(run, None).await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        rig.synced(device, |ask| ask.begin_again = true).await;
        // Whatever becomes of this test, it goes on.
        let _goes_on = GoesOn(Arc::clone(&pause));
        pause.store(true, Ordering::SeqCst);
        let forget = command(device);
        let forgotten = rig.client.call::<DevicesForget>(&forget);
        let meanwhile = async {
            set_soon(&reached).await;
            // The library knows it no more, and it is there still.
            let other = owner(rig.server()).await;
            let devices = async || {
                let found = other.call::<DevicesList>(&NoParams {}).await;
                found.unwrap().devices
            };
            assert!(root.join(".ritornel/root.json").exists());
            assert!(devices().await.is_empty());
            rig.machine.looked().await;
            assert!(devices().await.is_empty());
            pause.store(false, Ordering::SeqCst);
        };
        let (done, ()) = tokio::join!(forgotten, meanwhile);
        done.unwrap();
        assert!(!root.join(".ritornel/root.json").exists());
        rig.machine.looked().await;
        assert!(rig.list().await.is_empty());
        // Away and back, it is new.
        rig.machine.unplug();
        rig.machine.looked().await;
        rig.machine.plug(&root, "1234-ABCD");
        while rig.list().await.is_empty() {
            tick().await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_player_forgotten_before_it_is_looked_for_is_new_only_once_it_was_away() {
    bounded(async {
        let mut rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.stop().await;
        // It is there, and no look of this server has found it.
        rig.machine.paused.store(true, Ordering::SeqCst);
        rig.begin(None).await;
        assert!(!rig.get(device).await.device.connection.attached);
        rig.client
            .call::<DevicesForget>(&command(device))
            .await
            .unwrap();
        rig.machine.paused.store(false, Ordering::SeqCst);
        rig.machine.looked().await;
        assert!(rig.list().await.is_empty());
        rig.machine.unplug();
        rig.machine.looked().await;
        rig.machine.plug(&root, "1234-ABCD");
        while rig.list().await.is_empty() {
            tick().await;
        }
    })
    .await;
}

#[tokio::test]
async fn a_player_with_a_log_too_long_to_read_is_not_written_to_while_its_plays_are_wanted() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        rig.synced(device, |ask| ask.begin_again = true).await;
        rig.set(device, |set| set.on_connect = Some(DeviceOnConnect::Sync))
            .await;
        let first = files(&root);
        std::fs::remove_file(root.join(path_of(2, "Moss Arcade"))).unwrap();
        let log = root.join(".rockbox/playback.log");
        let long = || {
            let file = std::fs::File::create(&log).unwrap();
            file.set_len((64 << 20) + 1).unwrap();
        };
        let replug = async || {
            rig.machine.unplug();
            rig.until(device, "away", |found| !found.device.connection.attached)
                .await;
            rig.machine.plug(&root, "1234-ABCD");
            rig.ready(device).await
        };
        // It says so, and no sync begins, by itself or because it is asked.
        long();
        let found = replug().await;
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::LogTooLong));
        assert_eq!(found.plan.unwrap().counts.add.tracks, 1);
        let refused = rig.sync(device, |_| {}).await.unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Unavailable, Some("log_too_long".to_owned()))
        );
        let found = rig.ready(device).await;
        assert_eq!(
            found.run.unwrap().outcome,
            Some(DeviceOutcome::Complete),
            "none began since"
        );
        assert_eq!(files(&root).len(), 2);
        // One that grew since it was read stops the sync that finds it so.
        std::fs::remove_file(&log).unwrap();
        rig.set(device, |set| {
            set.on_connect = Some(DeviceOnConnect::Nothing)
        })
        .await;
        let found = replug().await;
        assert!(!reasons(&found.device).contains(&DeviceAttentionCode::LogTooLong));
        long();
        let started = rig.sync(device, |_| {}).await.unwrap();
        let (state, error) = rig.ended(started.job.job_id.into()).await;
        assert_eq!(
            (state, error.as_deref()),
            (JobState::Failed, Some("log_too_long"))
        );
        assert_eq!(files(&root).len(), 2);
        // Its plays given up, it is synced.
        rig.set(device, |set| set.read_plays = Some(false)).await;
        let found = rig.ready(device).await;
        assert!(!reasons(&found.device).contains(&DeviceAttentionCode::LogTooLong));
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(files(&root), first);
    })
    .await;
}

#[tokio::test]
async fn music_on_device_is_listed_grouped_annotated_and_forwarded_through_a_satellite() {
    use ritornel_client::contract::methods::{LinkInvite, LinkManage};
    use ritornel_client::contract::{LinkInviteParams, LinkManageParams};

    bounded(async {
        let rig = Rig::new().await;
        let (device, _) = rig.folder("car").await;
        let ask = async |client: &Client,
                         group_by: Option<DeviceGroupBy>,
                         parent_id: Option<String>,
                         offset: u64,
                         limit: u64| {
            client
                .call::<DevicesMusic>(&DeviceMusicParams {
                    device_id: device.into(),
                    group_by,
                    parent_key: parent_id,
                    offset,
                    limit,
                })
                .await
        };

        // Empty before sync; invalid params are still rejected.
        let empty = ask(&rig.client, None, None, 0, 500).await.unwrap();
        assert_eq!((empty.total, empty.rows.len()), (0, 0));
        let over_limit = ask(&rig.client, None, None, 0, 501).await.unwrap_err();
        assert_eq!(refusal(over_limit).0, ErrorCode::Invalid);
        let orphan_parent = ask(&rig.client, None, Some("album:none".to_owned()), 0, 500)
            .await
            .unwrap_err();
        assert_eq!(refusal(orphan_parent).0, ErrorCode::Invalid);
        let missing = rig
            .client
            .call::<DevicesMusic>(&DeviceMusicParams {
                device_id: (Id::from_bytes([0xee; 16])).into(),
                group_by: None,
                parent_key: None,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(missing).0, ErrorCode::NotFound);

        // Subscribe for `music` events, sync 3 tracks, confirm event + rows.
        let mut listener = owner(rig.server()).await;
        listener.subscribe(&[Topic::Devices]).await.unwrap();
        let mut events = listener.take_events();
        while events.try_recv().is_some() {}

        rig.want_everything(device).await;
        let (outcome, after) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!((after.facts.tracks, after.facts.albums), (3, 1));

        loop {
            let Some(Ok(event)) = events.recv().await else {
                panic!("event stream closed before DeviceChange::Music");
            };
            if let Event::Devices(ev) = event
                && ev.device_id == device.into()
                && ev.changed.contains(&DeviceChange::Music)
            {
                break;
            }
        }

        // The run changed the library, so the device is planned for once more
        // after it is ready, and its revision moves with that. The rows are
        // stamped with the revision it had on both sides of reading them.
        let flat = loop {
            let before = rig.ready(device).await.device.device_revision;
            let flat = ask(&rig.client, None, None, 0, 500).await.unwrap();
            if rig.get(device).await.device.device_revision == before {
                assert_eq!(flat.device_revision, before);
                break flat;
            }
        };
        assert_eq!(flat.total, 3);
        for row in &flat.rows {
            let DeviceMusicRow::Track(track) = row else {
                panic!("expected track row");
            };
            assert!(track.bytes > 0);
            assert!(track.written_at_ms > 0);
            assert_eq!(track.album.as_deref(), Some("Tin Weather"));
            assert_eq!(track.pending, None);
        }

        // Grouping by album, artist, source + parent expansion & paging.
        for by in [
            DeviceGroupBy::Album,
            DeviceGroupBy::Artist,
            DeviceGroupBy::Rule,
        ] {
            let grouped = ask(&rig.client, Some(by), None, 0, 500).await.unwrap();
            assert_eq!(grouped.total, 1);
            let DeviceMusicRow::Group(group) = &grouped.rows[0] else {
                panic!("expected group row");
            };
            assert_eq!(group.tracks, 3);
            assert!(group.bytes > 0);
            assert_eq!(group.pending, None);
            if by == DeviceGroupBy::Album {
                assert_eq!(group.title.as_deref(), Some("Tin Weather"));
                assert_eq!(group.album_tracks, Some(3));
            }
            let expanded = ask(&rig.client, Some(by), Some(group.group_key.clone()), 1, 1)
                .await
                .unwrap();
            assert_eq!(
                (expanded.total, expanded.offset, expanded.rows.len()),
                (3, 1, 1)
            );
            let DeviceMusicRow::Track(track) = &expanded.rows[0] else {
                panic!("expected track row under group");
            };
            assert_eq!(track.parent_key.as_deref(), Some(group.group_key.as_str()));
        }

        // Add a 4th track to the same album: album group gains a pending Add
        // while the 3 on-device track rows themselves have no pending change.
        while events.try_recv().is_some() {}
        write_mp3(
            &rig.music().join("Tin Weather/04.mp3"),
            "a.mp3",
            "Tide Line",
            "Moss Arcade",
            4,
        );
        rig.scan().await;
        rig.until(device, "replanned", |found| {
            found
                .plan
                .as_ref()
                .is_some_and(|plan| plan.counts.add.tracks == 1)
        })
        .await;

        let by_album = ask(&rig.client, Some(DeviceGroupBy::Album), None, 0, 500)
            .await
            .unwrap();
        let DeviceMusicRow::Group(album) = &by_album.rows[0] else {
            panic!("expected album group");
        };
        assert_eq!((album.tracks, album.album_tracks), (3, Some(4)));
        assert_eq!(
            album.pending,
            Some(DevicePendingChange {
                kind: Some(SyncActionKind::Add),
                reason: Some(SyncActionReason::Rule),
                tracks: 1,
            })
        );
        let flat_after_add = ask(&rig.client, None, None, 0, 500).await.unwrap();
        assert!(flat_after_add.rows.iter().all(|row| matches!(
            row,
            DeviceMusicRow::Track(t) if t.pending.is_none()
        )));

        // Remove all sources: every on-device track and group reports pending Remove.
        rig.set(device, |set| set.rules = Some(Vec::new())).await;
        rig.until(device, "remove planned", |found| {
            found
                .plan
                .as_ref()
                .is_some_and(|plan| plan.counts.remove.tracks == 3)
        })
        .await;
        let flat_remove = ask(&rig.client, None, None, 0, 500).await.unwrap();
        assert_eq!(flat_remove.total, 3);
        for row in &flat_remove.rows {
            let DeviceMusicRow::Track(t) = row else {
                panic!("expected track row");
            };
            assert_eq!(
                t.pending,
                Some(DevicePendingChange {
                    kind: Some(SyncActionKind::Remove),
                    reason: Some(SyncActionReason::NotWanted),
                    tracks: 1,
                })
            );
        }
        let album_remove = ask(&rig.client, Some(DeviceGroupBy::Album), None, 0, 500)
            .await
            .unwrap();
        let DeviceMusicRow::Group(album) = &album_remove.rows[0] else {
            panic!("expected album group");
        };
        assert_eq!(
            album.pending,
            Some(DevicePendingChange {
                kind: Some(SyncActionKind::Remove),
                reason: Some(SyncActionReason::NotWanted),
                tracks: 3,
            })
        );
        let source_remove = ask(&rig.client, Some(DeviceGroupBy::Rule), None, 0, 500)
            .await
            .unwrap();
        let DeviceMusicRow::Group(unclaimed) = &source_remove.rows[0] else {
            panic!("expected unclaimed source group");
        };
        assert_eq!(unclaimed.tracks, 3);
        assert_eq!(
            unclaimed.pending,
            Some(DevicePendingChange {
                kind: Some(SyncActionKind::Remove),
                reason: Some(SyncActionReason::NotWanted),
                tracks: 3,
            })
        );

        // Satellite forwards `devices.music` transparently.
        let desk = Server::start(
            HeldDir::take(rig.scratch.0.join("desk-music")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
        )
        .await
        .unwrap();
        let desk_client = owner(&desk).await;
        let invite = rig
            .client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![rig.server().endpoint().to_string()],
                role: Some(TokenRole::Personal),
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        desk_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: key().into(),
                link: invite,
            })
            .await
            .unwrap();
        let forwarded = ask(&desk_client, None, None, 0, 500).await.unwrap();
        assert_eq!(forwarded.total, 3);
        assert_eq!(forwarded.rows, flat_remove.rows);
        desk.stop().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn exclude_done_hides_finished_actions_and_counters_report_partial_failures() {
    bounded(async {
        let (reached, go) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let folder: Arc<Mutex<Option<PathBuf>>> = Arc::default();
        let (here, on, at) = (Arc::clone(&reached), Arc::clone(&go), Arc::clone(&folder));
        let hook = once_at(
            |point| point == RunPoint::BeforeAction(1),
            move || {
                // Put a file in the way of action 1 so it fails after we resume.
                let path = at.lock().unwrap().clone().unwrap();
                std::fs::write(path.join(path_of(2, "Moss Arcade")), b"in the way").unwrap();
                here.store(true, Ordering::SeqCst);
                while !on.load(Ordering::SeqCst) {
                    // sleep: the test says when to go on.
                    std::thread::sleep(Duration::from_millis(5));
                }
                true
            },
        );
        let rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.folder("car").await;
        *folder.lock().unwrap() = Some(path);
        rig.want_everything(device).await;
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        while !reached.load(Ordering::SeqCst) {
            tick().await;
        }

        // Action 0 finished inside the current window; actions 1 & 2 remain.
        let ask = async |state: Option<SyncActionState>,
                         exclude_done: bool,
                         group_by: Option<DeviceGroupBy>| {
            rig.client
                .call::<DevicesActions>(&SyncActionsParams {
                    device_id: device.into(),
                    plan_revision: None,
                    sync_run_id: Some(started.sync_run_id),
                    kind: None,
                    state,
                    exclude_done,
                    sync_rule_id: None,
                    group_by,
                    parent_key: None,
                    offset: 0,
                    limit: 500,
                })
                .await
                .unwrap()
        };
        let all = ask(None, false, None).await;
        assert_eq!(all.total, 3);
        let remaining = ask(None, true, None).await;
        assert_eq!(remaining.total, 2);
        assert!(remaining.rows.iter().all(|row| matches!(
            row,
            DeviceRow::Track(t) if t.state != SyncActionState::Done
        )));
        let remaining_grouped = ask(None, true, Some(DeviceGroupBy::Album)).await;
        assert_eq!(remaining_grouped.total, 1);
        let DeviceRow::Group(group) = &remaining_grouped.rows[0] else {
            panic!("expected album group");
        };
        assert_eq!(group.tracks, 2);
        let empty_intersection = ask(Some(SyncActionState::Done), true, None).await;
        assert_eq!(
            (empty_intersection.total, empty_intersection.rows.len()),
            (0, 0)
        );

        // Let the run finish with 2 done and 1 failed.
        go.store(true, Ordering::SeqCst);
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
        let after = rig.ready(device).await;
        let run = after.run.unwrap();
        assert_eq!(run.outcome, Some(DeviceOutcome::FailedInPart));
        assert_eq!(
            (run.actions_done, run.actions_total, run.actions_failed),
            (2, 3, 1)
        );
        assert!(run.bytes_total > 0);
        assert!(run.bytes_done > 0 && run.bytes_done < run.bytes_total);
        let last = after.device.last_sync.unwrap();
        assert_eq!(last.outcome, DeviceOutcome::FailedInPart);
        assert_eq!(
            (last.actions_done, last.actions_total, last.actions_failed),
            (2, 3, 1)
        );
        assert_eq!(
            (last.bytes_done, last.bytes_total),
            (run.bytes_done, run.bytes_total)
        );
    })
    .await;
}

#[tokio::test]
async fn ejected_at_persists_across_restart_clears_on_reattach_and_is_absent_when_unplugged() {
    bounded(async {
        let mut rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        let attached = rig.ready(device).await;
        assert!(attached.device.connection.attached);
        assert_eq!(attached.device.connection.ejected_at_ms, None);

        // Clean eject stamps `ejected_at_ms` on both list and detail.
        rig.client
            .call::<DevicesEject>(&command(device))
            .await
            .unwrap();
        let ejected = rig
            .until(device, "ejected", |found| {
                !found.device.connection.attached && found.device.connection.ejected_at_ms.is_some()
            })
            .await;
        let stamped = ejected.device.connection.ejected_at_ms.unwrap();
        assert!(stamped > 0);
        let listed = rig
            .list()
            .await
            .into_iter()
            .find(|one| one.device_id == device.into())
            .unwrap();
        assert_eq!(listed.connection.ejected_at_ms, Some(stamped));

        // Survives a hub restart while still away.
        rig.restart().await;
        let after_restart = rig.get(device).await;
        assert!(!after_restart.device.connection.attached);
        assert_eq!(after_restart.device.connection.ejected_at_ms, Some(stamped));

        // Reattaching clears it.
        rig.machine.plug(&root, "1234-ABCD");
        let back = rig.ready(device).await;
        assert!(back.device.connection.attached);
        assert_eq!(back.device.connection.ejected_at_ms, None);

        // Unplugging without ejecting leaves `ejected_at_ms` unset.
        rig.machine.unplug();
        let pulled = rig
            .until(device, "unplugged", |found| {
                !found.device.connection.attached
            })
            .await;
        assert_eq!(pulled.device.connection.ejected_at_ms, None);
    })
    .await;
}

#[tokio::test]
async fn plan_wanted_deduplicates_overlapping_sources_and_precedes_space_cuts() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, _) = rig.folder("small").await;
        let mut second = everything();
        second.sync_rule_id = (Id::from_bytes([0x51; 16])).into();
        rig.set(device, |set| set.rules = Some(vec![everything(), second]))
            .await;
        let full = rig.ready(device).await;
        let plan = full.plan.unwrap();
        assert_eq!((plan.wanted.tracks, plan.wanted.albums), (3, 1));
        assert!(plan.wanted.bytes > 0);
        assert_eq!(plan.wanted.bytes, plan.figures.to_copy_bytes);

        // Constrain space so 1 track is cut: `wanted` still reports all 3 tracks.
        let cluster = full.room.unwrap().after.unwrap().managed_bytes / 3;
        rig.set(device, |set| set.limit_bytes = Patch::Set(cluster * 2 + 1))
            .await;
        let cut_plan = rig.get(device).await.plan.unwrap();
        assert!(!cut_plan.fits);
        assert_eq!((cut_plan.counts.add.tracks, cut_plan.cut.tracks), (2, 1));
        assert_eq!((cut_plan.wanted.tracks, cut_plan.wanted.albums), (3, 1));
        assert_eq!(cut_plan.wanted.bytes, plan.wanted.bytes);
    })
    .await;
}

#[tokio::test]
async fn music_pending_survives_pre_freeze_matches_in_window_actions_and_updates_on_busy_source_change()
 {
    bounded(async {
        let pause_claimed = Arc::new(AtomicBool::new(false));
        let claimed_hit = Arc::new(AtomicBool::new(false));
        let go_claimed = Arc::new(AtomicBool::new(false));
        let pause_action1 = Arc::new(AtomicBool::new(false));
        let action1_hit = Arc::new(AtomicBool::new(false));
        let go_action1 = Arc::new(AtomicBool::new(false));

        let (pc, ch, gc) = (
            Arc::clone(&pause_claimed),
            Arc::clone(&claimed_hit),
            Arc::clone(&go_claimed),
        );
        let (pa, ah, ga) = (
            Arc::clone(&pause_action1),
            Arc::clone(&action1_hit),
            Arc::clone(&go_action1),
        );
        let hook: RunHook = Arc::new(move |point| {
            if point == RunPoint::Claimed && pc.swap(false, Ordering::SeqCst) {
                ch.store(true, Ordering::SeqCst);
                while !gc.load(Ordering::SeqCst) {
                    // sleep: the test says when to go on.
                    std::thread::sleep(Duration::from_millis(5));
                }
            } else if point == RunPoint::BeforeAction(1) && pa.swap(false, Ordering::SeqCst) {
                ah.store(true, Ordering::SeqCst);
                while !ga.load(Ordering::SeqCst) {
                    // sleep: the test says when to go on.
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            true
        });

        let rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, _) = rig.folder("car").await;
        rig.want_everything(device).await;
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Clear sources so all 3 tracks on device are planned for removal.
        rig.set(device, |set| set.rules = Some(Vec::new())).await;
        rig.until(device, "remove planned", |found| {
            found
                .plan
                .as_ref()
                .is_some_and(|plan| plan.counts.remove.tracks == 3)
        })
        .await;

        let mut listener = owner(rig.server()).await;
        listener.subscribe(&[Topic::Devices]).await.unwrap();
        let mut events = listener.take_events();
        while events.try_recv().is_some() {}

        // Start a second sync paused at RunPoint::Claimed (before open/freeze)
        // and then paused again at RunPoint::BeforeAction(1) (after action 0
        // settles in-window).
        pause_claimed.store(true, Ordering::SeqCst);
        pause_action1.store(true, Ordering::SeqCst);
        let started = rig.sync(device, |_| {}).await.unwrap();
        set_soon(&claimed_hit).await;

        // Pre-freeze: `devices.music` must succeed (never `not_found`) and
        // keep showing the plan's pending removes.
        let pre_freeze = rig
            .client
            .call::<DevicesMusic>(&DeviceMusicParams {
                device_id: device.into(),
                group_by: Some(DeviceGroupBy::Album),
                parent_key: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap();
        assert_eq!(pre_freeze.total, 1);
        let DeviceMusicRow::Group(album) = &pre_freeze.rows[0] else {
            panic!("expected album group");
        };
        assert_eq!(
            album.pending,
            Some(DevicePendingChange {
                kind: Some(SyncActionKind::Remove),
                reason: Some(SyncActionReason::NotWanted),
                tracks: 3,
            })
        );

        // Changing sources while the run is busy emits `DeviceChange::Music`
        // immediately (without waiting for the deferred replan).
        while events.try_recv().is_some() {}
        rig.set(device, |set| set.rules = Some(Vec::new())).await;
        loop {
            let Some(Ok(event)) = events.recv().await else {
                panic!("event stream closed before busy devices.set Music event");
            };
            if let Event::Devices(ev) = event
                && ev.device_id == device.into()
                && ev.changed.contains(&DeviceChange::Music)
            {
                break;
            }
        }

        // Release Claimed -> run freezes and finishes action 0 in-window, then
        // pauses at BeforeAction(1).
        go_claimed.store(true, Ordering::SeqCst);
        set_soon(&action1_hit).await;

        // In-window: `devices.actions(excludeDone: true)` and `devices.music`
        // `pending` must agree that only 2 tracks remain pending.
        let remaining = rig
            .client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device.into(),
                plan_revision: None,
                sync_run_id: Some(started.sync_run_id),
                kind: None,
                state: None,
                exclude_done: true,
                sync_rule_id: None,
                group_by: None,
                parent_key: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap();
        assert_eq!(remaining.total, 2);

        let mid_run_album = rig
            .client
            .call::<DevicesMusic>(&DeviceMusicParams {
                device_id: device.into(),
                group_by: Some(DeviceGroupBy::Album),
                parent_key: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap();
        let DeviceMusicRow::Group(album) = &mid_run_album.rows[0] else {
            panic!("expected album group");
        };
        assert_eq!(
            album.pending,
            Some(DevicePendingChange {
                kind: Some(SyncActionKind::Remove),
                reason: Some(SyncActionReason::NotWanted),
                tracks: 2,
            })
        );

        let mid_run_flat = rig
            .client
            .call::<DevicesMusic>(&DeviceMusicParams {
                device_id: device.into(),
                group_by: None,
                parent_key: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap();
        let pending_tracks = mid_run_flat
            .rows
            .iter()
            .filter(|row| matches!(row, DeviceMusicRow::Track(t) if t.pending.is_some()))
            .count();
        assert_eq!(pending_tracks, 2);

        go_action1.store(true, Ordering::SeqCst);
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
    })
    .await;
}

#[tokio::test]
async fn ejected_at_stamps_disk_siblings_skips_reattached_pullout_and_clears_on_forget() {
    bounded(async {
        let mut rig = Rig::new().await;
        let card_a = rig.scratch.0.join("card-a");
        let card_b = rig.scratch.0.join("card-b");
        std::fs::create_dir_all(card_a.join("Sync")).unwrap();
        std::fs::create_dir_all(card_b.join("Sync")).unwrap();
        rig.machine.plug(&card_a, "DISK-A");
        rig.machine.plug(&card_b, "DISK-B");
        rig.machine.one_disk.store(true, Ordering::SeqCst);
        let one = rig.add(&card_a.join("Sync"), "One").await;
        let two = rig.add(&card_b.join("Sync"), "Two").await;
        rig.ready(one).await;
        rig.ready(two).await;

        // Ejecting `one` stamps both `one` and sibling `two` atomically.
        rig.client
            .call::<DevicesEject>(&command(one))
            .await
            .unwrap();
        let got_one = rig
            .until(one, "one ejected", |found| {
                !found.device.connection.attached
            })
            .await;
        let got_two = rig
            .until(two, "two ejected", |found| {
                !found.device.connection.attached
            })
            .await;
        let stamped = got_one.device.connection.ejected_at_ms.unwrap();
        assert_eq!(got_two.device.connection.ejected_at_ms, Some(stamped));

        // Forgetting `two` clears its persisted eject timestamp in library.db.
        rig.client
            .call::<DevicesForget>(&command(two))
            .await
            .unwrap();
        let lib = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
        let ejected: Option<i64> = lib
            .query_row(
                "SELECT ejected_at_ms FROM device WHERE public_uuid = ?1",
                [two.as_bytes()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(ejected, None);
        drop(lib);

        // Crash-retried eject when device reattached in a new boot (`arrivals > 0`)
        // and was then pulled out without ejecting must NOT stamp `ejected_at_ms`.
        rig.machine.plug(&card_a, "DISK-A");
        rig.ready(one).await;
        let stale = command(one);
        rig.stop().await;
        let params = serde_json::to_vec(&stale).unwrap();
        let cmd = ritornel_engine::Command {
            id: stale.command_id.into(),
            fingerprint: ritornel_engine::Fingerprint::of("devices.eject", &params),
        };
        rig.store()
            .begin_eject(cmd, "devices.eject", Id::from_bytes([9; 16]), 1, vec![one])
            .unwrap();
        rig.begin(None).await;
        // Device attaches in the new boot (arrivals == 1), then is pulled out.
        rig.ready(one).await;
        rig.machine.unplug();
        rig.until(one, "pulled", |found| !found.device.connection.attached)
            .await;
        rig.client.call::<DevicesEject>(&stale).await.unwrap();
        assert_eq!(rig.get(one).await.device.connection.ejected_at_ms, None);

        // Positive crash-retry case: eject began while attached, hub restarted
        // with device continuously absent -> retrying stamps `Begun.at_ms`.
        let absent_cmd = command(one);
        rig.stop().await;
        let params = serde_json::to_vec(&absent_cmd).unwrap();
        let cmd = ritornel_engine::Command {
            id: absent_cmd.command_id.into(),
            fingerprint: ritornel_engine::Fingerprint::of("devices.eject", &params),
        };
        let begun = rig
            .store()
            .begin_eject(cmd, "devices.eject", Id::from_bytes([8; 16]), 1, vec![one])
            .unwrap();
        let ritornel_engine::sync::Eject::Begun { at_ms, .. } = begun else {
            panic!("expected Eject::Begun");
        };
        rig.begin(None).await;
        rig.machine.looked().await;
        rig.client.call::<DevicesEject>(&absent_cmd).await.unwrap();
        assert_eq!(
            rig.get(one).await.device.connection.ejected_at_ms,
            Some(at_ms)
        );
    })
    .await;
}

#[tokio::test]
async fn music_shows_no_stale_pending_during_or_after_failed_post_run_read() {
    bounded(async {
        let pause = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let fail_read = Arc::new(AtomicBool::new(false));
        let (p, pd, f) = (
            Arc::clone(&pause),
            Arc::clone(&paused),
            Arc::clone(&fail_read),
        );
        // Hold the post-run inventory right after the run finishes writing its marker.
        let hook = once_at(
            |point| point == RunPoint::MarkerWritten,
            move || {
                p.store(true, Ordering::SeqCst);
                true
            },
        );
        let run = Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(held::Held {
                    pause: Arc::clone(&pause),
                    paused: Arc::clone(&paused),
                    fail_read: Arc::clone(&fail_read),
                    ..held::Held::default()
                })]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let mut rig = Rig::with(run.clone(), Some(hook)).await;
        let (device, _root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        let pre_detail = rig.ready(device).await;
        let pre_plan = pre_detail.plan.unwrap();
        let pre_rev = pre_plan.plan_revision;
        assert_eq!(pre_detail.device.counts, Some(pre_plan.counts));
        let listed_before = rig
            .list()
            .await
            .into_iter()
            .find(|one| one.device_id == device.into())
            .unwrap();
        assert_eq!(listed_before.counts, Some(pre_plan.counts));
        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        set_soon(&pd).await;

        // While the post-run read is held, `state.run` is None and the stored
        // plan is still the pre-run plan (3 adds). `devices.music` must NOT
        // flash those just-synced tracks as pending adds.
        let during_read = rig
            .client
            .call::<DevicesMusic>(&DeviceMusicParams {
                device_id: device.into(),
                group_by: Some(DeviceGroupBy::Album),
                parent_key: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap();
        assert_eq!(during_read.total, 1);
        let DeviceMusicRow::Group(album) = &during_read.rows[0] else {
            panic!("expected album group");
        };
        assert_eq!(album.tracks, 3);
        assert_eq!(album.pending, None);

        // Fail the post-run read with an I/O error before replan and verify
        // the spent plan still does not leak stale pending badges.
        f.store(true, Ordering::SeqCst);
        pause.store(false, Ordering::SeqCst);
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
        let detail_after = rig
            .until(device, "idle after failed read", |found| {
                found.device.activity == DeviceActivity::Idle
            })
            .await;
        // Wait for the device to process a library change while still attached.
        // A plan made from last-seen storage here would survive a restart.
        let revision = detail_after.device.device_revision;
        write_album(&rig.music(), "The Moss Arcade");
        rig.scan().await;
        rig.until(device, "library change processed", |detail| {
            detail.device.device_revision > revision
        })
        .await;
        assert!(rig.get(device).await.plan.is_none());
        let after_failed_read = rig
            .client
            .call::<DevicesMusic>(&DeviceMusicParams {
                device_id: device.into(),
                group_by: Some(DeviceGroupBy::Album),
                parent_key: None,
                offset: 0,
                limit: 500,
            })
            .await
            .unwrap();
        let DeviceMusicRow::Group(album) = &after_failed_read.rows[0] else {
            panic!("expected album group");
        };
        assert_eq!(album.tracks, 3);
        assert_eq!(album.pending, None);

        // After the failed post-run read, the spent plan stays hidden across
        // devices.get, devices.list, and devices.actions, and devices.sync
        // reports `not_read` (not `plan_stale`) since the device has no read.
        assert!(detail_after.plan.is_none());
        assert_eq!(detail_after.device.to_copy_bytes, None);
        assert_eq!(detail_after.device.counts, None);
        assert_eq!(
            detail_after.rules[0].known().unwrap().cut,
            DeviceAmount::default()
        );
        assert_eq!(
            detail_after
                .room
                .expect("room stays cached after failed post-run read")
                .basis,
            DeviceBasis::LastSeen
        );
        let listed_after = rig
            .list()
            .await
            .into_iter()
            .find(|one| one.device_id == device.into())
            .unwrap();
        assert_eq!(listed_after.to_copy_bytes, None);
        assert_eq!(listed_after.counts, None);
        let actions_err = rig
            .client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device.into(),
                plan_revision: Some(pre_rev),
                sync_run_id: None,
                kind: None,
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: None,
                parent_key: None,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(actions_err).0, ErrorCode::PlanStale);
        let sync_err = rig
            .client
            .call::<DevicesSync>(&DeviceSyncParams {
                command_id: key().into(),
                device_id: device.into(),
                plan_revision: pre_rev,
                begin_again: false,
                accept_cut: false,
                skip_retags: false,
            })
            .await
            .unwrap_err();
        assert_eq!(
            refusal(sync_err),
            (ErrorCode::Unavailable, Some("not_read".to_owned()))
        );

        // Restart the hub while the player is still attached and unreadable:
        // previews and cached room live in process memory (not server.db), so
        // no pre-run preview or stale room resurfaces after restart.
        rig.stop().await;
        let server = start(&rig.scratch, Rig::run(run, &rig.machine, None)).await;
        rig.client = owner(&server).await;
        rig.server = Some(server);
        let after_restart = rig
            .until(device, "idle after restart read failure", |found| {
                found.device.activity == DeviceActivity::Idle
                    && reasons(&found.device).contains(&DeviceAttentionCode::ReadFailed)
            })
            .await;
        assert!(after_restart.plan.is_none());
        assert_eq!(after_restart.device.to_copy_bytes, None);
        assert_eq!(after_restart.device.counts, None);
        assert_eq!(
            after_restart.rules[0].known().unwrap().cut,
            DeviceAmount::default()
        );
        assert!(after_restart.room.is_none());
        let actions_after_restart = rig
            .client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device.into(),
                plan_revision: Some(pre_rev),
                sync_run_id: None,
                kind: None,
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: None,
                parent_key: None,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(actions_after_restart).0, ErrorCode::PlanStale);
    })
    .await;
}

// ------------------------------------------------------- plays sent outward

/// Rockbox in the test's hands: its clock shows where it is told to, and it is
/// pulled when it is told to be.
mod held {
    use ritornel_sync::device::{
        Authority, ClockPair, Close, Description, DeviceDriver, DeviceError, DeviceSession,
        Expected, InventoryPage, InventoryScope, Marker, MountedStorage, Object, ObjectKey,
        PlayLine, PlayLog, PlayLogSource, Probe, Progress, Put, Result, Sidecars, Signature,
        Storage,
    };

    use super::*;

    #[derive(Debug, Default)]
    pub(super) struct Held {
        pub(super) inner: ritornel_sync::RockboxDriver,
        pub(super) clock: bool,
        pub(super) clock_utc: bool,
        pub(super) gone: Arc<AtomicBool>,
        /// How many sessions hold it.
        pub(super) held: Arc<AtomicU64>,
        /// Whether nothing more fits on it.
        pub(super) full: Arc<AtomicBool>,
        /// How often its logs were read.
        pub(super) logs: Arc<AtomicU64>,
        /// Whether it is slow to list what is on it, and whether that is
        /// waited for.
        pub(super) pause: Arc<AtomicBool>,
        pub(super) paused: Arc<AtomicBool>,
        /// Whether listing fails with an I/O error (keeping the volume attached).
        pub(super) fail_read: Arc<AtomicBool>,
        pub(super) fail_signature: Arc<AtomicBool>,
    }

    struct Session {
        inner: Option<Box<dyn DeviceSession>>,
        clock: bool,
        clock_utc: bool,
        gone: Arc<AtomicBool>,
        held: Arc<AtomicU64>,
        full: Arc<AtomicBool>,
        logs: Arc<AtomicU64>,
        pause: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        fail_read: Arc<AtomicBool>,
        fail_signature: Arc<AtomicBool>,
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
                clock_utc: self.clock_utc,
                gone: Arc::clone(&self.gone),
                held: Arc::clone(&self.held),
                full: Arc::clone(&self.full),
                logs: Arc::clone(&self.logs),
                pause: Arc::clone(&self.pause),
                paused: Arc::clone(&self.paused),
                fail_read: Arc::clone(&self.fail_read),
                fail_signature: Arc::clone(&self.fail_signature),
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
            probe.clock = self.clock.then(|| {
                let host_ms = SystemClock.now_ms();
                ClockPair {
                    device_ms: if self.clock_utc {
                        host_ms
                    } else {
                        wall_now() * 1000
                    },
                    host_ms,
                }
            });
            Ok(probe)
        }
        fn inventory(
            &mut self,
            scope: &InventoryScope,
            cursor: Option<u64>,
            stopped: &dyn Fn() -> bool,
        ) -> Result<InventoryPage> {
            while self.pause.load(Ordering::SeqCst) {
                if stopped() {
                    return Err(DeviceError::Cancelled);
                }
                self.paused.store(true, Ordering::SeqCst);
                // sleep: the test says when it goes on.
                std::thread::sleep(Duration::from_millis(5));
            }
            if self.fail_read.load(Ordering::SeqCst) {
                return Err(DeviceError::Io(std::io::Error::other("read failed")));
            }
            self.there()?.inventory(scope, cursor, stopped)
        }
        fn stat(&mut self, keys: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
            self.there()?.stat(keys)
        }
        fn read_range(&mut self, key: &ObjectKey, offset: u64, len: usize) -> Result<Vec<u8>> {
            self.there()?.read_range(key, offset, len)
        }
        fn signature(&mut self, key: &ObjectKey) -> Result<Signature> {
            if self.fail_signature.load(Ordering::SeqCst) {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into());
            }
            self.there()?.signature(key)
        }
        fn whole(&mut self, key: &ObjectKey) -> Result<Expected> {
            self.there()?.whole(key)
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
            if self.full.load(Ordering::SeqCst) {
                return Err(DeviceError::NoSpace);
            }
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
        fn flush(&mut self) -> Result<()> {
            self.there()?.flush()
        }
        fn close(mut self: Box<Self>, how: Close) -> Result<()> {
            self.inner.take().map_or(Ok(()), |inner| inner.close(how))
        }
        fn mounted(&mut self) -> Option<&mut dyn MountedStorage> {
            Some(self)
        }
        fn play_log(&mut self) -> Option<&mut dyn PlayLogSource> {
            Some(self)
        }
    }

    impl MountedStorage for Session {
        fn clear_sidecars(
            &mut self,
            authority: &Authority,
            written: &[ObjectKey],
        ) -> Result<Sidecars> {
            let mounted = self.there()?.mounted().ok_or(DeviceError::Unsupported)?;
            mounted.clear_sidecars(authority, written)
        }
    }

    impl PlayLogSource for Session {
        fn play_logs(&mut self) -> Result<Vec<PlayLog>> {
            let source = self.there()?.play_log().ok_or(DeviceError::Unsupported)?;
            source.play_logs()
        }
        fn read_play_log(&mut self, name: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
            self.logs.fetch_add(1, Ordering::SeqCst);
            let source = self.there()?.play_log().ok_or(DeviceError::Unsupported)?;
            source.read_play_log(name, offset, len)
        }
    }
}

#[cfg(feature = "lastfm")]
mod scrobbled {
    use ritornel_contract::CommandId;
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
            let finish = json!({
                "serviceAuthId": login["serviceAuthId"],
                "commandId": CommandId::from(key()),
            });
            rig.client
                .call_raw("lastfm.signInFinish", finish)
                .await
                .unwrap();
            rig.client
                .call_raw(
                    "lastfm.setScrobbling",
                    json!({"on": true, "commandId": CommandId::from(key())}),
                )
                .await
                .unwrap();
            // Backdate `scrobble_from_ms` so the 4-minute play logged 1 second
            // later has a derived start time after scrobbling was enabled.
            {
                let db =
                    rusqlite::Connection::open(rig.scratch.data_dir().join("server.db")).unwrap();
                db.execute(
                    "UPDATE service_session
                     SET scrobble_from_ms = scrobble_from_ms - 600000
                     WHERE service = 'lastfm'",
                    [],
                )
                .unwrap();
            }
            let (device, root) = plugged(&rig).await;
            rig.want_everything(device).await;
            rig.set(device, |set| set.scrobble_plays = Some(true)).await;
            rig.synced(device, |ask| ask.begin_again = true).await;
            let probe = rig.get(device).await.probe.unwrap();
            assert!(probe.clock.is_some());
            assert!(rig.get(device).await.device.connect_by_at_ms.is_none());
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
                            .any(|one| one.delivery == DeviceDelivery::Accepted)
                    })
                })
                .await;
            assert_eq!(delivered.plays.unwrap().count, 1);
            assert!(delivered.device.connect_by_at_ms.is_some());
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
                        == DeviceDelivery::NotSent {
                            why: DeviceNotSent::ScrobblingOff
                        })
            );
            assert_eq!(fake.scrobbled().len(), 1);
        })
        .await;
    }
}

#[tokio::test]
async fn log_clock_is_seeded_from_probe_changed_with_set_and_updates_skew_and_plays() {
    bounded(async {
        let run = Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(held::Held {
                    clock: true,
                    clock_utc: true,
                    ..held::Held::default()
                })]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let mut rig = Rig::with(run, None).await;
        // Fix the listener's zone to UTC-10 (no DST) so Local vs UTC differs
        // deterministically by 10 hours on every machine and CI runner.
        {
            let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
            db.execute(
                "UPDATE listener
                 SET zone_periods_json =
                     '[{\"zoneName\":\"Pacific/Honolulu\",\"fromMs\":null,\"toMs\":null}]',
                     zones_rev = rev + 1,
                     rev = rev + 1
                 WHERE id = (SELECT min(id) FROM listener)",
                [],
            )
            .unwrap();
        }
        // Folders carry no log clock and refuse `logClock` updates.
        let (folder, _) = rig.folder("plain").await;
        assert_eq!(rig.get(folder).await.settings.log_clock, None);
        let mut bad = settings(folder);
        bad.log_clock = Some(DeviceLogClock::Utc);
        let err = rig.client.call::<DevicesSet>(&bad).await.unwrap_err();
        assert_eq!(refusal(err).0, ErrorCode::Invalid);

        // Hosted Rockbox build seeds `logClock: utc` on first probe.
        let root = player(&rig);
        std::fs::write(
            root.join(".rockbox/rockbox-info.txt"),
            "Target: hibyr1\nCPU: hosted\nVersion: 4.0-invented\n",
        )
        .unwrap();
        rig.machine.plug(&root, "1234-ABCD");
        let device = loop {
            if let Some(found) = rig
                .list()
                .await
                .into_iter()
                .find(|one| one.kind == DeviceKind::Portable)
            {
                break found.device_id;
            }
            tick().await;
        };
        let first = rig.ready(device.into()).await;
        assert_eq!(first.settings.log_clock, Some(DeviceLogClock::Utc));
        let utc_skew = first
            .probe
            .as_ref()
            .unwrap()
            .clock
            .unwrap()
            .skew_ms
            .unwrap();
        assert!(
            utc_skew.abs() < 5_000,
            "utc skew should be ~0, got {utc_skew}"
        );

        rig.want_everything(device.into()).await;
        let (outcome, _) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Write a UTC-stamped play line and replug to ingest it.
        next_second().await;
        let utc_end_s = ritornel_engine::Clock::now_ms(&SystemClock).div_euclid(1000);
        log_line(&root, utc_end_s, 1);
        rig.machine.unplug();
        rig.until(device.into(), "away", |found| {
            !found.device.connection.attached
        })
        .await;
        rig.machine.plug(&root, "1234-ABCD");
        rig.until(device.into(), "play read", |found| {
            found.plays.as_ref().is_some_and(|plays| plays.count == 1)
        })
        .await;
        let plays_utc = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        let expected_start_ms = utc_end_s * 1000 - 240_000;
        assert_eq!(plays_utc.plays[0].at_ms, Some(expected_start_ms));

        // Subscribe for device + library events, drain any earlier events, then
        // verify a non-play `devices.set` emits no `library` event while
        // flipping `logClock` emits BOTH `devices` (`Plays`) and `library` (`Stats`).
        let mut events = rig.client.take_events();
        rig.client
            .subscribe(&[Topic::Devices, Topic::Library])
            .await
            .unwrap();
        while events.try_recv().is_some() {}
        rig.set(device.into(), |set| {
            set.name = Some("Hiby Renamed".to_owned())
        })
        .await;
        loop {
            match events.recv().await.expect("event stream open").unwrap() {
                Event::Devices(ev)
                    if ev.device_id == device && ev.changed.contains(&DeviceChange::Settings) =>
                {
                    break;
                }
                Event::Library(ev) => {
                    panic!("renaming a device must not emit a library event: {ev:?}");
                }
                _ => {}
            }
        }
        while events.try_recv().is_some() {}

        rig.set(device.into(), |set| {
            set.log_clock = Some(DeviceLogClock::Local)
        })
        .await;
        let (mut saw_plays, mut saw_library_stats) = (false, false);
        while !(saw_plays && saw_library_stats) {
            match events.recv().await.expect("event stream open").unwrap() {
                Event::Devices(ev)
                    if ev.device_id == device && ev.changed.contains(&DeviceChange::Plays) =>
                {
                    saw_plays = true;
                }
                Event::Library(ev) if ev.changed == vec![LibraryChange::Stats] => {
                    saw_library_stats = true;
                }
                _ => {}
            }
        }

        // Under `local` (UTC-10), the UTC clock reading is 10 hours ahead, and
        // the UTC play line now falls 10 hours in the future (undated).
        let detail_local = rig.get(device.into()).await;
        assert_eq!(detail_local.settings.log_clock, Some(DeviceLogClock::Local));
        let local_skew = detail_local
            .probe
            .as_ref()
            .unwrap()
            .clock
            .unwrap()
            .skew_ms
            .unwrap();
        assert!(
            (local_skew - 10 * 3_600_000).abs() < 5_000,
            "local skew should be +10h, got {local_skew}"
        );
        let plays_local = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays_local.plays[0].at_ms, None);

        // Switching back to `utc` restores both skew and derived play time, and
        // a subsequent non-hosted probe never overwrites stored `log_clock`.
        rig.set(device.into(), |set| {
            set.log_clock = Some(DeviceLogClock::Utc)
        })
        .await;
        let restored = rig.get(device.into()).await;
        assert_eq!(restored.settings.log_clock, Some(DeviceLogClock::Utc));
        let restored_skew = restored
            .probe
            .as_ref()
            .unwrap()
            .clock
            .unwrap()
            .skew_ms
            .unwrap();
        assert!(restored_skew.abs() < 5_000);
        let plays_restored = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays_restored.plays[0].at_ms, Some(expected_start_ms));

        std::fs::write(
            root.join(".rockbox/rockbox-info.txt"),
            "Target: ipodvideo\nCPU: PP5021C\nVersion: 4.0-invented\n",
        )
        .unwrap();
        rig.machine.unplug();
        rig.until(device.into(), "away", |found| {
            !found.device.connection.attached
        })
        .await;
        rig.machine.plug(&root, "1234-ABCD");
        let after_reprobe = rig.ready(device.into()).await;
        assert_eq!(after_reprobe.settings.log_clock, Some(DeviceLogClock::Utc));

        // Forgetting the player and re-adopting it starts a fresh endpoint:
        // its `log_clock` seeds from the probe (`local`) and the pre-existing
        // log is baselined with zero observations.
        rig.client
            .call::<DevicesForget>(&command(device.into()))
            .await
            .unwrap();
        rig.machine.unplug();
        rig.machine.looked().await;
        rig.machine.plug(&root, "1234-ABCD");
        let reborn = loop {
            if let Some(found) = rig
                .list()
                .await
                .into_iter()
                .find(|one| one.kind == DeviceKind::Portable && one.device_id != device)
            {
                break found.device_id;
            }
            tick().await;
        };
        let _ = rig.ready(reborn.into()).await;
        rig.want_everything(reborn.into()).await;
        let (outcome, adopted) = rig
            .synced(reborn.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(adopted.settings.log_clock, Some(DeviceLogClock::Local));
        let plays_reborn = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: reborn,
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays_reborn.total, 0);
        assert!(expected_start_ms > 0);
    })
    .await;
}

#[tokio::test]
async fn artist_group_rows_prefer_portraits_and_fall_back_to_album_art() {
    bounded(async {
        let rig = Rig::new().await;
        // Add a second artist with its own album cover and put a cover on Moss Arcade's album.
        const COVER_A: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 144, 11,
            232, 1, 0, 1, 138, 0, 251, 147, 186, 122, 255, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        const COVER_B: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 232, 177,
            145, 3, 0, 2, 62, 0, 231, 111, 44, 64, 195, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        std::fs::write(rig.music().join("Tin Weather/cover.png"), COVER_A).unwrap();
        let other_dir = rig.music().join("Clear Signal");
        write_mp3(
            &other_dir.join("01.mp3"),
            "a.mp3",
            "Far Harbor",
            "Cinder Loop",
            1,
        );
        std::fs::write(other_dir.join("cover.png"), COVER_B).unwrap();
        rig.scan().await;

        // Attach a portrait to Moss Arcade only; Cinder Loop keeps only its album cover.
        let portrait_id = Id::from_bytes([0xde; 16]);
        let cinder_cover_id: Id;
        {
            let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
            db.execute(
                "INSERT INTO source
                   (role, kind, public_uuid, server_id, name, created_at_ms, rev)
                 VALUES ('images', 'images', X'11111111111111111111111111111111',
                         (SELECT min(id) FROM server), 'artists', 1, 1)",
                [],
            )
            .unwrap();
            let folder = db.last_insert_rowid();
            db.execute(
                "INSERT INTO image
                  (id, public_uuid, content_hash, mime_type, width, height, size_bytes, rev)
                 VALUES (900, ?1, randomblob(32), 'image/jpeg', 16, 16, 100, 1)",
                [portrait_id.as_bytes()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO artist_image
                  (artist_id, kind, image_id, folder_id, path, matched_by, rev)
                 SELECT id, 'portrait', 900, ?1, 'moss/portrait.jpg', 'name', 1
                 FROM artist
                 WHERE display_name = 'Moss Arcade'
                   AND NOT EXISTS (
                     SELECT 1 FROM entity_successor s
                     WHERE s.entity_id = artist.id AND s.kind = 'artist'
                   )",
                [folder],
            )
            .unwrap();
            let raw: [u8; 16] = db
                .query_row(
                    "SELECT p.public_uuid
                     FROM release r
                     JOIN image p ON p.id = r.display_image_id
                     JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
                     WHERE ac.display_text = 'Cinder Loop'
                       AND NOT EXISTS (
                         SELECT 1 FROM entity_successor s
                         WHERE s.entity_id = r.id AND s.kind = 'release'
                       )",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            cinder_cover_id = Id::from_bytes(raw);
        }

        let (device, _) = rig.folder("art").await;
        rig.want_everything(device).await;
        let revision = rig.ready(device).await.plan.unwrap().plan_revision;

        // Planned actions grouped by artist: Moss Arcade -> portrait, Cinder Loop -> album cover.
        let actions = rig
            .client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device.into(),
                plan_revision: Some(revision),
                sync_run_id: None,
                kind: None,
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: Some(DeviceGroupBy::Artist),
                parent_key: None,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        let art_by_title: BTreeMap<_, _> = actions
            .rows
            .iter()
            .filter_map(|row| match row {
                DeviceRow::Group(group) => Some((group.title.clone()?, group.image_id)),
                DeviceRow::Track(_) => None,
            })
            .collect();
        assert_eq!(
            art_by_title.get("Moss Arcade"),
            Some(&Some(portrait_id.into()))
        );
        assert_eq!(
            art_by_title.get("Cinder Loop"),
            Some(&Some(cinder_cover_id.into()))
        );

        // Synced on-device music grouped by artist: same portrait + fallback behavior.
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        let music = rig
            .client
            .call::<DevicesMusic>(&DeviceMusicParams {
                device_id: device.into(),
                group_by: Some(DeviceGroupBy::Artist),
                parent_key: None,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        let music_art: BTreeMap<_, _> = music
            .rows
            .iter()
            .filter_map(|row| match row {
                DeviceMusicRow::Group(group) => Some((group.title.clone()?, group.image_id)),
                DeviceMusicRow::Track(_) => None,
            })
            .collect();
        assert_eq!(
            music_art.get("Moss Arcade"),
            Some(&Some(portrait_id.into()))
        );
        assert_eq!(
            music_art.get("Cinder Loop"),
            Some(&Some(cinder_cover_id.into()))
        );
    })
    .await;
}

#[tokio::test]
async fn spent_plan_is_hidden_during_post_run_read() {
    bounded(async {
        let (hook, reached, go) = held_at(|point| point == RunPoint::AfterRun);
        let rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, _) = rig.folder("spent").await;
        rig.want_everything(device).await;
        let pre_detail = rig.ready(device).await;
        let pre_plan = pre_detail.plan.unwrap();
        let pre_rev = pre_plan.plan_revision;
        assert_eq!(pre_detail.device.counts, Some(pre_plan.counts));
        let listed_before = rig
            .list()
            .await
            .into_iter()
            .find(|one| one.device_id == device.into())
            .unwrap();
        assert_eq!(listed_before.counts, Some(pre_plan.counts));

        let mut listener = owner(rig.server()).await;
        listener.subscribe(&[Topic::Devices]).await.unwrap();
        let mut events = listener.take_events();
        while events.try_recv().is_some() {}

        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        set_soon(&reached).await;

        // Marking the pre-run plan spent emits `DeviceChange::Plan` so
        // clients watching `Plan` drop the stale preview even if the read fails.
        let mut saw_spent_plan_event = false;
        while !saw_spent_plan_event {
            let Some(Ok(event)) = events.recv().await else {
                panic!("event stream closed before post-run Plan event");
            };
            if let Event::Devices(ev) = event
                && ev.device_id == device.into()
                && ev.run.is_none()
                && ev.changed.contains(&DeviceChange::Plan)
            {
                saw_spent_plan_event = true;
            }
        }

        // Between run end and the fresh post-run replan, the spent pre-run plan
        // must not resurface through devices.get, devices.list, devices.actions,
        // or devices.resolve.
        let during_read = rig.get(device).await;
        assert_eq!(during_read.device.activity, DeviceActivity::Reading);
        assert_eq!(during_read.device.to_copy_bytes, None);
        assert_eq!(during_read.device.counts, None);
        assert!(during_read.plan.is_none());
        assert_eq!(
            during_read.rules[0].known().unwrap().cut,
            DeviceAmount::default()
        );
        let room = during_read
            .room
            .expect("room stays present without jumping");
        assert_eq!(room.basis, DeviceBasis::LastSeen);
        assert!(room.after.is_none());
        assert!(room.over_bytes.is_none());

        let listed = rig
            .list()
            .await
            .into_iter()
            .find(|one| one.device_id == device.into())
            .unwrap();
        assert_eq!(listed.to_copy_bytes, None);
        assert_eq!(listed.counts, None);

        let err = rig
            .client
            .call::<DevicesActions>(&SyncActionsParams {
                device_id: device.into(),
                plan_revision: Some(pre_rev),
                sync_run_id: None,
                kind: None,
                state: None,
                exclude_done: false,
                sync_rule_id: None,
                group_by: Some(DeviceGroupBy::Album),
                parent_key: None,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(err).0, ErrorCode::PlanStale);

        let resolve_err = rig
            .client
            .call::<DevicesResolve>(&ResolveDeviceParams {
                command_id: key().into(),
                device_id: device.into(),
                plan_revision: pre_rev,
                choices: Vec::new(),
                all: Some(DeviceChoice::Skip),
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(resolve_err).0, ErrorCode::PlanStale);

        // Release post-run read & replan -> fresh empty plan lands cleanly.
        go.store(true, Ordering::SeqCst);
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Succeeded
        );
        let after = rig.ready(device).await;
        let plan = after.plan.expect("fresh post-run plan");
        assert!(plan.plan_revision > pre_rev);
        assert_eq!(plan.counts.add.tracks, 0);
        assert_eq!(after.device.to_copy_bytes, Some(0));
        assert_eq!(after.device.counts, Some(plan.counts));
        let listed_after = rig
            .list()
            .await
            .into_iter()
            .find(|one| one.device_id == device.into())
            .unwrap();
        assert_eq!(listed_after.to_copy_bytes, Some(0));
        assert_eq!(listed_after.counts, Some(plan.counts));
    })
    .await;
}

#[tokio::test]
async fn a_changed_file_keeps_its_log_line_unmatched_when_the_run_cannot_start() {
    changed_file_plays(false).await;
}

#[tokio::test]
async fn an_unreadable_signature_keeps_only_that_files_play_unmatched() {
    changed_file_plays(true).await;
}

async fn changed_file_plays(unreadable: bool) {
    bounded(async {
        let driver = held::Held::default();
        let fail_signature = Arc::clone(&driver.fail_signature);
        let run = Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(driver)]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let rig = Rig::with(run, None).await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        assert_eq!(
            rig.synced(device, |ask| ask.begin_again = true).await.0,
            DeviceOutcome::Complete
        );
        fail_signature.store(unreadable, Ordering::SeqCst);
        // Change the file after approval. The run reads the log, then refuses
        // the now-stale preview. The second track still matches its baseline.
        std::fs::write(root.join(path_of(1, "Moss Arcade")), b"another song").unwrap();
        log_line(&root, wall_now(), 1);
        log_line(&root, wall_now(), 2);
        let started = rig.sync(device, |_| {}).await.unwrap();
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Failed
        );
        let found = rig.ready(device).await;
        assert_eq!(found.run.unwrap().outcome, Some(DeviceOutcome::NotStarted));
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::Conflict));
        let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
        let count: i64 = db
            .query_row(
                "SELECT plays_read FROM sync_run WHERE public_uuid = ?1",
                [started.sync_run_id.as_bytes()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device.into(),
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 2);
        let changed = plays
            .plays
            .iter()
            .find(|play| play.path.as_deref() == Some(path_of(1, "Moss Arcade").as_str()))
            .unwrap();
        assert_eq!(changed.track_id, None);
        assert_eq!(
            changed.delivery,
            DeviceDelivery::NotSent {
                why: DeviceNotSent::Unmatched
            }
        );
        assert_eq!(
            plays.plays.iter().filter(|p| p.track_id.is_some()).count(),
            1
        );
    })
    .await;
}

#[tokio::test]
async fn stopping_a_hub_interrupts_the_first_device_inventory() {
    bounded(async {
        let driver = held::Held::default();
        let pause = Arc::clone(&driver.pause);
        let paused = Arc::clone(&driver.paused);
        pause.store(true, Ordering::SeqCst);
        let run = Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(driver)]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let mut rig = Rig::with(run, None).await;
        plugged(&rig).await;
        set_soon(&paused).await;
        let server = rig.server.take().unwrap();
        let mut stop = tokio::spawn(server.stop());
        let result = tokio::time::timeout(ritornel_client::launch::STOP_WAIT, &mut stop).await;
        pause.store(false, Ordering::SeqCst);
        result
            .expect("the stop command timed out during inventory")
            .unwrap()
            .unwrap();
    })
    .await;
}

#[tokio::test]
async fn unverified_storage_does_not_ingest_play_log_before_or_after_begin_again() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(rig.ready(device).await.plays.unwrap().count, 0);

        // Wait one second so the foreign log line's timestamp falls inside
        // epoch 1's lifetime and WOULD match epoch 1 without provenance gating.
        next_second().await;

        // Unplug, replace the card contents with a foreign marker, and write a
        // playback log line matching one of epoch 1's synced paths at `wall_now()`.
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        let _ = std::fs::remove_dir_all(root.join("Music"));
        let foreign = ritornel_sync::device::RootMarker {
            target: ritornel_sync::device::Token([0x99; 16]),
            root: ritornel_sync::device::Token([0x88; 16]),
            epoch: 1,
            run: None,
        };
        std::fs::write(root.join(".ritornel/root.json"), foreign.to_text()).unwrap();
        log_line(&root, wall_now(), 1);

        rig.machine.plug(&root, "1234-ABCD");
        let found = rig.ready(device).await;
        assert!(reasons(&found.device).contains(&DeviceAttentionCode::AnotherDevices));
        assert!(found.start.requires_begin_again);
        assert_eq!(
            found.plays.unwrap().count,
            0,
            "play log must not be ingested against an endpoint whose marker is foreign"
        );

        // Now begin again on the swapped storage. The pre-existing foreign line
        // is baselined as raw bytes with zero observations and must never match
        // epoch 1 or epoch 2.
        let (outcome, after_begin) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(after_begin.plays.unwrap().count, 0);
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device.into(),
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 0);

        // A genuinely new play recorded AFTER epoch 2 wrote the track DOES match.
        next_second().await;
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        log_line(&root, wall_now(), 1);
        rig.machine.plug(&root, "1234-ABCD");
        rig.until(device, "epoch 2 play read", |found| {
            found.plays.as_ref().is_some_and(|p| p.count == 1)
        })
        .await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device.into(),
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 1);
        assert_eq!(plays.plays[0].title.as_deref(), Some("Paper Kites"));
    })
    .await;
}

#[tokio::test]
async fn new_device_play_log_setting_changes_advance_plan_revision() {
    bounded(async {
        let rig = Rig::new().await;
        let root = player(&rig);
        log_line(&root, 1_700_000_000, 1);
        let (device, _root) = plugged_at(&rig, root).await;
        let initial = rig.ready(device).await;
        assert_eq!(initial.device.setup, DeviceSetup::New);
        assert!(initial.start.can_sync);
        assert!(initial.start.requires_begin_again);
        let rev1 = initial.plan.as_ref().unwrap().plan_revision;

        rig.set(device, |set| set.scrobble_plays = Some(true)).await;
        let rev2 = rig.ready(device).await.plan.unwrap().plan_revision;
        assert!(
            rev2 > rev1,
            "toggling scrobblePlays must advance planRevision"
        );

        rig.set(device, |set| set.log_clock = Some(DeviceLogClock::Utc))
            .await;
        let rev3 = rig.ready(device).await.plan.unwrap().plan_revision;
        assert!(rev3 > rev2, "toggling logClock must advance planRevision");

        rig.set(device, |set| set.read_plays = Some(false)).await;
        let after_off = rig.ready(device).await;
        let plan_off = after_off.plan.unwrap();
        assert!(
            plan_off.plan_revision > rev3,
            "toggling readPlays must advance planRevision"
        );
    })
    .await;
}

#[tokio::test]
async fn paths_blocked_attention_and_expected_rules_revision_conflict() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, path) = rig.folder("car").await;
        let initial = rig.ready(device).await;
        assert_eq!(initial.rules_revision, 0);

        // Stale expected_rules_revision fails with Conflict (reason: rules_stale).
        let mut stale = settings(device);
        stale.rules = Some(vec![everything()]);
        stale.expected_rules_revision = Some(7);
        let err = rig.client.call::<DevicesSet>(&stale).await.unwrap_err();
        assert_eq!(
            refusal(err),
            (ErrorCode::Conflict, Some("rules_stale".to_owned()))
        );

        // Matching expected_rules_revision succeeds and bumps rules_revision.
        let mut ok_set = settings(device);
        ok_set.rules = Some(vec![everything()]);
        ok_set.expected_rules_revision = Some(0);
        ok_set.reserve_bytes = Patch::Set(0);
        rig.client.call::<DevicesSet>(&ok_set).await.unwrap();
        let after = rig.ready(device).await;
        assert_eq!(after.rules_revision, 1);

        // Place an unmanaged file at a target path: triggers PathsBlocked attention.
        let blocking = path.join(path_of(1, "Moss Arcade"));
        std::fs::create_dir_all(blocking.parent().unwrap()).unwrap();
        std::fs::write(&blocking, b"unmanaged").unwrap();
        rig.read_again(device).await;
        let blocked = rig.ready(device).await;
        assert_eq!(blocked.plan.as_ref().unwrap().counts.blocked.tracks, 1);
        assert!(reasons(&blocked.device).contains(&DeviceAttentionCode::PathsBlocked));
    })
    .await;
}

#[tokio::test]
async fn run_error_redacts_detail_without_folders_manage_and_resolve_rejects_superseded_plan() {
    bounded(async {
        let marker_dir: Arc<Mutex<Option<PathBuf>>> = Arc::default();
        let target_dir = Arc::clone(&marker_dir);
        let hook: RunHook = Arc::new(move |point| {
            if point == RunPoint::Claimed
                && let Some(root) = target_dir.lock().unwrap().take()
            {
                let marker_root = root.join(".ritornel");
                let _ = std::fs::remove_dir_all(&marker_root);
                let _ = std::fs::write(&marker_root, b"not a directory");
            }
            true
        });
        let rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, path) = rig.set_up("car").await;

        // First exercise atomic `devices.resolve`: resolving against a conflict
        // revision supersedes it so a competing resolve on the same revision
        // fails with `plan_stale`.
        let mine = path.join(path_of(1, "Moss Arcade"));
        std::fs::write(&mine, b"changed").unwrap();
        rig.read_again(device).await;
        let conflicted = rig.ready(device).await;
        let conflict_rev = conflicted.plan.unwrap().plan_revision;
        let resolve_key = key();
        let resolved = rig
            .client
            .call::<DevicesResolve>(&ResolveDeviceParams {
                command_id: resolve_key.into(),
                device_id: device.into(),
                plan_revision: conflict_rev,
                choices: Vec::new(),
                all: Some(DeviceChoice::Skip),
            })
            .await
            .unwrap();
        assert!(resolved.receipt.library_revision.is_some());
        let replayed = rig
            .client
            .call::<DevicesResolve>(&ResolveDeviceParams {
                command_id: resolve_key.into(),
                device_id: device.into(),
                plan_revision: conflict_rev,
                choices: Vec::new(),
                all: Some(DeviceChoice::Skip),
            })
            .await
            .unwrap();
        assert_eq!(
            replayed.receipt.library_revision,
            resolved.receipt.library_revision
        );
        let after_resolve = rig.ready(device).await;
        assert!(
            after_resolve
                .plan
                .as_ref()
                .is_some_and(|p| p.plan_revision > conflict_rev)
        );
        let stale_resolve = rig
            .client
            .call::<DevicesResolve>(&ResolveDeviceParams {
                command_id: key().into(),
                device_id: device.into(),
                plan_revision: conflict_rev,
                choices: Vec::new(),
                all: Some(DeviceChoice::KeepDevice),
            })
            .await
            .unwrap_err();
        assert_eq!(refusal(stale_resolve).0, ErrorCode::PlanStale);

        // Now trigger a `read_failed` run error carrying an OS error detail and
        // confirm a `Personal` session (without `folders:manage`) still sees the
        // typed error code while its `detail` is redacted to `None`.
        *marker_dir.lock().unwrap() = Some(path.clone());
        let started = rig.sync(device, |_| {}).await.unwrap();
        assert_eq!(
            rig.ended(started.job.job_id.into()).await.0,
            JobState::Failed
        );

        let owner_detail = rig.get(device).await;
        let owner_err = owner_detail
            .run
            .as_ref()
            .and_then(|run| run.error.as_ref())
            .expect("owner sees typed run error");
        assert_eq!(owner_err.code, SyncRunErrorCode::ReadFailed);
        assert!(
            owner_err.detail.as_deref().is_some_and(|d| !d.is_empty()),
            "owner sees unredacted detail"
        );

        let (outgoing, incoming) = rig.server().connect_in_memory(TokenRole::Personal);
        let personal = greeted(Client::over_memory(outgoing, incoming)).await;
        let personal_detail = personal
            .call::<DevicesGet>(&DeviceParams {
                device_id: device.into(),
            })
            .await
            .unwrap();
        let personal_err = personal_detail
            .run
            .as_ref()
            .and_then(|run| run.error.as_ref())
            .expect("personal session sees typed run error code");
        assert_eq!(personal_err.code, SyncRunErrorCode::ReadFailed);
        assert_eq!(personal_err.detail, None);
    })
    .await;
}

#[tokio::test]
async fn begin_again_with_read_plays_off_baselines_logs_and_refuses_oversized() {
    bounded(async {
        let rig = Rig::new().await;
        let (device, root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        rig.set(device, |set| set.read_plays = Some(false)).await;
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Swap to foreign storage while `readPlays` is off. An oversized log
        // must still block `beginAgain` with `log_too_long` so pre-adoption
        // bytes can never bypass baselining.
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        let _ = std::fs::remove_dir_all(root.join("Music"));
        let foreign = ritornel_sync::device::RootMarker {
            target: ritornel_sync::device::Token([0x99; 16]),
            root: ritornel_sync::device::Token([0x77; 16]),
            epoch: 1,
            run: None,
        };
        std::fs::write(root.join(".ritornel/root.json"), foreign.to_text()).unwrap();
        let log = root.join(".rockbox/playback.log");
        {
            let file = std::fs::File::create(&log).unwrap();
            file.set_len((64 << 20) + 1).unwrap();
        }
        rig.machine.plug(&root, "1234-ABCD");
        let blocked = rig.ready(device).await;
        assert!(reasons(&blocked.device).contains(&DeviceAttentionCode::LogTooLong));
        assert!(!blocked.start.can_sync);
        let refused = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap_err();
        assert_eq!(
            refusal(refused),
            (ErrorCode::Unavailable, Some("log_too_long".to_owned()))
        );

        // Replace with a normal foreign log containing both a complete line at
        // track 1's path and an unterminated trailing line at track 2's path.
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        let pre = format!(
            "# Started\n{}:240000:240000:/<HDD0>/{}\n{}:240000:240000:/<HDD0>/{}",
            wall_now(),
            path_of(1, "Moss Arcade"),
            wall_now(),
            path_of(2, "Moss Arcade")
        );
        std::fs::write(&log, &pre).unwrap();
        rig.machine.plug(&root, "1234-ABCD");
        let ready = rig.ready(device).await;
        assert!(!reasons(&ready.device).contains(&DeviceAttentionCode::LogTooLong));
        assert!(ready.start.requires_begin_again);
        assert!(ready.start.can_sync);

        // Begin again with `readPlays` still off: pre-adoption bytes (including
        // the unterminated trailing line) are baselined with zero observations.
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Now terminate the pre-adoption partial line AND append a genuine
        // epoch 2 play, then turn `readPlays` back on.
        next_second().await;
        rig.machine.unplug();
        rig.until(device, "away", |found| !found.device.connection.attached)
            .await;
        let after = format!(
            "{pre}\n{}:240000:240000:/<HDD0>/{}\n",
            wall_now(),
            path_of(1, "Moss Arcade")
        );
        std::fs::write(&log, after).unwrap();
        rig.set(device, |set| set.read_plays = Some(true)).await;
        rig.machine.plug(&root, "1234-ABCD");
        rig.until(device, "epoch 2 play read", |found| {
            found.plays.as_ref().is_some_and(|p| p.count == 1)
        })
        .await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device.into(),
                offset: 0,
                limit: 10,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 1);
        assert_eq!(plays.plays[0].title.as_deref(), Some("Paper Kites"));
    })
    .await;
}

mod persistent {
    use ritornel_sync::device::{
        Authority, Close, Description, DeviceDriver, DeviceError, DeviceSession, Digest, Expected,
        InventoryPage, InventoryScope, Marker, MetadataMode, Object, ObjectKey, ObjectKeyKind,
        PlaySource, Probe, Progress, Put, Result, Signature, Storage, Token, Volume,
    };

    use super::*;

    #[derive(Debug, Default)]
    struct State {
        next_id: u128,
        marker: Option<String>,
        objects: BTreeMap<u128, (Object, Expected, Vec<u8>)>,
        /// On the next `Replace`, publish the new object first, leave the old
        /// one in place, and fail with `DeviceError::Busy`.
        fail_replace_delete_once: bool,
    }

    /// An in-memory persistent-key device: assigns monotonic 128-bit IDs on
    /// `put` and rewrites every file's flat filename to a duplicate name.
    #[derive(Debug, Clone)]
    pub(super) struct Driver {
        state: Arc<Mutex<State>>,
    }

    impl Driver {
        pub(super) fn new() -> Self {
            let mut state = State {
                next_id: 0x100,
                marker: None,
                objects: BTreeMap::new(),
                fail_replace_delete_once: false,
            };
            // Pre-populate an unmanaged track with the same flat filename that
            // every managed track will be rewritten to.
            let unmanaged_bytes = b"unmanaged track on device".to_vec();
            let unmanaged_expected = Expected {
                signature: Signature {
                    bytes: unmanaged_bytes.len() as u64,
                    sampled: Digest([0xee; 32]),
                },
                digest: Digest([0xee; 32]),
            };
            state.objects.insert(
                0x99,
                (
                    Object {
                        key: ObjectKey::Persistent(0x99),
                        path: "01 Rewritten.flac".to_owned(),
                        bytes: unmanaged_bytes.len() as u64,
                        modified_ms: Some(1),
                    },
                    unmanaged_expected,
                    unmanaged_bytes,
                ),
            );
            Self {
                state: Arc::new(Mutex::new(state)),
            }
        }

        pub(super) fn count(&self) -> usize {
            self.state.lock().unwrap().objects.len()
        }

        pub(super) fn keys(&self) -> Vec<u128> {
            self.state.lock().unwrap().objects.keys().copied().collect()
        }

        pub(super) fn first_managed(&self) -> (Expected, Vec<u8>) {
            let state = self.state.lock().unwrap();
            let (_, expected, bytes) = state
                .objects
                .iter()
                .find(|(id, _)| **id > 0x100)
                .map(|(_, entry)| entry)
                .unwrap();
            (*expected, bytes.clone())
        }

        pub(super) fn seed_unmanaged(&self, id: u128, expected: Expected, bytes: Vec<u8>) {
            let mut state = self.state.lock().unwrap();
            state.objects.insert(
                id,
                (
                    Object {
                        key: ObjectKey::Persistent(id),
                        path: "01 Rewritten.flac".to_owned(),
                        bytes: bytes.len() as u64,
                        modified_ms: Some(2),
                    },
                    expected,
                    bytes,
                ),
            );
        }

        pub(super) fn fail_replace_delete_once(&self) {
            self.state.lock().unwrap().fail_replace_delete_once = true;
        }
    }

    struct Session {
        state: Arc<Mutex<State>>,
        inventory: Option<Token>,
    }

    impl Session {
        fn check(&self, authority: &Authority) -> Result<()> {
            if self.inventory != Some(authority.inventory) {
                return Err(DeviceError::NotAuthorized);
            }
            Ok(())
        }
    }

    impl DeviceDriver for Driver {
        fn description(&self) -> Description {
            Description {
                family: "rockbox",
                icon: "player.other",
                key_kind: ObjectKeyKind::Persistent,
                metadata_mode: MetadataMode::Embedded,
                plays: vec!["flac", "mp3"],
                cover_px: vec![300, 500],
                play_source: PlaySource::None,
                max_path_bytes: None,
                write_bps: 5_000_000,
            }
        }

        fn recognises(&self, _: &Volume) -> bool {
            true
        }

        fn open(&self, _: &Volume) -> Result<Box<dyn DeviceSession>> {
            Ok(Box::new(Session {
                state: Arc::clone(&self.state),
                inventory: None,
            }))
        }
    }

    impl DeviceSession for Session {
        fn probe(&mut self) -> Result<Probe> {
            Ok(Probe {
                model: Some("PersistentTest".to_owned()),
                ..Probe::default()
            })
        }

        fn inventory(
            &mut self,
            scope: &InventoryScope,
            cursor: Option<u64>,
            _: &dyn Fn() -> bool,
        ) -> Result<InventoryPage> {
            if cursor.is_some() {
                return Ok(InventoryPage::default());
            }
            self.inventory = Some(scope.inventory);
            let state = self.state.lock().unwrap();
            Ok(InventoryPage {
                objects: state
                    .objects
                    .values()
                    .map(|(object, _, _)| object.clone())
                    .collect(),
                next: None,
            })
        }

        fn stat(&mut self, keys: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
            let state = self.state.lock().unwrap();
            Ok(keys
                .iter()
                .map(|key| match key {
                    ObjectKey::Persistent(id) => {
                        state.objects.get(id).map(|(object, _, _)| object.clone())
                    }
                    ObjectKey::Path(_) => None,
                })
                .collect())
        }

        fn read_range(&mut self, key: &ObjectKey, offset: u64, len: usize) -> Result<Vec<u8>> {
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let state = self.state.lock().unwrap();
            let (_, _, bytes) = state.objects.get(id).ok_or(DeviceError::NotFound)?;
            let start = usize::try_from(offset)
                .unwrap_or(bytes.len())
                .min(bytes.len());
            let end = start.saturating_add(len).min(bytes.len());
            Ok(bytes[start..end].to_vec())
        }

        fn signature(&mut self, key: &ObjectKey) -> Result<Signature> {
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let state = self.state.lock().unwrap();
            state
                .objects
                .get(id)
                .map(|(_, expected, _)| expected.signature)
                .ok_or(DeviceError::NotFound)
        }

        fn whole(&mut self, key: &ObjectKey) -> Result<Expected> {
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let state = self.state.lock().unwrap();
            state
                .objects
                .get(id)
                .map(|(_, expected, _)| *expected)
                .ok_or(DeviceError::NotFound)
        }

        fn storage(&mut self) -> Result<Storage> {
            let used: u64 = self
                .state
                .lock()
                .unwrap()
                .objects
                .values()
                .map(|(object, _, _)| object.bytes)
                .sum();
            let total_bytes = 2_000_000_000;
            Ok(Storage {
                total_bytes,
                free_bytes: total_bytes.saturating_sub(used),
                cluster_bytes: 4096,
            })
        }

        fn read_marker(&mut self, _: Marker) -> Result<Option<String>> {
            Ok(self.state.lock().unwrap().marker.clone())
        }

        fn put(
            &mut self,
            authority: &Authority,
            put: Put<'_>,
            progress: &dyn Progress,
        ) -> Result<Object> {
            self.check(authority)?;
            if progress.cancelled() {
                return Err(DeviceError::Cancelled);
            }
            let mut bytes = Vec::new();
            put.reader.read_to_end(&mut bytes)?;
            if bytes.len() as u64 != put.expected.signature.bytes {
                return Err(DeviceError::DigestMismatch);
            }
            progress.written(bytes.len() as u64);
            let mut state = self.state.lock().unwrap();
            let old_id = if let Some(replaces) = put.replaces {
                let ObjectKey::Persistent(old_id) = replaces.key else {
                    return Err(DeviceError::Unsupported);
                };
                match state.objects.get(old_id) {
                    Some((_, expected, _)) if expected.signature == replaces.signature => {}
                    Some((_, expected, _)) => {
                        return Err(DeviceError::Conflict(Some(expected.signature)));
                    }
                    None => return Err(DeviceError::NotFound),
                }
                Some(*old_id)
            } else {
                None
            };
            state.next_id += 1;
            let id = state.next_id;
            let object = Object {
                key: ObjectKey::Persistent(id),
                // Rewritten by the device to a flat, non-unique name.
                path: "01 Rewritten.flac".to_owned(),
                bytes: bytes.len() as u64,
                modified_ms: Some(10),
            };
            state
                .objects
                .insert(id, (object.clone(), put.expected, bytes));
            if let Some(old_id) = old_id {
                if std::mem::take(&mut state.fail_replace_delete_once) {
                    return Err(DeviceError::Busy);
                }
                state.objects.remove(&old_id);
            }
            Ok(object)
        }

        fn delete(
            &mut self,
            authority: &Authority,
            key: &ObjectKey,
            signature: Signature,
        ) -> Result<()> {
            self.check(authority)?;
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let mut state = self.state.lock().unwrap();
            match state.objects.get(id) {
                Some((_, expected, _)) if expected.signature == signature => {
                    state.objects.remove(id);
                    Ok(())
                }
                Some((_, expected, _)) => Err(DeviceError::Conflict(Some(expected.signature))),
                None => Err(DeviceError::NotFound),
            }
        }

        fn write_marker(&mut self, authority: &Authority, _: Marker, text: &str) -> Result<()> {
            self.check(authority)?;
            self.state.lock().unwrap().marker = Some(text.to_owned());
            Ok(())
        }

        fn remove_marker(&mut self, authority: &Authority, _: Marker) -> Result<()> {
            self.check(authority)?;
            self.state.lock().unwrap().marker = None;
            Ok(())
        }

        fn clear_partial(&mut self, authority: &Authority) -> Result<()> {
            self.check(authority)
        }

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }

        fn close(self: Box<Self>, _: Close) -> Result<()> {
            Ok(())
        }
    }
}

#[tokio::test]
async fn persistent_key_device_syncs_recovers_by_content_and_ignores_rewritten_filenames() {
    bounded(async {
        let driver = persistent::Driver::new();
        let reached = Arc::new(AtomicBool::new(false));
        let hit = Arc::clone(&reached);
        let hook = once_at(
            |point| point == RunPoint::AfterAction(0),
            move || {
                hit.store(true, Ordering::SeqCst);
                false
            },
        );
        let make_run = || Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(driver.clone())]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let mut rig = Rig::with(make_run(), Some(hook)).await;
        let (device, _root) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;

        // First sync crashes right after uploading track 0, before window commit.
        rig.sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        set_soon(&reached).await;
        rig.stop().await;
        rig.begin_with(make_run(), None).await;

        // Content-matched recovery discovers the assigned PUOID for track 0 and
        // zeroes its metadata projection parts so the next plan fixes tags.
        let recovered = rig.ready(device).await;
        assert_eq!(recovered.run.unwrap().outcome, Some(DeviceOutcome::CutOff));
        assert_eq!(recovered.facts.tracks, 1);
        let plan = recovered.plan.unwrap();
        assert_eq!(plan.counts.add.tracks, 2);
        assert_eq!(plan.counts.replace.tags.tracks, 1);

        // Second sync finishes adding tracks 1 & 2 and re-replaces track 0 cleanly.
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        // 3 managed + 1 unmanaged (all sharing the flat filename "01 Rewritten.flac").
        assert_eq!(driver.count(), 4);
        assert!(driver.keys().contains(&0x99));

        // Next plan is completely empty despite every file having a rewritten duplicate name.
        let settled = rig.ready(device).await;
        assert_eq!(settled.facts.tracks, 3);
        let empty = settled.plan.unwrap();
        assert_eq!(empty.counts.add.tracks, 0);
        assert_eq!(empty.counts.replace.tags.tracks, 0);
        assert_eq!(empty.counts.remove.tracks, 0);

        // Clearing sources removes all 3 managed tracks by persistent key, leaving unmanaged intact.
        rig.set(device, |set| set.rules = Some(Vec::new())).await;
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.keys(), [0x99]);
    })
    .await;
}

#[tokio::test]
async fn sync_target_cache_keeps_room_and_rule_amounts_steady_while_plan_is_absent() {
    bounded(async {
        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        let resume_rx = std::sync::Mutex::new(resume_rx);
        let hook = once_at(
            |point| point == RunPoint::BeforeAction(0),
            move || {
                let _ = paused_tx.send(());
                let _ = resume_rx.lock().unwrap().recv();
                true
            },
        );
        let rig = Rig::with(Run::default(), Some(hook)).await;
        let (device, _path) = rig.folder("car").await;
        rig.want_everything(device).await;
        let before = rig.ready(device).await;
        assert!(before.plan.is_some());
        assert!(before.rules[0].known().unwrap().amount.tracks > 0);

        let started = rig
            .sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || paused_rx.recv().unwrap())
            .await
            .unwrap();

        // Mid-run, `sync_plan` has been consumed and deleted, yet `devices.get`
        // keeps `room` (`LastSeen`, without live `after`/`over_bytes`) and
        // `rules[0].amount` steady from `sync_target_cache`.
        let during = rig.get(device).await;
        assert!(during.plan.is_none());
        let room = during.room.expect("cached room stays visible during run");
        assert_eq!(room.basis, DeviceBasis::LastSeen);
        assert!(room.after.is_none());
        assert!(room.over_bytes.is_none());
        assert_eq!(
            during.rules[0].known().unwrap().amount,
            before.rules[0].known().unwrap().amount
        );

        let _ = resume_tx.send(());
        let (state, _) = rig.ended(started.job.job_id.into()).await;
        assert_eq!(state, JobState::Succeeded);
    })
    .await;
}

#[tokio::test]
async fn persistent_key_recovery_never_claims_preexisting_identical_unmanaged_file() {
    bounded(async {
        // First capture the exact bytes Ritornel writes for track 0 on this library.
        let seed_driver = persistent::Driver::new();
        let seed_rig = Rig::with(
            Run {
                devices: DevicesRun {
                    families: Some(vec![Arc::new(seed_driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            None,
        )
        .await;
        let (seed_device, _) = plugged(&seed_rig).await;
        seed_rig.ready(seed_device).await;
        seed_rig.want_everything(seed_device).await;
        let (outcome, _) = seed_rig
            .synced(seed_device, |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        let (exact_expected, exact_bytes) = seed_driver.first_managed();

        // Now start a fresh device that ALREADY holds a byte-identical unmanaged copy at 0x88,
        // and crash right BEFORE `put()` runs while the window is issued.
        let driver = persistent::Driver::new();
        driver.seed_unmanaged(0x88, exact_expected, exact_bytes);
        let reached = Arc::new(AtomicBool::new(false));
        let hit = Arc::clone(&reached);
        let hook = once_at(
            |point| point == RunPoint::BeforeAction(0),
            move || {
                hit.store(true, Ordering::SeqCst);
                false
            },
        );
        let make_run = || Run {
            devices: DevicesRun {
                families: Some(vec![Arc::new(driver.clone())]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let mut rig = Rig::with(make_run(), Some(hook)).await;
        let (device, _) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;

        rig.sync(device, |ask| ask.begin_again = true)
            .await
            .unwrap();
        set_soon(&reached).await;
        rig.stop().await;
        rig.begin_with(make_run(), None).await;

        // Recovery must NOT claim the pre-existing unmanaged object 0x88.
        let recovered = rig.ready(device).await;
        assert_eq!(recovered.facts.tracks, 0);
        assert_eq!(recovered.plan.unwrap().counts.add.tracks, 3);
        assert_eq!(driver.keys(), [0x88, 0x99]);

        // Completing the sync uploads 3 fresh managed copies beside 0x88 and 0x99.
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.count(), 5);

        // Clearing sources deletes only the 3 managed copies; 0x88 and 0x99 survive untouched.
        rig.set(device, |set| set.rules = Some(Vec::new())).await;
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.keys(), [0x88, 0x99]);
    })
    .await;
}

#[tokio::test]
async fn persistent_key_post_publish_replace_failure_recovers_without_orphaning() {
    bounded(async {
        let driver = persistent::Driver::new();
        let rig = Rig::with(
            Run {
                devices: DevicesRun {
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            None,
        )
        .await;
        let (device, _) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.count(), 4);

        // Retag all 3 tracks so all 3 plan a Replace, and fail deleting the old
        // object AFTER publishing the new one on track 0.
        write_album(&rig.music(), "The Moss Arcade");
        rig.scan().await;
        rig.until(device, "planned to replace for tags", |found| {
            found
                .plan
                .as_ref()
                .is_some_and(|plan| plan.counts.replace.tags.tracks == 3)
        })
        .await;
        driver.fail_replace_delete_once();

        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::FailedInPart);

        // Immediate post-run read settles the issued replace: the newly published object
        // was claimed (not orphaned!) while the old copy remains to be removed on the next sync.
        let after = rig.ready(device).await;
        assert_eq!(after.facts.tracks, 3);
        let follow_up = after.plan.unwrap();
        assert_eq!(follow_up.counts.remove.tracks, 1);

        // Next sync removes the leftover old object and re-verifies the recovered track;
        // zero duplicates or orphans remain (3 managed + 1 unmanaged = 4).
        let (outcome, _) = rig.synced(device, |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.count(), 4);
    })
    .await;
}

#[tokio::test]
async fn persistent_key_host_reader_error_does_not_cut_off_remaining_tracks() {
    fn walk_files(root: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk_files(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
    }
    bounded(async {
        let driver = persistent::Driver::new();
        let dirs: Arc<Mutex<Option<(PathBuf, PathBuf)>>> = Arc::new(Mutex::new(None));
        let target_dirs = Arc::clone(&dirs);
        let hook = once_at(
            |point| point == RunPoint::BeforeAction(0),
            move || {
                // Remove one master FLAC and drop staged copies under the data
                // dir's cache so `transfer.reader()` fails on the host side
                // with `TransferError::Changed` before `session.put`.
                if let Some((music, cache)) = target_dirs.lock().unwrap().as_ref() {
                    let mut masters = Vec::new();
                    walk_files(music, &mut masters);
                    masters.retain(|p| p.extension().is_some_and(|ext| ext == "mp3"));
                    masters.sort();
                    assert_eq!(masters.len(), 3);
                    std::fs::remove_file(&masters[0]).unwrap();
                    let mut cached = Vec::new();
                    walk_files(cache, &mut cached);
                    for file in cached {
                        let _ = std::fs::remove_file(file);
                    }
                }
                true
            },
        );
        let rig = Rig::with(
            Run {
                devices: DevicesRun {
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            Some(hook),
        )
        .await;
        *dirs.lock().unwrap() = Some((rig.music(), rig.scratch.data_dir().join("cache")));
        let (device, _) = plugged(&rig).await;
        rig.ready(device).await;
        rig.want_everything(device).await;

        // Track 0's host-side reader error must NOT cut off the run; tracks 1 & 2 still copy.
        let (outcome, _) = rig.synced(device, |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::FailedInPart);
        // 2 managed tracks copied + 1 pre-existing unmanaged = 3 objects.
        assert_eq!(driver.count(), 3);
    })
    .await;
}

mod zune_mtp {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use ritornel_server::MtpHost;
    use ritornel_sync::device::{
        Authority, Close, Description, DeviceDriver, DeviceError, DeviceSession, Expected,
        InventoryPage, InventoryScope, Logging, Marker, MetadataMode, MtpEndpoint, Object,
        ObjectDbStorage, ObjectKey, ObjectKeyKind, ObjectUsage, PlayCounterSource, PlaySource,
        Probe, Progress, Put, Result, Signature, Storage, Token, TrackMetadata,
    };

    pub(super) const ZUNE_VID: u16 = 0x045e;
    pub(super) const ZUNE_PID: u16 = 0x0710;
    const IDS: &[(u16, u16)] = &[(ZUNE_VID, ZUNE_PID)];

    #[derive(Debug, Clone)]
    pub(super) struct StoredTrack {
        pub(super) object: Object,
        pub(super) expected: Expected,
        pub(super) bytes: Vec<u8>,
        pub(super) metadata: Option<TrackMetadata>,
        pub(super) play_count: u32,
        pub(super) rating: u16,
    }

    #[derive(Default)]
    struct State {
        next_id: u128,
        marker: Option<String>,
        objects: BTreeMap<u128, StoredTrack>,
        put_count: usize,
        retag_count: usize,
        unsupported_driver: bool,
        fail_read_usage: bool,
        delete_first_disconnect: bool,
        old_remains_disconnect: bool,
        on_inventory: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    }

    impl std::fmt::Debug for State {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("State").finish_non_exhaustive()
        }
    }

    #[derive(Default)]
    pub(super) struct FakeMtp {
        endpoints: Mutex<Vec<MtpEndpoint>>,
        fail_enumeration: AtomicBool,
        wake: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    }

    impl std::fmt::Debug for FakeMtp {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FakeMtp").finish_non_exhaustive()
        }
    }

    impl FakeMtp {
        pub(super) fn plug(&self, serial: &str) {
            self.endpoints.lock().unwrap().push(MtpEndpoint {
                vendor_id: ZUNE_VID,
                product_id: ZUNE_PID,
                serial: Some(serial.to_owned()),
                location_id: 42,
                vendor: Some("Microsoft".to_owned()),
                product: Some("Zune".to_owned()),
                speed: Some("high".to_owned()),
            });
            self.notify();
        }

        pub(super) fn unplug(&self) {
            self.endpoints.lock().unwrap().clear();
            self.notify();
        }

        pub(super) fn set_fail_enumeration(&self, on: bool) {
            self.fail_enumeration.store(on, Ordering::SeqCst);
            self.notify();
        }

        pub(super) fn trigger_look(&self) {
            self.notify();
        }

        fn notify(&self) {
            if let Some(wake) = self.wake.lock().unwrap().as_ref() {
                wake();
            }
        }
    }

    impl MtpHost for FakeMtp {
        fn endpoints(
            &self,
            usb_ids: &[(u16, u16)],
        ) -> std::result::Result<Vec<MtpEndpoint>, String> {
            if self.fail_enumeration.load(Ordering::SeqCst) {
                return Err("transient USB enumeration failure".to_owned());
            }
            Ok(self
                .endpoints
                .lock()
                .unwrap()
                .iter()
                .filter(|ep| usb_ids.contains(&(ep.vendor_id, ep.product_id)))
                .cloned()
                .collect())
        }

        fn watch(
            &self,
            _usb_ids: &[(u16, u16)],
            wake: Box<dyn Fn() + Send + Sync>,
        ) -> Option<Box<dyn Send>> {
            *self.wake.lock().unwrap() = Some(wake);
            None
        }
    }

    #[derive(Debug, Clone)]
    pub(super) struct Driver {
        state: Arc<Mutex<State>>,
        opens: Arc<AtomicUsize>,
        attached: Arc<AtomicBool>,
    }

    impl Driver {
        pub(super) fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(State {
                    next_id: 0x1000,
                    ..State::default()
                })),
                opens: Arc::new(AtomicUsize::new(0)),
                attached: Arc::new(AtomicBool::new(true)),
            }
        }

        pub(super) fn set_unsupported_driver(&self, on: bool) {
            self.state.lock().unwrap().unsupported_driver = on;
        }

        pub(super) fn set_fail_read_usage(&self, on: bool) {
            self.state.lock().unwrap().fail_read_usage = on;
        }

        pub(super) fn set_delete_first_disconnect(&self, on: bool) {
            self.state.lock().unwrap().delete_first_disconnect = on;
        }

        pub(super) fn set_old_remains_disconnect(&self, on: bool) {
            self.state.lock().unwrap().old_remains_disconnect = on;
        }

        pub(super) fn remove_object(&self, id: u128) {
            self.state.lock().unwrap().objects.remove(&id);
        }

        pub(super) fn pause_next_inventory(
            &self,
        ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
            let (reached_tx, reached_rx) = std::sync::mpsc::channel();
            let (go_tx, go_rx) = std::sync::mpsc::channel();
            self.state.lock().unwrap().on_inventory = Some((reached_tx, go_rx));
            (reached_rx, go_tx)
        }

        pub(super) fn put_count(&self) -> usize {
            self.state.lock().unwrap().put_count
        }

        pub(super) fn retag_count(&self) -> usize {
            self.state.lock().unwrap().retag_count
        }

        pub(super) fn marker(&self) -> Option<String> {
            self.state.lock().unwrap().marker.clone()
        }

        pub(super) fn tracks(&self) -> Vec<(u128, StoredTrack)> {
            self.state
                .lock()
                .unwrap()
                .objects
                .iter()
                .map(|(k, v)| (*k, v.clone()))
                .collect()
        }

        pub(super) fn set_usage(&self, id: u128, play_count: u32, rating: u16) {
            let mut state = self.state.lock().unwrap();
            let track = state.objects.get_mut(&id).unwrap();
            track.play_count = play_count;
            track.rating = rating;
        }

        pub(super) fn overwrite_bytes(&self, id: u128, bytes: Vec<u8>) {
            let mut state = self.state.lock().unwrap();
            let track = state.objects.get_mut(&id).unwrap();
            track.object.bytes = bytes.len() as u64;
            track.bytes = bytes;
        }
    }

    struct Session {
        state: Arc<Mutex<State>>,
        inventory: Option<Token>,
    }

    impl Session {
        fn check(&self, authority: &Authority) -> Result<()> {
            if self.inventory != Some(authority.inventory) {
                return Err(DeviceError::NotAuthorized);
            }
            Ok(())
        }
    }

    impl DeviceDriver for Driver {
        fn description(&self) -> Description {
            Description {
                family: "zune",
                icon: "player.zune",
                key_kind: ObjectKeyKind::Persistent,
                metadata_mode: MetadataMode::OutOfBand,
                plays: vec!["mp3"],
                cover_px: vec![300, 500],
                play_source: PlaySource::Counters {
                    heart_rating: std::num::NonZeroU16::new(8),
                },
                max_path_bytes: None,
                write_bps: 8_000_000,
            }
        }

        fn mtp_usb_ids(&self) -> &'static [(u16, u16)] {
            IDS
        }

        fn recognises_mtp(&self, endpoint: &MtpEndpoint) -> bool {
            endpoint.vendor_id == ZUNE_VID && endpoint.product_id == ZUNE_PID
        }

        fn open_mtp(&self, _endpoint: &MtpEndpoint) -> Result<Box<dyn DeviceSession>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if !self.attached.load(Ordering::SeqCst) {
                return Err(DeviceError::Detached);
            }
            if self.state.lock().unwrap().unsupported_driver {
                return Err(DeviceError::UnsupportedDriver);
            }
            Ok(Box::new(Session {
                state: Arc::clone(&self.state),
                inventory: None,
            }))
        }
    }

    impl DeviceSession for Session {
        fn probe(&mut self) -> Result<Probe> {
            Ok(Probe {
                model: Some("Zune".to_owned()),
                firmware: Some("03.30".to_owned()),
                mode: Some("mtpz".to_owned()),
                logging: Logging::On,
                ..Probe::default()
            })
        }

        fn inventory(
            &mut self,
            scope: &InventoryScope,
            cursor: Option<u64>,
            stopped: &dyn Fn() -> bool,
        ) -> Result<InventoryPage> {
            if cursor.is_some() {
                return Ok(InventoryPage::default());
            }
            if stopped() {
                return Err(DeviceError::Cancelled);
            }
            self.inventory = Some(scope.inventory);
            let pause = self.state.lock().unwrap().on_inventory.take();
            if let Some((reached_tx, go_rx)) = pause {
                let _ = reached_tx.send(());
                let _ = go_rx.recv();
            }
            let state = self.state.lock().unwrap();
            Ok(InventoryPage {
                objects: state
                    .objects
                    .values()
                    .map(|track| track.object.clone())
                    .collect(),
                next: None,
            })
        }

        fn stat(&mut self, keys: &[ObjectKey]) -> Result<Vec<Option<Object>>> {
            let state = self.state.lock().unwrap();
            Ok(keys
                .iter()
                .map(|key| match key {
                    ObjectKey::Persistent(id) => state.objects.get(id).map(|t| t.object.clone()),
                    ObjectKey::Path(_) => None,
                })
                .collect())
        }

        fn read_range(&mut self, key: &ObjectKey, offset: u64, len: usize) -> Result<Vec<u8>> {
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let state = self.state.lock().unwrap();
            let track = state.objects.get(id).ok_or(DeviceError::NotFound)?;
            let start = usize::try_from(offset)
                .unwrap_or(track.bytes.len())
                .min(track.bytes.len());
            let end = start.saturating_add(len).min(track.bytes.len());
            Ok(track.bytes[start..end].to_vec())
        }

        fn signature(&mut self, key: &ObjectKey) -> Result<Signature> {
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let state = self.state.lock().unwrap();
            state
                .objects
                .get(id)
                .map(|track| track.expected.signature)
                .ok_or(DeviceError::NotFound)
        }

        fn whole(&mut self, key: &ObjectKey) -> Result<Expected> {
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let state = self.state.lock().unwrap();
            state
                .objects
                .get(id)
                .map(|track| track.expected)
                .ok_or(DeviceError::NotFound)
        }

        fn storage(&mut self) -> Result<Storage> {
            let used: u64 = self
                .state
                .lock()
                .unwrap()
                .objects
                .values()
                .map(|t| t.object.bytes)
                .sum();
            let total_bytes = 30_000_000_000;
            Ok(Storage {
                total_bytes,
                free_bytes: total_bytes.saturating_sub(used),
                cluster_bytes: 1,
            })
        }

        fn read_marker(&mut self, _: Marker) -> Result<Option<String>> {
            Ok(self.state.lock().unwrap().marker.clone())
        }

        fn put(
            &mut self,
            authority: &Authority,
            put: Put<'_>,
            progress: &dyn Progress,
        ) -> Result<Object> {
            self.check(authority)?;
            if progress.cancelled() {
                return Err(DeviceError::Cancelled);
            }
            let mut bytes = Vec::new();
            put.reader.read_to_end(&mut bytes)?;
            if bytes.len() as u64 != put.expected.signature.bytes {
                return Err(DeviceError::DigestMismatch);
            }
            progress.written(bytes.len() as u64);
            let mut state = self.state.lock().unwrap();
            let old_id = if let Some(replaces) = put.replaces {
                let ObjectKey::Persistent(old_id) = replaces.key else {
                    return Err(DeviceError::Unsupported);
                };
                match state.objects.get(old_id) {
                    Some(track) if track.expected.signature == replaces.signature => {}
                    Some(track) => {
                        return Err(DeviceError::Conflict(Some(track.expected.signature)));
                    }
                    None => return Err(DeviceError::NotFound),
                }
                Some(*old_id)
            } else {
                None
            };
            if let Some(old_id) = old_id
                && state.delete_first_disconnect
            {
                state.delete_first_disconnect = false;
                state.objects.remove(&old_id);
                return Err(DeviceError::Detached);
            }
            state.next_id += 1;
            let id = state.next_id;
            let carry = put.metadata.and_then(|meta| meta.carry);
            let object = Object {
                key: ObjectKey::Persistent(id),
                path: put.path.as_str().to_owned(),
                bytes: bytes.len() as u64,
                modified_ms: Some(10),
            };
            state.objects.insert(
                id,
                StoredTrack {
                    object: object.clone(),
                    expected: put.expected,
                    bytes,
                    metadata: put.metadata.cloned(),
                    play_count: carry.map_or(0, |c| c.play_count),
                    rating: carry.map_or(0, |c| c.rating),
                },
            );
            state.put_count += 1;
            if let Some(old_id) = old_id {
                if state.old_remains_disconnect {
                    state.old_remains_disconnect = false;
                    return Err(DeviceError::Detached);
                }
                state.objects.remove(&old_id);
            }
            Ok(object)
        }

        fn delete(
            &mut self,
            authority: &Authority,
            key: &ObjectKey,
            signature: Signature,
        ) -> Result<()> {
            self.check(authority)?;
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let mut state = self.state.lock().unwrap();
            match state.objects.get(id) {
                Some(track) if track.expected.signature == signature => {
                    state.objects.remove(id);
                    Ok(())
                }
                Some(track) => Err(DeviceError::Conflict(Some(track.expected.signature))),
                None => Err(DeviceError::NotFound),
            }
        }

        fn write_marker(&mut self, authority: &Authority, _: Marker, text: &str) -> Result<()> {
            self.check(authority)?;
            self.state.lock().unwrap().marker = Some(text.to_owned());
            Ok(())
        }

        fn remove_marker(&mut self, authority: &Authority, _: Marker) -> Result<()> {
            self.check(authority)?;
            self.state.lock().unwrap().marker = None;
            Ok(())
        }

        fn clear_partial(&mut self, authority: &Authority) -> Result<()> {
            self.check(authority)
        }

        fn flush(&mut self) -> Result<()> {
            Ok(())
        }

        fn close(self: Box<Self>, _: Close) -> Result<()> {
            Ok(())
        }

        fn object_db(&mut self) -> Option<&mut dyn ObjectDbStorage> {
            Some(self)
        }

        fn play_counters(&mut self) -> Option<&mut dyn PlayCounterSource> {
            Some(self)
        }
    }

    impl ObjectDbStorage for Session {
        fn retag(
            &mut self,
            authority: &Authority,
            key: &ObjectKey,
            signature: Signature,
            metadata: &TrackMetadata,
        ) -> Result<()> {
            self.check(authority)?;
            let ObjectKey::Persistent(id) = key else {
                return Err(DeviceError::Unsupported);
            };
            let mut state = self.state.lock().unwrap();
            match state.objects.get_mut(id) {
                Some(track) if track.expected.signature == signature => {
                    track.metadata = Some(metadata.clone());
                    state.retag_count += 1;
                    Ok(())
                }
                Some(track) => Err(DeviceError::Conflict(Some(track.expected.signature))),
                None => Err(DeviceError::NotFound),
            }
        }
    }

    impl PlayCounterSource for Session {
        fn read_usage(&mut self) -> Result<Vec<ObjectUsage>> {
            let state = self.state.lock().unwrap();
            if state.fail_read_usage {
                return Err(DeviceError::Io(std::io::Error::other("usage read failed")));
            }
            Ok(state
                .objects
                .iter()
                .map(|(id, track)| ObjectUsage {
                    key: ObjectKey::Persistent(*id),
                    play_count: track.play_count,
                    rating: track.rating,
                })
                .collect())
        }
    }
}

#[tokio::test]
async fn zune_mtp_end_to_end_sync_retag_counters_loves_replace_carry_and_forget_rebind() {
    bounded(async {
        const COVER_A: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 144, 11,
            232, 1, 0, 1, 138, 0, 251, 147, 186, 122, 255, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        const COVER_B: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 232, 177,
            145, 3, 0, 2, 62, 0, 231, 111, 44, 64, 195, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];

        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let make_run = || Run {
            devices: DevicesRun {
                mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                families: Some(vec![Arc::new(driver.clone())]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let rig = Rig::with(make_run(), None).await;
        std::fs::write(rig.music().join("Tin Weather/cover.png"), COVER_A).unwrap();
        rig.scan().await;

        // 1. Plug in Zune over USB MTP and verify discovery, capabilities, and guards.
        mtp.plug("ZUNE-120-TEST-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        let detail = rig.ready(device.into()).await;
        assert_eq!(detail.device.family, DeviceFamily::Zune);
        assert_eq!(detail.device.connection.mode, Some(DeviceMode::Mtpz));
        assert_eq!(detail.device.connection.speed, Some(DeviceSpeed::High));
        assert!(detail.capabilities.plays);
        assert!(!detail.capabilities.scrobble);
        assert!(detail.capabilities.removable);
        assert!(!detail.capabilities.eject);
        assert_eq!(detail.facts.music_root, "");
        assert_eq!(detail.settings.log_clock, None);

        // Ejecting an MTP device is refused with Invalid/not_ejectable.
        let eject_err = rig
            .client
            .call::<DevicesEject>(&DeviceCommandParams {
                command_id: key().into(),
                device_id: device,
            })
            .await
            .unwrap_err();
        let ritornel_client::Error::Call(rpc) = eject_err else {
            panic!("expected RPC error on eject");
        };
        assert_eq!(rpc.data.code, ErrorCode::Invalid);
        assert_eq!(
            rpc.data.details.get("reason").and_then(|v| v.as_str()),
            Some("not_ejectable")
        );

        // Enabling id3v1 or scrobblePlays on Zune is refused.
        for mutate in [
            Box::new(|set: &mut SetDeviceParams| set.id3v1 = Some(true))
                as Box<dyn FnOnce(&mut SetDeviceParams)>,
            Box::new(|set: &mut SetDeviceParams| set.scrobble_plays = Some(true)),
        ] {
            let mut params = SetDeviceParams {
                command_id: key().into(),
                device_id: device,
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
            };
            mutate(&mut params);
            let err = rig.client.call::<DevicesSet>(&params).await.unwrap_err();
            let ritornel_client::Error::Call(rpc) = err else {
                panic!("expected RPC error");
            };
            assert_eq!(rpc.data.code, ErrorCode::Invalid);
        }

        // 2. Adopt & sync: minimal ID3v2.3 (RITORNEL_ID only, no APIC/ID3v1) + out-of-band metadata & cover.
        rig.want_everything(device.into()).await;
        let (outcome, settled) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.put_count(), 3);
        assert_eq!(driver.retag_count(), 0);
        assert_eq!(settled.facts.tracks, 3);
        assert_eq!(settled.plan.unwrap().counts, Default::default());

        let initial_tracks = driver.tracks();
        assert_eq!(initial_tracks.len(), 3);
        let initial_keys: Vec<u128> = initial_tracks.iter().map(|(id, _)| *id).collect();
        let mut initial_cover: Option<Vec<u8>> = None;
        for (_, track) in &initial_tracks {
            // Minimal ID3v2.3 header containing TXXX RITORNEL_ID and no TIT2/APIC/ID3v1.
            assert!(track.bytes.starts_with(b"ID3\x03\x00"));
            assert!(track.bytes.windows(4).any(|w| w == b"TXXX"));
            assert!(track.bytes.windows(11).any(|w| w == b"RITORNEL_ID"));
            assert!(!track.bytes.windows(4).any(|w| w == b"TIT2"));
            assert!(!track.bytes.windows(4).any(|w| w == b"APIC"));
            assert!(!track.bytes.ends_with(b"TAG"));
            let meta = track.metadata.as_ref().unwrap();
            assert_eq!(meta.artist.as_deref(), Some("Moss Arcade"));
            assert_eq!(meta.album.as_deref(), Some("Tin Weather"));
            assert!(meta.album_token.is_some());
            let cover = meta.cover_jpeg.as_ref().unwrap();
            assert!(cover.starts_with(&[0xff, 0xd8]));
            initial_cover = Some(cover.clone());
        }

        // 3. Edit tags and swap cover -> 0-byte in-place Kind::Retag (never skipped by skip_retags!).
        write_album(&rig.music(), "The Moss Arcade");
        std::fs::write(rig.music().join("Tin Weather/cover.png"), COVER_B).unwrap();
        rig.scan().await;
        let retag_planned = rig
            .until(device.into(), "planned 3 zero-byte retags", |found| {
                found
                    .plan
                    .as_ref()
                    .is_some_and(|plan| plan.counts.retag.tracks == 3)
            })
            .await;
        let plan = retag_planned.plan.unwrap();
        assert_eq!(plan.counts.retag.tracks, 3);
        assert_eq!(plan.counts.retag.bytes, 0);
        assert_eq!(plan.counts.replace, Default::default());
        assert_eq!(plan.figures.to_copy_bytes, 0);
        assert_eq!(plan.figures_skipping_retags, plan.figures);

        let (outcome, after_retag) = rig
            .synced(device.into(), |ask| ask.skip_retags = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.put_count(), 3); // Zero audio re-uploads!
        assert_eq!(driver.retag_count(), 3);
        assert_eq!(after_retag.plan.unwrap().counts, Default::default());
        let retagged_tracks = driver.tracks();
        let retagged_keys: Vec<u128> = retagged_tracks.iter().map(|(id, _)| *id).collect();
        assert_eq!(retagged_keys, initial_keys); // Persistent keys unchanged!
        for (_, track) in &retagged_tracks {
            let meta = track.metadata.as_ref().unwrap();
            assert_eq!(meta.artist.as_deref(), Some("The Moss Arcade"));
            assert_ne!(meta.cover_jpeg.as_ref(), initial_cover.as_ref());
        }

        // 4. Counter playback + heart (8) and broken-heart (3) love transitions.
        let target_key = retagged_tracks
            .iter()
            .find(|(_, t)| {
                t.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Paper Kites")
            })
            .unwrap()
            .0;
        mtp.unplug();
        rig.until(device.into(), "detached", |d| !d.device.connection.attached)
            .await;
        driver.set_usage(target_key, 2, 8); // 2 plays + hearted
        mtp.plug("ZUNE-120-TEST-01");
        rig.ready(device.into()).await;

        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 2);
        for play in &plays.plays {
            assert_eq!(play.at_ms, None);
            assert!(play.not_before_at_ms.is_some());
            assert!(play.not_after_at_ms.is_some());
            assert_eq!(
                play.delivery,
                DeviceDelivery::NotSent {
                    why: DeviceNotSent::Undated,
                }
            );
        }
        let check_loved = |expected: i64| {
            let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
            let count: i64 = db
                .query_row(
                    "SELECT count(*) FROM (
                       SELECT source_item_id,
                              (SELECT lr2.cleared FROM listener_rating lr2
                               WHERE lr2.listener_id = lr.listener_id
                                 AND lr2.source_item_id = lr.source_item_id
                                 AND lr2.kind = lr.kind
                               ORDER BY lr2.id DESC LIMIT 1) AS latest_cleared
                       FROM listener_rating lr
                       WHERE lr.kind = 'love' AND lr.source_item_id IS NOT NULL
                       GROUP BY lr.listener_id, lr.source_item_id
                     ) WHERE latest_cleared = 0",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, expected);
        };
        check_loved(1);

        // Broken heart (3) clears love; +1 play brings total to 3.
        mtp.unplug();
        rig.until(device.into(), "detached 2", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.set_usage(target_key, 3, 3);
        mtp.plug("ZUNE-120-TEST-01");
        rig.ready(device.into()).await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 3);
        check_loved(0);

        // 5. Audio replace carries live (play_count = 4, rating = 8) onto the new object without double-counting.
        mtp.unplug();
        rig.until(device.into(), "detached 3", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.set_usage(target_key, 4, 8);
        mtp.plug("ZUNE-120-TEST-01");
        rig.ready(device.into()).await;
        check_loved(1);

        /// Rewrites an MP3 with its final MPEG audio frame trimmed so its audio
        /// hash changes in place without colliding with another track in the album.
        fn trim_final_mp3_frame(path: &Path) {
            let mut bytes = std::fs::read(path).unwrap();
            let pos = bytes
                .windows(4)
                .rposition(|w| w == [0xff, 0xf3, 0x48, 0xc4])
                .expect("final MPEG frame sync");
            bytes.truncate(pos);
            std::fs::write(path, bytes).unwrap();
        }
        trim_final_mp3_frame(&rig.music().join("Tin Weather/01.mp3"));
        rig.scan().await;
        rig.until(device.into(), "planned audio replace", |d| {
            d.plan
                .as_ref()
                .is_some_and(|p| p.counts.replace.audio.tracks == 1)
        })
        .await;
        let (outcome, _) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.put_count(), 4);
        let replaced = driver
            .tracks()
            .into_iter()
            .find(|(_, t)| {
                t.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Paper Kites")
            })
            .unwrap();
        assert_ne!(replaced.0, target_key);
        assert_eq!(replaced.1.play_count, 4);
        assert_eq!(replaced.1.rating, 8);

        // Reconnecting after the carried replace produces ZERO phantom plays.
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 4);
        check_loved(1);

        // 6. Forget removes the root marker, suppresses re-discovery while still plugged,
        // and re-adopting after replug starts a fresh device target while keeping earlier
        // plays in the library's history.
        rig.client
            .call::<DevicesForget>(&DeviceCommandParams {
                command_id: key().into(),
                device_id: device,
            })
            .await
            .unwrap();
        assert_eq!(driver.marker(), None);
        rig.machine.looked().await;
        assert!(rig.list().await.is_empty());

        mtp.unplug();
        rig.machine.looked().await;
        mtp.plug("ZUNE-120-TEST-01");
        let device2 = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        assert_ne!(device2, device);
        rig.ready(device2.into()).await;
        let (outcome, _) = rig
            .synced(device2.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        let fresh_plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device2,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(fresh_plays.total, 0);
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_unsupported_driver_surfaces_problem_and_clears_on_reconnect() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        driver.set_unsupported_driver(true);
        let rig = Rig::with(
            Run {
                devices: DevicesRun {
                    mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            None,
        )
        .await;

        mtp.plug("ZUNE-WINUSB-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        let blocked = rig
            .until(device.into(), "unsupported_driver problem", |d| {
                d.device
                    .connection
                    .problem
                    .as_ref()
                    .is_some_and(|p| p.reason == DeviceProblemReason::UnsupportedDriver)
            })
            .await;
        assert!(blocked.device.connection.attached);
        assert_eq!(
            blocked.device.attention.level,
            DeviceAttentionLevel::NeedsYou
        );
        assert!(
            blocked
                .device
                .attention
                .reasons
                .iter()
                .any(|r| r.reason == DeviceAttentionCode::UnsupportedDriver)
        );

        // Switching driver to WinUSB and replugging clears the problem and plans cleanly.
        mtp.unplug();
        rig.until(device.into(), "unplugged", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.set_unsupported_driver(false);
        mtp.plug("ZUNE-WINUSB-01");
        let ok = rig.ready(device.into()).await;
        assert_eq!(ok.device.connection.problem, None);
        assert!(ok.plan.is_some());
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_crash_during_replace_preserves_carried_counters_on_recovery() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let make_run = || Run {
            devices: DevicesRun {
                mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                families: Some(vec![Arc::new(driver.clone())]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let mut rig = Rig::with(make_run(), None).await;
        mtp.plug("ZUNE-CRASH-CARRY-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        rig.want_everything(device.into()).await;
        let (outcome, _) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Simulate 5 plays + heart on Paper Kites and ingest them.
        let target_key = driver
            .tracks()
            .into_iter()
            .find(|(_, t)| {
                t.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Paper Kites")
            })
            .unwrap()
            .0;
        mtp.unplug();
        rig.until(device.into(), "detached", |d| !d.device.connection.attached)
            .await;
        driver.set_usage(target_key, 5, 8);
        mtp.plug("ZUNE-CRASH-CARRY-01");
        rig.ready(device.into()).await;

        // Change audio on Paper Kites in place (trim final MPEG frame) and restart
        // with a crash right after Replace put() finishes.
        {
            let path = rig.music().join("Tin Weather/01.mp3");
            let mut bytes = std::fs::read(&path).unwrap();
            let pos = bytes
                .windows(4)
                .rposition(|w| w == [0xff, 0xf3, 0x48, 0xc4])
                .expect("final MPEG frame sync");
            bytes.truncate(pos);
            std::fs::write(&path, bytes).unwrap();
        }
        rig.scan().await;
        rig.until(device.into(), "planned replace", |d| {
            d.plan
                .as_ref()
                .is_some_and(|p| p.counts.replace.audio.tracks == 1)
        })
        .await;

        let reached = Arc::new(AtomicBool::new(false));
        let hit = Arc::clone(&reached);
        let hook = once_at(
            |point| point == RunPoint::AfterAction(0),
            move || {
                hit.store(true, Ordering::SeqCst);
                false
            },
        );
        rig.stop().await;
        rig.begin_with(make_run(), Some(hook)).await;
        rig.ready(device.into()).await;

        rig.sync(device.into(), |_| {}).await.unwrap();
        set_soon(&reached).await;
        rig.stop().await;

        // Recover on clean restart: the replacement settled by content MUST carry (5, 8)
        // from sync_action.carry_play_count/carry_raw_device_rating so total plays remain 5 (not
        // 10).
        rig.begin_with(make_run(), None).await;
        let recovered = rig.ready(device.into()).await;
        assert_eq!(recovered.run.unwrap().outcome, Some(DeviceOutcome::CutOff));
        // Recovery marks metadata_unverified on the content-matched replacement -> 1 zero-byte retag!
        assert_eq!(recovered.plan.unwrap().counts.retag.tracks, 1);

        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 5);

        // Finishing the recovery retag brings the plan back to zero with no re-upload.
        let puts_before = driver.put_count();
        let (outcome, done) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        assert_eq!(driver.put_count(), puts_before);
        assert_eq!(done.plan.unwrap().counts, Default::default());
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_delete_first_replace_disconnect_carries_counters_on_retry_add() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let make_run = || Run {
            devices: DevicesRun {
                mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                families: Some(vec![Arc::new(driver.clone())]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let rig = Rig::with(make_run(), None).await;
        mtp.plug("ZUNE-OLDGONE-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        rig.want_everything(device.into()).await;
        let (outcome, _) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Record 5 plays + heart on Paper Kites.
        let target_key = driver
            .tracks()
            .into_iter()
            .find(|(_, t)| {
                t.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Paper Kites")
            })
            .unwrap()
            .0;
        mtp.unplug();
        rig.until(device.into(), "detached", |d| !d.device.connection.attached)
            .await;
        driver.set_usage(target_key, 5, 8);
        mtp.plug("ZUNE-OLDGONE-01");
        rig.ready(device.into()).await;

        // Change Paper Kites audio in place to trigger a Replace, then simulate
        // a delete-first disconnect (old object deleted, new never written -> OldGone).
        {
            let path = rig.music().join("Tin Weather/01.mp3");
            let mut bytes = std::fs::read(&path).unwrap();
            let pos = bytes
                .windows(4)
                .rposition(|w| w == [0xff, 0xf3, 0x48, 0xc4])
                .expect("final MPEG frame sync");
            bytes.truncate(pos);
            std::fs::write(&path, bytes).unwrap();
        }
        rig.scan().await;
        rig.until(device.into(), "planned replace", |d| {
            d.plan
                .as_ref()
                .is_some_and(|p| p.counts.replace.audio.tracks == 1)
        })
        .await;

        driver.set_delete_first_disconnect(true);
        let (outcome, _) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::CutOff);

        // Reconnect: recovery settles the cut-off Replace as OldGone and plans a retry Add.
        mtp.unplug();
        rig.until(device.into(), "unplugged", |d| {
            !d.device.connection.attached
        })
        .await;
        mtp.plug("ZUNE-OLDGONE-01");
        let after_recover = rig.ready(device.into()).await;
        assert_eq!(after_recover.plan.unwrap().counts.add.tracks, 1);

        // Retry Add must carry (5, 8) onto the newly created Zune object AND seed
        // its snapshot at (5, 8) so total plays remain 5 (not 10).
        let (outcome, _) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        let restored = driver
            .tracks()
            .into_iter()
            .find(|(_, t)| {
                t.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Paper Kites")
            })
            .unwrap()
            .1;
        assert_eq!(restored.play_count, 5);
        assert_eq!(restored.rating, 8);

        mtp.unplug();
        rig.until(device.into(), "unplugged2", |d| {
            !d.device.connection.attached
        })
        .await;
        mtp.plug("ZUNE-OLDGONE-01");
        rig.ready(device.into()).await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 5);
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_interrupted_replace_while_reads_off_keeps_plays_after_resume() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let make_run = || Run {
            devices: DevicesRun {
                mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                families: Some(vec![Arc::new(driver.clone())]),
                ..DevicesRun::default()
            },
            ..Run::default()
        };
        let mut rig = Rig::with(make_run(), None).await;
        mtp.plug("ZUNE-READOFF-INT-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        rig.want_everything(device.into()).await;
        let (outcome, _) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Record 2 initial plays on Paper Kites while read_plays is on.
        let find_paper_kites = || {
            driver
                .tracks()
                .into_iter()
                .find(|(_, t)| {
                    t.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Paper Kites")
                })
                .unwrap()
                .0
        };
        let key1 = find_paper_kites();
        mtp.unplug();
        rig.until(device.into(), "detached1", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.set_usage(key1, 2, 0);
        mtp.plug("ZUNE-READOFF-INT-01");
        rig.ready(device.into()).await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 2);

        // Turn read_plays off, accumulate 3 more plays + heart, and cut off a
        // delete-first Replace as OldGone.
        rig.set(device.into(), |set| set.read_plays = Some(false))
            .await;
        mtp.unplug();
        rig.until(device.into(), "detached2", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.set_usage(key1, 5, 8);
        mtp.plug("ZUNE-READOFF-INT-01");
        rig.ready(device.into()).await;

        let trim_frame = |music: &std::path::Path| {
            let path = music.join("Tin Weather/01.mp3");
            let mut bytes = std::fs::read(&path).unwrap();
            let pos = bytes
                .windows(4)
                .rposition(|w| w == [0xff, 0xf3, 0x48, 0xc4])
                .expect("final MPEG frame sync");
            bytes.truncate(pos);
            std::fs::write(&path, bytes).unwrap();
        };
        trim_frame(&rig.music());
        rig.scan().await;
        rig.until(device.into(), "planned replace1", |d| {
            d.plan
                .as_ref()
                .is_some_and(|p| p.counts.replace.audio.tracks == 1)
        })
        .await;
        driver.set_delete_first_disconnect(true);
        let (outcome, _) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::CutOff);

        // Reconnect and re-enable read_plays BEFORE the retry Add runs.
        mtp.unplug();
        rig.until(device.into(), "detached3", |d| {
            !d.device.connection.attached
        })
        .await;
        mtp.plug("ZUNE-READOFF-INT-01");
        let after_old_gone = rig.ready(device.into()).await;
        assert_eq!(after_old_gone.plan.unwrap().counts.add.tracks, 1);
        rig.set(device.into(), |set| set.read_plays = Some(true))
            .await;
        let (outcome, _) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Next read after retry Add must recover the 3 plays made while
        // read_plays was off (total = 5).
        mtp.unplug();
        rig.until(device.into(), "detached4", |d| {
            !d.device.connection.attached
        })
        .await;
        mtp.plug("ZUNE-READOFF-INT-01");
        rig.ready(device.into()).await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 5);

        // Now test Case 4: turn read_plays off again, add 2 more plays (5 -> 7),
        // crash right after Replace finishes on the device, turn read_plays back
        // on BEFORE reconnecting, and verify recovery settles and reads 7 plays.
        rig.set(device.into(), |set| set.read_plays = Some(false))
            .await;
        let key2 = find_paper_kites();
        mtp.unplug();
        rig.until(device.into(), "detached5", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.set_usage(key2, 7, 8);
        mtp.plug("ZUNE-READOFF-INT-01");
        rig.ready(device.into()).await;

        trim_frame(&rig.music());
        rig.scan().await;
        rig.until(device.into(), "planned replace2", |d| {
            d.plan
                .as_ref()
                .is_some_and(|p| p.counts.replace.audio.tracks == 1)
        })
        .await;

        let reached = Arc::new(AtomicBool::new(false));
        let hit = Arc::clone(&reached);
        let hook = once_at(
            |point| point == RunPoint::AfterAction(0),
            move || {
                hit.store(true, Ordering::SeqCst);
                false
            },
        );
        rig.stop().await;
        rig.begin_with(make_run(), Some(hook)).await;
        rig.ready(device.into()).await;
        rig.sync(device.into(), |_| {}).await.unwrap();
        set_soon(&reached).await;
        rig.stop().await;

        // Unplug before restart, turn read_plays on, then reconnect so
        // read_session settles the in-doubt Replace while read_plays is true.
        mtp.unplug();
        rig.begin_with(make_run(), None).await;
        rig.set(device.into(), |set| set.read_plays = Some(true))
            .await;
        mtp.plug("ZUNE-READOFF-INT-01");
        rig.ready(device.into()).await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 7);

        // Now test an old_remains replace whose old copy is externally removed
        // on the player while the replacement also advances by 1 play before
        // reads resume: read_session closes the absent predecessor before
        // ingesting counters so the very first read captures all 3 plays (10).
        rig.set(device.into(), |set| set.read_plays = Some(false))
            .await;
        let key3 = find_paper_kites();
        mtp.unplug();
        rig.until(device.into(), "detached6", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.set_usage(key3, 9, 8);
        mtp.plug("ZUNE-READOFF-INT-01");
        rig.ready(device.into()).await;

        trim_frame(&rig.music());
        rig.scan().await;
        rig.until(device.into(), "planned replace3", |d| {
            d.plan
                .as_ref()
                .is_some_and(|p| p.counts.replace.audio.tracks == 1)
        })
        .await;
        driver.set_old_remains_disconnect(true);
        let (outcome, _) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::CutOff);

        // Reconnect while reads are still off so sync_settle records key4
        // alongside live key3 (old_remains = true).
        mtp.unplug();
        rig.until(device.into(), "detached7", |d| {
            !d.device.connection.attached
        })
        .await;
        mtp.plug("ZUNE-READOFF-INT-01");
        rig.ready(device.into()).await;
        let key4 = driver
            .tracks()
            .into_iter()
            .find(|(k, t)| {
                *k != key3
                    && t.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Paper Kites")
            })
            .unwrap()
            .0;

        // Externally remove old key3 on the player and play key4 once (9 -> 10).
        mtp.unplug();
        rig.until(device.into(), "detached8", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.remove_object(key3);
        driver.set_usage(key4, 10, 8);
        rig.set(device.into(), |set| set.read_plays = Some(true))
            .await;
        mtp.plug("ZUNE-READOFF-INT-01");
        rig.ready(device.into()).await;
        let plays = rig
            .client
            .call::<DevicesPlays>(&DevicePageParams {
                device_id: device,
                offset: 0,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(plays.total, 10);
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_failed_usage_read_skips_replace_without_wiping_device_counters() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let rig = Rig::with(
            Run {
                devices: DevicesRun {
                    mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            None,
        )
        .await;
        mtp.plug("ZUNE-FAIL-USAGE-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        rig.want_everything(device.into()).await;
        rig.set(device.into(), |set| set.read_plays = Some(false))
            .await;
        let (outcome, _) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // User plays & hearts Paper Kites while read_plays is off (no snapshot in library).
        let (orig_key, _) = driver
            .tracks()
            .into_iter()
            .find(|(_, t)| {
                t.metadata.as_ref().and_then(|m| m.title.as_deref()) == Some("Paper Kites")
            })
            .unwrap();
        driver.set_usage(orig_key, 4, 8);

        // Modify audio in place to trigger Replace, and make read_usage fail.
        {
            let path = rig.music().join("Tin Weather/01.mp3");
            let mut bytes = std::fs::read(&path).unwrap();
            let pos = bytes
                .windows(4)
                .rposition(|w| w == [0xff, 0xf3, 0x48, 0xc4])
                .expect("final MPEG frame sync");
            bytes.truncate(pos);
            std::fs::write(&path, bytes).unwrap();
        }
        rig.scan().await;
        rig.until(device.into(), "planned replace", |d| {
            d.plan
                .as_ref()
                .is_some_and(|p| p.counts.replace.audio.tracks == 1)
        })
        .await;

        let puts_before = driver.put_count();
        driver.set_fail_read_usage(true);
        let (outcome, _) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::FailedInPart);
        assert_eq!(driver.put_count(), puts_before, "replace must not execute");
        let kept = driver
            .tracks()
            .into_iter()
            .find(|(k, _)| *k == orig_key)
            .expect("original track must stay untouched")
            .1;
        assert_eq!(kept.play_count, 4);
        assert_eq!(kept.rating, 8);
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_enabling_read_plays_mid_run_aborts_before_removing_unread_tracks() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let rig = Rig::with(
            Run {
                devices: DevicesRun {
                    mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            None,
        )
        .await;
        mtp.plug("ZUNE-RACE-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        rig.want_everything(device.into()).await;
        rig.set(device.into(), |set| set.read_plays = Some(false))
            .await;
        let (outcome, _) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        // Remove all rules so the next sync wants to delete every track, and
        // record plays on the device while read_plays is off.
        for (key, _) in driver.tracks() {
            driver.set_usage(key, 3, 8);
        }
        rig.set(device.into(), |set| set.rules = Some(Vec::new()))
            .await;
        rig.until(device.into(), "planned removes", |d| {
            d.plan.as_ref().is_some_and(|p| p.counts.remove.tracks == 3)
        })
        .await;

        // 1. Pause the sync's Read step inside inventory (after it already
        //    observed read_plays == false). `devices.set(readPlays = true)`
        //    must be rejected as Busy while a run is active.
        let (reached_rx, go_tx) = driver.pause_next_inventory();
        let started = rig.sync(device.into(), |_| {}).await.unwrap();
        tokio::task::spawn_blocking(move || reached_rx.recv().unwrap())
            .await
            .unwrap();
        let mut set_params = settings(device.into());
        set_params.read_plays = Some(true);
        let busy_err = rig
            .client
            .call::<DevicesSet>(&set_params)
            .await
            .unwrap_err();
        assert_eq!(
            refusal(busy_err),
            (ErrorCode::Conflict, Some("busy".to_owned()))
        );
        // Even if `read_plays` flips true directly in the library mid-Read
        // (simulating preemption across the `devices.set` check), `planned()`
        // aborts before any track is deleted.
        {
            let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
            db.execute(
                "UPDATE device SET read_plays = 1 WHERE public_uuid = ?1",
                [device.as_bytes()],
            )
            .unwrap();
        }
        let _ = go_tx.send(());

        let (job_state, _) = rig.ended(started.job.job_id.into()).await;
        assert_eq!(job_state, JobState::Failed);
        assert_eq!(
            driver.tracks().len(),
            3,
            "no track may be deleted before its plays are read"
        );
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_enabling_read_plays_after_planned_aborts_before_first_remove() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let pause_remove = Arc::new(AtomicBool::new(false));
        let pause_flag = Arc::clone(&pause_remove);
        let (hook, reached, go) = held_at(move |point| {
            point == RunPoint::BeforeAction(0) && pause_flag.load(Ordering::SeqCst)
        });
        let rig = Rig::with(
            Run {
                devices: DevicesRun {
                    mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            Some(hook),
        )
        .await;
        mtp.plug("ZUNE-RACE-02");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        rig.want_everything(device.into()).await;
        rig.set(device.into(), |set| set.read_plays = Some(false))
            .await;
        let (outcome, _) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        for (key, _) in driver.tracks() {
            driver.set_usage(key, 2, 8);
        }
        rig.set(device.into(), |set| set.rules = Some(Vec::new()))
            .await;
        rig.until(device.into(), "planned removes", |d| {
            d.plan.as_ref().is_some_and(|p| p.counts.remove.tracks == 3)
        })
        .await;

        // Pause right after `planned()` consumed the plan and before the first
        // Remove executes.
        pause_remove.store(true, Ordering::SeqCst);
        let started = rig.sync(device.into(), |_| {}).await.unwrap();
        set_soon(&reached).await;

        // `devices.set(readPlays = true)` is blocked with Conflict(busy) during Copy too.
        let mut set_params = settings(device.into());
        set_params.read_plays = Some(true);
        let busy_err = rig
            .client
            .call::<DevicesSet>(&set_params)
            .await
            .unwrap_err();
        assert_eq!(
            refusal(busy_err),
            (ErrorCode::Conflict, Some("busy".to_owned()))
        );

        // Even if `read_plays` flips true directly in the library right before
        // the Remove runs, the runner's pre-remove guard aborts before deleting
        // any unread track, and the post-run read imports all 6 plays.
        {
            let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
            db.execute(
                "UPDATE device SET read_plays = 1 WHERE public_uuid = ?1",
                [device.as_bytes()],
            )
            .unwrap();
        }
        go.store(true, Ordering::SeqCst);

        let (job_state, _) = rig.ended(started.job.job_id.into()).await;
        assert_eq!(job_state, JobState::Failed);
        assert_eq!(
            driver.tracks().len(),
            3,
            "pre-remove guard must keep every unread track intact"
        );
        rig.until(device.into(), "post-run read imports counters", |d| {
            d.plays.as_ref().is_some_and(|p| p.count == 6)
        })
        .await;
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_changed_object_bytes_at_same_puoid_skips_counter_import() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let rig = Rig::with(
            Run {
                devices: DevicesRun {
                    mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            None,
        )
        .await;
        mtp.plug("ZUNE-MOD-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        rig.want_everything(device.into()).await;
        let (outcome, _) = rig.synced(device.into(), |ask| ask.begin_again = true).await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        let tracks = driver.tracks();
        let (modified_key, _) = tracks[0];
        let (clean_key, _) = tracks[1];

        // Unplug, replace bytes of `modified_key` in place (different size, same
        // PUOID) with inflated usage, while advancing usage on `clean_key`.
        mtp.unplug();
        rig.until(device.into(), "unplugged", |d| !d.device.connection.attached)
            .await;
        driver.overwrite_bytes(modified_key, vec![0xde; 1234]);
        driver.set_usage(modified_key, 9, 8);
        driver.set_usage(clean_key, 2, 0);

        mtp.plug("ZUNE-MOD-01");
        rig.until(
            device.into(),
            "re-read detects conflict and imports only clean plays",
            |d| {
                d.plan
                    .as_ref()
                    .is_some_and(|p| p.counts.conflict.tracks == 1)
            },
        )
        .await;
        let detail = rig.get(device.into()).await;
        assert_eq!(
            detail.plays.as_ref().map(|p| p.count),
            Some(2),
            "only unmodified object's counters may be imported; modified PUOID's 9 plays must be skipped"
        );

        // Plays read during a sync run's own Read step are recorded on that
        // `sync_run.plays_read` row atomically with counter ingestion.
        driver.set_usage(clean_key, 5, 0);
        let (outcome, _) = rig.synced(device.into(), |_| {}).await;
        assert_eq!(outcome, DeviceOutcome::Complete);
        let run_id = rig.get(device.into()).await.run.unwrap().sync_run_id;
        let recorded: i64 = {
            let db = rusqlite::Connection::open(rig.scratch.data_dir().join("library.db")).unwrap();
            db.query_row(
                "SELECT plays_read FROM sync_run WHERE public_uuid = ?1",
                [run_id.as_bytes()],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(recorded, 3);
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_padded_serial_and_enumeration_error_preserve_state_and_forget() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let rig = Rig::with(
            Run {
                devices: DevicesRun {
                    mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            None,
        )
        .await;

        // Padded serial must register once and match on subsequent looks (no duplicate targets).
        mtp.plug("  ZUNE-PAD-01  ");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        mtp.trigger_look();
        tick().await;
        assert_eq!(rig.list().await.len(), 1);

        // Transient enumeration failure must keep the Zune attached (never mark away).
        mtp.set_fail_enumeration(true);
        tick().await;
        assert!(rig.get(device.into()).await.device.connection.attached);
        mtp.set_fail_enumeration(false);
        tick().await;
        assert!(rig.get(device.into()).await.device.connection.attached);

        // Forget while still plugged in: a transient enumeration error must NOT
        // clear forget suppression and resurrect the forgotten Zune as new!
        rig.client
            .call::<DevicesForget>(&DeviceCommandParams {
                command_id: key().into(),
                device_id: device,
            })
            .await
            .unwrap();
        assert!(rig.list().await.is_empty());
        mtp.set_fail_enumeration(true);
        tick().await;
        mtp.set_fail_enumeration(false);
        tick().await;
        assert!(
            rig.list().await.is_empty(),
            "forgotten Zune still plugged in must stay suppressed across enumeration error"
        );
    })
    .await;
}

#[tokio::test]
async fn zune_mtp_heart_change_emits_ratings_library_event() {
    bounded(async {
        let mtp = Arc::new(zune_mtp::FakeMtp::default());
        let driver = zune_mtp::Driver::new();
        let mut rig = Rig::with(
            Run {
                devices: DevicesRun {
                    mtp: Some(Arc::clone(&mtp) as Arc<dyn MtpHost>),
                    families: Some(vec![Arc::new(driver.clone())]),
                    ..DevicesRun::default()
                },
                ..Run::default()
            },
            None,
        )
        .await;
        mtp.plug("ZUNE-HEART-EV-01");
        let device = loop {
            let list = rig.list().await;
            if let Some(found) = list.first() {
                break found.device_id;
            }
            tick().await;
        };
        rig.ready(device.into()).await;
        rig.want_everything(device.into()).await;
        let (outcome, _) = rig
            .synced(device.into(), |ask| ask.begin_again = true)
            .await;
        assert_eq!(outcome, DeviceOutcome::Complete);

        let target_key = driver.tracks()[0].0;
        let mut events = rig.client.take_events();
        rig.client
            .subscribe(&[Topic::Library, Topic::Devices])
            .await
            .unwrap();
        while events.try_recv().is_some() {}

        // Heart-only change (0 plays, rating 0 -> 8) must emit LibraryChange::Ratings!
        mtp.unplug();
        rig.until(device.into(), "unplugged", |d| {
            !d.device.connection.attached
        })
        .await;
        driver.set_usage(target_key, 0, 8);
        mtp.plug("ZUNE-HEART-EV-01");
        rig.ready(device.into()).await;

        let mut saw_ratings = false;
        while !saw_ratings {
            match events.recv().await.expect("event stream open").unwrap() {
                Event::Library(ev) if ev.changed.contains(&LibraryChange::Ratings) => {
                    saw_ratings = true;
                }
                _ => {}
            }
        }
        assert!(saw_ratings);
    })
    .await;
}
