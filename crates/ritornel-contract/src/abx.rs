//! Seamless A/B and blind ABX/ABXY listening test wire types.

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
    /// Decoding the lossless master before opening live playback.
    Preparing,
    /// Master buffer is loaded; live playback and ABX controls are active.
    Ready,
    /// Preparation or audio output failed.
    Failed,
}

/// Which audio slot is actively auditioned.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AbxSlot {
    /// Sample A (reference in classic mode; secret in double-blind mode).
    #[default]
    A,
    /// Sample B (target in classic mode; secret in double-blind mode).
    B,
    /// Mystery sample X, freshly randomized per trial.
    X,
    /// Mystery sample Y, always the exact opposite of X (active in ABXY mode).
    Y,
    /// Difference / residual monitor (`Reference − Target`), allowed only
    /// during pre-trial training or after reveal.
    Diff,
}

/// Listener vote selecting A or B.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AbxChoice {
    A,
    B,
}

/// Transition curve applied on every A/B/X/Y switch.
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
    /// A is labeled Reference and B is labeled Target; X/Y are blind.
    #[default]
    Classic,
    /// Neither A nor B reveals which is Reference until the session is revealed.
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
    SetRestartOnSwitch,
    SetDiffBoost,
    SetAbxy,
    SetReference,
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
    /// Stable preset key (e.g. `opus-128`, `aac-256`, `mp3-v0`).
    pub profile: String,
    /// Short display label (e.g. `Opus 128`, `AAC 256`, `MP3 V0`).
    pub label: String,
    /// Target codec (`opus`, `aac`, or `mp3`).
    pub codec: String,
    /// Short quality description (e.g. `128 kbps VBR`, `256 kbps CVBR`).
    pub detail: String,
    /// Nominal bitrate in kbps for ordering the ladder.
    pub bitrate_kbps: u32,
    /// Whether the required encoder was detected on this server.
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

/// Acoustic alignment, K-weighted loudness matching, and residual metrics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AbxDspStats {
    pub output_sample_rate_hz: u32,
    pub output_channels: u32,
    pub alignment_lag_samples: f64,
    pub alignment_correlation: f64,
    pub loudness_delta_db: f64,
    pub headroom_scale_db: f64,
    pub residual_rms_db: f64,
    pub lossy_size_bytes: u64,
    pub lossy_bitrate_kbps: u32,
    pub encoder_label: String,
}

/// Averaged 48-band log-frequency curves (`0..=100` mapped from `-96..=0 dB`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AbxSpectrumData {
    pub reference_db: Vec<u8>,
    pub target_db: Vec<u8>,
    pub diff_db: Vec<u8>,
    pub min_hz: u32,
    pub max_hz: u32,
}

/// Completed revealed outcome cached for one rung during the current session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct AbxRungSummary {
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_profile: Option<String>,
    pub correct_count: u32,
    pub total_count: u32,
    pub p_value: f64,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voted_at_ms: Option<u64>,
}

/// Unblinded results published once all trials complete or the listener reveals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct AbxReveal {
    /// Whether sample A was the reference stream (`false` means B was reference).
    pub a_is_lossless: bool,
    pub correct_count: u32,
    pub total_count: u32,
    /// Exact one-tailed binomial probability `P(X >= correct_count | p = 0.5)`.
    pub p_value: f64,
    /// Server-formatted timestamped ABX report with BLAKE3 integrity digest.
    pub report_text: String,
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
    /// Active target (lossy) profile once ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Whether at least one aligned target rung is live for B/X/Y comparison.
    pub lossy_ready: bool,
    /// Optional shootout reference profile (`None` means Lossless Master).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_profile: Option<String>,
    /// Target profile currently encoding in the background while playback stays live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_profile: Option<String>,
    /// Shootout reference profile currently encoding in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_reference_profile: Option<String>,
    /// Profiles currently hot-cached in RAM for instant switching on this track.
    #[serde(default)]
    pub cached_profiles: Vec<String>,
    pub available_profiles: Vec<AbxProfileInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsp: Option<AbxDspStats>,
    /// 200 normalized amplitude peak bars (`0..=100`) for the waveform scrubber.
    pub waveform: Vec<u8>,
    /// 200 symmetric codec-error divergence bars (`0..=100`) aligned to the waveform.
    #[serde(default)]
    pub diff_heatmap: Vec<u8>,
    /// Up to 3 peak codec-error timestamps (ms) for one-click hotspot looping.
    #[serde(default)]
    pub hotspots_ms: Vec<u64>,
    /// Averaged frequency curves (omitted while unrevealed in Double-Blind mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spectrum: Option<AbxSpectrumData>,
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub active_slot: AbxSlot,
    pub switch_mode: AbxSwitchMode,
    pub restart_on_switch: bool,
    pub abxy_mode: bool,
    pub diff_boost: bool,
    pub trial_heard_a: bool,
    pub trial_heard_b: bool,
    pub trial_heard_x: bool,
    pub trial_heard_y: bool,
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
    /// Revealed outcomes remembered per rung in this session.
    #[serde(default)]
    pub session_results: Vec<AbxRungSummary>,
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
    pub reference_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blind_mode: Option<AbxBlindMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abxy_mode: Option<bool>,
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
    pub restart_on_switch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_boost: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abxy_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_profile: Option<String>,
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
