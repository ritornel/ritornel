//! Seamless A/B and blind ABX listening test engine.
//!
//! Decodes a lossless master and a lossy derivative directly to the output
//! device's sample rate and channel count, aligns the two waveforms to integer
//! sample accuracy via coarse-to-fine cross-correlation, level-matches them by
//! integrated RMS with shared peak headroom, and plays them from RAM through a
//! lock-free, zero-allocation real-time audio callback (or a null clock for
//! headless tests).
//!
//! Switching between A, B, and X never touches disk, decoders, or listening
//! history. Every switch increments a shared sequence counter so switch-gap
//! mode runs an identical silence dip even when X matches the previously active
//! stream.

use std::f32::consts::PI;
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

/// Number of amplitude bins returned for the interactive loop/scrub waveform.
pub const WAVEFORM_BINS: usize = 200;

/// Default sample rate and channels when running headless or on `--output null`.
const NULL_SPEC: OutputSpec = OutputSpec {
    rate: 48_000,
    channels: 2,
};

/// Crossfade duration in seamless switch mode and loop wraps (milliseconds).
const CROSSFADE_MS: u32 = 5;

/// Switch-gap fade-out / fade-in duration (milliseconds).
const GAP_FADE_MS: u32 = 25;

/// Switch-gap silence duration (milliseconds).
const GAP_HOLD_MS: u32 = 40;

/// Play/pause and seek fade duration (milliseconds).
const PLAY_FADE_MS: u32 = 12;

/// How long dropping the ABX output waits for its stream thread to close.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Which stream slot the listener is auditing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbxSlot {
    A,
    B,
    X,
}

/// How transitions between A, B, and X are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbxSwitchMode {
    /// Instantaneous sample-aligned 5 ms cosine crossfade.
    Seamless,
    /// Identical brief fade-out, silence, and fade-in on every switch
    /// (including same-stream switches such as A → X when X == A).
    Gap,
}

/// Acoustic alignment and loudness-matching proof reported to the listener.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbxDspReport {
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub duration_ms: u64,
    pub alignment_lag_samples: i64,
    pub alignment_correlation: f64,
    pub loudness_delta_db: f64,
    pub headroom_scale_db: f64,
}

/// Decoded, headroom-safe lossless master cached in RAM for a track so
/// switching lossy bitrates never re-decodes FLAC or interrupts playback.
#[derive(Debug, Clone)]
pub struct AbxMaster {
    pcm: Arc<Vec<f32>>,
    rms: f64,
    headroom_scale_db: f64,
    spec: OutputSpec,
    total_frames: usize,
    duration_ms: u64,
    waveform: Vec<u8>,
}

impl AbxMaster {
    /// Decodes `master` once to `output`'s sample rate and channel count,
    /// applies conservative peak headroom, and computes its visual waveform.
    pub fn decode(
        master: &Path,
        master_facts: Option<FileFacts>,
        output: &Output,
    ) -> Result<Self, RenderError> {
        let spec = probe_output_spec(output)?;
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
        let waveform = compute_waveform(&pcm, ch, WAVEFORM_BINS);
        let duration_ms = u64::try_from(total_frames)
            .unwrap_or(0)
            .saturating_mul(1000)
            / u64::from(spec.rate.max(1));

        Ok(Self {
            pcm: Arc::new(pcm),
            rms,
            headroom_scale_db,
            spec,
            total_frames,
            duration_ms,
            waveform,
        })
    }

    pub fn pcm(&self) -> &[f32] {
        &self.pcm
    }

