//! Portable players and folders the library is synced to: the `devices.*`
//! calls and the `devices` topic. See "Devices" in
//! docs/internals/contract.md.
//!
//! The types are `Device…`, since [`HardwareKind`](crate::HardwareKind)
//! names what a listen was played on.

use serde::{Deserialize, Serialize};

use crate::transcode::{Mp3, Vbr};
use crate::{
    CommandId, DeviceId, ImageId, JobId, ServerId, SyncActionId, SyncRuleId, SyncRunId, TrackId,
};
use crate::{Format, Job, ListKind, OpenValue, Patch, Query, Receipt, SortKey};

/// The most rows one `devices.actions`, `devices.music`, `devices.plays` or
/// `devices.unmanaged` answers.
pub const MAX_SYNC_DEVICE_ROWS: u64 = 500;

// ------------------------------------------------------------- what it is

/// What sort of thing the library is synced to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceKind {
    /// A portable player.
    Portable,
    /// A folder, on a removable volume or a server's own disk.
    Folder,
}

open_enum! {
    /// The kind of software a device is synced through.
    pub enum DeviceFamily {
        /// A plain folder.
        Folder = "folder",
        /// A player running Rockbox.
        Rockbox = "rockbox",
        /// A Microsoft Zune player over MTPZ.
        Zune = "zune",
    }
}

/// A device's picture. A key is a short lowercase word path, such as
/// `player.ipod_video.black`. A client draws the default for one it does
/// not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceIcon {
    /// The one chosen. Omitted for the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The family's for this model.
    pub default: String,
}

/// Whether a device is Ritornel's yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceSetup {
    /// Seen, and not set up. Nothing is written to it.
    New,
    /// Not wanted.
    Ignored,
    /// Set up.
    Ready,
}

open_enum! {
    /// How a device is connected, where that changes what it is good for.
    pub enum DeviceMode {
        /// Rockbox's own USB mode.
        RockboxUsb = "rockbox_usb",
        /// Apple's disk mode.
        DiskMode = "disk_mode",
        /// Microsoft Zune's MTPZ USB protocol.
        Mtpz = "mtpz",
    }
}

open_enum! {
    /// How fast a device's connection is.
    pub enum DeviceSpeed {
        /// USB 1.
        Full = "full",
        /// USB 2.
        High = "high",
        /// USB 3 or later.
        Super = "super",
    }
}

open_enum! {
    /// Why a device that is there cannot be reached.
    pub enum DeviceProblemReason {
        /// A folder whose place on its server is not known: `devices.addFolder`
        /// is given it again.
        RootUnbound = "root_unbound",
        /// Its USB device is bound to a driver Ritornel cannot speak to.
        UnsupportedDriver = "unsupported_driver",
    }
}

/// What keeps a device that is there from being reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceProblem {
    /// Why.
    pub reason: DeviceProblemReason,
}

/// Whether a device is here, and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceConnection {
    /// Whether it is attached to a server that can be reached.
    pub attached: bool,
    /// The server it is on, or was last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_server_id: Option<ServerId>,
    /// Since when it has been attached, or away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_at_ms: Option<i64>,
    /// When it was ejected, where that is how it went away. Left out while
    /// attached, and when it disconnected without being ejected. Persists
    /// across hub restarts until the device is attached again; `sinceAtMs` may
    /// be absent or later after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ejected_at_ms: Option<i64>,
    /// How it is connected, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<DeviceMode>,
    /// How fast its connection is, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<DeviceSpeed>,
    /// What keeps it from being reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<DeviceProblem>,
}

/// What Ritornel is doing with a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceActivity {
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
pub enum DeviceAttentionLevel {
    /// Nothing.
    None,
    /// It waits for a person.
    NeedsYou,
    /// Something went wrong.
    Failed,
}

open_enum! {
    /// Why a device asks for attention, or why a plan is not ready yet.
    pub enum DeviceAttentionCode {
        /// What is wanted does not fit, and the device asks before cutting.
        DoesNotFit = "does_not_fit",
        /// One or more conflicts wait for a choice.
        Conflict = "conflict",
        /// More managed files would change than an unattended sync carries out.
        ManyChanges = "many_changes",
        /// Existing unmanaged files on the device are blocking wanted tracks at
        /// matching paths.
        PathsBlocked = "paths_blocked",
        /// The library's record is behind the device's marker.
        RecordBehind = "record_behind",
        /// The device's marker is gone or names another storage epoch.
        StorageChanged = "storage_changed",
        /// The storage carries another device's marker.
        AnotherDevices = "another_devices",
        /// The device is attached with work waiting and `onConnect` is `ask`.
        AskToSync = "ask_to_sync",
        /// The device has been away past `remindAfterDays`.
        Connect = "connect",
        /// A folder target's path is not bound on this server.
        RootUnbound = "root_unbound",
        /// The device's USB interface is bound to a system driver Ritornel cannot speak to.
        UnsupportedDriver = "unsupported_driver",
        /// The library's ReplayGain tags are still being read; needs nothing from
        /// the user (`level: "none"`).
        ReplayGainUnread = "replay_gain_unread",
        /// The device's play log is too large to read safely.
        LogTooLong = "log_too_long",
        /// The last sync run failed.
        SyncFailed = "sync_failed",
        /// Some files failed in the last sync run.
        SyncFailedInPart = "sync_failed_in_part",
        /// The last sync run was cut off before finishing.
        SyncCutOff = "sync_cut_off",
        /// Reading the device failed.
        ReadFailed = "read_failed",
        /// A rule's query is invalid or unsupported.
        BadRule = "bad_rule",
        /// Play logging is turned off on the device while `readPlays` is enabled.
        LoggingOff = "logging_off",
    }
}

/// One reason a device asks for attention (or explains why it is waiting).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceAttentionReason {
    /// Why.
    pub reason: DeviceAttentionCode,
    /// How much this reason matters on its own (`none` for informational wait
    /// states such as `replay_gain_unread`).
    pub level: DeviceAttentionLevel,
    /// When it began, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub since_at_ms: Option<i64>,
}

/// What a device asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceAttention {
    /// How much it matters (the worst `level` across `reasons`, or `none`).
    pub level: DeviceAttentionLevel,
    /// Why.
    pub reasons: Vec<DeviceAttentionReason>,
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceOutcome {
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
pub struct DeviceLastSync {
    /// When it ended, in Unix milliseconds.
    pub at_ms: i64,
    /// How.
    pub outcome: DeviceOutcome,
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
#[cfg_attr(test, ts(optional_fields))]
pub struct Device {
    /// The device.
    pub device_id: DeviceId,
    /// What sort it is.
    pub kind: DeviceKind,
    /// The software it is synced through.
    pub family: DeviceFamily,
    /// Its name.
    pub name: String,
    /// Its picture.
    pub icon: DeviceIcon,
    /// Whether it is Ritornel's yet.
    pub setup: DeviceSetup,
    /// Whether it is here.
    pub connection: DeviceConnection,
    /// What Ritornel is doing with it.
    pub activity: DeviceActivity,
    /// Whether it asks for anything.
    pub attention: DeviceAttention,
    /// What a sync would copy to it, where a plan says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_copy_bytes: Option<u64>,
    /// What a sync would do, where a plan says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<DeviceCounts>,
    /// Its last run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<DeviceLastSync>,
    /// When its plays must be read by to be sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_by_at_ms: Option<i64>,
    /// Moves with anything said of the device, a run's progress included.
    pub device_revision: u64,
}

/// The result of `devices.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceList {
    /// Every device that is not forgotten.
    pub devices: Vec<Device>,
}

/// The params of a call about one device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceParams {
    /// The device.
    pub device_id: DeviceId,
}

