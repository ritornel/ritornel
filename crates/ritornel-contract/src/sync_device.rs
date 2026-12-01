//! Portable players and folders the library is synced to: the `devices.*`
//! calls and the `devices` topic. See "Devices" in
//! docs/internals/contract.md.
//!
//! The types are `SyncDevice…`, since [`DeviceKind`](crate::DeviceKind)
//! names what a listen was played on.

use serde::{Deserialize, Deserializer, Serialize};

use crate::transcode::{Mp3, Target, Vbr};
use crate::{Format, Id, Job, ListKind, Query, Receipt};

/// The most rows one `devices.actions`, `devices.music`, `devices.plays` or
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceKind {
    /// A portable player.
    Player,
    /// A folder, on a removable volume or a server's own disk.
    Folder,
}

/// The kind of software a device is synced through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceFamily {
    /// A plain folder.
    Folder,
    /// A player running Rockbox.
    Rockbox,
    /// A Microsoft Zune player over MTPZ.
    Zune,
}

/// A device's picture. A key is a short lowercase word path, such as
/// `player.ipod_video.black`. A client draws the default for one it does
/// not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceIcon {
    /// The one chosen, or `null` for the default.
    pub key: Option<String>,
    /// The family's for this model.
    pub default: String,
}

/// Whether a device is Ritornel's yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceMode {
    /// Rockbox's own USB mode.
    RockboxUsb,
    /// Apple's disk mode.
    DiskMode,
    /// Microsoft Zune's MTPZ USB protocol.
    Mtpz,
}

/// How fast a device's connection is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceProblemReason {
    /// A folder whose place on its server is not known: `devices.addFolder`
    /// is given it again.
    RootUnbound,
    /// Its USB device is bound to a driver Ritornel cannot speak to.
    UnsupportedDriver,
}

/// What keeps a device that is there from being reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceProblem {
    /// Why.
    pub reason: SyncDeviceProblemReason,
}

/// Whether a device is here, and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// When it was ejected, where that is how it went away. Left out while
    /// attached, and when it disconnected without being ejected. Persists
    /// across hub restarts until the device is attached again; `sinceMs` may
    /// be absent or later after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub ejected_at_ms: Option<i64>,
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceAttentionLevel {
    /// Nothing.
    None,
    /// It waits for a person.
    NeedsYou,
    /// Something went wrong.
    Failed,
}

/// Why a device asks for attention, or why a plan is not ready yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceAttentionCode {
    /// What is wanted does not fit, and the device asks before cutting.
    DoesNotFit,
    /// One or more conflicts wait for a choice.
    Conflict,
    /// More managed files would change than an unattended sync carries out.
    ManyChanges,
    /// Existing unmanaged files on the device are blocking wanted tracks at
    /// matching paths.
    PathsBlocked,
    /// The library's record is behind the device's marker.
    RecordBehind,
    /// The device's marker is gone or names another storage epoch.
    StorageChanged,
    /// The storage carries another device's marker.
    AnotherDevices,
    /// The device is attached with work waiting and `onConnect` is `ask`.
    AskToSync,
    /// The device has been away past `remindAfterDays`.
    Connect,
    /// A folder target's path is not bound on this server.
    RootUnbound,
    /// The device's USB interface is bound to a system driver Ritornel cannot speak to.
    UnsupportedDriver,
    /// The library's ReplayGain tags are still being read; needs nothing from
    /// the user (`level: "none"`).
    ReplayGainUnread,
    /// The device's play log is too large to read safely.
    LogTooLong,
    /// The last sync run failed.
    SyncFailed,
    /// Some files failed in the last sync run.
    SyncFailedInPart,
    /// The last sync run was cut off before finishing.
    SyncCutOff,
    /// Reading the device failed.
    ReadFailed,
    /// A rule's query is invalid or unsupported.
    BadRule,
    /// Play logging is turned off on the device while `readPlays` is enabled.
    LoggingOff,
}

/// One reason a device asks for attention (or explains why it is waiting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceAttentionReason {
    /// Why.
    pub reason: SyncDeviceAttentionCode,
    /// How much this reason matters on its own (`none` for informational wait
    /// states such as `replay_gain_unread`).
    pub level: SyncDeviceAttentionLevel,
    /// When it began, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub since_ms: Option<i64>,
}

/// What a device asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceAttention {
    /// How much it matters (the worst `level` across `reasons`, or `none`).
    pub level: SyncDeviceAttentionLevel,
    /// Why.
    pub reasons: Vec<SyncDeviceAttentionReason>,
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// Preflight refused to start (for example `plan_stale`, `begin_again`,
    /// `does_not_fit`, or `log_too_long`); nothing was written and `lastSync`
    /// is not replaced.
    NotStarted,
}

/// The last run of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceLastSync {
    /// When it ended, in Unix milliseconds.
    pub at_ms: i64,
    /// How.
    pub outcome: SyncDeviceOutcome,
    /// How many actions are done.
    pub actions_done: u64,
    /// How many actions there are (`actionsDone + actionsFailed` may be less
    /// when actions were skipped or left in doubt).
    pub actions_total: u64,
    /// How many actions failed.
    pub actions_failed: u64,
    /// How many bytes were written.
    pub bytes_done: u64,
    /// How many bytes there were to write.
    pub bytes_total: u64,
}

