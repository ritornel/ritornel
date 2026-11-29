//! Portable players and folders the library is synced to: the `devices.*`
//! calls and the `devices` topic. See "Devices" in
//! docs/internals/contract.md.
//!
//! The types are `SyncDevice…`, since [`DeviceKind`](crate::DeviceKind)
//! names what a listen was played on.

use serde::{Deserialize, Deserializer, Serialize};

use crate::transcode::Target;
use crate::{Format, Id, Job, ListKind, Query, Receipt};

/// The most rows one `devices.actions`, `devices.plays` or
/// `devices.unmanaged` answers.
pub const MAX_SYNC_DEVICE_ROWS: u64 = 500;

/// Reads a field that is there as `Some`, whatever it holds, so that a
/// `null` is told from a field left out.
fn given<'de, D: Deserializer<'de>, T: Deserialize<'de>>(read: D) -> Result<Option<T>, D::Error> {
    T::deserialize(read).map(Some)
}

// ------------------------------------------------------------- what it is

/// What sort of thing the library is synced to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceKind {
    /// A portable player.
    Player,
    /// A folder, on a removable volume or a server's own disk.
    Folder,
}

/// The kind of software a device is synced through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceFamily {
    /// A plain folder.
    Folder,
    /// A player running Rockbox.
    Rockbox,
}

/// A device's picture. A key is a short lowercase word path, such as
/// `player.ipod_video.black`. A client draws the default for one it does
/// not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceIcon {
    /// The one chosen, or `null` for the default.
    pub key: Option<String>,
    /// The family's for this model.
    pub default: String,
}

/// Whether a device is Ritornel's yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceSetup {
    /// Seen, and not set up. Nothing is written to it.
    New,
    /// Not wanted.
    Ignored,
    /// Set up.
    Ready,
}

/// How a device is connected, where that changes what it is good for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceMode {
    /// Rockbox's own USB mode.
    RockboxUsb,
    /// Apple's disk mode.
    DiskMode,
}

/// How fast a device's connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceSpeed {
    /// USB 1.
    Full,
    /// USB 2.
    High,
    /// USB 3 or later.
    Super,
}

/// Why a device that is there cannot be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceProblemReason {
    /// Its volume is not mounted.
    NotMounted,
    /// Mounting it needs a helper that is not installed.
    HelperNotInstalled,
    /// The helper waits to be allowed to run in the background.
    HelperNeedsBackgroundApproval,
    /// The helper waits for full disk access.
    HelperNeedsFullDiskAccess,
    /// A folder whose place on its server is not known: `devices.addFolder`
    /// is given it again.
    RootUnbound,
}

/// What keeps a device that is there from being reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceProblem {
    /// Why.
    pub reason: SyncDeviceProblemReason,
}

/// Whether a device is here, and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceConnection {
    /// Whether it is attached to a server that can be reached.
    pub attached: bool,
    /// The server it is on, or was last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub host_server_id: Option<Id>,
    /// Since when it has been attached, or away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub since_ms: Option<i64>,
    /// How it is connected, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub mode: Option<SyncDeviceMode>,
    /// How fast its connection is, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub speed: Option<SyncDeviceSpeed>,
    /// What keeps it from being reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub problem: Option<SyncDeviceProblem>,
}

/// What Ritornel is doing with a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceActivity {
    /// Nothing.
    Idle,
    /// Reading what is on it.
    Reading,
    /// Syncing it.
    Syncing,
    /// Ejecting it.
    Ejecting,
}

/// Whether a device asks for anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceAttentionLevel {
    /// Nothing.
    None,
    /// It waits for a person.
    NeedsYou,
    /// Something went wrong.
    Failed,
}

/// One reason a device asks for attention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceAttentionReason {
    /// A word the client has text for, such as `record_behind` or
    /// `logging_off`.
    pub reason: String,
    /// When it began, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub since_ms: Option<i64>,
}

/// What a device asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceAttention {
    /// How much it matters.
    pub level: SyncDeviceAttentionLevel,
    /// Why.
    pub reasons: Vec<SyncDeviceAttentionReason>,
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceOutcome {
    /// Everything was done.
    Complete,
    /// The device went, or a server did.
    CutOff,
    /// Some of it was not done.
    FailedInPart,
    /// It could not be done.
    Failed,
    /// A person stopped it.
    Stopped,
}

