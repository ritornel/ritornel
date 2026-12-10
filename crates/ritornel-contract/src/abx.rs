//! Seamless A/B and blind ABX lossy-vs-lossless listening test wire types.

use serde::{Deserialize, Serialize};

use crate::{ImageId, TrackId};

/// Lifecycle state of the server's active ABX session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AbxPhase {
    /// No ABX session is open.
    #[default]
    Idle,
    /// Encoding, decoding, sample-aligning, and level-matching the track.
    Preparing,
    /// Aligned buffers are loaded and ready for instant A/B/X switching.
    Ready,
    /// Preparation or audio output failed.
    Failed,
}

/// Which audio slot is actively auditioned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AbxSlot {
    /// Sample A (lossless in classic mode; secret in double-blind mode).
    #[default]
    A,
    /// Sample B (lossy in classic mode; secret in double-blind mode).
    B,
    /// Mystery sample X, freshly randomized per trial.
    X,
}

/// Listener vote selecting A or B.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AbxChoice {
    A,
    B,
}

/// Transition curve applied on every A/B/X switch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AbxSwitchMode {
    /// Instantaneous 5 ms cosine crossfade at the aligned sample frame.
    #[default]
    Seamless,
    /// Identical brief fade-out, silence, and fade-in on every switch.
    Gap,
}

/// Whether the identities of A and B are shown during the test.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AbxBlindMode {
    /// A is labeled lossless and B is labeled lossy; X is blind.
    #[default]
    Classic,
    /// Neither A nor B reveals which is lossless until the session is revealed.
    DoubleBlind,
}

/// Interactive actions accepted by `abx.control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AbxAction {
    Play,
    Pause,
    TogglePlay,
    Switch,
    Seek,
    SetLoop,
    SetSwitchMode,
    SetVolume,
    Vote,
    SetPreference,
    Reveal,
    ResetTrials,
    Close,
}

/// One lossy preset on the ABX bitrate ladder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AbxProfileInfo {
    /// Stable preset key (e.g. `opus-128`, `mp3-v0`).
    pub profile: String,
    /// Short display label (e.g. `Opus 128`, `MP3 V0`).
    pub label: String,
    /// Target codec (`opus` or `mp3`).
    pub codec: String,
    /// Short quality description (e.g. `128 kbps VBR`).
    pub detail: String,
    /// Nominal bitrate in kbps for ordering the ladder.
    pub bitrate_kbps: u32,
    /// Whether the required external encoder was detected on this server.
    pub available: bool,
}

/// Track identity and master audio format for the active ABX session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AbxTrackInfo {
    pub track_id: TrackId,
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<ImageId>,
    pub master_codec: String,
    pub master_sample_rate_hz: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub master_bits: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub master_bitrate_kbps: Option<u32>,
    pub master_size_bytes: u64,
}

/// Acoustic alignment, level-matching, and encode verification metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AbxDspStats {
    pub output_sample_rate_hz: u32,
    pub output_channels: u32,
    pub alignment_lag_samples: i64,
    pub alignment_correlation: f64,
    pub loudness_delta_db: f64,
    pub headroom_scale_db: f64,
    pub lossy_size_bytes: u64,
    pub lossy_bitrate_kbps: u32,
    pub encoder_label: String,
}

/// One completed ABX trial. `xWas` and `correct` stay omitted while blind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AbxTrialRecord {
    pub trial: u32,
    pub choice: AbxChoice,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_was: Option<AbxChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correct: Option<bool>,
}

/// Unblinded results published once all trials complete or the listener reveals.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AbxReveal {
    /// Whether sample A was the lossless master (`false` means B was lossless).
    pub a_is_lossless: bool,
    pub correct_count: u32,
    pub total_count: u32,
    /// Exact one-tailed binomial probability `P(X >= correct_count | p = 0.5)`.
    pub p_value: f64,
}

/// Full snapshot of the server's active ABX session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AbxState {
    pub phase: AbxPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<AbxTrackInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Profile currently encoding in the background while playback stays live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_profile: Option<String>,
    /// Profiles currently hot-cached in RAM for instant switching on this track.
    #[serde(default)]
    pub cached_profiles: Vec<String>,
    pub available_profiles: Vec<AbxProfileInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsp: Option<AbxDspStats>,
    /// 200 normalized amplitude peak bars (`0..=100`) for the waveform scrubber.
    pub waveform: Vec<u8>,
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub active_slot: AbxSlot,
    pub switch_mode: AbxSwitchMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_from_position_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_to_position_ms: Option<u64>,
    pub volume: f64,
    pub blind_mode: AbxBlindMode,
    pub trial_count: u32,
    pub reveal_each_trial: bool,
    pub trials: Vec<AbxTrialRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preference: Option<AbxChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reveal: Option<AbxReveal>,
}

/// Parameters for `abx.prepare`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct AbxPrepareParams {
    pub track_id: TrackId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blind_mode: Option<AbxBlindMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reveal_each_trial: Option<bool>,
}

/// Parameters for `abx.control`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[cfg_attr(test, ts(optional_fields))]
pub struct AbxControlParams {
    pub action: AbxAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<AbxSlot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_from_position_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_to_position_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_mode: Option<AbxSwitchMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<AbxChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blind_mode: Option<AbxBlindMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reveal_each_trial: Option<bool>,
}
