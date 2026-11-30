//! Float samples to the raw integers an encoder is fed.

/// Packs samples at one width, with dither where that loses what they hold.
pub(super) struct Quantiser {
    width: u16,
    dither: Option<Box<blake3::OutputReader>>,
    noise: Vec<u8>,
}

impl Quantiser {
    /// 24 bits, which loses nothing an encoder keeps.
    pub(super) fn wide() -> Self {
        Self {
            width: 24,
            dither: None,
            noise: Vec::new(),
        }
    }

    /// `width` bits, 16 or 24, with dither made from `seed`: the same master
    /// is always the same samples. Nothing is added at 24 bits, which is
    /// beneath what any master holds.
    pub(super) fn dithered(width: u16, seed: blake3::Hash) -> Self {
        let noise = (width == 16).then(|| {
            Box::new(
                blake3::Hasher::new_derive_key("ritornel 2026-11 dither")
                    .update(seed.as_bytes())
                    .finalize_xof(),
            )
        });
        Self {
            width,
            dither: noise,
            noise: Vec::new(),
        }
    }

    /// `width` bits, 16 or 24, with nothing added: for samples that are of
    /// that width already.
    pub(super) fn exact(width: u16) -> Self {
        Self {
            width,
            ..Self::wide()
        }
    }

    /// The samples as little-endian integers, in place of what `out` held.
    /// They saturate at full scale, as overshoot from resampling a source
    /// with no headroom must.
    pub(super) fn pack(&mut self, samples: &[f32], out: &mut Vec<u8>) {
        out.clear();
        let full = if self.width == 16 {
            32_768.0
        } else {
            8_388_608.0
        };
        if let Some(dither) = &mut self.dither {
            self.noise.resize(samples.len() * 4, 0);
            dither.fill(&mut self.noise);
        }
        let mut noise = self.noise.as_chunks::<4>().0.iter();
        for sample in samples {
            // Two even distributions a step wide make the triangular one
            // that leaves the error unrelated to the signal.
            let added = match (self.dither.is_some(), noise.next()) {
                (true, Some(&[a, b, c, d])) => {
                    let (one, two) = (u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d]));
                    (f32::from(one) - f32::from(two)) / 65_536.0
                }
                _ => 0.0,
            };
            let value = (sample * full + added).round().clamp(-full, full - 1.0) as i32;
            let [a, b, c, _] = value.to_le_bytes();
            out.extend_from_slice(&[a, b]);
            if self.width != 16 {
                out.push(c);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packed(mut to: Quantiser, samples: &[f32]) -> Vec<u8> {
        let mut out = vec![9; 3];
        to.pack(samples, &mut out);
        out
    }

    #[test]
    fn samples_of_the_width_come_through_exactly_and_saturate() {
        let levels = [-32_768_i16, -1, 0, 1, 12_345, 32_767];
        let samples: Vec<f32> = levels.iter().map(|n| f32::from(*n) / 32_768.0).collect();
        let bytes: Vec<u8> = levels.iter().flat_map(|n| n.to_le_bytes()).collect();
        assert_eq!(packed(Quantiser::exact(16), &samples), bytes);
        assert_eq!(
            packed(Quantiser::wide(), &[1.5, -1.5]),
            [0xff, 0xff, 0x7f, 0, 0, 0x80]
        );
        assert_eq!(packed(Quantiser::exact(16), &[1.5]), [0xff, 0x7f]);
    }

    #[test]
    fn dither_is_the_masters_own_whatever_the_blocks_and_stands_for_what_is_lost() {
        let seed = blake3::hash(b"a master");
        // A level that is between two steps.
        let samples = vec![0.25 / 32_768.0; 4_000];
        let whole = packed(Quantiser::dithered(16, seed), &samples);
        assert_eq!(whole, packed(Quantiser::dithered(16, seed), &samples));
        assert_ne!(
            whole,
            packed(Quantiser::dithered(16, blake3::hash(b"another")), &samples)
        );
        let mut blocks = Quantiser::dithered(16, seed);
        let (mut joined, mut block) = (Vec::new(), Vec::new());
        for part in samples.chunks(333) {
            blocks.pack(part, &mut block);
            joined.extend_from_slice(&block);
        }
        assert_eq!(joined, whole);

        let mean = whole
            .as_chunks()
            .0
            .iter()
            .map(|n| f64::from(i16::from_le_bytes(*n)))
            .sum::<f64>()
            / samples.len() as f64;
        assert!((mean - 0.25).abs() < 0.05, "{mean}");
        assert!(
            packed(Quantiser::exact(16), &samples)
                .iter()
                .all(|b| *b == 0),
            "without dither the level is lost"
        );
    }
}