/// One device, as the list has it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// What a sync would do, where a plan says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub counts: Option<SyncDeviceCounts>,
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicesList {
    /// Every device that is not forgotten.
    pub devices: Vec<SyncDevice>,
}

/// The params of a call about one device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceParams {
    /// The device.
    pub device_id: Id,
}

// ------------------------------------------------------------ devices.get

/// What is known of a device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
}

/// What a device can do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceCapabilities {
    /// Whether it has plays to read.
    pub plays: bool,
    /// Whether the plays read from it can be scrobbled.
    pub scrobble: bool,
    /// Whether it accepts embedded ID3v1 tags alongside ID3v2 on MP3 transfers.
    pub id3v1: bool,
    /// Whether album art is embedded inside each audio file rather than stored
    /// out of band beside the tracks.
    pub embedded_cover: bool,
    /// Whether its storage can be taken away.
    pub removable: bool,
    /// Whether it can be ejected.
    pub eject: bool,
    /// The sizes of picture it offers, by longest side in pixels.
    pub cover_sizes: Vec<u32>,
}

/// Whether a device logs what it plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
///
/// `hostMs` is Unix milliseconds (UTC). `deviceMs` is the raw reading as the
/// device showed it, its face value encoded as though it were Unix
/// milliseconds; the hub interprets it using the device's stored `logClock`
/// (and the listener's or host's time zone when `"local"`). Clients should read
/// `skewMs` rather than subtracting `deviceMs - hostMs`, because under
/// `"local"` the raw difference includes the time zone offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceClock {
    /// The device's raw reading, its face value encoded as though UTC
    /// milliseconds.
    pub device_ms: i64,
    /// Its host's clock in Unix milliseconds (UTC).
    pub host_ms: i64,
    /// Signed skew (`interpreted_device_ms - host_ms`): positive when the
    /// device's clock is ahead of the host's, negative when behind. Omitted
    /// when `logClock` is `"local"` and no time zone is known to interpret it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub skew_ms: Option<i64>,
}

/// An informational note a device or its hub reported during a probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceProbeNote {
    /// The player's tag database updates manually, so newly synced files need a
    /// database refresh on the device.
    DatabaseManual,
    /// OS sidecar files (such as AppleDouble `._*`) are present in the music
    /// folder.
    SidecarsPresent,
}

/// What a device said of itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// Anything else to know.
    pub notes: Vec<SyncDeviceProbeNote>,
}

/// Whether what is said was measured now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceBasis {
    /// Measured on the device that is attached.
    Live,
    /// As the device was when last seen.
    LastSeen,
}

/// What a device's bytes are, at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// What its bytes are now.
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

/// What is done with a lossless master above 16 bits or 44.1 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceHiRes {
    /// Sent as it is.
    AsIs,
    /// Brought down to 16 bits and 44.1 kHz.
    Cd,
}

/// Lossy output codec and its encoder options for a synced device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "codec", rename_all = "snake_case")]
pub enum SyncDeviceLossyTarget {
    /// MP3, via LAME.
    Mp3 {
        /// Quality preset or constant bitrate.
        mode: Mp3,
    },
    /// Opus, via opusenc.
    Opus {
        /// Target bitrate in kbps.
        #[serde(rename = "bitrateKbps")]
        bitrate_kbps: u16,
        /// Encoder effort from 0 to 10.
        complexity: u8,
        /// Bitrate control mode.
        vbr: Vbr,
    },
}

impl SyncDeviceLossyTarget {
    /// As a transcode [`Target`].
    pub const fn into_target(self) -> Target {
        match self {
            Self::Mp3 { mode } => Target::Mp3 { mode },
            Self::Opus {
                bitrate_kbps,
                complexity,
                vbr,
            } => Target::Opus {
                bitrate_kbps,
                complexity,
                vbr,
            },
        }
    }
}

/// What is done with a lossless master. Lossy masters are always sent as they
/// are and never encoded again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncDeviceFormat {
    /// Lossless audio (FLAC; other lossless masters are encoded to FLAC).
    Lossless {
        /// What is done with a lossless master above 16 bits or 44.1 kHz.
        #[serde(rename = "hiRes")]
        hi_res: SyncDeviceHiRes,
    },
    /// Encoded to a lossy format at these settings.
    Encode {
        /// The encoder's settings.
        target: SyncDeviceLossyTarget,
    },
}

/// What a folder is for, which sets what it starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceWhenFull {
    /// A person is asked to agree to the cut.
    Ask,
    /// What fits is synced.
    Fill,
}

/// What happens when a removable device is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceOnLibraryChange {
    /// Nothing.
    Nothing,
    /// It is synced.
    Sync,
}

/// Which clock a device writes its play log in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceLogClock {
    /// The player's local wall clock, read in the listener's zone period at the
    /// play's time, or the host's time zone when none covers it.
    Local,
    /// Coordinated Universal Time.
    Utc,
}

/// A device's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// Which clock its play log is written in. Omitted for devices that keep no
    /// play log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub log_clock: Option<SyncDeviceLogClock>,
    /// After how many days away it is asked for, or `null` for never.
    pub remind_after_days: Option<u32>,
}

