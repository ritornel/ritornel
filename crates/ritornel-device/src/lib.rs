//! The traits a device family implements, and what it and the core hand each
//! other through them. See "Devices" in docs/internals/plugins.md.
//!
//! A [`DeviceDriver`] is one family: it recognises a volume and opens a
//! [`DeviceSession`] on it. A session reads the device and, when it is
//! allowed to, writes to it, one verb at a time. The core does everything
//! else: which device this is, what belongs on it, what is sent and in what
//! order, and every record of it. A session keeps nothing, so nothing it
//! says can disagree with what the core recorded.
//!
//! No verb exposes how the device is reached. A file is named by an
//! [`ObjectKey`]: a path under the storage root on a mounted volume, or the
//! persistent ID a device gives an object where it has one. The same verbs
//! serve both.
//!
//! What only some devices do is a trait of its own, which a session hands
//! out where it has it: [`MountedStorage`] or [`ObjectDbStorage`] by how it
//! keeps objects, and [`PlayLogSource`] or [`PlayCounterSource`] by how it
//! reports plays.
//!
//! What a session destroys it is shown first. [`DeviceSession::put`] and
//! [`DeviceSession::delete`] take the [`Signature`] of the object that may
//! go, and a session that finds anything else there refuses with
//! [`DeviceError::Conflict`] and changes nothing. A new object is published
//! whole or not at all, and only when what arrived has the digest declared.
//! Every write carries an [`Authority`], which a session checks against the
//! inventory it took itself.
//!
//! A family reached as a mounted volume builds on [`mounted`], which holds
//! what every such family does the same way.
//!
//! A family reached over USB MTP implements [`DeviceDriver::mtp_usb_ids`],
//! [`DeviceDriver::recognises_mtp`], and [`DeviceDriver::open_mtp`].

// Tests may unwrap and index. Everything else is held to the workspace's
// lints, which CI denies.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

use std::fmt;
use std::io::{self, Read};
use std::num::NonZeroU16;
use std::path::{Component, Path, PathBuf};

mod marker;
pub mod mounted;
mod platform;

pub use marker::{BadMarker, RootMarker};

/// Bytes in the first and last part of a file that its sampled hash covers.
pub const SAMPLE_BYTES: u64 = 1 << 20;

/// A BLAKE3 digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Digest(pub [u8; 32]);

impl fmt::Debug for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// An ID the core made: a root, an inventory, a run. A family compares it
/// and never reads anything into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Token(pub [u8; 16]);

/// A path under a device's storage root, its parts separated by `/`: never
/// absolute, and with no part that leads anywhere but down.
///
/// It is what the device calls the file, and a device may call one what the
/// host cannot: [`under`](Self::under) makes it a path on the host, and is
/// the only way to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectPath(String);

impl ObjectPath {
    /// `None` when `path` is absolute, or has an empty, `.` or `..` part, a
    /// NUL, or a backslash, which Windows reads as a separator.
    pub fn new(path: impl Into<String>) -> Option<Self> {
        let path = path.into();
        let down = !path.contains(['\\', '\0'])
            && path.split('/').all(|part| !matches!(part, "" | "." | ".."));
        down.then_some(Self(path))
    }

    /// The path as the device has it.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Where it is on the host whose `root` the storage is mounted at. The
    /// path is only put together: the caller still refuses to follow a
    /// link.
    ///
    /// `None` when a part is not one plain name, and the same one, on every
    /// host. Windows reads `C:a` as a path on another drive, `a:b` as a
    /// stream of the file `a` and `NUL.mp3` as a device, and drops the dots
    /// and spaces a name ends in, so that `.. ` would lead up and `a.` be
    /// the file `a`. No name Ritornel writes is one of these.
    pub fn under(&self, root: &Path) -> Option<PathBuf> {
        let mut at = root.to_owned();
        for part in self.0.split('/') {
            let mut components = Path::new(part).components();
            let plain = matches!(components.next(), Some(Component::Normal(name)) if name == part)
                && components.next().is_none()
                && !part.contains(':')
                && !part.ends_with(['.', ' '])
                && !names_a_windows_device(part);
            if !plain {
                return None;
            }
            at.push(part);
        }
        Some(at)
    }
}

/// Whether Windows takes a file name for a device's, as it does whatever
/// follows the first dot.
pub fn names_a_windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "CONIN$" | "CONOUT$" | "PRN" | "AUX" | "NUL"
    ) {
        return true;
    }
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    // A superscript one, two or three is a digit to it too.
    port.is_some_and(|port| {
        matches!(
            port,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    })
}