// ------------------------------------------------------------ devices.get

/// What is known of a device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceFacts {
    /// Its model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Its firmware.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    /// Its filesystem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<String>,
    /// Its size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_bytes: Option<u64>,
    /// How many tracks of Ritornel's are on it.
    pub tracks: u64,
    /// How many albums those are of.
    pub albums: u64,
    /// Where a folder is on its own server: said by that server alone, to a
    /// session that holds `folders:manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The folder Ritornel writes in, under the storage root.
    pub music_root: String,
}

/// What a device can do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceCapabilities {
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
pub enum DeviceLogging {
    /// It does.
    On,
    /// It does not: what is played now is lost.
    Off,
    /// It does not say.
    Unknown,
}

/// A device's clock and its host's, read at the same moment.
///
/// `hostAtMs` is Unix milliseconds (UTC). `deviceAtMs` is the raw reading as
/// the device showed it, its face value encoded as though it were Unix
/// milliseconds; the hub interprets it using the device's stored `logClock`
/// (and the listener's or host's time zone when `"local"`). Clients should read
/// `skewMs` rather than subtracting `deviceAtMs - hostAtMs`, because under
/// `"local"` the raw difference includes the time zone offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceClock {
    /// The device's raw reading, its face value encoded as though UTC
    /// milliseconds.
    pub device_at_ms: i64,
    /// Its host's clock in Unix milliseconds (UTC).
    pub host_at_ms: i64,
    /// Signed skew (the interpreted `deviceAtMs` - `hostAtMs`): positive when the
    /// device's clock is ahead of the host's, negative when behind. Omitted
    /// when `logClock` is `"local"` and no time zone is known to interpret it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub skew_ms: Option<i64>,
}

open_enum! {
    /// An informational note a device or its hub reported during a probe.
    pub enum DeviceProbeNote {
        /// The player's tag database updates manually, so newly synced files need a
        /// database refresh on the device.
        DatabaseManual = "database_manual",
        /// OS sidecar files (such as AppleDouble `._*`) are present in the music
        /// folder.
        SidecarsPresent = "sidecars_present",
    }
}

/// What a device said of itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceProbe {
    /// When it was read.
    pub read_at_ms: i64,
    /// Whether it logs what it plays.
    pub logging: DeviceLogging,
    /// Its clock, where it shows one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub clock: Option<DeviceClock>,
    /// Anything else to know.
    pub notes: Vec<DeviceProbeNote>,
}

/// Whether what is said was measured now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceBasis {
    /// Measured on the device that is attached.
    Live,
    /// As the device was when last seen.
    LastSeen,
}

/// What a device's bytes are, at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceSpace {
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
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceRoom {
    /// Its size.
    pub capacity_bytes: u64,
    /// The most an always-present folder may hold, where it is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<u64>,
    /// What is kept free.
    pub reserve_bytes: u64,
    /// What its bytes are now.
    pub now: DeviceSpace,
    /// What they are after the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<DeviceSpace>,
    /// How far the plan is from fitting, when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over_bytes: Option<u64>,
    /// Whether it was measured now.
    pub basis: DeviceBasis,
}

/// What is done with a lossless master above 16 bits or 44.1 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceHiRes {
    /// Sent as it is.
    AsIs,
    /// Brought down to 16 bits and 44.1 kHz.
    Cd,
}

/// Lossy output codec and its encoder options for a synced device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeviceLossyTarget {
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

/// What is done with a lossless master. Lossy masters are always sent as they
/// are and never encoded again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeviceFormat {
    /// Lossless audio (FLAC; other lossless masters are encoded to FLAC).
    Lossless {
        /// What is done with a lossless master above 16 bits or 44.1 kHz.
        #[serde(rename = "hiRes")]
        hi_res: DeviceHiRes,
    },
    /// Encoded to a lossy format at these settings.
    Encode {
        /// The encoder's settings.
        target: DeviceLossyTarget,
    },
}

/// What a folder is for, which sets what it starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DevicePurpose {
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
pub enum DeviceWhenFull {
    /// A person is asked to agree to the cut.
    Ask,
    /// What fits is synced.
    Fill,
}

/// What happens when a removable device is attached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceOnConnect {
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
pub enum DeviceOnLibraryChange {
    /// Nothing.
    Nothing,
    /// It is synced.
    Sync,
}

/// Which clock a device writes its play log in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceLogClock {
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
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceSettings {
    /// Its format, kept whole when it is one a newer server names that this
    /// side cannot read.
    pub format: OpenValue<DeviceFormat>,
    /// What a folder is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_purpose: Option<DevicePurpose>,
    /// The longest side of the cover sent with each track, in its file or
    /// beside it as the device takes covers. Omitted when no cover is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_px: Option<u32>,
    /// Whether an MP3 also ends in an ID3v1 tag.
    pub id3v1: bool,
    /// What is kept free. Omitted when the larger of 1% and 256 MB is kept
    /// free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_bytes: Option<u64>,
    /// The most an always-present folder may hold. Omitted when it has no
    /// cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<u64>,
    /// What happens when what is wanted does not fit.
    pub when_full: DeviceWhenFull,
    /// What happens when a removable device is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_connect: Option<DeviceOnConnect>,
    /// What happens to an always-present folder when the library changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_library_change: Option<DeviceOnLibraryChange>,
    /// Whether its plays are read.
    pub read_plays: bool,
    /// Whether the plays read are scrobbled.
    pub scrobble_plays: bool,
    /// Which clock its play log is written in. Omitted for devices that keep no
    /// play log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_clock: Option<DeviceLogClock>,
    /// After how many days away it is asked for. Omitted when it is never
    /// asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remind_after_days: Option<u32>,
}

/// What a rule does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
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
pub enum DeviceUnit {
    /// Whole albums.
    Albums,
    /// Tracks.
    Tracks,
}

/// One rule of what a device holds, as it is set.
// `L` and `K` are its list kind's and sort keys' words: closed in params, and
// open where only a server writes them, as in `SyncRule`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[cfg_attr(test, schemars(rename = "SyncRuleSpec"))]
#[serde(rename_all = "camelCase")]
pub struct SyncRuleSpec<L = ListKind, K = SortKey> {
    /// The rule. A new one's is made by the client.
    pub sync_rule_id: SyncRuleId,
    /// What it does.
    pub role: DeviceRole,
    /// What its query is over: albums or tracks.
    pub list: L,
    /// What it names, in order: a query as catalog list calls take one.
    pub query: Query<K>,
    /// What it is cut by.
    pub unit: DeviceUnit,
    /// How many rows of the query it takes, from the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub limit: Option<u32>,
}

/// How many albums and tracks, and their bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceAmount {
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
#[cfg_attr(test, schemars(rename = "SyncRule"))]
// Only a server writes it, so TypeScript reads its words open: a list kind
// or sort key a newer server adds.
#[cfg_attr(
    test,
    ts(concrete(L = crate::open::Open<ListKind>, K = crate::open::Open<SortKey>))
)]
#[serde(rename_all = "camelCase")]
pub struct SyncRule<L = ListKind, K = SortKey> {
    /// The rule as it is set.
    #[serde(flatten)]
    pub spec: SyncRuleSpec<L, K>,
    /// What it comes to.
    #[serde(flatten)]
    pub amount: DeviceAmount,
    /// What of it does not fit.
    pub cut: DeviceAmount,
}