/// The last run of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceLastSync {
    /// When it ended.
    pub at: i64,
    /// How.
    pub outcome: SyncDeviceOutcome,
}

/// One device, as the list has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevice {
    /// The device.
    pub device_id: Id,
    /// What sort it is.
    pub kind: SyncDeviceKind,
    /// The software it is synced through.
    pub family: SyncDeviceFamily,
    /// Its name.
    pub name: String,
    /// Its picture.
    pub icon: SyncDeviceIcon,
    /// Whether it is Ritornel's yet.
    pub setup: SyncDeviceSetup,
    /// Whether it is here.
    pub connection: SyncDeviceConnection,
    /// What Ritornel is doing with it.
    pub activity: SyncDeviceActivity,
    /// Whether it asks for anything.
    pub attention: SyncDeviceAttention,
    /// What a sync would copy to it, where a plan says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub to_copy_bytes: Option<u64>,
    /// Its last run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_sync: Option<SyncDeviceLastSync>,
    /// When its plays must be read by to be sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub connect_by_ms: Option<i64>,
    /// Moves with anything said of the device, a run's progress included.
    pub device_revision: u64,
}

/// The result of `devices.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicesList {
    /// Every device that is not forgotten.
    pub devices: Vec<SyncDevice>,
}

/// The params of a call about one device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceParams {
    /// The device.
    pub device_id: Id,
}

// ------------------------------------------------------------ devices.get

/// What is known of a device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceFacts {
    /// Its model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    /// Its firmware.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub firmware: Option<String>,
    /// Its filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub filesystem: Option<String>,
    /// Its size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub capacity_bytes: Option<u64>,
    /// How many tracks of Ritornel's are on it.
    pub tracks: u64,
    /// How many albums those are of.
    pub albums: u64,
    /// Where a folder is on its own server: said by that server alone, to a
    /// session that holds `folders:manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub path: Option<String>,
    /// The folder Ritornel writes in, under the storage root.
    pub music_root: String,
    /// How its files are laid out.
    pub layout: String,
}

/// What a device can do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceCapabilities {
    /// Whether it has plays to read.
    pub plays: bool,
    /// Whether its storage can be taken away.
    pub removable: bool,
    /// Whether it can be ejected.
    pub eject: bool,
    /// The sizes of picture it offers, by longest side in pixels.
    pub cover_sizes: Vec<u32>,
}

/// Whether a device logs what it plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceLogging {
    /// It does.
    On,
    /// It does not: what is played now is lost.
    Off,
    /// It does not say.
    Unknown,
}

/// A device's clock and its host's, read at the same moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceClock {
    /// The device's.
    pub device_ms: i64,
    /// Its host's.
    pub host_ms: i64,
}

/// What a device said of itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceProbe {
    /// When it was read.
    pub read_at_ms: i64,
    /// Whether it logs what it plays.
    pub logging: SyncDeviceLogging,
    /// Its clock, where it shows one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub clock: Option<SyncDeviceClock>,
    /// Anything else to know, each a word the client has text for, such as
    /// `database_manual` or `sidecars_present`.
    pub notes: Vec<String>,
}

/// Whether what is said was measured now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceBasis {
    /// Measured on the device that is attached.
    Live,
    /// As the device was when last seen.
    LastSeen,
}

/// What a device's bytes are, at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceSpace {
    /// In files Ritornel wrote.
    pub managed_bytes: u64,
    /// In anything else.
    pub unmanaged_bytes: u64,
    /// Free.
    pub free_bytes: u64,
}

/// How much room a device has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceRoom {
    /// Its size.
    pub capacity_bytes: u64,
    /// The most an always-present folder may hold, where it is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit_bytes: Option<u64>,
    /// What is kept free.
    pub reserve_bytes: u64,
    /// What its bytes are.
    #[serde(flatten)]
    pub now: SyncDeviceSpace,
    /// What they are after the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub after: Option<SyncDeviceSpace>,
    /// How far the plan is from fitting, when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub over_bytes: Option<u64>,
    /// Whether it was measured now.
    pub basis: SyncDeviceBasis,
}

/// What is done with a lossless master.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "as", rename_all = "snake_case")]
pub enum SyncDeviceLossless {
    /// Sent as it is.
    AsIs,
    /// Encoded, at these settings.
    Encode {
        /// The encoder's settings.
        target: Target,
    },
}