impl fmt::Display for ObjectPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How a device names its objects across sessions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ObjectKeyKind {
    /// By their path under the storage root, on a mounted volume.
    #[default]
    Path,
    /// By a persistent 128-bit ID the device assigns on write.
    Persistent,
}

/// What identifies one object on a device, for as long as it is there.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjectKey {
    /// Its path, on a mounted volume.
    Path(ObjectPath),
    /// The ID a device gives an object and keeps for it.
    Persistent(u128),
}

impl ObjectKey {
    /// How this key names its object.
    pub const fn kind(&self) -> ObjectKeyKind {
        match self {
            Self::Path(_) => ObjectKeyKind::Path,
            Self::Persistent(_) => ObjectKeyKind::Persistent,
        }
    }

    /// The key as text for records. Always decoded with the target's
    /// [`ObjectKeyKind`], never by inspecting the text.
    pub fn to_storage(&self) -> String {
        match self {
            Self::Path(path) => path.as_str().to_owned(),
            Self::Persistent(id) => format!("{id:032x}"),
        }
    }

    /// Decodes stored text according to `kind`.
    pub fn from_storage(kind: ObjectKeyKind, text: &str) -> Option<Self> {
        match kind {
            ObjectKeyKind::Path => ObjectPath::new(text).map(Self::Path),
            ObjectKeyKind::Persistent => {
                if text.len() == 32
                    && text
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
                {
                    u128::from_str_radix(text, 16).ok().map(Self::Persistent)
                } else {
                    None
                }
            }
        }
    }
}

/// What a file is recognised by before it is destroyed: its length, and the
/// digest of its first and last mebibyte, or of all of it where it is no
/// longer than both. It guards against accident, not against a file altered
/// only in its middle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Signature {
    /// Its length in bytes.
    pub bytes: u64,
    /// The BLAKE3 digest of its two ends, with no byte counted twice.
    pub sampled: Digest,
}

/// What an object must be once it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Expected {
    /// Its length and the digest of its ends.
    pub signature: Signature,
    /// The BLAKE3 digest of all of it.
    pub digest: Digest,
}

/// One object as an inventory or a look at it found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// What identifies it.
    pub key: ObjectKey,
    /// Where it is, under the storage root: what its key is, on a mounted
    /// volume.
    pub path: String,
    /// Its length in bytes.
    pub bytes: u64,
    /// When it was last modified, as the device says. It is recorded and
    /// never compared: FAT keeps local time.
    pub modified_ms: Option<i64>,
}

/// A volume, as the system described it when it appeared. A family is
/// handed one that is mounted and never mounts anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// Where it is mounted.
    pub root: PathBuf,
    /// What it is known again by.
    pub identity: VolumeIdentity,
    /// The filesystem, as the system names it.
    pub filesystem: Option<String>,
    /// Whether it can be taken away.
    pub removable: bool,
    /// What its USB device said of itself, where it is on one. It is
    /// recorded and shown, and no family recognises a volume by it.
    pub usb: Option<Usb>,
}

/// What a USB device says of itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usb {
    /// The vendor's ID.
    pub vendor_id: Option<u16>,
    /// The product's.
    pub product_id: Option<u16>,
    /// The vendor's name.
    pub vendor: Option<String>,
    /// The product's.
    pub product: Option<String>,
    /// How fast it is connected, as a word, such as `high`.
    pub speed: Option<String>,
}

/// What a volume is known again by, wherever it is mounted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct VolumeIdentity {
    /// The filesystem's own serial.
    pub serial: Option<String>,
    /// Its size in bytes.
    pub bytes: Option<u64>,
    /// The partition's ID.
    pub partition: Option<String>,
}

/// What a USB MTP device says of itself at enumeration, before a session is
/// opened.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MtpEndpoint {
    /// USB vendor ID.
    pub vendor_id: u16,
    /// USB product ID.
    pub product_id: u16,
    /// USB descriptor serial number, when reported.
    pub serial: Option<String>,
    /// Host-local USB topology location used to open this exact port.
    pub location_id: u64,
    /// USB manufacturer string, when reported.
    pub vendor: Option<String>,
    /// USB product string, when reported.
    pub product: Option<String>,
    /// Negotiated USB link speed as a word, such as `"high"`.
    pub speed: Option<String>,
}

/// How an attached device is reached by its driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attachment {
    /// A mounted filesystem volume.
    Mounted(Volume),
    /// A USB MTP/PTP device endpoint.
    Mtp(MtpEndpoint),
}

