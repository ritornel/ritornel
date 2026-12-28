//! CD drives, the discs in them and ripping. A drive names a device for
//! one server boot. Its drive key identifies its profile across boots.
//! A rip ID names a workspace or saved result, even after the disc is out.

use serde::{Deserialize, Serialize};

use crate::{BootId, CommandId, JobId, Patch, Receipt, ReleaseId};

/// Maximum size of a serialized `discs.list` result.
pub const MAX_DISC_LIST_BYTES: usize = 65_536;
/// Maximum size of a serialized `discs.get` result.
pub const MAX_DISC_DETAIL_BYTES: usize = 262_144;
/// Maximum JPEG size before hexadecimal encoding.
pub const MAX_DISC_COVER_BYTES: usize = 131_072;
/// Maximum UTF-8 text per page of a rip log.
pub const MAX_DISC_LOG_PAGE_BYTES: u32 = 65_536;
/// Maximum number of suspect intervals shown for one track.
pub const MAX_SUSPICIOUS_RANGES_PER_TRACK: usize = 16;
/// Maximum editions per `discs.get` page.
pub const MAX_EDITIONS_PAGE: u32 = 25;
/// Maximum recoverable rips per `discs.list` page.
pub const MAX_RECOVERABLE_RIPS_PAGE: u32 = 25;

open_enum! {
    /// Current state of a drive or a recoverable rip.
    pub enum DiscDriveState {
        /// There is no disc in the drive.
        Empty = "empty",
        /// The hub is identifying the disc.
        Identifying = "identifying",
        /// The disc is ready to rip.
        Ready = "ready",
        /// The hub is extracting audio.
        Ripping = "ripping",
        /// The hub is saving the rip or importing it into the library.
        Adding = "adding",
        /// The files were saved but the library has yet to import them.
        SavedUnimported = "saved_unimported",
        /// The library contains the rip.
        Added = "added",
        /// Some tracks are uncertain. Retry them, keep the rip or discard it.
        Held = "held",
        /// The rip stopped before it finished.
        Interrupted = "interrupted",
        /// The hub is measuring the drive.
        Calibrating = "calibrating",
        /// The drive or rip failed. The problem field explains why.
        Failed = "failed",
    }
}

open_enum! {
    /// How far extraction and verification of one track have got.
    pub enum DiscTrackState {
        /// The drive has yet to read this track.
        Waiting = "waiting",
        /// The drive is reading this track.
        Reading = "reading",
        /// The audio has been read and awaits verification.
        Read = "read",
        /// The audio agrees with independent rips.
        Verified = "verified",
        /// Repeated reads agree.
        Consistent = "consistent",
        /// Recovery data corrected the audio.
        Repaired = "repaired",
        /// Some samples remain uncertain.
        Uncertain = "uncertain",
        /// This audio track was left out of the rip.
        Skipped = "skipped",
        /// This is a data track.
        Data = "data",
    }
}

open_enum! {
    /// Work in progress on a drive or rip.
    pub enum DiscPhase {
        /// Reading the selected audio.
        Reading = "reading",
        /// Reading again for comparison.
        ReadingAgain = "reading_again",
        /// Comparing repeated reads of damaged sectors.
        Settling = "settling",
        /// Applying recovery data.
        Repairing = "repairing",
        /// Writing the encoded audio.
        Encoding = "encoding",
        /// Looking for the saved files in the library.
        Scanning = "scanning",
        /// Measuring drive properties.
        Calibrating = "calibrating",
        /// Checking a saved rip.
        Verifying = "verifying",
    }
}

open_enum! {
    /// Outcome of asking one service about the disc.
    pub enum DiscLookupState {
        /// The service has yet to be queried.
        NotChecked = "not_checked",
        /// The service recognized the disc.
        Matched = "matched",
        /// The service had no match.
        NotFound = "not_found",
        /// Online lookups were disabled.
        Offline = "offline",
        /// The lookup failed.
        Failed = "failed",
    }
}

