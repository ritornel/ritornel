//! Ephemeral A/B and blind ABX/ABXY listening test controller.
//!
//! Coordinates instant lossless master playback, background on-demand scratch
//! encoding (Opus, CoreAudio AAC, MP3), sub-sample alignment, ITU-R BS.1770
//! K-weighted loudness matching, codec-error heatmaps, frequency spectra,
//! codec-vs-codec shootouts, blinded trial state, and BLAKE3-signed reports—
//! never touching `library.db`, `server.db`, play counts, Now Playing, or
//! Last.fm scrobbling.

#[cfg(feature = "transcode")]
use std::collections::HashMap;
#[cfg(feature = "transcode")]
use std::fmt::Write as _;
#[cfg(feature = "transcode")]
use std::path::PathBuf;
#[cfg(feature = "transcode")]
use std::sync::Arc;
#[cfg(feature = "transcode")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(feature = "transcode")]
use std::time::Duration;

use ritornel_contract::{
    AbxAction, AbxBlindMode, AbxControlParams, AbxPhase, AbxPrepareParams, AbxProfileInfo, AbxSlot,
    AbxState, AbxSwitchMode, ErrorCode, RpcError,
};
#[cfg(feature = "transcode")]
use ritornel_contract::{
    AbxChoice, AbxDspStats, AbxReveal, AbxRungSummary, AbxSpectrumData, AbxTrackInfo,
    AbxTrialRecord, Id, PlaybackCommandParams,
};
#[cfg(feature = "transcode")]
use ritornel_playback::abx::{
    AbxLossyRung, AbxMaster, AbxOutputStream, AbxPairAnalysis, AbxPlayer, AbxStartConfig,
    AbxSwitchMode as EngineSwitchMode, analyze_pair, binomial_p_value, coin_flip,
};
#[cfg(feature = "transcode")]
use ritornel_playback::{Catalog, FileFacts, Output, Status, VolumeCurve, ranked_copies};
#[cfg(feature = "transcode")]
use ritornel_transcode::{
    Dsp, Encoder, LameEncoder, Mp3, OpusEncoder, Pcm, Profile, Target, Vbr, encode_aac_f32_pcm,
    encode_f32_pcm, probe_aac,
};

#[cfg(feature = "transcode")]
use super::StoreHandles;
use super::{Core, Stores, lock};

/// Default trial count when the client leaves `trialCount` unset.
const DEFAULT_TRIAL_COUNT: u32 = 16;

/// Allowed trial counts for blind ABX sessions.
#[cfg(feature = "transcode")]
const MIN_TRIALS: u32 = 4;
#[cfg(feature = "transcode")]
const MAX_TRIALS: u32 = 40;

/// Maximum aligned lossy rungs kept hot in RAM per active ABX session.
#[cfg(feature = "transcode")]
const MAX_CACHED_RUNGS: usize = 10;

/// Minimum dwell time (ms) after a trial reset before staying on X/Y counts as heard.
#[cfg(feature = "transcode")]
const STAY_HEARD_GRACE_MS: i64 = 200;

/// High-value ladder rungs pre-warmed gently in the background once a track opens.
#[cfg(feature = "transcode")]
const PREWARM_ORDER: &[&str] = &[
    "opus-64", "opus-32", "opus-16", "aac-128", "aac-64", "mp3-128", "mp3-64",
];

#[cfg(feature = "transcode")]
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Built-in lossy ladder preset specification.
struct PresetSpec {
    profile: &'static str,
    label: &'static str,
    codec: &'static str,
    detail: &'static str,
    bitrate_kbps: u32,
    #[cfg(feature = "transcode")]
    extension: &'static str,
}

