//! Encoder capabilities, reported profiles, encode jobs and download keys.

use crate::{CommandId, TrackId};
use serde::{Deserialize, Serialize};

/// Which ReplayGain tag a track plays at. See "Audio pipeline" in
/// docs/internals/playback.md.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReplayGain {
    /// None: the samples as they are.
    #[default]
    Off,
    /// The track's gain.
    Track,
    /// The album's gain, or the track's where the album has none.
    Album,
}

/// Sample processing applied before encoding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Dsp {
    /// Gain tag applied to the samples.
    pub replay_gain: ReplayGain,
    /// Sample-rate ceiling in Hz. Omitted to use the encoder default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rate_hz: Option<u32>,
    /// Bit-depth ceiling for FLAC. Omitted to keep the master's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bits: Option<u16>,
}

/// Opus rate control mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum Vbr {
    Variable,
    Constrained,
    HardCbr,
}

/// LAME quality preset or constant bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Mp3 {
    /// LAME's `-V0` preset.
    V0,
    /// LAME's `-V2` preset.
    V2,
    /// A constant bitrate.
    Cbr {
        /// The bitrate in kbps.
        #[serde(rename = "bitrateKbps")]
        bitrate_kbps: u16,
    },
}

/// Output codec and its encoder options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Target {
    Mp3 {
        /// Quality preset or constant bitrate.
        mode: Mp3,
    },
    Opus {
        /// Target bitrate in kbps.
        #[serde(rename = "bitrateKbps")]
        bitrate_kbps: u16,
        /// Encoder effort from 0 to 10.
        complexity: u8,
        /// Bitrate control mode.
        vbr: Vbr,
    },
    /// A FLAC master as it is, or encoded where it is above a ceiling. Another lossless master is encoded.
    Flac {},
}

/// An effective profile as reported by the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
pub struct Profile {
    /// Output codec and encoder options.
    pub target: Target,
    /// Sample processing for this profile.
    #[serde(default)]
    pub dsp: Dsp,
}

/// An external encoder detected at server startup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
pub struct EncoderCapability {
    /// Encoder program name.
    pub family: String,
    /// Detected encoder build.
    pub version: String,
    /// Output formats supported by this encoder.
    pub formats: Vec<String>,
}

/// Effective encoder settings and the local cache index at the time of the call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TranscodeStatus {
    /// Available external encoders. A master sent as it is needs no program.
    pub encoders: Vec<EncoderCapability>,
    /// Built-ins overlaid by the winning profile table. The source identifies the overlay.
    pub profiles: crate::Setting<std::collections::BTreeMap<String, Profile>>,
    /// Maximum number of simultaneous encode or tagging tasks.
    pub workers: crate::Setting<u32>,
    /// Maximum cache size in bytes, subject to active pins.
    pub budget_bytes: crate::Setting<u64>,
    /// Bytes occupied by indexed encodes.
    pub used_bytes: u64,
    /// Number of indexed encodes.
    pub derivatives: u64,
}

/// Encode a batch into the hub's cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscodeParams {
    /// Client-generated command ID, reused on retry.
    pub command_id: CommandId,
    /// One to 128 track IDs, in result order.
    pub track_ids: Vec<TrackId>,
    /// Name of the configured profile.
    pub profile: String,
}

/// Evict all currently unpinned entries on the hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TranscodePruneParams {
    /// Client-generated command ID, reused on retry.
    pub command_id: CommandId,
}

/// The params of `transcode.run`: what the job does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscodeRunParams {
    /// Encode a batch into the hub's cache.
    Encode(TranscodeParams),
    /// Evict every unpinned entry.
    Prune(TranscodePruneParams),
}

impl TranscodeRunParams {
    /// The command's ID.
    pub const fn command_id(&self) -> CommandId {
        match self {
            Self::Encode(params) => params.command_id,
            Self::Prune(params) => params.command_id,
        }
    }
}

/// Receipt and durable job for an encode or prune request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct JobStarted {
    /// Receipt for the submitted command.
    #[serde(flatten)]
    pub receipt: crate::Receipt,
    /// The durable job to inspect with jobs.get.
    pub job: crate::Job,
}

/// What came of one appearance of a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct TranscodeItem {
    /// Appearance requested by the caller.
    pub track_id: TrackId,
    /// What came of it.
    #[serde(flatten)]
    pub outcome: TranscodeOutcome,
}

/// What came of encoding one appearance. One that could not be encoded says
/// nothing of the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscodeOutcome {
    /// An encode is in the cache. The job keeps the key after eviction, so a later download can return 404.
    #[serde(rename_all = "camelCase")]
    Encoded {
        /// BLAKE3 cache key, encoded as 64 hexadecimal digits.
        key: String,
        /// Exact length of the published file.
        size_bytes: u64,
        /// BLAKE3 digest of the entire file.
        file_hash: String,
        /// BLAKE3 of the first and last MiB, counting overlapping bytes once.
        sampled_hash: String,
    },
    /// The master is sent as it is, so there is nothing to encode.
    PassedThrough,
    /// No copy of it can be sent in this profile.
    Blocked {
        /// Why.
        reason: TranscodeBlocked,
    },
    /// Encoding it failed.
    Failed {
        /// What the server said.
        reason: String,
    },
}

/// Why no copy of an appearance can be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TranscodeBlocked {
    /// The library has no such track, or no copy of it on this server.
    NoSource,
    /// Every copy is lossy, in a format that is not sent as it is, or is deeper than 24 bits where the profile has no ceiling. Lossy audio is never encoded again, and no depth is dropped unsaid.
    NoFormat,
    /// The hub has not got the encoder the profile needs.
    NoEncoder,
}

impl TranscodeBlocked {
    /// The reason as it is written on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoSource => "no_source",
            Self::NoFormat => "no_format",
            Self::NoEncoder => "no_encoder",
        }
    }
}