open_enum! {
    /// Whether the checksum on the complete log matches its contents.
    pub enum DiscLogIntegrity {
        /// The recorded checksum matches.
        Valid = "valid",
        /// The recorded checksum differs.
        Invalid = "invalid",
        /// The log has no checksum.
        MissingChecksum = "missing_checksum",
    }
}

/// How the drive reads audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscRipMode {
    Secure,
    TestAndCopy,
    Burst,
}

/// Audio file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscOutputFormat {
    Flac,
    Wav,
}

/// Compression effort for lossless FLAC encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscFlacCompression {
    Fast,
    Standard,
    Best,
}

/// Where pregaps go in the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscGapMode {
    Append,
    Prepend,
    LeaveOut,
    SingleFile,
}

/// Use of drive-reported C2 errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscC2Mode {
    Auto,
    ForceOn,
    ForceOff,
}

open_enum! {
    /// Where an edition came from. New providers can supply editions.
    pub enum DiscMetadataSource {
        /// A release from MusicBrainz.
        MusicBrainz = "musicbrainz",
        /// A release from Discogs.
        Discogs = "discogs",
        /// CD-Text read from the disc.
        CdText = "cd_text",
        /// Details entered by the listener.
        Manual = "manual",
    }
}

/// A service that can resolve a release by ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscLookupSource {
    #[serde(rename = "musicbrainz")]
    MusicBrainz,
    Discogs,
}

/// Which lookup to perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscLookupAction {
    Identify,
    Refresh,
    Fuzzy,
    ResolveRelease,
}

/// A property of the drive to measure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscCalibrateCheck {
    Cache,
    AccurateStream,
    C2,
    Offset,
}

/// The state the caller saw when deciding to keep a rip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscKeepExpectedState {
    Held,
    SavedUnimported,
}

/// Where the pre-emphasis flag was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DiscFlagSource {
    None,
    Toc,
    Subcode,
    Both,
}

/// Page through recoverable rips. Every page includes all current drives.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// The hub's drive snapshot and one page of recoverable rips.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscDrives {
    pub boot_id: BootId,
    /// Compare with a discs event from the same boot.
    pub revision: u64,
    /// Whether discovery is still in progress.
    pub looking: bool,
    pub drives: Vec<DiscDriveSummary>,
    pub recoverable_rips: Vec<RecoverableRipSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// One drive as last seen by the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscDriveSummary {
    pub drive: String,
    pub drive_key: String,
    pub name: String,
    pub vendor: String,
    pub product: String,
    /// Firmware revision.
    pub revision: String,
    pub state: DiscDriveState,
    pub away: bool,
    pub loaded: bool,
    pub calibrated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    /// Changes when the medium changes, even if another copy has the same disc ID.
    pub media_rev: u64,
    /// MusicBrainz DiscID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    pub in_library: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<ReleaseId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rip_id: Option<String>,
    /// Follow with jobs.get or cancel with jobs.cancel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_job_id: Option<JobId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<DiscPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_percent: Option<u8>,
    /// Current multiple of CD playback speed, in hundredths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_x100: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_duration_ms: Option<u64>,
    pub uncertain_tracks: u32,
    pub has_cover: bool,
}

/// A rip that can be resumed or imported without starting over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct RecoverableRipSummary {
    pub rip_id: String,
    pub drive_key: String,
    pub disc_id: String,
    pub state: DiscDriveState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    pub updated_at_ms: u64,
    pub uncertain_tracks: u32,
    /// Omitted unless the caller holds `folders:manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<ReleaseId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// Give exactly one of drive and ripId.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscGetParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rip_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editions_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub editions_cursor: Option<String>,
}

/// One drive or saved workspace, with its resolved settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscDriveDetail {
    /// Omitted when the requested rip has no attached drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<DiscDriveSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<DiscDriveProfile>,
    pub effective_options: DiscEffectiveOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<DiscDetail>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<RecoverableRipSummary>,
}