const PRESETS: &[PresetSpec] = &[
    PresetSpec {
        profile: "opus-16",
        label: "Opus 16",
        codec: "opus",
        detail: "16 kbps VBR",
        bitrate_kbps: 16,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-32",
        label: "Opus 32",
        codec: "opus",
        detail: "32 kbps VBR",
        bitrate_kbps: 32,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-64",
        label: "Opus 64",
        codec: "opus",
        detail: "64 kbps VBR",
        bitrate_kbps: 64,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-96",
        label: "Opus 96",
        codec: "opus",
        detail: "96 kbps VBR",
        bitrate_kbps: 96,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-128",
        label: "Opus 128",
        codec: "opus",
        detail: "128 kbps VBR",
        bitrate_kbps: 128,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-160",
        label: "Opus 160",
        codec: "opus",
        detail: "160 kbps VBR",
        bitrate_kbps: 160,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "opus-192",
        label: "Opus 192",
        codec: "opus",
        detail: "192 kbps VBR",
        bitrate_kbps: 192,
        #[cfg(feature = "transcode")]
        extension: "opus",
    },
    PresetSpec {
        profile: "aac-64",
        label: "AAC 64",
        codec: "aac",
        detail: "64 kbps CVBR",
        bitrate_kbps: 64,
        #[cfg(feature = "transcode")]
        extension: "m4a",
    },
    PresetSpec {
        profile: "aac-96",
        label: "AAC 96",
        codec: "aac",
        detail: "96 kbps CVBR",
        bitrate_kbps: 96,
        #[cfg(feature = "transcode")]
        extension: "m4a",
    },
    PresetSpec {
        profile: "aac-128",
        label: "AAC 128",
        codec: "aac",
        detail: "128 kbps CVBR",
        bitrate_kbps: 128,
        #[cfg(feature = "transcode")]
        extension: "m4a",
    },
    PresetSpec {
        profile: "aac-192",
        label: "AAC 192",
        codec: "aac",
        detail: "192 kbps CVBR",
        bitrate_kbps: 192,
        #[cfg(feature = "transcode")]
        extension: "m4a",
    },
    PresetSpec {
        profile: "aac-256",
        label: "AAC 256",
        codec: "aac",
        detail: "256 kbps CVBR",
        bitrate_kbps: 256,
        #[cfg(feature = "transcode")]
        extension: "m4a",
    },
    PresetSpec {
        profile: "mp3-64",
        label: "MP3 64",
        codec: "mp3",
        detail: "64 kbps CBR",
        bitrate_kbps: 64,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-96",
        label: "MP3 96",
        codec: "mp3",
        detail: "96 kbps CBR",
        bitrate_kbps: 96,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-128",
        label: "MP3 128",
        codec: "mp3",
        detail: "128 kbps CBR",
        bitrate_kbps: 128,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-192",
        label: "MP3 192",
        codec: "mp3",
        detail: "192 kbps CBR",
        bitrate_kbps: 192,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-v2",
        label: "MP3 V2",
        codec: "mp3",
        detail: "~190 kbps VBR",
        bitrate_kbps: 190,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-v0",
        label: "MP3 V0",
        codec: "mp3",
        detail: "~245 kbps VBR",
        bitrate_kbps: 245,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
    PresetSpec {
        profile: "mp3-320",
        label: "MP3 320",
        codec: "mp3",
        detail: "320 kbps CBR",
        bitrate_kbps: 320,
        #[cfg(feature = "transcode")]
        extension: "mp3",
    },
];

#[cfg(feature = "transcode")]
#[derive(Debug, Clone, Copy)]
enum EncodeTarget {
    Transcode(Profile),
    Aac { bitrate_kbps: u16 },
}

#[cfg(feature = "transcode")]
fn encode_target(preset_id: &str) -> Option<EncodeTarget> {
    let target = match preset_id {
        "opus-16" => Target::Opus {
            bitrate_kbps: 16,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-32" => Target::Opus {
            bitrate_kbps: 32,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-64" => Target::Opus {
            bitrate_kbps: 64,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-96" => Target::Opus {
            bitrate_kbps: 96,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-128" => Target::Opus {
            bitrate_kbps: 128,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-160" => Target::Opus {
            bitrate_kbps: 160,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "opus-192" => Target::Opus {
            bitrate_kbps: 192,
            complexity: 10,
            vbr: Vbr::Variable,
        },
        "aac-64" => return Some(EncodeTarget::Aac { bitrate_kbps: 64 }),
        "aac-96" => return Some(EncodeTarget::Aac { bitrate_kbps: 96 }),
        "aac-128" => return Some(EncodeTarget::Aac { bitrate_kbps: 128 }),
        "aac-192" => return Some(EncodeTarget::Aac { bitrate_kbps: 192 }),
        "aac-256" => return Some(EncodeTarget::Aac { bitrate_kbps: 256 }),
        "mp3-64" => Target::Mp3 { mode: Mp3::Cbr(64) },
        "mp3-96" => Target::Mp3 { mode: Mp3::Cbr(96) },
        "mp3-128" => Target::Mp3 {
            mode: Mp3::Cbr(128),
        },
        "mp3-192" => Target::Mp3 {
            mode: Mp3::Cbr(192),
        },
        "mp3-v2" => Target::Mp3 { mode: Mp3::V2 },
        "mp3-v0" => Target::Mp3 { mode: Mp3::V0 },
        "mp3-320" => Target::Mp3 {
            mode: Mp3::Cbr(320),
        },
        _ => return None,
    };
    Some(EncodeTarget::Transcode(Profile {
        target,
        dsp: Dsp::default(),
    }))
}

#[cfg(feature = "transcode")]
#[derive(Debug, Clone, Copy)]
struct SecretTrial {
    choice: AbxChoice,
    x_was: AbxChoice,
    voted_at_ms: i64,
}

#[cfg(feature = "transcode")]
#[derive(Debug, Clone)]
struct CachedRung {
    profile: String,
    rung: AbxLossyRung,
    dsp: AbxDspStats,
}

#[cfg(feature = "transcode")]
#[derive(Debug)]
struct ActiveSession {
    track: AbxTrackInfo,
    master: Arc<AbxMaster>,
    master_path: PathBuf,
    master_facts: FileFacts,
    /// Active target (lossy) profile once ready.
    profile: Option<String>,
    lossy_ready: bool,
    /// Optional shootout reference profile (`None` = Lossless Master).
    reference_profile: Option<String>,
    pending_profile: Option<String>,
    pending_reference_profile: Option<String>,
    dsp: Option<AbxDspStats>,
    analysis: Option<AbxPairAnalysis>,
    player: AbxPlayer,
    /// Hot-cached lossy rungs (most recently used at the end).
    rung_cache: Vec<CachedRung>,
    prewarm_started: bool,
    switch_seq: u64,
    switch_cancel: Option<Arc<AtomicBool>>,
    ref_switch_seq: u64,
    ref_switch_cancel: Option<Arc<AtomicBool>>,
    prewarm_cancel: Arc<AtomicBool>,
    active_slot: AbxSlot,
    switch_mode: AbxSwitchMode,
    restart_on_switch: bool,
    abxy_mode: bool,
    diff_boost: bool,
    loop_from_position_ms: Option<u64>,
    loop_to_position_ms: Option<u64>,
    blind_mode: AbxBlindMode,
    trial_count: u32,
    reveal_each_trial: bool,
    /// Server-side secret: whether slot A holds the Reference stream.
    a_is_lossless: bool,
    /// Server-side secret: whether mystery slot X currently matches A.
    current_x_is_a: bool,
    trial_started_at_ms: i64,
    trial_heard_a: bool,
    trial_heard_b: bool,
    trial_heard_x: bool,
    trial_heard_y: bool,
    trials: Vec<SecretTrial>,
    preference: Option<AbxChoice>,
    revealed: bool,
    session_results: Vec<AbxRungSummary>,
}

#[cfg(feature = "transcode")]
impl ActiveSession {
    fn cancel_background(&mut self) {
        if let Some(cancel) = self.switch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        if let Some(cancel) = self.ref_switch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.pending_profile = None;
        self.pending_reference_profile = None;
        self.prewarm_cancel.store(true, Ordering::Release);
    }

    fn cancel_pending_switch(&mut self) {
        self.switch_seq = self.switch_seq.wrapping_add(1);
        if let Some(cancel) = self.switch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.pending_profile = None;
    }

    fn cancel_pending_ref_switch(&mut self) {
        self.ref_switch_seq = self.ref_switch_seq.wrapping_add(1);
        if let Some(cancel) = self.ref_switch_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.pending_reference_profile = None;
    }

    fn cache_get(&mut self, profile: &str) -> Option<CachedRung> {
        let idx = self.rung_cache.iter().position(|r| r.profile == profile)?;
        let item = self.rung_cache.remove(idx);
        let cloned = item.clone();
        self.rung_cache.push(item);
        Some(cloned)
    }

    fn cache_peek(&self, profile: &str) -> Option<&CachedRung> {
        self.rung_cache.iter().find(|r| r.profile == profile)
    }

    fn cache_insert(&mut self, entry: CachedRung) {
        if let Some(idx) = self
            .rung_cache
            .iter()
            .position(|r| r.profile == entry.profile)
        {
            self.rung_cache.remove(idx);
        }
        self.rung_cache.push(entry);
        while self.rung_cache.len() > MAX_CACHED_RUNGS {
            // Never evict the currently active target or shootout reference.
            if let Some(evict_idx) = self.rung_cache.iter().position(|r| {
                self.profile.as_deref() != Some(r.profile.as_str())
                    && self.reference_profile.as_deref() != Some(r.profile.as_str())
            }) {
                self.rung_cache.remove(evict_idx);
            } else {
                break;
            }
        }
    }

    fn clear_heard(&mut self, now_ms: i64) {
        self.trial_started_at_ms = now_ms;
        self.trial_heard_a = false;
        self.trial_heard_b = false;
        self.trial_heard_x = false;
        self.trial_heard_y = false;
    }

    fn mark_slot_heard(&mut self, slot: AbxSlot) {
        if !self.lossy_ready {
            return;
        }
        match slot {
            AbxSlot::A => self.trial_heard_a = true,
            AbxSlot::B => self.trial_heard_b = true,
            AbxSlot::X => self.trial_heard_x = true,
            AbxSlot::Y => self.trial_heard_y = true,
            AbxSlot::Diff => {}
        }
    }

    fn touch_playing_audition(&mut self, now_ms: i64) {
        if self.lossy_ready
            && self.player.is_playing()
            && now_ms >= self.trial_started_at_ms.saturating_add(STAY_HEARD_GRACE_MS)
        {
            self.mark_slot_heard(self.active_slot);
        }
    }

    fn recompute_analysis(&mut self) {
        let Some(target_id) = self.profile.as_deref() else {
            self.analysis = None;
            return;
        };
        let computed = match self.reference_profile.as_deref() {
            None => self.cache_peek(target_id).map(|target_cached| {
                (
                    target_cached.rung.analysis().clone(),
                    target_cached.rung.dsp_report().residual_rms_db,
                )
            }),
            Some(ref_id) => match (self.cache_peek(ref_id), self.cache_peek(target_id)) {
                (Some(ref_cached), Some(target_cached)) => {
                    let pair = analyze_pair(
                        ref_cached.rung.pcm(),
                        target_cached.rung.pcm(),
                        self.master.spec(),
                    );
                    let res_db = pair.residual_rms_db;
                    Some((pair, res_db))
                }
                _ => None,
            },
        };
        if let Some((pair, res_db)) = computed {
            if let Some(dsp) = &mut self.dsp {
                dsp.residual_rms_db = res_db;
            }
            self.analysis = Some(pair);
        }
    }

    fn record_session_result(&mut self) {
        let total = u32::try_from(self.trials.len()).unwrap_or(0);
        if total < MIN_TRIALS {
            return;
        }
        let Some(profile) = self.profile.clone() else {
            return;
        };
        let correct =
            u32::try_from(self.trials.iter().filter(|t| t.choice == t.x_was).count()).unwrap_or(0);
        let entry = AbxRungSummary {
            profile: profile.clone(),
            reference_profile: self.reference_profile.clone(),
            correct_count: correct,
            total_count: total,
            p_value: binomial_p_value(correct, total),
        };
        if let Some(existing) = self
            .session_results
            .iter_mut()
            .find(|r| r.profile == profile && r.reference_profile == self.reference_profile)
        {
            *existing = entry;
        } else {
            self.session_results.push(entry);
        }
    }

    fn reset_blind_state(
        &mut self,
        entropy: &dyn ritornel_engine::Entropy,
        now_ms: i64,
    ) -> Result<(), RpcError> {
        self.a_is_lossless = match self.blind_mode {
            AbxBlindMode::Classic => true,
            AbxBlindMode::DoubleBlind => {
                coin_flip(entropy).map_err(|e| RpcError::new(ErrorCode::Internal, e.message))?
            }
        };
        self.current_x_is_a =
            coin_flip(entropy).map_err(|e| RpcError::new(ErrorCode::Internal, e.message))?;
        self.trials.clear();
        self.preference = None;
        self.revealed = false;
        self.clear_heard(now_ms);
        if self.active_slot == AbxSlot::Y && !self.abxy_mode {
            self.active_slot = AbxSlot::X;
        }
        self.player
            .switch_stream(self.slot_output_stream(self.active_slot));
        if self.player.is_playing() {
            self.mark_slot_heard(self.active_slot);
        }
        Ok(())
    }

    /// Hot-swaps the active target (lossy) bitrate in place, preserving playback,
    /// playhead position, loop region, active slot, switch mode, and volume.
    fn apply_hot_swap(
        &mut self,
        entry: CachedRung,
        entropy: &dyn ritornel_engine::Entropy,
        now_ms: i64,
    ) -> Result<(), RpcError> {
        let was_first = !self.lossy_ready;
        // Avoid pitting a codec against itself if the user picked the shootout ref.
        if self.reference_profile.as_deref() == Some(entry.profile.as_str()) {
            self.reference_profile = None;
            self.player.swap_reference(self.master.pcm_arc());
        }
        self.player.swap_lossy(&entry.rung);
        self.profile = Some(entry.profile);
        self.lossy_ready = true;
        self.dsp = Some(entry.dsp);
        self.pending_profile = None;
        self.switch_cancel = None;
        self.recompute_analysis();

        if was_first {
            self.clear_heard(now_ms);
            if self.blind_mode == AbxBlindMode::DoubleBlind {
                self.player
                    .switch_stream(self.slot_output_stream(self.active_slot));
            }
            if self.player.is_playing() {
                self.mark_slot_heard(self.active_slot);
            }
        } else if !self.trials.is_empty() || self.revealed {
            self.reset_blind_state(entropy, now_ms)?;
        }
        Ok(())
    }

    /// Hot-swaps Stream 0 (Reference) to either Lossless Master (`None`) or a
    /// cached shootout codec rung (`Some(entry)`).
    fn apply_reference_swap(
        &mut self,
        entry: Option<CachedRung>,
        entropy: &dyn ritornel_engine::Entropy,
        now_ms: i64,
    ) -> Result<(), RpcError> {
        match entry {
            None => {
                self.reference_profile = None;
                self.player.swap_reference(self.master.pcm_arc());
            }
            Some(cached) => {
                self.reference_profile = Some(cached.profile);
                self.player.swap_reference(cached.rung.pcm_arc());
            }
        }
        self.pending_reference_profile = None;
        self.ref_switch_cancel = None;
        self.recompute_analysis();
        if !self.trials.is_empty() || self.revealed {
            self.reset_blind_state(entropy, now_ms)?;
        }
        Ok(())
    }

    fn slot_output_stream(&self, slot: AbxSlot) -> AbxOutputStream {
        let is_ref = match slot {
            AbxSlot::A => self.a_is_lossless,
            AbxSlot::B => !self.a_is_lossless,
            AbxSlot::X => {
                if self.current_x_is_a {
                    self.a_is_lossless
                } else {
                    !self.a_is_lossless
                }
            }
            AbxSlot::Y => {
                if self.current_x_is_a {
                    !self.a_is_lossless
                } else {
                    self.a_is_lossless
                }
            }
            AbxSlot::Diff => return AbxOutputStream::Diff,
        };
        if is_ref {
            AbxOutputStream::Reference
        } else {
            AbxOutputStream::Target
        }
    }

    fn diff_allowed(&self) -> bool {
        self.lossy_ready && (self.trials.is_empty() || self.revealed)
    }

    fn build_report(&self, available_profiles: &[AbxProfileInfo]) -> String {
        let total = u32::try_from(self.trials.len()).unwrap_or(0);
        let correct =
            u32::try_from(self.trials.iter().filter(|t| t.choice == t.x_was).count()).unwrap_or(0);
        let p_value = binomial_p_value(correct, total);
        let pct = if total > 0 {
            (f64::from(correct) * 100.0 / f64::from(total)).round() as u32
        } else {
            0
        };

        let profile_label = |id: &str| -> String {
            available_profiles
                .iter()
                .find(|p| p.profile == id)
                .map_or_else(|| id.to_owned(), |p| format!("{} ({})", p.label, p.detail))
        };

        let ref_desc = match &self.reference_profile {
            Some(id) => profile_label(id),
            None => {
                let mut s = format!("Lossless {}", self.track.master_codec);
                if let Some(bits) = self.track.master_bits {
                    let _ = write!(s, " {bits}-bit");
                }
                let _ = write!(s, " / {} Hz", self.track.master_sample_rate_hz);
                s
            }
        };
        let tgt_desc = self
            .profile
            .as_deref()
            .map(profile_label)
            .unwrap_or_else(|| "Target".to_owned());

        let mut body = String::new();
        let _ = writeln!(body, "Ritornel Blind ABX Verification Log");
        let _ = writeln!(body, "===================================");
        match &self.track.album {
            Some(alb) if !alb.is_empty() => {
                let _ = writeln!(
                    body,
                    "Track: {} — {} ({alb})",
                    self.track.title, self.track.artist
                );
            }
            _ => {
                let _ = writeln!(body, "Track: {} — {}", self.track.title, self.track.artist);
            }
        }
        let _ = writeln!(body, "Reference: {ref_desc}");
        let _ = writeln!(body, "Target:    {tgt_desc}");
        if let Some(dsp) = &self.dsp {
            let _ = writeln!(
                body,
                "Encoder:   {} ({} kbps actual)",
                dsp.encoder_label, dsp.lossy_bitrate_kbps
            );
            let _ = writeln!(
                body,
                "DSP:       {} Hz {} ch | Lag {:+.2} smp (r = {:.4}) | \
                 K-weighted LUFS Δ {:+.2} dB | Residual {:.1} dB",
                dsp.output_sample_rate_hz,
                dsp.output_channels,
                dsp.alignment_lag_samples,
                dsp.alignment_correlation,
                dsp.loudness_delta_db,
                dsp.residual_rms_db,
            );
        }
        let blind = match self.blind_mode {
            AbxBlindMode::Classic => "Classic",
            AbxBlindMode::DoubleBlind => "Double-Blind",
        };
        let proto = if self.abxy_mode { "ABXY" } else { "ABX" };
        let switch = match self.switch_mode {
            AbxSwitchMode::Seamless => "Seamless (5 ms cosine)",
            AbxSwitchMode::Gap => "Switch gap (25+40+25 ms)",
        };
        let restart = if self.restart_on_switch { "On" } else { "Off" };
        let loop_str = match (self.loop_from_position_ms, self.loop_to_position_ms) {
            (Some(s), Some(e)) => format!("{}–{}", format_clock(s), format_clock(e)),
            _ => "Full track".to_owned(),
        };
        let _ = writeln!(
            body,
            "Protocol:  {blind} {proto} | {switch} | \
             Restart on switch: {restart} | Loop: {loop_str}"
        );
        if self.blind_mode == AbxBlindMode::DoubleBlind {
            let unmask = if self.a_is_lossless {
                "A = Reference, B = Target"
            } else {
                "A = Target, B = Reference"
            };
            let _ = writeln!(body, "Unmask:    {unmask}");
        }
        let _ = writeln!(body);
        let _ = writeln!(body, "Trials:");
        let mut running_ok = 0_u32;
        for (idx, t) in self.trials.iter().enumerate() {
            let n = u32::try_from(idx + 1).unwrap_or(u32::MAX);
            let ok = t.choice == t.x_was;
            if ok {
                running_ok += 1;
            }
            let cum_p = binomial_p_value(running_ok, n);
            let ts = format_utc_ms(t.voted_at_ms);
            let x_str = if t.x_was == AbxChoice::A { "A" } else { "B" };
            let c_str = if t.choice == AbxChoice::A { "A" } else { "B" };
            let mark = if ok { "OK" } else { "MISS" };
            let _ = writeln!(
                body,
                "  #{n:>2} [{ts}] X={x_str}  Vote={c_str}  \
                 {mark:<4}  ({running_ok}/{n}, p={cum_p:.4})"
            );
        }
        let _ = writeln!(body);
        let _ = writeln!(
            body,
            "Result: {correct} / {total} ({pct}%) | p = {p_value:.6}"
        );

        let digest = blake3::hash(body.as_bytes()).to_hex();
        let short_sig = digest.as_str().get(..32).unwrap_or(digest.as_str());
        let _ = writeln!(body, "BLAKE3: {short_sig}");
        body
    }

    fn snapshot(&self, available_profiles: Vec<AbxProfileInfo>) -> AbxState {
        let trials = self
            .trials
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let show = self.revealed || self.reveal_each_trial;
                AbxTrialRecord {
                    trial: u32::try_from(idx + 1).unwrap_or(u32::MAX),
                    choice: t.choice,
                    x_was: show.then_some(t.x_was),
                    correct: show.then_some(t.choice == t.x_was),
                    voted_at_ms: u64::try_from(t.voted_at_ms.max(0)).ok(),
                }
            })
            .collect();

        let reveal = self.revealed.then(|| {
            let total = u32::try_from(self.trials.len()).unwrap_or(0);
            let correct = u32::try_from(self.trials.iter().filter(|t| t.choice == t.x_was).count())
                .unwrap_or(0);
            AbxReveal {
                a_is_lossless: self.a_is_lossless,
                correct_count: correct,
                total_count: total,
                p_value: binomial_p_value(correct, total),
                report_text: self.build_report(&available_profiles),
            }
        });

        let cached_profiles = self.rung_cache.iter().map(|r| r.profile.clone()).collect();
        let (diff_heatmap, hotspots_ms, spectrum) = match &self.analysis {
            Some(a) => {
                // Hide directional spectrum while unrevealed in Double-Blind mode.
                let show_spec = self.blind_mode == AbxBlindMode::Classic || self.revealed;
                let spec = show_spec.then(|| AbxSpectrumData {
                    reference_db: a.spectrum.reference_db.clone(),
                    target_db: a.spectrum.target_db.clone(),
                    diff_db: a.spectrum.diff_db.clone(),
                    min_hz: a.spectrum.min_hz,
                    max_hz: a.spectrum.max_hz,
                });
                (a.diff_heatmap.clone(), a.hotspots_ms.clone(), spec)
            }
            None => (Vec::new(), Vec::new(), None),
        };

        AbxState {
            phase: AbxPhase::Ready,
            error: None,
            track: Some(self.track.clone()),
            profile: self.profile.clone(),
            lossy_ready: self.lossy_ready,
            reference_profile: self.reference_profile.clone(),
            pending_profile: self.pending_profile.clone(),
            pending_reference_profile: self.pending_reference_profile.clone(),
            cached_profiles,
            available_profiles,
            dsp: self.dsp.clone(),
            waveform: self.player.waveform().to_vec(),
            diff_heatmap,
            hotspots_ms,
            spectrum,
            playing: self.player.is_playing(),
            position_ms: self.player.position_ms(),
            duration_ms: self.player.duration_ms(),
            active_slot: self.active_slot,
            switch_mode: self.switch_mode,
            restart_on_switch: self.restart_on_switch,
            abxy_mode: self.abxy_mode,
            diff_boost: self.diff_boost,
            trial_heard_a: self.trial_heard_a,
            trial_heard_b: self.trial_heard_b,
            trial_heard_x: self.trial_heard_x,
            trial_heard_y: self.trial_heard_y,
            loop_from_position_ms: self.loop_from_position_ms,
            loop_to_position_ms: self.loop_to_position_ms,
            volume: f64::from(self.player.volume()),
            blind_mode: self.blind_mode,
            trial_count: self.trial_count,
            reveal_each_trial: self.reveal_each_trial,
            trials,
            preference: self.preference,
            reveal,
            session_results: self.session_results.clone(),
        }
    }
}

