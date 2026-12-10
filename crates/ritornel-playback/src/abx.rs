//! Seamless A/B and blind ABX/ABXY listening test engine.
//!
//! Decodes a lossless master directly to the output device's sample rate and
//! channel count so playback starts immediately, then aligns lossy (or
//! alternate-master) derivatives to sub-sample accuracy via coarse-to-fine
//! cross-correlation + cubic Hermite refinement, matches perceptual loudness
//! via ITU-R BS.1770-4 K-weighting, computes a per-bin codec-error heatmap and
//! averaged log-frequency spectrum, and plays from RAM through a lock-free,
//! zero-allocation real-time audio callback (or a null clock for headless
//! tests).
//!
//! Switching between Reference, Target, and Diff (`A − B`) never touches disk,
//! decoders, or listening history. Every switch increments a shared sequence
//! counter so switch-gap mode and neutral trial resets run identical envelopes
//! even when the underlying stream does not change.

use std::f32::consts::PI as PI_F32;
use std::f64::consts::PI as PI_F64;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[cfg(feature = "audio-output")]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ritornel_audio::FileFacts;
use ritornel_audio::decode::{Convert, OutputSpec, Source};

use crate::audio::{Output, VolumeCurve};
use crate::renderer::RenderError;

/// One-time peak ceiling applied to the decoded master (~−2.85 dB headroom)
/// so inter-sample lossy overshoots never clip and the master PCM buffer stays
/// immutable across live bitrate hot-swaps.
const MASTER_HEADROOM_CEILING: f32 = 0.72;

/// Cap decoded ABX material to 12 minutes so giant DJ mixes cannot exhaust RAM.
const MAX_ABX_SECONDS: u64 = 12 * 60;

/// Number of amplitude and codec-error bins returned for the waveform scrubber.
pub const WAVEFORM_BINS: usize = 200;

/// Number of log-spaced frequency bands returned for spectral comparison.
pub const SPECTRUM_BANDS: usize = 48;

/// Maximum top codec-error hotspots returned for one-click looping.
const MAX_HOTSPOTS: usize = 3;

/// Residual (`A − B`) linear boost factor when `+12 dB` boost is enabled.
const DIFF_BOOST_LINEAR: f32 = 4.0;

/// Default sample rate and channels when running headless or on `--output null`.
const NULL_SPEC: OutputSpec = OutputSpec {
    rate: 48_000,
    channels: 2,
};

/// Crossfade duration in seamless switch mode, stream swaps, and loop wraps (ms).
const CROSSFADE_MS: u32 = 5;

/// Direct crossfade duration on seek and restart-on-switch (ms).
const SEEK_CROSSFADE_MS: u32 = 8;

/// Switch-gap fade-out / fade-in duration (ms).
const GAP_FADE_MS: u32 = 25;

/// Switch-gap silence duration (ms).
const GAP_HOLD_MS: u32 = 40;

/// Play/pause and volume smoothing duration (ms).
const PLAY_FADE_MS: u32 = 12;

/// How long dropping the ABX output waits for its stream thread to close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Duration over which initial live-handoff gain glides smoothly to headroom unity (ms).
const HANDOFF_GLIDE_MS: u32 = 1_500;

/// Live pre-volume mono sample snapshot taken from an active `AudioRenderer`
/// callback so ABX can phase-lock to ±0 samples and 0.00 dB gain.
#[derive(Debug)]
pub struct LiveTapSnapshot {
    pub span: u64,
    pub consumed_end: u64,
    pub rate: u32,
    pub channels: usize,
    pub samples: Vec<f32>,
}

/// Live in-callback takeover state handed to an already-running `AudioRenderer`
/// so opening ABX on a playing track has zero gap, ±0-sample phase lock, and
/// zero volume jump.
pub struct AbxTakeover {
    pub(crate) state: Box<AbxRendererState>,
    pub(crate) expected_span: u64,
    pub(crate) frame_offset: Option<i64>,
    pub(crate) fallback_frame: usize,
    pub(crate) blend_pos: usize,
    pub(crate) blend_len: usize,
    pub(crate) detach: Arc<AtomicBool>,
    pub(crate) detaching: bool,
    pub(crate) detach_pos: usize,
    pub(crate) detach_len: usize,
    pub(crate) retire_tx: mpsc::SyncSender<Box<AbxTakeover>>,
}

impl std::fmt::Debug for AbxTakeover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AbxTakeover")
            .field("expected_span", &self.expected_span)
            .field("frame_offset", &self.frame_offset)
            .field("detaching", &self.detaching)
            .finish()
    }
}

/// Control-side handle paired with [`AbxTakeover`] before attachment succeeds.
#[derive(Debug)]
pub struct AbxPendingAttach {
    atomics: Arc<AbxAtomics>,
    swap_tx: mpsc::SyncSender<SwapMessage>,
    retire_rx: mpsc::Receiver<Arc<Vec<f32>>>,
    spec: OutputSpec,
    total_frames: usize,
    dsp: AbxDspReport,
    waveform: Vec<u8>,
    curve: VolumeCurve,
    volume: f32,
    detach: Arc<AtomicBool>,
    retired_rx: mpsc::Receiver<Box<AbxTakeover>>,
}

impl AbxPendingAttach {
    /// Completes construction of an [`AbxPlayer`] after `Player::abx_attach`
    /// accepted its paired [`AbxTakeover`].
    pub fn finish(self, active_flag: Arc<AtomicBool>) -> AbxPlayer {
        AbxPlayer {
            atomics: self.atomics,
            swap_tx: self.swap_tx,
            retire_rx: self.retire_rx,
            spec: self.spec,
            total_frames: self.total_frames,
            dsp: self.dsp,
            waveform: self.waveform,
            curve: self.curve,
            volume: self.volume,
            _output: AbxOutputHandle::Attached {
                detach: self.detach,
                retired_rx: self.retired_rx,
                active_flag,
            },
        }
    }
}

/// Which rendered audio stream the real-time callback outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbxOutputStream {
    /// Stream 0: lossless master (default) or chosen shootout reference.
    Reference,
    /// Stream 1: active lossy rung (or alternate target).
    Target,
    /// Difference / residual monitor: `(Reference − Target)` with safety limiter.
    Diff,
}

impl AbxOutputStream {
    fn as_u8(self) -> u8 {
        match self {
            Self::Reference => 0,
            Self::Target => 1,
            Self::Diff => 2,
        }
    }
}

/// How transitions between A, B, X, and Y are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbxSwitchMode {
    /// Instantaneous sample-aligned 5 ms cosine crossfade.
    Seamless,
    /// Identical brief fade-out, silence, and fade-in on every switch
    /// (including same-stream switches such as A → X when X == A).
    Gap,
}

/// Acoustic alignment, K-weighted loudness matching, and residual metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbxDspReport {
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub duration_ms: u64,
    /// Exact alignment delay in frames (integer + sub-sample fractional shift).
    pub alignment_lag_samples: f64,
    pub alignment_correlation: f64,
    /// Pre-match ITU-R BS.1770 K-weighted loudness delta in dB (`target - master`).
    pub loudness_delta_db: f64,
    pub headroom_scale_db: f64,
    /// Integrated residual ratio `20 * log10(rms(ref - target) / rms(ref))` in dB.
    pub residual_rms_db: f64,
}

/// Averaged log-frequency magnitude curves (48 bands, `0..=100` mapped from `-96..=0 dB`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbxSpectrum {
    pub reference_db: Vec<u8>,
    pub target_db: Vec<u8>,
    pub diff_db: Vec<u8>,
    pub min_hz: u32,
    pub max_hz: u32,
}

/// Symmetric codec-error analysis for a pair of aligned PCM streams.
#[derive(Debug, Clone, PartialEq)]
pub struct AbxPairAnalysis {
    /// 200-bin residual divergence intensity (`0..=100`) aligned to the waveform.
    pub diff_heatmap: Vec<u8>,
    /// Up to 3 distinct timestamps (ms) where the two streams diverge most.
    pub hotspots_ms: Vec<u64>,
    /// Averaged log-frequency spectrum for Reference, Target, and Residual.
    pub spectrum: AbxSpectrum,
    /// Overall integrated residual ratio in dB (`<= 0.0`).
    pub residual_rms_db: f64,
}

/// Startup configuration for [`AbxPlayer::start`].
#[derive(Debug, Clone, Copy)]
pub struct AbxStartConfig {
    pub output: Output,
    pub curve: VolumeCurve,
    pub initial_volume: f32,
    pub initial_position_ms: u64,
    pub initial_stream: AbxOutputStream,
}

/// Decoded, headroom-safe lossless master cached in RAM for a track so
/// playback starts immediately and switching lossy bitrates never re-decodes
/// FLAC or interrupts playback.
#[derive(Debug, Clone)]
pub struct AbxMaster {
    pcm: Arc<Vec<f32>>,
    rms: f64,
    k_rms: f64,
    headroom_scale_db: f64,
    spec: OutputSpec,
    total_frames: usize,
    duration_ms: u64,
    waveform: Vec<u8>,
}

impl AbxMaster {
    /// Decodes `master` once to `output`'s sample rate and channel count,
    /// applies conservative peak headroom, measures K-weighted loudness, and
    /// computes its visual waveform.
    pub fn decode(
        master: &Path,
        master_facts: Option<FileFacts>,
        output: &Output,
    ) -> Result<Self, RenderError> {
        let spec = probe_output_spec(output)?;
        Self::decode_to_spec(master, master_facts, spec)
    }

    /// Decodes `master` once to an explicit [`OutputSpec`] (such as an
    /// already-open `AudioRenderer`'s exact rate and channel count).
    pub fn decode_to_spec(
        master: &Path,
        master_facts: Option<FileFacts>,
        spec: OutputSpec,
    ) -> Result<Self, RenderError> {
        let mut pcm = decode_file_to_spec(master, master_facts, spec)?;
        let ch = spec.channels.max(1);
        let total_frames = pcm.len() / ch;
        if total_frames < 64 {
            return Err(RenderError::new(
                "unreadable",
                "audio is too short for ABX alignment",
            ));
        }

        let peak = pcm.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
        let headroom_scale_db = if peak > MASTER_HEADROOM_CEILING {
            let scale = MASTER_HEADROOM_CEILING / peak;
            for s in &mut pcm {
                *s *= scale;
            }
            20.0 * f64::from(scale).log10()
        } else {
            0.0
        };

        let rms = compute_rms(&pcm);
        let k_rms = compute_k_weighted_rms(&pcm, spec);
        let waveform = compute_waveform(&pcm, ch, WAVEFORM_BINS);
        let duration_ms = u64::try_from(total_frames)
            .unwrap_or(0)
            .saturating_mul(1000)
            / u64::from(spec.rate.max(1));

        Ok(Self {
            pcm: Arc::new(pcm),
            rms,
            k_rms,
            headroom_scale_db,
            spec,
            total_frames,
            duration_ms,
            waveform,
        })
    }

    /// Locates a short live pre-volume mono slice (captured from an active
    /// `AudioRenderer` callback) inside this decoded master near `est_frame`,
    /// returning `(matched_end_frame, handoff_gain, correlation)`.
    pub fn locate_live_slice(
        &self,
        mono_samples: &[f32],
        est_end_frame: usize,
    ) -> Option<(usize, f32, f64)> {
        let n = mono_samples.len();
        let ch = self.spec.channels.max(1);
        if n < 64 || self.total_frames < n {
            return None;
        }
        let snap_f64: Vec<f64> = mono_samples.iter().map(|&s| f64::from(s)).collect();
        let snap_rms = (snap_f64.iter().map(|&v| v * v).sum::<f64>() / n as f64).sqrt();
        if snap_rms < 1e-5 {
            return None;
        }

        let est_start = est_end_frame
            .saturating_sub(n)
            .min(self.total_frames.saturating_sub(n));
        let radius = (self.spec.rate as usize / 2).max(2_048);
        let lo = est_start.saturating_sub(radius);
        let hi = est_start
            .saturating_add(radius)
            .min(self.total_frames.saturating_sub(n));
        if hi < lo {
            return None;
        }

        // Stage 1: stride-4 coarse scan across [lo, hi] using decimated 4x query.
        let dec = 4_usize;
        let q_len = n / dec;
        let mut q_coarse = Vec::with_capacity(q_len);
        for b in 0..q_len {
            let mut acc = 0.0_f64;
            for k in 0..dec {
                acc += snap_f64.get(b * dec + k).copied().unwrap_or(0.0);
            }
            q_coarse.push(acc / dec as f64);
        }

        let mut peaks: [(usize, f64); 3] = [(est_start, -2.0); 3];
        let mut pos = lo;
        while pos <= hi {
            let mut dot = 0.0_f64;
            let mut ea = 0.0_f64;
            let mut eb = 0.0_f64;
            for (b, &x) in q_coarse.iter().enumerate() {
                let base = pos + b * dec;
                let mut m = 0.0_f64;
                for k in 0..dec {
                    m += mono_at(&self.pcm, ch, base + k);
                }
                let y = m / dec as f64;
                dot += x * y;
                ea += x * x;
                eb += y * y;
            }
            let denom = (ea * eb).sqrt();
            let r = if denom <= 1e-12 { 0.0 } else { dot / denom };
            if let Some(worst_idx) = peaks
                .iter()
                .enumerate()
                .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
                .map(|(idx, _)| idx)
                && let Some(slot) = peaks.get_mut(worst_idx)
                && r > slot.1
            {
                *slot = (pos, r);
            }
            pos = pos.saturating_add(dec);
        }

        // Stage 2: exact single-sample refinement around the top coarse peaks.
        let mut best_start = est_start;
        let mut best_r = -2.0_f64;
        for (center, _) in peaks {
            let r_lo = center.saturating_sub(dec * 2).max(lo);
            let r_hi = center.saturating_add(dec * 2).min(hi);
            for s in r_lo..=r_hi {
                let r = pearson_mono_against_interleaved(&snap_f64, &self.pcm, ch, s);
                if r > best_r + 1e-6
                    || ((r - best_r).abs() <= 1e-6
                        && s.abs_diff(est_start) < best_start.abs_diff(est_start))
                {
                    best_r = r;
                    best_start = s;
                }
            }
        }

        let master_energy = mono_energy(&self.pcm, ch, best_start, n);
        let master_rms = (master_energy / n as f64).sqrt();
        let handoff_gain = if master_rms > 1e-6 {
            (snap_rms / master_rms).clamp(0.25, 1.5) as f32
        } else {
            1.0
        };
        Some((best_start.saturating_add(n), handoff_gain, best_r))
    }