/// The figures of a plan.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceFigures {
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
pub struct DeviceCount {
    /// Tracks.
    pub tracks: u64,
    /// Bytes.
    pub bytes: u64,
}

/// What a plan replaces, by why.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceReplaceCounts {
    /// The tags changed.
    pub tags: DeviceCount,
    /// The picture changed.
    pub cover: DeviceCount,
    /// The audio changed.
    pub audio: DeviceCount,
    /// The format changed.
    pub format: DeviceCount,
}

/// What a plan does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceCounts {
    /// What it adds.
    pub add: DeviceCount,
    /// What it replaces.
    pub replace: DeviceReplaceCounts,
    /// What it retags in place without copying audio.
    pub retag: DeviceCount,
    /// What it removes.
    pub remove: DeviceCount,
    /// What waits for a choice.
    pub conflict: DeviceCount,
    /// What cannot be done.
    pub blocked: DeviceCount,
}

/// What a plan does for one rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceByRule {
    /// The rule.
    pub sync_rule_id: SyncRuleId,
    /// What of it is copied.
    pub copy: DeviceAmount,
    /// What of it does not fit.
    pub cut: DeviceAmount,
}

/// What the next sync would do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncPlan {
    /// Moves only when what the plan is worked out from does: the library,
    /// the settings, the inventory.
    pub plan_revision: u64,
    /// Whether it is from an inventory taken now.
    pub basis: DeviceBasis,
    /// Its figures.
    pub figures: DeviceFigures,
    /// Its figures with replaces for tags or a picture alone left out.
    pub figures_skipping_retags: DeviceFigures,
    /// What all rules want together before any space cut and after `exclude`
    /// rules, each album and track counted once.
    pub wanted: DeviceAmount,
    /// Whether all of it fits.
    pub fits: bool,
    /// What does not.
    pub cut: DeviceAmount,
    /// What it does.
    pub counts: DeviceCounts,
    /// How many tracks have yet to be encoded.
    pub encodes_needed: u64,
    /// How many that are to be sent are encoded already.
    pub encodes_cached: u64,
    /// What it does for each rule.
    pub by_rule: Vec<DeviceByRule>,
}

/// What starting `devices.sync` allows and requires right now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceStart {
    /// Whether `devices.sync` may be called for the current plan now.
    pub can_sync: bool,
    /// Whether `devices.sync` requires `beginAgain: true` (a new device, or
    /// one whose marker is missing, foreign, or ahead of the library).
    pub requires_begin_again: bool,
    /// Whether `devices.sync` requires `acceptCut: true` because what is
    /// wanted does not fit and `whenFull` is `ask`.
    pub requires_accept_cut: bool,
}

open_enum! {
    /// One step of a run.
    pub enum SyncStepName {
        /// Read what is on it and its plays.
        Read = "read",
        /// Work out what to do.
        Plan = "plan",
        /// Start a new storage epoch on the device.
        BeginAgain = "begin_again",
        /// Remove, replace and add.
        Copy = "copy",
        /// Make sure of what was written.
        Finish = "finish",
    }
}

/// Where a step of a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncStepState {
    /// It is to come.
    ToCome,
    /// It is under way.
    Running,
    /// It is done.
    Done,
}

/// A step of a run, and where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncStep {
    /// The step.
    pub step: SyncStepName,
    /// Where it is.
    pub state: SyncStepState,
}

/// Whether a run goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncRunState {
    /// It goes on.
    Running,
    /// It has been told to stop.
    Stopping,
    /// It has ended.
    Ended,
}

open_enum! {
    /// Why a run failed, was cut off, or did not start.
    pub enum SyncRunErrorCode {
        /// The device detached or the server stopped before the run ended.
        CutOff = "cut_off",
        /// The preview revision changed before the run froze.
        PlanStale = "plan_stale",
        /// A play log on the device exceeded the size limit.
        LogTooLong = "log_too_long",
        /// The storage state required or disagreed with `beginAgain`.
        BeginAgain = "begin_again",
        /// What is wanted does not fit and `acceptCut` was not set.
        DoesNotFit = "does_not_fit",
        /// A sync rule query is invalid.
        BadRule = "bad_rule",
        /// Volume levels are still being scanned for tracks in the plan.
        ReplayGainUnread = "replay_gain_unread",
        /// The device has no inventory yet.
        NeverRead = "never_read",
        /// The device was forgotten before the run began.
        Forgotten = "forgotten",
        /// Reading the device failed.
        ReadFailed = "read_failed",
        /// The device transport or driver returned an error.
        Device = "device",
        /// The device session rejected the write authority.
        NotAuthorized = "not_authorized",
        /// Repeated write failures stopped the run.
        WriteFailed = "write_failed",
        /// An internal library or storage error stopped the run.
        Engine = "engine",
    }
}

/// Why a run failed, was cut off, or did not start, with optional detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncRunError {
    /// Machine-readable reason.
    pub code: SyncRunErrorCode,
    /// Extra context, shown only to sessions holding `folders:manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
}

/// A run of a device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct SyncRun {
    /// The run.
    pub sync_run_id: SyncRunId,
    /// Its job, which `jobs.cancel` stops.
    pub job_id: JobId,
    /// Whether it goes on.
    pub state: SyncRunState,
    /// Its steps, in order.
    pub steps: Vec<SyncStep>,
    /// How it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<DeviceOutcome>,
    /// Why it failed, was cut off, or did not start, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<SyncRunError>,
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
    pub rate_bytes_per_sec: Option<u64>,
    /// How long is left, once that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta_ms: Option<u64>,
    /// The rows being worked on.
    pub working: Vec<DeviceTrackRow>,
}

open_enum! {
    /// Why a play read from a device is not sent.
    pub enum DeviceNotSent {
        /// It is older than a service takes.
        TooOld = "too_old",
        /// It has no time that can be trusted.
        Undated = "undated",
        /// The device's clock was checked when it was read and did not agree.
        ClockWrong = "clock_wrong",
        /// Scrobbling is off.
        ScrobblingOff = "scrobbling_off",
        /// It matched no track.
        Unmatched = "unmatched",
    }
}

/// What became of sending a play read from a device.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeviceDelivery {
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
        why: DeviceNotSent,
    },
}

/// How many plays came to one delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceDeliveryCount {
    /// What became of them.
    pub delivery: DeviceDelivery,
    /// How many.
    pub count: u64,
}

/// The plays read from a device, counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DevicePlayCounts {
    /// When they were last read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub last_read_at_ms: Option<i64>,
    /// How many there are.
    pub count: u64,
    /// How many came to each delivery.
    pub deliveries: Vec<DeviceDeliveryCount>,
}

/// The result of `devices.get`: a device whole.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceDetail {
    /// The device as the list has it.
    #[serde(flatten)]
    pub device: Device,
    /// What is known of it.
    pub facts: DeviceFacts,
    /// What it can do.
    pub capabilities: DeviceCapabilities,
    /// What it said of itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probe: Option<DeviceProbe>,
    /// How much room it has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room: Option<DeviceRoom>,
    /// Its settings.
    pub settings: DeviceSettings,
    /// What it holds, in order, each rule this side cannot read kept whole
    /// in its place.
    pub rules: Vec<OpenValue<SyncRule>>,
    /// Moves whenever `rules` changes; pass as `expectedRulesRevision` on
    /// `devices.set` when editing the rule list.
    pub rules_revision: u64,
    /// What starting `devices.sync` allows and requires right now.
    pub start: DeviceStart,
    /// What the next sync would do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<SyncPlan>,
    /// The run under way, or the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<SyncRun>,
    /// The plays read from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plays: Option<DevicePlayCounts>,
}