/// What is done with a lossless master above 16 bits or 44.1 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceHiRes {
    /// Sent as it is.
    AsIs,
    /// Brought down to 16 bits and 44.1 kHz.
    Cd,
}

/// What is done with a lossy master.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceLossy {
    /// Sent as it is. Lossy audio is never encoded again.
    AsIs,
}

/// A device's format: one policy, by the kind of master.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceFormat {
    /// What is done with a lossless master.
    pub lossless: SyncDeviceLossless,
    /// What is done with a lossless master of more than a CD's bits or
    /// rate, where lossless ones are sent as they are.
    pub hi_res: SyncDeviceHiRes,
    /// What is done with a lossy master.
    pub lossy: SyncDeviceLossy,
}

/// What a folder is for, which sets what it starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDevicePurpose {
    /// A car's stereo.
    CarStereo,
    /// A phone.
    Phone,
    /// A player of another kind.
    OtherPlayer,
    /// A copy to keep.
    PlainCopy,
}

/// What happens when what is wanted does not fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceWhenFull {
    /// A person is asked to agree to the cut.
    Ask,
    /// What fits is synced.
    Fill,
}

/// What happens when a removable device is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceOnConnect {
    /// Nothing but a read.
    Nothing,
    /// A person is asked whether to sync.
    Ask,
    /// It is synced.
    Sync,
}

/// What happens to an always-present folder when the library changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceOnLibraryChange {
    /// Nothing.
    Nothing,
    /// It is synced.
    Sync,
}

/// A device's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceSettings {
    /// Its format.
    pub format: SyncDeviceFormat,
    /// What a folder is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub folder_purpose: Option<SyncDevicePurpose>,
    /// The longest side of an embedded picture, or `null` for none.
    pub cover_px: Option<u32>,
    /// Whether an MP3 also ends in an ID3v1 tag.
    pub id3v1: bool,
    /// What is kept free, or `null` for the larger of 1% and 256 MB.
    pub reserve_bytes: Option<u64>,
    /// The most an always-present folder may hold, or `null` for no cap.
    pub limit_bytes: Option<u64>,
    /// What happens when what is wanted does not fit.
    pub when_full: SyncDeviceWhenFull,
    /// What happens when a removable device is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub on_connect: Option<SyncDeviceOnConnect>,
    /// What happens to an always-present folder when the library changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub on_library_change: Option<SyncDeviceOnLibraryChange>,
    /// Whether its plays are read.
    pub read_plays: bool,
    /// Whether the plays read are scrobbled.
    pub scrobble_plays: bool,
    /// After how many days away it is asked for, or `null` for never.
    pub remind_after_days: Option<u32>,
}

/// What a source does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceRole {
    /// What it names is wanted, in its turn.
    Rule,
    /// What it names is wanted before any rule.
    Always,
    /// What it names is never wanted.
    LeaveOut,
}

/// What a source is cut by when not all of it fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceUnit {
    /// Whole albums.
    Albums,
    /// Tracks.
    Tracks,
}

/// One source of what a device holds, as it is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceSourceSpec {
    /// The source. A new one's is made by the client.
    pub source_id: Id,
    /// What it does.
    pub role: SyncDeviceRole,
    /// What its query is over: albums or songs.
    pub list: ListKind,
    /// What it names, in order: a query as `list.open` takes one.
    pub query: Query,
    /// What it is cut by.
    pub unit: SyncDeviceUnit,
    /// How many rows of the query it takes, from the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
}

/// How many albums and tracks, and their bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceAmount {
    /// Albums.
    pub albums: u64,
    /// Tracks.
    pub tracks: u64,
    /// Bytes, in the device's format.
    pub bytes: u64,
}

/// One source, with what it comes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceSource {
    /// The source as it is set.
    #[serde(flatten)]
    pub spec: SyncDeviceSourceSpec,
    /// What it comes to.
    #[serde(flatten)]
    pub amount: SyncDeviceAmount,
    /// What of it does not fit.
    pub cut: SyncDeviceAmount,
}

/// The figures of a plan.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceFigures {
    /// What is copied.
    pub to_copy_bytes: u64,
    /// What is free after it.
    pub free_after_bytes: u64,
    /// How long it takes.
    pub estimated_ms: u64,
    /// Whether every size is known.
    pub exact: bool,
    /// What share of the bytes is estimated, from 0 to 1.
    pub estimated_share: f64,
}