    #[cfg(test)]
    pub(crate) fn from_pcm_for_test(pcm: Vec<f32>, spec: OutputSpec) -> Self {
        let ch = spec.channels.max(1);
        let total_frames = pcm.len() / ch;
        let duration_ms = u64::try_from(total_frames)
            .unwrap_or(0)
            .saturating_mul(1000)
            / u64::from(spec.rate.max(1));
        Self {
            rms: compute_rms(&pcm),
            k_rms: compute_k_weighted_rms(&pcm, spec),
            headroom_scale_db: 0.0,
            spec,
            total_frames,
            duration_ms,
            waveform: vec![0; WAVEFORM_BINS],
            pcm: Arc::new(pcm),
        }
    }

    pub fn pcm(&self) -> &[f32] {
        &self.pcm
    }

    pub fn pcm_arc(&self) -> Arc<Vec<f32>> {
        Arc::clone(&self.pcm)
    }

    pub fn spec(&self) -> OutputSpec {
        self.spec
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    pub fn headroom_scale_db(&self) -> f64 {
        self.headroom_scale_db
    }

    pub fn waveform(&self) -> &[u8] {
        &self.waveform
    }

    /// Baseline DSP report before a lossy rung finishes encoding.
    pub fn master_only_dsp(&self) -> AbxDspReport {
        AbxDspReport {
            sample_rate_hz: self.spec.rate,
            channels: u32::try_from(self.spec.channels).unwrap_or(2),
            duration_ms: self.duration_ms,
            alignment_lag_samples: 0.0,
            alignment_correlation: 1.0,
            loudness_delta_db: 0.0,
            headroom_scale_db: self.headroom_scale_db,
            residual_rms_db: -120.0,
        }
    }

    /// Decodes `lossy_path`, aligns it to sub-sample accuracy against this
    /// immutable master, matches perceptual K-weighted loudness, and computes
    /// the codec-error heatmap and spectral comparison.
    pub fn align_lossy(&self, lossy_path: &Path) -> Result<AbxLossyRung, RenderError> {
        self.align_file(lossy_path, None)
    }

    /// Decodes an arbitrary audio file (transcode or alternate library copy),
    /// aligns it to sub-sample accuracy, matches K-weighted loudness, and runs
    /// symmetric pair analysis against this master.
    pub fn align_file(
        &self,
        path: &Path,
        facts: Option<FileFacts>,
    ) -> Result<AbxLossyRung, RenderError> {
        let raw_lossy = decode_file_to_spec(path, facts, self.spec)?;
        let (mut aligned_lossy, lag_samples, correlation) =
            align_lossy_to_master(&self.pcm, raw_lossy, self.spec)?;
        let loudness_delta_db =
            match_lossy_loudness(self.k_rms, self.rms, &mut aligned_lossy, self.spec);

        // Hard-protect against any pathological inter-sample overshoot > 0.995.
        for s in &mut aligned_lossy {
            *s = s.clamp(-0.995, 0.995);
        }

        let analysis = analyze_pair(&self.pcm, &aligned_lossy, self.spec);
        let dsp = AbxDspReport {
            sample_rate_hz: self.spec.rate,
            channels: u32::try_from(self.spec.channels).unwrap_or(2),
            duration_ms: self.duration_ms,
            alignment_lag_samples: lag_samples,
            alignment_correlation: correlation,
            loudness_delta_db,
            headroom_scale_db: self.headroom_scale_db,
            residual_rms_db: analysis.residual_rms_db,
        };

        Ok(AbxLossyRung {
            pcm: Arc::new(aligned_lossy),
            dsp,
            analysis,
        })
    }
}

/// One aligned, K-weighted loudness-matched audio buffer ready for hot-swap.
#[derive(Debug, Clone)]
pub struct AbxLossyRung {
    pcm: Arc<Vec<f32>>,
    dsp: AbxDspReport,
    analysis: AbxPairAnalysis,
}

impl AbxLossyRung {
    pub fn pcm(&self) -> &[f32] {
        &self.pcm
    }

    pub fn pcm_arc(&self) -> Arc<Vec<f32>> {
        Arc::clone(&self.pcm)
    }

    pub fn dsp_report(&self) -> AbxDspReport {
        self.dsp
    }

    pub fn analysis(&self) -> &AbxPairAnalysis {
        &self.analysis
    }
}

/// Lock-free buffer replacement message sent to the real-time audio callback.
struct SwapMessage {
    /// `0` = Reference stream, `1` = Target stream.
    stream: u8,
    pcm: Arc<Vec<f32>>,
}

/// Lock-free state shared between control RPCs and the real-time callback.
#[derive(Debug)]
struct AbxAtomics {
    playing: AtomicBool,
    /// `0` = reference, `1` = target, `2` = diff (`ref - target`).
    target_stream: AtomicU8,
    /// Incremented on every slot switch (even if `target_stream` stays equal).
    switch_seq: AtomicU64,
    /// Incremented on trial vote reset to force an identical neutral gap.
    neutral_seq: AtomicU64,
    /// Whether the next neutral trial reset should also jump back to loop start.
    neutral_restart: AtomicBool,
    /// `0` = seamless crossfade, `1` = switch gap.
    switch_mode: AtomicU8,
    /// Whether every A/B/X/Y switch restarts at loop start (or 0:00).
    restart_on_switch: AtomicBool,
    /// Whether Diff (`A − B`) monitor applies `+12 dB` linear boost.
    diff_boost: AtomicBool,
    /// Current playback frame written by the audio callback / null clock.
    position_frames: AtomicU64,
    /// Seek request target frame and sequence counters.
    seek_target: AtomicU64,
    seek_seq: AtomicU64,
    applied_seek_seq: AtomicU64,
    /// Active loop region (`loop_end > loop_start` enables looping).
    loop_start: AtomicU64,
    loop_end: AtomicU64,
    /// Linear output amplitude factor (`f32::to_bits`).
    volume_gain_bits: AtomicU32,
}

impl AbxAtomics {
    fn new(initial_stream: u8, initial_frame: u64, volume_gain: f32) -> Self {
        Self {
            playing: AtomicBool::new(false),
            target_stream: AtomicU8::new(initial_stream),
            switch_seq: AtomicU64::new(0),
            neutral_seq: AtomicU64::new(0),
            neutral_restart: AtomicBool::new(false),
            switch_mode: AtomicU8::new(0),
            restart_on_switch: AtomicBool::new(false),
            diff_boost: AtomicBool::new(false),
            position_frames: AtomicU64::new(initial_frame),
            seek_target: AtomicU64::new(initial_frame),
            seek_seq: AtomicU64::new(0),
            applied_seek_seq: AtomicU64::new(0),
            loop_start: AtomicU64::new(0),
            loop_end: AtomicU64::new(0),
            volume_gain_bits: AtomicU32::new(volume_gain.to_bits()),
        }
    }
}

/// Real-time transition state machine (stack-only, zero heap allocations).
#[derive(Debug, Clone, Copy)]
enum Transition {
    Idle,
    Crossfade {
        from_stream: u8,
        to_stream: u8,
        pos: usize,
        len: usize,
    },
    /// Smooth 5 ms crossfade when Stream 0 or Stream 1 is hot-swapped live.
    StreamSwap {
        stream: u8,
        pos: usize,
        len: usize,
    },
    GapFadeOut {
        from_stream: u8,
        to_stream: u8,
        jump_to: Option<usize>,
        pos: usize,
        fade_len: usize,
        hold_len: usize,
    },
    GapHold {
        to_stream: u8,
        jump_to: Option<usize>,
        pos: usize,
        hold_len: usize,
        fade_len: usize,
    },
    GapFadeIn {
        to_stream: u8,
        pos: usize,
        fade_len: usize,
    },
    /// Direct click-free crossfade from `from_frame + pos` into `self.frame`
    /// on seek or restart-on-switch (zero silence dip).
    SeekCrossfade {
        from_stream: u8,
        to_stream: u8,
        from_frame: usize,
        pos: usize,
        len: usize,
    },
}

/// Real-time audio rendering state run exclusively on the callback thread.
pub(crate) struct AbxRendererState {
    reference: Arc<Vec<f32>>,
    target: Arc<Vec<f32>>,
    prev_swapped: Option<Arc<Vec<f32>>>,
    spec: OutputSpec,
    total_frames: usize,
    atomics: Arc<AbxAtomics>,
    swap_rx: mpsc::Receiver<SwapMessage>,
    retire_tx: mpsc::SyncSender<Arc<Vec<f32>>>,
    frame: usize,
    current_stream: u8,
    seen_switch_seq: u64,
    seen_neutral_seq: u64,
    seen_seek_seq: u64,
    transition: Transition,
    play_gain: f32,
    vol_gain: f32,
    handoff_gain: f32,
    handoff_step: f32,
    crossfade_frames: usize,
    seek_crossfade_frames: usize,
    gap_fade_frames: usize,
    gap_hold_frames: usize,
    play_fade_step: f32,
    vol_step: f32,
}

/// Startup bundle handed into the audio callback thread.
struct RendererInit {
    reference: Arc<Vec<f32>>,
    target: Arc<Vec<f32>>,
    spec: OutputSpec,
    total_frames: usize,
    atomics: Arc<AbxAtomics>,
    swap_rx: mpsc::Receiver<SwapMessage>,
    retire_tx: mpsc::SyncSender<Arc<Vec<f32>>>,
    initial_stream: u8,
    initial_frame: usize,
    initial_play_gain: f32,
    initial_handoff_gain: f32,
}

impl AbxRendererState {
    fn new(init: RendererInit) -> Self {
        let RendererInit {
            reference,
            target,
            spec,
            total_frames,
            atomics,
            swap_rx,
            retire_tx,
            initial_stream,
            initial_frame,
            initial_play_gain,
            initial_handoff_gain,
        } = init;
        let rate = spec.rate.max(1);
        let ms_to_frames = |ms: u32| -> usize {
            usize::try_from(u64::from(rate).saturating_mul(u64::from(ms)) / 1000)
                .unwrap_or(1)
                .max(1)
        };
        let play_frames = ms_to_frames(PLAY_FADE_MS);
        let glide_frames = ms_to_frames(HANDOFF_GLIDE_MS);
        let vol_gain = f32::from_bits(atomics.volume_gain_bits.load(Ordering::Relaxed));
        let handoff_step = (initial_handoff_gain - 1.0).abs() / (glide_frames as f32);
        Self {
            reference,
            target,
            prev_swapped: None,
            spec,
            total_frames,
            atomics,
            swap_rx,
            retire_tx,
            frame: initial_frame.min(total_frames.saturating_sub(1)),
            current_stream: initial_stream,
            seen_switch_seq: 0,
            seen_neutral_seq: 0,
            seen_seek_seq: 0,
            transition: Transition::Idle,
            play_gain: initial_play_gain,
            vol_gain,
            handoff_gain: initial_handoff_gain,
            handoff_step,
            crossfade_frames: ms_to_frames(CROSSFADE_MS),
            seek_crossfade_frames: ms_to_frames(SEEK_CROSSFADE_MS),
            gap_fade_frames: ms_to_frames(GAP_FADE_MS),
            gap_hold_frames: ms_to_frames(GAP_HOLD_MS),
            play_fade_step: 1.0 / (play_frames as f32),
            vol_step: 1.0 / (play_frames as f32),
        }
    }