impl DeviceDetail {
    /// Its rules as they are set, to send back whole with `devices.set`, or
    /// `None` when it holds one this side cannot read and so cannot send.
    pub fn rule_specs(&self) -> Option<Vec<SyncRuleSpec>> {
        let specs = self
            .rules
            .iter()
            .map(|rule| Some(rule.known()?.spec.clone()));
        specs.collect()
    }
}

// -------------------------------------------------------- devices.formats

/// The encoder a format is made with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceEncoder {
    /// Its program.
    pub family: String,
    /// Its build.
    pub version: String,
}

/// One format on offer, and what the device's rules come to in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceFormatOffer {
    /// The format, kept whole when it is one a newer server names that this
    /// side cannot read.
    pub format: OpenValue<DeviceFormat>,
    /// The encoder it needs, where it needs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoder: Option<DeviceEncoder>,
    /// What the rules come to in it.
    pub estimated_bytes: u64,
    /// Whether they fit.
    pub fits: bool,
    /// How far they are from fitting, when they do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub over_bytes: Option<u64>,
    /// How long a sync in it takes.
    pub estimated_ms: u64,
}

/// The result of `devices.formats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceFormats {
    /// Each format the hub can make and the device plays.
    pub formats: Vec<DeviceFormatOffer>,
}

// -------------------------------------------------------- devices.actions

/// What an action does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum SyncActionKind {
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

open_enum! {
    /// Why an action is there.
    pub enum SyncActionReason {
        /// A rule wants it.
        Rule = "rule",
        /// Its tags changed.
        Tags = "tags",
        /// Its picture changed.
        Cover = "cover",
        /// Its audio changed.
        Audio = "audio",
        /// The device's format changed.
        Format = "format",
        /// No rule wants it.
        NotWanted = "not_wanted",
        /// The file on the device is not the one Ritornel wrote.
        ChangedOnDevice = "changed_on_device",
        /// The library has no master to make the file again from.
        MasterGone = "master_gone",
        /// A file Ritornel did not write is in its place.
        PathTaken = "path_taken",
        /// No copy of it is there to send.
        NoMaster = "no_master",
        /// No copy of it is in a format the device plays.
        NoFormat = "no_format",
        /// Its master cannot be reached now.
        MasterUnavailable = "master_unavailable",
    }
}

/// How a file is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceHow {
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
pub enum SyncActionState {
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

open_enum! {
    /// Why an action failed or was skipped during a run.
    pub enum SyncActionErrorCode {
        /// A conflict had no choice made.
        Undecided = "undecided",
        /// The action was blocked in the plan.
        Blocked = "blocked",
        /// The run skipped tag- and cover-only retags.
        SkipRetags = "skip_retags",
        /// The device ran out of free space.
        NoSpace = "no_space",
        /// An unmanaged file already exists at the target path.
        PathTaken = "path_taken",
        /// The file on the device changed before it could be replaced or removed.
        ChangedOnDevice = "changed_on_device",
        /// The library no longer has a master for the track.
        MasterGone = "master_gone",
        /// The track's master file could not be reached.
        MasterUnavailable = "master_unavailable",
        /// The hub lacks the required encoder.
        NoEncoder = "no_encoder",
        /// The track's cover image could not be read.
        CoverUnavailable = "cover_unavailable",
        /// Preparing (encoding or packaging) the file failed.
        PrepareFailed = "prepare_failed",
        /// Reading live usage counters from the device before replacing a track failed.
        ReadFailed = "read_failed",
        /// Writing or deleting on the device failed.
        WriteFailed = "write_failed",
        /// The written file's digest did not match what was expected.
        DigestMismatch = "digest_mismatch",
        /// The run was stopped by a person.
        Stopped = "stopped",
        /// The run was cut off when the device or server went away.
        CutOff = "cut_off",
        /// The device session rejected the write authority.
        NotAuthorized = "not_authorized",
        /// The action referenced no track or file recipe.
        NoTrack = "no_track",
        /// The storage epoch ended before an in-doubt action could be settled.
        EpochEnded = "epoch_ended",
    }
}

/// How an action failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncActionError {
    /// Why.
    pub code: SyncActionErrorCode,
    /// What the server said. It names no path on a server, unless the
    /// session holds `folders:manage`.
    pub detail: String,
}

/// What is done about a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceChoice {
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
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceConflictSide {
    /// Its size.
    pub bytes: u64,
    /// Its format, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Format>,
    /// When it was last changed, where known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
}

/// A conflict, and the choice made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceConflict {
    /// The library's, where it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<DeviceConflictSide>,
    /// The device's.
    pub device: DeviceConflictSide,
    /// What the device's file is told by: a choice names it, and destroys
    /// that file and no other.
    pub signature: String,
    /// The choice made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<DeviceChoice>,
}

/// One track of `devices.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceTrackRow {
    /// The action: the same for as long as its plan or run is.
    pub sync_action_id: SyncActionId,
    /// The group it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    /// What it does.
    pub kind: SyncActionKind,
    /// Why.
    pub reason: SyncActionReason,
    /// The rule that wants it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_rule_id: Option<SyncRuleId>,
    /// The title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// The master's format.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<Format>,
    /// The format sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Format>,
    /// How its file is made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub how: Option<DeviceHow>,
    /// Its bytes.
    pub bytes: u64,
    /// Where it is.
    pub state: SyncActionState,
    /// How many of its bytes are written.
    pub bytes_done: u64,
    /// How it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<SyncActionError>,
    /// What conflicts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<DeviceConflict>,
}

/// One group of `devices.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceGroupRow {
    /// The group: the same for as long as its plan or run is.
    pub group_key: String,
    /// The group it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    /// What its actions do, where they all do the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SyncActionKind>,
    /// Why, where they are all there for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SyncActionReason>,
    /// The title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The cover for album groups, or the artist's portrait (falling back to a
    /// track's cover) for artist groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// How many tracks are in it.
    pub tracks: u64,
    /// How many the album has, for a group that is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_tracks: Option<u64>,
    /// Its bytes.
    pub bytes: u64,
    /// How many of its bytes are written.
    pub bytes_done: u64,
    /// Where it is.
    pub state: SyncActionState,
}

/// One row of `devices.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeviceRow {
    /// A group of tracks.
    Group(DeviceGroupRow),
    /// A track.
    Track(Box<DeviceTrackRow>),
}

/// What the rows of `devices.actions` and `devices.music` are grouped by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DeviceGroupBy {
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
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct SyncActionsParams {
    /// The device.
    pub device_id: DeviceId,
    /// The plan whose actions are read. One that is no longer the plan is
    /// refused as `plan_stale`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_revision: Option<u64>,
    /// The run whose actions are read. One whose rows a later run has
    /// replaced is `not_found` with the reason `actions_expired`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_run_id: Option<SyncRunId>,
    /// Only actions of this kind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SyncActionKind>,
    /// Only actions in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<SyncActionState>,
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
    pub sync_rule_id: Option<SyncRuleId>,
    /// What they are grouped by. Left out, each row is a track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<DeviceGroupBy>,
    /// The group whose rows are read. Left out, the outermost are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    /// The index of the first row.
    pub offset: u64,
    /// How many rows, at most 500.
    pub limit: u64,
}