/// Drive measurements and the overrides that take precedence over them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscDriveProfile {
    pub drive_key: String,
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// Read offset in stereo samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_offset: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_confidence: Option<u32>,
    pub key_discs_verified: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_sectors: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accurate_stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c2_supported: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c2_empirically_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overread_lead_in: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overread_lead_out: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_speed: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_read_offset: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_c2_mode: Option<DiscC2Mode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_defeat_cache: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_overread_lead_in: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_overread_lead_out: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_speed_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_gap_mode: Option<DiscGapMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_rip_mode: Option<DiscRipMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
}

/// The options in force for this drive or frozen for this rip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscEffectiveOptions {
    /// Read offset in stereo samples.
    pub read_offset: i32,
    pub offset_source: String,
    pub rip_mode: DiscRipMode,
    pub output_format: DiscOutputFormat,
    pub flac_compression: DiscFlacCompression,
    pub gap_mode: DiscGapMode,
    pub c2_mode: DiscC2Mode,
    pub defeat_cache: bool,
    pub overread_lead_in: bool,
    pub overread_lead_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed_limit: Option<u32>,
    pub compute_replaygain: bool,
    pub deemphasize: bool,
    pub write_cue: bool,
    pub write_log: bool,
    pub strict_edges: bool,
    pub eject_after_rip: bool,
}

/// The disc, its possible editions and the evidence for each track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscDetail {
    /// Omitted when the requested rip has no disc in a drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_rev: Option<u64>,
    pub disc_id: String,
    pub accurate_rip_id: String,
    pub cddb_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctdb_tocid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
    pub in_library: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<ReleaseId>,
    pub known_rips: u32,
    pub accuraterip_status: DiscLookupState,
    pub ctdb_status: DiscLookupState,
    pub metadata_status: DiscLookupState,
    pub has_cover: bool,
    pub editions: Vec<DiscEdition>,
    pub editions_total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_editions_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_edition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_metadata: Option<DiscManualMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_url: Option<String>,
    /// Hidden track one audio, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub htoa: Option<DiscTrackDetail>,
    pub tracks: Vec<DiscTrackDetail>,
    /// Omitted unless the caller holds `folders:manage`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_dir: Option<String>,
    pub log_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_blake3: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verify_ok: Option<bool>,
}

/// One candidate for the disc, in track order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscEdition {
    /// Opaque selection token to pass back as edition.
    pub edition_id: String,
    #[cfg_attr(test, ts(as = "crate::open::Open<DiscMetadataSource>"))]
    pub source: DiscMetadataSource,
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_format: Option<String>,
    pub disc_number: u32,
    pub disc_total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packaging: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub has_cover: bool,
    pub approximate: bool,
    pub titles: Vec<String>,
    /// Empty for a single-artist release. Otherwise one artist per title, in order.
    pub track_artists: Vec<String>,
}

/// Album and track details supplied by the listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscManualMetadata {
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_total: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc_subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub barcode: Option<String>,
    pub tracks: Vec<DiscManualTrack>,
}

/// Details supplied for a numbered track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscManualTrack {
    pub number: u32,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
}

/// An interval measured from the start of a track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct DiscTimeRange {
    pub position_ms: u64,
    pub duration_ms: u64,
}

/// One track, with read progress and verification evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscTrackDetail {
    pub number: u32,
    pub is_data: bool,
    pub duration_ms: u64,
    pub read_duration_ms: u64,
    pub pregap_duration_ms: u64,
    pub state: DiscTrackState,
    pub pre_emphasis: bool,
    pub pre_emphasis_source: DiscFlagSource,
    pub copy_permitted: bool,
    pub four_channel: bool,
    pub hdcd: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accurate_rip_v1: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accurate_rip_v2: Option<u32>,
    pub accurate_rip_total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accurate_rip_shift: Option<i32>,
    pub ctdb: u32,
    pub ctdb_total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_copy_verified: Option<bool>,
    pub test_copy_inconclusive: bool,
    pub reread_sectors: u32,
    pub voted_sectors: u32,
    pub repaired_samples: u32,
    pub missing_edge_samples: u32,
    pub damaged_duration_ms: u64,
    /// At most MAX_SUSPICIOUS_RANGES_PER_TRACK intervals.
    pub suspicious_ranges: Vec<DiscTimeRange>,
    /// Count before truncation.
    pub suspicious_ranges_total: u32,
}