    /// Locks the starting frame on the real-time callback thread at the exact
    /// sample instant of an in-callback live takeover.
    pub(crate) fn lock_live_frame(&mut self, frame: usize) {
        self.frame = frame.min(self.total_frames.saturating_sub(1));
        self.play_gain = 1.0;
        self.atomics
            .position_frames
            .store(self.frame as u64, Ordering::Relaxed);
    }

    pub(crate) fn total_frames(&self) -> usize {
        self.total_frames
    }

    fn raw_sample(&self, buf: &[f32], frame: usize, ch: usize) -> f32 {
        let idx = frame.saturating_mul(self.spec.channels).saturating_add(ch);
        buf.get(idx).copied().unwrap_or(0.0)
    }

    fn sample_from(&self, stream: u8, frame: usize, ch: usize, diff_boost: bool) -> f32 {
        match stream {
            0 => self.raw_sample(&self.reference, frame, ch),
            1 => self.raw_sample(&self.target, frame, ch),
            _ => {
                let a = self.raw_sample(&self.reference, frame, ch);
                let b = self.raw_sample(&self.target, frame, ch);
                let boost = if diff_boost { DIFF_BOOST_LINEAR } else { 1.0 };
                soft_limit((a - b) * boost)
            }
        }
    }

    fn sample_during_swap(&self, swapped_stream: u8, frame: usize, ch: usize, boost: bool) -> f32 {
        let prev = self.prev_swapped.as_deref();
        match self.current_stream {
            0 if swapped_stream == 0 => prev
                .map(|b| self.raw_sample(b, frame, ch))
                .unwrap_or_else(|| self.raw_sample(&self.reference, frame, ch)),
            1 if swapped_stream == 1 => prev
                .map(|b| self.raw_sample(b, frame, ch))
                .unwrap_or_else(|| self.raw_sample(&self.target, frame, ch)),
            2 => {
                let a = if swapped_stream == 0 {
                    prev.map(|b| self.raw_sample(b, frame, ch))
                        .unwrap_or_else(|| self.raw_sample(&self.reference, frame, ch))
                } else {
                    self.raw_sample(&self.reference, frame, ch)
                };
                let b = if swapped_stream == 1 {
                    prev.map(|p| self.raw_sample(p, frame, ch))
                        .unwrap_or_else(|| self.raw_sample(&self.target, frame, ch))
                } else {
                    self.raw_sample(&self.target, frame, ch)
                };
                let g = if boost { DIFF_BOOST_LINEAR } else { 1.0 };
                soft_limit((a - b) * g)
            }
            other => self.sample_from(other, frame, ch, boost),
        }
    }

    fn retire(&self, buf: Arc<Vec<f32>>) {
        let _ = self.retire_tx.try_send(buf);
    }

    fn poll_stream_swaps(&mut self) {
        let mut latest_ref: Option<Arc<Vec<f32>>> = None;
        let mut latest_target: Option<Arc<Vec<f32>>> = None;
        while let Ok(msg) = self.swap_rx.try_recv() {
            if msg.stream == 0 {
                if let Some(skipped) = latest_ref.replace(msg.pcm) {
                    self.retire(skipped);
                }
            } else if let Some(skipped) = latest_target.replace(msg.pcm) {
                self.retire(skipped);
            }
        }
        if let Some(new_ref) = latest_ref {
            self.apply_buffer_swap(0, new_ref);
        }
        if let Some(new_target) = latest_target {
            self.apply_buffer_swap(1, new_target);
        }
    }

    fn apply_buffer_swap(&mut self, stream: u8, new_buf: Arc<Vec<f32>>) {
        let audible = self.current_stream == stream || self.current_stream == 2;
        let target_slot = if stream == 0 {
            &mut self.reference
        } else {
            &mut self.target
        };
        let old = std::mem::replace(target_slot, new_buf);
        if self.play_gain > 0.0001 && audible && matches!(self.transition, Transition::Idle) {
            if let Some(old_prev) = self.prev_swapped.take() {
                self.retire(old_prev);
            }
            self.prev_swapped = Some(old);
            self.transition = Transition::StreamSwap {
                stream,
                pos: 0,
                len: self.crossfade_frames,
            };
        } else {
            self.retire(old);
        }
    }

    /// Fills one interleaved `f32` output buffer with zero heap allocations.
    pub(crate) fn render(&mut self, out: &mut [f32]) {
        let channels = self.spec.channels.max(1);
        let total = self.total_frames;
        if total == 0 {
            out.fill(0.0);
            return;
        }

        self.poll_stream_swaps();

        let loop_start =
            usize::try_from(self.atomics.loop_start.load(Ordering::Relaxed)).unwrap_or(0);
        let loop_end = usize::try_from(self.atomics.loop_end.load(Ordering::Relaxed)).unwrap_or(0);
        let has_loop = loop_end > loop_start && loop_end <= total;

        // Check for seek requests first.
        let seek_seq = self.atomics.seek_seq.load(Ordering::Acquire);
        if seek_seq != self.seen_seek_seq {
            self.seen_seek_seq = seek_seq;
            let raw_target =
                usize::try_from(self.atomics.seek_target.load(Ordering::Relaxed)).unwrap_or(0);
            let target = raw_target.min(total.saturating_sub(1));
            let old_frame = self.frame;
            let to_stream = match self.transition {
                Transition::Crossfade { to_stream, .. }
                | Transition::GapFadeOut { to_stream, .. }
                | Transition::GapHold { to_stream, .. }
                | Transition::GapFadeIn { to_stream, .. }
                | Transition::SeekCrossfade { to_stream, .. } => to_stream,
                Transition::StreamSwap { .. } => {
                    if let Some(old) = self.prev_swapped.take() {
                        self.retire(old);
                    }
                    self.current_stream
                }
                Transition::Idle => self.current_stream,
            };
            self.frame = target;
            if self.play_gain > 0.0001 && old_frame != target {
                self.transition = Transition::SeekCrossfade {
                    from_stream: self.current_stream,
                    to_stream,
                    from_frame: old_frame,
                    pos: 0,
                    len: self.seek_crossfade_frames,
                };
            } else {
                self.current_stream = to_stream;
                self.transition = Transition::Idle;
            }
            self.atomics
                .position_frames
                .store(self.frame as u64, Ordering::Relaxed);
            self.atomics
                .applied_seek_seq
                .store(seek_seq, Ordering::Release);
        }

        // Check for uniform neutral trial reset (vote while listening to X/Y).
        let neutral_seq = self.atomics.neutral_seq.load(Ordering::Acquire);
        if neutral_seq != self.seen_neutral_seq {
            self.seen_neutral_seq = neutral_seq;
            let to_stream = self.atomics.target_stream.load(Ordering::Acquire);
            let restart = self.atomics.neutral_restart.load(Ordering::Relaxed);
            let jump_to = restart.then_some(if has_loop { loop_start } else { 0 });
            if self.play_gain <= 0.0001 {
                self.current_stream = to_stream;
                if let Some(frame) = jump_to {
                    self.frame = frame.min(total.saturating_sub(1));
                }
                self.transition = Transition::Idle;
            } else {
                self.transition = Transition::GapFadeOut {
                    from_stream: self.current_stream,
                    to_stream,
                    jump_to,
                    pos: 0,
                    fade_len: self.gap_fade_frames,
                    hold_len: self.gap_hold_frames,
                };
            }
        }

        // Check for slot switch requests.
        let switch_seq = self.atomics.switch_seq.load(Ordering::Acquire);
        if switch_seq != self.seen_switch_seq {
            self.seen_switch_seq = switch_seq;
            let to_stream = self.atomics.target_stream.load(Ordering::Acquire);
            let gap_mode = self.atomics.switch_mode.load(Ordering::Relaxed) != 0;
            let restart = self.atomics.restart_on_switch.load(Ordering::Relaxed);
            let jump_to =
                (restart && to_stream != 2).then_some(if has_loop { loop_start } else { 0 });
            let from_stream = self.current_stream;
            if self.play_gain <= 0.0001 {
                self.current_stream = to_stream;
                if let Some(frame) = jump_to {
                    self.frame = frame.min(total.saturating_sub(1));
                }
                self.transition = Transition::Idle;
            } else if gap_mode {
                self.transition = Transition::GapFadeOut {
                    from_stream,
                    to_stream,
                    jump_to,
                    pos: 0,
                    fade_len: self.gap_fade_frames,
                    hold_len: self.gap_hold_frames,
                };
            } else if let Some(target_frame) = jump_to {
                let old_frame = self.frame;
                self.frame = target_frame.min(total.saturating_sub(1));
                self.transition = Transition::SeekCrossfade {
                    from_stream,
                    to_stream,
                    from_frame: old_frame,
                    pos: 0,
                    len: self.seek_crossfade_frames,
                };
            } else {
                self.transition = Transition::Crossfade {
                    from_stream,
                    to_stream,
                    pos: 0,
                    len: self.crossfade_frames,
                };
            }
        }

        let want_play = self.atomics.playing.load(Ordering::Acquire);
        let target_vol = f32::from_bits(self.atomics.volume_gain_bits.load(Ordering::Relaxed));
        let diff_boost = self.atomics.diff_boost.load(Ordering::Relaxed);

        for out_frame in out.chunks_exact_mut(channels) {
            let vol_diff = target_vol - self.vol_gain;
            if vol_diff.abs() <= self.vol_step {
                self.vol_gain = target_vol;
            } else {
                self.vol_gain += vol_diff.signum() * self.vol_step;
            }

            if want_play {
                self.play_gain = (self.play_gain + self.play_fade_step).min(1.0);
            } else {
                self.play_gain = (self.play_gain - self.play_fade_step).max(0.0);
            }

            if self.play_gain <= 0.0 {
                out_frame.fill(0.0);
                continue;
            }

            // Imperceptible glide of live-handoff gain back to headroom unity (1.0),
            // applied identically to Reference and Target so A/B stay matched.
            let hg_diff = 1.0 - self.handoff_gain;
            if hg_diff.abs() <= self.handoff_step {
                self.handoff_gain = 1.0;
            } else {
                self.handoff_gain += hg_diff.signum() * self.handoff_step;
            }

            let gain = self.play_gain * self.vol_gain * self.handoff_gain;
            let f = self.frame.min(total.saturating_sub(1));

            let loop_blend = if has_loop
                && matches!(self.transition, Transition::Idle)
                && f >= loop_end.saturating_sub(self.crossfade_frames)
                && f < loop_end
            {
                let into = f.saturating_sub(loop_end.saturating_sub(self.crossfade_frames));
                let len = self
                    .crossfade_frames
                    .min(loop_end.saturating_sub(loop_start));
                let wrap_frame = loop_start.saturating_add(into);
                if len > 0 && wrap_frame < loop_end {
                    let t = cosine_ramp(into, len);
                    Some((wrap_frame, t))
                } else {
                    None
                }
            } else {
                None
            };

            let mut advance = true;
            match self.transition {
                Transition::Idle => {
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        let s = if let Some((wf, t)) = loop_blend {
                            let cur = self.sample_from(self.current_stream, f, ch, diff_boost);
                            let nxt = self.sample_from(self.current_stream, wf, ch, diff_boost);
                            cur * (1.0 - t) + nxt * t
                        } else {
                            self.sample_from(self.current_stream, f, ch, diff_boost)
                        };
                        *slot = s * gain;
                    }
                }
                Transition::Crossfade {
                    from_stream,
                    to_stream,
                    pos,
                    len,
                } => {
                    let t = cosine_ramp(pos, len);
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        let a = self.sample_from(from_stream, f, ch, diff_boost);
                        let b = self.sample_from(to_stream, f, ch, diff_boost);
                        *slot = (a * (1.0 - t) + b * t) * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= len {
                        self.current_stream = to_stream;
                        self.transition = Transition::Idle;
                    } else {
                        self.transition = Transition::Crossfade {
                            from_stream,
                            to_stream,
                            pos: next_pos,
                            len,
                        };
                    }
                }
                Transition::StreamSwap { stream, pos, len } => {
                    let t = cosine_ramp(pos, len);
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        let old = self.sample_during_swap(stream, f, ch, diff_boost);
                        let new = self.sample_from(self.current_stream, f, ch, diff_boost);
                        *slot = (old * (1.0 - t) + new * t) * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= len {
                        if let Some(old) = self.prev_swapped.take() {
                            self.retire(old);
                        }
                        self.transition = Transition::Idle;
                    } else {
                        self.transition = Transition::StreamSwap {
                            stream,
                            pos: next_pos,
                            len,
                        };
                    }
                }
                Transition::GapFadeOut {
                    from_stream,
                    to_stream,
                    jump_to,
                    pos,
                    fade_len,
                    hold_len,
                } => {
                    let env = 1.0 - cosine_ramp(pos, fade_len);
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        *slot = self.sample_from(from_stream, f, ch, diff_boost) * env * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= fade_len {
                        self.current_stream = to_stream;
                        self.transition = Transition::GapHold {
                            to_stream,
                            jump_to,
                            pos: 0,
                            hold_len,
                            fade_len,
                        };
                    } else {
                        self.transition = Transition::GapFadeOut {
                            from_stream,
                            to_stream,
                            jump_to,
                            pos: next_pos,
                            fade_len,
                            hold_len,
                        };
                    }
                }
                Transition::GapHold {
                    to_stream,
                    jump_to,
                    pos,
                    hold_len,
                    fade_len,
                } => {
                    out_frame.fill(0.0);
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= hold_len {
                        if let Some(target_frame) = jump_to {
                            self.frame = target_frame.min(total.saturating_sub(1));
                            advance = false;
                        }
                        self.transition = Transition::GapFadeIn {
                            to_stream,
                            pos: 0,
                            fade_len,
                        };
                    } else {
                        self.transition = Transition::GapHold {
                            to_stream,
                            jump_to,
                            pos: next_pos,
                            hold_len,
                            fade_len,
                        };
                    }
                }
                Transition::GapFadeIn {
                    to_stream,
                    pos,
                    fade_len,
                } => {
                    let env = cosine_ramp(pos, fade_len);
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        *slot = self.sample_from(to_stream, f, ch, diff_boost) * env * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= fade_len {
                        self.current_stream = to_stream;
                        self.transition = Transition::Idle;
                    } else {
                        self.transition = Transition::GapFadeIn {
                            to_stream,
                            pos: next_pos,
                            fade_len,
                        };
                    }
                }
                Transition::SeekCrossfade {
                    from_stream,
                    to_stream,
                    from_frame,
                    pos,
                    len,
                } => {
                    let t = cosine_ramp(pos, len);
                    let old_f = from_frame.saturating_add(pos).min(total.saturating_sub(1));
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        let old_s = self.sample_from(from_stream, old_f, ch, diff_boost);
                        let new_s = self.sample_from(to_stream, f, ch, diff_boost);
                        *slot = (old_s * (1.0 - t) + new_s * t) * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= len {
                        self.current_stream = to_stream;
                        self.transition = Transition::Idle;
                    } else {
                        self.transition = Transition::SeekCrossfade {
                            from_stream,
                            to_stream,
                            from_frame,
                            pos: next_pos,
                            len,
                        };
                    }
                }
            }

            if advance {
                let prev_frame = self.frame;
                self.frame = self.frame.saturating_add(1);
                if has_loop && prev_frame < loop_end && self.frame >= loop_end {
                    let blended = self
                        .crossfade_frames
                        .min(loop_end.saturating_sub(loop_start));
                    self.frame = loop_start
                        .saturating_add(blended)
                        .min(loop_end.saturating_sub(1));
                } else if self.frame >= total {
                    self.frame = 0;
                }
            }
        }