/// How many tracks, and their bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceCount {
    /// Tracks.
    pub tracks: u64,
    /// Bytes.
    pub bytes: u64,
}

/// What a plan replaces, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceReplaceCounts {
    /// The tags changed.
    pub tags: SyncDeviceCount,
    /// The picture changed.
    pub cover: SyncDeviceCount,
    /// The audio changed.
    pub audio: SyncDeviceCount,
    /// The format changed.
    pub format: SyncDeviceCount,
}

/// What a plan does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceCounts {
    /// What it adds.
    pub add: SyncDeviceCount,
    /// What it replaces.
    pub replace: SyncDeviceReplaceCounts,
    /// What it removes.
    pub remove: SyncDeviceCount,
    /// What waits for a choice.
    pub conflict: SyncDeviceCount,
    /// What cannot be done.
    pub blocked: SyncDeviceCount,
}

/// What a plan does for one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceBySource {
    /// The source.
    pub source_id: Id,
    /// What of it is copied.
    pub copy: SyncDeviceAmount,
    /// What of it does not fit.
    pub cut: SyncDeviceAmount,
}

/// The plays a first sync would bring in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceFirstPlays {
    /// How many its log holds.
    pub read: u64,
    /// How many matched a track.
    pub matched: u64,
    /// How many would be scrobbled.
    pub to_scrobble: u64,
}

/// What the next sync would do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicePlan {
    /// Moves only when what the plan is worked out from does: the library,
    /// the settings, the inventory.
    pub plan_revision: u64,
    /// Whether it is from an inventory taken now.
    pub basis: SyncDeviceBasis,
    /// Its figures.
    pub figures: SyncDeviceFigures,
    /// Its figures with replaces for tags or a picture alone left out.
    pub figures_skipping_retags: SyncDeviceFigures,
    /// Whether all of it fits.
    pub fits: bool,
    /// What does not.
    pub cut: SyncDeviceAmount,
    /// What it does.
    pub counts: SyncDeviceCounts,
    /// How many tracks have yet to be encoded.
    pub encodes_needed: u64,
    /// How many that are to be sent are encoded already.
    pub encodes_cached: u64,
    /// What it does for each source.
    pub by_source: Vec<SyncDeviceBySource>,
    /// What keeps it from starting by itself, each a word the client has
    /// text for.
    pub needs_you: Vec<SyncDeviceAttentionReason>,
    /// The plays it would bring in, before a first sync.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub first_plays: Option<SyncDeviceFirstPlays>,
}

/// One step of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceStepName {
    /// Read what is on it and its plays.
    Read,
    /// Work out what to do.
    Plan,
    /// Make a device that is new Ritornel's.
    Adopt,
    /// Remove, replace and add.
    Copy,
    /// Make sure of what was written.
    Finish,
}

/// Where a step of a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceStepState {
    /// It is to come.
    ToCome,
    /// It is under way.
    Running,
    /// It is done.
    Done,
}

/// A step of a run, and where it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceStep {
    /// The step.
    pub step: SyncDeviceStepName,
    /// Where it is.
    pub state: SyncDeviceStepState,
}

/// Whether a run goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceRunState {
    /// It goes on.
    Running,
    /// It has been told to stop.
    Stopping,
    /// It has ended.
    Ended,
}

/// A run of a device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceRun {
    /// The run.
    pub run_id: Id,
    /// Its job, which `jobs.cancel` stops.
    pub job_id: Id,
    /// Whether it goes on.
    pub state: SyncDeviceRunState,
    /// Its steps, in order.
    pub steps: Vec<SyncDeviceStep>,
    /// How it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub outcome: Option<SyncDeviceOutcome>,
    /// How many actions are done.
    pub actions_done: u64,
    /// How many there are.
    pub actions_total: u64,
    /// How many bytes are written.
    pub bytes_done: u64,
    /// How many there are to write.
    pub bytes_total: u64,
    /// How fast it goes, once that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub rate_bytes_per_sec: Option<u64>,
    /// How long is left, once that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub eta_ms: Option<u64>,
    /// The rows being worked on.
    pub working: Vec<SyncDeviceTrackRow>,
}

/// Why a play read from a device is not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceNotSent {
    /// It is older than a service takes.
    TooOld,
    /// It has no time that can be trusted.
    Undated,
    /// The device's clock was not checked when it was read, or did not
    /// agree.
    ClockUnchecked,
    /// Scrobbling is off.
    ScrobblingOff,
    /// It matched no track.
    Unmatched,
}