/// The result of `devices.actions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct SyncActions {
    /// How many rows there are.
    pub total: u64,
    /// The index of the first row in `rows`.
    pub offset: u64,
    /// The rows, in order.
    pub rows: Vec<DeviceRow>,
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DevicePendingChange {
    /// What it does, where every pending action in the row does the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SyncActionKind>,
    /// Why, where every pending action in the row is for the same reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<SyncActionReason>,
    /// How many tracks have a pending action.
    pub tracks: u64,
}

/// One track of `devices.music`: a track Ritornel wrote that is on the device.
///
/// There is at most one row per canonical appearance (`trackId`). If two
/// files are of one appearance, their bytes are summed and the newest
/// `writtenAtMs` is reported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceMusicTrackRow {
    /// The canonical appearance (unique across rows of a device).
    pub track_id: TrackId,
    /// The group it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    /// The title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The album.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// The cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// The disc number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<u32>,
    /// The track number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    /// Its bytes on the device.
    pub bytes: u64,
    /// When it was last written to the device.
    pub written_at_ms: i64,
    /// What is still to be done to this track, where anything is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<DevicePendingChange>,
}

/// One group of `devices.music`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceMusicGroupRow {
    /// The group: the same for as long as what it names is.
    pub group_key: String,
    /// The group it is in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    /// The title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The cover for album groups, or the artist's portrait (falling back to a
    /// track's cover) for artist groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// How many tracks on the device are in it.
    pub tracks: u64,
    /// How many the album has, for a group that is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_tracks: Option<u64>,
    /// Its bytes on the device.
    pub bytes: u64,
    /// What is still to be done to this group, pending adds for tracks of the
    /// same group included, where anything is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<DevicePendingChange>,
}

/// One row of `devices.music`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeviceMusicRow {
    /// A group of tracks.
    Group(DeviceMusicGroupRow),
    /// A track.
    Track(Box<DeviceMusicTrackRow>),
}

/// The params of `devices.music`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DeviceMusicParams {
    /// The device.
    pub device_id: DeviceId,
    /// What the rows are grouped by. Left out, each row is a track. With
    /// `rule`, each track is placed in the first current rule that claims
    /// it, or in a group of its own when no current rule does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<DeviceGroupBy>,
    /// The group whose track rows are read. Left out, the outermost rows are.
    /// Expanding a group always returns its tracks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_key: Option<String>,
    /// The index of the first row.
    pub offset: u64,
    /// How many rows, at most 500.
    pub limit: u64,
}

/// The result of `devices.music`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceMusic {
    /// The device's revision when this page was read. A mismatch with another
    /// page or `devices.get` means state moved; re-read on the next `music`
    /// event rather than retrying in a loop until equal.
    pub device_revision: u64,
    /// How many rows there are.
    pub total: u64,
    /// The index of the first row in `rows`.
    pub offset: u64,
    /// The rows, in order.
    pub rows: Vec<DeviceMusicRow>,
}

// -------------------------------------- devices.unmanaged, devices.plays

/// The params of `devices.unmanaged` and `devices.plays`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DevicePageParams {
    /// The device.
    pub device_id: DeviceId,
    /// The index of the first row.
    pub offset: u64,
    /// How many rows, at most 500.
    pub limit: u64,
}

/// A file on a device that Ritornel did not write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceUnmanagedFile {
    /// Its path under the storage root.
    pub path: String,
    /// Its size.
    pub bytes: u64,
    /// When it was last changed, as the device says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub modified_at_ms: Option<i64>,
}

/// The result of `devices.unmanaged`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceUnmanaged {
    /// How many files there are.
    pub total: u64,
    /// The index of the first in `files`.
    pub offset: u64,
    /// The files, by path.
    pub files: Vec<DeviceUnmanagedFile>,
}

/// A play read from a device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DevicePlay {
    /// The track, where it matched one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_id: Option<TrackId>,
    /// The track's title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The track's artist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    /// The path the device logged, where it matched no track.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    /// When it began, worked out from its end, where that can be trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<i64>,
    /// Earliest instant the play could have happened, where it is undated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before_at_ms: Option<i64>,
    /// Latest instant the play could have happened, where it is undated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_after_at_ms: Option<i64>,
    /// What became of sending it.
    pub delivery: DeviceDelivery,
}

/// The result of `devices.plays`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DevicePlays {
    /// How many plays there are.
    pub total: u64,
    /// The index of the first in `plays`.
    pub offset: u64,
    /// The plays, newest first.
    pub plays: Vec<DevicePlay>,
}

// --------------------------------------------------------------- commands

/// The params of `devices.set`: what to change, each left out to keep it as
/// it is. At least one is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct SetDeviceParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The device.
    pub device_id: DeviceId,
    /// Its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Its picture, or `null` for the default.
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub icon_key: Patch<String>,
    /// Whether it is not wanted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored: Option<bool>,
    /// What it holds: the whole list, in order.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_rules_opt"
    )]
    pub rules: Option<Vec<SyncRuleSpec>>,
    /// Optimistic concurrency guard for `rules`: if given and `rules` is also
    /// given, the server refuses with `conflict` (`details.currentRevision`)
    /// when the device's `rulesRevision` moved since the client read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_rules_revision: Option<u64>,
    /// Its format.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_format_opt"
    )]
    pub format: Option<DeviceFormat>,
    /// What a folder is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_purpose: Option<DevicePurpose>,
    /// The longest side of an embedded picture, or `null` for none.
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub cover_px: Patch<u32>,
    /// Whether an MP3 also ends in an ID3v1 tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id3v1: Option<bool>,
    /// What is kept free, or `null` for the larger of 1% and 256 MB.
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub reserve_bytes: Patch<u64>,
    /// The most an always-present folder may hold, or `null` for no cap.
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub limit_bytes: Patch<u64>,
    /// What happens when what is wanted does not fit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when_full: Option<DeviceWhenFull>,
    /// What happens when it is attached. Removable devices only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_connect: Option<DeviceOnConnect>,
    /// What happens when the library changes. Always-present folders only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_library_change: Option<DeviceOnLibraryChange>,
    /// Whether its plays are read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_plays: Option<bool>,
    /// Whether the plays read are scrobbled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrobble_plays: Option<bool>,
    /// Which clock its play log is written in. Logging devices only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_clock: Option<DeviceLogClock>,
    /// After how many days away it is asked for, or `null` for never.
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub remind_after_days: Patch<u32>,
}

/// The params of `devices.addFolder`. The folder is on the server called.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AddDeviceFolderParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The folder's absolute path.
    pub path: String,
    /// What to call it.
    pub name: String,
    /// What it is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub purpose: Option<DevicePurpose>,
}

/// The result of a command that changes a device: the receipt, and the
/// device as it then is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DeviceUpdated {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The device.
    pub device: Device,
}

/// A choice on one conflict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceResolution {
    /// The conflict.
    pub sync_action_id: SyncActionId,
    /// The device's file as it was shown.
    pub signature: String,
    /// The choice.
    pub choice: DeviceChoice,
}