        // Only publish callback frame when no newer seek arrived mid-buffer.
        if self.atomics.seek_seq.load(Ordering::Acquire) == self.seen_seek_seq {
            self.atomics
                .position_frames
                .store(self.frame as u64, Ordering::Relaxed);
        }
        for s in out.iter_mut() {
            *s = s.clamp(-1.0, 1.0);
        }
    }
}

/// Smooth soft-knee safety limiter capping boosted difference audio at `±0.95`.
fn soft_limit(sample: f32) -> f32 {
    0.95 * (sample / 0.95).tanh()
}

/// Smooth S-curve in `0.0..=1.0` with zero slope at both ends.
pub(crate) fn cosine_ramp(pos: usize, len: usize) -> f32 {
    if len == 0 {
        return 1.0;
    }
    let t = (pos as f32 / len as f32).clamp(0.0, 1.0);
    0.5 * (1.0 - (PI_F32 * t).cos())
}

/// Running output handle for an active ABX playback session.
#[derive(Debug)]
enum AbxOutputHandle {
    Standalone {
        stop: Option<mpsc::SyncSender<()>>,
        closed: mpsc::Receiver<()>,
    },
    Attached {
        detach: Arc<AtomicBool>,
        retired_rx: mpsc::Receiver<Box<AbxTakeover>>,
        active_flag: Arc<AtomicBool>,
    },
}

impl Drop for AbxOutputHandle {
    fn drop(&mut self) {
        match self {
            Self::Standalone { stop, closed } => {
                if stop.take().is_some() {
                    let _ = closed.recv_timeout(CLOSE_TIMEOUT);
                }
            }
            Self::Attached {
                detach,
                retired_rx,
                active_flag,
            } => {
                detach.store(true, Ordering::Release);
                // Receive & drop the retired `AbxTakeover` off the audio thread.
                let _ = retired_rx.recv_timeout(CLOSE_TIMEOUT);
                active_flag.store(false, Ordering::Release);
            }
        }
    }
}

/// Prepared, ready-to-play ABX audio session owning the aligned PCM buffers
/// and real-time output stream.
#[derive(Debug)]
pub struct AbxPlayer {
    atomics: Arc<AbxAtomics>,
    swap_tx: mpsc::SyncSender<SwapMessage>,
    retire_rx: mpsc::Receiver<Arc<Vec<f32>>>,
    spec: OutputSpec,
    total_frames: usize,
    dsp: AbxDspReport,
    waveform: Vec<u8>,
    curve: VolumeCurve,
    volume: f32,
    _output: AbxOutputHandle,
}

impl AbxPlayer {
    /// Starts real-time ABX playback from an already-decoded [`AbxMaster`] and
    /// an optional [`AbxLossyRung`]. Passing `None` starts Lossless playback
    /// immediately while the first lossy rung encodes in the background.
    pub fn start(
        master: &AbxMaster,
        initial_lossy: Option<&AbxLossyRung>,
        config: AbxStartConfig,
    ) -> Result<Self, RenderError> {
        let volume = config.initial_volume.clamp(0.0, 1.0);
        let initial_stream = config.initial_stream.as_u8();
        let initial_frame = usize::try_from(
            u128::from(config.initial_position_ms) * u128::from(master.spec.rate) / 1000,
        )
        .unwrap_or(0)
        .min(master.total_frames.saturating_sub(1));
        let atomics = Arc::new(AbxAtomics::new(
            initial_stream,
            initial_frame as u64,
            config.curve.gain(volume),
        ));
        let (swap_tx, swap_rx) = mpsc::sync_channel::<SwapMessage>(8);
        let (retire_tx, retire_rx) = mpsc::sync_channel::<Arc<Vec<f32>>>(16);
        let (target_pcm, dsp) = match initial_lossy {
            Some(rung) => (Arc::clone(&rung.pcm), rung.dsp),
            None => (Arc::clone(&master.pcm), master.master_only_dsp()),
        };
        let init = RendererInit {
            reference: Arc::clone(&master.pcm),
            target: target_pcm,
            spec: master.spec,
            total_frames: master.total_frames,
            atomics: Arc::clone(&atomics),
            swap_rx,
            retire_tx,
            initial_stream,
            initial_frame,
            initial_play_gain: 0.0,
            initial_handoff_gain: 1.0,
        };
        let handle = start_output(&config.output, init)?;

        Ok(Self {
            atomics,
            swap_tx,
            retire_rx,
            spec: master.spec,
            total_frames: master.total_frames,
            dsp,
            waveform: master.waveform.clone(),
            curve: config.curve,
            volume,
            _output: handle,
        })
    }

    /// Builds a live in-callback [`AbxTakeover`] and its paired control handle
    /// so an already-playing `AudioRenderer` can phase-lock and crossfade into
    /// ABX on the same `cpal` stream with zero silence gap.
    pub fn prepare_takeover(
        master: &AbxMaster,
        volume: f32,
        curve: VolumeCurve,
        expected_span: u64,
        frame_offset: Option<i64>,
        fallback_position_ms: u64,
        handoff_gain: f32,
    ) -> (AbxTakeover, AbxPendingAttach) {
        let volume = volume.clamp(0.0, 1.0);
        let fallback_frame =
            usize::try_from(u128::from(fallback_position_ms) * u128::from(master.spec.rate) / 1000)
                .unwrap_or(0)
                .min(master.total_frames.saturating_sub(1));
        let atomics = Arc::new(AbxAtomics::new(
            AbxOutputStream::Reference.as_u8(),
            fallback_frame as u64,
            curve.gain(volume),
        ));
        atomics.playing.store(true, Ordering::Release);
        let (swap_tx, swap_rx) = mpsc::sync_channel::<SwapMessage>(8);
        let (retire_tx, retire_rx) = mpsc::sync_channel::<Arc<Vec<f32>>>(16);
        let state = Box::new(AbxRendererState::new(RendererInit {
            reference: Arc::clone(&master.pcm),
            target: Arc::clone(&master.pcm),
            spec: master.spec,
            total_frames: master.total_frames,
            atomics: Arc::clone(&atomics),
            swap_rx,
            retire_tx,
            initial_stream: AbxOutputStream::Reference.as_u8(),
            initial_frame: fallback_frame,
            initial_play_gain: 0.0,
            initial_handoff_gain: handoff_gain.clamp(0.25, 1.5),
        }));
        let detach = Arc::new(AtomicBool::new(false));
        let (takeover_retire_tx, retired_rx) = mpsc::sync_channel::<Box<AbxTakeover>>(1);
        let rate = master.spec.rate.max(1);
        let blend_len = usize::try_from(u64::from(rate) * u64::from(CROSSFADE_MS) / 1000)
            .unwrap_or(1)
            .max(1);
        let detach_len = usize::try_from(u64::from(rate) * 10 / 1000)
            .unwrap_or(1)
            .max(1);
        let takeover = AbxTakeover {
            state,
            expected_span,
            frame_offset,
            fallback_frame,
            blend_pos: 0,
            blend_len,
            detach: Arc::clone(&detach),
            detaching: false,
            detach_pos: 0,
            detach_len,
            retire_tx: takeover_retire_tx,
        };
        let pending = AbxPendingAttach {
            atomics,
            swap_tx,
            retire_rx,
            spec: master.spec,
            total_frames: master.total_frames,
            dsp: master.master_only_dsp(),
            waveform: master.waveform.clone(),
            curve,
            volume,
            detach,
            retired_rx,
        };
        (takeover, pending)
    }

    /// Hot-swaps the active target (lossy) buffer without stopping audio,
    /// losing playhead position, or clearing loop bounds.
    pub fn swap_lossy(&mut self, rung: &AbxLossyRung) {
        while self.retire_rx.try_recv().is_ok() {}
        let _ = self.swap_tx.try_send(SwapMessage {
            stream: 1,
            pcm: Arc::clone(&rung.pcm),
        });
        self.dsp = rung.dsp;
    }

    /// Hot-swaps Stream 0 (Reference) for codec-vs-codec or multi-copy shootouts.
    pub fn swap_reference(&mut self, pcm: Arc<Vec<f32>>) {
        while self.retire_rx.try_recv().is_ok() {}
        let _ = self.swap_tx.try_send(SwapMessage { stream: 0, pcm });
    }

    pub fn dsp_report(&self) -> AbxDspReport {
        self.dsp
    }

    pub fn waveform(&self) -> &[u8] {
        &self.waveform
    }

    pub fn is_playing(&self) -> bool {
        self.atomics.playing.load(Ordering::Acquire)
    }

    pub fn set_playing(&self, playing: bool) {
        self.atomics.playing.store(playing, Ordering::Release);
    }

    pub fn position_ms(&self) -> u64 {
        let frames = if self.atomics.seek_seq.load(Ordering::Acquire)
            != self.atomics.applied_seek_seq.load(Ordering::Acquire)
        {
            self.atomics.seek_target.load(Ordering::Relaxed)
        } else {
            self.atomics.position_frames.load(Ordering::Relaxed)
        };
        frames.saturating_mul(1000) / u64::from(self.spec.rate.max(1))
    }

    pub fn duration_ms(&self) -> u64 {
        self.dsp.duration_ms
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        let gain = self.curve.gain(self.volume);
        self.atomics
            .volume_gain_bits
            .store(gain.to_bits(), Ordering::Relaxed);
    }

    /// Switches playback to Reference, Target, or Diff (`A − B`).
    /// Always bumps `switch_seq` so switch-gap and restart-on-switch behave
    /// identically even when switching to the same underlying stream.
    pub fn switch_stream(&self, stream: AbxOutputStream) {
        self.atomics
            .target_stream
            .store(stream.as_u8(), Ordering::Release);
        self.atomics.switch_seq.fetch_add(1, Ordering::AcqRel);
    }