#[derive(Debug)]
enum Stage {
    Idle,
    #[cfg(feature = "transcode")]
    Preparing {
        track: AbxTrackInfo,
        profile: String,
        blind_mode: AbxBlindMode,
        abxy_mode: bool,
        trial_count: u32,
        reveal_each_trial: bool,
        cancel: Arc<AtomicBool>,
    },
    #[cfg(feature = "transcode")]
    Ready(Box<ActiveSession>),
    #[cfg(feature = "transcode")]
    Failed {
        track: Option<AbxTrackInfo>,
        profile: Option<String>,
        message: String,
        blind_mode: AbxBlindMode,
        abxy_mode: bool,
        trial_count: u32,
        reveal_each_trial: bool,
    },
}

/// Server-wide ephemeral ABX session slot (at most one active test at a time).
#[derive(Debug)]
pub(crate) struct AbxManager {
    generation: u64,
    stage: Stage,
}

impl Default for AbxManager {
    fn default() -> Self {
        Self {
            generation: 0,
            stage: Stage::Idle,
        }
    }
}

impl AbxManager {
    fn cancel_and_clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        #[cfg(feature = "transcode")]
        match &mut self.stage {
            Stage::Preparing { cancel, .. } => cancel.store(true, Ordering::Release),
            Stage::Ready(session) => session.cancel_background(),
            Stage::Idle | Stage::Failed { .. } => {}
        }
        self.stage = Stage::Idle;
    }

    fn empty_state(phase: AbxPhase, available_profiles: Vec<AbxProfileInfo>) -> AbxState {
        AbxState {
            phase,
            error: None,
            track: None,
            profile: None,
            lossy_ready: false,
            reference_profile: None,
            pending_profile: None,
            pending_reference_profile: None,
            cached_profiles: Vec::new(),
            available_profiles,
            dsp: None,
            waveform: Vec::new(),
            diff_heatmap: Vec::new(),
            hotspots_ms: Vec::new(),
            spectrum: None,
            playing: false,
            position_ms: 0,
            duration_ms: 0,
            active_slot: AbxSlot::A,
            switch_mode: AbxSwitchMode::Seamless,
            restart_on_switch: false,
            abxy_mode: false,
            diff_boost: false,
            trial_heard_a: false,
            trial_heard_b: false,
            trial_heard_x: false,
            trial_heard_y: false,
            loop_from_position_ms: None,
            loop_to_position_ms: None,
            volume: 1.0,
            blind_mode: AbxBlindMode::Classic,
            trial_count: DEFAULT_TRIAL_COUNT,
            reveal_each_trial: false,
            trials: Vec::new(),
            preference: None,
            reveal: None,
            session_results: Vec::new(),
        }
    }

    fn snapshot(&self, available_profiles: Vec<AbxProfileInfo>) -> AbxState {
        match &self.stage {
            Stage::Idle => Self::empty_state(AbxPhase::Idle, available_profiles),
            #[cfg(feature = "transcode")]
            Stage::Preparing {
                track,
                profile,
                blind_mode,
                abxy_mode,
                trial_count,
                reveal_each_trial,
                ..
            } => AbxState {
                track: Some(track.clone()),
                pending_profile: Some(profile.clone()),
                blind_mode: *blind_mode,
                abxy_mode: *abxy_mode,
                trial_count: *trial_count,
                reveal_each_trial: *reveal_each_trial,
                ..Self::empty_state(AbxPhase::Preparing, available_profiles)
            },
            #[cfg(feature = "transcode")]
            Stage::Ready(session) => session.snapshot(available_profiles),
            #[cfg(feature = "transcode")]
            Stage::Failed {
                track,
                profile,
                message,
                blind_mode,
                abxy_mode,
                trial_count,
                reveal_each_trial,
            } => AbxState {
                error: Some(message.clone()),
                track: track.clone(),
                profile: profile.clone(),
                blind_mode: *blind_mode,
                abxy_mode: *abxy_mode,
                trial_count: *trial_count,
                reveal_each_trial: *reveal_each_trial,
                ..Self::empty_state(AbxPhase::Failed, available_profiles)
            },
        }
    }
}