/// The params of `devices.resolve`. Either `choices` names conflicts or
/// `all` covers every one of the plan, each at the signature it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResolveDeviceParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The device.
    pub device_id: DeviceId,
    /// The plan the conflicts are of. One that is no longer the plan is
    /// refused as `plan_stale`.
    pub plan_revision: u64,
    /// The choices.
    #[serde(default)]
    #[cfg_attr(test, ts(optional, as = "Option<Vec<DeviceResolution>>"))]
    pub choices: Vec<DeviceResolution>,
    /// One choice for every conflict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub all: Option<DeviceChoice>,
}

/// The params of `devices.sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceSyncParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The device.
    pub device_id: DeviceId,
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
pub struct DeviceStarted {
    /// The receipt.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The run.
    pub sync_run_id: SyncRunId,
    /// Its job.
    pub job: Job,
}

/// The params of `devices.eject` and `devices.forget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeviceCommandParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
    /// The device.
    pub device_id: DeviceId,
}

// ------------------------------------------------------------------ event

open_enum! {
    /// What of a device changed.
    #[derive(PartialOrd, Ord)]
    pub enum DeviceChange {
        /// What it is doing, or whether it is here.
        State = "state",
        /// Its settings.
        Settings = "settings",
        /// What the next sync would do.
        Plan = "plan",
        /// The rows of `devices.actions`.
        Actions = "actions",
        /// The rows of `devices.music`, or what is pending on them.
        Music = "music",
        /// The plays read from it.
        Plays = "plays",
    }
}

/// What an event on the `devices` topic carries: at most four a second for
/// one device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DevicesEvent {
    /// The device.
    pub device_id: DeviceId,
    /// Its revision after the change.
    pub device_revision: u64,
    /// What changed, each once.
    pub changed: Vec<DeviceChange>,
    /// The run under way, whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub run: Option<SyncRun>,
}

/// `devices.set` reads its format strictly; a stored one is read as
/// [`DeviceFormat`] reads itself.
fn strict_format_opt<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<DeviceFormat>, D::Error> {
    use crate::list::check_tagged;
    crate::list::strict_opt_with(d, |format| {
        let lossless = ("lossless", &["type", "hiRes"][..]);
        check_tagged(format, "type", &[lossless, ("encode", &["type", "target"])])?;
        let Some(target) = format.get("target") else {
            return Ok(());
        };
        let opus = ("opus", &["type", "bitrateKbps", "complexity", "vbr"][..]);
        check_tagged(target, "type", &[("mp3", &["type", "mode"]), opus])?;
        let Some(mode) = target.get("mode") else {
            return Ok(());
        };
        let cbr = ("cbr", &["type", "bitrateKbps"][..]);
        check_tagged(mode, "type", &[("v0", &["type"]), ("v2", &["type"]), cbr])
    })
}