/// How a device reports what was played on it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PlaySource {
    /// It does not report plays.
    #[default]
    None,
    /// It keeps a timestamped play log read via [`PlayLogSource::play_logs`].
    Log,
    /// It keeps per-object usage counters (and optional ratings) read via
    /// [`PlayCounterSource::read_usage`].
    ///
    /// `heart_rating` names the non-zero raw device rating value that
    /// represents a binary heart/love when the family maps ratings to loves
    /// (such as `8` on Zune; `0` is reserved for unrated/default written
    /// baselines), or `None` when raw ratings are archived verbatim without
    /// binary love mapping.
    Counters {
        /// Non-zero raw rating value representing a binary heart/love, if any.
        heart_rating: Option<NonZeroU16>,
    },
}

impl PlaySource {
    /// Whether this source reports per-object usage counters.
    pub const fn is_counters(self) -> bool {
        matches!(self, Self::Counters { .. })
    }
}

/// Where a device reads track tags and cover art from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum MetadataMode {
    /// From tags and cover art embedded in the audio file.
    #[default]
    Embedded,
    /// From the device's own database / album objects, updated in place via
    /// [`ObjectDbStorage::retag`] without re-uploading audio bytes.
    OutOfBand,
}

/// What a family can do and what its devices play. The core plans from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Description {
    /// The family's name, such as `folder`, `rockbox`, or `zune`.
    pub family: &'static str,
    /// The key of the picture its devices are drawn with.
    pub icon: &'static str,
    /// How its objects are named across sessions.
    pub key_kind: ObjectKeyKind,
    /// Where its devices read tags and cover art from.
    pub metadata_mode: MetadataMode,
    /// The codecs its devices play, such as `mp3`, `opus` and `flac`.
    pub plays: Vec<&'static str>,
    /// The sizes of picture it offers, by longest side in pixels.
    pub cover_px: Vec<u32>,
    /// How its devices report plays, if at all.
    pub play_source: PlaySource,
    /// The longest path under the storage root, in UTF-8 bytes.
    pub max_path_bytes: Option<usize>,
    /// How fast it writes before that is measured, in bytes a second.
    pub write_bps: u64,
}

impl Description {
    /// Whether this family reports plays (either via a log or via counters).
    pub const fn reads_plays(&self) -> bool {
        !matches!(self.play_source, PlaySource::None)
    }

    /// Whether this family keeps a timestamped play log file.
    pub const fn has_play_log(&self) -> bool {
        matches!(self.play_source, PlaySource::Log)
    }
}

/// What a probe found. The device's own words are kept whole beside what the
/// family reads in them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Probe {
    /// The model, where the device says.
    pub model: Option<String>,
    /// The firmware and its version.
    pub firmware: Option<String>,
    /// How it is connected, as a word, such as `disk_mode`.
    pub mode: Option<String>,
    /// Whether it logs what it plays.
    pub logging: Logging,
    /// Which clock this device writes its play log in, where it keeps one.
    /// Families with [`PlaySource::Log`] report `Some`.
    pub log_clock: Option<LogClock>,
    /// The device's clock, and the host's at the same moment.
    pub clock: Option<ClockPair>,
    /// Anything else a person should know, each a word, such as
    /// `database_manual`.
    pub notes: Vec<String>,
    /// What was read, verbatim: a name and its text.
    pub raw: Vec<(String, String)>,
}

/// Whether a device logs what it plays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Logging {
    /// It does.
    On,
    /// It does not: what is played now is lost.
    Off,
    /// It does not say.
    #[default]
    Unknown,
}

/// Two clocks read at the same moment.
///
/// `host_ms` is Unix milliseconds (UTC). `device_ms` is the raw reading as the
/// device showed it, its face value encoded as though it were Unix
/// milliseconds; the hub interprets it using the target's stored `log_clock`
/// (and the listener's or host's time zone when `local`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockPair {
    /// The device's raw reading, its face value encoded as though UTC
    /// milliseconds.
    pub device_ms: i64,
    /// The host's clock in Unix milliseconds (UTC).
    pub host_ms: i64,
}

/// Which clock a device writes its play log in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogClock {
    /// The player's local wall clock.
    Local,
    /// Coordinated Universal Time.
    Utc,
}

/// A device's storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Storage {
    /// Its size in bytes.
    pub total_bytes: u64,
    /// What is free.
    pub free_bytes: u64,
    /// What a file's length is rounded up to.
    pub cluster_bytes: u64,
}

/// What an inventory walks, and the ID the core gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryScope {
    /// The inventory's ID, which an [`Authority`] then names.
    pub inventory: Token,
    /// The folder walked, or `None` for the whole storage.
    pub music_root: Option<ObjectPath>,
}