/// Request a cover using either `drive` with `mediaRev` or `ripId`, never both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscCoverParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drive: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rip_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
}

/// The front cover as a small JPEG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscCover {
    pub disc_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_rev: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    /// JPEG bytes in hexadecimal.
    pub hex: String,
}

/// Read a page starting on a UTF-8 character boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscLogParams {
    pub rip_id: String,
    /// Start at zero when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_bytes: Option<u32>,
    /// At most MAX_DISC_LOG_PAGE_BYTES.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_bytes: Option<u32>,
}

/// A UTF-8 page and the integrity of the complete log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscLogPage {
    pub offset_bytes: u32,
    pub text: String,
    pub total_bytes: u32,
    /// Omitted on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset_bytes: Option<u32>,
    /// Canonical digest of the whole log.
    pub blake3: String,
    pub integrity: DiscLogIntegrity,
}

/// Look up the disc shown, or resolve a provider release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscLookupParams {
    pub command_id: CommandId,
    pub drive: String,
    pub media_rev: u64,
    pub action: DiscLookupAction,
    /// MusicBrainz or Discogs for resolve_release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<DiscLookupSource>,
    /// Release identifier in that source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
}

/// Start a rip, or give a held rip ID to retry its uncertain tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscRipParams {
    pub command_id: CommandId,
    pub drive: String,
    pub media_rev: u64,
    /// MusicBrainz DiscID of the disc shown.
    pub disc_id: String,
    /// A retry uses the original plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rip_id: Option<String>,
    /// Select an offered edition. Mutually exclusive with `manualMetadata`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_manual_metadata"
    )]
    pub manual_metadata: Option<DiscManualMetadata>,
    /// Physical track numbers for a partial rip. Omit for all audio tracks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracks: Option<Vec<u32>>,
    /// Suppress network lookups for this rip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rip_mode: Option<DiscRipMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_format: Option<DiscOutputFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flac_compression: Option<DiscFlacCompression>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap_mode: Option<DiscGapMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compute_replaygain: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deemphasize: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_cue: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_log: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict_edges: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eject_after_rip: Option<bool>,
}

// Replies keep reading newer metadata. Only the request reader rejects
// unknown fields, including those on individual tracks.
fn strict_manual_metadata<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<DiscManualMetadata>, D::Error> {
    crate::list::strict_opt_with(d, |metadata| {
        crate::list::check_fields(
            metadata,
            &[
                "title",
                "artist",
                "date",
                "discNumber",
                "discTotal",
                "discSubtitle",
                "genre",
                "label",
                "catalogNumber",
                "barcode",
                "tracks",
            ],
        )?;
        if let Some(tracks) = metadata["tracks"].as_array() {
            for track in tracks {
                crate::list::check_fields(
                    track,
                    &["number", "title", "artist", "composer", "isrc"],
                )?;
            }
        }
        Ok(())
    })
}

/// A job to follow with jobs.get or stop with jobs.cancel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscJobStarted {
    #[serde(flatten)]
    pub receipt: Receipt,
    pub job_id: JobId,
    /// Present for rip and keep, and when verifying a particular rip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rip_id: Option<String>,
}

/// Publish a held rip or retry the import of one already saved.
/// When `expectedState` is `held`, supply at most one of `edition` and
/// `manualMetadata`. For `saved_unimported`, the hub rejects either field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscKeepParams {
    pub command_id: CommandId,
    pub rip_id: String,
    /// Refuse if the workspace is no longer in this state.
    pub expected_state: DiscKeepExpectedState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "strict_manual_metadata"
    )]
    pub manual_metadata: Option<DiscManualMetadata>,
}

/// Discard a held workspace. Published files are never removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscDiscardParams {
    pub command_id: CommandId,
    pub rip_id: String,
}

/// Eject only if the drive still holds the medium shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscEjectParams {
    pub command_id: CommandId,
    pub drive: String,
    pub media_rev: u64,
}