/// What became of sending a play read from a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SyncDeviceDelivery {
    /// It waits to be sent.
    Pending,
    /// It is being sent.
    Sending,
    /// It was taken.
    Accepted,
    /// It was taken and not counted.
    Ignored,
    /// It was refused.
    Refused,
    /// Whether it arrived is not known.
    Unknown,
    /// It was taken back.
    Withdrawn,
    /// It is not sent.
    NotSent {
        /// Why.
        why: SyncDeviceNotSent,
    },
}

/// How many plays came to one delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceDeliveryCount {
    /// What became of them.
    pub delivery: SyncDeviceDelivery,
    /// How many.
    pub count: u64,
}

/// The plays read from a device, counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicePlayCounts {
    /// When they were last read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_read_ms: Option<i64>,
    /// How many there are.
    pub count: u64,
    /// How many came to each delivery.
    pub deliveries: Vec<SyncDeviceDeliveryCount>,
}

/// The result of `devices.get`: a device whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceDetail {
    /// The device as the list has it.
    #[serde(flatten)]
    pub device: SyncDevice,
    /// What is known of it.
    pub facts: SyncDeviceFacts,
    /// What it can do.
    pub capabilities: SyncDeviceCapabilities,
    /// What it said of itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub probe: Option<SyncDeviceProbe>,
    /// How much room it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub room: Option<SyncDeviceRoom>,
    /// Its settings.
    pub settings: SyncDeviceSettings,
    /// What it holds, in order.
    pub sources: Vec<SyncDeviceSource>,
    /// What the next sync would do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub plan: Option<SyncDevicePlan>,
    /// The run under way, or the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub run: Option<SyncDeviceRun>,
    /// The plays read from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub plays: Option<SyncDevicePlayCounts>,
}

// -------------------------------------------------------- devices.formats

/// The encoder a format is made with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceEncoder {
    /// Its program.
    pub family: String,
    /// Its build.
    pub version: String,
}

/// One format on offer, and what the device's sources come to in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceFormatOffer {
    /// The format.
    pub format: SyncDeviceFormat,
    /// The encoder it needs, where it needs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub encoder: Option<SyncDeviceEncoder>,
    /// What the sources come to in it.
    pub estimated_bytes: u64,
    /// Whether they fit.
    pub fits: bool,
    /// How far they are from fitting, when they do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub over_bytes: Option<u64>,
    /// How long a sync in it takes.
    pub estimated_ms: u64,
}

/// The result of `devices.formats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceFormats {
    /// Each format the hub can make and the device plays.
    pub formats: Vec<SyncDeviceFormatOffer>,
}

// -------------------------------------------------------- devices.actions

/// What an action does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceActionKind {
    /// Adds a file.
    Add,
    /// Replaces a file.
    Replace,
    /// Removes a file.
    Remove,
    /// Waits for a choice.
    Conflict,
    /// Cannot be done.
    Blocked,
}

/// Why an action is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceActionReason {
    /// A source wants it.
    Source,
    /// Its tags changed.
    Tags,
    /// Its picture changed.
    Cover,
    /// Its audio changed.
    Audio,
    /// The device's format changed.
    Format,
    /// No source wants it.
    NotWanted,
    /// The file on the device is not the one Ritornel wrote.
    ChangedOnDevice,
    /// The library has no master to make the file again from.
    MasterGone,
    /// A file Ritornel did not write is in its place.
    PathTaken,
    /// No copy of it is there to send.
    NoSource,
    /// No copy of it is in a format the device plays.
    NoFormat,
    /// Its master cannot be reached now.
    MasterUnavailable,
}

/// How a file is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceHow {
    /// The audio is the master's.
    AsIs,
    /// The audio is encoded.
    Encode,
    /// The audio is brought down to fewer bits or a lower rate.
    Resample,
}

/// Where an action is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceActionState {
    /// Not begun.
    Waiting,
    /// Its file is being made.
    Preparing,
    /// Its file is being written.
    Copying,
    /// What was written is being checked.
    Verifying,
    /// Done.
    Done,
    /// Asked of the device, and what came of it is not known.
    InDoubt,
    /// Not done, because of an error.
    Failed,
    /// Left out.
    Skipped,
}

/// How an action failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceActionError {
    /// A word the client has text for.
    pub code: String,
    /// What the server said. It names no path on a server, unless the
    /// session holds `folders:manage`.
    pub detail: String,
}