    /// Forces an identical brief silence dip (and optional jump back to loop
    /// start) when a trial vote re-rolls X/Y, preventing seamless-mode cue leaks.
    pub fn neutral_trial_reset(&self, stream: AbxOutputStream, restart_loop: bool) {
        self.atomics
            .target_stream
            .store(stream.as_u8(), Ordering::Release);
        self.atomics
            .neutral_restart
            .store(restart_loop, Ordering::Relaxed);
        self.atomics.neutral_seq.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_switch_mode(&self, mode: AbxSwitchMode) {
        let raw = match mode {
            AbxSwitchMode::Seamless => 0,
            AbxSwitchMode::Gap => 1,
        };
        self.atomics.switch_mode.store(raw, Ordering::Relaxed);
    }

    pub fn set_restart_on_switch(&self, restart: bool) {
        self.atomics
            .restart_on_switch
            .store(restart, Ordering::Relaxed);
    }

    pub fn set_diff_boost(&self, boost: bool) {
        self.atomics.diff_boost.store(boost, Ordering::Relaxed);
    }

    pub fn seek_ms(&self, position_ms: u64) {
        let target = self
            .ms_to_frame(position_ms)
            .min(self.total_frames.saturating_sub(1));
        self.atomics
            .seek_target
            .store(target as u64, Ordering::Relaxed);
        self.atomics.seek_seq.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_loop_ms(&self, start_ms: Option<u64>, end_ms: Option<u64>) {
        match (start_ms, end_ms) {
            (Some(s), Some(e)) if e > s => {
                let sf = self.ms_to_frame(s).min(self.total_frames.saturating_sub(1));
                let ef = self.ms_to_frame(e).min(self.total_frames);
                if ef > sf {
                    self.atomics.loop_start.store(sf as u64, Ordering::Relaxed);
                    self.atomics.loop_end.store(ef as u64, Ordering::Relaxed);
                    let cur = self.atomics.position_frames.load(Ordering::Relaxed);
                    if cur < sf as u64 || cur >= ef as u64 {
                        self.seek_ms(s);
                    }
                    return;
                }
                self.atomics.loop_start.store(0, Ordering::Relaxed);
                self.atomics.loop_end.store(0, Ordering::Relaxed);
            }
            _ => {
                self.atomics.loop_start.store(0, Ordering::Relaxed);
                self.atomics.loop_end.store(0, Ordering::Relaxed);
            }
        }
    }

    fn ms_to_frame(&self, ms: u64) -> usize {
        let frames = u128::from(ms) * u128::from(self.spec.rate) / 1000;
        usize::try_from(frames).unwrap_or(self.total_frames)
    }
}

/// Probes the output sample rate and channel count before decoding buffers.
fn probe_output_spec(output: &Output) -> Result<OutputSpec, RenderError> {
    match output {
        Output::Null { .. } => Ok(NULL_SPEC),
        #[cfg(feature = "audio-output")]
        Output::Default => {
            let device = cpal::default_host()
                .default_output_device()
                .ok_or_else(|| RenderError::new("output", "there is no default output device"))?;
            let config = device
                .default_output_config()
                .map_err(|e| RenderError::new("output", e.to_string()))?;
            Ok(OutputSpec {
                rate: config.sample_rate(),
                channels: usize::from(config.channels()),
            })
        }
        #[cfg(not(feature = "audio-output"))]
        Output::Default => Err(RenderError::new(
            "unsupported",
            "this server was built without audio output",
        )),
    }
}

/// Starts either the real `cpal` stream or a real-time null clock thread.
fn start_output(output: &Output, init: RendererInit) -> Result<AbxOutputHandle, RenderError> {
    match output {
        Output::Null { speed } => Ok(start_null_output(init, *speed)),
        #[cfg(feature = "audio-output")]
        Output::Default => start_cpal_output(init),
        #[cfg(not(feature = "audio-output"))]
        Output::Default => {
            let _ = init;
            Err(RenderError::new(
                "unsupported",
                "this server was built without audio output",
            ))
        }
    }
}

fn start_null_output(init: RendererInit, speed: u32) -> AbxOutputHandle {
    let (stop, stopped) = mpsc::sync_channel::<()>(1);
    let (ending, closed) = mpsc::sync_channel::<()>(0);
    let rate = init.spec.rate.max(1);
    let channels = init.spec.channels.max(1);
    let speed = speed.max(1);
    let _ = std::thread::Builder::new()
        .name("ritornel-abx-null".to_owned())
        .spawn(move || {
            let _ending = ending;
            let mut state = AbxRendererState::new(init);
            let chunk_frames = (rate as usize / 50).max(64);
            let mut scratch = vec![0.0_f32; chunk_frames * channels];
            let step =
                Duration::from_millis(20 / u64::from(speed).max(1)).max(Duration::from_millis(1));
            let mut next = Instant::now() + step;
            loop {
                let wait = next.saturating_duration_since(Instant::now());
                match stopped.recv_timeout(wait) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        state.render(&mut scratch);
                        next += step;
                        let now = Instant::now();
                        if next + step < now {
                            next = now + step;
                        }
                    }
                }
            }
        });
    AbxOutputHandle::Standalone {
        stop: Some(stop),
        closed,
    }
}

#[cfg(feature = "audio-output")]
fn start_cpal_output(init: RendererInit) -> Result<AbxOutputHandle, RenderError> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), RenderError>>(1);
    let (stop, stopped) = mpsc::sync_channel::<()>(1);
    let (ending, closed) = mpsc::sync_channel::<()>(0);

    std::thread::Builder::new()
        .name("ritornel-abx-output".to_owned())
        .spawn(move || {
            let _ending = ending;
            let open = || -> Result<cpal::Stream, RenderError> {
                let device = cpal::default_host()
                    .default_output_device()
                    .ok_or_else(|| {
                        RenderError::new("output", "there is no default output device")
                    })?;
                let config = device
                    .default_output_config()
                    .map_err(|e| RenderError::new("output", e.to_string()))?;
                let stream_config = cpal::StreamConfig {
                    channels: config.channels(),
                    sample_rate: config.sample_rate(),
                    buffer_size: cpal::BufferSize::Default,
                };
                let mut state = AbxRendererState::new(init);
                let stream = device
                    .build_output_stream(
                        stream_config,
                        move |data: &mut [f32], _| state.render(data),
                        move |err| {
                            tracing::warn!(error = %err, "ABX audio output stream error");
                        },
                        None,
                    )
                    .map_err(|e| RenderError::new("output", e.to_string()))?;
                stream
                    .play()
                    .map_err(|e| RenderError::new("output", e.to_string()))?;
                Ok(stream)
            };
            match open() {
                Ok(stream) => {
                    let _ = ready_tx.send(Ok(()));
                    let _ = stopped.recv();
                    drop(stream);
                }
                Err(error) => {
                    let _ = ready_tx.send(Err(error));
                }
            }
        })
        .map_err(|e| RenderError::new("output", e.to_string()))?;

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(AbxOutputHandle::Standalone {
            stop: Some(stop),
            closed,
        }),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(RenderError::new(
            "output",
            "opening ABX audio output timed out",
        )),
    }
}

/// Decodes a file through `ritornel-audio`'s `Source` and `Convert` to `spec`.
fn decode_file_to_spec(
    path: &Path,
    facts: Option<FileFacts>,
    spec: OutputSpec,
) -> Result<Vec<f32>, RenderError> {
    let opened = ritornel_audio::decode::Opened::open(path, facts)
        .map_err(|e| RenderError::new(e.reason, e.message))?;
    let mut source = Source::of(&opened, 0).map_err(|e| RenderError::new(e.reason, e.message))?;
    source
        .discover_channels()
        .map_err(|e| RenderError::new(e.reason, e.message))?;
    let (in_rate, in_channels) = source.spec();
    let mut convert = Convert::new(in_rate, in_channels, spec)
        .map_err(|e| RenderError::new(e.reason, e.message))?;

    let max_samples = usize::try_from(
        u64::from(spec.rate)
            .saturating_mul(MAX_ABX_SECONDS)
            .saturating_mul(spec.channels as u64),
    )
    .unwrap_or(usize::MAX);

    let mut pcm = Vec::new();
    let mut sink = |frames: &[f32]| -> bool {
        let room = max_samples.saturating_sub(pcm.len());
        if room == 0 {
            return false;
        }
        let take = frames.len().min(room);
        if let Some(slice) = frames.get(..take) {
            pcm.extend_from_slice(slice);
        }
        pcm.len() < max_samples
    };

    while source
        .next_frames()
        .map_err(|e| RenderError::new(e.reason, e.message))?
    {
        let keep_going = convert
            .push(source.frames(), &mut sink)
            .map_err(|e| RenderError::new(e.reason, e.message))?;
        if !keep_going {
            break;
        }
    }
    convert
        .finish(&mut sink)
        .map_err(|e| RenderError::new(e.reason, e.message))?;
    Ok(pcm)
}

/// Coarse-to-fine normalized cross-correlation with parabolic sub-sample
/// Hermite refinement, returning an aligned buffer of exact `master.len()`.
///
/// Positive lag means `lossy` starts *later* than `master` (contains leading
/// encoder/resampler delay), so `lag` leading frames are trimmed from `lossy`.
fn align_lossy_to_master(
    master: &[f32],
    mut lossy: Vec<f32>,
    spec: OutputSpec,
) -> Result<(Vec<f32>, f64, f64), RenderError> {
    let ch = spec.channels.max(1);
    let m_frames = master.len() / ch;
    let l_frames = lossy.len() / ch;
    let min_frames = m_frames.min(l_frames);
    if min_frames < 64 {
        return Err(RenderError::new(
            "unreadable",
            "audio is too short for ABX alignment",
        ));
    }

    let max_lag = (spec.rate as usize / 10).min(8_192).min(min_frames / 4);
    let win_len = (spec.rate as usize).min(min_frames.saturating_sub(2 * max_lag));

    let (best_lag, mut best_r, frac_delta, eval_start, fine_win) = if win_len < 64 || max_lag == 0 {
        (0_i64, 1.0_f64, 0.0_f64, 0_usize, 0_usize)
    } else {
        // Pick the highest-energy window so silent intros do not mislead alignment.
        let search_span = min_frames.saturating_sub(win_len + 2 * max_lag);
        let mut best_start = max_lag;
        let mut best_energy = -1.0_f64;
        for step in 0..=6 {
            let start = max_lag + (search_span * step) / 6;
            let e = mono_energy(master, ch, start, win_len.min(spec.rate as usize / 4));
            if e > best_energy {
                best_energy = e;
                best_start = start;
            }
        }

        // Stage 1: 8x downsampled coarse scan across [-max_lag, +max_lag].
        let dec = 8_usize;
        let coarse_win = (win_len / dec).clamp(16, 3_000);
        let coarse_max_lag = (max_lag / dec).max(1);
        let m_coarse = mono_decimated(master, ch, best_start, coarse_win, dec);
        let l_base = best_start.saturating_sub(coarse_max_lag * dec);
        let l_coarse_len = coarse_win + 2 * coarse_max_lag + 2;
        let l_coarse = mono_decimated(&lossy, ch, l_base, l_coarse_len, dec);

        // Keep top 3 distinct coarse peaks (preferring smaller |lag| on ties)
        // plus always check around 0 so periodic test tones never alias away.
        let mut peaks: [(i64, f64); 3] = [(0, -2.0); 3];
        for c_lag in -(coarse_max_lag as i64)..=(coarse_max_lag as i64) {
            let l_off = usize::try_from(c_lag + coarse_max_lag as i64).unwrap_or(0);
            let r = pearson_slices(
                &m_coarse,
                l_coarse.get(l_off..l_off + coarse_win).unwrap_or(&[]),
            );
            let lag_frames = c_lag * dec as i64;
            if let Some(worst_idx) = peaks
                .iter()
                .enumerate()
                .min_by(|a, b| {
                    a.1.1
                        .total_cmp(&b.1.1)
                        .then_with(|| b.1.0.abs().cmp(&a.1.0.abs()))
                })
                .map(|(idx, _)| idx)
                && let Some(slot) = peaks.get_mut(worst_idx)
                && (r > slot.1 + 1e-6
                    || ((r - slot.1).abs() <= 1e-6 && lag_frames.abs() < slot.0.abs()))
            {
                *slot = (lag_frames, r);
            }
        }

        // Stage 2: exact single-sample refinement around each coarse peak + lag 0.
        let fine_win = win_len.min(spec.rate as usize);
        let m_mono = mono_slice(master, ch, best_start, fine_win);
        let mut best_lag: i64 = 0;
        let mut best_r: f64 = -2.0;
        let centers = [peaks[0].0, peaks[1].0, peaks[2].0, 0];

        for center in centers {
            let lo = (center - (dec as i64 * 2)).max(-(max_lag as i64));
            let hi = (center + (dec as i64 * 2)).min(max_lag as i64);
            for lag in lo..=hi {
                let Ok(l_start) = usize::try_from(best_start as i64 + lag) else {
                    continue;
                };
                if l_start.saturating_add(fine_win) > l_frames {
                    continue;
                }
                let r = pearson_mono_against_interleaved(&m_mono, &lossy, ch, l_start);
                if r > best_r + 1e-6 || ((r - best_r).abs() <= 1e-6 && lag.abs() < best_lag.abs()) {
                    best_r = r;
                    best_lag = lag;
                }
            }
        }

        // Stage 3: parabolic sub-sample estimate around `best_lag`.
        let frac = if let (Ok(lm), Ok(lp)) = (
            usize::try_from(best_start as i64 + best_lag - 1),
            usize::try_from(best_start as i64 + best_lag + 1),
        ) && lp.saturating_add(fine_win) <= l_frames
        {
            let r_m = pearson_mono_against_interleaved(&m_mono, &lossy, ch, lm);
            let r_p = pearson_mono_against_interleaved(&m_mono, &lossy, ch, lp);
            let denom = r_m - 2.0 * best_r + r_p;
            if denom < -1e-9 {
                (0.5 * (r_m - r_p) / denom).clamp(-0.5, 0.5)
            } else {
                0.0
            }
        } else {
            0.0
        };

        (
            best_lag,
            best_r.clamp(-1.0, 1.0),
            frac,
            best_start,
            fine_win,
        )
    };

    if best_lag > 0 {
        let drop_samples = usize::try_from(best_lag).unwrap_or(0).saturating_mul(ch);
        if drop_samples < lossy.len() {
            lossy.drain(..drop_samples);
        }
    } else if best_lag < 0 {
        let pad_samples = usize::try_from(-best_lag).unwrap_or(0).saturating_mul(ch);
        let mut shifted = vec![0.0_f32; pad_samples.saturating_add(lossy.len())];
        if let Some(dst) = shifted.get_mut(pad_samples..) {
            dst.copy_from_slice(&lossy);
        }
        lossy = shifted;
    }

    // Keep exact master length so playhead and loop bounds stay identical across rungs.
    lossy.resize(master.len(), 0.0);

    // Apply fractional cubic Hermite shift only when it measurably improves correlation.
    let mut final_lag = best_lag as f64;
    if frac_delta.abs() > 0.015 && fine_win >= 64 && eval_start + fine_win <= m_frames {
        let candidate = fractional_shift_hermite(&lossy, ch, frac_delta);
        let m_mono = mono_slice(master, ch, eval_start, fine_win);
        let r_frac = pearson_mono_against_interleaved(&m_mono, &candidate, ch, eval_start);
        if r_frac > best_r + 1e-6 {
            lossy = candidate;
            best_r = r_frac.clamp(-1.0, 1.0);
            final_lag = best_lag as f64 + frac_delta;
        }
    }

    Ok((lossy, final_lag, best_r))
}