    pub fn spec(&self) -> OutputSpec {
        self.spec
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    pub fn waveform(&self) -> &[u8] {
        &self.waveform
    }

    /// Decodes `lossy_path`, aligns it sample-accurately to this immutable
    /// master, and RMS-matches its loudness.
    pub fn align_lossy(&self, lossy_path: &Path) -> Result<AbxLossyRung, RenderError> {
        let raw_lossy = decode_file_to_spec(lossy_path, None, self.spec)?;
        let (mut aligned_lossy, lag_samples, correlation) =
            align_lossy_to_master(&self.pcm, raw_lossy, self.spec)?;
        let loudness_delta_db = match_lossy_rms(self.rms, &mut aligned_lossy);

        // Hard-protect against any pathological lossy peak > 0.995 without
        // disturbing RMS matching.
        for s in &mut aligned_lossy {
            *s = s.clamp(-0.995, 0.995);
        }

        let dsp = AbxDspReport {
            sample_rate_hz: self.spec.rate,
            channels: u32::try_from(self.spec.channels).unwrap_or(2),
            duration_ms: self.duration_ms,
            alignment_lag_samples: lag_samples,
            alignment_correlation: correlation,
            loudness_delta_db,
            headroom_scale_db: self.headroom_scale_db,
        };

        Ok(AbxLossyRung {
            pcm: Arc::new(aligned_lossy),
            dsp,
        })
    }
}

/// One aligned, RMS-matched lossy bitrate buffer ready for instant hot-swap.
#[derive(Debug, Clone)]
pub struct AbxLossyRung {
    pcm: Arc<Vec<f32>>,
    dsp: AbxDspReport,
}

impl AbxLossyRung {
    pub fn dsp_report(&self) -> AbxDspReport {
        self.dsp
    }
}

/// Lock-free state shared between control RPCs and the real-time callback.
#[derive(Debug)]
struct AbxAtomics {
    playing: AtomicBool,
    /// `0` = lossless, `1` = lossy.
    target_stream: AtomicU8,
    /// Incremented on every slot switch (even if `target_stream` stays equal).
    switch_seq: AtomicU64,
    /// `0` = seamless crossfade, `1` = switch gap.
    switch_mode: AtomicU8,
    /// Current playback frame written by the audio callback / null clock.
    position_frames: AtomicU64,
    /// Seek request target frame and sequence counter.
    seek_target: AtomicU64,
    seek_seq: AtomicU64,
    /// Active loop region (`loop_end > loop_start` enables looping).
    loop_start: AtomicU64,
    loop_end: AtomicU64,
    /// Linear output amplitude factor (`f32::to_bits`).
    volume_gain_bits: AtomicU32,
}

impl AbxAtomics {
    fn new(initial_stream: u8, volume_gain: f32) -> Self {
        Self {
            playing: AtomicBool::new(false),
            target_stream: AtomicU8::new(initial_stream),
            switch_seq: AtomicU64::new(0),
            switch_mode: AtomicU8::new(0),
            position_frames: AtomicU64::new(0),
            seek_target: AtomicU64::new(0),
            seek_seq: AtomicU64::new(0),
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
    /// Smooth 5 ms crossfade from the previous lossy bitrate to a newly
    /// hot-swapped lossy bitrate while staying at the exact current frame.
    LossySwap {
        pos: usize,
        len: usize,
    },
    GapFadeOut {
        from_stream: u8,
        to_stream: u8,
        pos: usize,
        fade_len: usize,
        hold_len: usize,
    },
    GapHold {
        to_stream: u8,
        pos: usize,
        hold_len: usize,
        fade_len: usize,
    },
    GapFadeIn {
        to_stream: u8,
        pos: usize,
        fade_len: usize,
    },
    SeekFadeOut {
        stream: u8,
        target_frame: usize,
        pos: usize,
        len: usize,
    },
    SeekFadeIn {
        stream: u8,
        pos: usize,
        len: usize,
    },
}

/// Real-time audio rendering state run exclusively on the callback thread.
struct AbxRendererState {
    lossless: Arc<Vec<f32>>,
    lossy: Arc<Vec<f32>>,
    prev_lossy: Option<Arc<Vec<f32>>>,
    spec: OutputSpec,
    total_frames: usize,
    atomics: Arc<AbxAtomics>,
    swap_rx: mpsc::Receiver<Arc<Vec<f32>>>,
    retire_tx: mpsc::SyncSender<Arc<Vec<f32>>>,
    frame: usize,
    current_stream: u8,
    seen_switch_seq: u64,
    seen_seek_seq: u64,
    transition: Transition,
    play_gain: f32,
    vol_gain: f32,
    crossfade_frames: usize,
    gap_fade_frames: usize,
    gap_hold_frames: usize,
    play_fade_step: f32,
    vol_step: f32,
}

/// Startup bundle handed into the audio callback thread.
struct RendererInit {
    lossless: Arc<Vec<f32>>,
    lossy: Arc<Vec<f32>>,
    spec: OutputSpec,
    total_frames: usize,
    atomics: Arc<AbxAtomics>,
    swap_rx: mpsc::Receiver<Arc<Vec<f32>>>,
    retire_tx: mpsc::SyncSender<Arc<Vec<f32>>>,
    initial_stream: u8,
}

impl AbxRendererState {
    fn new(init: RendererInit) -> Self {
        let RendererInit {
            lossless,
            lossy,
            spec,
            total_frames,
            atomics,
            swap_rx,
            retire_tx,
            initial_stream,
        } = init;
        let rate = spec.rate.max(1);
        let ms_to_frames = |ms: u32| -> usize {
            usize::try_from(u64::from(rate).saturating_mul(u64::from(ms)) / 1000)
                .unwrap_or(1)
                .max(1)
        };
        let play_frames = ms_to_frames(PLAY_FADE_MS);
        let vol_gain = f32::from_bits(atomics.volume_gain_bits.load(Ordering::Relaxed));
        Self {
            lossless,
            lossy,
            prev_lossy: None,
            spec,
            total_frames,
            atomics,
            swap_rx,
            retire_tx,
            frame: 0,
            current_stream: initial_stream,
            seen_switch_seq: 0,
            seen_seek_seq: 0,
            transition: Transition::Idle,
            play_gain: 0.0,
            vol_gain,
            crossfade_frames: ms_to_frames(CROSSFADE_MS),
            gap_fade_frames: ms_to_frames(GAP_FADE_MS),
            gap_hold_frames: ms_to_frames(GAP_HOLD_MS),
            play_fade_step: 1.0 / (play_frames as f32),
            vol_step: 1.0 / (play_frames as f32),
        }
    }

    fn sample_from(&self, stream: u8, frame: usize, ch: usize) -> f32 {
        let idx = frame.saturating_mul(self.spec.channels).saturating_add(ch);
        let buf = if stream == 0 {
            &self.lossless
        } else {
            &self.lossy
        };
        buf.get(idx).copied().unwrap_or(0.0)
    }

    fn sample_prev_lossy(&self, frame: usize, ch: usize) -> f32 {
        let idx = frame.saturating_mul(self.spec.channels).saturating_add(ch);
        self.prev_lossy
            .as_ref()
            .and_then(|b| b.get(idx).copied())
            .unwrap_or_else(|| self.sample_from(1, frame, ch))
    }

    fn retire(&self, buf: Arc<Vec<f32>>) {
        let _ = self.retire_tx.try_send(buf);
    }

    fn poll_lossy_swap(&mut self) {
        let mut latest = None;
        while let Ok(next) = self.swap_rx.try_recv() {
            if let Some(skipped) = latest.replace(next) {
                self.retire(skipped);
            }
        }
        let Some(new_lossy) = latest else { return };
        let hearing_lossy = self.current_stream == 1
            || matches!(
                self.transition,
                Transition::Crossfade { to_stream: 1, .. }
                    | Transition::GapFadeIn { to_stream: 1, .. }
                    | Transition::LossySwap { .. }
            );
        if self.play_gain > 0.0001 && hearing_lossy && matches!(self.transition, Transition::Idle) {
            if let Some(old_prev) = self.prev_lossy.take() {
                self.retire(old_prev);
            }
            let old = std::mem::replace(&mut self.lossy, new_lossy);
            self.prev_lossy = Some(old);
            self.transition = Transition::LossySwap {
                pos: 0,
                len: self.crossfade_frames,
            };
        } else {
            let old = std::mem::replace(&mut self.lossy, new_lossy);
            self.retire(old);
        }
    }

    /// Fills one interleaved `f32` output buffer with zero heap allocations.
    fn render(&mut self, out: &mut [f32]) {
        let channels = self.spec.channels.max(1);
        let total = self.total_frames;
        if total == 0 {
            out.fill(0.0);
            return;
        }

        // Check for hot-swapped lossy bitrate buffer.
        self.poll_lossy_swap();

        // Check for seek requests first.
        let seek_seq = self.atomics.seek_seq.load(Ordering::Acquire);
        if seek_seq != self.seen_seek_seq {
            self.seen_seek_seq = seek_seq;
            let raw_target =
                usize::try_from(self.atomics.seek_target.load(Ordering::Relaxed)).unwrap_or(0);
            let target = raw_target.min(total.saturating_sub(1));
            if self.play_gain > 0.0001 {
                self.transition = Transition::SeekFadeOut {
                    stream: self.current_stream,
                    target_frame: target,
                    pos: 0,
                    len: self.crossfade_frames,
                };
            } else {
                self.frame = target;
                self.transition = Transition::Idle;
                self.atomics
                    .position_frames
                    .store(self.frame as u64, Ordering::Relaxed);
            }
        }

        // Check for slot switch requests.
        let switch_seq = self.atomics.switch_seq.load(Ordering::Acquire);
        if switch_seq != self.seen_switch_seq {
            self.seen_switch_seq = switch_seq;
            let to_stream = self.atomics.target_stream.load(Ordering::Acquire);
            let gap_mode = self.atomics.switch_mode.load(Ordering::Relaxed) != 0;
            let from_stream = self.current_stream;
            if self.play_gain <= 0.0001 {
                self.current_stream = to_stream;
                self.transition = Transition::Idle;
            } else if gap_mode {
                self.transition = Transition::GapFadeOut {
                    from_stream,
                    to_stream,
                    pos: 0,
                    fade_len: self.gap_fade_frames,
                    hold_len: self.gap_hold_frames,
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
        let loop_start =
            usize::try_from(self.atomics.loop_start.load(Ordering::Relaxed)).unwrap_or(0);
        let loop_end = usize::try_from(self.atomics.loop_end.load(Ordering::Relaxed)).unwrap_or(0);
        let has_loop = loop_end > loop_start && loop_end <= total;

        for out_frame in out.chunks_exact_mut(channels) {
            // Smooth volume changes to prevent zipper noise.
            let vol_diff = target_vol - self.vol_gain;
            if vol_diff.abs() <= self.vol_step {
                self.vol_gain = target_vol;
            } else {
                self.vol_gain += vol_diff.signum() * self.vol_step;
            }

            // Smooth play/pause envelope.
            if want_play {
                self.play_gain = (self.play_gain + self.play_fade_step).min(1.0);
            } else {
                self.play_gain = (self.play_gain - self.play_fade_step).max(0.0);
            }

            if self.play_gain <= 0.0 {
                out_frame.fill(0.0);
                continue;
            }

            let gain = self.play_gain * self.vol_gain;
            let f = self.frame.min(total.saturating_sub(1));

            // Loop boundary micro-crossfade near `loop_end`.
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
                            let cur = self.sample_from(self.current_stream, f, ch);
                            let nxt = self.sample_from(self.current_stream, wf, ch);
                            cur * (1.0 - t) + nxt * t
                        } else {
                            self.sample_from(self.current_stream, f, ch)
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
                        let a = self.sample_from(from_stream, f, ch);
                        let b = self.sample_from(to_stream, f, ch);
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
                Transition::LossySwap { pos, len } => {
                    let t = cosine_ramp(pos, len);
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        let old = self.sample_prev_lossy(f, ch);
                        let new = self.sample_from(1, f, ch);
                        *slot = (old * (1.0 - t) + new * t) * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= len {
                        if let Some(old) = self.prev_lossy.take() {
                            self.retire(old);
                        }
                        self.transition = Transition::Idle;
                    } else {
                        self.transition = Transition::LossySwap { pos: next_pos, len };
                    }
                }
                Transition::GapFadeOut {
                    from_stream,
                    to_stream,
                    pos,
                    fade_len,
                    hold_len,
                } => {
                    let env = 1.0 - cosine_ramp(pos, fade_len);
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        *slot = self.sample_from(from_stream, f, ch) * env * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= fade_len {
                        self.current_stream = to_stream;
                        self.transition = Transition::GapHold {
                            to_stream,
                            pos: 0,
                            hold_len,
                            fade_len,
                        };
                    } else {
                        self.transition = Transition::GapFadeOut {
                            from_stream,
                            to_stream,
                            pos: next_pos,
                            fade_len,
                            hold_len,
                        };
                    }
                }
                Transition::GapHold {
                    to_stream,
                    pos,
                    hold_len,
                    fade_len,
                } => {
                    out_frame.fill(0.0);
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= hold_len {
                        self.transition = Transition::GapFadeIn {
                            to_stream,
                            pos: 0,
                            fade_len,
                        };
                    } else {
                        self.transition = Transition::GapHold {
                            to_stream,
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
                        *slot = self.sample_from(to_stream, f, ch) * env * gain;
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
                Transition::SeekFadeOut {
                    stream,
                    target_frame,
                    pos,
                    len,
                } => {
                    let env = 1.0 - cosine_ramp(pos, len);
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        *slot = self.sample_from(stream, f, ch) * env * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= len {
                        self.frame = target_frame;
                        advance = false;
                        self.transition = Transition::SeekFadeIn {
                            stream,
                            pos: 0,
                            len,
                        };
                    } else {
                        self.transition = Transition::SeekFadeOut {
                            stream,
                            target_frame,
                            pos: next_pos,
                            len,
                        };
                    }
                }
                Transition::SeekFadeIn { stream, pos, len } => {
                    let env = cosine_ramp(pos, len);
                    for (ch, slot) in out_frame.iter_mut().enumerate() {
                        *slot = self.sample_from(stream, f, ch) * env * gain;
                    }
                    let next_pos = pos.saturating_add(1);
                    if next_pos >= len {
                        self.transition = Transition::Idle;
                    } else {
                        self.transition = Transition::SeekFadeIn {
                            stream,
                            pos: next_pos,
                            len,
                        };
                    }
                }
            }

            if advance {
                self.frame = self.frame.saturating_add(1);
                if has_loop {
                    if self.frame >= loop_end {
                        // Continue seamlessly past the already-blended loop head.
                        let blended = self
                            .crossfade_frames
                            .min(loop_end.saturating_sub(loop_start));
                        self.frame = loop_start
                            .saturating_add(blended)
                            .min(loop_end.saturating_sub(1));
                    } else if self.frame < loop_start {
                        self.frame = loop_start;
                    }
                } else if self.frame >= total {
                    // Wrap back to start cleanly so the listener can keep auditioning.
                    self.frame = 0;
                }
            }
        }

        self.atomics
            .position_frames
            .store(self.frame as u64, Ordering::Relaxed);
    }
}

/// Smooth S-curve in `0.0..=1.0` with zero slope at both ends.
fn cosine_ramp(pos: usize, len: usize) -> f32 {
    if len == 0 {
        return 1.0;
    }
    let t = (pos as f32 / len as f32).clamp(0.0, 1.0);
    0.5 * (1.0 - (PI * t).cos())
}

/// Running output handle for an active ABX playback session.
#[derive(Debug)]
struct AbxOutputHandle {
    stop: Option<mpsc::SyncSender<()>>,
    closed: mpsc::Receiver<()>,
}

impl Drop for AbxOutputHandle {
    fn drop(&mut self) {
        if self.stop.take().is_some() {
            let _ = self.closed.recv_timeout(CLOSE_TIMEOUT);
        }
    }
}

/// Prepared, ready-to-play ABX audio session owning the aligned PCM buffers
/// and real-time output stream.
#[derive(Debug)]
pub struct AbxPlayer {
    atomics: Arc<AbxAtomics>,
    swap_tx: mpsc::SyncSender<Arc<Vec<f32>>>,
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
    /// an aligned [`AbxLossyRung`]. Subsequent bitrate switches can hot-swap
    /// via [`Self::swap_lossy`] without interrupting playback.
    pub fn start(
        master: &AbxMaster,
        initial_lossy: &AbxLossyRung,
        output: &Output,
        curve: VolumeCurve,
        initial_volume: f32,
        initial_stream_is_lossless: bool,
    ) -> Result<Self, RenderError> {
        let volume = initial_volume.clamp(0.0, 1.0);
        let initial_stream = if initial_stream_is_lossless { 0 } else { 1 };
        let atomics = Arc::new(AbxAtomics::new(initial_stream, curve.gain(volume)));
        let (swap_tx, swap_rx) = mpsc::sync_channel::<Arc<Vec<f32>>>(8);
        let (retire_tx, retire_rx) = mpsc::sync_channel::<Arc<Vec<f32>>>(16);
        let init = RendererInit {
            lossless: Arc::clone(&master.pcm),
            lossy: Arc::clone(&initial_lossy.pcm),
            spec: master.spec,
            total_frames: master.total_frames,
            atomics: Arc::clone(&atomics),
            swap_rx,
            retire_tx,
            initial_stream,
        };
        let handle = start_output(output, init)?;

        Ok(Self {
            atomics,
            swap_tx,
            retire_rx,
            spec: master.spec,
            total_frames: master.total_frames,
            dsp: initial_lossy.dsp,
            waveform: master.waveform.clone(),
            curve,
            volume,
            _output: handle,
        })
    }

    /// Hot-swaps the active lossy bitrate buffer without stopping audio,
    /// losing playhead position, or clearing loop bounds.
    pub fn swap_lossy(&mut self, rung: &AbxLossyRung) {
        while self.retire_rx.try_recv().is_ok() {}
        let _ = self.swap_tx.try_send(Arc::clone(&rung.pcm));
        self.dsp = rung.dsp;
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
        let frames = self.atomics.position_frames.load(Ordering::Relaxed);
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

    /// Switches playback to lossless (`is_lossless = true`) or lossy (`false`).
    /// Always bumps `switch_seq` so switch-gap mode behaves identically even
    /// when switching to the same underlying stream.
    pub fn switch_stream(&self, is_lossless: bool) {
        self.atomics
            .target_stream
            .store(u8::from(!is_lossless), Ordering::Release);
        self.atomics.switch_seq.fetch_add(1, Ordering::AcqRel);
    }

    pub fn set_switch_mode(&self, mode: AbxSwitchMode) {
        let raw = match mode {
            AbxSwitchMode::Seamless => 0,
            AbxSwitchMode::Gap => 1,
        };
        self.atomics.switch_mode.store(raw, Ordering::Relaxed);
    }

    pub fn seek_ms(&self, position_ms: u64) {
        let target = self
            .ms_to_frame(position_ms)
            .min(self.total_frames.saturating_sub(1));
        self.atomics
            .seek_target
            .store(target as u64, Ordering::Relaxed);
        self.atomics
            .position_frames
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
            let chunk_frames = (rate as usize / 50).max(64); // 20 ms chunks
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
    AbxOutputHandle {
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
        Ok(Ok(())) => Ok(AbxOutputHandle {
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

/// Coarse-to-fine normalized cross-correlation aligning `lossy` to an
/// immutable `master`, returning a lossy buffer of exact `master.len()`.
///
/// Positive lag means `lossy` starts *later* than `master` (contains leading
/// encoder/resampler delay), so `lag` leading frames are trimmed from `lossy`.
fn align_lossy_to_master(
    master: &[f32],
    mut lossy: Vec<f32>,
    spec: OutputSpec,
) -> Result<(Vec<f32>, i64, f64), RenderError> {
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

    let (best_lag, correlation) = if win_len < 64 || max_lag == 0 {
        (0_i64, 1.0_f64)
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

        // Keep top 3 distinct coarse peaks so periodic tones do not trap us.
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
                .min_by(|a, b| a.1.1.total_cmp(&b.1.1))
                .map(|(idx, _)| idx)
                && let Some(slot) = peaks.get_mut(worst_idx)
                && r > slot.1
            {
                *slot = (lag_frames, r);
            }
        }

        // Stage 2: exact single-sample refinement around each coarse peak.
        let fine_win = win_len.min(spec.rate as usize);
        let m_mono = mono_slice(master, ch, best_start, fine_win);
        let mut best_lag: i64 = 0;
        let mut best_r: f64 = -2.0;

        for (center, _) in peaks {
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
        (best_lag, best_r.clamp(-1.0, 1.0))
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

    Ok((lossy, best_lag, correlation))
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

/// Scales `lossy` so its integrated RMS matches `master_rms`.
/// Returns the pre-match delta in dB (`lossy` relative to `master`).
fn match_lossy_rms(master_rms: f64, lossy: &mut [f32]) -> f64 {
    let rms_l = compute_rms(lossy);
    if master_rms > 1e-9 && rms_l > 1e-9 {
        let delta = 20.0 * (rms_l / master_rms).log10();
        let scale = (master_rms / rms_l).clamp(0.5, 2.0) as f32;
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
            // Mild power curve so quiet passages stay legible next to loud peaks.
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
    let n = usize::try_from(total).unwrap_or(0);
    let k = usize::try_from(correct).unwrap_or(0);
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
    fn alignment_recovers_exact_encoder_delay() {
        let spec = OutputSpec {
            rate: 48_000,
            channels: 2,
        };
        let frames = 48_000 * 2;
        let mut master = Vec::with_capacity(frames * 2);
        // Broadband pseudo-chirp + harmonics so correlation has a sharp peak.
        for f in 0..frames {
            let t = f as f32 / spec.rate as f32;
            let phase = 2.0 * PI * (180.0 * t + 1_200.0 * t * t);
            let s = 0.4 * phase.sin() + 0.25 * (phase * 2.3).cos() + 0.15 * (t * 713.0).sin();
            master.push(s);
            master.push(s * 0.9);
        }
        // Delay lossy by 1105 frames (typical LAME MP3 delay) and scale by +1.5 dB.
        let delay = 1_105_usize;
        let gain = 10_f32.powf(1.5 / 20.0);
        let mut lossy = vec![0.0_f32; delay * 2];
        lossy.extend(master.iter().take((frames - delay) * 2).map(|s| s * gain));

        let (mut l, lag, corr) = align_lossy_to_master(&master, lossy, spec).unwrap();
        assert_eq!(lag, 1_105);
        assert!(corr > 0.999, "expected near-unity correlation, got {corr}");
        assert_eq!(master.len(), l.len());

        let master_rms = compute_rms(&master);
        let delta_db = match_lossy_rms(master_rms, &mut l);
        assert!(
            (delta_db - 1.5).abs() < 0.15,
            "expected ~1.5 dB delta, got {delta_db}"
        );

        // After level matching, RMS should match within 0.001 dB.
        let post_db = 20.0 * (compute_rms(&l) / master_rms).log10();
        assert!(
            post_db.abs() < 0.001,
            "expected 0.00 dB post-match, got {post_db}"
        );
    }

    #[test]
    fn gap_mode_inserts_identical_silence_even_for_same_stream_switch() {
        let spec = OutputSpec {
            rate: 1_000,
            channels: 2,
        };
        let total = 500;
        let atomics = Arc::new(AbxAtomics::new(0, 1.0));
        atomics.playing.store(true, Ordering::Release);
        atomics.switch_mode.store(1, Ordering::Relaxed); // Gap mode
        let (_swap_tx, swap_rx) = mpsc::sync_channel(4);
        let (retire_tx, _retire_rx) = mpsc::sync_channel(4);

        let mut state = AbxRendererState::new(RendererInit {
            lossless: Arc::new(vec![0.5; total * 2]),
            lossy: Arc::new(vec![-0.5; total * 2]),
            spec,
            total_frames: total,
            atomics: Arc::clone(&atomics),
            swap_rx,
            retire_tx,
            initial_stream: 0,
        });
        let mut warmup = vec![0.0; 100 * 2];
        state.render(&mut warmup);
        assert!(warmup.last().copied().unwrap_or(0.0) > 0.45);

        // Switch from stream 0 -> stream 0 (same stream!) in Gap mode.
        atomics.target_stream.store(0, Ordering::Release);
        atomics.switch_seq.fetch_add(1, Ordering::AcqRel);
        let mut after = vec![0.0; 100 * 2];
        state.render(&mut after);

        // Frames ~25..65 must be exact silence during the gap hold.
        let mid_silent = after[30 * 2..60 * 2].iter().all(|&s| s == 0.0);
        assert!(mid_silent, "expected exact silence during switch-gap hold");
        assert!(after.last().copied().unwrap_or(0.0) > 0.45);
    }

    #[test]
    fn seamless_switch_and_hot_swap_preserve_frame_and_change_audio() {
        let spec = OutputSpec {
            rate: 1_000,
            channels: 2,
        };
        let total = 500;
        let atomics = Arc::new(AbxAtomics::new(0, 1.0));
        atomics.playing.store(true, Ordering::Release);
        let (swap_tx, swap_rx) = mpsc::sync_channel(4);
        let (retire_tx, retire_rx) = mpsc::sync_channel(4);

        let mut state = AbxRendererState::new(RendererInit {
            lossless: Arc::new(vec![0.5; total * 2]),
            lossy: Arc::new(vec![-0.5; total * 2]),
            spec,
            total_frames: total,
            atomics: Arc::clone(&atomics),
            swap_rx,
            retire_tx,
            initial_stream: 0,
        });
        let mut buf_a = vec![0.0; 40 * 2];
        state.render(&mut buf_a);
        assert!(buf_a.last().copied().unwrap_or(0.0) > 0.49);

        // Switch from stream 0 (lossless = +0.5) to stream 1 (lossy = -0.5).
        atomics.target_stream.store(1, Ordering::Release);
        atomics.switch_seq.fetch_add(1, Ordering::AcqRel);
        let mut buf_b = vec![0.0; 40 * 2];
        state.render(&mut buf_b);
        assert!(buf_b.last().copied().unwrap_or(0.0) < -0.49);

        // Hot-swap lossy buffer to a new bitrate (+0.25) mid-stream without losing frame.
        let frame_before = atomics.position_frames.load(Ordering::Relaxed);
        swap_tx.send(Arc::new(vec![0.25; total * 2])).unwrap();
        let mut buf_b2 = vec![0.0; 40 * 2];
        state.render(&mut buf_b2);
        assert!((buf_b2.last().copied().unwrap_or(0.0) - 0.25).abs() < 0.01);
        assert_eq!(
            atomics.position_frames.load(Ordering::Relaxed),
            frame_before + 40
        );
        // Old lossy buffer retired off the audio thread.
        assert!(retire_rx.try_recv().is_ok());

        // Switch back to stream 0 (lossless = +0.5).
        atomics.target_stream.store(0, Ordering::Release);
        atomics.switch_seq.fetch_add(1, Ordering::AcqRel);
        let mut buf_a2 = vec![0.0; 40 * 2];
        state.render(&mut buf_a2);
        assert!(buf_a2.last().copied().unwrap_or(0.0) > 0.49);
    }
}