/// What is done about a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceChoice {
    /// The library's file takes the place of the device's, or the device's
    /// goes where the library has none.
    KeepLibrary,
    /// The device's file stays, and is no longer managed.
    KeepDevice,
    /// Nothing, for now.
    Skip,
}

/// One side of a conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceConflictSide {
    /// Its size.
    pub bytes: u64,
    /// Its format, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub format: Option<Format>,
    /// When it was last changed, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub at_ms: Option<i64>,
}

/// A conflict, and the choice made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceConflict {
    /// The library's, where it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub library: Option<SyncDeviceConflictSide>,
    /// The device's.
    pub device: SyncDeviceConflictSide,
    /// What the device's file is told by: a choice names it, and destroys
    /// that file and no other.
    pub signature: String,
    /// The choice made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub choice: Option<SyncDeviceChoice>,
}

/// One track of `devices.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceTrackRow {
    /// The action: the same for as long as its plan or run is.
    pub action_id: Id,
    /// The group it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_id: Option<String>,
    /// What it does.
    pub kind: SyncDeviceActionKind,
    /// Why.
    pub reason: SyncDeviceActionReason,
    /// The source that wants it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub source_id: Option<Id>,
    /// The title.
    pub title: Option<String>,
    /// The artist.
    pub artist: Option<String>,
    /// The cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub art_id: Option<Id>,
    /// The master's format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub from: Option<Format>,
    /// The format sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub to: Option<Format>,
    /// How its file is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub how: Option<SyncDeviceHow>,
    /// Its bytes.
    pub bytes: u64,
    /// Where it is.
    pub state: SyncDeviceActionState,
    /// How many of its bytes are written.
    pub bytes_done: u64,
    /// How it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<SyncDeviceActionError>,
    /// What conflicts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub conflict: Option<SyncDeviceConflict>,
}

/// One group of `devices.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceGroupRow {
    /// The group: the same for as long as its plan or run is.
    pub group_id: String,
    /// The group it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_id: Option<String>,
    /// What its actions do, where they all do the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub kind: Option<SyncDeviceActionKind>,
    /// Why, where they are all there for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<SyncDeviceActionReason>,
    /// The title.
    pub title: Option<String>,
    /// The artist.
    pub artist: Option<String>,
    /// The cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub art_id: Option<Id>,
    /// How many tracks are in it.
    pub tracks: u64,
    /// How many the album has, for a group that is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album_tracks: Option<u64>,
    /// Its bytes.
    pub bytes: u64,
    /// How many of its bytes are written.
    pub bytes_done: u64,
    /// Where it is.
    pub state: SyncDeviceActionState,
}

/// One row of `devices.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(tag = "row", rename_all = "snake_case")]
pub enum SyncDeviceRow {
    /// A group of tracks.
    Group(SyncDeviceGroupRow),
    /// A track.
    Track(Box<SyncDeviceTrackRow>),
}

/// What the rows of `devices.actions` are grouped by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceGroupBy {
    /// The album.
    Album,
    /// The artist.
    Artist,
    /// Nothing: each row is a track.
    Track,
    /// The source.
    Source,
}

/// The params of `devices.actions`. Exactly one of `planRevision` and
/// `runId` is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceActionsParams {
    /// The device.
    pub device_id: Id,
    /// The plan whose actions are read. One that is no longer the plan is
    /// refused as `plan_stale`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub plan_revision: Option<u64>,
    /// The run whose actions are read. One whose rows a later run has
    /// replaced is `not_found` with the reason `actions_expired`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub run_id: Option<Id>,
    /// Only actions of this kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub kind: Option<SyncDeviceActionKind>,
    /// Only actions in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub state: Option<SyncDeviceActionState>,
    /// Only actions for this source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub source_id: Option<Id>,
    /// What they are grouped by. Left out, each row is a track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub group_by: Option<SyncDeviceGroupBy>,
    /// The group whose rows are read. Left out, the outermost are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_id: Option<String>,
    /// The index of the first row.
    pub offset: u64,
    /// How many rows, at most 500.
    pub limit: u64,
}

/// The result of `devices.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceActions {
    /// How many rows there are.
    pub total: u64,
    /// The index of the first row in `rows`.
    pub offset: u64,
    /// The rows, in order.
    pub rows: Vec<SyncDeviceRow>,
}