/// What a rule does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceRole {
    /// What it names is wanted, in its turn.
    InOrder,
    /// What it names is wanted before any `in_order` rule.
    Always,
    /// What it names is never wanted.
    Exclude,
}

/// What a rule is cut by when not all of it fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceUnit {
    /// Whole albums.
    Albums,
    /// Tracks.
    Tracks,
}

/// One rule of what a device holds, as it is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceRuleSpec {
    /// The rule. A new one's is made by the client.
    pub rule_id: Id,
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceAmount {
    /// Albums.
    pub albums: u64,
    /// Tracks.
    pub tracks: u64,
    /// Bytes, in the device's format.
    pub bytes: u64,
}

/// One rule, with what it comes to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceRule {
    /// The rule as it is set.
    #[serde(flatten)]
    pub spec: SyncDeviceRuleSpec,
    /// What it comes to.
    #[serde(flatten)]
    pub amount: SyncDeviceAmount,
    /// What of it does not fit.
    pub cut: SyncDeviceAmount,
}

/// The figures of a plan.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceCount {
    /// Tracks.
    pub tracks: u64,
    /// Bytes.
    pub bytes: u64,
}

/// What a plan replaces, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceCounts {
    /// What it adds.
    pub add: SyncDeviceCount,
    /// What it replaces.
    pub replace: SyncDeviceReplaceCounts,
    /// What it retags in place without copying audio.
    pub retag: SyncDeviceCount,
    /// What it removes.
    pub remove: SyncDeviceCount,
    /// What waits for a choice.
    pub conflict: SyncDeviceCount,
    /// What cannot be done.
    pub blocked: SyncDeviceCount,
}

/// What a plan does for one rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceByRule {
    /// The rule.
    pub rule_id: Id,
    /// What of it is copied.
    pub copy: SyncDeviceAmount,
    /// What of it does not fit.
    pub cut: SyncDeviceAmount,
}

/// What the next sync would do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// What all rules want together before any space cut and after `exclude`
    /// rules, each album and track counted once.
    pub wanted: SyncDeviceAmount,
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
    /// What it does for each rule.
    pub by_rule: Vec<SyncDeviceByRule>,
}

/// What starting `devices.sync` allows and requires right now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceStart {
    /// Whether `devices.sync` may be called for the current plan now.
    pub can_sync: bool,
    /// Whether `devices.sync` requires `beginAgain: true` (a new device, or
    /// one whose marker is missing, foreign, or ahead of the library).
    pub requires_begin_again: bool,
    /// Whether `devices.sync` requires `acceptCut: true` because what is
    /// wanted does not fit and `whenFull` is `ask`.
    pub requires_accept_cut: bool,
}

/// One step of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceStepName {
    /// Read what is on it and its plays.
    Read,
    /// Work out what to do.
    Plan,
    /// Start a new storage epoch on the device.
    BeginAgain,
    /// Remove, replace and add.
    Copy,
    /// Make sure of what was written.
    Finish,
}

/// Where a step of a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceStep {
    /// The step.
    pub step: SyncDeviceStepName,
    /// Where it is.
    pub state: SyncDeviceStepState,
}

/// Whether a run goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceRunState {
    /// It goes on.
    Running,
    /// It has been told to stop.
    Stopping,
    /// It has ended.
    Ended,
}

/// Why a run failed, was cut off, or did not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceRunErrorCode {
    /// The device detached or the server stopped before the run ended.
    CutOff,
    /// The preview revision changed before the run froze.
    PlanStale,
    /// A play log on the device exceeded the size limit.
    LogTooLong,
    /// The storage state required or disagreed with `beginAgain`.
    BeginAgain,
    /// What is wanted does not fit and `acceptCut` was not set.
    DoesNotFit,
    /// A sync rule query is invalid.
    BadRule,
    /// Volume levels are still being scanned for tracks in the plan.
    ReplayGainUnread,
    /// The device has no inventory yet.
    NeverRead,
    /// The device was forgotten before the run began.
    Forgotten,
    /// Reading the device failed.
    ReadFailed,
    /// The device transport or driver returned an error.
    Device,
    /// The device session rejected the write authority.
    NotAuthorised,
    /// Repeated write failures stopped the run.
    WriteFailed,
    /// An internal library or storage error stopped the run.
    Engine,
}

/// Why a run failed, was cut off, or did not start, with optional detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceRunError {
    /// Machine-readable reason.
    pub code: SyncDeviceRunErrorCode,
    /// Extra context, shown only to sessions holding `folders:manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
}

/// A run of a device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// Why it failed, was cut off, or did not start, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<SyncDeviceRunError>,
    /// How many actions are done.
    pub actions_done: u64,
    /// How many actions there are (`actionsDone + actionsFailed` may be less
    /// while actions remain or when actions were skipped or left in doubt).
    pub actions_total: u64,
    /// How many actions failed.
    pub actions_failed: u64,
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceNotSent {
    /// It is older than a service takes.
    TooOld,
    /// It has no time that can be trusted.
    Undated,
    /// The device's clock was checked when it was read and did not agree.
    ClockWrong,
    /// Scrobbling is off.
    ScrobblingOff,
    /// It matched no track.
    Unmatched,
}

