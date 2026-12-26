//! ReplayGain 2.0 for 44.1 kHz CD audio. Only block energies survive a track.

use super::deemphasis::{Biquad, Stereo};
use std::f64::consts::PI;

pub const REFERENCE_LOUDNESS: &str = "89.0 dB";

pub fn format_gain(db: f64) -> String {
    let db = if !db.is_finite() || (db * 100.0).round() == 0.0 {
        0.0
    } else {
        db
    };
    format!("{db:+.2} dB")
}

pub fn format_peak(peak: f64) -> String {
    let peak = if !peak.is_finite() || (peak * 1_000_000.0).round() <= 0.0 {
        0.0
    } else {
        peak
    };
    format!("{peak:.6}")
}

const RATE: f64 = 44_100.0;
const STEP: usize = 4410;
const BLOCK: usize = 4 * STEP;

/// BS.1770-4, Annex 1. Prewarp the two break frequencies independently.
fn weighting() -> [Biquad; 2] {
    let stage = |hz: f64, q: f64, shelf: bool| {
        let k = (PI * hz / RATE).tan();
        let d = 1.0 + k / q + k * k;
        let a = [2.0 * (k * k - 1.0) / d, (1.0 - k / q + k * k) / d];
        let b = if shelf {
            let high = 10_f64.powf(3.999843853973347 / 20.0);
            let mid = high.powf(0.4996667741545416);
            [
                (high + mid * k / q + k * k) / d,
                2.0 * (k * k - high) / d,
                (high - mid * k / q + k * k) / d,
            ]
        } else {
            // RLB uses a fixed numerator, including its small passband gain.
            [1.0, -2.0, 1.0]
        };
        Biquad::new(b, a)
    };
    [
        stage(1681.974450955533, 0.7071752369554196, true),
        stage(38.13547087602444, 0.5003270373238773, false),
    ]
}

// BS.1770-4 Annex 2, in exact units of 1/8192. A column is one phase.
const INTERPOLATION: [[f64; 4]; 12] = [
    [14.0, -239.0, -155.0, -68.0],
    [90.0, 240.0, 271.0, 122.0],
    [-161.0, -424.0, -477.0, -218.0],
    [272.0, 730.0, 832.0, 390.0],
    [-487.0, -1364.0, -1641.0, -838.0],
    [1125.0, 3810.0, 6388.0, 7964.0],
    [7964.0, 6388.0, 3810.0, 1125.0],
    [-838.0, -1641.0, -1364.0, -487.0],
    [390.0, 832.0, 730.0, 272.0],
    [-218.0, -477.0, -424.0, -161.0],
    [122.0, 271.0, 240.0, 90.0],
    [-68.0, -155.0, -239.0, 14.0],
];

#[derive(Debug, Default)]
struct Interpolator {
    history: [f64; 12],
}

impl Interpolator {
    fn peak(&mut self, sample: f64) -> f64 {
        self.history.rotate_right(1);
        let [latest, ..] = &mut self.history;
        *latest = sample;
        let mut phases = [0.0_f64; 4];
        for (x, row) in self.history.iter().zip(&INTERPOLATION) {
            for (y, tap) in phases.iter_mut().zip(row) {
                *y += x * tap;
            }
        }
        phases.into_iter().map(f64::abs).fold(0.0, f64::max) / 8192.0
    }
}

#[derive(Debug, Default)]
struct Blocks {
    frames: usize,
    quarters: [f64; 4],
    energies: Vec<f64>,
}

impl Blocks {
    fn push(&mut self, energy: f64) {
        let [.., current] = &mut self.quarters;
        *current += energy;
        self.frames += 1;
        if self.frames.is_multiple_of(STEP) {
            if self.frames >= BLOCK {
                self.energies
                    .push(self.quarters.iter().sum::<f64>() / BLOCK as f64);
            }
            self.quarters.rotate_left(1);
            let [.., last] = &mut self.quarters;
            *last = 0.0;
        }
    }
}