impl Core {
    /// Stops any active ABX audio stream or in-flight encode on server shutdown.
    pub(crate) fn close_abx(&self) {
        lock(&self.abx).cancel_and_clear();
    }

    /// Returns the built-in ABX ladder presets annotated with encoder availability.
    fn abx_profiles(&self) -> Vec<AbxProfileInfo> {
        #[cfg(feature = "transcode")]
        let (has_opus, has_mp3, has_aac) = {
            let (opus, mp3) = self.transcodes().map_or((false, false), |t| {
                let opus = t.encoders.iter().any(|e| e.family == "opusenc");
                let mp3 = t.encoders.iter().any(|e| e.family == "lame");
                (opus, mp3)
            });
            (opus, mp3, probe_aac().is_some())
        };
        #[cfg(not(feature = "transcode"))]
        let (has_opus, has_mp3, has_aac) = (false, false, false);

        PRESETS
            .iter()
            .map(|p| AbxProfileInfo {
                profile: p.profile.to_owned(),
                label: p.label.to_owned(),
                codec: p.codec.to_owned(),
                detail: p.detail.to_owned(),
                bitrate_kbps: p.bitrate_kbps,
                available: match p.codec {
                    "opus" => has_opus,
                    "aac" => has_aac,
                    "mp3" => has_mp3,
                    _ => false,
                },
            })
            .collect()
    }

    #[cfg(feature = "transcode")]
    fn encoder_label_for(&self, target: EncodeTarget, fallback: &str) -> String {
        match target {
            EncodeTarget::Aac { .. } => probe_aac()
                .map(|id| format!("{} {}", id.family, id.version))
                .unwrap_or_else(|| "CoreAudio AAC".to_owned()),
            EncodeTarget::Transcode(prof) => self
                .transcodes()
                .and_then(|t| {
                    t.encoder(prof.target)
                        .map(|(_, id)| format!("{} {}", id.family, id.version))
                })
                .unwrap_or_else(|| fallback.to_owned()),
        }
    }

    pub(super) fn abx_get(&self) -> AbxState {
        let profiles = self.abx_profiles();
        #[cfg(feature = "transcode")]
        {
            let now_ms = self.clock.now_ms();
            let mut mgr = lock(&self.abx);
            if let Stage::Ready(session) = &mut mgr.stage {
                session.touch_playing_audition(now_ms);
            }
            mgr.snapshot(profiles)
        }
        #[cfg(not(feature = "transcode"))]
        {
            lock(&self.abx).snapshot(profiles)
        }
    }