/// One page of an inventory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InventoryPage {
    /// The objects found.
    pub objects: Vec<Object>,
    /// What the next page is asked for with. `None` when the walk is
    /// complete.
    pub next: Option<u64>,
}

/// One log a device keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayLog {
    /// Its name on the device.
    pub name: String,
    /// Its length in bytes now.
    pub bytes: u64,
}

/// One line of a play log, as a family reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayLine {
    /// Where the line begins, in the bytes given.
    pub offset: u64,
    /// The line verbatim, without its end.
    pub text: String,
    /// When the play ended: the device's wall clock, written as if it were
    /// Unix seconds. `None` where the line gives no number.
    pub ended_wall_s: Option<i64>,
    /// How far into the track it was then.
    pub position_ms: Option<i64>,
    /// How long the track is.
    pub length_ms: Option<i64>,
    /// The file played, under the storage root.
    pub path: String,
}

/// What became of the sidecar files beside the files a run wrote and the
/// folders made for them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sidecars {
    /// How many were deleted.
    pub removed: u64,
    /// How many are on the device still.
    pub left: u64,
}

/// What lets a write happen: the inventory the core committed, taken in this
/// session, for this root and this epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Authority {
    /// The inventory. A session refuses one it did not complete itself.
    pub inventory: Token,
    /// The root ID the device's marker names, or is about to on its first
    /// sync.
    pub root: Token,
    /// The epoch of the device's storage.
    pub epoch: u64,
    /// The bytes that must stay free.
    pub reserve_bytes: u64,
}

/// Play counter and raw rating carried forward across a replacement write.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CarryUsage {
    /// Cumulative play count to write onto the new object.
    pub play_count: u32,
    /// Raw device rating value to write onto the new object.
    pub rating: u16,
}

/// Out-of-band metadata a device stores in its own database or album objects
/// alongside a track's audio bytes. Mounted-volume drivers ignore it.
///
/// During [`ObjectDbStorage::retag`], `None` clears an optional tag field on
/// devices that support writing it, while `duration_ms: None` preserves any
/// existing duration on the device. Fields a given player does not support
/// (such as `disc` or `year` on players without those MTP properties) are
/// ignored without error.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct TrackMetadata {
    /// Track title.
    pub title: Option<String>,
    /// Track artist.
    pub artist: Option<String>,
    /// Album title.
    pub album: Option<String>,
    /// Album artist.
    pub album_artist: Option<String>,
    /// Track number within the disc.
    pub track: Option<u32>,
    /// Disc number.
    pub disc: Option<u32>,
    /// Release year.
    pub year: Option<u16>,
    /// Genre.
    pub genre: Option<String>,
    /// Track duration in milliseconds. `None` leaves an existing duration unchanged on retag.
    pub duration_ms: Option<u32>,
    /// Encoded cover JPEG bytes stored on the device's album object, or `None`
    /// when the album has no cover art.
    pub cover_jpeg: Option<Vec<u8>>,
    /// Deterministic ownership token identifying the Ritornel-managed album
    /// object this track belongs to, or `None` to leave the track unlinked.
    pub album_token: Option<Token>,
    /// Usage counters to carry forward onto a newly uploaded replacement.
    pub carry: Option<CarryUsage>,
}

impl fmt::Debug for TrackMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cover_len = self.cover_jpeg.as_ref().map(Vec::len);
        f.debug_struct("TrackMetadata")
            .field("title", &self.title)
            .field("artist", &self.artist)
            .field("album", &self.album)
            .field("album_artist", &self.album_artist)
            .field("track", &self.track)
            .field("disc", &self.disc)
            .field("year", &self.year)
            .field("genre", &self.genre)
            .field("duration_ms", &self.duration_ms)
            .field("cover_jpeg_bytes", &cover_len)
            .field("album_token", &self.album_token)
            .field("carry", &self.carry)
            .finish()
    }
}

/// Per-object play counter and raw device rating read from a device whose
/// [`Description::play_source`] is [`PlaySource::Counters`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectUsage {
    /// The object's key on the device.
    pub key: ObjectKey,
    /// Cumulative play count reported by the device.
    pub play_count: u32,
    /// Raw device-native rating value, archived verbatim; when the family sets
    /// `heart_rating` on [`PlaySource::Counters`], transitions to and from that
    /// value map to library loves.
    pub rating: u16,
}