/// What became of sending a play read from a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceDeliveryCount {
    /// What became of them.
    pub delivery: SyncDeviceDelivery,
    /// How many.
    pub count: u64,
}

/// The plays read from a device, counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    pub rules: Vec<SyncDeviceRule>,
    /// Moves whenever `rules` changes; pass as `expectedRulesRevision` on
    /// `devices.set` when editing the rule list.
    pub rules_revision: u64,
    /// What starting `devices.sync` allows and requires right now.
    pub start: SyncDeviceStart,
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceEncoder {
    /// Its program.
    pub family: String,
    /// Its build.
    pub version: String,
}

/// One format on offer, and what the device's rules come to in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceFormatOffer {
    /// The format.
    pub format: SyncDeviceFormat,
    /// The encoder it needs, where it needs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub encoder: Option<SyncDeviceEncoder>,
    /// What the rules come to in it.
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceFormats {
    /// Each format the hub can make and the device plays.
    pub formats: Vec<SyncDeviceFormatOffer>,
}

// -------------------------------------------------------- devices.actions

/// What an action does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceActionKind {
    /// Adds a file.
    Add,
    /// Replaces a file.
    Replace,
    /// Updates a track's metadata or cover in place without copying audio.
    Retag,
    /// Removes a file.
    Remove,
    /// Waits for a choice.
    Conflict,
    /// Cannot be done.
    Blocked,
}

/// Why an action is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceActionReason {
    /// A rule wants it.
    Rule,
    /// Its tags changed.
    Tags,
    /// Its picture changed.
    Cover,
    /// Its audio changed.
    Audio,
    /// The device's format changed.
    Format,
    /// No rule wants it.
    NotWanted,
    /// The file on the device is not the one Ritornel wrote.
    ChangedOnDevice,
    /// The library has no master to make the file again from.
    MasterGone,
    /// A file Ritornel did not write is in its place.
    PathTaken,
    /// No copy of it is there to send.
    NoMaster,
    /// No copy of it is in a format the device plays.
    NoFormat,
    /// Its master cannot be reached now.
    MasterUnavailable,
}

/// How a file is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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

/// Why an action failed or was skipped during a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceActionErrorCode {
    /// A conflict had no choice made.
    Undecided,
    /// The action was blocked in the plan.
    Blocked,
    /// The run skipped tag- and cover-only retags.
    SkipRetags,
    /// The device ran out of free space.
    NoSpace,
    /// An unmanaged file already exists at the target path.
    PathTaken,
    /// The file on the device changed before it could be replaced or removed.
    ChangedOnDevice,
    /// The library no longer has a master for the track.
    MasterGone,
    /// The track's master file could not be reached.
    MasterUnavailable,
    /// The hub lacks the required encoder.
    NoEncoder,
    /// The track's cover image could not be read.
    CoverUnavailable,
    /// Preparing (encoding or packaging) the file failed.
    PrepareFailed,
    /// Reading live usage counters from the device before replacing a track failed.
    ReadFailed,
    /// Writing or deleting on the device failed.
    WriteFailed,
    /// The written file's digest did not match what was expected.
    DigestMismatch,
    /// The run was stopped by a person.
    Stopped,
    /// The run was cut off when the device or server went away.
    CutOff,
    /// The device session rejected the write authority.
    NotAuthorised,
    /// The action referenced no track or file recipe.
    NoTrack,
    /// The storage epoch ended before an in-doubt action could be settled.
    EpochEnded,
}

/// How an action failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceActionError {
    /// Why.
    pub code: SyncDeviceActionErrorCode,
    /// What the server said. It names no path on a server, unless the
    /// session holds `folders:manage`.
    pub detail: String,
}

/// What is done about a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// The rule that wants it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub rule_id: Option<Id>,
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// The cover for album groups, or the artist's portrait (falling back to a
    /// track's cover) for artist groups.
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "row", rename_all = "snake_case")]
pub enum SyncDeviceRow {
    /// A group of tracks.
    Group(SyncDeviceGroupRow),
    /// A track.
    Track(Box<SyncDeviceTrackRow>),
}

/// What the rows of `devices.actions` and `devices.music` are grouped by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncDeviceGroupBy {
    /// The album.
    Album,
    /// The artist.
    Artist,
    /// Nothing: each row is a track.
    Track,
    /// The rule.
    Rule,
}

/// The params of `devices.actions`. Exactly one of `planRevision` and
/// `runId` is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// Leave out actions whose state is `done`. Combines with `state` by
    /// intersection (`state: "done"` with `excludeDone: true` yields no rows).
    /// Applied to track actions before grouping, so finished groups drop out
    /// and partially finished groups report their remaining tracks, bytes, and
    /// state. Because `total` and offsets move as a run progresses, a window
    /// read earlier no longer lines up with a later one: re-read the visible
    /// window when `actions` changes.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub exclude_done: bool,
    /// Only actions for this rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub rule_id: Option<Id>,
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceActions {
    /// How many rows there are.
    pub total: u64,
    /// The index of the first row in `rows`.
    pub offset: u64,
    /// The rows, in order.
    pub rows: Vec<SyncDeviceRow>,
}