    pub(super) fn abx_prepare(
        &self,
        stores: &Stores,
        params: &AbxPrepareParams,
    ) -> Result<AbxState, RpcError> {
        let Some(output) = self.services.abx_output else {
            return Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server has no audio output for ABX playback",
            ));
        };
        let curve = self.services.abx_curve;
        let profiles = self.abx_profiles();

        #[cfg(not(feature = "transcode"))]
        {
            let _ = (stores, params, output, curve, profiles);
            Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server was built without transcoding",
            ))
        }

        #[cfg(feature = "transcode")]
        {
            let chosen_profile = match params.profile.as_deref() {
                Some(id) => {
                    let info = profiles.iter().find(|p| p.profile == id).ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, format!("unknown ABX profile `{id}`"))
                    })?;
                    if !info.available {
                        return Err(RpcError::new(
                            ErrorCode::Unavailable,
                            format!("encoder for {} is not installed on this server", info.label),
                        ));
                    }
                    info.profile.clone()
                }
                None => profiles
                    .iter()
                    .find(|p| p.profile == "opus-128" && p.available)
                    .or_else(|| {
                        profiles
                            .iter()
                            .find(|p| p.profile == "aac-128" && p.available)
                    })
                    .or_else(|| {
                        profiles
                            .iter()
                            .find(|p| p.profile == "mp3-192" && p.available)
                    })
                    .or_else(|| profiles.iter().find(|p| p.available))
                    .map(|p| p.profile.clone())
                    .ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::Unavailable,
                            "install `opusenc` or `lame` on this machine to run blind ABX tests",
                        )
                    })?,
            };

            let preset_spec = PRESETS
                .iter()
                .find(|p| p.profile == chosen_profile)
                .ok_or_else(|| RpcError::new(ErrorCode::Invalid, "unknown ABX profile"))?;
            let enc_target = encode_target(&chosen_profile)
                .ok_or_else(|| RpcError::new(ErrorCode::Invalid, "unknown ABX profile"))?;
            let encoder_label = self.encoder_label_for(enc_target, preset_spec.codec);
            let extension = preset_spec.extension;
            let temp_dir = self
                .dir
                .cache()
                .map(|c| c.join("tmp"))
                .unwrap_or_else(|_| std::env::temp_dir());
            let now_ms = self.clock.now_ms();

            // Fast path: switching bitrates on the SAME already-prepared track.
            // Keeps playback, playhead, loop region, active slot, and switch mode
            // uninterrupted—instant on cache hit, background hot-swap on miss.
            {
                let mut mgr = lock(&self.abx);
                let gen_id = mgr.generation;
                if let Stage::Ready(session) = &mut mgr.stage
                    && session.track.track_id == params.track_id
                {
                    if let Some(mode) = params.blind_mode {
                        session.blind_mode = mode;
                    }
                    if let Some(abxy) = params.abxy_mode {
                        session.abxy_mode = abxy;
                    }
                    if let Some(count) = params.trial_count {
                        session.trial_count = count.clamp(MIN_TRIALS, MAX_TRIALS);
                    }
                    if let Some(reveal_each) = params.reveal_each_trial {
                        session.reveal_each_trial = reveal_each;
                    }

                    if session.profile.as_deref() == Some(chosen_profile.as_str()) {
                        session.cancel_pending_switch();
                        return Ok(mgr.snapshot(profiles));
                    }

                    if let Some(cached) = session.cache_get(&chosen_profile) {
                        session.cancel_pending_switch();
                        session.apply_hot_swap(cached, &*self.entropy, now_ms)?;
                        return Ok(mgr.snapshot(profiles));
                    }

                    // Cache miss: pause pre-warmer, keep live audio playing, encode
                    // from our already-decoded RAM master at foreground priority.
                    session.cancel_pending_switch();
                    session.prewarm_cancel.store(true, Ordering::Release);
                    let switch_seq = session.switch_seq;
                    let cancel = Arc::new(AtomicBool::new(false));
                    session.switch_cancel = Some(Arc::clone(&cancel));
                    session.pending_profile = Some(chosen_profile.clone());

                    let master = Arc::clone(&session.master);
                    let master_path = session.master_path.clone();
                    let master_facts = session.master_facts;
                    let snapshot = mgr.snapshot(profiles.clone());
                    drop(mgr);

                    if let Some(core) = self.me.upgrade() {
                        spawn_target_encode(TargetEncodeJob {
                            core,
                            gen_id,
                            switch_seq,
                            chosen_profile,
                            master,
                            master_path,
                            master_facts,
                            target: enc_target,
                            extension,
                            temp_dir,
                            profiles,
                            cancel,
                            encoder_label,
                        });
                    }
                    return Ok(snapshot);
                }
            }

            let (track_info, master_path, master_facts) =
                self.resolve_abx_master(stores, params.track_id)?;

            let blind_mode = params.blind_mode.unwrap_or(AbxBlindMode::Classic);
            let abxy_mode = params.abxy_mode.unwrap_or(false);
            let trial_count = params
                .trial_count
                .unwrap_or(DEFAULT_TRIAL_COUNT)
                .clamp(MIN_TRIALS, MAX_TRIALS);
            let reveal_each_trial = params.reveal_each_trial.unwrap_or(false);

            // Inspect the local player before deciding whether to pause up front:
            // if it is already playing this exact track in Classic mode, keep it
            // running uninterrupted during decode and take over inside the exact
            // same audio callback for a 0.00 ms, ±0-sample handoff.
            let (initial_volume, initial_position_ms, was_playing_same_track, live_spec) =
                self.own_handoff_for_abx(params.track_id);
            let attempt_live_takeover =
                blind_mode == AbxBlindMode::Classic && was_playing_same_track;
            let handles = stores.handles();
            if !attempt_live_takeover {
                self.pause_own_with_handles(&handles);
            }

            let cancel = Arc::new(AtomicBool::new(false));
            let gen_id = {
                let mut mgr = lock(&self.abx);
                mgr.cancel_and_clear();
                let gen_id = mgr.generation;
                mgr.stage = Stage::Preparing {
                    track: track_info.clone(),
                    profile: chosen_profile.clone(),
                    blind_mode,
                    abxy_mode,
                    trial_count,
                    reveal_each_trial,
                    cancel: Arc::clone(&cancel),
                };
                gen_id
            };

            let snapshot = lock(&self.abx).snapshot(profiles.clone());

            let Some(core) = self.me.upgrade() else {
                return Ok(snapshot);
            };

            let track_id = params.track_id;
            // Stage 1 (~40 ms): decode master and seamlessly take over live
            // playback (or open standalone Lossless playback); Stage 2 encodes
            // the initial lossy rung in the background and hot-swaps.
            let _ = std::thread::Builder::new()
                .name("ritornel-abx-prep".to_owned())
                .spawn(move || {
                    let decoded = decode_master_and_start(MasterStartJob {
                        core: &core,
                        handles: &handles,
                        track_id,
                        master_path: &master_path,
                        master_facts,
                        output: &output,
                        live_spec,
                        curve,
                        initial_volume,
                        initial_position_ms,
                        attempt_live_takeover,
                        auto_play: blind_mode == AbxBlindMode::Classic && was_playing_same_track,
                        blind_mode,
                        cancel: &cancel,
                    });

                    let next_encode = {
                        let mut mgr = lock(&core.abx);
                        if mgr.generation != gen_id || cancel.load(Ordering::Acquire) {
                            return;
                        }
                        match decoded {
                            Ok((master, player, a_is_lossless, current_x_is_a)) => {
                                let switch_cancel = Arc::new(AtomicBool::new(false));
                                let prewarm_cancel = Arc::new(AtomicBool::new(false));
                                let started_ms = core.clock.now_ms();
                                mgr.stage = Stage::Ready(Box::new(ActiveSession {
                                    track: track_info,
                                    master: Arc::clone(&master),
                                    master_path: master_path.clone(),
                                    master_facts,
                                    profile: None,
                                    lossy_ready: false,
                                    reference_profile: None,
                                    pending_profile: Some(chosen_profile.clone()),
                                    pending_reference_profile: None,
                                    dsp: None,
                                    analysis: None,
                                    player,
                                    rung_cache: Vec::new(),
                                    prewarm_started: false,
                                    switch_seq: 1,
                                    switch_cancel: Some(Arc::clone(&switch_cancel)),
                                    ref_switch_seq: 0,
                                    ref_switch_cancel: None,
                                    prewarm_cancel,
                                    active_slot: AbxSlot::A,
                                    switch_mode: AbxSwitchMode::Seamless,
                                    restart_on_switch: false,
                                    abxy_mode,
                                    diff_boost: false,
                                    loop_from_position_ms: None,
                                    loop_to_position_ms: None,
                                    blind_mode,
                                    trial_count,
                                    reveal_each_trial,
                                    a_is_lossless,
                                    current_x_is_a,
                                    trial_started_at_ms: started_ms,
                                    trial_heard_a: false,
                                    trial_heard_b: false,
                                    trial_heard_x: false,
                                    trial_heard_y: false,
                                    trials: Vec::new(),
                                    preference: None,
                                    revealed: false,
                                    session_results: Vec::new(),
                                }));
                                Some((master, switch_cancel))
                            }
                            Err(message) => {
                                mgr.stage = Stage::Failed {
                                    track: Some(track_info),
                                    profile: Some(chosen_profile.clone()),
                                    message,
                                    blind_mode,
                                    abxy_mode,
                                    trial_count,
                                    reveal_each_trial,
                                };
                                None
                            }
                        }
                    };

                    if let Some((master, switch_cancel)) = next_encode {
                        run_target_encode(TargetEncodeJob {
                            core,
                            gen_id,
                            switch_seq: 1,
                            chosen_profile,
                            master,
                            master_path,
                            master_facts,
                            target: enc_target,
                            extension,
                            temp_dir,
                            profiles,
                            cancel: switch_cancel,
                            encoder_label,
                        });
                    }
                });

            Ok(snapshot)
        }
    }

    pub(super) fn abx_control(&self, params: &AbxControlParams) -> Result<AbxState, RpcError> {
        let profiles = self.abx_profiles();
        let mut mgr = lock(&self.abx);

        if params.action == AbxAction::Close {
            mgr.cancel_and_clear();
            return Ok(mgr.snapshot(profiles));
        }

        #[cfg(not(feature = "transcode"))]
        {
            Err(RpcError::new(
                ErrorCode::Unsupported,
                "this server was built without transcoding",
            ))
        }

        #[cfg(feature = "transcode")]
        {
            let now_ms = self.clock.now_ms();
            let gen_id = mgr.generation;
            let Stage::Ready(session) = &mut mgr.stage else {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "no prepared ABX session is active",
                ));
            };

            match params.action {
                AbxAction::Play => {
                    if !session.lossy_ready && session.blind_mode == AbxBlindMode::DoubleBlind {
                        return Err(RpcError::new(
                            ErrorCode::Conflict,
                            "waiting for the initial lossy rung before Double-Blind playback",
                        ));
                    }
                    session.player.set_playing(true);
                    session.mark_slot_heard(session.active_slot);
                }
                AbxAction::Pause => session.player.set_playing(false),
                AbxAction::TogglePlay => {
                    let next = !session.player.is_playing();
                    if next
                        && !session.lossy_ready
                        && session.blind_mode == AbxBlindMode::DoubleBlind
                    {
                        return Err(RpcError::new(
                            ErrorCode::Conflict,
                            "waiting for the initial lossy rung before Double-Blind playback",
                        ));
                    }
                    session.player.set_playing(next);
                    if next {
                        session.mark_slot_heard(session.active_slot);
                    }
                }
                AbxAction::Switch => {
                    let slot = params.slot.ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::Invalid,
                            "switch requires `slot` (a, b, x, y, or diff)",
                        )
                    })?;
                    if slot != AbxSlot::A && !session.lossy_ready {
                        return Err(RpcError::new(
                            ErrorCode::Conflict,
                            "still encoding the initial lossy rung",
                        ));
                    }
                    if slot == AbxSlot::Y && !session.abxy_mode {
                        return Err(RpcError::new(
                            ErrorCode::Invalid,
                            "slot Y requires ABXY mode",
                        ));
                    }
                    if slot == AbxSlot::Diff && !session.diff_allowed() {
                        return Err(RpcError::new(
                            ErrorCode::Conflict,
                            "difference monitor is locked during active blind trials",
                        ));
                    }
                    session.active_slot = slot;
                    session
                        .player
                        .switch_stream(session.slot_output_stream(slot));
                    if session.player.is_playing() {
                        session.mark_slot_heard(slot);
                    }
                }
                AbxAction::Seek => {
                    let pos = params.position_ms.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "seek requires `positionMs`")
                    })?;
                    session.player.seek_ms(pos);
                }
                AbxAction::SetLoop => {
                    let from = params.loop_from_position_ms;
                    let to = params.loop_to_position_ms;
                    match (from, to) {
                        (Some(s), Some(e)) if e > s => {
                            let dur = session.player.duration_ms();
                            let s = s.min(dur);
                            let e = e.min(dur);
                            if e > s {
                                session.loop_from_position_ms = Some(s);
                                session.loop_to_position_ms = Some(e);
                                session.player.set_loop_ms(Some(s), Some(e));
                            } else {
                                session.loop_from_position_ms = None;
                                session.loop_to_position_ms = None;
                                session.player.set_loop_ms(None, None);
                            }
                        }
                        _ => {
                            session.loop_from_position_ms = None;
                            session.loop_to_position_ms = None;
                            session.player.set_loop_ms(None, None);
                        }
                    }
                }
                AbxAction::SetSwitchMode => {
                    let mode = params.switch_mode.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "set_switch_mode requires `switchMode`")
                    })?;
                    session.switch_mode = mode;
                    session.player.set_switch_mode(match mode {
                        AbxSwitchMode::Seamless => EngineSwitchMode::Seamless,
                        AbxSwitchMode::Gap => EngineSwitchMode::Gap,
                    });
                }
                AbxAction::SetRestartOnSwitch => {
                    let restart = params.restart_on_switch.ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::Invalid,
                            "set_restart_on_switch requires `restartOnSwitch`",
                        )
                    })?;
                    session.restart_on_switch = restart;
                    session.player.set_restart_on_switch(restart);
                }
                AbxAction::SetDiffBoost => {
                    let boost = params.diff_boost.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "set_diff_boost requires `diffBoost`")
                    })?;
                    session.diff_boost = boost;
                    session.player.set_diff_boost(boost);
                }
                AbxAction::SetAbxy => {
                    let abxy = params.abxy_mode.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "set_abxy requires `abxyMode`")
                    })?;
                    session.abxy_mode = abxy;
                    if !abxy && session.active_slot == AbxSlot::Y {
                        session.active_slot = AbxSlot::X;
                        session
                            .player
                            .switch_stream(session.slot_output_stream(AbxSlot::X));
                    }
                }
                AbxAction::SetReference => {
                    let requested = params.reference_profile.clone();
                    match requested {
                        None => {
                            session.cancel_pending_ref_switch();
                            session.apply_reference_swap(None, &*self.entropy, now_ms)?;
                        }
                        Some(ref_id) => {
                            if session.profile.as_deref() == Some(ref_id.as_str()) {
                                return Err(RpcError::new(
                                    ErrorCode::Invalid,
                                    "choose a different codec than the active target",
                                ));
                            }
                            let info =
                                profiles
                                    .iter()
                                    .find(|p| p.profile == ref_id)
                                    .ok_or_else(|| {
                                        RpcError::new(
                                            ErrorCode::Invalid,
                                            format!("unknown ABX profile `{ref_id}`"),
                                        )
                                    })?;
                            if !info.available {
                                return Err(RpcError::new(
                                    ErrorCode::Unavailable,
                                    format!(
                                        "encoder for {} is not installed on this server",
                                        info.label
                                    ),
                                ));
                            }
                            if session.reference_profile.as_deref() == Some(ref_id.as_str()) {
                                session.cancel_pending_ref_switch();
                                return Ok(mgr.snapshot(profiles));
                            }
                            if let Some(cached) = session.cache_get(&ref_id) {
                                session.cancel_pending_ref_switch();
                                session.apply_reference_swap(
                                    Some(cached),
                                    &*self.entropy,
                                    now_ms,
                                )?;
                            } else {
                                let preset_spec =
                                    PRESETS.iter().find(|p| p.profile == ref_id).ok_or_else(
                                        || RpcError::new(ErrorCode::Invalid, "unknown ABX profile"),
                                    )?;
                                let enc_target = encode_target(&ref_id).ok_or_else(|| {
                                    RpcError::new(ErrorCode::Invalid, "unknown ABX profile")
                                })?;
                                let encoder_label =
                                    self.encoder_label_for(enc_target, preset_spec.codec);
                                let extension = preset_spec.extension;
                                let temp_dir = self
                                    .dir
                                    .cache()
                                    .map(|c| c.join("tmp"))
                                    .unwrap_or_else(|_| std::env::temp_dir());

                                session.cancel_pending_ref_switch();
                                session.prewarm_cancel.store(true, Ordering::Release);
                                let ref_switch_seq = session.ref_switch_seq;
                                let cancel = Arc::new(AtomicBool::new(false));
                                session.ref_switch_cancel = Some(Arc::clone(&cancel));
                                session.pending_reference_profile = Some(ref_id.clone());

                                let master = Arc::clone(&session.master);
                                let master_path = session.master_path.clone();
                                let master_facts = session.master_facts;
                                let snapshot = mgr.snapshot(profiles);
                                drop(mgr);

                                if let Some(core) = self.me.upgrade() {
                                    let _ = std::thread::Builder::new()
                                        .name("ritornel-abx-ref".to_owned())
                                        .spawn(move || {
                                            let res = encode_rung_from_master(RungEncodeJob {
                                                master: &master,
                                                master_path: &master_path,
                                                master_facts,
                                                target: enc_target,
                                                extension,
                                                temp_dir: &temp_dir,
                                                cancel: &cancel,
                                                encoder_label,
                                                foreground: true,
                                            });
                                            let done_ms = core.clock.now_ms();
                                            let mut mgr = lock(&core.abx);
                                            if mgr.generation != gen_id
                                                || cancel.load(Ordering::Acquire)
                                            {
                                                return;
                                            }
                                            if let Stage::Ready(session) = &mut mgr.stage
                                                && session.ref_switch_seq == ref_switch_seq
                                            {
                                                match res {
                                                    Ok((rung, dsp)) => {
                                                        let entry = CachedRung {
                                                            profile: ref_id,
                                                            rung,
                                                            dsp,
                                                        };
                                                        session.cache_insert(entry.clone());
                                                        let _ = session.apply_reference_swap(
                                                            Some(entry),
                                                            &*core.entropy,
                                                            done_ms,
                                                        );
                                                    }
                                                    Err(_) => {
                                                        session.pending_reference_profile = None;
                                                        session.ref_switch_cancel = None;
                                                    }
                                                }
                                            }
                                        });
                                }
                                return Ok(snapshot);
                            }
                        }
                    }
                }
                AbxAction::SetVolume => {
                    let vol = params.volume.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "set_volume requires `volume`")
                    })?;
                    session.player.set_volume(vol as f32);
                }
                AbxAction::Vote => {
                    if !session.lossy_ready {
                        return Err(RpcError::new(
                            ErrorCode::Conflict,
                            "still encoding the initial lossy rung",
                        ));
                    }
                    if session.revealed {
                        return Err(RpcError::new(
                            ErrorCode::Conflict,
                            "trials are already finished; reset to run another test",
                        ));
                    }
                    let choice = params.choice.ok_or_else(|| {
                        RpcError::new(ErrorCode::Invalid, "vote requires `choice` (a or b)")
                    })?;
                    // Exit Difference monitor automatically once blind trials start.
                    if session.active_slot == AbxSlot::Diff {
                        session.active_slot = AbxSlot::X;
                    }
                    let x_was = if session.current_x_is_a {
                        AbxChoice::A
                    } else {
                        AbxChoice::B
                    };
                    session.trials.push(SecretTrial {
                        choice,
                        x_was,
                        voted_at_ms: now_ms,
                    });
                    if u32::try_from(session.trials.len()).unwrap_or(u32::MAX)
                        >= session.trial_count
                    {
                        session.revealed = true;
                        session.record_session_result();
                    } else {
                        session.current_x_is_a = coin_flip(&*self.entropy)
                            .map_err(|e| RpcError::new(ErrorCode::Internal, e.message))?;
                        session.clear_heard(now_ms);
                        if matches!(session.active_slot, AbxSlot::X | AbxSlot::Y) {
                            let restart = session.restart_on_switch
                                || session.loop_from_position_ms.is_some();
                            session.player.neutral_trial_reset(
                                session.slot_output_stream(session.active_slot),
                                restart,
                            );
                        }
                    }
                }
                AbxAction::SetPreference => {
                    let choice = params.choice.ok_or_else(|| {
                        RpcError::new(
                            ErrorCode::Invalid,
                            "set_preference requires `choice` (a or b)",
                        )
                    })?;
                    session.preference = Some(choice);
                }
                AbxAction::Reveal => {
                    session.revealed = true;
                    session.record_session_result();
                }
                AbxAction::ResetTrials => {
                    if let Some(mode) = params.blind_mode {
                        session.blind_mode = mode;
                    }
                    if let Some(abxy) = params.abxy_mode {
                        session.abxy_mode = abxy;
                    }
                    if let Some(count) = params.trial_count {
                        session.trial_count = count.clamp(MIN_TRIALS, MAX_TRIALS);
                    }
                    if let Some(reveal_each) = params.reveal_each_trial {
                        session.reveal_each_trial = reveal_each;
                    }
                    session.reset_blind_state(&*self.entropy, now_ms)?;
                }
                AbxAction::Close => {}
            }

            Ok(mgr.snapshot(profiles))
        }
    }

    #[cfg(feature = "transcode")]
    fn resolve_abx_master(
        &self,
        stores: &Stores,
        track_id: ritornel_contract::TrackId,
    ) -> Result<(AbxTrackInfo, PathBuf, FileFacts), RpcError> {
        let appearance: Id = track_id.into();
        let roots_raw = stores
            .server()
            .roots()
            .map_err(|e| super::failed(crate::Error::Store(e)))?;
        let roots: HashMap<String, PathBuf> = roots_raw
            .into_iter()
            .map(|(n, p)| (n, PathBuf::from(p)))
            .collect();

        Self::library(stores, |library| {
            let display = library
                .store()
                .track(appearance)
                .map_err(|e| super::failed(crate::Error::Store(e)))?
                .ok_or_else(|| RpcError::new(ErrorCode::NotFound, "track not found"))?;
            let copies = ranked_copies(library, appearance, self.server_id)
                .map_err(|e| super::failed(crate::Error::Store(e)))?;

            let mut best = None;
            for (cand, copy) in copies {
                if !cand.lossless {
                    continue;
                }
                let Some(path) = copy.path(&roots).filter(|p| p.is_file()) else {
                    continue;
                };
                best = Some((cand, copy, path));
                break;
            }

            let Some((cand, copy, path)) = best else {
                return Err(RpcError::new(
                    ErrorCode::Invalid,
                    "blind ABX requires a local lossless master file (FLAC, ALAC, WAV, or AIFF)",
                ));
            };

            let codec = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_uppercase)
                .unwrap_or_else(|| "LOSSLESS".to_owned());
            let size_bytes = std::fs::metadata(&path)
                .map(|m| m.len())
                .unwrap_or(copy.facts().size_bytes);

            let info = AbxTrackInfo {
                track_id,
                title: display.title.unwrap_or_else(|| "Untitled".to_owned()),
                artist: display
                    .artist
                    .unwrap_or_else(|| "Unknown Artist".to_owned()),
                album: display.album,
                image_id: display.art.map(Into::into),
                master_codec: codec,
                master_sample_rate_hz: u32::try_from(cand.sample_rate_hz.max(0)).unwrap_or(44_100),
                master_bits: cand.bit_depth.and_then(|b| u32::try_from(b).ok()),
                master_bitrate_kbps: cand.bitrate_kbps.and_then(|b| u32::try_from(b).ok()),
                master_size_bytes: size_bytes,
            };

            Ok((info, path, copy.facts()))
        })
    }

    #[cfg(feature = "transcode")]
    fn pause_own_with_handles(&self, handles: &StoreHandles) {
        if !self.has_player() {
            return;
        }
        let Ok(cmd_id) = ritornel_engine::new_id(self.clock.now_ms(), &*self.entropy) else {
            return;
        };
        let params = PlaybackCommandParams {
            player_id: None,
            command_id: cmd_id.into(),
        };
        let _ = self.playback_pause(handles, &self.own, &params);
    }

    /// Reads the local player's volume, playhead position, active play state,
    /// and open output spec when it is currently parked on `track_id`.
    #[cfg(feature = "transcode")]
    fn own_handoff_for_abx(
        &self,
        track_id: ritornel_contract::TrackId,
    ) -> (f32, u64, bool, Option<ritornel_transcode::PcmSpec>) {
        let appearance: Id = track_id.into();
        self.own
            .try_lock_player()
            .ok()
            .flatten()
            .and_then(|guard| {
                guard.as_ref().map(|p| {
                    let st = p.state();
                    let vol = if st.muted {
                        0.0
                    } else {
                        st.volume.clamp(0.0, 1.0) as f32
                    };
                    let same_track = st
                        .current
                        .as_ref()
                        .and_then(|c| c.track.as_ref())
                        .is_some_and(|t| t.appearance == appearance);
                    let pos = if same_track {
                        u64::try_from(st.position_ms.max(0)).unwrap_or(0)
                    } else {
                        0
                    };
                    let playing = same_track && st.status == Status::Playing;
                    let spec = (playing && st.output.1 > 0 && st.output.2 > 0).then_some(
                        ritornel_transcode::PcmSpec {
                            rate: st.output.1,
                            channels: usize::try_from(st.output.2).unwrap_or(2),
                        },
                    );
                    (vol, pos, playing, spec)
                })
            })
            .unwrap_or((1.0, 0, false, None))
    }
}