// -------------------------------------- devices.unmanaged, devices.plays

/// The params of `devices.unmanaged` and `devices.plays`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicePageParams {
    /// The device.
    pub device_id: Id,
    /// The index of the first row.
    pub offset: u64,
    /// How many rows, at most 500.
    pub limit: u64,
}

/// A file on a device that Ritornel did not write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceUnmanagedFile {
    /// Its path under the storage root.
    pub path: String,
    /// Its size.
    pub bytes: u64,
    /// When it was last changed, as the device says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub modified_ms: Option<i64>,
}

/// The result of `devices.unmanaged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceUnmanaged {
    /// How many files there are.
    pub total: u64,
    /// The index of the first in `files`.
    pub offset: u64,
    /// The files, by path.
    pub files: Vec<SyncDeviceUnmanagedFile>,
}

/// A play read from a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicePlay {
    /// The track, where it matched one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub appearance_id: Option<Id>,
    /// The track's title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub title: Option<String>,
    /// The track's artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub artist: Option<String>,
    /// The path the device logged, where it matched no track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub path: Option<String>,
    /// The cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub art_id: Option<Id>,
    /// When, as the device had it, where that can be trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub at_ms: Option<i64>,
    /// What became of sending it.
    pub delivery: SyncDeviceDelivery,
}

/// The result of `devices.plays`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicePlays {
    /// How many plays there are.
    pub total: u64,
    /// The index of the first in `plays`.
    pub offset: u64,
    /// The plays, newest first.
    pub plays: Vec<SyncDevicePlay>,
}

// --------------------------------------------------------------- commands

/// The params of `devices.set`: what to change, each left out to keep it as
/// it is. At least one is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SetSyncDeviceParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
    /// The device.
    pub device_id: Id,
    /// Its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub name: Option<String>,
    /// Its picture, or `null` for the default.
    #[serde(deserialize_with = "given")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub icon_key: Option<Option<String>>,
    /// Whether it is not wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ignored: Option<bool>,
    /// What it holds: the whole list, in order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub sources: Option<Vec<SyncDeviceSourceSpec>>,
    /// Its format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub format: Option<SyncDeviceFormat>,
    /// What a folder is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub folder_purpose: Option<SyncDevicePurpose>,
    /// The longest side of an embedded picture, or `null` for none.
    #[serde(deserialize_with = "given")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub cover_px: Option<Option<u32>>,
    /// Whether an MP3 also ends in an ID3v1 tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub id3v1: Option<bool>,
    /// What is kept free, or `null` for the larger of 1% and 256 MB.
    #[serde(deserialize_with = "given")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reserve_bytes: Option<Option<u64>>,
    /// The most an always-present folder may hold, or `null` for no cap.
    #[serde(deserialize_with = "given")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit_bytes: Option<Option<u64>>,
    /// What happens when what is wanted does not fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub when_full: Option<SyncDeviceWhenFull>,
    /// What happens when it is attached. Removable devices only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub on_connect: Option<SyncDeviceOnConnect>,
    /// What happens when the library changes. Always-present folders only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub on_library_change: Option<SyncDeviceOnLibraryChange>,
    /// Whether its plays are read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub read_plays: Option<bool>,
    /// Whether the plays read are scrobbled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub scrobble_plays: Option<bool>,
    /// After how many days away it is asked for, or `null` for never.
    #[serde(deserialize_with = "given")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub remind_after_days: Option<Option<u32>>,
}

/// The params of `devices.addFolder`. The folder is on the server called.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct AddSyncFolderParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
    /// The folder's absolute path.
    pub path: String,
    /// What to call it.
    pub name: String,
    /// What it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub purpose: Option<SyncDevicePurpose>,
}

/// The result of a command that changes a device: the receipt, and the
/// device as it then is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceChanged {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The device.
    pub device: SyncDevice,
}

/// A choice on one conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceResolution {
    /// The conflict.
    pub action_id: Id,
    /// The device's file as it was shown.
    pub signature: String,
    /// The choice.
    pub choice: SyncDeviceChoice,
}

/// The params of `devices.resolve`. Either `choices` names conflicts or
/// `all` covers every one of the plan, each at the signature it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct ResolveSyncDeviceParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
    /// The device.
    pub device_id: Id,
    /// The plan the conflicts are of. One that is no longer the plan is
    /// refused as `plan_stale`.
    pub plan_revision: u64,
    /// The choices.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<SyncDeviceResolution>>"))]
    pub choices: Vec<SyncDeviceResolution>,
    /// One choice for every conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub all: Option<SyncDeviceChoice>,
}