// ---------------------------------------------------------- devices.music

/// What is still to be done to a row of `devices.music` by the run under way,
/// or by the current plan when no run is under way (never an ended run).
///
/// Counts actions of kind `add`, `replace`, `retag` or `remove`; during a run
/// under way, counts only those still in `waiting`, `preparing`, `copying` or
/// `verifying`. Conflicts, blocked actions, cut tracks, and run actions that
/// are `done`, `failed`, `in_doubt` or `skipped` are excluded. On a group row,
/// pending `add` actions for tracks belonging to the same group that are not
/// yet on the device are included, so `tracks` may count tracks not yet in the
/// group's `tracks` total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDevicePendingChange {
    /// What it does, where every pending action in the row does the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub kind: Option<SyncDeviceActionKind>,
    /// Why, where every pending action in the row is for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<SyncDeviceActionReason>,
    /// How many tracks have a pending action.
    pub tracks: u64,
}

/// One track of `devices.music`: a track Ritornel wrote that is on the device.
///
/// There is at most one row per canonical appearance (`appearanceId`). If two
/// files are of one appearance, their bytes are summed and the newest
/// `writtenAtMs` is reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceMusicTrackRow {
    /// The canonical appearance (unique across rows of a device).
    pub appearance_id: Id,
    /// The group it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_id: Option<String>,
    /// The title.
    pub title: Option<String>,
    /// The artist.
    pub artist: Option<String>,
    /// The album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album: Option<String>,
    /// The cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub art_id: Option<Id>,
    /// The disc number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub disc_number: Option<u32>,
    /// The track number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub track_number: Option<u32>,
    /// Its bytes on the device.
    pub bytes: u64,
    /// When it was last written to the device.
    pub written_at_ms: i64,
    /// What is still to be done to this track, where anything is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pending: Option<SyncDevicePendingChange>,
}

/// One group of `devices.music`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceMusicGroupRow {
    /// The group: the same for as long as what it names is.
    pub group_id: String,
    /// The group it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_id: Option<String>,
    /// The title.
    pub title: Option<String>,
    /// The artist.
    pub artist: Option<String>,
    /// The cover for album groups, or the artist's portrait (falling back to a
    /// track's cover) for artist groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub art_id: Option<Id>,
    /// How many tracks on the device are in it.
    pub tracks: u64,
    /// How many the album has, for a group that is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub album_tracks: Option<u64>,
    /// Its bytes on the device.
    pub bytes: u64,
    /// What is still to be done to this group, pending adds for tracks of the
    /// same group included, where anything is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub pending: Option<SyncDevicePendingChange>,
}

/// One row of `devices.music`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "row", rename_all = "snake_case")]
pub enum SyncDeviceMusicRow {
    /// A group of tracks.
    Group(SyncDeviceMusicGroupRow),
    /// A track.
    Track(Box<SyncDeviceMusicTrackRow>),
}

/// The params of `devices.music`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceMusicParams {
    /// The device.
    pub device_id: Id,
    /// What the rows are grouped by. Left out, each row is a track. With
    /// `rule`, each track is placed in the first current rule that claims
    /// it, or in a group of its own when no current rule does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub group_by: Option<SyncDeviceGroupBy>,
    /// The group whose track rows are read. Left out, the outermost rows are.
    /// Expanding a group always returns its tracks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent_id: Option<String>,
    /// The index of the first row.
    pub offset: u64,
    /// How many rows, at most 500.
    pub limit: u64,
}

/// The result of `devices.music`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceMusic {
    /// The device's revision when this page was read. A mismatch with another
    /// page or `devices.get` means state moved; re-read on the next `music`
    /// event rather than retrying in a loop until equal.
    pub device_revision: u64,
    /// How many rows there are.
    pub total: u64,
    /// The index of the first row in `rows`.
    pub offset: u64,
    /// The rows, in order.
    pub rows: Vec<SyncDeviceMusicRow>,
}

// -------------------------------------- devices.unmanaged, devices.plays

/// The params of `devices.unmanaged` and `devices.plays`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// When it began, worked out from its end, where that can be trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub at_ms: Option<i64>,
    /// Earliest instant the play could have happened, where it is undated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub not_before_ms: Option<i64>,
    /// Latest instant the play could have happened, where it is undated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub not_after_ms: Option<i64>,
    /// What became of sending it.
    pub delivery: SyncDeviceDelivery,
}

/// The result of `devices.plays`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    pub rules: Option<Vec<SyncDeviceRuleSpec>>,
    /// Optimistic concurrency guard for `rules`: if given and `rules` is also
    /// given, the server refuses with `conflict` (`details.currentRevision`)
    /// when the device's `rulesRevision` moved since the client read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub expected_rules_revision: Option<u64>,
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
    /// Which clock its play log is written in. Logging devices only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub log_clock: Option<SyncDeviceLogClock>,
    /// After how many days away it is asked for, or `null` for never.
    #[serde(deserialize_with = "given")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub remind_after_days: Option<Option<u32>>,
}

/// The params of `devices.addFolder`. The folder is on the server called.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceUpdated {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The device.
    pub device: SyncDevice,
}