#[cfg(feature = "transcode")]
struct RungEncodeJob<'a> {
    master: &'a AbxMaster,
    master_path: &'a std::path::Path,
    master_facts: FileFacts,
    target: EncodeTarget,
    extension: &'a str,
    temp_dir: &'a std::path::Path,
    cancel: &'a Arc<AtomicBool>,
    encoder_label: String,
    foreground: bool,
}

#[cfg(feature = "transcode")]
fn encode_rung_from_master(job: RungEncodeJob<'_>) -> Result<(AbxLossyRung, AbxDspStats), String> {
    let RungEncodeJob {
        master,
        master_path,
        master_facts,
        target,
        extension,
        temp_dir,
        cancel,
        encoder_label,
        foreground,
    } = job;
    std::fs::create_dir_all(temp_dir).map_err(|e| format!("could not create temp dir: {e}"))?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_lossy = temp_dir.join(format!("abx-{seq}.{extension}"));
    struct RemoveOnDrop(PathBuf);
    impl Drop for RemoveOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _cleanup = RemoveOnDrop(temp_lossy.clone());

    let key = blake3::hash(&seq.to_le_bytes());
    let spec = master.spec();

    let encode_result = match target {
        EncodeTarget::Aac { bitrate_kbps } => encode_aac_f32_pcm(
            master.pcm(),
            spec,
            bitrate_kbps,
            &temp_lossy,
            cancel,
            foreground,
        ),
        EncodeTarget::Transcode(profile) => {
            let can_direct_pcm = matches!(profile.target, Target::Opus { .. })
                || matches!(
                    spec.rate,
                    8000 | 11025 | 12000 | 16000 | 22050 | 24000 | 32000 | 44100 | 48000
                );
            if can_direct_pcm {
                encode_f32_pcm(
                    master.pcm(),
                    spec,
                    profile,
                    key,
                    &temp_lossy,
                    cancel,
                    foreground,
                )
            } else {
                let pcm = Pcm::open(master_path, Some(master_facts))
                    .map_err(|e| format!("could not decode master: {e}"))?;
                match profile.target {
                    Target::Opus { .. } => {
                        OpusEncoder.encode(pcm, profile, key, &temp_lossy, cancel)
                    }
                    Target::Mp3 { .. } => {
                        LameEncoder.encode(pcm, profile, key, &temp_lossy, cancel)
                    }
                    Target::Flac {} => {
                        Err(std::io::Error::other("ABX requires a lossy target profile"))
                    }
                }
            }
        }
    };
    encode_result.map_err(|e| format!("encoding failed: {e}"))?;

    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".to_owned());
    }

    let lossy_size_bytes = std::fs::metadata(&temp_lossy).map_or(0, |m| m.len());
    let rung = master
        .align_lossy(&temp_lossy)
        .map_err(|e| format!("ABX alignment failed: {}", e.message))?;

    let report = rung.dsp_report();
    let lossy_bitrate_kbps = lossy_size_bytes
        .saturating_mul(8)
        .checked_div(report.duration_ms)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);

    let dsp = AbxDspStats {
        output_sample_rate_hz: report.sample_rate_hz,
        output_channels: report.channels,
        alignment_lag_samples: report.alignment_lag_samples,
        alignment_correlation: report.alignment_correlation,
        loudness_delta_db: report.loudness_delta_db,
        headroom_scale_db: report.headroom_scale_db,
        residual_rms_db: report.residual_rms_db,
        lossy_size_bytes,
        lossy_bitrate_kbps,
        encoder_label,
    };

    Ok((rung, dsp))
}

