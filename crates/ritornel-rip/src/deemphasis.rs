//! Red Book 50/15 µs de-emphasis for 44.1 kHz stereo.

/// Keep an incomplete stereo frame across calls, even on a split sample.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(super) struct Stereo {
    partial: [u8; 4],
    used: usize,
}

impl Stereo {
    pub(super) fn frames<'a>(
        &mut self,
        mut input: &'a [u8],
    ) -> impl Iterator<Item = [i16; 2]> + use<'a> {
        let mut first = None;
        if self.used != 0 {
            for byte in self.partial.iter_mut().skip(self.used) {
                let Some(next) = input.split_off_first() else {
                    break;
                };
                *byte = *next;
                self.used += 1;
            }
            if self.used == 4 {
                first = Some(self.partial);
                self.used = 0;
            }
        }
        let (frames, tail) = input.as_chunks::<4>();
        for (byte, value) in self.partial.iter_mut().zip(tail) {
            *byte = *value;
            self.used += 1;
        }
        first
            .into_iter()
            .chain(frames.iter().copied())
            .map(|[a, b, c, d]| [i16::from_le_bytes([a, b]), i16::from_le_bytes([c, d])])
    }
}

/// Direct form II transposed, with a0 normalized to 1.
#[derive(Debug, Clone, Copy)]
pub(super) struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
    state: [f64; 2],
}

impl Biquad {
    pub(super) const fn new(b: [f64; 3], a: [f64; 2]) -> Self {
        Self {
            b,
            a,
            state: [0.0; 2],
        }
    }

    pub(super) fn process(&mut self, x: f64) -> f64 {
        let [b0, b1, b2] = self.b;
        let [a1, a2] = self.a;
        let [s1, s2] = self.state;
        let y = b0 * x + s1;
        self.state = [b1 * x - a1 * y + s2, b2 * x - a2 * y];
        y
    }
}

// Fit |(1 + jω·15µs)/(1 + jω·50µs)|² by a ratio of quadratics in sin²(πf/fs)
// with unit DC gain. Minimize relative error (alternating extrema at 2965, 8795,
// 14911, 18714 and 20000 Hz), then take the minimum-phase spectral factors.
const DEEMPHASIS: Biquad = Biquad::new(
    [
        0.46033761297357123,
        0.10516911306575936,
        -0.044015246188761015,
    ],
    [-0.20706756698345374, -0.2714409531659766],
);

/// One continuous stream. Each channel has its own filter history.
#[derive(Debug)]
pub struct DeemphasisFilter {
    stereo: Stereo,
    channels: [Biquad; 2],
    random: u32,
}

impl Default for DeemphasisFilter {
    fn default() -> Self {
        Self {
            stereo: Stereo::default(),
            channels: [DEEMPHASIS; 2],
            random: 0x51ab_7c23,
        }
    }
}

impl DeemphasisFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append complete 16-bit little-endian stereo frames to `output`.
    pub fn process_pcm(&mut self, input: &[u8], output: &mut Vec<u8>) {
        output.reserve((input.len() + self.stereo.used) & !3);
        for frame in self.stereo.frames(input) {
            for (filter, sample) in self.channels.iter_mut().zip(frame) {
                // Two independent uniform draws give triangular dither of ±1 LSB.
                let dither = uniform(&mut self.random) - uniform(&mut self.random);
                let y = filter.process(f64::from(sample)) + dither;
                // Rust's float-to-integer cast saturates at the signed limits.
                output.extend_from_slice(&(y.round() as i16).to_le_bytes());
            }
        }
    }
}

fn uniform(state: &mut u32) -> f64 {
    *state ^= *state << 13;
    *state ^= *state >> 17;
    *state ^= *state << 5;
    f64::from(*state) / 4294967296.0
}

/// Filter one stream, ignoring any trailing fraction of a frame.
pub fn apply_to_pcm(pcm: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(pcm.len());
    DeemphasisFilter::new().process_pcm(pcm, &mut output);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn target_db(hz: f64) -> f64 {
        let w = TAU * hz;
        10.0 * ((1.0 + (w * 15e-6).powi(2)) / (1.0 + (w * 50e-6).powi(2))).log10()
    }

    #[test]
    fn follows_analog_curve_over_audio_band() {
        let [b0, b1, b2] = DEEMPHASIS.b;
        let [a1, a2] = DEEMPHASIS.a;
        for hz in 0..=20000 {
            let hz = f64::from(hz);
            let w = TAU * hz / 44100.0;
            let power = |a: f64, b: f64, c: f64| {
                (a + b * w.cos() + c * (2.0 * w).cos()).powi(2)
                    + (b * w.sin() + c * (2.0 * w).sin()).powi(2)
            };
            let db = 10.0 * (power(b0, b1, b2) / power(1.0, a1, a2)).log10();
            assert!((db - target_db(hz)).abs() < 0.004, "{hz} Hz: {db}");
        }
    }

    #[test]
    fn steady_tones_match_after_quantization() {
        for hz in [100., 1000., 3183., 5000., 10610., 15000., 18000.] {
            let input: Vec<_> = (0..44200)
                .flat_map(|n| {
                    let sample = (24000.0 * (TAU * hz * f64::from(n) / 44100.0).sin()).round();
                    [sample as i16, 0].into_iter().flat_map(i16::to_le_bytes)
                })
                .collect();
            let output = apply_to_pcm(&input);
            let mut power = 0.0;
            for [left, right] in Stereo::default().frames(&output).skip(100) {
                power += f64::from(left).powi(2);
                assert!(right.abs() <= 1);
            }
            let db = 10.0 * (power / 44100.0 * 2.0 / 24000.0_f64.powi(2)).log10();
            assert!((db - target_db(hz)).abs() < 0.01, "{hz} Hz: {db}");
        }
    }

    #[test]
    fn full_scale_never_wraps() {
        let input = [255, 127, 0, 128].repeat(2048);
        let output = apply_to_pcm(&input);
        for [left, right] in Stereo::default().frames(&output).skip(64) {
            assert!(left >= i16::MAX - 1 && right <= i16::MIN + 1);
        }
    }

    #[test]
    fn chunking_preserves_filter_and_dither_state() {
        let input = [1, 42, 6, 199, 77].repeat(200);
        let expected = apply_to_pcm(&input);
        assert_eq!(expected.len(), input.len());
        for chunk in 1..=7 {
            let mut output = Vec::new();
            let mut filter = DeemphasisFilter::new();
            for part in input.chunks(chunk) {
                filter.process_pcm(part, &mut output);
            }
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn silence_stays_within_one_bit() {
        let output = apply_to_pcm(&[0; 4096]);
        assert!(output.iter().any(|&x| x != 0));
        assert!(
            Stereo::default()
                .frames(&output)
                .flatten()
                .all(|x| x.abs() <= 1)
        );
    }
}