fn integrated(energies: &[f64]) -> Option<f64> {
    // In linear power, -10 LU relative to the first mean is division by ten.
    let mean_above = |threshold: f64| {
        let mut sum = 0.0;
        let mut count = 0_usize;
        for &energy in energies {
            if energy > threshold {
                sum += energy;
                count += 1;
            }
        }
        (count > 0).then(|| sum / count as f64)
    };
    let absolute = 10_f64.powf((-70.0 + 0.691) / 10.0);
    let relative = mean_above(absolute)? / 10.0;
    Some(-0.691 + 10.0 * mean_above(absolute.max(relative))?.log10())
}

/// Loudness of a track, with linear peaks relative to full scale.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackGain {
    pub integrated_lufs: Option<f64>,
    pub gain_db: Option<f64>,
    pub sample_peak: f64,
    pub true_peak: f64,
    energies: Vec<f64>,
}

/// The album is gated afresh across all complete track blocks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlbumGain {
    pub integrated_lufs: Option<f64>,
    pub gain_db: Option<f64>,
    pub sample_peak: f64,
    pub true_peak: f64,
}

#[derive(Debug, Default)]
pub struct AlbumAnalyzer {
    energies: Vec<f64>,
    sample_peak: f64,
    true_peak: f64,
}

impl AlbumAnalyzer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_track(&mut self, track: &TrackGain) {
        self.energies.extend_from_slice(&track.energies);
        self.sample_peak = self.sample_peak.max(track.sample_peak);
        self.true_peak = self.true_peak.max(track.true_peak);
    }

    pub fn finish(&self) -> AlbumGain {
        let integrated_lufs = integrated(&self.energies);
        AlbumGain {
            integrated_lufs,
            gain_db: integrated_lufs.map(|l| -18.0 - l),
            sample_peak: self.sample_peak,
            true_peak: self.true_peak,
        }
    }
}

#[derive(Debug)]
pub struct TrackAnalyzer {
    stereo: Stereo,
    filters: [[Biquad; 2]; 2],
    peaks: [Interpolator; 2],
    blocks: Blocks,
    sample_peak: f64,
    true_peak: f64,
}

impl Default for TrackAnalyzer {
    fn default() -> Self {
        Self {
            stereo: Stereo::default(),
            filters: [weighting(); 2],
            peaks: Default::default(),
            blocks: Blocks::default(),
            sample_peak: 0.0,
            true_peak: 0.0,
        }
    }
}