/// A choice on one conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceSyncParams {
    /// The command's ID, made by the client.
    pub idempotency_key: Id,
    /// The device.
    pub device_id: Id,
    /// The plan that was shown. A run that comes to another ends as
    /// `plan_stale`.
    pub plan_revision: u64,
    /// Begins a fresh epoch of the device's storage, treating every file
    /// already on the device as unmanaged (existing files at matching paths
    /// will block until moved or removed). Required for a device that is new,
    /// for one whose marker is gone or names another root, and for one whose
    /// record the library is behind (`record_behind`), which keeps its
    /// settings and rules. Refused as `invalid` for any other.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<bool>"))]
    pub begin_again: bool,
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncDeviceDone {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
}

// ------------------------------------------------------------------ event

/// What of a device changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
    /// The rows of `devices.music`, or what is pending on them.
    Music,
    /// The plays read from it.
    Plays,
}

/// What an event on the `devices` topic carries: at most four a second for
/// one device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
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
        assert_eq!(read(json!({})).log_clock, None);
        assert_eq!(
            read(json!({ "logClock": "utc" })).log_clock,
            Some(SyncDeviceLogClock::Utc)
        );
        assert_eq!(
            read(json!({ "logClock": "local" })).log_clock,
            Some(SyncDeviceLogClock::Local)
        );
    }

    #[test]
    fn a_command_is_read_with_everything_it_may_leave_out_left_out() {
        let key = "0190d5a4-1c2b-7000-8000-000000000001";
        let sync: SyncDeviceSyncParams = serde_json::from_value(json!({
            "idempotencyKey": key, "deviceId": key, "planRevision": 3,
        }))
        .unwrap();
        assert!(!sync.begin_again && !sync.accept_cut && !sync.skip_retags);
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
        let encoded: SyncDeviceFormat = serde_json::from_value(json!({
            "kind": "encode",
            "target": { "codec": "mp3", "mode": "v0" },
        }))
        .unwrap();
        assert_eq!(
            encoded,
            SyncDeviceFormat::Encode {
                target: SyncDeviceLossyTarget::Mp3 { mode: Mp3::V0 }
            }
        );
        let lossless: SyncDeviceFormat = serde_json::from_value(json!({
            "kind": "lossless",
            "hiRes": "cd",
        }))
        .unwrap();
        assert_eq!(
            lossless,
            SyncDeviceFormat::Lossless {
                hi_res: SyncDeviceHiRes::Cd
            }
        );
        let delivery = SyncDeviceDelivery::NotSent {
            why: SyncDeviceNotSent::ClockWrong,
        };
        assert_eq!(
            serde_json::to_value(delivery).unwrap(),
            json!({ "state": "not_sent", "why": "clock_wrong" })
        );
    }

    #[test]
    fn log_clock_and_clock_skew_round_trip() {
        let format = SyncDeviceFormat::Encode {
            target: SyncDeviceLossyTarget::Mp3 { mode: Mp3::V0 },
        };
        let mut settings = SyncDeviceSettings {
            format,
            folder_purpose: None,
            cover_px: Some(500),
            id3v1: false,
            reserve_bytes: None,
            limit_bytes: None,
            when_full: SyncDeviceWhenFull::Ask,
            on_connect: Some(SyncDeviceOnConnect::Ask),
            on_library_change: None,
            read_plays: true,
            scrobble_plays: false,
            log_clock: None,
            remind_after_days: None,
        };
        let without_clock = serde_json::to_value(&settings).unwrap();
        assert!(without_clock.get("logClock").is_none());
        assert_eq!(
            serde_json::from_value::<SyncDeviceSettings>(without_clock).unwrap(),
            settings
        );
        for (basis, wire) in [
            (SyncDeviceLogClock::Local, "local"),
            (SyncDeviceLogClock::Utc, "utc"),
        ] {
            settings.log_clock = Some(basis);
            let encoded = serde_json::to_value(&settings).unwrap();
            assert_eq!(encoded["logClock"], json!(wire));
            assert_eq!(
                serde_json::from_value::<SyncDeviceSettings>(encoded).unwrap(),
                settings
            );
        }

        let unresolved = SyncDeviceClock {
            device_ms: 1_700_000_000_000,
            host_ms: 1_700_018_000_000,
            skew_ms: None,
        };
        let unresolved_wire = serde_json::to_value(unresolved).unwrap();
        assert!(unresolved_wire.get("skewMs").is_none());
        assert_eq!(
            serde_json::from_value::<SyncDeviceClock>(unresolved_wire).unwrap(),
            unresolved
        );
        let resolved = SyncDeviceClock {
            skew_ms: Some(-3_000),
            ..unresolved
        };
        let resolved_wire = serde_json::to_value(resolved).unwrap();
        assert_eq!(resolved_wire["skewMs"], json!(-3_000));
        assert_eq!(
            serde_json::from_value::<SyncDeviceClock>(resolved_wire).unwrap(),
            resolved
        );
    }

    #[test]
    fn devices_music_and_v11_fields_round_trip() {
        let key = "0190d5a4-1c2b-7000-8000-000000000001";
        let id: Id = key.parse().unwrap();

        let ejected_wire = json!({ "attached": false, "ejectedAtMs": 1_700_000_000_000_i64 });
        let connection: SyncDeviceConnection =
            serde_json::from_value(ejected_wire.clone()).unwrap();
        assert_eq!(connection.ejected_at_ms, Some(1_700_000_000_000));
        assert_eq!(serde_json::to_value(&connection).unwrap(), ejected_wire);

        let attached_wire = json!({ "attached": true });
        let attached: SyncDeviceConnection = serde_json::from_value(attached_wire.clone()).unwrap();
        assert_eq!(attached.ejected_at_ms, None);
        assert_eq!(serde_json::to_value(&attached).unwrap(), attached_wire);

        let last_wire = json!({
            "atMs": 1_700_000_000_000_i64,
            "outcome": "failed_in_part",
            "actionsDone": 10,
            "actionsTotal": 12,
            "actionsFailed": 2,
            "bytesDone": 50_000_000,
            "bytesTotal": 60_000_000,
        });
        let last: SyncDeviceLastSync = serde_json::from_value(last_wire.clone()).unwrap();
        assert_eq!(last.actions_failed, 2);
        assert_eq!(last.bytes_total, 60_000_000);
        assert_eq!(serde_json::to_value(last).unwrap(), last_wire);

        let room = SyncDeviceRoom {
            capacity_bytes: 1_000,
            limit_bytes: None,
            reserve_bytes: 100,
            now: SyncDeviceSpace {
                managed_bytes: 200,
                unmanaged_bytes: 50,
                free_bytes: 750,
            },
            after: Some(SyncDeviceSpace {
                managed_bytes: 400,
                unmanaged_bytes: 50,
                free_bytes: 550,
            }),
            over_bytes: None,
            basis: SyncDeviceBasis::Live,
        };
        let room_wire = serde_json::to_value(room).unwrap();
        assert_eq!(room_wire["now"]["managedBytes"], json!(200));
        assert_eq!(room_wire["after"]["freeBytes"], json!(550));
        assert_eq!(
            serde_json::from_value::<SyncDeviceRoom>(room_wire).unwrap(),
            room
        );

        let actions_default: SyncDeviceActionsParams = serde_json::from_value(json!({
            "deviceId": key,
            "runId": key,
            "offset": 0,
            "limit": 100,
        }))
        .unwrap();
        assert!(!actions_default.exclude_done);

        let actions_wire = json!({
            "deviceId": key,
            "runId": key,
            "excludeDone": true,
            "offset": 0,
            "limit": 100,
        });
        let actions: SyncDeviceActionsParams =
            serde_json::from_value(actions_wire.clone()).unwrap();
        assert!(actions.exclude_done);
        assert_eq!(serde_json::to_value(&actions).unwrap(), actions_wire);

        let music_params_wire = json!({
            "deviceId": key,
            "groupBy": "album",
            "offset": 0,
            "limit": 50,
        });
        let music_params: SyncDeviceMusicParams =
            serde_json::from_value(music_params_wire.clone()).unwrap();
        assert_eq!(music_params.group_by, Some(SyncDeviceGroupBy::Album));
        assert_eq!(
            serde_json::to_value(&music_params).unwrap(),
            music_params_wire
        );

        let page = SyncDeviceMusic {
            device_revision: 7,
            total: 2,
            offset: 0,
            rows: vec![
                SyncDeviceMusicRow::Group(SyncDeviceMusicGroupRow {
                    group_id: format!("album:{key}"),
                    parent_id: None,
                    title: Some("Sample Album".to_owned()),
                    artist: Some("Sample Artist".to_owned()),
                    art_id: None,
                    tracks: 8,
                    album_tracks: Some(10),
                    bytes: 120_000_000,
                    pending: Some(SyncDevicePendingChange {
                        kind: Some(SyncDeviceActionKind::Add),
                        reason: Some(SyncDeviceActionReason::Rule),
                        tracks: 2,
                    }),
                }),
                SyncDeviceMusicRow::Track(Box::new(SyncDeviceMusicTrackRow {
                    appearance_id: id,
                    parent_id: Some(format!("album:{key}")),
                    title: Some("Sample Track".to_owned()),
                    artist: Some("Sample Artist".to_owned()),
                    album: Some("Sample Album".to_owned()),
                    art_id: None,
                    disc_number: Some(1),
                    track_number: Some(3),
                    bytes: 15_000_000,
                    written_at_ms: 1_700_000_000_000,
                    pending: None,
                })),
            ],
        };
        let page_wire = serde_json::to_value(&page).unwrap();
        assert_eq!(page_wire["deviceRevision"], json!(7));
        assert_eq!(page_wire["rows"][0]["row"], json!("group"));
        assert_eq!(page_wire["rows"][0]["pending"]["kind"], json!("add"));
        assert_eq!(page_wire["rows"][0]["pending"]["reason"], json!("rule"));
        assert_eq!(page_wire["rows"][1]["row"], json!("track"));
        assert!(page_wire["rows"][1].get("pending").is_none());
        assert_eq!(
            serde_json::from_value::<SyncDeviceMusic>(page_wire).unwrap(),
            page
        );

        let counts = SyncDeviceCounts {
            remove: SyncDeviceCount {
                tracks: 3,
                bytes: 24_000_000,
            },
            ..SyncDeviceCounts::default()
        };
        let device = SyncDevice {
            device_id: id,
            kind: SyncDeviceKind::Player,
            family: SyncDeviceFamily::Rockbox,
            name: "Player".to_owned(),
            icon: SyncDeviceIcon {
                key: None,
                default: "player.other".to_owned(),
            },
            setup: SyncDeviceSetup::Ready,
            connection: SyncDeviceConnection {
                attached: true,
                host_server_id: Some(id),
                since_ms: Some(1_700_000_000_000),
                ejected_at_ms: None,
                mode: None,
                speed: None,
                problem: None,
            },
            activity: SyncDeviceActivity::Idle,
            attention: SyncDeviceAttention {
                level: SyncDeviceAttentionLevel::NeedsYou,
                reasons: vec![SyncDeviceAttentionReason {
                    reason: SyncDeviceAttentionCode::PathsBlocked,
                    level: SyncDeviceAttentionLevel::NeedsYou,
                    since_ms: None,
                }],
            },
            to_copy_bytes: Some(0),
            counts: Some(counts),
            last_sync: None,
            connect_by_ms: None,
            device_revision: 4,
        };
        let device_wire = serde_json::to_value(&device).unwrap();
        assert_eq!(device_wire["toCopyBytes"], json!(0));
        assert_eq!(device_wire["counts"]["remove"]["tracks"], json!(3));
        assert_eq!(
            device_wire["attention"]["reasons"][0],
            json!({ "reason": "paths_blocked", "level": "needs_you" })
        );
        assert_eq!(
            serde_json::from_value::<SyncDevice>(device_wire).unwrap(),
            device
        );
        let without_plan = SyncDevice {
            to_copy_bytes: None,
            counts: None,
            ..device
        };
        let without_wire = serde_json::to_value(&without_plan).unwrap();
        assert!(without_wire.get("toCopyBytes").is_none());
        assert!(without_wire.get("counts").is_none());
        assert_eq!(
            serde_json::from_value::<SyncDevice>(without_wire).unwrap(),
            without_plan
        );
    }

    #[test]
    fn v12_zune_and_retag_fields_round_trip() {
        let key = "0190d5a4-1c2b-7000-8000-000000000001";
        let id: Id = key.parse().unwrap();

        assert_eq!(
            serde_json::to_value(SyncDeviceFamily::Zune).unwrap(),
            json!("zune")
        );
        assert_eq!(
            serde_json::to_value(SyncDeviceMode::Mtpz).unwrap(),
            json!("mtpz")
        );
        assert_eq!(
            serde_json::to_value(SyncDeviceProblemReason::UnsupportedDriver).unwrap(),
            json!("unsupported_driver")
        );
        assert_eq!(
            serde_json::to_value(SyncDeviceAttentionCode::UnsupportedDriver).unwrap(),
            json!("unsupported_driver")
        );
        assert_eq!(
            serde_json::to_value(SyncDeviceActionErrorCode::ReadFailed).unwrap(),
            json!("read_failed")
        );
        assert_eq!(
            serde_json::to_value(SyncDeviceActionKind::Retag).unwrap(),
            json!("retag")
        );

        let caps = SyncDeviceCapabilities {
            plays: true,
            scrobble: false,
            id3v1: false,
            embedded_cover: false,
            removable: true,
            eject: false,
            cover_sizes: vec![300, 500],
        };
        let caps_wire = serde_json::to_value(&caps).unwrap();
        assert_eq!(caps_wire["scrobble"], json!(false));
        assert_eq!(caps_wire["id3v1"], json!(false));
        assert_eq!(caps_wire["embeddedCover"], json!(false));
        assert_eq!(
            serde_json::from_value::<SyncDeviceCapabilities>(caps_wire).unwrap(),
            caps
        );

        let counts = SyncDeviceCounts {
            retag: SyncDeviceCount {
                tracks: 4,
                bytes: 0,
            },
            ..SyncDeviceCounts::default()
        };
        let counts_wire = serde_json::to_value(counts).unwrap();
        assert_eq!(counts_wire["retag"], json!({ "tracks": 4, "bytes": 0 }));
        assert_eq!(
            serde_json::from_value::<SyncDeviceCounts>(counts_wire).unwrap(),
            counts
        );

        let play = SyncDevicePlay {
            appearance_id: Some(id),
            title: Some("Signal".to_owned()),
            artist: Some("North".to_owned()),
            path: None,
            art_id: None,
            at_ms: None,
            not_before_ms: Some(1_700_000_000_000),
            not_after_ms: Some(1_700_003_600_000),
            delivery: SyncDeviceDelivery::NotSent {
                why: SyncDeviceNotSent::Undated,
            },
        };
        let play_wire = serde_json::to_value(&play).unwrap();
        assert!(play_wire.get("atMs").is_none());
        assert_eq!(play_wire["notBeforeMs"], json!(1_700_000_000_000_i64));
        assert_eq!(play_wire["notAfterMs"], json!(1_700_003_600_000_i64));
        assert_eq!(
            serde_json::from_value::<SyncDevicePlay>(play_wire).unwrap(),
            play
        );
    }
}