/// A new object to publish.
pub struct Put<'a> {
    /// Where it goes on a path-keyed volume ([`ObjectKeyKind::Path`]), or a
    /// suggested file name for a device that assigns its own persistent ID
    /// ([`ObjectKeyKind::Persistent`]).
    pub path: &'a ObjectPath,
    /// What must be there once it is written.
    pub expected: Expected,
    /// The object it takes the place of. On a path-keyed volume, `None`
    /// publishes only where nothing is; on a persistent-key device, `None`
    /// creates a new object without checking for name collisions and `Some`
    /// always creates a new object with a fresh persistent key rather than
    /// reusing [`Replaces::key`].
    pub replaces: Option<Replaces<'a>>,
    /// Out-of-band track metadata and optional counter carry for devices whose
    /// [`Description::metadata_mode`] is [`MetadataMode::OutOfBand`].
    pub metadata: Option<&'a TrackMetadata>,
    /// Its bytes.
    pub reader: &'a mut dyn Read,
}

impl fmt::Debug for Put<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Put")
            .field("path", &self.path)
            .field("expected", &self.expected)
            .field("replaces", &self.replaces)
            .field("metadata", &self.metadata)
            .finish_non_exhaustive()
    }
}

/// The object a [`Put`] takes the place of.
#[derive(Debug, Clone, Copy)]
pub struct Replaces<'a> {
    /// What identifies it.
    pub key: &'a ObjectKey,
    /// What it must be, checked before it is destroyed.
    pub signature: Signature,
    /// Whether it goes before the new one is written, which is done only
    /// when there is no room for both.
    pub delete_first: bool,
}

/// The small files a session writes for the core itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    /// `.ritornel/root.json`: which target, epoch and run the storage holds.
    Root,
}

impl Marker {
    /// Where it sits under the storage root on a mounted volume. Non-mounted
    /// transports (such as MTP) store the marker using their own object layout.
    pub const fn path(self) -> &'static str {
        match self {
            Self::Root => ".ritornel/root.json",
        }
    }
}

/// What a session asks while it works, and what it says of how far it is.
pub trait Progress {
    /// Whether to give up what is under way.
    fn cancelled(&self) -> bool;
    /// How many bytes of the object have been written.
    fn written(&self, bytes: u64);
}

/// How a verb failed.
#[derive(Debug)]
pub enum DeviceError {
    /// The device is gone.
    Detached,
    /// The object named is not there.
    NotFound,
    /// What is there is not what may be destroyed, or something is where
    /// nothing should be. Nothing was changed. It holds what was found,
    /// where it could be read.
    Conflict(Option<Signature>),
    /// The write would take the bytes held in reserve, or there is no room.
    NoSpace,
    /// The inventory is not this session's, or the root or epoch is not the
    /// device's.
    NotAuthorised,
    /// What arrived, or what was written, is not what was declared. Nothing
    /// was published.
    DigestMismatch,
    /// The caller gave up.
    Cancelled,
    /// This family does not do it.
    Unsupported,
    /// The OS driver currently bound to the USB device does not allow direct
    /// protocol access (for example, Windows WPD holding an MTPZ device).
    UnsupportedDriver,
    /// The device is in use.
    Busy,
    /// The system failed.
    Io(io::Error),
}

impl fmt::Display for DeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Detached => f.write_str("the device is gone"),
            Self::NotFound => f.write_str("the object is not on the device"),
            Self::Conflict(_) => f.write_str("what is on the device is not what was recorded"),
            Self::NoSpace => f.write_str("there is no room on the device"),
            Self::NotAuthorised => {
                f.write_str("the write does not stand on this session's inventory")
            }
            Self::DigestMismatch => f.write_str("what was written is not what was declared"),
            Self::Cancelled => f.write_str("cancelled"),
            Self::Unsupported => f.write_str("this kind of device does not do it"),
            Self::UnsupportedDriver => {
                f.write_str("the system driver does not allow direct device access")
            }
            Self::Busy => f.write_str("the device is in use"),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for DeviceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for DeviceError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Self::NoSpace,
            io::ErrorKind::ResourceBusy => Self::Busy,
            _ => Self::Io(error),
        }
    }
}

/// What a verb returns.
pub type Result<T> = std::result::Result<T, DeviceError>;

/// One family of devices.
pub trait DeviceDriver: Send + Sync {
    /// What it can do and what its devices play.
    fn description(&self) -> Description;

    /// Whether the volume is one of its devices. It reads a little and
    /// writes nothing, and a volume it cannot read is not one.
    fn recognises(&self, volume: &Volume) -> bool {
        let _ = volume;
        false
    }

    /// Opens a session on a mounted volume. It writes nothing.
    fn open(&self, volume: &Volume) -> Result<Box<dyn DeviceSession>> {
        let _ = volume;
        Err(DeviceError::Unsupported)
    }