#[cfg(feature = "transcode")]
struct MasterStartJob<'a> {
    core: &'a Arc<Core>,
    handles: &'a StoreHandles,
    track_id: ritornel_contract::TrackId,
    master_path: &'a std::path::Path,
    master_facts: FileFacts,
    output: &'a Output,
    live_spec: Option<ritornel_transcode::PcmSpec>,
    curve: VolumeCurve,
    initial_volume: f32,
    initial_position_ms: u64,
    attempt_live_takeover: bool,
    auto_play: bool,
    blind_mode: AbxBlindMode,
    cancel: &'a Arc<AtomicBool>,
}

#[cfg(feature = "transcode")]
type MasterStarted = (Arc<AbxMaster>, AbxPlayer, bool, bool);

#[cfg(feature = "transcode")]
fn try_live_takeover(
    core: &Arc<Core>,
    handles: &StoreHandles,
    master: &AbxMaster,
    track_id: ritornel_contract::TrackId,
    volume: f32,
    curve: VolumeCurve,
) -> Option<AbxPlayer> {
    let appearance: Id = track_id.into();
    let (span, est_pos_ms, rate, channels, rx) = {
        let mut guard = core.own.try_lock_player().ok().flatten()?;
        let p = guard.as_mut()?;
        p.abx_live_tap(appearance)?
    };
    if rate != master.spec().rate || channels != master.spec().channels {
        return None;
    }
    let snap = rx.recv_timeout(Duration::from_millis(180)).ok()?;
    if snap.span != span || snap.rate != rate || snap.channels != channels {
        return None;
    }

    let est_end_frame = usize::try_from(u128::from(est_pos_ms) * u128::from(rate) / 1000)
        .unwrap_or(0)
        .saturating_add(snap.samples.len());
    let (frame_offset, handoff_gain) = match master.locate_live_slice(&snap.samples, est_end_frame)
    {
        Some((matched_end, gain, corr)) if corr > 0.85 => {
            (Some(matched_end as i64 - snap.consumed_end as i64), gain)
        }
        _ => (None, 1.0),
    };

    let (takeover, pending) = AbxPlayer::prepare_takeover(
        master,
        volume,
        curve,
        snap.span,
        frame_offset,
        est_pos_ms,
        handoff_gain,
    );

    let attached = {
        let mut guard = core.own.try_lock_player().ok().flatten()?;
        let p = guard.as_mut()?;
        p.abx_live_attach(appearance, snap.span, Box::new(takeover))
            .ok()?
    };

    // Pause the main player immediately behind the 5 ms in-callback crossfade
    // so playback state and listening history stop cleanly at this exact frame.
    core.pause_own_with_handles(handles);
    Some(pending.finish(attached))
}