/// The params of `devices.sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceSyncParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
    /// The device.
    pub device_id: Id,
    /// The plan that was shown. A run that comes to another ends as
    /// `plan_stale`.
    pub plan_revision: u64,
    /// That a new epoch of the device's storage begins, in which everything
    /// on it now is a file Ritornel did not write. Required for a device
    /// that is new, for one whose marker is gone or names another root, and
    /// for one whose record the library is behind (`record_behind`), which
    /// keeps its settings and sources. Refused as `invalid` for any other.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub adopt: bool,
    /// That a plan that does not fit is cut. Required for one, where the
    /// device asks.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub accept_cut: bool,
    /// Whether replaces for tags or a picture alone wait for another day.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub skip_retags: bool,
}

/// The result of `devices.sync`: the receipt, the run and its job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceStarted {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The run.
    pub run_id: Id,
    /// Its job.
    pub job: Job,
}

/// The params of `devices.eject` and `devices.forget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceCommandParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
    /// The device.
    pub device_id: Id,
}

/// The result of `devices.eject` and `devices.forget`: the receipt. Once
/// `devices.eject` answers, the device is safe to unplug.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceDone {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
}

// ------------------------------------------------------------------ event

/// What of a device changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceChange {
    /// What it is doing, or whether it is here.
    State,
    /// Its settings.
    Settings,
    /// What the next sync would do.
    Plan,
    /// The rows of `devices.actions`.
    Actions,
    /// The plays read from it.
    Plays,
}

/// What an event on the `devices` topic carries: at most four a second for
/// one device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicesEvent {
    /// The device.
    pub device_id: Id,
    /// Its revision after the change.
    pub device_revision: u64,
    /// What changed, each once.
    pub changed: Vec<SyncDeviceChange>,
    /// The run under way, whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub run: Option<SyncDeviceRun>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_setting_cleared_is_told_from_one_left_out() {
        let key = "0190d5a4-1c2b-7000-8000-000000000001";
        let read = |more: serde_json::Value| -> SetSyncDeviceParams {
            let mut wire = json!({ "idempotencyKey": key, "deviceId": key });
            wire.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            let params: SetSyncDeviceParams = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(&params).unwrap(), wire);
            params
        };
        assert_eq!(read(json!({})).cover_px, None);
        assert_eq!(read(json!({ "coverPx": null })).cover_px, Some(None));
        assert_eq!(read(json!({ "coverPx": 300 })).cover_px, Some(Some(300)));
        assert_eq!(read(json!({ "iconKey": null })).icon_key, Some(None));
    }

    #[test]
    fn a_command_is_read_with_everything_it_may_leave_out_left_out() {
        let key = "0190d5a4-1c2b-7000-8000-000000000001";
        let sync: SyncDeviceSyncParams = serde_json::from_value(json!({
            "idempotencyKey": key, "deviceId": key, "planRevision": 3,
        }))
        .unwrap();
        assert!(!sync.adopt && !sync.accept_cut && !sync.skip_retags);
        let all: ResolveSyncDeviceParams = serde_json::from_value(json!({
            "idempotencyKey": key, "deviceId": key, "planRevision": 3, "all": "skip",
        }))
        .unwrap();
        assert_eq!(
            (all.choices.len(), all.all),
            (0, Some(SyncDeviceChoice::Skip))
        );
    }

    #[test]
    fn a_format_is_encoder_settings_and_never_a_profiles_name() {
        let format: SyncDeviceFormat = serde_json::from_value(json!({
            "lossless": { "as": "encode", "target": { "codec": "mp3", "mode": "v0" } },
            "hiRes": "as_is",
            "lossy": "as_is",
        }))
        .unwrap();
        assert_eq!(
            format.lossless,
            SyncDeviceLossless::Encode {
                target: Target::Mp3 {
                    mode: crate::transcode::Mp3::V0
                }
            }
        );
        let delivery = SyncDeviceDelivery::NotSent {
            why: SyncDeviceNotSent::ClockUnchecked,
        };
        assert_eq!(
            serde_json::to_value(delivery).unwrap(),
            json!({ "state": "not_sent", "why": "clock_unchecked" })
        );
    }
}