    /// USB `(vendor_id, product_id)` pairs this family claims during MTP
    /// enumeration, including devices without standard USB MTP class codes.
    fn mtp_usb_ids(&self) -> &'static [(u16, u16)] {
        &[]
    }

    /// Whether an enumerated USB MTP endpoint is one of its devices. Writes
    /// nothing.
    fn recognises_mtp(&self, endpoint: &MtpEndpoint) -> bool {
        let _ = endpoint;
        false
    }

    /// Opens a session on a USB MTP endpoint. Writes nothing.
    fn open_mtp(&self, endpoint: &MtpEndpoint) -> Result<Box<dyn DeviceSession>> {
        let _ = endpoint;
        Err(DeviceError::Unsupported)
    }

    /// Opens a session for either a mounted volume or a USB MTP endpoint.
    fn open_attachment(&self, attachment: &Attachment) -> Result<Box<dyn DeviceSession>> {
        match attachment {
            Attachment::Mounted(volume) => self.open(volume),
            Attachment::Mtp(endpoint) => self.open_mtp(endpoint),
        }
    }

    /// The plays in `bytes`, whole lines of the log `name`. Reading them
    /// needs no device, so what was kept of a log can be read again.
    fn play_lines(&self, name: &str, bytes: &[u8]) -> Vec<PlayLine> {
        let _ = (name, bytes);
        Vec::new()
    }
}

/// One device, held open. Its verbs run one at a time.
///
/// The reads change nothing on the device. Each write is checked against its
/// [`Authority`] before anything else, and one that fails leaves the object
/// it was about as it was, or, for a replace that deletes first, gone.
pub trait DeviceSession: Send {
    /// What the device says it is.
    fn probe(&mut self) -> Result<Probe>;

    /// One page of every object under the music root, from the start when
    /// `cursor` is `None`. Once the last page is read the inventory is
    /// complete and can authorise writes, until the next is begun.
    /// A long listing stops when `stopped` returns true.
    fn inventory(
        &mut self,
        scope: &InventoryScope,
        cursor: Option<u64>,
        stopped: &dyn Fn() -> bool,
    ) -> Result<InventoryPage>;

    /// Each object asked for, in order, or `None` where it is not there. It
    /// asks the device itself, apart from any inventory.
    fn stat(&mut self, keys: &[ObjectKey]) -> Result<Vec<Option<Object>>>;

    /// Up to `len` bytes of an object from `offset`. Fewer at its end.
    fn read_range(&mut self, key: &ObjectKey, offset: u64, len: usize) -> Result<Vec<u8>>;

    /// What an object is recognised by before it is destroyed.
    fn signature(&mut self, key: &ObjectKey) -> Result<Signature>;

    /// All an object is told by, the digest of all of it included: what says
    /// that it is what was to be written, where nothing recorded that it was.
    fn whole(&mut self, key: &ObjectKey) -> Result<Expected>;

    /// How much room there is.
    fn storage(&mut self) -> Result<Storage>;

    /// The marker's text, or `None` where there is none.
    fn read_marker(&mut self, marker: Marker) -> Result<Option<String>>;

    /// Writes an object whole, verifies it on the device, and returns the
    /// published [`Object`] carrying its final [`ObjectKey`] (the written path
    /// on [`ObjectKeyKind::Path`], or the device-assigned persistent ID on
    /// [`ObjectKeyKind::Persistent`]).
    ///
    /// On a persistent-key replace, the new object receives a new persistent
    /// key rather than reusing [`Replaces::key`], and everything the baseline
    /// depends on (including out-of-band metadata or album references) must be
    /// on the device before `Ok` is returned.
    ///
    /// [`DeviceError::NotAuthorised`], [`DeviceError::NoSpace`], and
    /// [`DeviceError::Unsupported`] are guaranteed to be returned before
    /// anything is published on the device (and before `delete_first` removes
    /// the replaced object). Any other error (such as [`DeviceError::Io`],
    /// [`DeviceError::Detached`], [`DeviceError::Cancelled`],
    /// [`DeviceError::Conflict`], [`DeviceError::NotFound`],
    /// [`DeviceError::DigestMismatch`], or [`DeviceError::Busy`]) may occur
    /// after the new object has already landed (for instance while deleting the
    /// replaced object), so the core leaves an ambiguous persistent-key write
    /// issued for the next inventory to settle.
    fn put(
        &mut self,
        authority: &Authority,
        put: Put<'_>,
        progress: &dyn Progress,
    ) -> Result<Object>;

    /// Deletes an object that is what `signature` says.
    fn delete(
        &mut self,
        authority: &Authority,
        key: &ObjectKey,
        signature: Signature,
    ) -> Result<()>;