impl TrackAnalyzer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed interleaved little-endian i16 stereo, in arbitrary byte chunks.
    pub fn feed_pcm(&mut self, pcm: &[u8]) {
        for frame in self.stereo.frames(pcm) {
            let mut energy = 0.0;
            for (([shelf, rlb], peak), sample) in
                self.filters.iter_mut().zip(&mut self.peaks).zip(frame)
            {
                let x = f64::from(sample) / 32768.0;
                self.sample_peak = self.sample_peak.max(x.abs());
                self.true_peak = self.true_peak.max(peak.peak(x));
                let weighted = rlb.process(shelf.process(x));
                energy += weighted * weighted;
            }
            self.blocks.push(energy);
        }
    }

    pub fn finish(mut self) -> TrackGain {
        // Drain the FIR delay without padding the loudness measurement.
        for peak in &mut self.peaks {
            for _ in 1..INTERPOLATION.len() {
                self.true_peak = self.true_peak.max(peak.peak(0.0));
            }
        }
        let energies = self.blocks.energies;
        let integrated_lufs = integrated(&energies);
        TrackGain {
            integrated_lufs,
            gain_db: integrated_lufs.map(|l| -18.0 - l),
            sample_peak: self.sample_peak,
            true_peak: self.true_peak.max(self.sample_peak),
            energies,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_normalize_invalid_values_and_signed_zero() {
        for value in [
            -0.001,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -1e-7,
        ] {
            assert_eq!(format_gain(value), "+0.00 dB");
            assert_eq!(format_peak(value), "0.000000");
        }
        assert_eq!(format_peak(1e-7), "0.000000");
        assert_eq!(format_peak(1.25), "1.250000");
    }

    fn analyze(pcm: &[u8]) -> TrackGain {
        let mut analyzer = TrackAnalyzer::new();
        for chunk in pcm.chunks(111) {
            analyzer.feed_pcm(chunk);
        }
        analyzer.finish()
    }

    fn tone(db: f64) -> TrackGain {
        let amplitude = 32768.0 * 10_f64.powf(db / 20.0);
        let pcm: Vec<_> = (0..44100)
            .flat_map(|i| {
                let sine = (2.0 * PI * 1000.0 * f64::from(i) / RATE).sin();
                let sample = (amplitude * sine).round() as i16;
                [sample; 2].into_iter().flat_map(i16::to_le_bytes)
            })
            .collect();
        analyze(&pcm)
    }

    #[test]
    fn shelf_limits_match_reference() {
        for (sign, target) in [(1.0, 0.0), (-1.0, 4.0)] {
            let [mut shelf, _] = weighting();
            let mut input = 1.0;
            for _ in 0..512 {
                shelf.process(input);
                input *= sign;
            }
            let gain = 20.0 * shelf.process(input).abs().log10();
            assert!((gain - target).abs() < 0.001);
        }
    }

    #[test]
    fn stereo_kilohertz_includes_k_weighting() {
        let track = tone(-20.0);
        // +0.70046 dB from both stages, then the -0.691 LU calibration.
        assert!((track.integrated_lufs.unwrap() + 19.99054).abs() < 0.002);
        assert!((track.gain_db.unwrap() - 1.99054).abs() < 0.002);
        assert_eq!(track.energies.len(), 7);
    }

    #[test]
    fn interpolates_between_samples_even_at_track_end() {
        for (amp, expected) in [(23170_i16, 1.00954), (32767, 1.42769)] {
            let pcm: Vec<_> = [amp, amp, -amp, -amp]
                .repeat(32)
                .into_iter()
                .flat_map(|x| [0, x])
                .flat_map(i16::to_le_bytes)
                .collect();
            let track = analyze(&pcm);
            assert_eq!(track.sample_peak, f64::from(amp) / 32768.0);
            assert!((track.true_peak - expected).abs() < 0.00001, "{track:?}");
            assert_eq!(track.gain_db, None);
        }
        let last = analyze(&[0, 0, 0, 128, 0, 0, 0, 128]);
        assert!(last.true_peak > 1.2);
        assert_eq!(last.sample_peak, 1.0);
    }

    #[test]
    fn only_complete_audible_blocks_contribute() {
        let silent = analyze(&vec![0; 4 * BLOCK]);
        assert_eq!(silent.gain_db, None);
        assert_eq!(silent.true_peak, 0.0);
        assert_eq!(tone(-80.0).integrated_lufs, None);
        let pcm = [0xff, 0x7f, 0, 0].repeat(BLOCK);
        assert!(analyze(&pcm[..pcm.len() - 1]).energies.is_empty());
        assert_eq!(analyze(&pcm).energies.len(), 1);
    }

    #[test]
    fn album_regates_across_track_boundaries() {
        let mut album = AlbumAnalyzer::new();
        let loud = tone(-10.0);
        album.add_track(&loud);
        album.add_track(&tone(-30.0));
        let result = album.finish();
        assert_eq!(result.integrated_lufs, loud.integrated_lufs);
        assert_eq!(result.true_peak, loud.true_peak);
        assert_eq!(result.sample_peak, loud.sample_peak);
    }

    #[test]
    fn vorbis_fields_have_fixed_precision() {
        assert_eq!(format_gain(2.341), "+2.34 dB");
        assert_eq!(format_gain(-7.42), "-7.42 dB");
        assert_eq!(format_peak(0.9885421), "0.988542");
    }
}