/// Measure the selected drive properties with the disc shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscCalibrateParams {
    pub command_id: CommandId,
    pub drive: String,
    pub media_rev: u64,
    pub checks: Vec<DiscCalibrateCheck>,
}

/// Set overrides for a physical drive. Null clears an override, omission keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiscSetProfileParams {
    pub command_id: CommandId,
    pub drive_key: String,
    /// Remove the entire profile, including measurements. A reset cannot
    /// be combined with any override patch, even one that clears a value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reset: Option<bool>,
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub read_offset: Patch<i32>,
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub c2_mode: Patch<DiscC2Mode>,
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub defeat_cache: Patch<bool>,
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub overread_lead_in: Patch<bool>,
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub overread_lead_out: Patch<bool>,
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub speed_limit: Patch<u32>,
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub gap_mode: Patch<DiscGapMode>,
    #[serde(default, skip_serializing_if = "Patch::is_omit")]
    #[cfg_attr(test, ts(optional))]
    pub rip_mode: Patch<DiscRipMode>,
}

/// The saved drive profile, omitted after a reset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscProfileSet {
    #[serde(flatten)]
    pub receipt: Receipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<DiscDriveProfile>,
}

/// Verify exactly one saved rip or library release without changing its files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct DiscVerifyParams {
    pub command_id: CommandId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rip_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_id: Option<ReleaseId>,
    /// Suppress network lookups. Defaults to false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn detached_cover_needs_only_a_rip_id() {
        let request = json!({ "ripId": "rip-a" });
        let params: DiscCoverParams = from_value(request.clone()).unwrap();
        assert_eq!(to_value(params).unwrap(), request);
        let reply = json!({ "discId": "disc-a", "hex": "ffd8ffd9" });
        let cover: DiscCover = from_value(reply.clone()).unwrap();
        assert_eq!(to_value(cover).unwrap(), reply);
    }

    #[test]
    fn manual_metadata_is_strict_only_in_requests() {
        let mut wire = json!({
            "commandId": CommandId::from_bytes([1; 16]),
            "drive": "drive-a", "mediaRev": 3, "discId": "disc-a",
            "manualMetadata": {
                "title": "Daylight", "artist": "The Clocks",
                "tracks": [{ "number": 1, "title": "Noon" }]
            }
        });
        let params: DiscRipParams = from_value(wire.clone()).unwrap();
        assert_eq!(to_value(&params).unwrap(), wire);
        let mut keep = json!({
            "commandId": CommandId::from_bytes([2; 16]),
            "ripId": "rip-a", "expectedState": "held",
            "manualMetadata": wire["manualMetadata"]
        });
        let held: DiscKeepParams = from_value(keep.clone()).unwrap();
        assert_eq!(to_value(held).unwrap(), keep);
        wire["manualMetadata"]["tracks"][0]["future"] = json!(true);
        assert!(from_value::<DiscRipParams>(wire.clone()).is_err());
        keep["manualMetadata"] = wire["manualMetadata"].clone();
        assert!(from_value::<DiscKeepParams>(keep).is_err());
        let reply: DiscManualMetadata = from_value(wire["manualMetadata"].clone()).unwrap();
        assert_eq!(Some(reply), params.manual_metadata);
    }

    #[test]
    fn profile_changes_distinguish_clear_from_omit() {
        let wire = json!({
            "commandId": CommandId::from_bytes([2; 16]), "driveKey": "drive-a",
            "readOffset": -6, "c2Mode": null, "ripMode": "test_and_copy"
        });
        let params: DiscSetProfileParams = from_value(wire.clone()).unwrap();
        assert_eq!(params.read_offset, Patch::Set(-6));
        assert_eq!(params.c2_mode, Patch::Clear);
        assert_eq!(params.gap_mode, Patch::Omit);
        assert_eq!(params.rip_mode, Patch::Set(DiscRipMode::TestAndCopy));
        assert_eq!(to_value(params).unwrap(), wire);
    }
}