    /// Writes a marker whole, in place of the one that is there.
    fn write_marker(&mut self, authority: &Authority, marker: Marker, text: &str) -> Result<()>;

    /// Removes a marker, as a device that is forgotten is left, and the
    /// folder it was in if nothing else is there but what the system made
    /// beside what Ritornel keeps in it. One that is not there is
    /// removed already, and one that names another root or epoch stays.
    fn remove_marker(&mut self, authority: &Authority, marker: Marker) -> Result<()>;

    /// Clears what an earlier run left half written.
    fn clear_partial(&mut self, authority: &Authority) -> Result<()>;

    /// Waits until what was written is on the device.
    fn flush(&mut self) -> Result<()>;

    /// Ends the session, and with [`Close::Eject`] returns only when the
    /// device is safe to unplug.
    fn close(self: Box<Self>, how: Close) -> Result<()>;

    /// The verbs of a device reached as a mounted volume, where it is one.
    fn mounted(&mut self) -> Option<&mut dyn MountedStorage> {
        None
    }

    /// The verbs of a device that keeps its own object database, where it
    /// is one.
    fn object_db(&mut self) -> Option<&mut dyn ObjectDbStorage> {
        None
    }

    /// The play logs the device keeps, where it keeps any.
    fn play_log(&mut self) -> Option<&mut dyn PlayLogSource> {
        None
    }

    /// The per-object play counters the device keeps, where it keeps them.
    fn play_counters(&mut self) -> Option<&mut dyn PlayCounterSource> {
        None
    }
}

/// What only a device reached as a mounted volume does: files beside the
/// files the core writes, made by the system that mounts it.
pub trait MountedStorage {
    /// Deletes the sidecar files the system made beside `written`, files the
    /// core recorded writing since this session's inventory, and beside each
    /// folder above them inside the music root that was made since, and counts
    /// those left. One that the inventory saw, or that is not the system's by
    /// its own header, stays. One beside a folder that the inventory saw is
    /// not looked at.
    fn clear_sidecars(&mut self, authority: &Authority, written: &[ObjectKey]) -> Result<Sidecars>;
}

/// What only a device keeping its own object database does: track metadata
/// held apart from the audio, changed in place.
pub trait ObjectDbStorage {
    /// Updates out-of-band track metadata, album links, and cover art on an
    /// existing object in place without re-uploading its audio bytes or
    /// changing its key. Refuses with [`DeviceError::Conflict`] if the object
    /// is absent or no longer matches `signature`.
    ///
    /// A failure partway through (such as I/O or detach) may leave some
    /// metadata properties or album links updated while keeping the audio bytes
    /// and object key intact; retrying `retag` with the same `metadata` is
    /// idempotent.
    fn retag(
        &mut self,
        authority: &Authority,
        key: &ObjectKey,
        signature: Signature,
        metadata: &TrackMetadata,
    ) -> Result<()>;
}

/// A device that logs each play with its time: Rockbox's `playback.log`.
pub trait PlayLogSource {
    /// The logs the device keeps of what it played.
    fn play_logs(&mut self) -> Result<Vec<PlayLog>>;

    /// Up to `len` bytes of a log from `offset`, verbatim. A log is never
    /// written, moved or cleared.
    fn read_play_log(&mut self, name: &str, offset: u64, len: usize) -> Result<Vec<u8>>;
}

/// A device that counts plays and keeps a rating per object, with no time:
/// a Zune's `UseCount` and `Rating`.
pub trait PlayCounterSource {
    /// Per-object play counts and raw device ratings.
    fn read_usage(&mut self) -> Result<Vec<ObjectUsage>>;
}