/// Shifts an interleaved PCM buffer by `delta` frames (`-0.5..=0.5`) using
/// 4-point Catmull-Rom / cubic Hermite interpolation (`out[f] = in[f + delta]`).
fn fractional_shift_hermite(buf: &[f32], ch: usize, delta: f64) -> Vec<f32> {
    let frames = buf.len() / ch.max(1);
    if frames < 4 {
        return buf.to_vec();
    }
    let mut out = vec![0.0_f32; buf.len()];
    let (base_offset, t) = if delta >= 0.0 {
        (0_isize, delta as f32)
    } else {
        (-1_isize, (1.0 + delta) as f32)
    };
    let t2 = t * t;
    let t3 = t2 * t;
    let last = (frames - 1) as isize;

    for f in 0..frames {
        let center = f as isize + base_offset;
        let i0 = (center - 1).clamp(0, last) as usize;
        let i1 = center.clamp(0, last) as usize;
        let i2 = (center + 1).clamp(0, last) as usize;
        let i3 = (center + 2).clamp(0, last) as usize;
        for c in 0..ch {
            let y0 = buf.get(i0 * ch + c).copied().unwrap_or(0.0);
            let y1 = buf.get(i1 * ch + c).copied().unwrap_or(0.0);
            let y2 = buf.get(i2 * ch + c).copied().unwrap_or(0.0);
            let y3 = buf.get(i3 * ch + c).copied().unwrap_or(0.0);
            let a0 = -0.5 * y0 + 1.5 * y1 - 1.5 * y2 + 0.5 * y3;
            let a1 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
            let a2 = -0.5 * y0 + 0.5 * y2;
            let a3 = y1;
            if let Some(dst) = out.get_mut(f * ch + c) {
                *dst = a0 * t3 + a1 * t2 + a2 * t + a3;
            }
        }
    }
    out
}

/// Computes symmetric codec-error heatmap, top divergence hotspots, and
/// averaged log-frequency spectrum for any aligned pair of streams.
pub fn analyze_pair(reference: &[f32], target: &[f32], spec: OutputSpec) -> AbxPairAnalysis {
    let ch = spec.channels.max(1);
    let len = reference.len().min(target.len());
    let total_frames = len / ch;
    let duration_ms = u64::try_from(total_frames)
        .unwrap_or(0)
        .saturating_mul(1000)
        / u64::from(spec.rate.max(1));

    let mut diff_sum_sq = 0.0_f64;
    let mut ref_sum_sq = 0.0_f64;
    let mut bin_diff_rms = vec![0.0_f64; WAVEFORM_BINS];

    if total_frames > 0 {
        for (b, slot) in bin_diff_rms.iter_mut().enumerate() {
            let start = (b * total_frames) / WAVEFORM_BINS;
            let end = (((b + 1) * total_frames) / WAVEFORM_BINS)
                .max(start + 1)
                .min(total_frames);
            let mut b_diff = 0.0_f64;
            let mut count = 0_usize;
            for f in start..end {
                let base = f * ch;
                for c in 0..ch {
                    let a = f64::from(reference.get(base + c).copied().unwrap_or(0.0));
                    let bv = f64::from(target.get(base + c).copied().unwrap_or(0.0));
                    let d = a - bv;
                    b_diff += d * d;
                    diff_sum_sq += d * d;
                    ref_sum_sq += a * a;
                    count += 1;
                }
            }
            *slot = if count > 0 {
                (b_diff / count as f64).sqrt()
            } else {
                0.0
            };
        }
    }

    let residual_rms_db = if ref_sum_sq > 1e-18 && diff_sum_sq > 1e-24 {
        (10.0 * (diff_sum_sq / ref_sum_sq).log10()).clamp(-120.0, 0.0)
    } else {
        -120.0
    };

    // Scale the heatmap against the track's own 98th-percentile residual peak
    // while keeping identical streams (`residual < -85 dB`) completely flat at 0.
    let mut sorted = bin_diff_rms.clone();
    sorted.sort_by(f64::total_cmp);
    let ref_peak = sorted
        .get((sorted.len().saturating_mul(98)) / 100)
        .copied()
        .unwrap_or(0.0);
    let audibility_gate = ((residual_rms_db + 85.0) / 30.0).clamp(0.0, 1.0);
    let diff_heatmap: Vec<u8> = if ref_peak <= 1e-7 || audibility_gate <= 0.0 {
        vec![0; WAVEFORM_BINS]
    } else {
        bin_diff_rms
            .iter()
            .map(|&v| {
                let norm = (v / ref_peak).clamp(0.0, 1.0).powf(0.85) * audibility_gate;
                (norm * 100.0).round().clamp(0.0, 100.0) as u8
            })
            .collect()
    };

    // Pick up to 3 distinct peak divergence spots separated by at least ~6 s.
    let mut hotspots_ms = Vec::new();
    if ref_peak > 1e-7 && duration_ms > 0 {
        let min_sep_bins = ((6_000.0 / duration_ms as f64) * WAVEFORM_BINS as f64)
            .ceil()
            .max(10.0) as usize;
        let mut ranked: Vec<(usize, f64)> = bin_diff_rms
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, v)| v > ref_peak * 0.25)
            .collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        let mut chosen_bins: Vec<usize> = Vec::new();
        for (bin, _) in ranked {
            if chosen_bins
                .iter()
                .all(|&prev| prev.abs_diff(bin) >= min_sep_bins)
            {
                chosen_bins.push(bin);
                let center_ms =
                    ((bin as f64 + 0.5) / WAVEFORM_BINS as f64 * duration_ms as f64).round() as u64;
                hotspots_ms.push(center_ms.min(duration_ms));
                if hotspots_ms.len() >= MAX_HOTSPOTS {
                    break;
                }
            }
        }
    }

    let spectrum = compute_pair_spectrum(reference, target, spec);
    AbxPairAnalysis {
        diff_heatmap,
        hotspots_ms,
        spectrum,
        residual_rms_db,
    }
}

/// Computes averaged 48-band log-frequency spectra for Reference, Target, and Diff.
fn compute_pair_spectrum(reference: &[f32], target: &[f32], spec: OutputSpec) -> AbxSpectrum {
    const FFT_N: usize = 4096;
    const WINDOWS: usize = 24;
    const MIN_HZ: f64 = 40.0;

    let ch = spec.channels.max(1);
    let rate = f64::from(spec.rate.max(1));
    let max_hz = (rate * 0.5).clamp(MIN_HZ + 100.0, 22_000.0);
    let total_frames = reference.len().min(target.len()) / ch;

    if total_frames < FFT_N {
        return AbxSpectrum {
            reference_db: vec![0; SPECTRUM_BANDS],
            target_db: vec![0; SPECTRUM_BANDS],
            diff_db: vec![0; SPECTRUM_BANDS],
            min_hz: MIN_HZ as u32,
            max_hz: max_hz.round() as u32,
        };
    }

    let hann: Vec<f64> = (0..FFT_N)
        .map(|i| 0.5 * (1.0 - (2.0 * PI_F64 * i as f64 / (FFT_N - 1) as f64).cos()))
        .collect();

    let half = FFT_N / 2;
    let mut acc_ref = vec![0.0_f64; half];
    let mut acc_tgt = vec![0.0_f64; half];
    let mut acc_dif = vec![0.0_f64; half];
    let mut buf_re = vec![0.0_f64; FFT_N];
    let mut buf_im = vec![0.0_f64; FFT_N];

    let accumulate = |acc: &mut [f64], re: &[f64], im: &[f64]| {
        for ((slot, &r), &m) in acc.iter_mut().zip(re.iter()).zip(im.iter()) {
            *slot += r * r + m * m;
        }
    };

    let span = total_frames.saturating_sub(FFT_N);
    let mut used = 0_usize;
    for w in 0..WINDOWS {
        let start = if WINDOWS > 1 {
            (span * (w * 2 + 1)) / (WINDOWS * 2)
        } else {
            0
        };
        let energy = mono_energy(reference, ch, start, FFT_N);
        if energy < 1e-6 && w + 1 < WINDOWS {
            continue;
        }
        used += 1;

        for (i, ((re, im), &win)) in buf_re
            .iter_mut()
            .zip(buf_im.iter_mut())
            .zip(hann.iter())
            .enumerate()
        {
            *re = mono_at(reference, ch, start + i) * win;
            *im = 0.0;
        }
        fft_in_place(&mut buf_re, &mut buf_im);
        accumulate(&mut acc_ref, &buf_re, &buf_im);

        for (i, ((re, im), &win)) in buf_re
            .iter_mut()
            .zip(buf_im.iter_mut())
            .zip(hann.iter())
            .enumerate()
        {
            *re = mono_at(target, ch, start + i) * win;
            *im = 0.0;
        }
        fft_in_place(&mut buf_re, &mut buf_im);
        accumulate(&mut acc_tgt, &buf_re, &buf_im);

        for (i, ((re, im), &win)) in buf_re
            .iter_mut()
            .zip(buf_im.iter_mut())
            .zip(hann.iter())
            .enumerate()
        {
            let d = mono_at(reference, ch, start + i) - mono_at(target, ch, start + i);
            *re = d * win;
            *im = 0.0;
        }
        fft_in_place(&mut buf_re, &mut buf_im);
        accumulate(&mut acc_dif, &buf_re, &buf_im);
    }

    if used == 0 {
        return AbxSpectrum {
            reference_db: vec![0; SPECTRUM_BANDS],
            target_db: vec![0; SPECTRUM_BANDS],
            diff_db: vec![0; SPECTRUM_BANDS],
            min_hz: MIN_HZ as u32,
            max_hz: max_hz.round() as u32,
        };
    }

    let inv_used = 1.0 / (used as f64);
    let bin_hz = rate / FFT_N as f64;
    let log_min = MIN_HZ.ln();
    let log_max = max_hz.ln();

    let mut band_ref = Vec::with_capacity(SPECTRUM_BANDS);
    let mut band_tgt = Vec::with_capacity(SPECTRUM_BANDS);
    let mut band_dif = Vec::with_capacity(SPECTRUM_BANDS);
    let mut peak_power = 1e-18_f64;

    for band in 0..SPECTRUM_BANDS {
        let f0 = (log_min + (log_max - log_min) * (band as f64 / SPECTRUM_BANDS as f64)).exp();
        let f1 =
            (log_min + (log_max - log_min) * ((band + 1) as f64 / SPECTRUM_BANDS as f64)).exp();
        let k0 = ((f0 / bin_hz).floor() as usize).clamp(1, half - 1);
        let k1 = ((f1 / bin_hz).ceil() as usize).clamp(k0 + 1, half);
        let count = (k1 - k0) as f64;
        let pr = acc_ref.get(k0..k1).map_or(0.0, |s| s.iter().sum::<f64>()) * inv_used / count;
        let pt = acc_tgt.get(k0..k1).map_or(0.0, |s| s.iter().sum::<f64>()) * inv_used / count;
        let pd = acc_dif.get(k0..k1).map_or(0.0, |s| s.iter().sum::<f64>()) * inv_used / count;
        band_ref.push(pr);
        band_tgt.push(pt);
        band_dif.push(pd);
        peak_power = peak_power.max(pr).max(pt);
    }

    let to_u8 = |p: f64| -> u8 {
        let db = 10.0 * (p.max(1e-24) / peak_power).log10();
        (((db + 96.0) / 96.0) * 100.0).round().clamp(0.0, 100.0) as u8
    };

    AbxSpectrum {
        reference_db: band_ref.into_iter().map(to_u8).collect(),
        target_db: band_tgt.into_iter().map(to_u8).collect(),
        diff_db: band_dif.into_iter().map(to_u8).collect(),
        min_hz: MIN_HZ as u32,
        max_hz: max_hz.round() as u32,
    }
}