#[cfg(feature = "transcode")]
fn decode_master_and_start(job: MasterStartJob<'_>) -> Result<MasterStarted, String> {
    let MasterStartJob {
        core,
        handles,
        track_id,
        master_path,
        master_facts,
        output,
        live_spec,
        curve,
        initial_volume,
        initial_position_ms,
        attempt_live_takeover,
        auto_play,
        blind_mode,
        cancel,
    } = job;

    let decoded = match live_spec {
        Some(spec) => AbxMaster::decode_to_spec(master_path, Some(master_facts), spec),
        None => AbxMaster::decode(master_path, Some(master_facts), output),
    };
    let master = Arc::new(decoded.map_err(|e| format!("could not decode master: {}", e.message))?);
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".to_owned());
    }

    let a_is_lossless = match blind_mode {
        AbxBlindMode::Classic => true,
        AbxBlindMode::DoubleBlind => coin_flip(&*core.entropy).map_err(|e| e.message)?,
    };
    let current_x_is_a = coin_flip(&*core.entropy).map_err(|e| e.message)?;

    if attempt_live_takeover
        && let Some(player) =
            try_live_takeover(core, handles, &master, track_id, initial_volume, curve)
    {
        return Ok((master, player, a_is_lossless, current_x_is_a));
    }
    if attempt_live_takeover {
        // Fallback if the track stopped/changed during the ~40 ms decode.
        core.pause_own_with_handles(handles);
    }

    let player = AbxPlayer::start(
        &master,
        None,
        AbxStartConfig {
            output: *output,
            curve,
            initial_volume,
            initial_position_ms: initial_position_ms.min(master.duration_ms()),
            initial_stream: AbxOutputStream::Reference,
        },
    )
    .map_err(|e| format!("ABX output failed: {}", e.message))?;

    if auto_play {
        player.set_playing(true);
    }

    Ok((master, player, a_is_lossless, current_x_is_a))
}

#[cfg(feature = "transcode")]
struct TargetEncodeJob {
    core: Arc<Core>,
    gen_id: u64,
    switch_seq: u64,
    chosen_profile: String,
    master: Arc<AbxMaster>,
    master_path: PathBuf,
    master_facts: FileFacts,
    target: EncodeTarget,
    extension: &'static str,
    temp_dir: PathBuf,
    profiles: Vec<AbxProfileInfo>,
    cancel: Arc<AtomicBool>,
    encoder_label: String,
}

#[cfg(feature = "transcode")]
fn spawn_target_encode(job: TargetEncodeJob) {
    let _ = std::thread::Builder::new()
        .name("ritornel-abx-switch".to_owned())
        .spawn(move || run_target_encode(job));
}

#[cfg(feature = "transcode")]
fn run_target_encode(job: TargetEncodeJob) {
    let TargetEncodeJob {
        core,
        gen_id,
        switch_seq,
        chosen_profile,
        master,
        master_path,
        master_facts,
        target,
        extension,
        temp_dir,
        profiles,
        cancel,
        encoder_label,
    } = job;

    let res = encode_rung_from_master(RungEncodeJob {
        master: &master,
        master_path: &master_path,
        master_facts,
        target,
        extension,
        temp_dir: &temp_dir,
        cancel: &cancel,
        encoder_label,
        foreground: true,
    });
    let done_ms = core.clock.now_ms();

    let prewarm_cancel = {
        let mut mgr = lock(&core.abx);
        if mgr.generation != gen_id || cancel.load(Ordering::Acquire) {
            return;
        }
        let Stage::Ready(session) = &mut mgr.stage else {
            return;
        };
        if session.switch_seq != switch_seq {
            return;
        }
        match res {
            Ok((rung, dsp)) => {
                let entry = CachedRung {
                    profile: chosen_profile,
                    rung,
                    dsp,
                };
                session.cache_insert(entry.clone());
                let _ = session.apply_hot_swap(entry, &*core.entropy, done_ms);
                if !session.prewarm_started {
                    session.prewarm_started = true;
                    Some(Arc::clone(&session.prewarm_cancel))
                } else {
                    None
                }
            }
            Err(message) => {
                session.pending_profile = None;
                session.switch_cancel = None;
                if !session.lossy_ready {
                    let track = Some(session.track.clone());
                    let blind_mode = session.blind_mode;
                    let abxy_mode = session.abxy_mode;
                    let trial_count = session.trial_count;
                    let reveal_each_trial = session.reveal_each_trial;
                    mgr.stage = Stage::Failed {
                        track,
                        profile: Some(chosen_profile),
                        message,
                        blind_mode,
                        abxy_mode,
                        trial_count,
                        reveal_each_trial,
                    };
                }
                None
            }
        }
    };

    if let Some(prewarm_cancel) = prewarm_cancel {
        spawn_prewarm(PrewarmJob {
            core,
            gen_id,
            master,
            master_path,
            master_facts,
            temp_dir,
            profiles,
            cancel: prewarm_cancel,
        });
    }
}

#[cfg(feature = "transcode")]
struct PrewarmJob {
    core: Arc<Core>,
    gen_id: u64,
    master: Arc<AbxMaster>,
    master_path: PathBuf,
    master_facts: FileFacts,
    temp_dir: PathBuf,
    profiles: Vec<AbxProfileInfo>,
    cancel: Arc<AtomicBool>,
}

#[cfg(feature = "transcode")]
fn spawn_prewarm(job: PrewarmJob) {
    let PrewarmJob {
        core,
        gen_id,
        master,
        master_path,
        master_facts,
        temp_dir,
        profiles,
        cancel,
    } = job;
    let _ = std::thread::Builder::new()
        .name("ritornel-abx-prewarm".to_owned())
        .spawn(move || {
            for &id in PREWARM_ORDER {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let Some(info) = profiles.iter().find(|p| p.profile == id && p.available) else {
                    continue;
                };
                let already_cached = {
                    let mgr = lock(&core.abx);
                    if mgr.generation != gen_id {
                        return;
                    }
                    match &mgr.stage {
                        Stage::Ready(s) => {
                            s.profile.as_deref() == Some(id)
                                || s.rung_cache.iter().any(|r| r.profile == id)
                        }
                        _ => return,
                    }
                };
                if already_cached {
                    continue;
                }
                let Some(spec) = PRESETS.iter().find(|p| p.profile == id) else {
                    continue;
                };
                let Some(target) = encode_target(id) else {
                    continue;
                };
                let encoder_label = core.encoder_label_for(target, &info.codec);

                let Ok((rung, dsp)) = encode_rung_from_master(RungEncodeJob {
                    master: &master,
                    master_path: &master_path,
                    master_facts,
                    target,
                    extension: spec.extension,
                    temp_dir: &temp_dir,
                    cancel: &cancel,
                    encoder_label,
                    foreground: false,
                }) else {
                    if cancel.load(Ordering::Acquire) {
                        return;
                    }
                    continue;
                };

                let mut mgr = lock(&core.abx);
                if mgr.generation != gen_id || cancel.load(Ordering::Acquire) {
                    return;
                }
                if let Stage::Ready(session) = &mut mgr.stage {
                    session.cache_insert(CachedRung {
                        profile: id.to_owned(),
                        rung,
                        dsp,
                    });
                } else {
                    return;
                }
            }
        });
}

#[cfg(feature = "transcode")]
fn format_clock(ms: u64) -> String {
    let total_secs = ms / 1000;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins}:{secs:02}")
}

#[cfg(feature = "transcode")]
fn format_utc_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Civil date from Unix day count (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} UTC")
}