/// How a session ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Close {
    /// The device stays.
    Keep,
    /// The device is ejected.
    Eject,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_leads_down_and_stays_under_its_root() {
        let root = Path::new("volume");
        for path in [
            "Music/Moss Arcade/01 Paper Kites.mp3",
            "a",
            ".ritornel/root.json",
            "...a",
            "Music/Console.mp3",
            "Music/COM10/LPT.mp3",
            "Music/a.NUL",
        ] {
            let at = ObjectPath::new(path).unwrap();
            assert_eq!(at.as_str(), path);
            let on_host = at.under(root).unwrap();
            assert!(on_host.starts_with(root));
            assert_eq!(
                on_host.components().count(),
                1 + path.split('/').count(),
                "{path:?}"
            );
        }
        for path in [
            "", "/a", "a/", "a//b", "../a", "a/../b", "a/./b", "a\\b", "a\0b",
        ] {
            assert_eq!(ObjectPath::new(path), None, "{path:?}");
        }
    }

    #[test]
    fn a_name_a_host_reads_as_another_place_is_never_a_path_on_it() {
        // A device may have such files, and an inventory names them. Nothing
        // is ever opened, written or deleted by one.
        for path in [
            "C:evil",
            "Music/C:evil",
            "c:/evil",
            "Music/a.mp3:stream",
            ".. /up",
            "Music/. .",
            "Music/...",
            "Music/song.mp3.",
            "Music /song.mp3",
            "NUL.mp3",
            "Music/nul",
            "Music/Con.flac.mp3",
            "aux /song.mp3",
            "CONIN$",
            "Music/conout$.mp3",
            "COM1.mp3",
            "Music/lpt9",
            "COM¹",
        ] {
            let named = ObjectPath::new(path).unwrap();
            assert_eq!(named.under(Path::new("volume")), None, "{path:?}");
        }
        assert!(ObjectPath::new(Marker::Root.path()).is_some());
    }

    #[test]
    fn a_system_failure_a_verb_names_is_that_one() {
        let of = |kind: io::ErrorKind| DeviceError::from(io::Error::from(kind));
        assert!(matches!(of(io::ErrorKind::NotFound), DeviceError::NotFound));
        assert!(matches!(
            of(io::ErrorKind::StorageFull),
            DeviceError::NoSpace
        ));
        assert!(matches!(of(io::ErrorKind::ResourceBusy), DeviceError::Busy));
        assert!(matches!(
            of(io::ErrorKind::PermissionDenied),
            DeviceError::Io(_)
        ));
    }

    /// A family and the core meet through these alone, so they are usable
    /// as trait objects.
    struct Nothing;

    impl DeviceDriver for Nothing {
        fn description(&self) -> Description {
            Description {
                family: "nothing",
                icon: "player.other",
                key_kind: ObjectKeyKind::Path,
                metadata_mode: MetadataMode::Embedded,
                plays: vec!["mp3"],
                cover_px: vec![300, 500],
                play_source: PlaySource::None,
                max_path_bytes: Some(250),
                write_bps: 5_000_000,
            }
        }
        fn recognises(&self, _: &Volume) -> bool {
            false
        }
        fn open(&self, _: &Volume) -> Result<Box<dyn DeviceSession>> {
            Err(DeviceError::Detached)
        }
    }

    #[test]
    fn a_family_is_a_trait_object() {
        let family: Box<dyn DeviceDriver> = Box::new(Nothing);
        let volume = Volume {
            root: PathBuf::from("volume"),
            identity: VolumeIdentity::default(),
            filesystem: None,
            removable: true,
            usb: None,
        };
        assert!(!family.recognises(&volume));
        let Err(error) = family.open(&volume) else {
            panic!("nothing opens");
        };
        assert_eq!(error.to_string(), "the device is gone");
        assert_eq!(family.description().family, "nothing");
    }

    #[test]
    fn object_keys_round_trip_strictly_by_kind() {
        let path = ObjectKey::Path(ObjectPath::new("Music/puoid:01.mp3").unwrap());
        assert_eq!(path.kind(), ObjectKeyKind::Path);
        let stored_path = path.to_storage();
        assert_eq!(stored_path, "Music/puoid:01.mp3");
        assert_eq!(
            ObjectKey::from_storage(ObjectKeyKind::Path, &stored_path),
            Some(path)
        );
        assert_eq!(
            ObjectKey::from_storage(ObjectKeyKind::Persistent, &stored_path),
            None
        );

        let id = 0x0123_4567_89ab_cdef_0000_0000_0100_018d_u128;
        let persistent = ObjectKey::Persistent(id);
        assert_eq!(persistent.kind(), ObjectKeyKind::Persistent);
        let stored_id = persistent.to_storage();
        assert_eq!(stored_id, "0123456789abcdef000000000100018d");
        assert_eq!(
            ObjectKey::from_storage(ObjectKeyKind::Persistent, &stored_id),
            Some(persistent)
        );
        // The same 32-hex text decoded as Path stays a Path (never prefix-sniffed).
        assert_eq!(
            ObjectKey::from_storage(ObjectKeyKind::Path, &stored_id),
            Some(ObjectKey::Path(ObjectPath::new(&stored_id).unwrap()))
        );
        // Placeholders, wrong lengths, and uppercase hex are rejected for Persistent.
        for bad in [
            "",
            "pending:0123456789abcdef0123456789abcdef",
            "0123456789ABCDEF000000000100018D",
            "100018d",
            "0123456789abcdef000000000100018d0",
        ] {
            assert_eq!(
                ObjectKey::from_storage(ObjectKeyKind::Persistent, bad),
                None,
                "{bad:?}"
            );
        }
    }
}