/// Iterative radix-2 Cooley-Tukey FFT (`re.len() == im.len()`, power of 2).
fn fft_in_place(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    if n <= 1 || !n.is_power_of_two() || im.len() != n {
        return;
    }
    let mut j = 0_usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2_usize;
    while len <= n {
        let half = len >> 1;
        let ang = -2.0 * PI_F64 / len as f64;
        let wlen_re = ang.cos();
        let wlen_im = ang.sin();
        for (re_blk, im_blk) in re.chunks_exact_mut(len).zip(im.chunks_exact_mut(len)) {
            let (re_lo, re_hi) = re_blk.split_at_mut(half);
            let (im_lo, im_hi) = im_blk.split_at_mut(half);
            let mut w_re = 1.0_f64;
            let mut w_im = 0.0_f64;
            for ((ur, ui), (vr, vi)) in re_lo
                .iter_mut()
                .zip(im_lo.iter_mut())
                .zip(re_hi.iter_mut().zip(im_hi.iter_mut()))
            {
                let u_re = *ur;
                let u_im = *ui;
                let v_re = *vr * w_re - *vi * w_im;
                let v_im = *vr * w_im + *vi * w_re;
                *ur = u_re + v_re;
                *ui = u_im + v_im;
                *vr = u_re - v_re;
                *vi = u_im - v_im;
                let next_re = w_re * wlen_re - w_im * wlen_im;
                w_im = w_re * wlen_im + w_im * wlen_re;
                w_re = next_re;
            }
        }
        len <<= 1;
    }
}

/// Direct Form II Transposed 2nd-order IIR biquad for ITU-R BS.1770-4 K-weighting.
#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    fn k_shelf(sample_rate_hz: f64) -> Self {
        let db = 3.999_843_853_973_347_f64;
        let f0 = 1_681.974_450_955_533_f64;
        let q = 0.707_175_236_955_419_6_f64;
        let k = (PI_F64 * f0 / sample_rate_hz.max(8_000.0)).tan();
        let vh = 10.0_f64.powf(db / 20.0);
        let vb = vh.powf(0.499_666_774_154_541_6);
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: (vh + vb * k / q + k * k) / a0,
            b1: 2.0 * (k * k - vh) / a0,
            b2: (vh - vb * k / q + k * k) / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn k_highpass(sample_rate_hz: f64) -> Self {
        let f0 = 38.135_470_876_024_44_f64;
        let q = 0.500_327_037_323_877_3_f64;
        let k = (PI_F64 * f0 / sample_rate_hz.max(8_000.0)).tan();
        let a0 = 1.0 + k / q + k * k;
        Self {
            b0: 1.0 / a0,
            b1: -2.0 / a0,
            b2: 1.0 / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / q + k * k) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }
}

/// Computes integrated ITU-R BS.1770-4 K-weighted RMS across all channels.
fn compute_k_weighted_rms(buf: &[f32], spec: OutputSpec) -> f64 {
    let ch = spec.channels.max(1);
    let frames = buf.len() / ch;
    if frames == 0 {
        return 0.0;
    }
    let fs = f64::from(spec.rate.max(8_000));
    let mut shelves = vec![Biquad::k_shelf(fs); ch];
    let mut hps = vec![Biquad::k_highpass(fs); ch];
    let mut sum = 0.0_f64;
    for frame in buf.chunks_exact(ch) {
        for ((&sample, shelf), hp) in frame.iter().zip(shelves.iter_mut()).zip(hps.iter_mut()) {
            let y1 = shelf.process(f64::from(sample));
            let y2 = hp.process(y1);
            sum += y2 * y2;
        }
    }
    (sum / (frames * ch) as f64).sqrt()
}

fn mono_energy(buf: &[f32], ch: usize, start_frame: usize, frames: usize) -> f64 {
    let mut sum = 0.0_f64;
    for f in start_frame..start_frame.saturating_add(frames) {
        let m = mono_at(buf, ch, f);
        sum += m * m;
    }
    sum
}

fn mono_at(buf: &[f32], ch: usize, frame: usize) -> f64 {
    let base = frame.saturating_mul(ch);
    let mut acc = 0.0_f64;
    for c in 0..ch {
        acc += f64::from(buf.get(base + c).copied().unwrap_or(0.0));
    }
    acc / (ch.max(1) as f64)
}

fn mono_slice(buf: &[f32], ch: usize, start_frame: usize, frames: usize) -> Vec<f64> {
    (start_frame..start_frame.saturating_add(frames))
        .map(|f| mono_at(buf, ch, f))
        .collect()
}

fn mono_decimated(buf: &[f32], ch: usize, start_frame: usize, bins: usize, dec: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(bins);
    for b in 0..bins {
        let base = start_frame.saturating_add(b.saturating_mul(dec));
        let mut acc = 0.0_f64;
        for k in 0..dec {
            acc += mono_at(buf, ch, base + k);
        }
        out.push(acc / (dec.max(1) as f64));
    }
    out
}

fn pearson_slices(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return 0.0;
    }
    let (mut dot, mut ea, mut eb) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        ea += x * x;
        eb += y * y;
    }
    let denom = (ea * eb).sqrt();
    if denom <= 1e-12 { 0.0 } else { dot / denom }
}

fn pearson_mono_against_interleaved(a: &[f64], b: &[f32], ch: usize, b_start: usize) -> f64 {
    let (mut dot, mut ea, mut eb) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (i, x) in a.iter().enumerate() {
        let y = mono_at(b, ch, b_start + i);
        dot += x * y;
        ea += x * x;
        eb += y * y;
    }
    let denom = (ea * eb).sqrt();
    if denom <= 1e-12 { 0.0 } else { dot / denom }
}

fn compute_rms(buf: &[f32]) -> f64 {
    if buf.is_empty() {
        return 0.0;
    }
    let sum: f64 = buf
        .iter()
        .map(|&s| {
            let v = f64::from(s);
            v * v
        })
        .sum();
    (sum / buf.len() as f64).sqrt()
}

/// Scales `lossy` so its ITU-R BS.1770-4 K-weighted loudness matches the
/// master (falling back to unweighted RMS if K-weighted energy is negligible).
/// Returns the pre-match delta in dB (`lossy` relative to `master`).
fn match_lossy_loudness(
    master_k_rms: f64,
    master_rms: f64,
    lossy: &mut [f32],
    spec: OutputSpec,
) -> f64 {
    let lossy_k = compute_k_weighted_rms(lossy, spec);
    let (ref_level, tgt_level) = if master_k_rms > 1e-7 && lossy_k > 1e-7 {
        (master_k_rms, lossy_k)
    } else {
        (master_rms, compute_rms(lossy))
    };
    if ref_level > 1e-9 && tgt_level > 1e-9 {
        let delta = 20.0 * (tgt_level / ref_level).log10();
        let scale = (ref_level / tgt_level).clamp(0.5, 2.0) as f32;
        for s in lossy.iter_mut() {
            *s *= scale;
        }
        delta
    } else {
        0.0
    }
}

/// Computes normalized `0..=100` visual waveform peak bars across the track.
fn compute_waveform(pcm: &[f32], channels: usize, bins: usize) -> Vec<u8> {
    let ch = channels.max(1);
    let total_frames = pcm.len() / ch;
    if total_frames == 0 || bins == 0 {
        return vec![0; bins];
    }
    let mut peaks = Vec::with_capacity(bins);
    let mut global_max = 0.0_f32;
    for b in 0..bins {
        let start = (b * total_frames) / bins;
        let end = (((b + 1) * total_frames) / bins)
            .max(start + 1)
            .min(total_frames);
        let mut p = 0.0_f32;
        for f in start..end {
            let base = f * ch;
            for c in 0..ch {
                p = p.max(pcm.get(base + c).copied().unwrap_or(0.0).abs());
            }
        }
        global_max = global_max.max(p);
        peaks.push(p);
    }
    let norm = global_max.max(1e-6);
    peaks
        .into_iter()
        .map(|p| {
            let shaped = (p / norm).clamp(0.0, 1.0).powf(0.7);
            (shaped * 100.0).round().clamp(0.0, 100.0) as u8
        })
        .collect()
}

/// Exact one-tailed binomial probability `P(X >= correct | n = total, p = 0.5)`.
pub fn binomial_p_value(correct: u32, total: u32) -> f64 {
    if total == 0 || correct == 0 {
        return 1.0;
    }
    if correct > total {
        return 0.0;
    }
    let n = total as usize;
    let k = correct as usize;
    let mut ln_fact = Vec::with_capacity(n + 1);
    ln_fact.push(0.0_f64);
    for i in 1..=n {
        let prev = ln_fact.last().copied().unwrap_or(0.0);
        ln_fact.push(prev + (i as f64).ln());
    }
    let ln_n = ln_fact.get(n).copied().unwrap_or(0.0);
    let ln_half_n = -(n as f64) * std::f64::consts::LN_2;
    let mut sum = 0.0_f64;
    for i in k..=n {
        let ln_i = ln_fact.get(i).copied().unwrap_or(0.0);
        let ln_ni = ln_fact.get(n - i).copied().unwrap_or(0.0);
        sum += (ln_n - ln_i - ln_ni + ln_half_n).exp();
    }
    sum.clamp(0.0, 1.0)
}