fn strict_rules_opt<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<SyncRuleSpec>>, D::Error> {
    crate::list::strict_opt_with(deserializer, |val| {
        let Some(list) = val.as_array() else {
            return Err(serde::de::Error::custom("expected an array"));
        };
        for item in list {
            crate::list::check_fields(
                item,
                &["syncRuleId", "role", "list", "query", "unit", "limit"],
            )?;
            crate::open::check_known::<ListKind, _>(item.get("list"))?;
            if let Some(q) = item.get("query") {
                crate::list::check_strict_query(q)?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Id;

    #[test]
    fn a_setting_cleared_is_told_from_one_left_out() {
        let (key, device) = (
            "command_0190d5a41c2b70008000000000000001",
            "device_0190d5a41c2b70008000000000000001",
        );
        let read = |more: serde_json::Value| -> SetDeviceParams {
            let mut wire = json!({ "commandId": key, "deviceId": device });
            wire.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            let params: SetDeviceParams = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(serde_json::to_value(&params).unwrap(), wire);
            params
        };
        assert_eq!(read(json!({})).cover_px, Patch::Omit);
        assert_eq!(read(json!({ "coverPx": null })).cover_px, Patch::Clear);
        assert_eq!(read(json!({ "coverPx": 300 })).cover_px, Patch::Set(300));
        assert_eq!(read(json!({ "iconKey": null })).icon_key, Patch::Clear);
        assert_eq!(read(json!({})).log_clock, None);
        assert_eq!(
            read(json!({ "logClock": "utc" })).log_clock,
            Some(DeviceLogClock::Utc)
        );
        assert_eq!(
            read(json!({ "logClock": "local" })).log_clock,
            Some(DeviceLogClock::Local)
        );
    }

    #[test]
    fn a_command_is_read_with_everything_it_may_leave_out_left_out() {
        let (key, device) = (
            "command_0190d5a41c2b70008000000000000001",
            "device_0190d5a41c2b70008000000000000001",
        );
        let sync: DeviceSyncParams = serde_json::from_value(json!({
            "commandId": key, "deviceId": device, "planRevision": 3,
        }))
        .unwrap();
        assert!(!sync.begin_again && !sync.accept_cut && !sync.skip_retags);
        let all: ResolveDeviceParams = serde_json::from_value(json!({
            "commandId": key, "deviceId": device, "planRevision": 3, "all": "skip",
        }))
        .unwrap();
        assert_eq!((all.choices.len(), all.all), (0, Some(DeviceChoice::Skip)));
    }

    #[test]
    fn a_format_is_encoder_settings_and_never_a_profiles_name() {
        let encoded: DeviceFormat = serde_json::from_value(json!({
            "type": "encode",
            "target": { "type": "mp3", "mode": { "type": "v0" } },
        }))
        .unwrap();
        assert_eq!(
            encoded,
            DeviceFormat::Encode {
                target: DeviceLossyTarget::Mp3 { mode: Mp3::V0 }
            }
        );
        let lossless: DeviceFormat = serde_json::from_value(json!({
            "type": "lossless",
            "hiRes": "cd",
        }))
        .unwrap();
        assert_eq!(
            lossless,
            DeviceFormat::Lossless {
                hi_res: DeviceHiRes::Cd
            }
        );
        let delivery = DeviceDelivery::NotSent {
            why: DeviceNotSent::ClockWrong,
        };
        assert_eq!(
            serde_json::to_value(delivery).unwrap(),
            json!({ "type": "not_sent", "why": "clock_wrong" })
        );
    }

    #[test]
    fn log_clock_and_clock_skew_round_trip() {
        let format = DeviceFormat::Encode {
            target: DeviceLossyTarget::Mp3 { mode: Mp3::V0 },
        };
        let mut settings = DeviceSettings {
            format: format.into(),
            folder_purpose: None,
            cover_px: Some(500),
            id3v1: false,
            reserve_bytes: None,
            limit_bytes: None,
            when_full: DeviceWhenFull::Ask,
            on_connect: Some(DeviceOnConnect::Ask),
            on_library_change: None,
            read_plays: true,
            scrobble_plays: false,
            log_clock: None,
            remind_after_days: None,
        };
        let without_clock = serde_json::to_value(&settings).unwrap();
        assert!(without_clock.get("logClock").is_none());
        assert_eq!(
            serde_json::from_value::<DeviceSettings>(without_clock).unwrap(),
            settings
        );
        for (basis, wire) in [
            (DeviceLogClock::Local, "local"),
            (DeviceLogClock::Utc, "utc"),
        ] {
            settings.log_clock = Some(basis);
            let encoded = serde_json::to_value(&settings).unwrap();
            assert_eq!(encoded["logClock"], json!(wire));
            assert_eq!(
                serde_json::from_value::<DeviceSettings>(encoded).unwrap(),
                settings
            );
        }

        let unresolved = DeviceClock {
            device_at_ms: 1_700_000_000_000,
            host_at_ms: 1_700_018_000_000,
            skew_ms: None,
        };
        let unresolved_wire = serde_json::to_value(unresolved).unwrap();
        assert!(unresolved_wire.get("skewMs").is_none());
        assert_eq!(
            serde_json::from_value::<DeviceClock>(unresolved_wire).unwrap(),
            unresolved
        );
        let resolved = DeviceClock {
            skew_ms: Some(-3_000),
            ..unresolved
        };
        let resolved_wire = serde_json::to_value(resolved).unwrap();
        assert_eq!(resolved_wire["skewMs"], json!(-3_000));
        assert_eq!(
            serde_json::from_value::<DeviceClock>(resolved_wire).unwrap(),
            resolved
        );
    }

    #[test]
    fn devices_music_and_v11_fields_round_trip() {
        let key = "0190d5a4-1c2b-7000-8000-000000000001";
        let id: Id = key.parse().unwrap();

        let ejected_wire = json!({ "attached": false, "ejectedAtMs": 1_700_000_000_000_i64 });
        let connection: DeviceConnection = serde_json::from_value(ejected_wire.clone()).unwrap();
        assert_eq!(connection.ejected_at_ms, Some(1_700_000_000_000));
        assert_eq!(serde_json::to_value(&connection).unwrap(), ejected_wire);

        let attached_wire = json!({ "attached": true });
        let attached: DeviceConnection = serde_json::from_value(attached_wire.clone()).unwrap();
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
        let last: DeviceLastSync = serde_json::from_value(last_wire.clone()).unwrap();
        assert_eq!(last.actions_failed, 2);
        assert_eq!(last.bytes_total, 60_000_000);
        assert_eq!(serde_json::to_value(last).unwrap(), last_wire);

        let room = DeviceRoom {
            capacity_bytes: 1_000,
            limit_bytes: None,
            reserve_bytes: 100,
            now: DeviceSpace {
                managed_bytes: 200,
                unmanaged_bytes: 50,
                free_bytes: 750,
            },
            after: Some(DeviceSpace {
                managed_bytes: 400,
                unmanaged_bytes: 50,
                free_bytes: 550,
            }),
            over_bytes: None,
            basis: DeviceBasis::Live,
        };
        let room_wire = serde_json::to_value(room).unwrap();
        assert_eq!(room_wire["now"]["managedBytes"], json!(200));
        assert_eq!(room_wire["after"]["freeBytes"], json!(550));
        assert_eq!(
            serde_json::from_value::<DeviceRoom>(room_wire).unwrap(),
            room
        );

        let actions_default: SyncActionsParams = serde_json::from_value(json!({
            "deviceId": "device_0190d5a41c2b70008000000000000001",
            "syncRunId": "syncrun_0190d5a41c2b70008000000000000001",
            "offset": 0,
            "limit": 100,
        }))
        .unwrap();
        assert!(!actions_default.exclude_done);

        let actions_wire = json!({
            "deviceId": "device_0190d5a41c2b70008000000000000001",
            "syncRunId": "syncrun_0190d5a41c2b70008000000000000001",
            "excludeDone": true,
            "offset": 0,
            "limit": 100,
        });
        let actions: SyncActionsParams = serde_json::from_value(actions_wire.clone()).unwrap();
        assert!(actions.exclude_done);
        assert_eq!(serde_json::to_value(&actions).unwrap(), actions_wire);

        let music_params_wire = json!({
            "deviceId": "device_0190d5a41c2b70008000000000000001",
            "groupBy": "album",
            "offset": 0,
            "limit": 50,
        });
        let music_params: DeviceMusicParams =
            serde_json::from_value(music_params_wire.clone()).unwrap();
        assert_eq!(music_params.group_by, Some(DeviceGroupBy::Album));
        assert_eq!(
            serde_json::to_value(&music_params).unwrap(),
            music_params_wire
        );

        let page = DeviceMusic {
            device_revision: 7,
            total: 2,
            offset: 0,
            rows: vec![
                DeviceMusicRow::Group(DeviceMusicGroupRow {
                    group_key: format!("album:{key}"),
                    parent_key: None,
                    title: Some("Sample Album".to_owned()),
                    artist: Some("Sample Artist".to_owned()),
                    image_id: None,
                    tracks: 8,
                    album_tracks: Some(10),
                    bytes: 120_000_000,
                    pending: Some(DevicePendingChange {
                        kind: Some(SyncActionKind::Add),
                        reason: Some(SyncActionReason::Rule),
                        tracks: 2,
                    }),
                }),
                DeviceMusicRow::Track(Box::new(DeviceMusicTrackRow {
                    track_id: id.into(),
                    parent_key: Some(format!("album:{key}")),
                    title: Some("Sample Track".to_owned()),
                    artist: Some("Sample Artist".to_owned()),
                    album: Some("Sample Album".to_owned()),
                    image_id: None,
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
        assert_eq!(page_wire["rows"][0]["type"], json!("group"));
        assert_eq!(page_wire["rows"][0]["pending"]["kind"], json!("add"));
        assert_eq!(page_wire["rows"][0]["pending"]["reason"], json!("rule"));
        assert_eq!(page_wire["rows"][1]["type"], json!("track"));
        assert!(page_wire["rows"][1].get("pending").is_none());
        assert_eq!(
            serde_json::from_value::<DeviceMusic>(page_wire).unwrap(),
            page
        );

        let counts = DeviceCounts {
            remove: DeviceCount {
                tracks: 3,
                bytes: 24_000_000,
            },
            ..DeviceCounts::default()
        };
        let device = Device {
            device_id: id.into(),
            kind: DeviceKind::Portable,
            family: DeviceFamily::Rockbox,
            name: "Player".to_owned(),
            icon: DeviceIcon {
                key: None,
                default: "player.other".to_owned(),
            },
            setup: DeviceSetup::Ready,
            connection: DeviceConnection {
                attached: true,
                host_server_id: Some(id.into()),
                since_at_ms: Some(1_700_000_000_000),
                ejected_at_ms: None,
                mode: None,
                speed: None,
                problem: None,
            },
            activity: DeviceActivity::Idle,
            attention: DeviceAttention {
                level: DeviceAttentionLevel::NeedsYou,
                reasons: vec![DeviceAttentionReason {
                    reason: DeviceAttentionCode::PathsBlocked,
                    level: DeviceAttentionLevel::NeedsYou,
                    since_at_ms: None,
                }],
            },
            to_copy_bytes: Some(0),
            counts: Some(counts),
            last_sync: None,
            connect_by_at_ms: None,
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
            serde_json::from_value::<Device>(device_wire).unwrap(),
            device
        );
        let without_plan = Device {
            to_copy_bytes: None,
            counts: None,
            ..device
        };
        let without_wire = serde_json::to_value(&without_plan).unwrap();
        assert!(without_wire.get("toCopyBytes").is_none());
        assert!(without_wire.get("counts").is_none());
        assert_eq!(
            serde_json::from_value::<Device>(without_wire).unwrap(),
            without_plan
        );
    }

    #[test]
    fn v12_zune_and_retag_fields_round_trip() {
        let key = "0190d5a4-1c2b-7000-8000-000000000001";
        let id: Id = key.parse().unwrap();

        assert_eq!(
            serde_json::to_value(DeviceFamily::Zune).unwrap(),
            json!("zune")
        );
        assert_eq!(
            serde_json::to_value(DeviceMode::Mtpz).unwrap(),
            json!("mtpz")
        );
        assert_eq!(
            serde_json::to_value(DeviceProblemReason::UnsupportedDriver).unwrap(),
            json!("unsupported_driver")
        );
        assert_eq!(
            serde_json::to_value(DeviceAttentionCode::UnsupportedDriver).unwrap(),
            json!("unsupported_driver")
        );
        assert_eq!(
            serde_json::to_value(SyncActionErrorCode::ReadFailed).unwrap(),
            json!("read_failed")
        );
        assert_eq!(
            serde_json::to_value(SyncActionKind::Retag).unwrap(),
            json!("retag")
        );

        let caps = DeviceCapabilities {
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
            serde_json::from_value::<DeviceCapabilities>(caps_wire).unwrap(),
            caps
        );

        let counts = DeviceCounts {
            retag: DeviceCount {
                tracks: 4,
                bytes: 0,
            },
            ..DeviceCounts::default()
        };
        let counts_wire = serde_json::to_value(counts).unwrap();
        assert_eq!(counts_wire["retag"], json!({ "tracks": 4, "bytes": 0 }));
        assert_eq!(
            serde_json::from_value::<DeviceCounts>(counts_wire).unwrap(),
            counts
        );

        let play = DevicePlay {
            track_id: Some(id.into()),
            title: Some("Signal".to_owned()),
            artist: Some("North".to_owned()),
            path: None,
            image_id: None,
            at_ms: None,
            not_before_at_ms: Some(1_700_000_000_000),
            not_after_at_ms: Some(1_700_003_600_000),
            delivery: DeviceDelivery::NotSent {
                why: DeviceNotSent::Undated,
            },
        };
        let play_wire = serde_json::to_value(&play).unwrap();
        assert!(play_wire.get("atMs").is_none());
        assert_eq!(play_wire["notBeforeAtMs"], json!(1_700_000_000_000_i64));
        assert_eq!(play_wire["notAfterAtMs"], json!(1_700_003_600_000_i64));
        assert_eq!(
            serde_json::from_value::<DevicePlay>(play_wire).unwrap(),
            play
        );
    }

    fn zune_rule_wire_with_future_fields(id: Id) -> serde_json::Value {
        use crate::{AlbumRef, Filter, Predicate};
        let rule_id = SyncRuleId::from(Id::from_bytes([0x41; 16]));
        let group_id = crate::ReleaseGroupId::from(Id::from_bytes([0x42; 16]));
        let mut wire = serde_json::to_value::<SyncRule>(SyncRule {
            spec: SyncRuleSpec {
                sync_rule_id: rule_id,
                role: DeviceRole::InOrder,
                list: ListKind::Albums,
                query: Query {
                    text: None,
                    filter: Some(Filter {
                        version: 1,
                        predicate: Predicate::Albums {
                            albums: vec![AlbumRef::ReleaseGroup { id: group_id }],
                        },
                    }),
                    sort: None,
                },
                unit: DeviceUnit::Tracks,
                limit: None,
            },
            amount: DeviceAmount {
                albums: 1,
                tracks: 10,
                bytes: 1000,
            },
            cut: DeviceAmount {
                albums: 0,
                tracks: 0,
                bytes: 0,
            },
        })
        .unwrap();
        let query_obj = wire["query"].as_object_mut().unwrap();
        query_obj.insert("futureQueryNote".to_owned(), json!("ok"));
        let pred_obj = query_obj["filter"]["where"].as_object_mut().unwrap();
        pred_obj.insert("futurePredNote".to_owned(), json!(true));
        pred_obj["albums"][0]
            .as_object_mut()
            .unwrap()
            .insert("futureRefNote".to_owned(), json!(1));
        let _ = id;
        wire
    }

    /// A device as `devices.get` answers, with no rules.
    fn zune_detail_wire(id: Id) -> serde_json::Value {
        serde_json::to_value(DeviceDetail {
            device: Device {
                device_id: DeviceId::from(id),
                kind: DeviceKind::Portable,
                family: DeviceFamily::Zune,
                name: "Zune".to_owned(),
                icon: DeviceIcon {
                    key: None,
                    default: "zune".to_owned(),
                },
                setup: DeviceSetup::Ready,
                connection: DeviceConnection {
                    attached: false,
                    host_server_id: None,
                    since_at_ms: None,
                    ejected_at_ms: None,
                    mode: None,
                    speed: None,
                    problem: None,
                },
                activity: DeviceActivity::Idle,
                attention: DeviceAttention {
                    level: DeviceAttentionLevel::None,
                    reasons: Vec::new(),
                },
                to_copy_bytes: None,
                counts: None,
                last_sync: None,
                connect_by_at_ms: None,
                device_revision: 5,
            },
            facts: DeviceFacts::default(),
            capabilities: DeviceCapabilities::default(),
            probe: None,
            room: None,
            settings: DeviceSettings {
                format: DeviceFormat::Lossless {
                    hi_res: DeviceHiRes::AsIs,
                }
                .into(),
                folder_purpose: None,
                cover_px: Some(300),
                id3v1: false,
                reserve_bytes: None,
                limit_bytes: None,
                when_full: DeviceWhenFull::Fill,
                on_connect: None,
                on_library_change: None,
                read_plays: false,
                scrobble_plays: false,
                log_clock: None,
                remind_after_days: None,
            },
            rules: Vec::new(),
            rules_revision: 2,
            start: DeviceStart::default(),
            plan: None,
            run: None,
            plays: None,
        })
        .unwrap()
    }

    #[test]
    fn device_detail_tolerates_additive_rule_fields() {
        let id = Id::from_bytes([0x11; 16]);
        let mut detail_wire = zune_detail_wire(id);
        detail_wire["rules"] = json!([zune_rule_wire_with_future_fields(id)]);
        let decoded = serde_json::from_value::<DeviceDetail>(detail_wire).unwrap();
        assert_eq!(decoded.rules.len(), 1);
        assert!(decoded.rules[0].known().is_some());
        assert_eq!(decoded.rule_specs().unwrap().len(), 1);
    }

    #[test]
    fn rule_specs_none_while_any_rule_is_unrecognized() {
        let id = Id::from_bytes([0x11; 16]);
        let mut detail_wire = zune_detail_wire(id);
        let readable = zune_rule_wire_with_future_fields(id);
        let mut later = readable.clone();
        later["role"] = json!("shuffle");
        detail_wire["rules"] = json!([readable, later]);
        let decoded = serde_json::from_value::<DeviceDetail>(detail_wire).unwrap();
        assert!(decoded.rules[0].known().is_some());
        assert!(
            matches!(&decoded.rules[1], OpenValue::Unrecognized(rule) if rule["role"] == "shuffle")
        );
        assert_eq!(serde_json::to_value(&decoded.rules[1]).unwrap(), later);
        assert_eq!(decoded.rule_specs(), None);
    }

    #[test]
    fn set_device_params_rejects_unknown_rule_fields() {
        let id = Id::from_bytes([0x11; 16]);
        let rule_id = SyncRuleId::from(Id::from_bytes([0x41; 16]));
        let rule_wire = zune_rule_wire_with_future_fields(id);
        let req_err = serde_json::from_value::<SetDeviceParams>(json!({
            "commandId": crate::CommandId::from(Id::from_bytes([0x43; 16])),
            "deviceId": DeviceId::from(id),
            "rules": [{
                "syncRuleId": rule_id,
                "role": "in_order",
                "list": "albums",
                "query": rule_wire["query"],
                "unit": "tracks",
            }],
        }))
        .unwrap_err();
        assert!(req_err.to_string().contains("future"), "{req_err}");
    }
}