/// Fair coin flip (`true` or `false` with equal probability) backed by `entropy`.
pub fn coin_flip(entropy: &dyn crate::Entropy) -> Result<bool, RenderError> {
    let mut byte = [0_u8; 1];
    entropy
        .fill(&mut byte)
        .map_err(|e| RenderError::new("internal", format!("random generator failed: {e}")))?;
    Ok(byte.first().copied().unwrap_or(0) & 1 == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binomial_p_values_match_exact_abx_tables() {
        assert!((binomial_p_value(16, 16) - 0.000_015_258_789_062_5).abs() < 1e-12);
        assert!((binomial_p_value(13, 16) - 0.010_635_375_976_562_5).abs() < 1e-12);
        assert!((binomial_p_value(12, 16) - 0.038_406_372_070_312_5).abs() < 1e-12);
        assert!((binomial_p_value(8, 16) - 0.598_190_307_617_187_5).abs() < 1e-12);
        assert!((binomial_p_value(9, 10) - 0.010_742_187_5).abs() < 1e-12);
        assert!((binomial_p_value(0, 16) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn alignment_recovers_encoder_delay_and_k_weighted_loudness() {
        let spec = OutputSpec {
            rate: 48_000,
            channels: 2,
        };
        let frames = 48_000 * 2;
        let mut master = Vec::with_capacity(frames * 2);
        for f in 0..frames {
            let t = f as f32 / spec.rate as f32;
            let phase = 2.0 * PI_F32 * (180.0 * t + 1_200.0 * t * t);
            let s = 0.4 * phase.sin() + 0.25 * (phase * 2.3).cos() + 0.15 * (t * 713.0).sin();
            master.push(s);
            master.push(s * 0.9);
        }
        let delay = 1_105_usize;
        let gain = 10_f32.powf(1.5 / 20.0);
        let mut lossy = vec![0.0_f32; delay * 2];
        lossy.extend(master.iter().take((frames - delay) * 2).map(|s| s * gain));

        let (mut l, lag, corr) = align_lossy_to_master(&master, lossy, spec).unwrap();
        assert!((lag - 1_105.0).abs() < 0.05, "expected ~1105.0, got {lag}");
        assert!(corr > 0.999, "expected near-unity correlation, got {corr}");
        assert_eq!(master.len(), l.len());

        let master_k = compute_k_weighted_rms(&master, spec);
        let master_rms = compute_rms(&master);
        let delta_db = match_lossy_loudness(master_k, master_rms, &mut l, spec);
        assert!(
            (delta_db - 1.5).abs() < 0.15,
            "expected ~1.5 dB delta, got {delta_db}"
        );

        let post_db = 20.0 * (compute_k_weighted_rms(&l, spec) / master_k).log10();
        assert!(
            post_db.abs() < 0.001,
            "expected 0.00 dB post-match, got {post_db}"
        );
    }

    #[test]
    fn sub_sample_alignment_improves_fractional_delay_correlation() {
        let spec = OutputSpec {
            rate: 48_000,
            channels: 2,
        };
        let frames = 48_000 * 2;
        let mut master = Vec::with_capacity(frames * 2);
        let mut shifted = Vec::with_capacity(frames * 2);
        let frac = 0.35_f64;
        for f in 0..frames {
            let t0 = f as f64 / f64::from(spec.rate);
            let t1 = (f as f64 - frac) / f64::from(spec.rate);
            let sig = |t: f64| -> f32 {
                let s = 0.35 * (2.0 * PI_F64 * 1_100.0 * t).sin()
                    + 0.25 * (2.0 * PI_F64 * 3_700.0 * t).sin()
                    + 0.2 * (2.0 * PI_F64 * 7_200.0 * t).cos();
                s as f32
            };
            let m = sig(t0);
            let l = sig(t1);
            master.extend_from_slice(&[m, m]);
            shifted.extend_from_slice(&[l, l]);
        }
        let (_aligned, lag, corr) = align_lossy_to_master(&master, shifted, spec).unwrap();
        assert!(
            (lag - frac).abs() < 0.08,
            "expected sub-sample lag near +{frac}, got {lag}"
        );
        assert!(corr > 0.9995, "expected improved correlation, got {corr}");
    }

    #[test]
    fn pair_analysis_locates_divergence_hotspot_and_spectral_rolloff() {
        let spec = OutputSpec {
            rate: 48_000,
            channels: 2,
        };
        let frames = 48_000 * 4;
        let mut master = Vec::with_capacity(frames * 2);
        let mut lossy = Vec::with_capacity(frames * 2);
        for f in 0..frames {
            let t = f as f32 / spec.rate as f32;
            let low = 0.35 * (2.0 * PI_F32 * 440.0 * t).sin();
            let high = 0.25 * (2.0 * PI_F32 * 14_000.0 * t).sin();
            let burst = if (2.0..2.4).contains(&t) {
                0.35 * (2.0 * PI_F32 * 6_000.0 * t).sin()
            } else {
                0.0
            };
            master.extend_from_slice(&[low + high + burst, low + high + burst]);
            // Simulated lossy stream strips 14 kHz and drops the 2.0..2.4 s burst.
            lossy.extend_from_slice(&[low, low]);
        }

        let analysis = analyze_pair(&master, &lossy, spec);
        assert_eq!(analysis.diff_heatmap.len(), WAVEFORM_BINS);
        assert_eq!(analysis.spectrum.reference_db.len(), SPECTRUM_BANDS);
        assert!(!analysis.hotspots_ms.is_empty());
        // Primary hotspot must land near the 2.0–2.4 s burst.
        let top = analysis.hotspots_ms[0];
        assert!(
            (1_850..=2_550).contains(&top),
            "expected top hotspot around 2200 ms, got {top} ms"
        );
        // High-frequency spectrum bin (~14 kHz) must be visibly lower in lossy.
        let high_band = SPECTRUM_BANDS - 5;
        assert!(
            analysis.spectrum.reference_db[high_band] > analysis.spectrum.target_db[high_band] + 20
        );
        // Identical pair must yield flat zero heatmap.
        let identical = analyze_pair(&master, &master, spec);
        assert!(identical.diff_heatmap.iter().all(|&v| v == 0));
    }

    #[test]
    fn gap_mode_and_neutral_trial_reset_insert_identical_silence() {
        let spec = OutputSpec {
            rate: 1_000,
            channels: 2,
        };
        let total = 500;
        let atomics = Arc::new(AbxAtomics::new(0, 0, 1.0));
        atomics.playing.store(true, Ordering::Release);
        atomics.switch_mode.store(0, Ordering::Relaxed); // Seamless mode!
        let (_swap_tx, swap_rx) = mpsc::sync_channel(4);
        let (retire_tx, _retire_rx) = mpsc::sync_channel(4);

        let mut state = AbxRendererState::new(RendererInit {
            reference: Arc::new(vec![0.5; total * 2]),
            target: Arc::new(vec![-0.5; total * 2]),
            spec,
            total_frames: total,
            atomics: Arc::clone(&atomics),
            swap_rx,
            retire_tx,
            initial_stream: 0,
            initial_frame: 0,
            initial_play_gain: 0.0,
            initial_handoff_gain: 1.0,
        });
        let mut warmup = vec![0.0; 100 * 2];
        state.render(&mut warmup);
        assert!(warmup.last().copied().unwrap_or(0.0) > 0.45);

        // Even in Seamless mode, neutral_trial_reset must run a full silence dip
        // when staying on the same stream (eliminating vote-on-X leakage cues).
        atomics.target_stream.store(0, Ordering::Release);
        atomics.neutral_restart.store(false, Ordering::Relaxed);
        atomics.neutral_seq.fetch_add(1, Ordering::AcqRel);
        let mut after = vec![0.0; 100 * 2];
        state.render(&mut after);

        let mid_silent = after[30 * 2..60 * 2].iter().all(|&s| s == 0.0);
        assert!(
            mid_silent,
            "expected exact silence during neutral trial reset"
        );
        assert!(after.last().copied().unwrap_or(0.0) > 0.45);
    }

    #[test]
    fn diff_monitor_restart_on_switch_and_hot_swap_work_lock_free() {
        let spec = OutputSpec {
            rate: 1_000,
            channels: 2,
        };
        let total = 500;
        let atomics = Arc::new(AbxAtomics::new(0, 0, 1.0));
        atomics.playing.store(true, Ordering::Release);
        let (swap_tx, swap_rx) = mpsc::sync_channel(4);
        let (retire_tx, retire_rx) = mpsc::sync_channel(4);

        let mut state = AbxRendererState::new(RendererInit {
            reference: Arc::new(vec![0.4; total * 2]),
            target: Arc::new(vec![0.3; total * 2]),
            spec,
            total_frames: total,
            atomics: Arc::clone(&atomics),
            swap_rx,
            retire_tx,
            initial_stream: 0,
            initial_frame: 0,
            initial_play_gain: 0.0,
            initial_handoff_gain: 1.0,
        });
        let mut buf = vec![0.0; 40 * 2];
        state.render(&mut buf);
        assert!((buf.last().copied().unwrap_or(0.0) - 0.4).abs() < 0.01);

        // Switch to Diff (A - B = 0.1) with +12 dB boost (~0.4 -> soft-limited ~0.38).
        atomics.diff_boost.store(true, Ordering::Relaxed);
        atomics.target_stream.store(2, Ordering::Release);
        atomics.switch_seq.fetch_add(1, Ordering::AcqRel);
        let mut diff_buf = vec![0.0; 40 * 2];
        state.render(&mut diff_buf);
        let val = diff_buf.last().copied().unwrap_or(0.0);
        assert!(
            val > 0.30 && val < 0.45,
            "expected boosted diff ~0.38, got {val}"
        );

        // Enable restart-on-switch with a loop at 100..300 and switch to Target.
        atomics.loop_start.store(100, Ordering::Relaxed);
        atomics.loop_end.store(300, Ordering::Relaxed);
        atomics.restart_on_switch.store(true, Ordering::Relaxed);
        atomics.target_stream.store(1, Ordering::Release);
        atomics.switch_seq.fetch_add(1, Ordering::AcqRel);
        let mut restarted = vec![0.0; 20 * 2];
        state.render(&mut restarted);
        let pos = atomics.position_frames.load(Ordering::Relaxed);
        assert!(
            (105..=125).contains(&pos),
            "expected restart near loop start 100, got {pos}"
        );

        // Hot-swap target stream to -0.25 and verify retirement off-thread.
        swap_tx
            .send(SwapMessage {
                stream: 1,
                pcm: Arc::new(vec![-0.25; total * 2]),
            })
            .unwrap();
        let mut swapped = vec![0.0; 30 * 2];
        state.render(&mut swapped);
        assert!((swapped.last().copied().unwrap_or(0.0) + 0.25).abs() < 0.01);
        assert!(retire_rx.try_recv().is_ok());
    }

    #[test]
    fn live_slice_location_recovers_exact_sample_frame_and_gain() {
        let spec = OutputSpec {
            rate: 48_000,
            channels: 2,
        };
        let frames = 48_000 * 2;
        let mut pcm = Vec::with_capacity(frames * 2);
        for f in 0..frames {
            let t = f as f32 / spec.rate as f32;
            let phase = 2.0 * PI_F32 * (220.0 * t + 1_400.0 * t * t);
            let s = 0.35 * phase.sin() + 0.2 * (phase * 1.9).cos();
            pcm.extend_from_slice(&[s, s * 0.85]);
        }
        let master = AbxMaster {
            rms: compute_rms(&pcm),
            k_rms: compute_k_weighted_rms(&pcm, spec),
            headroom_scale_db: 0.0,
            spec,
            total_frames: frames,
            duration_ms: 2_000,
            waveform: vec![0; WAVEFORM_BINS],
            pcm: Arc::new(pcm),
        };
        // Simulate a live 512-sample mono slice ending at frame 54_321 scaled by 1.25x,
        // with a rough estimate that is off by 4_000 frames (~83 ms).
        let true_end = 54_321_usize;
        let true_start = true_end - 512;
        let live_scale = 1.25_f32;
        let snap: Vec<f32> = (true_start..true_end)
            .map(|f| (mono_at(master.pcm(), 2, f) as f32) * live_scale)
            .collect();

        let (matched_end, handoff_gain, corr) = master
            .locate_live_slice(&snap, true_end + 4_000)
            .expect("should locate live slice");
        assert_eq!(matched_end, true_end);
        assert!((handoff_gain - live_scale).abs() < 0.01);
        assert!(corr > 0.999);
    }

    #[test]
    fn seek_crossfade_blends_without_silence_dip_and_tracks_applied_seek() {
        let spec = OutputSpec {
            rate: 1_000,
            channels: 2,
        };
        let total = 500;
        let atomics = Arc::new(AbxAtomics::new(0, 0, 1.0));
        atomics.playing.store(true, Ordering::Release);
        let (_swap_tx, swap_rx) = mpsc::sync_channel(4);
        let (retire_tx, _retire_rx) = mpsc::sync_channel(4);

        let mut buf_data = vec![0.5_f32; total * 2];
        for s in buf_data.iter_mut().skip(200 * 2) {
            *s = 0.6;
        }
        let mut state = AbxRendererState::new(RendererInit {
            reference: Arc::new(buf_data.clone()),
            target: Arc::new(buf_data),
            spec,
            total_frames: total,
            atomics: Arc::clone(&atomics),
            swap_rx,
            retire_tx,
            initial_stream: 0,
            initial_frame: 0,
            initial_play_gain: 1.0,
            initial_handoff_gain: 1.0,
        });
        let mut warm = vec![0.0; 20 * 2];
        state.render(&mut warm);

        // Request a seek to frame 250.
        atomics.seek_target.store(250, Ordering::Relaxed);
        atomics.seek_seq.fetch_add(1, Ordering::AcqRel);
        let mut out = vec![0.0; 20 * 2];
        state.render(&mut out);

        // Crossfade between 0.5 and 0.6 must NEVER dip to zero!
        assert!(
            out.iter().all(|&s| (0.49..=0.61).contains(&s)),
            "seek crossfade dipped unexpectedly: min={:?}",
            out.iter().copied().fold(f32::INFINITY, f32::min)
        );
        assert_eq!(atomics.applied_seek_seq.load(Ordering::Acquire), 1);
        assert_eq!(atomics.position_frames.load(Ordering::Relaxed), 270);
    }
}
